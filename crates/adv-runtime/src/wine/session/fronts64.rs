//! Win64 imports, Wine Unix calls, and publication of the vtables produced
//! by the installed fronts. Interface keys stay in the fronts' low arena.
use super::*;
use adv_abi::guest::ms_x64::{Callee, ReturnValue, direct};
use adv_cpu::{
    GuestVa,
    backend::{Prot, Reg},
};
use adv_machine::amd64::GRANULE;
use adv_pe::{ImportModule, ImportName};
use adv_sync::background::{self, Priority, Task};
use std::sync::mpsc;
mod interfaces;
pub(super) use interfaces::Pending;

/// A display endpoint is moved into its session. The ordinary SessionOptions
/// remains usable by shells that construct it as a struct literal.
pub struct Win64Options {
    pub session: SessionOptions,
    pub frames: Option<(crate::FrameProducer, WakeEvent)>,
    pub graphics: bool,
    #[cfg(feature = "gpu")]
    pub gpu: Option<adv_device::gpu::Gpu>,
}

impl From<SessionOptions> for Win64Options {
    fn from(session: SessionOptions) -> Self {
        Self {
            session,
            frames: None,
            graphics: false,
            #[cfg(feature = "gpu")]
            gpu: None,
        }
    }
}

impl SessionOptions {
    pub fn with_frame_producer(
        self,
        frames: crate::FrameProducer,
        wake: WakeEvent,
    ) -> Win64Options {
        Win64Options {
            frames: Some((frames, wake)),
            ..self.into()
        }
    }
    pub fn with_graphics(self) -> Win64Options {
        Win64Options {
            graphics: true,
            ..self.into()
        }
    }
}

#[derive(Default)]
pub(super) struct Fronts {
    pub imports: Vec<ImportModule>,
    pub ntdll: BTreeMap<String, GuestVa>,
    pub(super) direct: BTreeMap<u64, GuestVa>,
    bindings: BTreeMap<(String, String), GuestVa>,
    tables: BTreeMap<u32, GuestVa>,
    scalar_frame: Option<u32>,
    methods: BTreeMap<u64, (String, String)>,
    com: interfaces::Objects,
    unsupported: Option<GuestVa>,
    pub unix: GuestVa,
    pub returned: GuestVa,
    pub register: GuestVa,
    pub callback: GuestVa,
}

pub(super) struct Workers {
    pub io: background::LocalSender,
    pub files: threads64::FileQueue,
    pub saves: background::LocalSender,
    _service: background::Service,
}

impl Workers {
    pub fn start(machine: &mut Machine<Cpu>, wake: &WakeEvent) -> Result<Self, String> {
        let mut builder = background::Builder::new(wake.clone())
            .map_err(|e| e.to_string())?
            .with_work_policy(background::WorkPolicy::responsive(256));
        let mut port = || {
            builder
                .sender(16, 16)
                .map(|s| s.into_local())
                .map_err(|e| e.to_string())
        };
        let cpu = port()?;
        let io = port()?;
        let saves = port()?;
        let service = builder.start().map_err(|e| e.to_string())?;
        machine.cpu.set_background_sender(cpu.clone())?;
        #[cfg(feature = "gpu")]
        adv_dx::d3d9::set_background(&mut machine.ext, cpu, wake.clone());
        machine
            .ext
            .get::<adv_device::AudioControl>()
            .stream()
            .set_waker(wake.clone())
            .map_err(|_| "audio wake already installed")?;
        Ok(Self {
            io,
            files: Default::default(),
            saves,
            _service: service,
        })
    }
}

pub(super) struct Saves {
    pub journal: adv_nt::journal::SharedJournal,
    pub context: SaveTrackingContext,
    pub checkpoint: RefCell<Option<(u64, mpsc::Receiver<SaveObservation>)>>,
}

impl Session64 {
    pub fn frames_presented(&self) -> u64 {
        self.services
            .borrow()
            .ext
            .get::<SurfaceStore>()
            .stats
            .presentations
    }

    pub fn audio_stream(&self) -> adv_device::AudioStream {
        self.services
            .borrow()
            .ext
            .get::<adv_device::AudioControl>()
            .stream()
    }

    pub fn take_save_journal(&mut self) -> Option<PendingSaves> {
        let saves = self.saves.take()?;
        Some(PendingSaves {
            journal: std::mem::take(&mut *saves.journal.borrow_mut()),
            context: saves.context,
        })
    }

    pub(super) fn checkpoint_saves(&self) {
        let Some(saves) = &self.saves else {
            return;
        };
        let journal = saves.journal.borrow();
        let revision = journal.revision;
        if revision == 0
            || saves
                .checkpoint
                .borrow()
                .as_ref()
                .is_some_and(|(old, _)| *old == revision)
        {
            return;
        }
        let pending = PendingSaves {
            context: saves.context.clone(),
            journal: journal.clone(),
        };
        let (send, recv) = mpsc::channel();
        let job = Task::new(move || {
            let _ = send.send(pending.settle_offline());
        });
        if self
            .workers
            .saves
            .borrow_mut()
            .try_submit(Priority::Background, job)
            .is_ok()
        {
            saves.checkpoint.replace(Some((revision, recv)));
        }
    }

    /// Poll a background settlement from the latest execution slice.
    pub fn save_snapshot(&self) -> Option<SaveObservation> {
        self.checkpoint_saves();
        let saves = self.saves.as_ref()?;
        let mut checkpoint = saves.checkpoint.borrow_mut();
        let (_, recv) = checkpoint.as_ref()?;
        let result = recv.try_recv().ok()?;
        if saves
            .journal
            .borrow()
            .mapped_candidates
            .iter()
            .any(|c| c.mapped_rw)
        {
            checkpoint.take();
        }
        (!result.is_empty()).then_some(result)
    }

    pub fn unix_call_thunk(&self) -> GuestVa {
        self.fronts.unix
    }

    pub(super) fn unix_call(&mut self) -> Result<(), String> {
        let m = &mut self.machine;
        let table = m.state.regs[1];
        let index = m.state.regs[2] as u32;
        if table == u64::from(adv_nt::dispatch::NTDLL_UNIXLIB) {
            m.state.regs[0] = match adv_nt::unix::call64(
                &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
                &mut m.vm.memory,
                index,
                m.state.regs[8],
            ) {
                Ok(s) | Err(adv_nt::status::Error::Status(s)) => s.into(),
                Err(adv_nt::status::Error::Unsupported(e)) => return Err(e),
            };
            return Ok(());
        }
        let at = table
            .checked_add(u64::from(index) * 8)
            .ok_or("Unix call table overflow")?;
        let mut bytes = [0; 8];
        m.vm.memory
            .read(at, &mut bytes)
            .map_err(|e| format!("Unix call table: {e:?}"))?;
        let entry = GuestVa(u64::from_le_bytes(bytes));
        m.state.regs[1] = m.state.regs[8];
        let call = adv_unix::sysv64::Call::enter(
            m,
            entry,
            self.fronts.returned,
            &[adv_unix::sysv64::Class::Integer],
            false,
        )
        .map_err(|e| format!("Unix call: {e:?}"))?;
        self.threads[self.current].unix.push((call, None));
        Ok(())
    }

    /// Bind supported imports, retaining executable Wine entries for body declines.
    pub fn install_win64_fronts(
        &mut self,
        frames: Option<(crate::FrameProducer, WakeEvent)>,
    ) -> Result<(), String> {
        if let Some((frames, wake)) = frames {
            self.services
                .borrow_mut()
                .ext
                .get_mut::<SurfaceStore>()
                .set_frame_mailbox(frames, wake);
        }
        self.install_imports(true)
    }

    pub(super) fn install_imports(&mut self, graphics: bool) -> Result<(), String> {
        let modules = std::mem::take(&mut self.fronts.imports);
        for module in modules {
            let dll = module.dll.to_ascii_lowercase();
            if !graphics
                && matches!(
                    dll.as_str(),
                    "d3d9.dll" | "dxgi.dll" | "d3d11.dll" | "dsound.dll"
                )
            {
                self.fronts.imports.push(module);
                continue;
            }
            for import in module.imports {
                let name = match import.name {
                    ImportName::Name { name, .. } => name,
                    ImportName::Ordinal(n) => format!("#{n}"),
                };
                let slot = self.process.image_base.0 + u64::from(import.iat_rva);
                let mut raw = [0; 8];
                self.machine
                    .vm
                    .memory
                    .read(slot, &mut raw)
                    .map_err(|e| format!("IAT: {e:?}"))?;
                let current = u64::from_le_bytes(raw);
                let native = self.fronts.ntdll.get(&name).copied();
                let original = if self
                    .machine
                    .vm
                    .memory
                    .page_permissions(current)
                    .is_some_and(|p| p.execute)
                {
                    Some(GuestVa(current))
                } else if dll == "ntdll.dll" {
                    native
                } else {
                    None
                };
                let Some(target) = self.win64_import(&dll, &name, original)? else {
                    continue;
                };
                let vm = &mut self.machine.vm;
                let page = GuestVa(slot & !4095);
                let perm = vm.memory.page_permissions(slot).ok_or("unmapped IAT")?;
                if !perm.write {
                    vm.protect(page, 4096, adv_machine::amd64::RW)
                        .map_err(|e| format!("IAT protection: {e:?}"))?;
                }
                let result = vm.memory.write(slot, &target.0.to_le_bytes());
                if !perm.write {
                    vm.protect(page, 4096, perm)
                        .map_err(|e| format!("IAT protection: {e:?}"))?;
                }
                result.map_err(|e| format!("IAT binding: {e:?}"))?;
            }
        }
        Ok(())
    }

    pub fn win64_import(
        &mut self,
        module: &str,
        name: &str,
        guest: Option<GuestVa>,
    ) -> Result<Option<GuestVa>, String> {
        let key = (module.to_ascii_lowercase(), name.to_owned());
        if let Some(&target) = self.fronts.bindings.get(&key) {
            return Ok(Some(target));
        }
        let module = key.0.as_str();
        let target = if name == "__wine_unix_call" && module == "ntdll.dll" {
            self.fronts.unix
        } else if matches!(
            module,
            "msvcrt.dll" | "ucrtbase.dll" | "ntdll.dll" | "kernel32.dll" | "kernelbase.dll"
        ) && let Some(body) = direct::lookup(name)
        {
            let executable = |p: &GuestVa| {
                self.machine
                    .vm
                    .memory
                    .page_permissions(p.0)
                    .is_some_and(|v| v.execute)
            };
            let fallback = guest.filter(executable).or_else(|| {
                let export = match name {
                    "EnterCriticalSection" => "RtlEnterCriticalSection",
                    "TryEnterCriticalSection" => "RtlTryEnterCriticalSection",
                    "LeaveCriticalSection" => "RtlLeaveCriticalSection",
                    "AcquireSRWLockExclusive" => "RtlAcquireSRWLockExclusive",
                    "ReleaseSRWLockExclusive" => "RtlReleaseSRWLockExclusive",
                    other => other,
                };
                self.fronts.ntdll.get(export).copied().filter(executable)
            });
            let fallback = match fallback {
                Some(entry) => entry,
                None if name == "memset" => {
                    // A bare CRT import can precede the Wine CRT. A byte loop
                    // preserves guest faults and preemption on a body decline.
                    let bytes = [
                        0x48, 0x89, 0xc8, // mov rax, rcx
                        0x4d, 0x85, 0xc0, 0x74, 10, // test r8,r8 / jz done
                        0x88, 0x11, 0x48, 0xff, 0xc1, // mov [rcx],dl / inc rcx
                        0x49, 0xff, 0xc8, 0x75, 0xf6, 0xc3, // dec r8 / jnz loop / ret
                    ];
                    let vm = &mut self.machine.vm;
                    let entry = vm
                        .allocate(Placement::TopDown, bytes.len() as u64)
                        .map_err(|e| format!("memset: {e:?}"))?;
                    vm.memory
                        .write(entry.0, &bytes)
                        .and_then(|_| vm.protect(entry, bytes.len() as u64, adv_machine::amd64::RX))
                        .map_err(|e| format!("memset: {e:?}"))?;
                    entry
                }
                None => return Ok(None),
            };
            self.register_direct(self.fronts.bindings.len() as u32, body, fallback)
                .map_err(|e| format!("{name}: {e:?}"))?
        } else if adv_dx::win64::lookup(module, name).is_some() {
            let owner = self.services.clone();
            self.register_dx(&owner, module, name)?
        } else if matches!(
            (module, name),
            (
                "d3d9.dll",
                "Direct3DCreate9"
                    | "Direct3DCreate9Ex"
                    | "IDirect3D9::CreateDevice"
                    | "IDirect3D9Ex::CreateDeviceEx"
            ) | ("dxgi.dll", "CreateDXGIFactory" | "CreateDXGIFactory1")
        ) || matches!(module, "d3d9.dll" | "dxgi.dll" | "d3d11.dll" | "dsound.dll")
            && name.rsplit_once("::").is_some_and(|(_, method)| {
                matches!(
                    method,
                    "AddRef" | "Release" | "GetAdapterCount" | "QueryInterface"
                )
            })
        {
            self.scalar_front(module, name)?
        } else {
            return Ok(guest);
        };
        if matches!(module, "d3d9.dll" | "dxgi.dll" | "d3d11.dll" | "dsound.dll") {
            self.fronts.methods.insert(target.0, key.clone());
        }
        self.fronts.bindings.insert(key, target);
        Ok(Some(target))
    }

    // A small number of factories and scalar IUnknown edges have only
    // registered host entries. Invoke those same implementations explicitly.
    fn scalar_front(&mut self, module: &str, name: &str) -> Result<GuestVa, String> {
        let owner = self.services.clone();
        let (id, count) = {
            let owner = &mut *owner.borrow_mut();
            owner
                .sys
                .thunks
                .publish(&mut owner.cpu, module, name)
                .map_err(|e| e.to_string())?;
            let id = owner
                .sys
                .thunks
                .published_index(module, name)
                .ok_or("missing DX binding")?;
            let thunk = owner.sys.thunks.get(id);
            if !thunk.implemented {
                return Err(format!("missing {module}!{name}"));
            }
            (id, thunk.f.conv.argc() as usize)
        };
        // The registered ABI decoders read scalar words from their service
        // CPU stack. These handlers are synchronous and share one call area
        // for the frame, GUID, output and optional presentation parameters.
        let scratch = match self.fronts.scalar_frame {
            Some(at) => at,
            None => {
                let owner = &mut *owner.borrow_mut();
                let at = owner
                    .sys
                    .vm
                    .alloc(&mut owner.cpu, 160, Prot::RW)
                    .map_err(|e| e.to_string())?;
                self.fronts.scalar_frame = Some(at);
                at
            }
        };
        let device = matches!(
            name,
            "IDirect3D9::CreateDevice" | "IDirect3D9Ex::CreateDeviceEx"
        );
        let iid = if name.starts_with("CreateDXGIFactory") {
            Some(0)
        } else if name.ends_with("::QueryInterface") {
            Some(1)
        } else {
            None
        };
        let invalid = match module {
            "d3d9.dll" => 0x8876086cu64,
            "dxgi.dll" => 0x887a0001,
            _ => 0x80070057,
        };
        self.register_host_thunk(id, move |call| {
            let mut owner = owner.borrow_mut();
            let context = owner.sys.current;
            let mut env = super::service_env(&mut owner, context);
            let mut incoming = call.arguments(Callee::Function, None);
            let mut regs = [0u64; 8];
            for reg in &mut regs[..count] {
                let Ok(value) = incoming.next() else {
                    return call
                        .finish(Some(ReturnValue::Rax(invalid)))
                        .map_err(|e| format!("DX response: {e:?}"));
                };
                *reg = value;
            }
            let mut args = regs[..count].iter().map(|&v| v as u32).collect::<Vec<_>>();
            let reject = |call: adv_abi::guest::ms_x64::Invocation<'_>| {
                call.finish(Some(ReturnValue::Rax(invalid)))
                    .map_err(|e| format!("factory refusal: {e:?}"))
            };
            let mut guid = [0; 16];
            let valid_iid = iid.is_none_or(|i| call.space.read(regs[i], &mut guid).is_ok());
            if count > 1
                && call
                    .space
                    .write(regs[count - 1], &0u64.to_le_bytes())
                    .is_err()
            {
                return reject(call);
            }
            if !valid_iid {
                return reject(call);
            }
            let mut params = [0; 64];
            if device {
                // D3DPRESENT_PARAMETERS has seven DWORDs, alignment padding,
                // an HWND, and six DWORDs. Only the HWND changes width.
                if call.space.read(regs[5], &mut params).is_err()
                    || call
                        .space
                        .check(regs[5], 64, adv_cpu::amd64::Access::Write)
                        .is_err()
                {
                    return reject(call);
                }
                let pp = scratch + 72;
                env.cpu
                    .write(pp, &params[..28])
                    .map_err(|e| e.to_string())?;
                env.cpu
                    .write(pp + 28, &params[32..36])
                    .map_err(|e| e.to_string())?;
                env.cpu
                    .write(pp + 32, &params[40..])
                    .map_err(|e| e.to_string())?;
                args[5] = pp;
                if count == 8 && regs[6] != 0 {
                    let mut mode = [0; 24];
                    if call.space.read(regs[6], &mut mode).is_err() {
                        return reject(call);
                    }
                    env.cpu
                        .write(scratch + 128, &mode)
                        .map_err(|e| e.to_string())?;
                    args[6] = scratch + 128;
                }
            }
            if count > 1 {
                env.cpu
                    .write_u32(scratch + 16, 0)
                    .map_err(|e| e.to_string())?;
                if let Some(i) = iid {
                    env.cpu.write(scratch, &guid).map_err(|e| e.to_string())?;
                    args[i] = scratch;
                }
                args[count - 1] = scratch + 16;
            }
            let stack = scratch + 32;
            for (index, &value) in args.iter().enumerate() {
                env.cpu
                    .write_u32(stack + 4 + index as u32 * 4, value)
                    .map_err(|e| e.to_string())?;
            }
            let previous = env.cpu.reg(Reg::Esp);
            env.cpu.set_reg(Reg::Esp, stack);
            let result = env.invoke_host_u32(id, args, |_, result| {
                adv_machine::Outcome::Return(result.value())
            });
            env.cpu.set_reg(Reg::Esp, previous);
            if count > 1 {
                let ptr = env.cpu.read_u32(scratch + 16).map_err(|e| e.to_string())?;
                call.space
                    .write(regs[count - 1], &u64::from(ptr).to_le_bytes())
                    .map_err(|e| format!("interface: {e:?}"))?;
            }
            let value = match thunks::service_result(&mut env, result) {
                adv_machine::Outcome::Return(value) => value,
                adv_machine::Outcome::Fail(e) => return Err(e),
                _ => return Err("unexpected DX factory continuation".into()),
            };
            if device && value == 0 {
                let pp = scratch + 72;
                env.cpu
                    .read(pp, &mut params[..28])
                    .map_err(|e| e.to_string())?;
                env.cpu
                    .read(pp + 28, &mut params[32..36])
                    .map_err(|e| e.to_string())?;
                params[36..40].fill(0);
                env.cpu
                    .read(pp + 32, &mut params[40..])
                    .map_err(|e| e.to_string())?;
                call.space
                    .write(regs[5], &params)
                    .map_err(|e| format!("presentation parameters: {e:?}"))?;
            }
            call.finish(Some(ReturnValue::Rax(value.into())))
                .map_err(|e| format!("factory return: {e:?}"))
        })
        .map_err(|e| format!("factory binding: {e:?}"))
    }

    pub(super) fn handle_thunk(&mut self, id: u32) -> Result<bool, String> {
        let entry = self.machine.state.rip - 1;
        // Native bodies can write directly into the sparse memory. Run the
        // guest implementation when a destination needs view store traps.
        let regs = &self.machine.state.regs;
        if let Some(&guest) = self.fronts.direct.get(&entry)
            && self.process.tracks_store(regs[1], regs[8].max(40))
        {
            self.machine.state.rip = guest.0;
            return Ok(true);
        }
        if entry == self.fronts.register.0 {
            let r = self.machine.state.regs;
            self.machine.state.regs[0] = u64::from(adv_nt::dispatch::amd64::win32k::register(
                &mut self.services.borrow_mut().ext,
                r[7],
                r[2] as u32,
                r[1],
                r[8] as u32,
            ));
            return Ok(true);
        }
        if entry == self.fronts.callback.0 {
            let callback = self
                .fronts
                .ntdll
                .get("KiUserCallbackDispatcher")
                .ok_or(adv_nt::status::NOT_SUPPORTED)
                .and_then(|&dispatcher| {
                    adv_nt::dispatch::amd64::win32k::Callback::start(
                        &mut self.machine,
                        &mut self.thread,
                        dispatcher,
                    )
                });
            match callback {
                Ok(callback) => self.threads[self.current].callbacks.push(callback),
                Err(e) => self.machine.state.regs[0] = e.into(),
            }
            return Ok(true);
        }
        if entry == self.fronts.unix.0 {
            self.unix_call()?;
            return Ok(true);
        }
        if entry == self.fronts.returned.0 {
            let (call, pc) = self.threads[self.current]
                .unix
                .pop()
                .ok_or("unexpected Unix return")?;
            call.resume(&mut self.machine, pc)
                .map_err(|e| format!("Unix return: {e:?}"))?;
            return Ok(true);
        }
        let mut pending = if let Some((module, name)) = self.fronts.methods.get(&entry).cloned() {
            match self.prepare_front(&module, &name) {
                Ok(call) => Some(call),
                Err(hr) => {
                    self.machine.state.regs[0] = hr.into();
                    return Ok(true);
                }
            }
        } else {
            None
        };
        let dispatched = self.machine.dispatch_host_call(id);
        if let Some(call) = &mut pending {
            call.restore_stack(&mut self.machine);
        }
        if !matches!(dispatched, Ok(true)) {
            if let Some(call) = pending {
                self.cancel_front(call);
            }
            return dispatched;
        }
        let blocked = self
            .services
            .borrow_mut()
            .ext
            .try_get_mut::<thunks::FrontWait>()
            .and_then(|v| v.0.take());
        if let Some((wait, then)) = blocked {
            // The front returns its HRESULT after the GPU event. Leave the
            // native RET in the thunk to pop the caller's own return slot.
            self.machine.state.rip = entry + 1;
            self.threads[self.current].front = pending;
            self.threads[self.current].wait(wait, then, id);
            return Ok(true);
        }
        if let Some(call) = pending {
            self.finish_front(call);
        }
        Ok(true)
    }

    fn publish_interface(&mut self, key: u32) -> Result<GuestVa, String> {
        use adv_machine::layout::{THUNK_BASE, THUNK_STRIDE};
        let table = self
            .services
            .borrow()
            .cpu
            .read_u32(key)
            .map_err(|e| e.to_string())?;
        let vtable = if let Some(&vtable) = self.fronts.tables.get(&table) {
            vtable
        } else {
            let mut entries = Vec::new();
            {
                let owner = self.services.borrow();
                let mut at = table;
                while let Ok(addr) = owner.cpu.read_u32(at) {
                    let Some(offset) = addr.checked_sub(THUNK_BASE) else {
                        break;
                    };
                    let id = offset / THUNK_STRIDE;
                    if !offset.is_multiple_of(THUNK_STRIDE) || id >= owner.sys.thunks.len() {
                        break;
                    }
                    let thunk = owner.sys.thunks.get(id);
                    if !thunk.name.contains("::")
                        || !entries.is_empty() && thunk.name.ends_with("::QueryInterface")
                    {
                        break;
                    }
                    entries.push((thunk.module.clone(), thunk.name.clone()));
                    at += 4;
                }
            }
            let Some((module, _)) = entries.first() else {
                return Err("unregistered COM vtable".into());
            };
            let mut methods = Vec::new();
            for (dll, name) in &entries {
                let method = if let Some(method) = self.win64_import(dll, name, None)? {
                    method
                } else if let Some(entry) = self.fronts.unsupported {
                    entry
                } else {
                    let entry = self
                        .register_host_thunk(u32::MAX, |call| {
                            call.finish(Some(ReturnValue::Rax(0x80004001)))
                                .map_err(|e| format!("unsupported COM method: {e:?}"))
                        })
                        .map_err(|e| format!("COM method: {e:?}"))?;
                    self.fronts.unsupported = Some(entry);
                    entry
                };
                methods.extend_from_slice(&method.0.to_le_bytes());
            }
            let vm = &mut self.machine.vm;
            let vtable = vm
                .allocate(Placement::TopDown, methods.len() as u64)
                .map_err(|e| format!("vtable: {e:?}"))?;
            vm.memory
                .write(vtable.0, &methods)
                .map_err(|e| format!("vtable: {e:?}"))?;
            self.bind_refcounts(module, vtable)
                .map_err(|e| format!("refcounts: {e:?}"))?;
            self.fronts.tables.insert(table, vtable);
            vtable
        };
        let owner = self.services.borrow();
        let heaps = owner.ext.get::<adv_os::Heaps>();
        let vm = &mut self.machine.vm;
        self.fronts
            .com
            .publish(vm, key, vtable, |id| heaps.owner(&owner.cpu, id).is_some())
            .map_err(|e| format!("COM header: {e:?}"))
    }
}
