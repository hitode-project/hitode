//! A single execution owner. Wine's Link holds the per-slot channels, and
//! each parked slot owns both segment bases and the full architectural state.
use super::*;
use adv_drv::win64::{self as driver, Flow};
use adv_machine::{Continuation, Outcome, Resume, Wait, WakeReason, amd64::Context64};
use adv_nt::{
    dispatch::amd64::{self, Action, file, thread::Suspension},
    server,
    status::{self, Error},
};

use adv_sync::background::{Priority, Task};
use std::sync::mpsc;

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

    fn busy(&self) -> bool {
        self.active.is_some() || self.writeback.is_some()
    }
}

enum State64 {
    Stopping(bool),
    File,
    Boundary(Stop64, bool),
    Ready,
    /// A wait of a system call, or of the DirectX method at an address.
    Waiting(Wait, Continuation, Option<u64>, bool),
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
    parked: Option<(Context64<Thread64>, Elf64Thread)>,
    state: State64,
    suspended: Option<Suspension>,
    pub(super) unix: Vec<(adv_unix::sysv64::Call, unix64::Return)>,
    pub(super) callbacks: Vec<amd64::win32k::Callback>,
}

impl ThreadSlot64 {
    pub(super) fn wait(&mut self, wait: Wait, then: Continuation, front: Option<u64>, skip: bool) {
        self.state = State64::Waiting(wait, then, front, skip);
    }
    pub(super) fn suspend_start(&mut self, services: &mut Machine<Cpu>) -> Result<(), String> {
        self.signal_wait = amd64::thread::suspend_signal(&mut service_env(services, 0))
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
        self.services.borrow_mut().sys.current = id as u32;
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
        let mut services = self.services.borrow_mut();
        let mut env = service_env(&mut services, self.current as u32);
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
        slot.suspended = None;
        slot.unix.clear();
        slot.callbacks.clear();
        slot.notification = None;
        let retired = if let Some((context, tls)) = slot.parked.take() {
            tls.retire(&mut self.machine)
                .and(context.thread.retire(&mut self.machine))
        } else {
            self.tls
                .release(&mut self.machine)
                .and(self.thread.release(&mut self.machine))
        };

        self.live.set(self.live.get() - 1);
        let mut services = self.services.borrow_mut();
        // Callbacks of its DirectX calls that will not return.
        adv_dx::win64::abandon(&mut services.ext, teb);
        driver::abandon(&mut services.ext, id as u32);
        let mut env = service_env(&mut services, id as u32);
        super::super::dc64::abandon(&mut env);
        #[cfg(feature = "gpu")]
        adv_dx::d3d9::abandon_thread(&mut env);
        let _ = amd64::complete_io(
            &mut self.process,
            &mut env,
            &mut self.machine.vm.memory,
            false,
            true,
        );
        amd64::win32k::retire(&mut env);
        amd64::thread::take_apc(&mut env);
        server::disconnect_thread(&mut env, id as u32);
        let pid = self.shared.id.get();
        self.shared
            .driver
            .borrow_mut()
            .signals
            .retain(|&(p, t, _)| p != pid || t != id as i32 + 1);
        retired.map_err(|e| format!("retiring AMD64 thread: {e:?}"))
    }

    pub(super) fn fail_process(&mut self, error: String) -> Stop {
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
        self.finished = Some(code);
        Ok(())
    }

    fn driver_flow(&mut self, flow: Flow) -> Result<bool, String> {
        match flow {
            Flow::Run => return Ok(false),
            Flow::Block {
                wait,
                allow_time_skip,
            } => self.threads[self.current].state = State64::Driver(wait, allow_time_skip),
            Flow::HostRequest => {
                self.threads[self.current].state = State64::Driver(Wait::Yield, false)
            }
            Flow::ExitThread(code) => {
                amd64::thread::terminate(
                    &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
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
                let flow = {
                    let mut services = self.services.borrow_mut();
                    let services = &mut *services;
                    driver::start_desktop(
                        &mut self.machine,
                        &mut services.sys.services,
                        &mut services.ext,
                        current as u32,
                        Box::new(|_| adv_machine::ServiceOutcome::Return(status::NOT_SUPPORTED)),
                    )?
                };
                return self.driver_flow(flow);
            }
            Action::Image { base, path, bytes } => {
                self.bind_image(base, &path, &bytes)?;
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
            Action::Yield => {}
            Action::Wait(wait, then, skip) => self.threads[current].wait(wait, then, None, skip),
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
                let mut services = self.services.borrow_mut();
                let mut env = service_env(&mut services, owner.unwrap_or(self.current) as u32);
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
                &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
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
                    let mut services = self.services.borrow_mut();
                    let mut env = service_env(&mut services, id as u32);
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
    fn pauses(&self, deadline: Option<Instant>) -> bool {
        deadline.is_some_and(|end| Instant::now() >= end) || self.yields()
    }

    /// Whether the host has something for the session or the frame it runs for
    /// was presented.
    fn yields(&self) -> bool {
        self.interruptible && self.wake.frontend_pending()
            || self
                .pause_at
                .is_some_and(|frame| self.frames_presented() >= frame)
    }

    /// Poll Wine's registered waits without reissuing an acquisition. Only the
    /// waiting slot runs its continuation. Relative timeouts stay absolute.
    fn select(&mut self, deadline: Option<Instant>) -> Result<bool, String> {
        'select: loop {
            if !self.family_slice {
                self.wake.take_interrupt();
            }
            if self.pauses(deadline) {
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
                let timeout = deadline.map(|end| end.saturating_duration_since(Instant::now()));
                self.wake.wait(timeout).map_err(|e| e.to_string())?;
                continue;
            }
            let mut next = None;
            let mut services = self.services.borrow_mut();
            serve(&mut services)?;
            server::run(&mut service_env(&mut services, self.current as u32));
            drop(services);
            self.signals()?;
            if matches!(self.threads[self.current].state, State64::Stopping(_)) {
                continue;
            }
            let mut services = self.services.borrow_mut();
            for delta in 1..=self.threads.len() {
                let id = (self.current + delta) % self.threads.len();
                let slot = &mut self.threads[id];
                if matches!(slot.state, State64::Exited) {
                    continue;
                }
                if slot.signal_wait {
                    let wake = server::poll_wake(&mut service_env(&mut services, id as u32))
                        .map_err(|e| format!("native resume: {e:?}"))?;
                    let Some(wake) = wake else {
                        continue;
                    };
                    if wake.cookie == 0 {
                        drop(services);
                        self.killed(id)?;
                        continue 'select;
                    }
                    slot.signal_wait = false;
                    if let Some(wait) = slot.suspended.take() {
                        wait.resume();
                    }
                }
                if slot.suspended.is_some() {
                    continue;
                }
                let wake = match &slot.state {
                    State64::Exited | State64::File | State64::Stopping(_) => continue,
                    State64::Boundary(..) if self.workers.files.busy() => continue,
                    State64::Ready | State64::Boundary(..) => None,
                    State64::Driver(wait, _) | State64::Waiting(wait, ..) => {
                        let (reason, until) = match wait {
                            Wait::Yield => (Some(WakeReason::Timeout), None),
                            Wait::Until(t) | Wait::ClockPoll(t) => (None, Some(*t)),
                            Wait::Object { handle, deadline } => (
                                services
                                    .sys
                                    .try_acquire(*handle)
                                    .then_some(WakeReason::Signaled),
                                *deadline,
                            ),
                            Wait::Objects {
                                handles,
                                all,
                                deadline,
                                ..
                            } => (services.sys.try_acquire_objects(handles, *all), *deadline),
                        };
                        let expired = until.is_some_and(|t| t <= services.sys.clock.now_us());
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
                        drop(services);
                        self.switch_to(id)?;
                        let flow = {
                            let mut services = self.services.borrow_mut();
                            let services = &mut *services;
                            driver::resume(
                                &mut self.machine,
                                &mut services.sys.services,
                                &mut services.ext,
                                id as u32,
                                reason,
                            )?
                        };
                        if self.driver_flow(flow)? && self.finished.is_none() {
                            continue 'select;
                        }
                        return Ok(true);
                    }
                    let State64::Waiting(_, then, front, _) =
                        std::mem::replace(&mut slot.state, State64::Ready)
                    else {
                        unreachable!()
                    };
                    if let Some(entry) = front {
                        // The method goes on in its caller's memory and may
                        // call it or wait again, so its thread runs first.
                        drop(services);
                        self.switch_to(id)?;
                        let mut services = self.services.borrow_mut();
                        let mut env = service_env(&mut services, id as u32);
                        env.thunk = self.fronts.dx[&entry].thunk;
                        let outcome = then(&mut env, Resume::Woke(reason));
                        drop(services);
                        self.run_front(entry, Some(outcome))?;
                        if matches!(self.threads[id].state, State64::Waiting(..)) {
                            continue 'select;
                        }
                        return Ok(true);
                    }
                    let mut env = service_env(&mut services, id as u32);
                    let mut outcome = then(&mut env, Resume::Woke(reason));
                    while let Outcome::Defer { then } = outcome {
                        outcome = then(&mut env);
                    }
                    match outcome {
                        Outcome::Return(code) => {
                            let code = amd64::complete_io(
                                &mut self.process,
                                &mut env,
                                &mut self.machine.vm.memory,
                                true,
                                false,
                            )
                            .err()
                            .unwrap_or(code);
                            if let Some((ctx, _)) = &mut slot.parked {
                                ctx.state.regs[0] = code.into();
                            } else {
                                self.machine.state.regs[0] = code.into();
                            }
                        }
                        Outcome::Block {
                            wait,
                            then,
                            allow_time_skip,
                        } => {
                            slot.wait(wait, then, None, allow_time_skip);
                            next = Some(services.sys.clock.now_us());
                            continue;
                        }
                        Outcome::Fail(error) => return Err(error),
                        _ => return Err("unsupported AMD64 wait continuation".into()),
                    }
                }
                drop(services);
                self.switch_to(id)?;
                return Ok(true);
            }
            next = with_notices(&services, next);
            let now = services.sys.clock.now_us();
            drop(services);
            let server = self
                .shared
                .driver
                .borrow()
                .guest_deadline
                .map(|ticks| ticks.div_ceil(10));
            let until = next.into_iter().chain(server).min();
            if !self.family_slice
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
            let remaining = deadline.map(|end| end.saturating_duration_since(Instant::now()));
            let timeout = delay.into_iter().chain(remaining).min();
            self.services.borrow_mut().sys.clock.begin_wait(until);
            let result = self.wake.wait(timeout);
            self.services.borrow_mut().sys.clock.begin_work();
            result.map_err(|e| e.to_string())?;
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
                )
            })
    }

    /// If an active timed wait allows advancing the shared clock to `at`,
    /// return whether every active thread is in a pre-first-frame clock poll.
    pub(super) fn skip_authorization(&self, at: u64, exact: Option<u64>) -> Option<bool> {
        let services = self.services.borrow();
        if self.suspended
            || self.workers.files.busy()
            || services.sys.frame_pacer_input_held()
            || self
                .held_input
                .as_ref()
                .map_or_else(|| adv_drv::user::input::held(&services.ext), |held| held())
        {
            return None;
        }
        let mut startup_poll = services.sys.completed_frames == 0;
        let mut eligible = false;
        for slot in &self.threads {
            let (wait, allowed) = match &slot.state {
                State64::Exited => continue,
                State64::Driver(wait, allowed) | State64::Waiting(wait, _, _, allowed) => {
                    (wait, *allowed)
                }
                _ => return None,
            };
            startup_poll &= matches!(wait, Wait::ClockPoll(_));
            let deadline = match wait {
                Wait::Until(t) | Wait::ClockPoll(t) => Some(*t),
                Wait::Object { deadline, .. } | Wait::Objects { deadline, .. } => *deadline,
                Wait::Yield => None,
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
    fn skip_idle(&self, at: u64, next: Option<u64>) -> bool {
        let Some(source) = &self.time_skip else {
            return false;
        };
        if self.wake.frontend_pending() {
            return false;
        }
        let Some(startup_poll) = self.skip_authorization(at, next) else {
            return false;
        };
        if !source(startup_poll) {
            return false;
        }
        let mut services = self.services.borrow_mut();
        if at <= services.sys.clock.now_us() || !source(startup_poll) {
            return false;
        }
        let delta = services.sys.clock.skip_to(at);
        if delta == 0 {
            return false;
        }
        services.record_time_skip(delta);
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
        let budget = self.machine.execution_budget();
        let quantum = adv_machine::scheduling::DEFAULT_QUANTUM;
        let mut turn = Instant::now() + quantum;
        let mut last_generation = None;
        let mut schedule = std::mem::take(&mut self.reschedule);
        loop {
            if let Some(code) = self.finished {
                return Ok(FrameExit64::Terminated(code));
            }
            let mut now = Instant::now();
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
                if !self.select(deadline)? {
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
                now = Instant::now();
                turn = now + quantum;
                schedule = false;
            }
            self.refresh_time_at(now)?;
            if self.threads[self.current].notify
                && self.threads[self.current].notification.is_none()
            {
                self.notify(2, 0)?;
            }
            let apc = amd64::thread::take_apc(&mut service_env(
                &mut self.services.borrow_mut(),
                self.current as u32,
            ));
            if let Some(apc) = apc {
                if let Some(&entry) = self.fronts.ntdll.get("KiUserApcDispatcher") {
                    self.thread
                        .dispatch_apc(&mut self.machine, entry, apc)
                        .map_err(|s| format!("APC dispatcher: {s:#x}"))?;
                } else {
                    self.machine.state.regs[0] = status::NOT_SUPPORTED.into();
                }
            }
            let (stop, flushed) =
                if let State64::Boundary(stop, flushed) = self.threads[self.current].state {
                    self.threads[self.current].state = State64::Ready;
                    (stop, flushed)
                } else {
                    let end = deadline.map_or(turn, |limit| turn.min(limit));
                    // A direct body runs on the same owner without waiting,
                    // changing threads or entering the server. Retain the
                    // current quantum and poll its deadline on each reentry.
                    let generation = self.shared.driver.borrow().generation;
                    let mut refresh = last_generation.replace(generation) != Some(generation);
                    let mut reentry = false;
                    let stop = loop {
                        if reentry {
                            now = Instant::now();
                        }
                        reentry = true;
                        self.machine
                            .set_execution_budget(Some(end.saturating_duration_since(now)));
                        let stop = self.process.execute(&mut self.machine, refresh);
                        self.machine.set_execution_budget(budget);
                        let stop = stop.map_err(|s| format!("shared mapping: {s:#x}"))?;
                        if let Stop64::HostCall(id) = stop
                            && self.handle_direct(id)?
                        {
                            refresh = false;
                            if self.interruptible && self.wake.frontend_pending() {
                                break Stop64::Budget;
                            }
                            continue;
                        }
                        if matches!(stop, Stop64::Syscall(_)) {
                            self.refresh_time_at(Instant::now())?;
                        }
                        break stop;
                    };
                    (stop, false)
                };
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
            if matches!(stop, Stop64::HostCall(_)) {
                let flow = {
                    let mut services = self.services.borrow_mut();
                    let services = &mut *services;
                    driver::handle(
                        &mut self.machine,
                        &mut services.sys.services,
                        &mut services.ext,
                        self.current as u32,
                    )?
                };
                if let Some(flow) = flow {
                    schedule = self.driver_flow(flow)?;
                    self.frame_boundary(running, schedule)?;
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
                        return Ok(FrameExit64::Returned);
                    }
                    let code = self.machine.state.regs[0] as u32;
                    amd64::thread::terminate(
                        &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
                        adv_nt::thread::CURRENT_THREAD,
                        code,
                    )
                    .map_err(|e| format!("thread return: {e:?}"))?;
                    schedule = self.action(Action::ExitThread(self.current as u32, code))?;
                }
                Stop64::HostCall(id) if self.handle_thunk(id)? => {
                    schedule = std::mem::take(&mut self.reschedule);
                }
                Stop64::Budget => schedule = true,
                Stop64::Syscall(number) => {
                    let action = amd64::syscall(
                        &mut self.machine,
                        &mut self.process,
                        &mut self.thread,
                        number,
                        &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
                    )
                    .map_err(|error| {
                        format!("AMD64 stopped at {:#x}: {error}", self.machine.state.rip)
                    })?;
                    if let Err(code) = amd64::complete_io(
                        &mut self.process,
                        &mut service_env(&mut self.services.borrow_mut(), self.current as u32),
                        &mut self.machine.vm.memory,
                        false,
                        false,
                    ) {
                        self.machine.state.regs[0] = code.into();
                    }
                    schedule = self.action(action)?;
                    if schedule
                        && !self
                            .services
                            .borrow()
                            .ext
                            .get::<process::Children>()
                            .pending
                            .is_empty()
                    {
                        self.reschedule = true;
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
            self.frame_boundary(running, schedule)?;
        }
    }

    fn frame_boundary(&mut self, running: usize, schedule: bool) -> Result<(), String> {
        if running != self.current || self.finished.is_some() {
            return Ok(());
        }
        let mut services_guard = self.services.borrow_mut();
        let services = &mut *services_guard;
        match self.threads[running].state {
            State64::Ready if schedule => driver::preempted(
                &mut self.machine.vm,
                &mut services.sys.services,
                &mut services.ext,
                running as u32,
            )?,
            State64::Driver(..) | State64::Waiting(..) | State64::File => {
                let outcome = driver::flush_on_wait(
                    &mut self.machine.vm,
                    &mut services.sys.services,
                    &mut services.ext,
                    running as u32,
                );
                let outcome = match outcome {
                    None => {
                        let frame = super::super::with_win64_pixels(
                            &mut self.machine.vm.memory,
                            &mut services.cpu,
                            |memory| {
                                let store = services.ext.get_mut::<SurfaceStore>();
                                let flushed = store.flush_context(
                                    running as u32,
                                    memory,
                                    adv_device::surface::FlushReason::Wait,
                                )?;
                                Ok::<_, String>(flushed.then_some(store.stats.presentations))
                            },
                        )?;
                        frame.and_then(|serial| {
                            let mut env = adv_machine::ServiceEnv {
                                context: running as u32,
                                vm: &mut self.machine.vm,
                                services: &mut services.sys.services,
                                ext: &mut services.ext,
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
                        drop(services_guard);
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
