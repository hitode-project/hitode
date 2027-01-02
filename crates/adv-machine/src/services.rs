//! Architecture-independent host services shared by Win32 (`Sys`) and Win64 sessions.
//!
//! [`Services`] owns the guest clock, object/handle table, process identity,
//! frame pacing/accounting, scheduler diagnostics and shared guest-counter pool.
//! [`ServiceEnv`] pairs [`Services`] with a [`GuestVm`] and [`Ext`] so host
//! subsystems (drivers, NT services, DirectX) can serve both x86-32 and AMD64
//! guests without constructing a 32-bit [`crate::Machine`].

use std::sync::Arc;

use adv_cpu::GuestMem;

use crate::Sys;
use crate::clock::Clock;
use crate::ext::Ext;
use crate::frame_load::{FrameObserver, FrameWork};
use crate::frame_spin::FramePacer;
use crate::guest_vm::GuestVm;
use crate::guest_words::GuestWordPool;
use crate::outcome::{Resume, WakeReason};
use crate::process;
use crate::sched::{CtxId, Handle, Object, Objects, Wait};
use crate::schedule_trace::ScheduleTrace;
use crate::scheduling::SchedulingStats;
use crate::stats::Stats;
use crate::wake_queue::WakePriority;

/// Calling convention for a guest call requested via [`ServiceOutcome::Call`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallAbi {
    /// Microsoft x64 / i386 stdcall.
    Windows,
    /// System V (x86-64 SysV / i386 16-byte aligned cdecl).
    Unix,
}

/// Architecture-neutral continuation run when a guest call returns or a wait ends.
pub type ServiceContinuation = Box<dyn FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome>;

/// Architecture-neutral continuation run after a frame handoff or host request.
pub type ServiceDeferred = Box<dyn FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome>;

/// What an architecture-neutral host service handler asks its runner to do next.
pub enum ServiceOutcome {
    Return(u32),
    Return64(u64),
    Call {
        target: u64,
        abi: CallAbi,
        args: Vec<u64>,
        then: ServiceContinuation,
    },
    Block {
        wait: Wait,
        then: ServiceContinuation,
        allow_time_skip: bool,
    },
    Defer {
        then: ServiceDeferred,
    },
    HostRequest {
        then: ServiceDeferred,
    },
    ExitThread(u32),
    ExitProcess(u32),
    Fail(String),
}

impl ServiceOutcome {
    pub fn call(
        target: u64,
        abi: CallAbi,
        args: impl Into<Vec<u64>>,
        then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
    ) -> Self {
        Self::Call {
            target,
            abi,
            args: args.into(),
            then: Box::new(then),
        }
    }

    pub fn block(
        wait: Wait,
        then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
    ) -> Self {
        Self::Block {
            allow_time_skip: matches!(wait, Wait::Until(_)),
            wait,
            then: Box::new(then),
        }
    }

    pub fn block_timed(
        wait: Wait,
        then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
    ) -> Self {
        Self::Block {
            wait,
            then: Box::new(then),
            allow_time_skip: true,
        }
    }

    pub fn defer(then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static) -> Self {
        Self::Defer {
            then: Box::new(then),
        }
    }

    pub fn host_request(
        then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
    ) -> Self {
        Self::HostRequest {
            then: Box::new(then),
        }
    }
}

/// Changes that can invalidate a polling round (PROC-CLOCK-7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollGeneration {
    work: u64,
    objects: u64,
    deliveries: Option<u64>,
}

impl PollGeneration {
    /// Invalidate quiet intervals on any change. Only an object change or a
    /// delivery requires every ready context to take another turn. Repeated
    /// productive calls can still qualify under the full proof (PROC-CLOCK-5).
    pub fn restart_round(&mut self, current: Self, invalidate: impl FnOnce()) -> bool {
        if *self == current {
            return false;
        }
        let restart = self.objects != current.objects || self.deliveries != current.deliveries;
        *self = current;
        invalidate();
        restart
    }
}

/// Architecture-independent host services owned by a process.
pub struct Services {
    pub clock: Clock,
    /// Personality and subsystem service storage hooks for direct bodies.
    pub body_services: Vec<fn(&Sys, &Ext, &mut adv_cpu::body::Services)>,
    /// Shared execution wake for input, server, media, I/O and APC deliveries.
    pub poll_wake: Option<adv_sync::WakeEvent>,
    pub objects: Objects,
    pub guest_words: GuestWordPool,
    /// Presentation sequence for diagnostics, advanced by the graphics front.
    pub frame: u32,
    /// Complete presentations available to the frontend.
    pub completed_frames: u32,
    pub pid: u32,
    pub process_identity: Arc<process::ProcessIdentity>,
    /// The program is known to draw frames without pause and to poll for
    /// messages between them (PROC-CLOCK-8).
    pub paces_frames: bool,
    /// Host-side cost accounting; timings only when enabled.
    pub stats: Stats,
    /// Scheduler latency observations, independent of optional execution profiling.
    pub scheduling: SchedulingStats,
    /// The host display's frame clock for frame spins (PROC-CLOCK-4).
    pub(crate) frame_pacer: Option<Arc<dyn FramePacer>>,
    /// Host observer notified once on each completed frame with its real
    /// non-idle owner work duration.
    pub(crate) frame_observer: Option<std::rc::Rc<FrameObserver>>,
    pub schedule_trace: ScheduleTrace,
    /// Waits a signal released: host work that moves it woke a guest.
    pub(crate) released_waits: u64,
    /// The PEB new Win32 threads point at.
    pub peb: u32,
    /// Standalone Win64 flag: the next timed wait keeps its exact deadline.
    pub keep_exact_deadline: bool,
    /// Vsync a yield of the context that submitted a frame waits for, read by
    /// runners without a [`Sys`] (PROC-CLOCK-8).
    submitted_vsync: Option<(CtxId, u64)>,
    /// Set by `note_poll_work` inside `ServiceEnv`; drained by Win32 `Sys`.
    pub(crate) service_poll_work: bool,
    /// The runner proves that a round's state returned before it waits for
    /// deliveries alone, so a failed try of an object is an observation. Loops
    /// that bound their tries are common, and elsewhere those keep ticking.
    pub proves_polls: bool,
    /// What the running host call observed, if its implementation said so.
    poll_observed: Option<crate::Observation>,
    /// Recorded when `set_event_object` signals an event; drained by Win32 `Sys`.
    pub(crate) pending_signal: Option<(Handle, CtxId)>,
    /// Count of frame completions recorded inside Win32 [`ServiceEnv`]; drained
    /// into [`Sys::complete_frame`] by [`crate::Env::with_service_env`].
    pub(crate) pending_frame_completions: u32,
    /// Set by [`Self::submit_frame`] inside Win32 [`ServiceEnv`]; drained into
    /// [`Sys::submitted_frame`] by [`crate::Env::with_service_env`].
    pub(crate) pending_submitted_frame: bool,
    /// Set by [`Self::arm_timer`] inside Win32 [`ServiceEnv`]; drained into
    /// [`Sys::wake`] by [`crate::Env::with_service_env`].
    pub(crate) pending_timer_wake: bool,
    /// Latest audio service timestamp observed for the current Win32 context.
    pub(crate) current_audio_service_us: Option<u64>,
    /// Calling guest thread ID for text records when active on Win32 (`0` on Win64).
    pub current_thread_id: u32,
}

impl Services {
    /// Create a standalone host-services container with the default PID (`0x1000`).
    pub fn new(clock: Clock) -> Self {
        Self::with_pid(clock, 0x1000)
    }

    /// Create a standalone host-services container with an explicit process ID.
    pub fn with_pid(clock: Clock, pid: u32) -> Self {
        Self {
            clock,
            body_services: Vec::new(),
            poll_wake: None,
            objects: Objects::default(),
            guest_words: GuestWordPool::default(),
            frame: 0,
            completed_frames: 0,
            pid,
            process_identity: process::ProcessIdentity::new(pid),
            paces_frames: false,
            stats: Stats::new(),
            scheduling: SchedulingStats::default(),
            frame_pacer: None,
            frame_observer: None,
            schedule_trace: ScheduleTrace::default(),
            released_waits: 0,
            peb: crate::layout::PEB_ADDR,
            keep_exact_deadline: false,
            submitted_vsync: None,
            service_poll_work: false,
            proves_polls: false,
            poll_observed: None,
            pending_signal: None,
            pending_frame_completions: 0,
            pending_submitted_frame: false,
            pending_timer_wake: false,
            current_audio_service_us: None,
            current_thread_id: 0,
        }
    }

    /// Last audio service timestamp observed for the current context.
    pub fn last_audio_service_us(&self) -> Option<u64> {
        self.current_audio_service_us
    }

    /// Install or clear the host display frame clock on a standalone [`Services`].
    pub fn set_frame_pacer(&mut self, pacer: Option<Arc<dyn FramePacer>>) {
        self.frame_pacer = pacer;
    }

    /// The attached host display frame clock, if any.
    pub fn frame_pacer(&self) -> Option<&Arc<dyn FramePacer>> {
        self.frame_pacer.as_ref()
    }

    /// Whether a host display frame clock is attached (`PROC-CLOCK-4`).
    pub fn has_frame_pacer(&self) -> bool {
        self.frame_pacer.is_some()
    }

    /// Whether the attached host frame clock reports a held key or mouse button.
    pub fn frame_pacer_input_held(&self) -> bool {
        self.frame_pacer
            .as_ref()
            .is_some_and(|pacer| pacer.input_held())
    }

    /// The next vsync timestamp on the guest clock.
    pub fn next_vsync(&self) -> Option<u64> {
        let until = self.frame_pacer.as_ref()?.until_vsync()?;
        Some(self.clock.now_us() + until.as_micros() as u64)
    }

    /// Install an observer invoked once at every committed frame boundary.
    pub fn set_frame_observer(&mut self, observer: Option<Arc<dyn Fn(FrameWork) + Send + Sync>>) {
        self.frame_observer = observer.map(|notify| std::rc::Rc::new(FrameObserver::new(notify)));
    }

    /// Share the frame clock across the process family.
    pub fn inherit_frame_observer(&mut self, parent: &Self) {
        self.frame_observer = parent.frame_observer.clone();
    }

    /// Exclude a wait by the execution owner from the family's frame time.
    pub fn observe_frame_idle(&self, time: std::time::Duration) {
        if let Some(observer) = &self.frame_observer {
            observer.idle(time);
        }
    }

    /// Non-idle owner time since the last observed frame across the process
    /// family. Zero before the first frame or without an observer.
    pub fn current_frame_active_ns(&self, now: std::time::Instant) -> u64 {
        self.frame_observer
            .as_ref()
            .map_or(0, |observer| observer.current(now).active_ns)
    }

    /// Number of waits released by host signals.
    pub fn released_waits(&self) -> u64 {
        self.released_waits
    }

    /// Record a signal-released wait (used by standalone schedulers).
    pub fn note_released_wait(&mut self) {
        self.released_waits += 1;
    }

    /// Register a hook that populates [`adv_cpu::body::Services`] in registration order.
    pub fn add_body_services(&mut self, hook: fn(&Sys, &Ext, &mut adv_cpu::body::Services)) {
        if !self
            .body_services
            .iter()
            .any(|existing| std::ptr::fn_addr_eq(*existing, hook))
        {
            self.body_services.push(hook);
        }
    }

    /// Reset an event handle in `objects`.
    pub fn reset_event(&mut self, h: Handle) -> bool {
        match self.objects.get_mut_preserving_context(h) {
            Some(Object::Event { signaled, .. }) => {
                *signaled = false;
                true
            }
            _ => false,
        }
    }

    /// Signal an event handle in `objects` and publish its change for waiters.
    pub fn set_event(&mut self, h: Handle) -> bool {
        self.set_event_object(h, WakePriority::Normal, None)
    }

    /// Release a mutex handle owned by the current context and wake waiters.
    pub fn release_mutex(&mut self, h: Handle) {
        let Some(Object::Mutex { owner, recursion }) = self.objects.get_mut_preserving_context(h)
        else {
            unreachable!()
        };
        *recursion -= 1;
        if *recursion == 0 {
            *owner = None;
            self.objects.sync_handle_context_index(h);
            self.objects.mark_changed(h, WakePriority::Normal);
        }
    }

    /// Arm a waitable timer handle in `objects`.
    pub fn arm_timer(&mut self, handle: Handle, deadline: u64, period_us: u64) -> bool {
        if !self.objects.arm_timer(handle, deadline, period_us) {
            return false;
        }
        self.pending_timer_wake = true;
        true
    }

    /// Signal an event handle in `objects` and publish its change for waiters.
    pub fn set_event_object(
        &mut self,
        h: Handle,
        priority: WakePriority,
        signaler: Option<CtxId>,
    ) -> bool {
        match self.objects.get_mut_preserving_context(h) {
            Some(Object::Event { signaled, .. }) => {
                *signaled = true;
                self.objects.mark_changed(h, priority);
                if let Some(signaler) = signaler {
                    self.pending_signal = Some((h, signaler));
                }
                true
            }
            _ => false,
        }
    }

    /// Note productive polling work inside a [`ServiceEnv`] call.
    pub fn note_poll_work(&mut self) {
        self.service_poll_work = true;
    }

    /// Take and clear what [`Self::note_poll_work`] noted.
    pub fn take_poll_work(&mut self) -> bool {
        std::mem::take(&mut self.service_poll_work)
    }

    /// Classify this host call as a clock read, empty message peek or yield.
    pub fn poll_observation(&mut self, observation: crate::Observation) {
        self.poll_observed = Some(observation);
    }

    /// Take the observation of the host call that ran.
    pub fn take_poll_observation(&mut self) -> Option<crate::Observation> {
        self.poll_observed.take()
    }

    /// Productive work, object changes and host deliveries so far. A change
    /// of any invalidates a quiet round (PROC-CLOCK-7).
    pub fn poll_generation(&self) -> PollGeneration {
        PollGeneration {
            work: self.clock.activity(),
            objects: self.objects.generation(),
            deliveries: self.poll_wake.as_ref().map(|wake| wake.generation()),
        }
    }

    /// When a timer due at `at` expires: on a tick in real time (PROC-CLOCK-6).
    pub fn timer_tick(&self, at: u64) -> u64 {
        if self.clock.is_virtual() {
            at
        } else {
            crate::sched::next_tick(at)
        }
    }

    /// Settle the deadline of a wait that the running call of a standalone
    /// (non-`Sys`) runner blocks in.
    pub fn settle_wait(&mut self, wait: &mut crate::Wait) {
        let exact = self.take_exact_deadline();
        self.round_wait(wait, exact);
    }

    /// Move the deadline of `wait` to its timer tick, unless it is `exact`.
    pub(crate) fn round_wait(&self, wait: &mut crate::Wait, exact: bool) {
        if !exact && !self.clock.is_virtual() {
            wait.round_to_tick();
        }
    }

    /// Defer [`Sys::complete_frame`] to the enclosing Win32 [`crate::Env::with_service_env`].
    pub fn note_frame_completed(&mut self) {
        self.pending_frame_completions = self.pending_frame_completions.saturating_add(1);
    }

    /// Advance completed-frame counters for a standalone (non-`Sys`) runner.
    pub fn complete_frame_accounting(&mut self, context: CtxId) {
        self.completed_frames = self.completed_frames.wrapping_add(1);
        if let Some(budget) = &mut self.stats.frame_budget {
            budget.mark_frame(u64::from(self.completed_frames));
        }
        if let Some(observer) = &self.frame_observer {
            observer.frame(std::time::Instant::now());
        }
        self.schedule_trace.host_counts(context);
    }

    /// Expire waitable timers due at or before `now_us` once per scheduler pass.
    pub fn expire_timers_at(&mut self, now_us: u64) {
        self.objects.expire_timers(now_us);
    }

    /// Non-blocking check of a waitable object after [`Self::expire_timers_at`]
    /// has already run for the current scheduler pass.
    pub fn try_acquire_polled(&mut self, current: CtxId, h: Handle) -> bool {
        crate::sched::poll_object(&mut self.objects, &[], h, current, true)
    }

    /// Non-consuming readiness check for a newly installed wait.
    pub fn is_wait_ready(&mut self, current: CtxId, wait: &Wait) -> bool {
        match wait {
            Wait::Yield => true,
            Wait::Until(t) | Wait::ClockPoll(t) => *t <= self.clock.now_us(),
            Wait::Object { handle, deadline } => {
                deadline.is_some_and(|t| t <= self.clock.now_us())
                    || crate::sched::poll_object(&mut self.objects, &[], *handle, current, false)
            }
            Wait::Objects {
                handles,
                all,
                deadline,
                ..
            } => {
                deadline.is_some_and(|t| t <= self.clock.now_us())
                    || if *all {
                        !handles.is_empty()
                            && handles.iter().all(|&h| {
                                crate::sched::poll_object(&mut self.objects, &[], h, current, false)
                            })
                    } else {
                        handles.iter().any(|&h| {
                            crate::sched::poll_object(&mut self.objects, &[], h, current, false)
                        })
                    }
            }
        }
    }

    /// Acquire a wait set after [`Self::expire_timers_at`] has already run for
    /// the current scheduler pass, without partially consuming an unsatisfied WaitAll.
    pub fn try_acquire_objects_polled(
        &mut self,
        current: CtxId,
        handles: &[Handle],
        all: bool,
    ) -> Option<WakeReason> {
        crate::sched::poll_objects(&mut self.objects, &[], handles, current, all)
    }

    /// Non-blocking check of a waitable object for a standalone (non-`Sys`) runner.
    pub fn try_acquire(&mut self, current: CtxId, h: Handle) -> bool {
        self.expire_timers_at(self.clock.now_us());
        self.try_acquire_polled(current, h)
    }

    /// Acquire a wait set without partially consuming an unsatisfied WaitAll,
    /// for a standalone (non-`Sys`) runner.
    pub fn try_acquire_objects(
        &mut self,
        current: CtxId,
        handles: &[Handle],
        all: bool,
    ) -> Option<WakeReason> {
        self.expire_timers_at(self.clock.now_us());
        self.try_acquire_objects_polled(current, handles, all)
    }

    /// Record an explicit clock jump performed by an external scheduler.
    pub fn record_time_skip(&mut self, advanced: u64) {
        self.scheduling.active_time_skips += 1;
        if let Some(diagnostics) = &mut self.stats.wait_diagnostics {
            diagnostics.skip(advanced);
        }
        self.scheduling.active_time_skip_us =
            self.scheduling.active_time_skip_us.saturating_add(advanced);
    }

    /// Direct-body service pointers for a standalone (non-`Sys`) runner.
    pub fn body_services(&self, context: CtxId) -> adv_cpu::body::Services {
        adv_cpu::body::Services {
            clock: self.clock.body_pointer(),
            context,
            epoch_us: self.clock.epoch_us,
            ..Default::default()
        }
    }

    /// Mark that the next timed wait should keep its exact deadline.
    pub fn mark_exact_deadline(&mut self) {
        self.keep_exact_deadline = true;
    }

    /// Take and clear the exact-deadline flag.
    pub fn take_exact_deadline(&mut self) -> bool {
        std::mem::take(&mut self.keep_exact_deadline)
    }

    /// Record the vsync target of a frame `context` submitted.
    pub fn submit_frame(&mut self, context: CtxId) {
        self.pending_submitted_frame = true;
        if self.paces_frames {
            let vsync = self.next_vsync();
            self.record_submitted_frame(context, vsync);
        }
    }

    pub(crate) fn record_submitted_frame(&mut self, context: CtxId, vsync: Option<u64>) {
        self.submitted_vsync = vsync.map(|vsync| (context, vsync));
    }

    /// Take the vsync deadline of the frame `context` submitted if input is not
    /// held and it is still ahead.
    pub fn take_submitted_vsync(&mut self, context: CtxId) -> Option<u64> {
        let (_, vsync) = self.submitted_vsync.take_if(|&mut (by, _)| by == context)?;
        let held = self.frame_pacer.as_ref().is_none_or(|p| p.input_held());
        (!held && vsync > self.clock.now_us()).then_some(vsync)
    }
}

/// Architecture-neutral host service environment shared by Win32 and Win64 handlers.
pub struct ServiceEnv<'a> {
    /// Guest identity of this call.
    pub context: CtxId,
    pub vm: &'a mut dyn GuestVm,
    pub services: &'a mut Services,
    pub ext: &'a mut Ext,
    /// Index of the thunk being handled (`0` outside 32-bit thunk tables).
    pub thunk: u32,
}

impl ServiceEnv<'_> {
    /// Immutable view of the current guest's memory.
    pub fn mem(&self) -> &dyn GuestMem {
        self.vm.mem()
    }

    /// Mutable view of the current guest's memory.
    pub fn mem_mut(&mut self) -> &mut dyn GuestMem {
        self.vm.mem_mut()
    }

    /// Whether the current guest uses 64-bit pointers.
    pub fn is_64(&self) -> bool {
        self.vm.mem().ptr_width() == 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Wait;

    // spec: PROC-CLOCK-6
    #[test]
    fn waits_end_on_a_tick_unless_marked_exact_or_virtual() {
        let mut real = Services::new(Clock::real());
        assert_eq!(
            [0, 1, 1000, 1001].map(|at| real.timer_tick(at)),
            [0, 1000, 1000, 2000]
        );
        let mut settled = |exact| {
            let mut wait = Wait::Until(1500);
            if exact {
                real.mark_exact_deadline();
            }
            real.settle_wait(&mut wait);
            wait.deadline()
        };
        assert_eq!(settled(true), Some(1500));
        // The mark is spent on one wait.
        assert_eq!(settled(false), Some(2000));
        let mut wait = Wait::Until(1500);
        let mut fixed = Services::new(Clock::virtual_time());
        fixed.settle_wait(&mut wait);
        assert_eq!(wait.deadline(), Some(1500));
        assert_eq!(fixed.timer_tick(1500), 1500);
    }

    // spec: PROC-CLOCK-5, PROC-CLOCK-7
    #[test]
    fn observations_are_taken_once_and_wakes_change_the_generation() {
        let mut services = Services::new(Clock::real());
        services.poll_observation(crate::Observation::Event);
        assert_eq!(
            services.take_poll_observation(),
            Some(crate::Observation::Event)
        );
        assert_eq!(services.take_poll_observation(), None);
        let wake = adv_sync::WakeEvent::new().unwrap();
        services.poll_wake = Some(wake.clone());
        let mut generation = services.poll_generation();
        let mut invalidations = 0;
        let mut check = |services: &Services| {
            let restart =
                generation.restart_round(services.poll_generation(), || invalidations += 1);
            (restart, invalidations)
        };
        wake.notify();
        assert_eq!(check(&services), (false, 0));
        services.clock.work();
        assert_eq!(check(&services), (false, 1));
        assert_eq!(check(&services), (false, 1));
        wake.signal();
        assert_eq!(check(&services), (true, 2));
        let event = services.objects.insert(Object::Event {
            manual_reset: true,
            signaled: false,
        });
        assert!(services.set_event(event));
        assert_eq!(check(&services), (true, 3));
    }

    #[test]
    fn polled_acquire_observes_hoisted_timer_expiry() {
        let mut services = Services::new(Clock::virtual_time());
        let now = services.clock.now_us();
        let timer = services.objects.insert(Object::Timer {
            manual_reset: true,
            signaled: false,
            deadline: None,
            period_us: 0,
        });
        assert!(services.arm_timer(timer, now + 1_000, 0));
        services.expire_timers_at(now + 500);
        assert!(!services.try_acquire_polled(0, timer));
        assert_eq!(services.try_acquire_objects_polled(0, &[timer], true), None);

        services.expire_timers_at(now + 1_000);
        assert!(services.try_acquire_polled(0, timer));
        assert_eq!(
            services.try_acquire_objects_polled(0, &[timer], true),
            Some(WakeReason::Objects {
                index: 0,
                abandoned: false,
            })
        );
    }
}
