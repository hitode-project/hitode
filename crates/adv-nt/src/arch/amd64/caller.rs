//! The AMD64 caller of a system call: its host services, without a second
//! machine. Bodies written once over [`crate::host::Host`] run against
//! [`NtVm`], which is the process's own memory.

use adv_cpu::backend::{CounterStorage, Guest, Prot, SharedRegion};
use adv_cpu::{GuestMem, MemFault64};
use adv_machine::amd64::Vm64;
use adv_machine::sched::Handle;
use adv_machine::{CtxId, Ext, GuestVm, ServiceEnv, ServiceOutcome, Services, WakePriority};
use std::rc::Rc;

use super::{Action, file::FileWrite};
use crate::host::{Caller, Direct};
use crate::process::amd64::Process64;
use crate::protocol::Request;
use crate::status::{self, Error};

/// The calling thread and the host services of its process.
pub struct NtCtx<'a> {
    pub context: CtxId,
    pub services: &'a mut Services,
    pub ext: &'a mut Ext,
}

impl Caller for NtCtx<'_> {
    type World = Direct;

    fn context(&self) -> CtxId {
        self.context
    }
    fn ext(&self) -> &Ext {
        self.ext
    }
    fn ext_mut(&mut self) -> &mut Ext {
        self.ext
    }
    fn services(&self) -> &Services {
        self.services
    }
    fn services_mut(&mut self) -> &mut Services {
        self.services
    }
    fn ext_and_guest(&mut self) -> (&mut Ext, Option<&mut dyn Guest>) {
        (self.ext, None)
    }
    fn observed(&self) -> bool {
        crate::host::observed(self.services)
    }
    fn signal_event(
        &mut self,
        event: Handle,
        priority: WakePriority,
        signaler: Option<CtxId>,
    ) -> bool {
        self.services.set_event_object(event, priority, signaler)
    }
}

impl NtCtx<'_> {
    /// Makes a server request with no data either way.
    pub(crate) fn request<R: Request>(&mut self, request: &mut R) -> Result<R::Reply, Error> {
        crate::information::ask(self, request)
    }

    /// Runs `body` with the process's memory at hand.
    pub(crate) fn within<R>(
        &mut self,
        process: &mut Process64,
        vm: &mut Vm64,
        body: impl FnOnce(&mut ServiceEnv<'_>) -> R,
    ) -> R {
        body(&mut ServiceEnv {
            context: self.context,
            vm: &mut NtVm { process, vm },
            services: self.services,
            ext: self.ext,
            thunk: 0,
        })
    }

    /// Runs a system call body, or the continuation of one, and makes the
    /// file bytes it wrote visible in the process's views.
    pub fn run(
        &mut self,
        process: &mut Process64,
        vm: &mut Vm64,
        body: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome,
    ) -> ServiceOutcome {
        let outcome = self.within(process, vm, body);
        let written = self.ext.try_get_mut::<Option<FileWrite>>();
        if let Some(write) = written.and_then(Option::take)
            && let Err(code) =
                process.update_views(&mut vm.memory, write.id, write.offset, &write.bytes)
        {
            return ServiceOutcome::Return(code);
        }
        outcome
    }
}

/// What the thread of a body that ended with `outcome` does next. Its status
/// is still an error here, so that callers can use `?`.
pub(super) fn settle(context: CtxId, outcome: ServiceOutcome) -> Result<Action, Error> {
    match outcome {
        ServiceOutcome::Return(code) => {
            status::check(code)?;
            Ok(Action::Resume)
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Ok(Action::Wait(wait, then, allow_time_skip)),
        ServiceOutcome::ExitThread(code) => Ok(Action::ExitThread(context, code)),
        ServiceOutcome::Fail(reason) => Err(Error::Unsupported(reason)),
        _ => Err(Error::Unsupported("unsupported continuation".into())),
    }
}

/// A process's memory as host services use it: every store also reaches the
/// other views of the file it changes.
struct NtVm<'a> {
    process: &'a mut Process64,
    vm: &'a mut Vm64,
}

fn fault(addr: u64, len: usize) -> MemFault64 {
    MemFault64 {
        addr,
        len: len as u64,
    }
}

impl GuestMem for NtVm<'_> {
    fn ptr_width(&self) -> u8 {
        8
    }

    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemFault64> {
        GuestMem::read(&self.vm.memory, addr, out)
    }

    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault64> {
        self.process
            .write_guest(&mut self.vm.memory, addr, data)
            .map_err(|_| fault(addr, data.len()))
    }

    fn accessible(&self, addr: u64, len: usize, prot: Prot) -> bool {
        GuestMem::accessible(&self.vm.memory, addr, len, prot)
    }

    fn copy(&mut self, src: u64, dst: u64, len: usize) -> Result<(), MemFault64> {
        let mut bytes = vec![0; len];
        self.read(src, &mut bytes)?;
        self.write(dst, &bytes)
    }

    fn fill(&mut self, addr: u64, byte: u8, len: usize) -> Result<(), MemFault64> {
        self.write(addr, &vec![byte; len])
    }

    fn shared_bytes(&self, addr: u64, len: usize) -> Option<&[u8]> {
        self.vm.memory.shared_bytes(addr, len)
    }

    fn writable_bytes(&mut self, addr: u64, len: usize) -> Option<&mut [u8]> {
        if self.process.tracks_store(addr, len as u64) {
            return None;
        }
        self.vm.memory.writable_bytes(addr, len)
    }
}

impl GuestVm for NtVm<'_> {
    fn mem(&self) -> &dyn GuestMem {
        self
    }

    fn mem_mut(&mut self) -> &mut dyn GuestMem {
        self
    }

    fn alloc_storage(&mut self, bytes: u32, align: u32) -> Result<u64, MemFault64> {
        self.vm.alloc_storage(bytes, align)
    }

    fn free_storage(&mut self, addr: u64) {
        self.vm.free_storage(addr);
    }

    fn alloc_low(&mut self, bytes: u32) -> Result<u32, MemFault64> {
        self.vm.alloc_low(bytes)
    }

    fn map_shared_audio_region(&mut self, bytes: u32) -> Result<(u64, SharedRegion), MemFault64> {
        self.vm.map_shared_audio_region(bytes)
    }

    fn map_shared_counter_slab(
        &mut self,
        bytes: u32,
    ) -> Result<(u64, Rc<dyn CounterStorage>), MemFault64> {
        self.vm.map_shared_counter_slab(bytes)
    }
}
