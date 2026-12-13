//! Android Dynamic Performance Framework (ADPF) hint session for the threads
//! that produce the interactive frame: the guest execution owner, the GPU owner
//! and guest computation workers, as `adv_sync::interactive` registers them.
//!
//! Reports each completed frame's real non-idle owner work duration once at the
//! `Sys::complete_frame` boundary against a 60 Hz interactive target, without
//! pinning cores or using real-time scheduling (AND-APP-8).
//!
//! Expected workload changes (user input after idle, or a transition frame
//! emerging from low-FPS idle with a sharp work increase) use only public
//! Android 16 (API 36) CPU workload hints (`APerformanceHint_notifyWorkloadReset`,
//! `APerformanceHint_notifyWorkloadIncrease`, and
//! `APerformanceHint_notifyWorkloadSpike`) instead of fabricating inflated work
//! durations.

#[cfg(any(target_os = "android", test))]
mod policy {
    use adv_machine::FrameWork;
    use std::time::{Duration, Instant};

    /// Target active CPU work budget per 60 Hz frame, leaving ~4.2 ms for GPU
    /// submission and SurfaceFlinger composition without flagging light idle
    /// frames as over-budget.
    pub(crate) const TARGET_WORK_NS: i64 = 12_500_000;
    /// Minimum active CPU work for an idle-exit step-up to count as a real
    /// transition (e.g. an un-touched animation jumping from 2 ms to 9+ ms).
    const TRANSITION_WORK_NS: i64 = 8_000_000;
    /// Minimum positive work duration accepted by ADPF (`> 0`).
    const MIN_REPORT_NS: i64 = 100_000;
    /// Upper bound on a single reported frame duration.
    const MAX_REPORT_NS: i64 = 250_000_000;
    /// Wall-clock gap beyond which the guest is treated as low-FPS idle.
    const IDLE_GAP: Duration = Duration::from_millis(40);
    /// Minimum spacing between proactive CPU spike notifications on input.
    const INPUT_SPIKE_COOLDOWN: Duration = Duration::from_millis(80);

    /// Action decided by [`HintPolicy`] for one input event or completed frame.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct HintAction {
        /// Actual completed-frame CPU work duration to report once (never fabricated).
        pub(crate) report_work_ns: Option<i64>,
        /// Reset stale low-load PID history when leaving a low-FPS idle interval.
        pub(crate) reset_cpu: bool,
        /// Notify the scheduler that upcoming frames will carry heavier CPU work.
        pub(crate) increase_cpu: bool,
        /// Notify the scheduler of an imminent single-frame CPU spike.
        pub(crate) spike_cpu: bool,
    }

    /// Pure state machine driving honest per-frame ADPF reports and public CPU
    /// workload transition hints.
    pub(crate) struct HintPolicy {
        last_frame_at: Option<Instant>,
        last_active_ns: Option<i64>,
        last_spike_at: Option<Instant>,
        paused: bool,
        skip_next_frame: bool,
    }

    impl HintPolicy {
        pub(crate) fn new() -> Self {
            Self {
                last_frame_at: None,
                last_active_ns: None,
                last_spike_at: None,
                paused: false,
                skip_next_frame: false,
            }
        }

        pub(crate) fn set_paused(&mut self, paused: bool) -> bool {
            if self.paused == paused {
                return false;
            }
            self.paused = paused;
            // Drop the first frame after returning from a host pause so pause
            // wall time is never reported as active frame work.
            self.skip_next_frame = true;
            if paused {
                self.last_frame_at = None;
                self.last_active_ns = None;
            }
            true
        }

        /// User input arriving while active: emit only public CPU workload
        /// transition hints (never fabricate a work duration).
        pub(crate) fn on_input(&mut self, now: Instant) -> HintAction {
            if self.paused {
                return HintAction::default();
            }
            let cooled = self
                .last_spike_at
                .is_none_or(|at| now.saturating_duration_since(at) >= INPUT_SPIKE_COOLDOWN);
            if !cooled {
                return HintAction::default();
            }
            let from_idle = self
                .last_frame_at
                .is_none_or(|at| now.saturating_duration_since(at) >= IDLE_GAP);
            self.last_spike_at = Some(now);
            HintAction {
                report_work_ns: None,
                reset_cpu: from_idle,
                increase_cpu: from_idle,
                spike_cpu: true,
            }
        }

        /// Observe one committed frame directly from `Sys::complete_frame`.
        /// Reports the frame's real non-idle owner work once.
        pub(crate) fn on_frame(&mut self, now: Instant, work: FrameWork) -> HintAction {
            if self.paused {
                return HintAction::default();
            }
            self.last_frame_at = Some(now);
            if self.skip_next_frame || work.interval_ns == 0 {
                self.skip_next_frame = false;
                self.last_active_ns = None;
                return HintAction::default();
            }
            let actual_ns = clamp_work_ns(work.active_ns);
            let prev_active_ns = self.last_active_ns.replace(actual_ns);
            // If an un-touched transition frame just emerged from low-FPS idle
            // with a clear step-up in CPU work (over budget, or >= 8 ms and at
            // least 2x the preceding idle frame), reset stale low-load history
            // and signal a multi-frame CPU load increase.
            let from_idle = work.interval_ns >= IDLE_GAP.as_nanos() as u64;
            let stepped_up = actual_ns >= TARGET_WORK_NS
                || (actual_ns >= TRANSITION_WORK_NS
                    && prev_active_ns.is_some_and(|prev| actual_ns >= prev.saturating_mul(2)));
            let transition = from_idle && stepped_up;
            HintAction {
                report_work_ns: Some(actual_ns),
                reset_cpu: transition,
                increase_cpu: transition,
                spike_cpu: false,
            }
        }
    }

    fn clamp_work_ns(ns: u64) -> i64 {
        (ns.min(MAX_REPORT_NS as u64) as i64).clamp(MIN_REPORT_NS, MAX_REPORT_NS)
    }
}

#[cfg(any(target_os = "android", test))]
use policy::HintPolicy;

#[cfg(target_os = "android")]
mod android {
    use super::policy::{HintAction, TARGET_WORK_NS};
    use super::*;
    use adv_machine::FrameWork;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr::NonNull;
    use std::sync::Mutex;
    use std::time::Instant;

    #[repr(C)]
    struct APerformanceHintManager {
        _private: [u8; 0],
    }
    #[repr(C)]
    struct APerformanceHintSession {
        _private: [u8; 0],
    }
    #[repr(C)]
    struct AWorkDuration {
        _private: [u8; 0],
    }

    type GetManagerFn = unsafe extern "C" fn() -> *mut APerformanceHintManager;
    type CreateSessionFn = unsafe extern "C" fn(
        *mut APerformanceHintManager,
        *const i32,
        usize,
        i64,
    ) -> *mut APerformanceHintSession;
    type ReportActualFn = unsafe extern "C" fn(*mut APerformanceHintSession, i64) -> libc::c_int;
    type CloseSessionFn = unsafe extern "C" fn(*mut APerformanceHintSession);
    type SetThreadsFn = unsafe extern "C" fn(
        *mut APerformanceHintSession,
        *const libc::pid_t,
        usize,
    ) -> libc::c_int;
    type SetPreferPowerFn = unsafe extern "C" fn(*mut APerformanceHintSession, bool) -> libc::c_int;
    type ReportActual2Fn =
        unsafe extern "C" fn(*mut APerformanceHintSession, *mut AWorkDuration) -> libc::c_int;
    type WorkDurationCreateFn = unsafe extern "C" fn() -> *mut AWorkDuration;
    type WorkDurationReleaseFn = unsafe extern "C" fn(*mut AWorkDuration);
    type WorkDurationSetFn = unsafe extern "C" fn(*mut AWorkDuration, i64);
    type NotifyWorkloadFn = unsafe extern "C" fn(
        *mut APerformanceHintSession,
        bool,
        bool,
        *const c_char,
    ) -> libc::c_int;

    struct WorkDurationApi {
        report_actual2: ReportActual2Fn,
        create: WorkDurationCreateFn,
        release: WorkDurationReleaseFn,
        set_start: WorkDurationSetFn,
        set_total: WorkDurationSetFn,
        set_cpu: WorkDurationSetFn,
    }

    struct Api {
        get_manager: GetManagerFn,
        create_session: CreateSessionFn,
        report_actual: ReportActualFn,
        close_session: CloseSessionFn,
        set_threads: Option<SetThreadsFn>,
        set_prefer_power: Option<SetPreferPowerFn>,
        work_duration: Option<WorkDurationApi>,
        notify_increase: Option<NotifyWorkloadFn>,
        notify_spike: Option<NotifyWorkloadFn>,
        notify_reset: Option<NotifyWorkloadFn>,
    }

    fn monotonic_ns() -> i64 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        time.tv_sec * 1_000_000_000 + time.tv_nsec
    }

    impl Api {
        fn load() -> Option<Self> {
            unsafe fn sym<T>(name: &CStr) -> Option<T> {
                let ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
                if ptr.is_null() {
                    None
                } else {
                    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
                }
            }
            unsafe {
                let work_duration = (|| {
                    Some(WorkDurationApi {
                        report_actual2: sym(c"APerformanceHint_reportActualWorkDuration2")?,
                        create: sym(c"AWorkDuration_create")?,
                        release: sym(c"AWorkDuration_release")?,
                        set_start: sym(c"AWorkDuration_setWorkPeriodStartTimestampNanos")?,
                        set_total: sym(c"AWorkDuration_setActualTotalDurationNanos")?,
                        set_cpu: sym(c"AWorkDuration_setActualCpuDurationNanos")?,
                    })
                })();
                Some(Self {
                    get_manager: sym(c"APerformanceHint_getManager")?,
                    create_session: sym(c"APerformanceHint_createSession")?,
                    report_actual: sym(c"APerformanceHint_reportActualWorkDuration")?,
                    close_session: sym(c"APerformanceHint_closeSession")?,
                    set_threads: sym(c"APerformanceHint_setThreads"),
                    set_prefer_power: sym(c"APerformanceHint_setPreferPowerEfficiency"),
                    work_duration,
                    notify_increase: sym(c"APerformanceHint_notifyWorkloadIncrease"),
                    notify_spike: sym(c"APerformanceHint_notifyWorkloadSpike"),
                    notify_reset: sym(c"APerformanceHint_notifyWorkloadReset"),
                })
            }
        }
    }

    struct Inner {
        api: Option<Api>,
        session: Option<NonNull<APerformanceHintSession>>,
        work_duration: Option<NonNull<AWorkDuration>>,
        /// The registry generation and thread count the session holds.
        generation: u64,
        threads: usize,
        policy: HintPolicy,
    }

    // SAFETY: Every NDK ADPF call is serialized behind `PerformanceHint`'s Mutex
    // and only ever invoked on the single guest execution thread.
    unsafe impl Send for Inner {}

    impl Inner {
        fn apply(&self, action: HintAction, reason: &CStr) {
            let (Some(api), Some(session)) = (&self.api, self.session) else {
                return;
            };
            if action.reset_cpu
                && let Some(notify_reset) = api.notify_reset
            {
                unsafe {
                    notify_reset(session.as_ptr(), true, false, reason.as_ptr());
                }
            }
            if action.increase_cpu
                && let Some(notify_increase) = api.notify_increase
            {
                unsafe {
                    notify_increase(session.as_ptr(), true, false, reason.as_ptr());
                }
            }
            if action.spike_cpu
                && let Some(notify_spike) = api.notify_spike
            {
                unsafe {
                    notify_spike(session.as_ptr(), true, false, reason.as_ptr());
                }
            }
            if let Some(work_ns) = action.report_work_ns {
                self.report_work(api, session, work_ns);
            }
        }

        fn report_work(&self, api: &Api, session: NonNull<APerformanceHintSession>, work_ns: i64) {
            if let (Some(wd_api), Some(wd)) = (&api.work_duration, self.work_duration) {
                let start_ns = monotonic_ns().saturating_sub(work_ns).max(1);
                unsafe {
                    (wd_api.set_start)(wd.as_ptr(), start_ns);
                    (wd_api.set_total)(wd.as_ptr(), work_ns);
                    (wd_api.set_cpu)(wd.as_ptr(), work_ns);
                    if (wd_api.report_actual2)(session.as_ptr(), wd.as_ptr()) == 0 {
                        return;
                    }
                }
            }
            unsafe {
                (api.report_actual)(session.as_ptr(), work_ns);
            }
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            if let Some(api) = &self.api {
                if let (Some(wd_api), Some(wd)) = (&api.work_duration, self.work_duration.take()) {
                    unsafe {
                        (wd_api.release)(wd.as_ptr());
                    }
                }
                if let Some(session) = self.session.take() {
                    unsafe {
                        (api.close_session)(session.as_ptr());
                    }
                }
            }
        }
    }

    pub(crate) struct PerformanceHint {
        inner: Mutex<Inner>,
    }

    impl PerformanceHint {
        /// Opens a session over the registered interactive threads.
        pub(crate) fn start() -> Self {
            let (generation, tids) = adv_sync::interactive::threads();
            let Some(api) = Api::load() else {
                return Self::inactive();
            };
            let manager = unsafe { (api.get_manager)() };
            if manager.is_null() || tids.is_empty() {
                return Self::inactive();
            }
            let session =
                unsafe { (api.create_session)(manager, tids.as_ptr(), tids.len(), TARGET_WORK_NS) };
            let Some(session) = NonNull::new(session) else {
                return Self::inactive();
            };
            if let Some(set_power) = api.set_prefer_power {
                unsafe {
                    set_power(session.as_ptr(), false);
                }
            }
            let work_duration = api
                .work_duration
                .as_ref()
                .and_then(|wd| NonNull::new(unsafe { (wd.create)() }));
            Self {
                inner: Mutex::new(Inner {
                    api: Some(api),
                    session: Some(session),
                    work_duration,
                    generation,
                    threads: tids.len(),
                    policy: HintPolicy::new(),
                }),
            }
        }

        fn inactive() -> Self {
            Self {
                inner: Mutex::new(Inner {
                    api: None,
                    session: None,
                    work_duration: None,
                    generation: 0,
                    threads: 0,
                    policy: HintPolicy::new(),
                }),
            }
        }

        pub(crate) fn is_active(&self) -> bool {
            self.inner.lock().unwrap().session.is_some()
        }

        pub(crate) fn thread_count(&self) -> usize {
            self.inner.lock().unwrap().threads
        }

        /// Follows threads that registered or left since the last call, and
        /// reports whether the session's threads changed. The session keeps
        /// its threads when `setThreads` is unavailable or fails.
        pub(crate) fn refresh_threads(&self) -> bool {
            let mut guard = self.inner.lock().unwrap();
            if adv_sync::interactive::generation() == guard.generation {
                return false;
            }
            let (generation, tids) = adv_sync::interactive::threads();
            if generation == guard.generation || tids.is_empty() {
                return false;
            }
            let (Some(api), Some(session)) = (&guard.api, guard.session) else {
                return false;
            };
            let Some(set_threads) = api.set_threads else {
                return false;
            };
            let changed = unsafe { set_threads(session.as_ptr(), tids.as_ptr(), tids.len()) } == 0;
            if changed {
                guard.generation = generation;
                guard.threads = tids.len();
            }
            changed
        }

        pub(crate) fn set_paused(&self, paused: bool) {
            let mut guard = self.inner.lock().unwrap();
            if !guard.policy.set_paused(paused) {
                return;
            }
            if let (Some(api), Some(session)) = (&guard.api, guard.session)
                && let Some(set_power) = api.set_prefer_power
            {
                unsafe {
                    set_power(session.as_ptr(), paused);
                }
            }
        }

        pub(crate) fn on_input(&self, now: Instant) {
            let mut guard = self.inner.lock().unwrap();
            let action = guard.policy.on_input(now);
            guard.apply(action, c"hitode-input");
        }

        pub(crate) fn on_frame(&self, now: Instant, work: FrameWork) {
            let mut guard = self.inner.lock().unwrap();
            let action = guard.policy.on_frame(now, work);
            guard.apply(action, c"hitode-frame");
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) use android::PerformanceHint;

#[cfg(test)]
mod tests {
    use super::policy::{HintAction, TARGET_WORK_NS};
    use super::*;
    use adv_machine::FrameWork;
    use std::time::{Duration, Instant};

    #[test]
    fn low_fps_idle_frames_report_honest_work_without_fake_boost() {
        let mut policy = HintPolicy::new();
        let t0 = Instant::now();
        // First frame establishes the baseline and reports nothing.
        assert_eq!(
            policy.on_frame(
                t0,
                FrameWork {
                    active_ns: 0,
                    interval_ns: 0,
                },
            ),
            HintAction::default()
        );
        // Normal low-FPS idle frame (50 ms interval, 3 ms real work) must report
        // 3 ms honestly without fabricating an over-budget duration or reset.
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_millis(50),
                FrameWork {
                    active_ns: 3_000_000,
                    interval_ns: 50_000_000,
                },
            ),
            HintAction {
                report_work_ns: Some(3_000_000),
                reset_cpu: false,
                increase_cpu: false,
                spike_cpu: false,
            }
        );
        // Repeated steady low-FPS idle frames keep zero transition hints.
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_millis(100),
                FrameWork {
                    active_ns: 4_000_000,
                    interval_ns: 50_000_000,
                },
            ),
            HintAction {
                report_work_ns: Some(4_000_000),
                reset_cpu: false,
                increase_cpu: false,
                spike_cpu: false,
            }
        );
    }

    #[test]
    fn input_emits_only_cpu_transition_hints_never_fake_duration() {
        let mut policy = HintPolicy::new();
        let t0 = Instant::now();
        // Input before any frame: reset + increase + spike, no fabricated duration.
        assert_eq!(
            policy.on_input(t0),
            HintAction {
                report_work_ns: None,
                reset_cpu: true,
                increase_cpu: true,
                spike_cpu: true,
            }
        );
        // Cooldown prevents spamming during key repeat / drag.
        assert_eq!(
            policy.on_input(t0 + Duration::from_millis(20)),
            HintAction::default()
        );
        // Active steady 60 Hz frame, then input after cooldown: spike only.
        let t1 = t0 + Duration::from_millis(90);
        let _ = policy.on_frame(
            t1,
            FrameWork {
                active_ns: 6_000_000,
                interval_ns: 16_666_667,
            },
        );
        assert_eq!(
            policy.on_input(t1 + Duration::from_millis(10)),
            HintAction {
                report_work_ns: None,
                reset_cpu: false,
                increase_cpu: false,
                spike_cpu: true,
            }
        );
    }

    #[test]
    fn transition_step_up_after_idle_resets_and_increases_while_pause_drops_first_frame() {
        let mut policy = HintPolicy::new();
        let t0 = Instant::now();
        let _ = policy.on_frame(
            t0,
            FrameWork {
                active_ns: 0,
                interval_ns: 0,
            },
        );
        // Establish light idle baseline (3 ms).
        let _ = policy.on_frame(
            t0 + Duration::from_millis(50),
            FrameWork {
                active_ns: 3_000_000,
                interval_ns: 50_000_000,
            },
        );
        // Un-touched transition frame jumping from 3 ms -> 9 ms (under 12.5 ms
        // target, but >= 8 ms and >= 2x baseline) triggers reset + increase.
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_millis(110),
                FrameWork {
                    active_ns: 9_000_000,
                    interval_ns: 60_000_000,
                },
            ),
            HintAction {
                report_work_ns: Some(9_000_000),
                reset_cpu: true,
                increase_cpu: true,
                spike_cpu: false,
            }
        );
        // Over-budget transition frame after idle also triggers reset + increase.
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_millis(170),
                FrameWork {
                    active_ns: (TARGET_WORK_NS + 4_000_000) as u64,
                    interval_ns: 60_000_000,
                },
            ),
            HintAction {
                report_work_ns: Some(TARGET_WORK_NS + 4_000_000),
                reset_cpu: true,
                increase_cpu: true,
                spike_cpu: false,
            }
        );
        // Pausing suppresses hints and drops the first post-resume frame so
        // pause time is never reported as active CPU work.
        assert!(policy.set_paused(true));
        assert_eq!(
            policy.on_input(t0 + Duration::from_secs(2)),
            HintAction::default()
        );
        assert!(policy.set_paused(false));
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_secs(2),
                FrameWork {
                    active_ns: 2_000_000_000,
                    interval_ns: 2_000_000_000,
                },
            ),
            HintAction::default()
        );
        assert_eq!(
            policy.on_frame(
                t0 + Duration::from_millis(2016),
                FrameWork {
                    active_ns: 5_000_000,
                    interval_ns: 16_000_000,
                },
            ),
            HintAction {
                report_work_ns: Some(5_000_000),
                reset_cpu: false,
                increase_cpu: false,
                spike_cpu: false,
            }
        );
    }
}
