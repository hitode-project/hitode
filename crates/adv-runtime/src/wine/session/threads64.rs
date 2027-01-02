//! A single execution owner. Wine's Link holds the per-slot channels, and
//! each parked slot owns both segment bases and the full architectural state.
use super::*;
use adv_drv::win64::{self as driver, Flow};
use adv_machine::{
    Resume, ServiceContinuation, ServiceOutcome, Wait, WakeReason, amd64::Context64,
};
use adv_nt::{
    dispatch::amd64::{self, Action, file, thread::Suspension},
    server,
    status::{self, Error},
};

use adv_sync::background::{Priority, Task};
use std::sync::mpsc;

/// Anchor `Instant::now()` once and derive subsequent readings from the
/// architectural virtual counter on AArch64 without libc clock calls.
#[derive(Clone, Copy)]
struct FastNow {
    #[cfg(target_arch = "aarch64")]
    instant: Instant,
    #[cfg(target_arch = "aarch64")]
    ticks: u64,
    #[cfg(target_arch = "aarch64")]
    mult: u64,
    #[cfg(target_arch = "aarch64")]
    shift: u32,
}

impl FastNow {
    #[cfg(target_arch = "aarch64")]
    fn scale() -> (u64, u32) {
        static SCALE: std::sync::OnceLock<(u64, u32)> = std::sync::OnceLock::new();
        *SCALE.get_or_init(|| {
            let hz = adv_cpu::backend::host_tick_hz();
            let mut shift = 64u32;
            let mult = loop {
                let m = (1_000_000_000u128 << shift).div_ceil(u128::from(hz));
                if let Ok(m) = u64::try_from(m) {
                    break m;
                }
                shift -= 1;
            };
            (mult, shift)
        })
    }

    #[inline]
    fn new() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            let (mult, shift) = Self::scale();
            Self {
                instant: Instant::now(),
                ticks: adv_cpu::backend::host_ticks(),
                mult,
                shift,
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self {}
        }
    }

    #[inline]
    fn now(self) -> Instant {
        #[cfg(target_arch = "aarch64")]
        {
            let dt = adv_cpu::backend::host_ticks().wrapping_sub(self.ticks);
            let ns = ((u128::from(dt) * u128::from(self.mult)) >> self.shift) as u64;
            self.instant + Duration::from_nanos(ns)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Instant::now()
        }
    }
}

/// Coalesce back-to-back `KUSER_SHARED_DATA` writes during rapid non-blocking
/// host calls on the same thread while staying well below the 1 ms tick rate.
const KUSER_COALESCE: Duration = Duration::from_micros(250);

/// Minimum interval between audio-device pumps on rapid thread switches inside
/// `select()`. Audio is always pumped immediately before blocking on idle, on
/// virtual clocks, when a scheduled audio notification deadline is due, or when
/// a new host wake delivery arrives.
const AUDIO_PUMP_COALESCE_US: u64 = 2_000;

/// Minimum interval between non-audio host pumps (media + GPU queues) on rapid
/// thread switches inside `select()` when no new host wake delivery arrived.
/// Non-audio queues are always pumped before blocking on idle or on virtual clocks.
const NON_AUDIO_PUMP_COALESCE_US: u64 = 500;

/// Cached peer-readiness check for `Stop64::Reschedule` inside `run_frame`.
#[derive(Clone, Copy)]
enum PeerWake {
    Unchecked,
    None,
    At(Instant),
    ReadyNow,
}

#[derive(Default)]
pub(super) struct FileQueue {
    writeback: Option<(Option<usize>, mpsc::Receiver<amd64::Writeback>)>,
    active: Option<(
        Option<usize>,
        file::Target,
        mpsc::Receiver<file::Completion>,
    )>,
}

impl FileQueue {
    fn detach(&mut self, id: usize) {
        if let Some((owner, _, _)) = &mut self.active
            && *owner == Some(id)
        {
            *owner = None;
        }
        if let Some((owner, _)) = &mut self.writeback
            && *owner == Some(id)
        {
            *owner = None;
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.active.is_some() || self.writeback.is_some()
    }
}

enum State64 {
    Stopping(bool),
    File,
    Boundary(Stop64, bool),
    Ready,
    /// A wait of a system call.
    Waiting(Wait, ServiceContinuation, bool),
    /// A wait of the DirectX method at an address.
    Front(Wait, ServiceContinuation, u64, bool),
    Driver(Wait, bool),
    Exited,
}

struct Notification {
    state: adv_machine::amd64::Amd64State,
    index: usize,
    reason: u32,
}
pub(super) struct ThreadSlot64 {
    notification: Option<Notification>,
    notify: bool,
    skip_notifications: bool,
    signal_wait: bool,
    // The active thread lives in Session64, so switching has one mutable
    // owner of the TEB, dispatch frames and ELF TLS at all times.
    pub(super) parked: Option<(Context64<Thread64>, Elf64Thread)>,
    state: State64,
    suspended: Option<Suspension>,
    pub(super) unix: Vec<(adv_unix::sysv64::Call, unix64::Return)>,
    pub(super) callbacks: Vec<amd64::win32k::Callback>,
    pub(super) poller: polling64::Poller,
    pub(super) text: probes64::Thread,
    /// First vsync after this thread's last completed frame (PROC-CLOCK-4).
    pub(super) frame_spin_until: Option<u64>,
    /// Polling rounds since that completed frame.
    pub(super) frame_spin_rounds: u32,
    /// Guest run time in microseconds since the last polling round.
    pub(super) frame_spin_ran_us: u64,
}

impl ThreadSlot64 {
    pub(super) fn wait_front(
        &mut self,
        wait: Wait,
        then: ServiceContinuation,
        entry: u64,
        skip: bool,
    ) {
        self.state = State64::Front(wait, then, entry, skip);
    }
    pub(super) fn exited(&self) -> bool {
        matches!(self.state, State64::Exited)
    }

    /// What the thread waits for, which includes a yield.
    pub(super) fn wait(&self) -> Option<&Wait> {
        match &self.state {
            State64::Waiting(wait, ..) | State64::Front(wait, ..) | State64::Driver(wait, _) => {
                Some(wait)
            }
            _ => None,
        }
    }

    /// Whether the thread can run as it stands, with file work that `busy`
    /// says is under way.
    pub(super) fn runnable(&self, busy: bool) -> bool {
        let ready = match &self.state {
            State64::Ready => true,
            State64::Boundary(..) => !busy,
            _ => matches!(self.wait(), Some(Wait::Yield)),
        };
        ready && self.suspended.is_none() && !self.signal_wait
    }

    pub(super) fn suspend_start(&mut self, host: &mut Host64) -> Result<(), String> {
        self.signal_wait = amd64::thread::suspend_signal(&mut nt(host, 0))
            .map_err(|e| format!("suspended startup: {e:?}"))?;
        Ok(())
    }
    pub(super) fn main() -> Self {
        Self {
            notification: None,
            notify: false,
            skip_notifications: true,
            signal_wait: false,
            parked: None,
            unix: Vec::new(),
            callbacks: Vec::new(),
            poller: Default::default(),
            text: Default::default(),
            frame_spin_until: None,
            frame_spin_rounds: 0,
            frame_spin_ran_us: 0,
            state: State64::Ready,
            suspended: None,
        }
    }
}

impl Session64 {
    pub fn thread_count(&self) -> usize {
        self.live.get()
    }
    pub fn interpreter_fallbacks(&self) -> u64 {
        self.machine.interpreter_fallbacks() + self.mixed.as_ref().map_or(0, Mixed::fallbacks)
    }

    fn select_stack(&mut self) {
        self.machine
            .set_stack_bounds(self.thread.stack.bottom.0..self.thread.stack.top.0);
    }

    fn switch_to(&mut self, id: usize) -> Result<(), String> {
        if id == self.current {
            return Ok(());
        }
        let (context, _) = self.threads[id].parked.as_mut().unwrap();
        self.machine
            .switch(&mut self.thread, context)
            .map_err(|e| e.to_string())?;
        let (context, mut tls) = self.threads[id].parked.take().unwrap();
        std::mem::swap(&mut self.tls, &mut tls);
        self.threads[self.current].parked = Some((context, tls));
        self.current = id;
        self.select_stack();
        Ok(())
    }

    fn spawn(&mut self, request: amd64::thread::Spawn) -> Result<(), Error> {
        let id = self
            .threads
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, slot)| matches!(slot.state, State64::Exited).then_some(i))
            .unwrap_or(self.threads.len());
        if id >= adv_machine::layout::MAX_CONTEXTS as usize {
            return Err(status::NO_MEMORY.into());
        }
        let mut context = request.prepare(&mut self.machine.vm, &self.process, self.exit)?;
        let tls = match self.elf.init_context(&mut self.machine.vm, &mut context) {
            Ok(tls) => tls,
            Err(_) => {
                context
                    .thread
                    .retire(&mut self.machine)
                    .map_err(|_| status::NO_MEMORY)?;
                return Err(status::NO_MEMORY.into());
            }
        };
        let mut env = nt(&mut self.host, self.current as u32);
        let notify = request.notify() && !self.callbacks.is_empty();
        let suspended = match request.register(
            &mut self.process,
            &mut env,
            &mut self.machine.vm.memory,
            id as u32,
            &mut context.thread,
        ) {
            Ok(value) => value,
            Err(e) => {
                tls.retire(&mut self.machine)
                    .map_err(|_| status::NO_MEMORY)?;
                context
                    .thread
                    .retire(&mut self.machine)
                    .map_err(|_| status::NO_MEMORY)?;
                return Err(e);
            }
        };
        let slot = ThreadSlot64 {
            notification: None,
            notify,
            skip_notifications: !notify,
            signal_wait: false,
            suspended: suspended.then(|| Suspension::new(context.thread.tid)),
            parked: Some((context, tls)),
            unix: Vec::new(),
            callbacks: Vec::new(),
            poller: Default::default(),
            text: Default::default(),
            frame_spin_until: None,
            frame_spin_rounds: 0,
            frame_spin_ran_us: 0,
            state: State64::Ready,
        };
        if id == self.threads.len() {
            self.threads.push(slot);
        } else {
            self.threads[id] = slot;
        }
        self.live.set(self.live.get() + 1);
        Ok(())
    }

    fn retire(&mut self, id: usize) -> Result<(), String> {
        if matches!(self.threads[id].state, State64::Exited) {
            return Ok(());
        }
        if id == self.current && self.thread_count() > 1 {
            let next = self
                .threads
                .iter()
                .position(|t| t.parked.is_some())
                .unwrap();
            self.switch_to(next)?;
        }
        let slot = &mut self.threads[id];
        let teb = slot
            .parked
            .as_ref()
            .map_or(self.thread.teb, |(ctx, _)| ctx.thread.teb)
            .0;
        self.workers.files.detach(id);
        slot.signal_wait = false;
        // A DirectX call that waits ends here with all it holds.
        slot.state = State64::Exited;
        if self.host.services.objects.abandon_mutexes(id as u32) {
            // A kill signal can arrive after this turn's DirectX pump.
            self.wake.notify();
        }
        slot.suspended = None;
        slot.unix.clear();
        slot.callbacks.clear();
        slot.notification = None;
        slot.text = Default::default();
        let retired = if let Some((context, tls)) = slot.parked.take() {
            tls.retire(&mut self.machine)
                .and(context.thread.retire(&mut self.machine))
        } else {
            self.tls
                .release(&mut self.machine)
                .and(self.thread.release(&mut self.machine))
        };

        self.live.set(self.live.get() - 1);
        // Callbacks of its DirectX calls that will not return.
        adv_dx::win64::abandon(&mut self.host.ext, teb);
        driver::abandon(&mut self.host.ext, id as u32);
        {
            let mut env = adv_machine::ServiceEnv {
                context: id as u32,
                vm: &mut self.machine.vm,
                services: &mut self.host.services,
                ext: &mut self.host.ext,
                thunk: 0,
            };
            super::super::dc64::abandon(&mut env);
            #[cfg(feature = "gpu")]
            adv_dx::d3d9::abandon_thread_service(&mut env);
        }
        {
            let mut env = nt(&mut self.host, id as u32);
            adv_nt::file::abandon(&mut env, id as u32);
            amd64::win32k::retire(&mut env);
            amd64::thread::take_apc(&mut env);
            server::disconnect_thread(&mut env, id as u32);
        }
        let pid = self.shared.id.get();
        self.shared
            .driver
            .borrow_mut()
            .signals
            .retain(|&(p, t, _)| p != pid || t != id as i32 + 1);
        retired.map_err(|e| format!("retiring AMD64 thread: {e:?}"))
    }

    pub(super) fn fail_process(&mut self, error: String) -> Stop {
        self.end_witness(false);
        self.failed = Some(error.clone());
        for id in 0..self.threads.len() {
            if id != self.current {
                let _ = self.retire(id);
            }
        }
        let _ = self.retire(self.current);
        Stop::Failed(error)
    }

    pub(super) fn finish_process(&mut self, code: u32) -> Result<(), String> {
        for id in 0..self.threads.len() {
            if id != self.current {
                self.retire(id)?;
            }
        }
        self.retire(self.current)?;
        self.end_witness(false);
        self.finished = Some(code);
        Ok(())
    }

    fn driver_flow(&mut self, flow: Flow) -> Result<bool, String> {
        match flow {
            Flow::Run => return Ok(false),
            Flow::Block {
                mut wait,
                allow_time_skip,
            } => {
                self.host.services.settle_wait(&mut wait);
                self.threads[self.current].state = State64::Driver(wait, allow_time_skip);
            }
            Flow::HostRequest => {
                self.threads[self.current].state = State64::Driver(Wait::Yield, false)
            }
            Flow::ExitThread(code) => {
                amd64::thread::terminate(
                    &mut nt(&mut self.host, self.current as u32),
                    adv_nt::thread::CURRENT_THREAD,
                    code,
                )
                .map_err(|e| format!("driver thread exit: {e:?}"))?;
                return self.action(Action::ExitThread(self.current as u32, code));
            }
            Flow::ExitProcess(code) => self.terminate(code)?,
        }
        Ok(true)
    }

    fn action(&mut self, action: Action) -> Result<bool, String> {
        let current = self.current;
        match action {
            Action::Resume => return Ok(false),
            Action::Desktop => {
                let flow = driver::start_desktop(
                    &mut self.machine,
                    &mut self.host.services,
                    &mut self.host.ext,
                    current as u32,
                    Box::new(|_| adv_machine::ServiceOutcome::Return(status::NOT_SUPPORTED)),
                )?;
                return self.driver_flow(flow);
            }
            Action::Image { base, path, bytes } => {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    self.process.images.name(base, name);
                }
                self.bind_image(base, &path, &bytes)?;
                self.image_loaded(base.0, bytes);
                return Ok(false);
            }
            Action::UnixLibrary {
                base,
                image,
                output,
            } => {
                self.machine.state.regs[0] = match self.load_unix(&image)? {
                    Ok(table) => {
                        self.process.register_unix_table(base, table);
                        self.process
                            .write_guest(
                                &mut self.machine.vm.memory,
                                output,
                                &table.0.to_le_bytes(),
                            )
                            .err()
                            .unwrap_or(0)
                            .into()
                    }
                    Err(status) => status.into(),
                };
                return Ok(false);
            }
            Action::Win32k { entry, count } => {
                self.win32k(entry, count)?;
                return Ok(false);
            }
            Action::CallbackReturn { ptr, len, status } => {
                if let Some(callback) = self.threads[current].callbacks.pop() {
                    callback.finish(
                        &mut self.process,
                        &mut self.machine,
                        &mut self.thread,
                        ptr,
                        len,
                        status,
                    );
                } else {
                    self.machine.state.regs[0] = 0xc0000258;
                }
                return Ok(false);
            }
            Action::Tls { zero, address, len } => {
                let threads: Vec<_> = self
                    .threads
                    .iter()
                    .filter(|s| !matches!(s.state, State64::Exited))
                    .map(|s| {
                        let t = s.parked.as_ref().map_or(&self.thread, |(c, _)| &c.thread);
                        (t.teb, t.tid)
                    })
                    .collect();
                self.machine.state.regs[0] =
                    amd64::thread::tls(&mut self.machine.vm.memory, &threads, zero, address, len)
                        .err()
                        .unwrap_or(0)
                        .into();
                return Ok(false);
            }
            Action::Wait(mut wait, then, skip) => {
                self.host.services.settle_wait(&mut wait);
                self.threads[current].state = State64::Waiting(wait, then, skip);
            }
            Action::File(request) => {
                let (target, run) = request.begin();
                let recv = self.submit_file(run)?;
                self.workers.files.active = Some((Some(current), target, recv));
                self.threads[current].state = State64::File;
            }
            Action::SpawnThread(request) => {
                self.machine.state.regs[0] = match self.spawn(*request) {
                    Ok(()) => 0,
                    Err(Error::Status(code)) => code.into(),
                    Err(Error::Unsupported(e)) => return Err(e),
                };
                return Ok(false);
            }
            Action::Suspend(id) => {
                let slot = &mut self.threads[id as usize];
                let tid = slot
                    .parked
                    .as_ref()
                    .map_or(self.thread.tid, |(ctx, _)| ctx.thread.tid);
                slot.suspended = Some(Suspension::new(tid));
                return Ok(id as usize == current);
            }
            Action::ResumeThread(id) => {
                if let Some(suspended) = self.threads[id as usize].suspended.take() {
                    suspended.resume();
                }
            }
            Action::Context {
                target,
                set,
                address,
            } => {
                self.switch_to(target as usize)?;
                let result =
                    self.thread
                        .context(&mut self.process, &mut self.machine, set, address);
                self.switch_to(current)?;
                if let Err(code) = result {
                    self.machine.state.regs[0] = code.into();
                }
                return Ok(false);
            }
            Action::ExitThread(id, code) => {
                self.retire(id as usize)?;
                if self.thread_count() == 0 {
                    self.finish_process(code)?;
                }
            }
            Action::ExitOthers => {
                for id in 0..self.threads.len() {
                    if id != current {
                        self.retire(id)?;
                    }
                }
            }
            Action::Raise { record, context } => {
                if let Err(code) =
                    self.thread
                        .raise_exception(&mut self.machine, self.dispatcher, record, context)
                {
                    self.machine.state.regs[0] = code.into();
                }
                return Ok(false);
            }
            Action::Terminate(code) => self.finish_process(code)?,
        }
        Ok(true)
    }

    // Only one transfer runs at a time so aliases observe the preceding
    // operation's shared file position. No worker can borrow guest memory.
    fn poll_files(&mut self) -> Result<(), String> {
        let queue = &mut self.workers.files;
        if let Some((_, _, recv)) = &queue.active {
            let result = match recv.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("Win64 file worker disconnected".into());
                }
            };
            if let Some((owner, target, _)) = queue.active.take() {
                let mut env = nt(&mut self.host, owner.unwrap_or(self.current) as u32);
                let Some(id) = owner else {
                    return target
                        .finish_detached(
                            &mut env,
                            &mut self.machine.vm.memory,
                            &mut self.process,
                            result,
                        )
                        .map_err(|code| format!("detached file write: {code:#x}"));
                };
                let code = match target.finish(
                    &mut env,
                    &mut self.machine.vm.memory,
                    &mut self.process,
                    result,
                ) {
                    Ok(code) | Err(Error::Status(code)) => code,
                    Err(Error::Unsupported(err)) => return Err(err),
                };
                let slot = &mut self.threads[id];
                slot.state = State64::Ready;
                if let Some((ctx, _)) = &mut slot.parked {
                    ctx.state.regs[0] = code.into();
                } else {
                    self.machine.state.regs[0] = code.into();
                }
            }
        }
        if let Some((_, recv)) = &queue.writeback {
            match recv.try_recv() {
                Ok(done) => {
                    let (owner, _) = queue.writeback.take().unwrap();
                    let status = done.status;
                    self.process.acknowledge(done);
                    if let Some(id) = owner
                        && status != 0
                    {
                        let slot = &mut self.threads[id];
                        slot.state = State64::Ready;
                        if let Some((ctx, _)) = &mut slot.parked {
                            ctx.state.regs[0] = status.into();
                        } else {
                            self.machine.state.regs[0] = status.into();
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("Win64 section worker disconnected".into());
                }
            }
        }
        Ok(())
    }

    fn submit_file<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Result<mpsc::Receiver<T>, String> {
        let (send, recv) = mpsc::channel();
        let task = Task::new(move || {
            let _ = send.send(job());
        })
        .finish_on_shutdown();
        self.workers
            .io
            .borrow_mut()
            .try_submit(Priority::Urgent, task)
            .map_err(|_| "Win64 file worker unavailable")?;
        Ok(recv)
    }

    // Only the submitting boundary owns this snapshot. A caller arriving
    // during another transfer must rescan after the previous acknowledgment.
    fn pending_writes(&mut self, stop: Option<Stop64>) -> Result<Option<bool>, String> {
        if self.workers.files.busy() {
            return Ok(Some(false));
        }
        let scope = match stop {
            Some(Stop64::Syscall(number)) => amd64::FlushScope::for_syscall(
                &self.machine,
                &mut nt(&mut self.host, self.current as u32),
                number,
            ),
            _ => amd64::FlushScope::Ordering,
        };
        let Some(job) = self
            .process
            .view_writes_for(&self.machine.vm, scope)
            .map_err(|s| format!("section flush: {s:#x}"))?
        else {
            return Ok(None);
        };
        self.workers.files.writeback = Some((Some(self.current), self.submit_file(job)?));
        Ok(Some(true))
    }

    fn killed(&mut self, id: usize) -> Result<(), String> {
        if self.thread_count() > 1 {
            return self.retire(id);
        }
        self.workers.files.detach(id);
        let slot = &mut self.threads[id];
        slot.signal_wait = false;
        slot.state = State64::Stopping(false);
        Ok(())
    }

    fn signals(&mut self) -> Result<(), String> {
        if self.shared.driver.borrow().signals.is_empty() {
            return Ok(());
        }
        let pid = self.shared.id.get();
        let signals: Vec<_> = self
            .shared
            .driver
            .borrow_mut()
            .signals
            .extract_if(.., |s| s.0 == pid)
            .collect();
        for (_, tid, sig) in signals {
            for id in 0..self.threads.len() {
                let slot = &mut self.threads[id];
                if (tid >= 0 && id as i32 + 1 != tid) || matches!(slot.state, State64::Exited) {
                    continue;
                }
                if sig == libc::SIGQUIT || sig == libc::SIGKILL {
                    self.killed(id)?;
                    if matches!(self.threads[id].state, State64::Stopping(_)) {
                        return Ok(());
                    }
                } else if sig == libc::SIGUSR1 && !slot.signal_wait {
                    let mut env = nt(&mut self.host, id as u32);
                    if amd64::thread::suspend_signal(&mut env)
                        .map_err(|e| format!("native suspend: {e:?}"))?
                    {
                        slot.signal_wait = true;
                        let tid = slot
                            .parked
                            .as_ref()
                            .map_or(self.thread.tid, |(ctx, _)| ctx.thread.tid);
                        slot.suspended.get_or_insert_with(|| Suspension::new(tid));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the run ends here: its time passed or the host takes over.
    fn pauses(&self, deadline: Option<Instant>, fast: FastNow) -> bool {
        deadline.is_some_and(|end| fast.now() >= end) || self.yields()
    }

    /// Whether the host has something for the session or the frame it runs for
    /// was presented.
    fn yields(&self) -> bool {
        self.interruptible && self.wake.frontend_pending()
            || self
                .pause_at
                .is_some_and(|frame| self.frames_presented() >= frame)
    }

    /// Check whether any peer thread is runnable now or has a finite wait
    /// deadline, returning either an immediate yield, the earliest peer
    /// wake `Instant`, or `None` when no peer can wake before the slice ends.
    fn peer_wake_at(&mut self, now: Instant) -> PeerWake {
        if self.threads.len() <= 1 {
            return PeerWake::None;
        }
        let busy = self.workers.files.busy();
        let mut earliest: Option<u64> = None;
        for (id, slot) in self.threads.iter().enumerate() {
            if id == self.current || slot.exited() || slot.suspended.is_some() || slot.signal_wait {
                continue;
            }
            if slot.runnable(busy) {
                return PeerWake::ReadyNow;
            }
            if let Some(wait) = slot.wait() {
                if matches!(wait, Wait::Object { .. } | Wait::Objects { .. })
                    && self.host.services.is_wait_ready(id as u32, wait)
                {
                    return PeerWake::ReadyNow;
                }
                let deadline = match wait {
                    Wait::Until(t) | Wait::ClockPoll(t) => Some(*t),
                    Wait::Object { deadline, .. } | Wait::Objects { deadline, .. } => *deadline,
                    Wait::Yield => None,
                };
                earliest = earliest.into_iter().chain(deadline).min();
            }
        }
        let Some(until) = earliest else {
            return PeerWake::None;
        };
        let now_us = self.host.services.clock.now_us();
        if until <= now_us {
            return PeerWake::ReadyNow;
        }
        if self.host.services.clock.is_virtual() {
            return PeerWake::None;
        }
        PeerWake::At(now + Duration::from_micros(until - now_us))
    }

    /// Next time the running thread should yield for scheduling: 1 ms quantum
    /// when a peer is runnable, async file I/O is in flight, or in virtual
    /// time; otherwise bounded to `MAX_SINGLE_TURN` (4 ms) and clamped to the
    /// earliest peer, audio, server, or outer deadline so `KUSER_SHARED_DATA`
    /// stays fresh (WINE-TIME-1) while avoiding unnecessary 1 ms churn.
    fn turn_deadline(
        &mut self,
        now: Instant,
        deadline: Option<Instant>,
        quantum: Duration,
    ) -> Instant {
        const MAX_SINGLE_TURN: Duration = Duration::from_millis(4);
        if self.host.services.clock.is_virtual() || self.workers.files.busy() {
            return now + quantum;
        }
        let max_turn = now + MAX_SINGLE_TURN;
        let mut limit = match self.peer_wake_at(now) {
            PeerWake::ReadyNow => return now + quantum,
            PeerWake::At(at) => at.min(max_turn),
            PeerWake::None | PeerWake::Unchecked => max_turn,
        };
        if let Some(end) = deadline {
            limit = limit.min(end);
        }
        let notices = with_notices_ext(&self.host.ext, None);
        let server = self
            .shared
            .driver
            .borrow()
            .guest_deadline
            .map(|ticks| self.host.services.timer_tick(ticks.div_ceil(10)));
        if let Some(host_at) = notices.into_iter().chain(server).min() {
            let now_us = self.host.services.clock.now_us();
            let at = now + Duration::from_micros(host_at.saturating_sub(now_us));
            limit = limit.min(at);
        }
        limit
    }

    fn server_needs_step(&self, now_us: u64) -> bool {
        let driver = self.shared.driver.borrow();
        !matches!(driver.server.state(), State::Waiting(delay) if delay != Some(Duration::ZERO))
            || driver.input != driver.server.input_generation()
            || driver
                .guest_deadline
                .is_some_and(|deadline| now_us.saturating_mul(10) >= deadline)
            || driver.server.kernel_ready()
    }

    /// Poll Wine's registered waits without reissuing an acquisition. Only the
    /// waiting slot runs its continuation. Relative timeouts stay absolute.
    fn select(&mut self, deadline: Option<Instant>, fast: &mut FastNow) -> Result<bool, String> {
        'select: loop {
            if !self.family_slice {
                self.wake.take_interrupt();
            }
            if self.pauses(deadline, *fast) {
                return Ok(false);
            }
            self.poll_files()?;
            if let State64::Stopping(submitted) = self.threads[self.current].state {
                if !self.workers.files.busy() {
                    if submitted || self.pending_writes(None)?.is_none() {
                        self.finish_process(0)?;
                        return Ok(true);
                    }
                    self.threads[self.current].state = State64::Stopping(true);
                }
                let timeout = deadline.map(|end| end.saturating_duration_since(fast.now()));
                self.wake.wait(timeout).map_err(|e| e.to_string())?;
                *fast = FastNow::new();
                continue;
            }
            let before = self.stirred();
            let is_virtual = self.host.services.clock.is_virtual();
            let pump_now = self.host.services.clock.now_us();
            let wake_gen = self.wake.generation();
            let server_gen_before = self.shared.driver.borrow().generation;
            let audio_due = is_virtual
                || wake_gen != self.audio_wake_gen
                || self
                    .host
                    .ext
                    .try_get::<SoundDeadline>()
                    .and_then(|d| d.0)
                    .is_some_and(|at| at <= pump_now)
                || self
                    .audio_pump_us
                    .is_none_or(|last| pump_now.saturating_sub(last) >= AUDIO_PUMP_COALESCE_US);
            let mut pumped_audio = false;
            if audio_due {
                let _ = serve_audio64(
                    &mut self.machine.vm,
                    &mut self.host,
                    self.current as u32,
                    pump_now,
                )?;
                self.audio_pump_us = Some(pump_now);
                self.audio_wake_gen = wake_gen;
                pumped_audio = true;
            }
            let non_audio_due = is_virtual
                || wake_gen != self.non_audio_wake_gen
                || self
                    .non_audio_pump_us
                    .is_none_or(|last| pump_now.saturating_sub(last) >= NON_AUDIO_PUMP_COALESCE_US);
            let mut pumped_non_audio = false;
            if non_audio_due {
                let _ =
                    serve_non_audio64(&mut self.machine.vm, &mut self.host, self.current as u32)?;
                self.non_audio_pump_us = Some(pump_now);
                self.non_audio_wake_gen = wake_gen;
                pumped_non_audio = true;
            }
            if is_virtual || self.server_needs_step(pump_now) {
                server::run(&mut nt(&mut self.host, self.current as u32));
            } else {
                server::deliver(&mut nt(&mut self.host, self.current as u32));
            }
            self.signals()?;
            if matches!(self.threads[self.current].state, State64::Stopping(_)) {
                continue;
            }
            let polling = self.polling_until(before != self.stirred());
            let busy = self.workers.files.busy();
            let mut clock_dirty = is_virtual
                || pumped_audio
                || self.shared.driver.borrow().generation != server_gen_before;
            let now_us = if clock_dirty {
                clock_dirty = false;
                self.host.services.clock.now_us()
            } else {
                pump_now
            };
            self.host.services.expire_timers_at(now_us);
            let mut next = None;
            for delta in 1..=self.threads.len() {
                let id = (self.current + delta) % self.threads.len();
                let slot = &mut self.threads[id];
                if matches!(slot.state, State64::Exited) {
                    continue;
                }
                if slot.signal_wait {
                    let wake = server::poll_wake(&mut nt(&mut self.host, id as u32))
                        .map_err(|e| format!("native resume: {e:?}"))?;
                    let Some(wake) = wake else {
                        continue;
                    };
                    if wake.cookie == 0 {
                        self.killed(id)?;
                        continue 'select;
                    }
                    slot.signal_wait = false;
                    if let Some(wait) = slot.suspended.take() {
                        wait.resume();
                    }
                    if polling.is_some() {
                        // This thread was absent from the polling proof.
                        self.begin_round();
                        continue 'select;
                    }
                }
                if slot.suspended.is_some() || polling.is_some() && slot.runnable(busy) {
                    continue;
                }
                let wake = match &slot.state {
                    State64::Exited | State64::File | State64::Stopping(_) => continue,
                    State64::Boundary(..) if busy => continue,
                    State64::Ready | State64::Boundary(..) => None,
                    State64::Driver(wait, _)
                    | State64::Waiting(wait, ..)
                    | State64::Front(wait, ..) => {
                        let (reason, until) = match wait {
                            Wait::Yield => (Some(WakeReason::Timeout), None),
                            Wait::Until(t) | Wait::ClockPoll(t) => (None, Some(*t)),
                            Wait::Object { handle, deadline } => (
                                self.host
                                    .services
                                    .try_acquire_polled(id as u32, *handle)
                                    .then_some(WakeReason::Signaled),
                                *deadline,
                            ),
                            Wait::Objects {
                                handles,
                                all,
                                deadline,
                                ..
                            } => (
                                self.host
                                    .services
                                    .try_acquire_objects_polled(id as u32, handles, *all),
                                *deadline,
                            ),
                        };
                        let expired = until.is_some_and(|t| t <= now_us);
                        if let Some(reason) =
                            reason.or_else(|| expired.then_some(WakeReason::Timeout))
                        {
                            Some(reason)
                        } else {
                            next = next.into_iter().chain(until).min();
                            continue;
                        }
                    }
                };
                if let Some(reason) = wake {
                    if matches!(slot.state, State64::Driver(..)) {
                        slot.state = State64::Ready;
                        self.dispatched(id);
                        self.switch_to(id)?;
                        let flow = driver::resume(
                            &mut self.machine,
                            &mut self.host.services,
                            &mut self.host.ext,
                            id as u32,
                            reason,
                        )?;
                        if self.driver_flow(flow)? && self.finished.is_none() {
                            continue 'select;
                        }
                        return Ok(true);
                    }
                    let then = match std::mem::replace(&mut slot.state, State64::Ready) {
                        State64::Waiting(_, then, _) => then,
                        State64::Front(_, then, entry, _) => {
                            // The method goes on in its caller's memory and may
                            // call it or wait again, so its thread runs first.
                            self.dispatched(id);
                            self.switch_to(id)?;
                            self.run_front(entry, Some((then, Resume::Woke(reason))))?;
                            if matches!(self.threads[id].state, State64::Front(..)) {
                                continue 'select;
                            }
                            return Ok(true);
                        }
                        _ => unreachable!(),
                    };
                    let cont_before = (
                        self.host.services.objects.generation(),
                        adv_nt::ntsync::completions(),
                        self.shared.driver.borrow().generation,
                    );
                    let outcome = nt(&mut self.host, id as u32).run(
                        &mut self.process,
                        &mut self.machine.vm,
                        |env| {
                            let mut outcome = then(env, Resume::Woke(reason));
                            while let ServiceOutcome::Defer { then } = outcome {
                                outcome = then(env);
                            }
                            outcome
                        },
                    );
                    match outcome {
                        ServiceOutcome::Return(code) => {
                            if let Some((ctx, _)) = &mut slot.parked {
                                ctx.state.regs[0] = code.into();
                            } else {
                                self.machine.state.regs[0] = code.into();
                            }
                        }
                        ServiceOutcome::Block {
                            mut wait,
                            then,
                            allow_time_skip,
                        } => {
                            self.host.services.settle_wait(&mut wait);
                            let immediate = self.host.services.is_wait_ready(id as u32, &wait);
                            let wait_deadline = wait.deadline();
                            slot.state = State64::Waiting(wait, then, allow_time_skip);
                            clock_dirty = true;
                            let cont_changed = (
                                self.host.services.objects.generation(),
                                adv_nt::ntsync::completions(),
                                self.shared.driver.borrow().generation,
                            ) != cont_before;
                            if cont_changed {
                                // Continuation modified shared wait state; rescan
                                // earlier waiters before deciding to idle (PROC-MACH-10).
                                continue 'select;
                            }
                            if immediate {
                                next = Some(self.host.services.clock.now_us());
                            } else {
                                next = next.into_iter().chain(wait_deadline).min();
                            }
                            continue;
                        }
                        ServiceOutcome::ExitThread(_) => {
                            self.killed(id)?;
                            continue 'select;
                        }
                        ServiceOutcome::Fail(error) => return Err(error),
                        _ => return Err("unsupported AMD64 wait continuation".into()),
                    }
                }
                self.dispatched(id);
                self.switch_to(id)?;
                return Ok(true);
            }
            if !pumped_non_audio {
                let wake_now = self.wake.generation();
                let progress =
                    serve_non_audio64(&mut self.machine.vm, &mut self.host, self.current as u32)?;
                self.non_audio_pump_us = Some(self.host.services.clock.now_us());
                self.non_audio_wake_gen = wake_now;
                clock_dirty = true;
                if progress {
                    continue 'select;
                }
            }
            if !pumped_audio {
                let now = if clock_dirty || is_virtual {
                    self.host.services.clock.now_us()
                } else {
                    now_us
                };
                let wake_now = self.wake.generation();
                let released = serve_audio64(
                    &mut self.machine.vm,
                    &mut self.host,
                    self.current as u32,
                    now,
                )?;
                self.audio_pump_us = Some(now);
                self.audio_wake_gen = wake_now;
                clock_dirty = true;
                if released {
                    continue 'select;
                }
            }
            let _ = clock_dirty;
            next = with_notices_ext(&self.host.ext, next);
            let now = self.host.services.clock.now_us();
            let server = self
                .shared
                .driver
                .borrow()
                .guest_deadline
                .map(|ticks| self.host.services.timer_tick(ticks.div_ceil(10)));
            let tick = polling.and_then(polling64::Pause::tick);
            let until = next.into_iter().chain(server).chain(tick).min();
            if until.is_some_and(|at| at <= now) && !self.pauses(deadline, *fast) {
                continue 'select;
            }
            if !self.family_slice
                && polling.is_none()
                && let Some(at) = until
                && at > now
                && self.skip_idle(at, next)
            {
                continue;
            }
            if self.family_slice {
                self.idle_until = Some(until);
                return Ok(false);
            }
            let delay = until.map(|t| Duration::from_micros(t.saturating_sub(now)));
            let wait_started = fast.now();
            let remaining = deadline.map(|end| end.saturating_duration_since(wait_started));
            let timeout = delay.into_iter().chain(remaining).min();
            self.begin_idle(until);
            let result = self.wake.wait(timeout);
            *fast = FastNow::new();
            let waited = fast.now().saturating_duration_since(wait_started);
            self.host.services.clock.begin_work();
            result.map_err(|e| e.to_string())?;
            self.host.services.observe_frame_idle(waited);
            self.end_event_round();
        }
    }

    /// Whether this native process has runnable threads, is suspended, or has
    /// in-flight async file I/O that forbids advancing the shared family clock.
    pub(super) fn blocks_skip(&self) -> bool {
        self.suspended
            || self.workers.files.busy()
            || self.threads.iter().any(|slot| {
                matches!(
                    slot.state,
                    State64::Ready | State64::File | State64::Boundary(..) | State64::Stopping(_)
                ) || matches!(slot.wait(), Some(Wait::Yield))
            })
    }

    /// If an active timed wait allows advancing the shared clock to `at`,
    /// return whether every active thread is in a pre-first-frame clock poll.
    pub(super) fn skip_authorization(&self, at: u64, exact: Option<u64>) -> Option<bool> {
        if self.suspended
            || self.workers.files.busy()
            || self.host.services.frame_pacer_input_held()
            || self
                .held_input
                .as_ref()
                .map_or_else(|| adv_drv::user::input::held(&self.host.ext), |held| held())
        {
            return None;
        }
        let mut startup_poll = self.host.services.completed_frames == 0;
        let mut eligible = false;
        for slot in &self.threads {
            let (wait, allowed) = match &slot.state {
                State64::Exited => continue,
                State64::Driver(wait, allowed)
                | State64::Waiting(wait, _, allowed)
                | State64::Front(wait, _, _, allowed) => (wait, *allowed),
                _ => return None,
            };
            startup_poll &= matches!(wait, Wait::ClockPoll(_));
            let deadline = match wait {
                Wait::Until(t) | Wait::ClockPoll(t) => Some(*t),
                Wait::Object { deadline, .. } | Wait::Objects { deadline, .. } => *deadline,
                Wait::Yield => return None,
            };
            let matches_target = match exact {
                Some(next) => deadline == Some(next),
                None => deadline.is_some_and(|d| d >= at),
            };
            eligible |= allowed && matches_target && slot.suspended.is_none() && !slot.signal_wait;
        }
        eligible.then_some(startup_poll)
    }

    /// Called only after every thread has been polled and none can run.
    fn skip_idle(&mut self, at: u64, next: Option<u64>) -> bool {
        if self.wake.frontend_pending() {
            return false;
        }
        let Some(startup_poll) = self.skip_authorization(at, next) else {
            return false;
        };
        let Some(source) = &self.time_skip else {
            return false;
        };
        if !source(startup_poll) {
            return false;
        }
        if at <= self.host.services.clock.now_us() || !source(startup_poll) {
            return false;
        }
        let delta = self.host.services.clock.skip_to(at);
        if delta == 0 {
            return false;
        }
        self.host.services.record_time_skip(delta);
        true
    }

    fn notify(&mut self, reason: u32, index: usize) -> Result<(), String> {
        let m = &mut self.machine;
        let rsp = (m.state.regs[4] & !15)
            .checked_sub(40)
            .ok_or("thread notification stack")?;
        m.vm.memory
            .write(rsp, &self.exit.0.to_le_bytes())
            .map_err(|e| format!("thread notification: {e:?}"))?;
        self.threads[self.current].notification = Some(Notification {
            state: m.state.clone(),
            index,
            reason,
        });
        m.state.regs[4] = rsp;
        m.state.rip = self.callbacks[index];
        m.state.regs[1] = self.process.image_base.0;
        m.state.regs[2] = reason.into();
        m.state.regs[8] = 0;
        Ok(())
    }

    pub(super) fn run_frame(&mut self, deadline: Option<Instant>) -> Result<FrameExit64, String> {
        self.refresh_text();
        self.select_stack();
        let budget = self.machine.execution_budget();
        let quantum = adv_machine::scheduling::DEFAULT_QUANTUM;
        let mut fast = FastNow::new();
        let mut last_kuser_refresh = fast.now();
        let mut turn = self.turn_deadline(last_kuser_refresh, deadline, quantum);
        let mut last_generation = None;
        let mut schedule = std::mem::take(&mut self.reschedule);
        let mut refresh_kuser = true;
        self.end_event_round();
        loop {
            if let Some(code) = self.finished {
                return Ok(FrameExit64::Terminated(code));
            }
            let mut now = fast.now();
            let pause = deadline.is_some_and(|end| now >= end) || self.yields();
            let expired = now >= turn;
            if !schedule && (pause || expired) {
                self.frame_boundary(self.current, true)?;
            }
            if pause {
                self.reschedule = true;
                return Ok(FrameExit64::Paused);
            }
            if schedule
                || expired
                || self.threads[self.current].signal_wait
                || self.threads[self.current].suspended.is_some()
                || !matches!(self.threads[self.current].state, State64::Ready)
            {
                if !self.select(deadline, &mut fast)? {
                    self.reschedule = true;
                    return Ok(FrameExit64::Paused);
                }
                if self.finished.is_some() {
                    continue;
                }
                // What woke the thread can be what the host waits for. The thread
                // has yet to run, so the next run starts with it. A time limit
                // still lets it: slices shorter than a selection get somewhere.
                if self.yields() {
                    return Ok(FrameExit64::Paused);
                }
                now = fast.now();
                turn = self.turn_deadline(now, deadline, quantum);
                schedule = false;
                refresh_kuser = true;
            }
            if refresh_kuser
                || self.host.services.clock.is_virtual()
                || now.saturating_duration_since(last_kuser_refresh) >= KUSER_COALESCE
            {
                self.refresh_time_at(now)?;
                refresh_kuser = false;
                last_kuser_refresh = now;
            }
            if self.threads[self.current].notify
                && self.threads[self.current].notification.is_none()
            {
                self.notify(2, 0)?;
            }
            let apc = amd64::thread::take_apc(&mut nt(&mut self.host, self.current as u32));
            if let Some(apc) = apc {
                if let Some(&entry) = self.fronts.ntdll.get("KiUserApcDispatcher") {
                    self.thread
                        .dispatch_apc(&mut self.machine, entry, apc)
                        .map_err(|s| format!("APC dispatcher: {s:#x}"))?;
                } else {
                    self.machine.state.regs[0] = status::NOT_SUPPORTED.into();
                }
            }
            let turn_started = now;
            let (stop, flushed) =
                if let State64::Boundary(stop, flushed) = self.threads[self.current].state {
                    self.threads[self.current].state = State64::Ready;
                    (stop, flushed)
                } else {
                    self.begin_text_turn();
                    let end = deadline.map_or(turn, |limit| turn.min(limit));
                    // A direct body runs on the same owner without waiting,
                    // changing threads or entering the server. Retain the
                    // current quantum and poll its deadline on each reentry.
                    let generation = self.shared.driver.borrow().generation;
                    let mut refresh = last_generation.replace(generation) != Some(generation);
                    let mut reentry = false;
                    let mut peer_wake = PeerWake::Unchecked;
                    let stop = loop {
                        let limit = match peer_wake {
                            PeerWake::At(at) => end.min(at),
                            _ => end,
                        };
                        if reentry {
                            now = fast.now();
                            if now >= limit {
                                break Stop64::Budget;
                            }
                        }
                        reentry = true;
                        self.machine
                            .set_execution_budget(Some(limit.saturating_duration_since(now)));
                        self.machine.set_host_interrupts(self.interruptible);
                        let before = self.machine.charged_instructions();
                        let stop = self.process.execute(&mut self.machine, refresh);
                        let retired = self.machine.charged_instructions() - before;
                        self.threads[self.current].poller.ran(retired);
                        self.machine.set_host_interrupts(false);
                        self.machine.set_execution_budget(budget);
                        let stop = stop.map_err(|s| format!("shared mapping: {s:#x}"))?;
                        let stop = match stop {
                            Stop64::Backend(adv_machine::amd64::Exit64::Probe) => {
                                let Some(stop) = self.text_probe()? else {
                                    refresh = false;
                                    continue;
                                };
                                stop
                            }
                            Stop64::Backend(adv_machine::amd64::Exit64::Interrupted { .. }) => {
                                if self.family_slice || self.yields() {
                                    self.reschedule = true;
                                    self.frame_boundary(self.current, true)?;
                                    return Ok(FrameExit64::Paused);
                                }
                                break Stop64::Budget;
                            }
                            other => other,
                        };
                        match stop {
                            Stop64::Reschedule => {
                                if self.yields() {
                                    break Stop64::Budget;
                                }
                                if matches!(peer_wake, PeerWake::Unchecked) {
                                    now = fast.now();
                                    if now >= end {
                                        break Stop64::Budget;
                                    }
                                    peer_wake = self.peer_wake_at(now);
                                    if matches!(peer_wake, PeerWake::ReadyNow) {
                                        break Stop64::Budget;
                                    }
                                }
                                refresh = false;
                                continue;
                            }
                            Stop64::HostCall(id) if self.handle_direct(id)? => {
                                peer_wake = PeerWake::Unchecked;
                            }
                            Stop64::Syscall(number) => {
                                if amd64::try_counter(
                                    &mut self.machine,
                                    &self.process,
                                    number,
                                    &self.host.services.clock,
                                    self.current as u32,
                                ) {
                                    self.threads[self.current].poller.counter(number);
                                    self.end_witness(true);
                                } else {
                                    let at = fast.now();
                                    self.refresh_time_at(at)?;
                                    refresh_kuser = false;
                                    last_kuser_refresh = at;
                                    break stop;
                                }
                            }
                            _ => break stop,
                        }
                        refresh = false;
                        if self.interruptible && self.wake.frontend_pending() {
                            break Stop64::Budget;
                        }
                    };
                    (stop, false)
                };
            if matches!(stop, Stop64::HostCall(0))
                && self.machine.state.rip == self.exit.0 + 1
                && self.text_returned()?
            {
                if self.text.ready {
                    return Ok(FrameExit64::Paused);
                }
                continue;
            }
            let observes = match stop {
                Stop64::HostCall(0) => self.machine.state.rip == self.exit.0 + 1,
                Stop64::Syscall(number) => amd64::observes_views(number),
                _ => false,
            };
            if observes
                && !flushed
                && let Some(captured) = self.pending_writes(Some(stop))?
            {
                self.threads[self.current].state = State64::Boundary(stop, captured);
                schedule = true;
                continue;
            }
            let running = self.current;
            let completed_before = self.host.services.completed_frames;
            let has_pacer = self.host.services.has_frame_pacer();
            let call = self.call(stop);
            let sync_before = (
                self.host.services.objects.generation(),
                adv_nt::ntsync::completions(),
                self.live.get(),
            );
            if matches!(stop, Stop64::HostCall(_)) {
                let flow = driver::handle(
                    &mut self.machine,
                    &mut self.host.services,
                    &mut self.host.ext,
                    self.current as u32,
                )?;
                if let Some(flow) = flow {
                    schedule = self.driver_flow(flow)?;
                    if let Some(call) = call {
                        self.called(running, call);
                    }
                    self.frame_boundary(running, schedule)?;
                    self.note_frame_spin_turn(
                        running,
                        turn_started,
                        completed_before,
                        has_pacer,
                        fast,
                    );
                    if !schedule
                        && self.live.get() > 1
                        && (
                            self.host.services.objects.generation(),
                            adv_nt::ntsync::completions(),
                            self.live.get(),
                        ) != sync_before
                    {
                        turn = turn.min(fast.now() + quantum);
                    }
                    continue;
                }
            }
            match stop {
                Stop64::HostCall(0) if self.machine.state.rip == self.exit.0 + 1 => {
                    if let Some(n) = self.threads[self.current].notification.take() {
                        self.machine.state = n.state;
                        if n.index + 1 < self.callbacks.len() {
                            self.notify(n.reason, n.index + 1)?;
                            continue;
                        }
                        if n.reason == 2 {
                            self.threads[self.current].notify = false;
                            continue;
                        }
                    } else if self.current != 0
                        && !self.callbacks.is_empty()
                        && !self.threads[self.current].skip_notifications
                    {
                        self.notify(3, 0)?;
                        continue;
                    }
                    if self.current == 0 {
                        self.end_witness(false);
                        return Ok(FrameExit64::Returned);
                    }
                    let code = self.machine.state.regs[0] as u32;
                    amd64::thread::terminate(
                        &mut nt(&mut self.host, self.current as u32),
                        adv_nt::thread::CURRENT_THREAD,
                        code,
                    )
                    .map_err(|e| format!("thread return: {e:?}"))?;
                    schedule = self.action(Action::ExitThread(self.current as u32, code))?;
                }
                Stop64::HostCall(id) if self.handle_thunk(id)? => {
                    schedule = std::mem::take(&mut self.reschedule);
                }
                Stop64::Budget
                | Stop64::Reschedule
                | Stop64::Backend(adv_machine::amd64::Exit64::Interrupted { .. }) => {
                    schedule = true
                }
                Stop64::Syscall(number) => {
                    let action = amd64::syscall(
                        &mut self.machine,
                        &mut self.process,
                        &mut self.thread,
                        number,
                        &mut nt(&mut self.host, self.current as u32),
                    )
                    .map_err(|error| {
                        format!("AMD64 stopped at {:#x}: {error}", self.machine.state.rip)
                    })?;
                    schedule = self.action(action)?;
                    if schedule && !self.host.ext.get::<process::Children>().pending.is_empty() {
                        self.reschedule = true;
                        if let Some(call) = call {
                            self.called(running, call);
                        }
                        self.frame_boundary(running, schedule)?;
                        return Ok(FrameExit64::Paused);
                    }
                }
                _ => {
                    if !self
                        .thread
                        .deliver(&mut self.machine, self.dispatcher, stop)
                        .map_err(|f| {
                            format!("AMD64 exception {:#x}: {:#x}", f.exception, f.status)
                        })?
                    {
                        return Err(format!(
                            "AMD64 stopped at {:#x}: {stop:?}",
                            self.machine.state.rip
                        ));
                    }
                }
            }
            if let Some(call) = call {
                self.called(running, call);
            }
            self.frame_boundary(running, schedule)?;
            self.note_frame_spin_turn(running, turn_started, completed_before, has_pacer, fast);
            if !schedule
                && self.live.get() > 1
                && (
                    self.host.services.objects.generation(),
                    adv_nt::ntsync::completions(),
                    self.live.get(),
                ) != sync_before
            {
                turn = turn.min(fast.now() + quantum);
            }
        }
    }

    fn note_frame_spin_turn(
        &mut self,
        running: usize,
        turn_started: Instant,
        completed_before: u32,
        has_pacer: bool,
        fast: FastNow,
    ) {
        if !has_pacer {
            return;
        }
        let elapsed_us = fast
            .now()
            .saturating_duration_since(turn_started)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        if let Some(slot) = self.threads.get_mut(running) {
            slot.frame_spin_ran_us = slot.frame_spin_ran_us.saturating_add(elapsed_us);
        }
        if self.host.services.completed_frames != completed_before
            && let Some(until) = self.host.services.next_vsync()
            && let Some(slot) = self.threads.get_mut(running)
        {
            slot.frame_spin_until = Some(until);
            slot.frame_spin_rounds = 0;
        }
    }

    fn frame_boundary(&mut self, running: usize, schedule: bool) -> Result<(), String> {
        if running != self.current || self.finished.is_some() {
            return Ok(());
        }
        match self.threads[running].state {
            State64::Ready if schedule => driver::preempted(
                &mut self.machine.vm,
                &mut self.host.services,
                &mut self.host.ext,
                running as u32,
            )?,
            State64::Driver(..) | State64::Waiting(..) | State64::Front(..) | State64::File => {
                let outcome = driver::flush_on_wait(
                    &mut self.machine.vm,
                    &mut self.host.services,
                    &mut self.host.ext,
                    running as u32,
                );
                let outcome = match outcome {
                    None => {
                        let frame = {
                            let memory =
                                adv_drv::sparse_surface_memory(&mut self.machine.vm.memory);
                            let store = self.host.ext.get_mut::<SurfaceStore>();
                            let flushed = store.flush_context(
                                running as u32,
                                &memory,
                                adv_device::surface::FlushReason::Wait,
                            )?;
                            flushed.then_some(store.stats.presentations)
                        };
                        frame.and_then(|serial| {
                            let mut env = adv_machine::ServiceEnv {
                                context: running as u32,
                                vm: &mut self.machine.vm,
                                services: &mut self.host.services,
                                ext: &mut self.host.ext,
                                thunk: 0,
                            };
                            adv_drv::user::input::presented(env.ext);
                            crate::graphics::frame_completed_service(&mut env, serial)
                        })
                    }
                    other => other,
                };
                match outcome {
                    None => (),
                    Some(adv_machine::ServiceOutcome::Fail(error)) => return Err(error),
                    Some(adv_machine::ServiceOutcome::ExitProcess(code)) => {
                        self.terminate(code)?;
                    }
                    Some(_) => return Err("unexpected frame completion".into()),
                }
            }
            _ => (),
        }
        Ok(())
    }
}
