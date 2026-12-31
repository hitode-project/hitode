//! Win64 process and thread bootstrap. A WoW64 process owns both PEBs in
//! one low reservation, as expected by Wine's server.
use super::peb;
use crate::{
    image64::Images64,
    status::{self, Status},
};
use adv_cpu::{GuestAbi, GuestVa, PROCESSOR_MASK, PROCESSORS, X87State, amd64::Access};
use adv_machine::amd64::{
    Amd64State, Context64, Machine64, MemoryError, PAGE, Placement, RSP, Stack64, Vm64,
};
use std::collections::BTreeMap;

// Wine winternl.h PEB64 and PEB32. Native pointer slots start zeroed.
pub(super) const PEB_FIELDS: [(u32, u32); 12] = [
    (0x10, peb::IMAGE_BASE_ADDRESS),
    (0x68, peb::API_SET_MAP),
    (0xb8, peb::NUMBER_OF_PROCESSORS),
    (0x118, peb::OS_MAJOR_VERSION),
    (0x11c, peb::OS_MINOR_VERSION),
    (0x120, peb::OS_BUILD_NUMBER),
    (0x124, peb::OS_PLATFORM_ID),
    (0x128, peb::IMAGE_SUBSYSTEM),
    (0x12c, peb::IMAGE_SUBSYSTEM_MAJOR),
    (0x130, peb::IMAGE_SUBSYSTEM_MINOR),
    (0x138, peb::ACTIVE_PROCESS_AFFINITY_MASK),
    (0x2c0, peb::SESSION_ID),
];

pub struct Process64 {
    pub peb: GuestVa,
    pub peb32: Option<GuestVa>,
    pub images: Images64,
    pub image_base: GuestVa,
    pub pid: u32,
    pub(crate) loader: Option<(GuestVa, GuestVa)>,
    pub(crate) views: BTreeMap<GuestVa, crate::dispatch::amd64::section::View>,
    pub(crate) unwatched: Option<(u64, u64)>,
    pub(crate) unix_tables: BTreeMap<GuestVa, GuestVa>,
    pub(crate) builtins: BTreeMap<std::path::PathBuf, Vec<u8>>,
    pub(crate) unix_names: BTreeMap<String, GuestVa>,
    pub(crate) private: BTreeMap<GuestVa, u32>,
    space: u64,
}

#[derive(Clone)]
pub(crate) struct Continuation {
    pub context: u64,
    pub abi: GuestAbi,
    pub x87: X87State,
}

pub struct Thread64 {
    pub tid: u32,
    pub teb: GuestVa,
    pub teb32: Option<GuestVa>,
    space: u64,
    pub stack: Stack64,
    pub debug: [u64; 6],
    pub unix_jump: u64,
    pub xstate: Vec<u8>,
    pub(crate) x87: X87State,
    pub(crate) frames: Vec<Continuation>,
    callback_result: Option<(GuestVa, u64)>,
    allocations: Vec<GuestVa>,
}

impl Process64 {
    /// The native VM already contains the image. Register the same view before
    /// init_process_done so the server can answer process image name queries.
    pub fn register_image(
        &self,
        env: &mut impl crate::host::Caller,
        path: &str,
        image: &adv_pe::Pe64Image<'_>,
    ) -> Result<(), status::Error> {
        let mapping = super::main_section(env, path)?;
        let mut request = crate::protocol::MapImageViewRequest {
            mapping,
            base: self.image_base.0,
            size: u64::from(image.mapped_size()),
            entry: image.headers().entry_rva,
            machine: crate::section::MACHINE_AMD64,
            ..Default::default()
        };
        let result = crate::server::request(env, &mut request, &[], &mut []);
        crate::server::close(env, mapping)?;
        status::check(result?.0.header.error)
    }

    pub fn register_unix_table(&mut self, base: GuestVa, table: GuestVa) {
        self.unix_tables.insert(base, table);
    }
    /// Generated PE stubs contain this machine's thunk addresses. The prefix
    /// is shared, but another process may have allocated different addresses.
    pub fn bind_builtin(&mut self, path: std::path::PathBuf, image: Vec<u8>) {
        self.builtins.insert(path, image);
    }

    pub fn name_unix_table(&mut self, name: &str, table: GuestVa) {
        self.unix_names.insert(name.to_ascii_lowercase(), table);
    }
    pub(crate) fn check_space(&self, vm: &Vm64) -> Result<(), Status> {
        if self.space == vm.memory.id() {
            Ok(())
        } else {
            Err(status::INVALID_HANDLE)
        }
    }

    pub fn new(
        vm: &mut Vm64,
        images: Images64,
        image_base: GuestVa,
        pid: u32,
        wow64: bool,
    ) -> Result<Self, Status> {
        Self::new_in_session(vm, images, image_base, pid, wow64, 0)
    }

    pub fn new_in_session(
        vm: &mut Vm64,
        images: Images64,
        image_base: GuestVa,
        pid: u32,
        wow64: bool,
        session: u32,
    ) -> Result<Self, Status> {
        let image = images
            .view(image_base)
            .filter(|view| view.space == vm.memory.id())
            .ok_or(status::INVALID_IMAGE_FORMAT)?;
        let (placement, size) = if wow64 {
            (Placement::BottomUp, PAGE * 2)
        } else {
            (Placement::ApertureTopDown, 3 * PAGE)
        };
        let peb = vm
            .allocate(placement, size)
            .map_err(|_| status::NO_MEMORY)?;
        if wow64 && peb.0 + size > 1 << 32 {
            vm.unmap(peb).map_err(|_| status::NO_MEMORY)?;
            return Err(status::NO_MEMORY);
        }
        let peb32 = wow64.then_some(GuestVa(peb.0 + PAGE));
        let (major, minor, build) = crate::profile::Windows::default().version();
        for (native, guest) in PEB_FIELDS {
            let value = match guest {
                peb::IMAGE_BASE_ADDRESS => image_base.0,
                peb::NUMBER_OF_PROCESSORS => u64::from(PROCESSORS),
                peb::OS_MAJOR_VERSION => u64::from(major),
                peb::OS_MINOR_VERSION => u64::from(minor),
                peb::OS_BUILD_NUMBER => u64::from(build),
                peb::OS_PLATFORM_ID => u64::from(super::VER_PLATFORM_WIN32_NT),
                peb::IMAGE_SUBSYSTEM => u64::from(image.subsystem),
                peb::ACTIVE_PROCESS_AFFINITY_MASK => u64::from(PROCESSOR_MASK),
                peb::SESSION_ID => u64::from(session),
                _ => continue,
            };
            let bytes = value.to_le_bytes();
            let width = if matches!(
                guest,
                peb::IMAGE_BASE_ADDRESS | peb::ACTIVE_PROCESS_AFFINITY_MASK
            ) {
                8
            } else {
                4
            };
            vm.memory
                .write(peb.0 + u64::from(native), &bytes[..width])
                .map_err(|_| status::ACCESS_VIOLATION)?;
            if let Some(peb32) = peb32
                && let Ok(value) = u32::try_from(value)
            {
                vm.memory
                    .write(peb32.0 + u64::from(guest), &value.to_le_bytes())
                    .map_err(|_| status::ACCESS_VIOLATION)?;
            }
        }
        for (offset, size) in [
            (0xc8, 0x10_0000u64),
            (0xd0, 0x1_0000),
            (0xd8, 0x1_0000),
            (0xe0, 0x1000),
        ] {
            vm.memory
                .write(peb.0 + offset, &size.to_le_bytes())
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }
        Ok(Self {
            peb,
            peb32,
            images,
            image_base,
            pid,
            loader: None,
            views: BTreeMap::new(),
            unwatched: None,
            unix_tables: BTreeMap::new(),
            builtins: BTreeMap::new(),
            unix_names: BTreeMap::new(),
            private: BTreeMap::new(),
            space: vm.memory.id(),
        })
    }

    pub fn install_loader(
        &mut self,
        vm: &mut Vm64,
        loader: GuestVa,
        start: GuestVa,
        dll: &[u8],
    ) -> Result<(), String> {
        self.loader = Some((loader, start));
        let pe = adv_pe::Pe64Headers::parse(dll).map_err(|e| e.to_string())?;
        let map = super::api_set_section(dll, &pe.sections).map_err(|e| e.to_string())?;
        let size = map.len() as u64;
        let base = vm
            .allocate(Placement::ApertureTopDown, size)
            .map_err(|e| format!("{e:?}"))?;
        vm.memory
            .write(base.0, map)
            .and_then(|_| {
                vm.protect(
                    base,
                    size,
                    adv_machine::amd64::Permissions {
                        write: false,
                        ..adv_machine::amd64::RW
                    },
                )
            })
            .and_then(|_| vm.memory.write(self.peb.0 + 0x68, &base.0.to_le_bytes()))
            .map_err(|e| format!("ApiSetMap: {e:?}"))
    }

    /// Start at the mapped entry with a return thunk and four home slots.
    pub fn start_thread<C>(
        &self,
        machine: &mut Machine64<C>,
        tid: u32,
        return_to: GuestVa,
    ) -> Result<Thread64, MemoryError> {
        let (mut state, thread) = self.prepare_thread(
            &mut machine.vm,
            tid,
            return_to,
            0,
            0,
            adv_machine::amd64::USER_END,
        )?;
        if let Some((loader, start)) = self.loader {
            thread.initialize_loader(&mut machine.vm, &mut state, loader, start, self.peb.0)?;
        }
        machine.state = state;
        Ok(thread)
    }

    /// Build a runnable thread without displacing the active one.
    pub fn create_thread(
        &self,
        vm: &mut Vm64,
        tid: u32,
        return_to: GuestVa,
    ) -> Result<Context64<Thread64>, MemoryError> {
        let (state, thread) =
            self.prepare_thread(vm, tid, return_to, 0, 0, adv_machine::amd64::USER_END)?;
        Ok(Context64::new(vm, state.capture_architecture(), thread))
    }

    pub(crate) fn prepare_thread(
        &self,
        vm: &mut Vm64,
        tid: u32,
        return_to: GuestVa,
        commit: u64,
        reserve: u64,
        ceiling: u64,
    ) -> Result<(Amd64State, Thread64), MemoryError> {
        if self.space != vm.memory.id() {
            return Err(MemoryError::InvalidPageRange);
        }
        let image = self
            .images
            .view(self.image_base)
            .ok_or(MemoryError::Unmapped(self.image_base.0))?;
        let commit = if commit == 0 {
            image.stack_commit.max(PAGE)
        } else {
            commit
        };
        // Wine's signal_start_thread clears the 15 pages below the
        // CONTEXT in one ascending REP STOS, past a single guard page.
        let commit = if self.loader.is_some() {
            commit.max(16 * PAGE)
        } else {
            commit
        };
        let reserve = if reserve == 0 {
            image.stack_reserve
        } else {
            reserve
        }
        .max(
            commit
                .checked_add(PAGE)
                .ok_or(MemoryError::AddressOverflow)?,
        );
        let stack = if self.peb32.is_some() {
            Stack64::new_below(vm, reserve, commit, ceiling.min(0xffff_0000))?
        } else {
            Stack64::new_below(vm, reserve, commit, ceiling)?
        };
        let mut allocations = vec![GuestVa(stack.bottom.0 - PAGE)];
        let init = (|| {
            let teb = if self.peb32.is_some() {
                vm.allocate(Placement::BottomUp, 3 * PAGE)?
            } else {
                vm.allocate(Placement::ApertureTopDown, 4 * PAGE)?
            };
            allocations.push(teb);
            let teb32 = self.peb32.map(|_| GuestVa(teb.0 + 2 * PAGE));
            if let (Some(teb32), Some(peb32)) = (teb32, self.peb32) {
                if teb32.0 + PAGE > 1 << 32 {
                    return Err(MemoryError::PageLimit);
                }
                vm.memory.write(teb.0 + 0x180c, &0x2000u32.to_le_bytes())?;
                for (offset, value) in [
                    (0, u32::MAX),
                    (4, stack.top.0 as u32),
                    (8, stack.limit.0 as u32),
                    (0x18, teb32.0 as u32),
                    (0x20, self.pid),
                    (0x24, tid),
                    (0x30, peb32.0 as u32),
                    (0xe0c, (stack.bottom.0 - PAGE) as u32),
                    (0xfdc, (-0x2000i32) as u32),
                ] {
                    vm.memory.write(teb32.0 + offset, &value.to_le_bytes())?;
                }
            }
            let tls = &self.images.templates;
            let mut vector = 0;
            if self.loader.is_none() && !tls.is_empty() {
                let slots = vm.allocate(Placement::ApertureTopDown, tls.len() as u64 * 8)?;
                allocations.push(slots);
                vector = slots.0;
                for (i, template) in tls.iter().enumerate() {
                    let Some(template) = template else { continue };
                    let block = template.instantiate(vm)?;
                    allocations.push(block);
                    vm.memory
                        .write(vector + i as u64 * 8, &block.0.to_le_bytes())?;
                }
            }
            for (offset, value) in [
                (0, teb32.map_or(u64::MAX, |t| t.0)),
                (8, stack.top.0),
                (0x10, stack.limit.0),
                (0x30, teb.0),
                (0x40, u64::from(self.pid)),
                (0x48, u64::from(tid)),
                (0x58, vector),
                (0x60, self.peb.0),
                (0x298, teb.0 + 0x298), // ActivationContextStack.FrameListCache
                (0x2a0, teb.0 + 0x298),
                (0x2c8, teb.0 + 0x290),
                (0x1258, u64::from(super::STATIC_UNICODE_BUFFER_SIZE) << 16),
                (0x1260, teb.0 + 0x1268),
                (0x1478, stack.bottom.0 - PAGE),
            ] {
                vm.memory.write(teb.0 + offset, &value.to_le_bytes())?;
            }
            let mut state = Amd64State::new(image.entry.0);
            state.rflags = 0x202;
            state.gs_base = teb.0;
            state.regs[RSP] = stack.top.0 - 40;
            vm.memory
                .write(state.regs[RSP], &return_to.0.to_le_bytes())?;
            Ok((
                state,
                Thread64 {
                    tid,
                    teb,
                    teb32,
                    space: self.space,
                    stack,
                    debug: [0; 6],
                    unix_jump: 0,
                    xstate: Vec::new(),
                    x87: X87State::default(),
                    frames: Vec::new(),
                    callback_result: None,
                    allocations: std::mem::take(&mut allocations),
                },
            ))
        })();
        if init.is_err() {
            for base in allocations {
                vm.unmap(base)?;
            }
        }
        init
    }
}

impl Thread64 {
    /// Wine enters LdrInitializeThunk with the context NtContinue will restore.
    pub(crate) fn initialize_loader(
        &self,
        vm: &mut Vm64,
        state: &mut Amd64State,
        loader: GuestVa,
        start: GuestVa,
        argument: u64,
    ) -> Result<(), MemoryError> {
        use crate::context::amd64::{self, CONTEXT_ALL};
        let mut initial = self.capture(state);
        initial.regs[1] = state.rip;
        initial.regs[2] = argument;
        initial.rip = start.0;
        Self::place_initial_context(
            vm,
            state,
            initial.regs[RSP],
            &amd64::encode(&initial, CONTEXT_ALL).unwrap(),
        )?;
        state.rip = loader.0;
        Ok(())
    }

    /// Keep the loader's argument and home space below the requested user RSP.
    pub(crate) fn place_initial_context(
        vm: &mut Vm64,
        state: &mut Amd64State,
        rsp: u64,
        bytes: &[u8],
    ) -> Result<(), MemoryError> {
        let context = rsp
            .checked_sub(bytes.len() as u64)
            .ok_or(MemoryError::AddressOverflow)?
            & !15;
        vm.memory.write(context, bytes)?;
        state.regs[1] = context;
        state.regs[RSP] = context - 40;
        Ok(())
    }

    // Wine normally consumes callback results on a separate Unix stack. Our
    // SysV caller shares RSP with the dispatcher and can overwrite the reply
    // in its very next call (notably WM_NCCREATE and WM_WINDOWPOSCHANGING).
    pub(crate) fn callback_data(
        &mut self,
        vm: &mut Vm64,
        ptr: u64,
        len: u32,
    ) -> Result<u64, Status> {
        if len == 0 {
            return Ok(ptr);
        }
        vm.memory
            .check(ptr, len as usize, Access::Read)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let size = u64::from(len).next_multiple_of(PAGE);
        let dest = match self.callback_result {
            Some((base, cap)) if cap >= size => base,
            old => {
                let base = vm
                    .allocate(Placement::ApertureTopDown, size)
                    .map_err(|_| status::NO_MEMORY)?;
                if let Some((prev, _)) = old {
                    let _ = vm.unmap(prev);
                }
                self.callback_result = Some((base, size));
                base
            }
        };
        let mut bytes = vec![0; len as usize];
        vm.memory
            .read(ptr, &mut bytes)
            .and_then(|_| vm.memory.write(dest.0, &bytes))
            .map_err(|_| status::ACCESS_VIOLATION)?;
        Ok(dest.0)
    }

    /// Drop the stack, TEB, static TLS vector and all its per-image blocks.
    pub fn retire<C>(mut self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        self.release(machine)
    }

    pub fn release<C>(&mut self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        if machine.vm.memory.id() != self.space {
            return Err(MemoryError::InvalidPageRange);
        }
        if machine.state.gs_base == self.teb.0 {
            machine.state.gs_base = 0;
        }
        let mut result = Ok(());
        if let Some((base, _)) = self.callback_result.take() {
            result = machine.vm.unmap(base);
        }
        for base in self.allocations.drain(..) {
            result = result.and(machine.vm.unmap(base));
        }
        result
    }

    pub(crate) fn grow(&mut self, vm: &mut Vm64, limit: GuestVa) -> Result<(), Status> {
        vm.memory
            .check(self.teb.0 + 0x10, 8, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        if let Some(teb32) = self.teb32 {
            vm.memory
                .check(teb32.0 + 8, 4, Access::Write)
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }
        self.stack
            .grow(vm, limit)
            .map_err(|_| status::STACK_OVERFLOW)?;
        if let Some(teb32) = self.teb32 {
            vm.memory
                .write(teb32.0 + 8, &(limit.0 as u32).to_le_bytes())
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }
        vm.memory
            .write(self.teb.0 + 0x10, &limit.0.to_le_bytes())
            .map_err(|_| status::ACCESS_VIOLATION)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE,
        PAGE_WRITECOPY,
    };
    use adv_machine::amd64::{GRANULE, SparseMemory};

    fn private() -> (Vm64, Process64, u64) {
        let mut vm = Vm64::new(SparseMemory::new(48));
        let mut process = Process64 {
            peb: GuestVa(0),
            peb32: None,
            images: Images64::default(),
            image_base: GuestVa(0),
            pid: 1,
            loader: None,
            views: BTreeMap::new(),
            unwatched: None,
            unix_tables: BTreeMap::new(),
            builtins: BTreeMap::new(),
            unix_names: BTreeMap::new(),
            private: BTreeMap::new(),
            space: vm.memory.id(),
        };
        let base = 1 << 32;
        process
            .nt_allocate_virtual_memory(
                &mut vm,
                base,
                3 * GRANULE,
                0,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
            .unwrap();
        (vm, process, base)
    }

    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    pub(crate) fn syscall_fixture(pid: u32) -> (Machine64, Process64, Thread64) {
        let (vm, mut process, base) = private();
        process.pid = pid;
        let mut machine = Machine64::new(0);
        machine.vm = vm;
        machine.state.regs[RSP] = base;
        let thread = Thread64 {
            tid: 1,
            space: process.space,
            teb: GuestVa(0),
            teb32: None,
            stack: Stack64 {
                bottom: GuestVa(base),
                limit: GuestVa(base),
                top: GuestVa(base + GRANULE),
            },
            debug: [0; 6],
            unix_jump: 0,
            xstate: Vec::new(),
            x87: X87State::default(),
            frames: Vec::new(),
            callback_result: None,
            allocations: Vec::new(),
        };
        (machine, process, thread)
    }

    // spec: NT-SYS-2
    #[test]
    fn decommit_rounds_only_touched_pages_and_release_can_split_a_view() {
        let (mut vm, mut p, base) = private();
        let mid = base + GRANULE;
        for addr in [base, mid, mid + GRANULE] {
            vm.memory.write(addr, &[17]).unwrap();
        }
        assert_eq!(
            p.nt_free_virtual_memory(&mut vm, mid + 1, 1, MEM_DECOMMIT),
            Ok(mid..mid + PAGE)
        );
        assert_eq!(
            p.nt_query_virtual_memory(&vm, mid).unwrap().state,
            MEM_RESERVE
        );
        assert!(vm.memory.page_permissions(mid - 1).is_some());
        assert!(vm.memory.page_permissions(mid + PAGE).is_some());
        p.nt_allocate_virtual_memory(&mut vm, mid, PAGE, 0, MEM_COMMIT, PAGE_READWRITE)
            .unwrap();
        let mut byte = [1];
        vm.memory.read(mid, &mut byte).unwrap();
        assert_eq!(byte, [0]);
        p.nt_free_virtual_memory(&mut vm, mid, GRANULE, MEM_RELEASE)
            .unwrap();
        assert_eq!(vm.reservation_count(), 2);
        assert_eq!(vm.region(GuestVa(mid)), (None, GuestVa(mid + GRANULE)));
        for at in [base, mid + GRANULE] {
            vm.memory.read(at, &mut byte).unwrap();
            assert_eq!(byte, [17]);
            assert_eq!(
                p.nt_query_virtual_memory(&vm, at)
                    .unwrap()
                    .allocation_base
                    .0,
                at
            );
        }
        assert_eq!(
            p.nt_free_virtual_memory(&mut vm, base, 0, MEM_DECOMMIT),
            Ok(base..base)
        );
        assert_eq!(
            p.nt_query_virtual_memory(&vm, base).unwrap().state,
            MEM_RESERVE
        );
        assert_eq!(
            p.nt_free_virtual_memory(&mut vm, base, GRANULE, MEM_RELEASE),
            Ok(base..mid)
        );
        assert_eq!(
            p.nt_free_virtual_memory(&mut vm, mid + GRANULE, 0, MEM_RELEASE),
            Ok(mid + GRANULE..mid + 2 * GRANULE)
        );
        assert_eq!(vm.reservation_count(), 0);
        assert!(p.private.is_empty());
    }

    // spec: NT-SYS-2
    #[test]
    fn invalid_free_ranges_and_private_writecopy_preserve_the_view() {
        let (mut vm, mut p, base) = private();
        let end = base + 3 * GRANULE;
        let before = p.nt_query_virtual_memory(&vm, base).unwrap();
        for kind in [MEM_DECOMMIT, MEM_RELEASE] {
            for (at, size, status) in [
                (0, 0, status::INVALID_PARAMETER),
                (end, PAGE, status::MEMORY_NOT_ALLOCATED),
                (base + PAGE, 0, status::FREE_VM_NOT_AT_BASE),
                (base, u64::MAX, status::UNABLE_TO_FREE_VM),
                (end - 1, 2, status::UNABLE_TO_FREE_VM),
            ] {
                assert_eq!(
                    p.nt_free_virtual_memory(&mut vm, at, size, kind),
                    Err(status)
                );
            }
        }
        assert_eq!(
            p.nt_free_virtual_memory(&mut vm, base, PAGE, MEM_RELEASE | MEM_DECOMMIT),
            Err(status::INVALID_PARAMETER)
        );
        for protection in [PAGE_WRITECOPY, PAGE_EXECUTE_WRITECOPY] {
            assert_eq!(
                p.nt_protect_virtual_memory(&mut vm, base, PAGE, protection),
                Err(status::INVALID_PAGE_PROTECTION)
            );
        }
        assert_eq!(p.nt_query_virtual_memory(&vm, base).unwrap(), before);
    }
}
