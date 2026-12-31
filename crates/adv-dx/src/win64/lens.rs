//! Temporary mirror/pixel lens and caller-memory plumbing (removed in Commit 2).
use super::realm::{MIRROR, MirrorOp, POOL, Realm};
use super::{Call, Host, fault};
use adv_abi::guest::ms_x64::Gpr;
use adv_abi::{Env, Outcome};
use adv_cpu::amd64::{Access, GuestAddressSpace, MemoryError};
use adv_cpu::backend::{
    ArchitecturalState, CounterStorage, FilePage, FpuEnvironment, FpuEnvironmentError, Guest,
    HostAccess, MemFault, PageLockError, Pinned, Prot, ReadOnlyFileView, Reg, SharedRegion,
    StateError,
};
use adv_machine::Ext;
use std::cell::RefCell;
use std::rc::Rc;

/// Addresses where caller-owned DirectDraw pixels appear in the narrow view.
const PIXELS: u32 = 0xb000_0000;

/// The address space of a call's process while its handler runs.
pub type CallerMemory = Rc<RefCell<GuestAddressSpace>>;

/// Temporary per-process state for `caller_memory` and `call_guest`.
#[derive(Default)]
pub(super) struct StorageState {
    pub(super) rsp: u64,
    pub(super) guest: Option<GuestCall>,
    pub(super) spare: Option<CallerMemory>,
    pub(super) caller: Option<CallerMemory>,
}

pub(super) struct GuestCall {
    pub(super) code: u64,
    pub(super) argument: u64,
    pub(super) rsp: u64,
}

pub enum GuestArgument<'a> {
    Value(u64),
    Record(&'a [u64]),
}

/// A call whose full-width target and argument are in [`StorageState::guest`].
pub(super) const GUEST_CALL: u32 = u32::MAX - 1;

/// The caller's address space, while a handler has the machine.
pub fn caller_memory(ext: &Ext) -> Option<CallerMemory> {
    ext.try_get::<StorageState>()?.caller.clone()
}

/// Call a Windows function from a handler with storage access.
pub fn call_guest(
    env: &mut Env<'_>,
    code: u64,
    argument: GuestArgument<'_>,
    then: impl FnOnce(&mut Env<'_>, u32, u64) -> Outcome + 'static,
) -> Outcome {
    let state = env.ext.get_mut::<StorageState>();
    let mut rsp = state.rsp;
    let argument = match argument {
        GuestArgument::Value(value) => value,
        GuestArgument::Record(words) => {
            let bytes = bytemuck::cast_slice(words);
            let Some(at) = rsp.checked_sub(bytes.len() as u64) else {
                return fault(MemoryError::AddressOverflow);
            };
            rsp = at & !15;
            let space = state.caller.as_ref().unwrap();
            if let Err(error) = space.borrow_mut().write(rsp, bytes) {
                return fault(error);
            }
            rsp
        }
    };
    state.guest = Some(GuestCall {
        code,
        argument,
        rsp,
    });
    Outcome::call(GUEST_CALL, [], move |env, result| {
        then(env, result.value(), argument)
    })
}

struct Lending<'a> {
    host: &'a mut dyn Host,
    realm: &'a Realm,
    space: CallerMemory,
    seeing: bool,
}

impl<'a> Lending<'a> {
    fn new(host: &'a mut dyn Host, realm: &'a Realm) -> Self {
        let rsp = host.invocation().state.regs[Gpr::Rsp as usize];
        let state = host.env().ext.get_or_default::<StorageState>();
        state.rsp = rsp;
        let space = state
            .spare
            .take()
            .unwrap_or_else(|| Rc::new(RefCell::new(GuestAddressSpace::new(0))));
        state.caller = Some(space.clone());
        std::mem::swap(host.invocation().space, &mut *space.borrow_mut());
        Self {
            host,
            realm,
            space,
            seeing: realm.seeing.replace(true),
        }
    }
}

impl Drop for Lending<'_> {
    fn drop(&mut self) {
        self.realm.seeing.set(self.seeing);
        std::mem::swap(self.host.invocation().space, &mut *self.space.borrow_mut());
        let state = self.host.env().ext.get_mut::<StorageState>();
        state.spare = state.caller.take();
    }
}

/// Run `body` with the storage in reach that the caller has mapped, if it has any.
pub(crate) fn beside_storage<T>(call: &mut Call<'_>, body: impl FnOnce(&mut Env<'_>) -> T) -> T {
    if super::realm::is_lending(call.env().ext) {
        with_storage(call, body)
    } else {
        body(&mut call.env())
    }
}

/// Run `body` with the storage in reach that the caller has mapped, and with [`caller_memory`].
pub(crate) fn with_storage<T>(call: &mut Call<'_>, body: impl FnOnce(&mut Env<'_>) -> T) -> T {
    let (realm, thunk) = {
        let env = call.env();
        (env.ext.get::<Rc<Realm>>().clone(), env.thunk)
    };
    let mut lending = Lending::new(call.host, &realm);
    let Lending { host, space, .. } = &mut lending;
    let env = host.env();
    let mut lens = Lens {
        inner: env.cpu,
        space,
        realm: &realm,
    };
    body(&mut Env {
        context: env.context,
        cpu: &mut lens,
        sys: env.sys,
        ext: env.ext,
        thunk,
    })
}

/// Narrow CPU view that maps `MIRROR` loans and DirectDraw `Pixels` into `space`.
struct Lens<'a> {
    inner: &'a mut dyn Guest,
    space: &'a RefCell<GuestAddressSpace>,
    realm: &'a Realm,
}

impl Lens<'_> {
    fn pixel_range(&self, addr: u32, len: usize) -> Option<Result<u64, ()>> {
        if !(PIXELS..POOL).contains(&addr) {
            return None;
        }
        let Some((wide, avail)) = self.realm.pixels.borrow().find(addr) else {
            return Some(Err(()));
        };
        if len > avail as usize {
            return Some(Err(()));
        }
        Some(Ok(wide))
    }

    fn lent(&self, addr: u32, len: usize) -> Option<u64> {
        let end = u64::from(addr).checked_add(len as u64)?;
        let range = u64::from(addr)..end;
        let lent = self.realm.lent.borrow();
        lent.iter()
            .any(|l| {
                let r = l.range();
                range.start >= r.start && range.end <= r.end
            })
            .then_some(MIRROR + u64::from(addr))
    }

    fn fault(addr: u32, len: usize) -> MemFault {
        MemFault {
            addr,
            len: len.min(u32::MAX as usize) as u32,
        }
    }
}

impl Guest for Lens<'_> {
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), MemFault> {
        if let Some(res) = self.pixel_range(addr, out.len()) {
            let wide = res.map_err(|()| Self::fault(addr, out.len()))?;
            return self
                .space
                .borrow()
                .read(wide, out)
                .map_err(|_| Self::fault(addr, out.len()));
        }
        if let Some(wide) = self.lent(addr, out.len()) {
            return self
                .space
                .borrow()
                .read(wide, out)
                .map_err(|_| Self::fault(addr, out.len()));
        }
        self.inner.read(addr, out)
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), MemFault> {
        if let Some(res) = self.pixel_range(addr, data.len()) {
            let wide = res.map_err(|()| Self::fault(addr, data.len()))?;
            return self
                .space
                .borrow_mut()
                .write(wide, data)
                .map_err(|_| Self::fault(addr, data.len()));
        }
        if let Some(wide) = self.lent(addr, data.len()) {
            return self
                .space
                .borrow_mut()
                .write(wide, data)
                .map_err(|_| Self::fault(addr, data.len()));
        }
        self.inner.write(addr, data)
    }

    fn accessible(&self, addr: u32, len: u32, prot: Prot) -> bool {
        let len_usize = len as usize;
        if let Some(res) = self.pixel_range(addr, len_usize) {
            let Ok(wide) = res else {
                return false;
            };
            let access = if prot.contains(Prot::WRITE) {
                Access::Write
            } else if prot.contains(Prot::EXEC) {
                Access::Execute
            } else {
                Access::Read
            };
            return self.space.borrow().check(wide, len_usize, access).is_ok();
        }
        if let Some(wide) = self.lent(addr, len_usize) {
            let access = if prot.contains(Prot::WRITE) {
                Access::Write
            } else if prot.contains(Prot::EXEC) {
                Access::Execute
            } else {
                Access::Read
            };
            return self.space.borrow().check(wide, len_usize, access).is_ok();
        }
        self.inner.accessible(addr, len, prot)
    }

    fn shared_bytes(&self, addr: u32, len: usize) -> Option<&[u8]> {
        if (PIXELS..POOL).contains(&addr) || self.lent(addr, len).is_some() {
            return None;
        }
        self.inner.shared_bytes(addr, len)
    }

    fn writable_bytes(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        if (PIXELS..POOL).contains(&addr) || self.lent(addr, len).is_some() {
            return None;
        }
        self.inner.writable_bytes(addr, len)
    }

    fn map(&mut self, addr: u32, size: u32, prot: Prot) -> Result<(), MemFault> {
        let op = self.realm.mirroring.replace(MirrorOp::None);
        let fault = MemFault { addr, len: size };
        match op {
            MirrorOp::None => self.inner.map(addr, size, prot),
            MirrorOp::MapOnly => self
                .realm
                .map_mirror(&mut self.space.borrow_mut(), addr, size)
                .map_err(|_| fault),
            MirrorOp::MapAndCopyIn => {
                let mut space = self.space.borrow_mut();
                self.realm
                    .map_mirror(&mut space, addr, size)
                    .map_err(|_| fault)?;
                if let Some(src) = self.inner.shared_bytes(addr, size as usize) {
                    return space
                        .write(MIRROR + u64::from(addr), src)
                        .map_err(|_| fault);
                }
                let mut buf = [0u8; 65536];
                let mut offset = 0usize;
                let total = size as usize;
                while offset < total {
                    let n = (total - offset).min(buf.len());
                    let chunk = &mut buf[..n];
                    self.inner.read(addr + offset as u32, chunk)?;
                    space
                        .write(MIRROR + u64::from(addr) + offset as u64, chunk)
                        .map_err(|_| fault)?;
                    offset += n;
                }
                Ok(())
            }
            MirrorOp::CopyOut => {
                if let Some(dst) = self.inner.writable_bytes(addr, size as usize) {
                    return self
                        .space
                        .borrow()
                        .read(MIRROR + u64::from(addr), dst)
                        .map_err(|_| fault);
                }
                let mut bytes = vec![0u8; size as usize];
                self.space
                    .borrow()
                    .read(MIRROR + u64::from(addr), &mut bytes)
                    .map_err(|_| fault)?;
                self.inner.write(addr, &bytes)
            }
        }
    }

    fn protect(&mut self, addr: u32, size: u32, prot: Prot) -> Result<(), MemFault> {
        self.inner.protect(addr, size, prot)
    }
    fn unmap(&mut self, addr: u32, size: u32) -> Result<(), MemFault> {
        self.inner.unmap(addr, size)
    }
    fn reg(&self, r: Reg) -> u32 {
        self.inner.reg(r)
    }
    fn set_reg(&mut self, r: Reg, v: u32) {
        self.inner.set_reg(r, v);
    }
    fn debug_registers(&self) -> [u32; 6] {
        self.inner.debug_registers()
    }
    fn set_debug_registers(&mut self, regs: [u32; 6]) {
        self.inner.set_debug_registers(regs);
    }
    fn wants_code_images(&self) -> bool {
        self.inner.wants_code_images()
    }
    fn register_code_image(&mut self, image: adv_cpu::AotImage) {
        self.inner.register_code_image(image);
    }
    fn quiesce_memory(&mut self) {
        self.inner.quiesce_memory();
    }
    fn take_clock_read(&mut self) -> bool {
        self.inner.take_clock_read()
    }
    fn lock_pages(&mut self, addr: u32, len: u32) -> Result<(), PageLockError> {
        self.inner.lock_pages(addr, len)
    }
    fn unlock_pages(&mut self, addr: u32, len: u32) -> Result<(), PageLockError> {
        self.inner.unlock_pages(addr, len)
    }
    fn has_locked_pages(&self, addr: u32, len: u32) -> bool {
        self.inner.has_locked_pages(addr, len)
    }
    fn retire_locked_pages(&mut self) -> Result<(), PageLockError> {
        self.inner.retire_locked_pages()
    }
    fn capture_architecture(&mut self) -> Result<ArchitecturalState, StateError> {
        self.inner.capture_architecture()
    }
    fn restore_architecture(&mut self, state: &ArchitecturalState) -> Result<(), StateError> {
        self.inner.restore_architecture(state)
    }
    fn fpu_environment(&mut self) -> Result<FpuEnvironment, FpuEnvironmentError> {
        self.inner.fpu_environment()
    }
    fn set_fpu_environment(
        &mut self,
        environment: FpuEnvironment,
    ) -> Result<(), FpuEnvironmentError> {
        self.inner.set_fpu_environment(environment)
    }
    fn last_indirect_branch(&self) -> Option<adv_cpu::IndirectBranch> {
        self.inner.last_indirect_branch()
    }
    fn cpuid_features(&self) -> u32 {
        self.inner.cpuid_features()
    }
    fn push_f32(&mut self, value: f32) {
        self.inner.push_f32(value);
    }
    fn push_f64(&mut self, value: f64) {
        self.inner.push_f64(value);
    }
    fn pop_f64(&mut self) -> Option<f64> {
        self.inner.pop_f64()
    }
    fn map_shared_audio(&mut self, addr: u32, len: u32) -> Result<SharedRegion, MemFault> {
        self.inner.map_shared_audio(addr, len)
    }
    fn map_shared_counters(
        &mut self,
        addr: u32,
        len: u32,
    ) -> Result<Rc<dyn CounterStorage>, MemFault> {
        self.inner.map_shared_counters(addr, len)
    }
    fn map_file_pages(
        &mut self,
        addr: u32,
        pages: &[Rc<FilePage>],
        prot: Prot,
        copy_on_write: bool,
    ) -> Result<(), MemFault> {
        self.inner.map_file_pages(addr, pages, prot, copy_on_write)
    }
    fn file_page_copy_on_write(&self, addr: u32) -> Option<bool> {
        self.inner.file_page_copy_on_write(addr)
    }
    fn private_copy_epoch(&self) -> Option<u64> {
        self.inner.private_copy_epoch()
    }
    fn map_private_copy_pages(
        &mut self,
        addr: u32,
        bytes: &[u8],
        prot: Prot,
    ) -> Result<(), MemFault> {
        self.inner.map_private_copy_pages(addr, bytes, prot)
    }
    fn privatize_copy_pages(&mut self, addr: u32, len: u32) -> Result<(), MemFault> {
        self.inner.privatize_copy_pages(addr, len)
    }
    fn attach_memory(&self) -> Result<(), String> {
        self.inner.attach_memory()
    }
    fn still_pinned(&self, pinned: &Pinned) -> bool {
        self.inner.still_pinned(pinned)
    }
    fn host_access(&self) -> HostAccess {
        self.inner.host_access()
    }
    fn read_only_file_view(&self, addr: u32, len: usize) -> Option<ReadOnlyFileView> {
        self.inner.read_only_file_view(addr, len)
    }
    fn next_mapped_page(&self, addr: u32, limit: u64) -> Result<Option<u32>, MemFault> {
        self.inner.next_mapped_page(addr, limit)
    }
}
