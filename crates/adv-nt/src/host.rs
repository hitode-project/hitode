//! What a system call body needs from the machine of its caller.
//!
//! A body that serves both architectures is written once over [`Host`] and
//! takes its argument slots as `u64`. [`Env`] is an i386 caller in a
//! [`adv_machine::Machine`]; [`ServiceEnv`] is one whose owner holds the host
//! services directly, as AMD64 processes do. Guest addresses are 64-bit for
//! both, and structures with pointers follow [`Host::pointer`].

use adv_cpu::backend::{Guest, Prot};
use adv_machine::sched::Handle;
use adv_machine::{
    CtxId, Env, Ext, Outcome, Resume, ServiceEnv, ServiceOutcome, Services, Wait, WakePriority,
};

use crate::status::{self, Error, Status};
use crate::sync::UserApc;

/// A result a system call can finish with, whichever machine runs it.
pub trait Answer {
    fn status(code: Status) -> Self;
    fn fail(reason: String) -> Self;
    fn exit_thread(code: u32) -> Self;
    /// Whether the call finishes now.
    fn returns(&self) -> bool;
}

impl Answer for Outcome {
    fn status(code: Status) -> Self {
        Outcome::Return(code)
    }
    fn fail(reason: String) -> Self {
        Outcome::Fail(reason)
    }
    fn exit_thread(code: u32) -> Self {
        Outcome::ExitThread(code)
    }
    fn returns(&self) -> bool {
        matches!(self, Outcome::Return(_))
    }
}

impl Answer for ServiceOutcome {
    fn status(code: Status) -> Self {
        ServiceOutcome::Return(code)
    }
    fn fail(reason: String) -> Self {
        ServiceOutcome::Fail(reason)
    }
    fn exit_thread(code: u32) -> Self {
        ServiceOutcome::ExitThread(code)
    }
    fn returns(&self) -> bool {
        matches!(self, ServiceOutcome::Return(_))
    }
}

/// How one kind of owner runs continuations.
pub trait World: Sized + 'static {
    type Env<'a>: Host<World = Self>;
    type Outcome: Answer;

    /// Blocks until `wait` ends. The clock may skip to the end of a plain sleep,
    /// and to the deadline of any wait that is `timed`.
    fn block(
        wait: Wait,
        timed: bool,
        then: impl for<'a, 'b> FnOnce(&'b mut Self::Env<'a>, Resume) -> Self::Outcome + 'static,
    ) -> Self::Outcome;
}

/// The outcome of a body run for `H`.
pub type Reply<H> = <<H as Caller>::World as World>::Outcome;
/// The environment a continuation of `H` runs in.
pub type At<'a, H> = <<H as Caller>::World as World>::Env<'a>;

/// i386 processes in a [`adv_machine::Machine`].
pub struct Machine32;
/// Owners that hold [`Services`] themselves.
pub struct Direct;

impl World for Machine32 {
    type Env<'a> = Env<'a>;
    type Outcome = Outcome;

    fn block(
        wait: Wait,
        timed: bool,
        then: impl for<'a, 'b> FnOnce(&'b mut Env<'a>, Resume) -> Outcome + 'static,
    ) -> Outcome {
        if timed {
            Outcome::block_timed(wait, then)
        } else {
            Outcome::block(wait, then)
        }
    }
}

impl World for Direct {
    type Env<'a> = ServiceEnv<'a>;
    type Outcome = ServiceOutcome;

    fn block(
        wait: Wait,
        timed: bool,
        then: impl for<'a, 'b> FnOnce(&'b mut ServiceEnv<'a>, Resume) -> ServiceOutcome + 'static,
    ) -> ServiceOutcome {
        if timed {
            ServiceOutcome::block_timed(wait, then)
        } else {
            ServiceOutcome::block(wait, then)
        }
    }
}

/// The calling thread and its owner's host services.
pub trait Caller {
    type World: World;

    fn context(&self) -> CtxId;
    fn ext(&self) -> &Ext;
    fn ext_mut(&mut self) -> &mut Ext;
    fn services(&self) -> &Services;
    fn services_mut(&mut self) -> &mut Services;
    /// The extensions with the i386 backend a server step may touch.
    fn ext_and_guest(&mut self) -> (&mut Ext, Option<&mut dyn Guest>);
    /// Whether host calls are being observed (EXEC-CALL-1).
    fn observed(&self) -> bool;
    /// Signals a machine event on behalf of `signaler`.
    fn signal_event(
        &mut self,
        event: Handle,
        priority: WakePriority,
        signaler: Option<CtxId>,
    ) -> bool;

    fn set_event(&mut self, event: Handle) -> bool {
        self.signal_event(event, WakePriority::Normal, None)
    }

    /// Notes that the call queued a notification its caller may take later,
    /// so the woken thread need not run at once.
    fn note_queued_notification(&mut self) {}

    /// The context to name as the signaler while schedules are traced.
    fn signaler(&self) -> Option<CtxId> {
        self.services()
            .schedule_trace
            .enabled()
            .then_some(self.context())
    }
}

/// A caller whose guest memory is at hand.
pub trait Host: Caller {
    /// Runs `then` here, as a continuation of this call would run.
    fn go_on<R>(&mut self, then: impl for<'a, 'b> FnOnce(&'b mut At<'a, Self>) -> R) -> R
    where
        Self: Sized;
    /// Whether the caller's pointers are 64 bits wide.
    fn is_64(&self) -> bool;
    fn load(&self, address: u64, out: &mut [u8]) -> Result<(), Status>;
    fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Status>;
    fn accessible(&self, address: u64, length: u32, protection: Prot) -> bool;
    fn shared_bytes(&self, address: u64, length: usize) -> Option<&[u8]>;
    fn writable_bytes(&mut self, address: u64, length: usize) -> Option<&mut [u8]>;

    /// The CPUID leaf 1 feature bits (EDX) the guest sees.
    fn cpuid_features(&self) -> u32;

    /// Wakes the waiter of a thread alert. `contended` means it waits for a
    /// lock its waker may take again.
    fn alert(&mut self, event: Handle, contended: bool);
    /// The wait of a thread that yields: none of its own unless it submitted
    /// a frame the session paces (PROC-CLOCK-8).
    fn yielded(&mut self) -> Wait;
    /// Ends the system call with `code` and runs `apc` before the thread's
    /// next user instruction.
    fn run_apc(&mut self, apc: UserApc, code: Status) -> Reply<Self>
    where
        Self: Sized;
    /// Runs an APC the server queued to this process, other than an
    /// asynchronous I/O completion, and returns its `union apc_result`.
    fn system_apc(&mut self, call: &[u8], own: bool) -> Result<[u8; 40], Error>;
    /// Forgets the thread of `context`, which the server ended.
    fn end_thread(&mut self, context: CtxId);

    /// The bytes of a pointer, a handle or a SIZE_T in the caller's structures.
    fn pointer(&self) -> u64 {
        if self.is_64() { 8 } else { 4 }
    }
}

impl Caller for Env<'_> {
    type World = Machine32;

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
        &self.sys.services
    }
    fn services_mut(&mut self) -> &mut Services {
        &mut self.sys.services
    }
    fn ext_and_guest(&mut self) -> (&mut Ext, Option<&mut dyn Guest>) {
        (self.ext, Some(self.cpu))
    }
    fn observed(&self) -> bool {
        self.sys.diagnostics() != 0
    }
    fn signal_event(
        &mut self,
        event: Handle,
        priority: WakePriority,
        signaler: Option<CtxId>,
    ) -> bool {
        self.sys.set_event_from(event, priority, signaler)
    }
    fn note_queued_notification(&mut self) {
        self.sys.note_queued_notification();
    }
}

fn narrow(address: u64) -> Result<u32, Status> {
    u32::try_from(address).map_err(|_| status::ACCESS_VIOLATION)
}

impl Host for Env<'_> {
    fn go_on<R>(&mut self, then: impl for<'a, 'b> FnOnce(&'b mut Env<'a>) -> R) -> R {
        then(self)
    }
    fn is_64(&self) -> bool {
        false
    }
    fn load(&self, address: u64, out: &mut [u8]) -> Result<(), Status> {
        self.cpu
            .read(narrow(address)?, out)
            .map_err(|_| status::ACCESS_VIOLATION)
    }
    fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Status> {
        self.cpu
            .write(narrow(address)?, bytes)
            .map_err(|_| status::ACCESS_VIOLATION)
    }
    fn accessible(&self, address: u64, length: u32, protection: Prot) -> bool {
        narrow(address).is_ok_and(|address| self.cpu.accessible(address, length, protection))
    }
    fn shared_bytes(&self, address: u64, length: usize) -> Option<&[u8]> {
        self.cpu.shared_bytes(narrow(address).ok()?, length)
    }
    fn writable_bytes(&mut self, address: u64, length: usize) -> Option<&mut [u8]> {
        self.cpu.writable_bytes(narrow(address).ok()?, length)
    }

    fn cpuid_features(&self) -> u32 {
        self.cpu.cpuid_features()
    }

    fn alert(&mut self, event: Handle, contended: bool) {
        let signaler = self.signaler();
        if contended {
            self.sys
                .set_event_handoff(event, WakePriority::Normal, signaler);
        } else {
            // A bare alert stays pending until the waiter resumes.
            // Keep the notifier's turn when arming preemption so adjacent
            // alerts can coalesce (NT-PROC-2, PROC-MACH-5).
            self.sys
                .set_event_from(event, WakePriority::Normal, signaler);
            self.sys.note_thread_alert();
        }
    }
    fn yielded(&mut self) -> Wait {
        if let Some(until) = self.sys.take_submitted_vsync() {
            self.sys.keep_exact_deadline();
            return Wait::Until(until);
        }
        self.sys.poll_observation(adv_machine::Observation::Yield);
        Wait::Yield
    }
    fn run_apc(&mut self, apc: UserApc, code: Status) -> Outcome {
        crate::sync::run_apc(self, None, apc, code)
    }
    fn system_apc(&mut self, call: &[u8], own: bool) -> Result<[u8; 40], Error> {
        crate::apc::invoke(self, call, own)
    }
    fn end_thread(&mut self, context: CtxId) {
        crate::server::end_thread(self, context);
    }
}

impl Caller for ServiceEnv<'_> {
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
        observed(self.services)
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

pub(crate) fn observed(services: &Services) -> bool {
    services.stats.enabled
        || services.stats.services_enabled
        || services.stats.frame_budget.is_some()
}

/// User APCs waiting for the owner of a [`Direct`] thread to dispatch them.
#[derive(Default)]
pub(crate) struct UserApcs(pub std::collections::HashMap<CtxId, UserApc>);

impl Host for ServiceEnv<'_> {
    fn go_on<R>(&mut self, then: impl for<'a, 'b> FnOnce(&'b mut ServiceEnv<'a>) -> R) -> R {
        then(self)
    }
    fn is_64(&self) -> bool {
        ServiceEnv::is_64(self)
    }
    fn load(&self, address: u64, out: &mut [u8]) -> Result<(), Status> {
        self.mem()
            .read(address, out)
            .map_err(|_| status::ACCESS_VIOLATION)
    }
    fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Status> {
        self.mem_mut()
            .write(address, bytes)
            .map_err(|_| status::ACCESS_VIOLATION)
    }
    fn accessible(&self, address: u64, length: u32, protection: Prot) -> bool {
        self.mem().accessible(address, length as usize, protection)
    }
    fn shared_bytes(&self, address: u64, length: usize) -> Option<&[u8]> {
        self.mem().shared_bytes(address, length)
    }
    fn writable_bytes(&mut self, address: u64, length: usize) -> Option<&mut [u8]> {
        self.mem_mut().writable_bytes(address, length)
    }

    fn cpuid_features(&self) -> u32 {
        adv_cpu::cpu_profile::cpuid(1, 0)[3]
    }

    fn alert(&mut self, event: Handle, _: bool) {
        let signaler = self.signaler();
        self.signal_event(event, WakePriority::Normal, signaler);
    }
    fn yielded(&mut self) -> Wait {
        match self.services.take_submitted_vsync(self.context) {
            Some(until) => {
                self.services.mark_exact_deadline();
                Wait::Until(until)
            }
            None => {
                self.services
                    .poll_observation(adv_machine::Observation::Yield);
                Wait::Yield
            }
        }
    }
    fn run_apc(&mut self, apc: UserApc, code: Status) -> ServiceOutcome {
        self.ext
            .get_or_default::<UserApcs>()
            .0
            .insert(self.context, apc);
        ServiceOutcome::Return(code)
    }
    fn system_apc(&mut self, call: &[u8], _: bool) -> Result<[u8; 40], Error> {
        // The requester gets a status rather than waiting for a result.
        let mut result = [0; 40];
        result[..4].copy_from_slice(&call[..4]);
        result[4..8].copy_from_slice(&status::NOT_SUPPORTED.to_le_bytes());
        Ok(result)
    }
    fn end_thread(&mut self, context: CtxId) {
        crate::process::signals::forget(self, context);
        crate::server::disconnect_thread(self, context);
    }
}

/// Reads a pointer-sized field at `address`.
pub(crate) fn read_pointer(env: &impl Host, address: u64) -> Result<u64, Status> {
    let mut bytes = [0; 8];
    let size = env.pointer() as usize;
    env.load(address, &mut bytes[..size])?;
    Ok(u64::from_le_bytes(bytes))
}

/// Writes a pointer, handle or SIZE_T field, zero-extended to its width.
pub(crate) fn write_pointer(env: &mut impl Host, address: u64, value: u64) -> Result<(), Status> {
    let size = env.pointer() as usize;
    env.store(address, &value.to_le_bytes()[..size])
}
