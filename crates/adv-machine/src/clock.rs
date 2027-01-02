//! The single guest time source. timeGetTime, GetTickCount, QueryPerformanceCounter and
//! every wait deadline read this clock, so a run can be made deterministic (virtual time)
//! or recorded and replayed later.
//! AArch64 reads its monotonic counter directly, with integer scaling shared
//! by the machine and service bodies; no guest floating-point flags change.

use crate::{CtxId, Env, Outcome, ServiceEnv, ServiceOutcome, Wait};
use std::cell::Cell;
use std::time::Instant;

/// NT system time of 1970-01-01.
pub const UNIX_EPOCH_SYSTEM_TIME: u64 = 116_444_736_000_000_000;
/// Wall-clock start for virtual-time runs: 2020-01-01T00:00:00Z (deterministic).
const VIRTUAL_START_UNIX: u64 = 1_577_836_800;

/// Maximum unplanned wall-time advance. Expected idle waits are credited in
/// full; time discarded after a stall is never repaid as catch-up work.
pub const MAX_PASSIVE_STEP_US: u64 = 50_000;

#[derive(Clone, Copy)]
enum Allowance {
    Working,
    Until(u64),
    UnboundedWait,
}

#[derive(Clone, Copy, Default)]
struct RealProgress {
    observed_us: u64,
    elapsed_us: u64,
    clamps: u64,
    discarded_us: u64,
    /// The scheduler is idle until a blocked clock read can observe this tick.
    poll_deadline: Option<u64>,
    /// Accepted wall time beyond that tick, shared by every clock consumer.
    deferred_us: u64,
}
impl RealProgress {
    fn observe(&mut self, wall_us: u64, allowance: Allowance, origin_us: u64) -> u64 {
        let delta = wall_us.saturating_sub(self.observed_us);
        self.observed_us = self.observed_us.max(wall_us);
        let limit = match allowance {
            Allowance::Working => MAX_PASSIVE_STEP_US,
            Allowance::Until(deadline) => deadline
                .saturating_sub(origin_us.saturating_add(self.elapsed_us))
                .saturating_add(MAX_PASSIVE_STEP_US),
            Allowance::UnboundedWait => u64::MAX,
        };
        let accepted = delta.min(limit);
        if accepted != delta {
            self.clamps = self.clamps.saturating_add(1);
            self.discarded_us = self.discarded_us.saturating_add(delta - accepted);
        }
        let mut advance = accepted;
        if let Some(deadline) = self.poll_deadline {
            let remaining = deadline.saturating_sub(origin_us + self.elapsed_us);
            if accepted >= remaining {
                self.poll_deadline = None;
                if remaining > 0 && accepted - remaining >= crate::sched::TICK_US {
                    advance = remaining;
                    self.deferred_us = accepted - remaining;
                }
            }
        }
        self.elapsed_us = self.elapsed_us.saturating_add(advance);
        self.elapsed_us
    }
}

#[derive(Clone, Copy)]
pub enum ClockMode {
    /// Wall-clock time since machine start.
    Real {
        started: Instant,
        paused_at: Option<Instant>,
        paused_for_us: u64,
    },
    /// Time moves only when every context is blocked: it jumps to the earliest deadline.
    Virtual(u64),
}

pub struct Clock {
    /// Added to every reading so tick counts don't start at zero (some code treats 0 as unset).
    pub epoch_us: u64,
    /// Added to the wall clock the guest reads; elapsed time does not change.
    pub wall_offset_us: i64,
    state: std::rc::Rc<ClockState>,
}

/// Cached host wall-clock anchor so frequent `system_time()` calls derive UTC
/// from the monotonic counter within a short refresh window instead of calling
/// `SystemTime::now()` on every syscall/server check.
const WALL_ANCHOR_REFRESH_US: u64 = 50_000;

#[derive(Clone, Copy, Default)]
struct WallAnchor {
    wall_us: u64,
    unix_us: u64,
    valid: bool,
}

#[derive(Clone)]
struct ClockState {
    mode: Cell<ClockMode>,
    active_skip_us: Cell<u64>,
    real_progress: Cell<RealProgress>,
    allowance: Cell<Allowance>,
    activity: Cell<u64>,
    poll: Cell<ClockPoll>,
    wall_anchor: Cell<WallAnchor>,
    #[cfg(target_arch = "aarch64")]
    host: CounterClock,
}

impl ClockState {
    #[inline]
    fn raw_wall_us(&self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        {
            self.host.elapsed_us()
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            match self.mode.get() {
                ClockMode::Real { started, .. } => started.elapsed().as_micros() as u64,
                ClockMode::Virtual(_) => 0,
            }
        }
    }
    fn credit_deferred(&self, limit: u64) -> u64 {
        let mut progress = self.real_progress.get();
        let credit = progress.deferred_us.min(limit);
        if credit != 0 {
            progress.elapsed_us += credit;
            progress.deferred_us -= credit;
            self.real_progress.set(progress);
        }
        credit
    }

    fn work(&self) {
        self.credit_deferred(u64::MAX);
        self.activity.set(self.activity.get().wrapping_add(1));
    }
}

/// The same monotonic hardware counter the native executor uses for deadlines.
/// Scaling at construction keeps clock services free of host library calls.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
struct CounterClock {
    origin: u64,
    multiplier: u64,
    shift: u32,
}

#[cfg(target_arch = "aarch64")]
impl CounterClock {
    fn ticks() -> u64 {
        let ticks;
        // SAFETY: the supported AArch64 hosts expose the virtual counter at EL0.
        unsafe { std::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack)) };
        ticks
    }

    fn new() -> Self {
        let frequency: u64;
        // SAFETY: CNTFRQ describes the same accessible virtual counter.
        unsafe {
            std::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack))
        };
        Self::scaled(Self::ticks(), frequency)
    }

    fn scaled(origin: u64, frequency: u64) -> Self {
        let mut shift = 64;
        let multiplier = loop {
            let multiplier = (1_000_000u128 << shift).div_ceil(u128::from(frequency));
            if let Ok(multiplier) = u64::try_from(multiplier) {
                break multiplier;
            }
            shift -= 1;
        };
        Self {
            origin,
            multiplier,
            shift,
        }
    }

    fn elapsed_us(self) -> u64 {
        self.micros(Self::ticks().wrapping_sub(self.origin))
    }

    fn micros(self, ticks: u64) -> u64 {
        ((u128::from(ticks) * u128::from(self.multiplier)) >> self.shift) as u64
    }
}

impl Clone for Clock {
    fn clone(&self) -> Self {
        Self {
            epoch_us: self.epoch_us,
            wall_offset_us: self.wall_offset_us,
            state: std::rc::Rc::new((*self.state).clone()),
        }
    }
}

/// QueryPerformanceFrequency. 10 MHz, as on current Windows.
pub const QPC_FREQ: u64 = 10_000_000;

impl Clock {
    pub fn real() -> Self {
        Self::new(ClockMode::Real {
            started: Instant::now(),
            paused_at: None,
            paused_for_us: 0,
        })
    }

    pub fn virtual_time() -> Self {
        Self::new(ClockMode::Virtual(0))
    }

    fn new(mode: ClockMode) -> Self {
        Self {
            epoch_us: 1_000_000,
            wall_offset_us: 0,
            state: std::rc::Rc::new(ClockState {
                mode: Cell::new(mode),
                active_skip_us: Cell::new(0),
                real_progress: Cell::new(RealProgress::default()),
                allowance: Cell::new(Allowance::Working),
                activity: Cell::new(0),
                poll: Cell::new(ClockPoll::default()),
                wall_anchor: Cell::new(WallAnchor::default()),
                #[cfg(target_arch = "aarch64")]
                host: CounterClock::new(),
            }),
        }
    }

    /// Shared clock storage survives exclusive borrows of the machine.
    pub fn body_pointer(&self) -> *const std::ffi::c_void {
        std::rc::Rc::as_ptr(&self.state).cast()
    }

    /// Counter service, including the two virtual-time observations of NT entry.
    /// # Safety
    /// `state` must come from the live execution owner's `body_pointer`.
    #[inline]
    pub unsafe fn body_counter(state: *const std::ffi::c_void, epoch_us: u64) -> u64 {
        // SAFETY: the owner retains this shared allocation for the run.
        let state = unsafe { &*state.cast::<ClockState>() };
        if let ClockMode::Virtual(time) = state.mode.get() {
            state.mode.set(ClockMode::Virtual(time + 2));
        }
        Self::read(state, epoch_us) * 10
    }

    /// Sample the server's monotonic time in 100 ns ticks without advancing
    /// the guest clock. Virtual time advances on NT entry, so keep that path.
    /// # Safety
    /// `state` must come from the live execution owner's `body_pointer`.
    pub unsafe fn body_time(state: *const std::ffi::c_void, epoch_us: u64) -> Option<u64> {
        // SAFETY: the owner retains this shared allocation for the run.
        let state = unsafe { &*state.cast::<ClockState>() };
        match state.mode.get() {
            ClockMode::Real { .. } => Some(Self::sample(state, epoch_us).0 * 10),
            ClockMode::Virtual(_) => None,
        }
    }

    pub fn is_virtual(&self) -> bool {
        matches!(self.state.mode.get(), ClockMode::Virtual(_))
    }

    pub fn now_us(&self) -> u64 {
        Self::read(&self.state, self.epoch_us)
    }

    #[inline]
    fn read(state: &ClockState, epoch_us: u64) -> u64 {
        let (now, progress) = Self::sample(state, epoch_us);
        if let Some(progress) = progress {
            state.real_progress.set(progress);
        }
        now
    }

    #[inline]
    fn sample(state: &ClockState, epoch_us: u64) -> (u64, Option<RealProgress>) {
        let mut next_progress = None;
        let elapsed = match state.mode.get() {
            ClockMode::Real {
                started,
                paused_at,
                paused_for_us,
            } => {
                let elapsed = || {
                    #[cfg(target_arch = "aarch64")]
                    {
                        state.host.elapsed_us()
                    }
                    #[cfg(not(target_arch = "aarch64"))]
                    {
                        started.elapsed().as_micros() as u64
                    }
                };
                let wall_us = paused_at
                    .map_or_else(elapsed, |at| at.duration_since(started).as_micros() as u64)
                    .saturating_sub(paused_for_us);
                let mut progress = state.real_progress.get();
                let elapsed = progress.observe(
                    wall_us,
                    state.allowance.get(),
                    epoch_us.saturating_add(state.active_skip_us.get()),
                );
                next_progress = Some(progress);
                elapsed
            }
            ClockMode::Virtual(time) => time,
        };
        (
            epoch_us + state.active_skip_us.get() + elapsed,
            next_progress,
        )
    }

    /// Productive work so far, as host calls reported it.
    pub fn activity(&self) -> u64 {
        self.state.activity.get()
    }

    pub fn work(&self) {
        self.state.work();
    }

    /// # Safety
    /// `state` must name the live execution owner's shared clock storage.
    pub unsafe fn body_work(state: *const std::ffi::c_void) {
        let state = unsafe { &*state.cast::<ClockState>() };
        state.work();
    }

    /// Admit a clock read without changing clock or admission state on a wait.
    /// # Safety
    /// `state` must name the live execution owner's shared clock storage.
    pub unsafe fn body_poll(
        state: *const std::ffi::c_void,
        epoch_us: u64,
        context: CtxId,
    ) -> Option<u64> {
        let state = unsafe { &*state.cast::<ClockState>() };
        let (mut now, progress) = Self::sample(state, epoch_us);
        let mode = state.mode.get();
        if matches!(mode, ClockMode::Virtual(_)) {
            now += 1;
        }
        let mut poll = state.poll.get();
        let activity = state.activity.get();
        if poll.next_streak(context, activity, now) >= POLL_STREAK
            || progress.is_some_and(|p| p.deferred_us != 0)
        {
            return None;
        }
        if let ClockMode::Virtual(time) = mode {
            state.mode.set(ClockMode::Virtual(time + 1));
        }
        if let Some(progress) = progress {
            state.real_progress.set(progress);
        }
        poll.record(context, activity, now);
        state.poll.set(poll);
        Some(now)
    }

    /// Only idle host waits may defer a late wake. A runnable peer can
    /// already have observed a later timestamp and must never be rewound.
    pub fn idle_until_poll(&mut self, deadline: u64) {
        self.begin_wait(Some(deadline));
        let mut progress = self.state.real_progress.get();
        progress.poll_deadline = Some(deadline);
        self.state.real_progress.set(progress);
    }

    /// Account the host's planned idle interval. An indefinite object/input
    /// wait permits elapsed wall time; no simulation was runnable in that time.
    pub fn begin_wait(&mut self, deadline: Option<u64>) {
        if matches!(self.state.allowance.get(), Allowance::Working) {
            self.state.credit_deferred(u64::MAX);
        }
        self.now_us();
        self.state
            .allowance
            .set(deadline.map_or(Allowance::UnboundedWait, Allowance::Until));
    }

    /// Settle the prior wait before running contexts again. An early input wake
    /// consumes only actual elapsed time and leaves no future waiting credit.
    pub fn begin_work(&mut self) {
        self.now_us();
        let mut progress = self.state.real_progress.get();
        progress.poll_deadline = None;
        self.state.real_progress.set(progress);
        self.state.allowance.set(Allowance::Working);
    }

    pub fn passive_stalls(&self) -> (u64, u64) {
        let progress = self.state.real_progress.get();
        (progress.clamps, progress.discarded_us)
    }

    pub fn now_ms(&self) -> u32 {
        (self.now_us() / 1000) as u32
    }

    pub fn qpc(&self) -> u64 {
        self.now_us() * (QPC_FREQ / 1_000_000)
    }

    /// A reading the guest can observe (timeGetTime, QPC, ...). In virtual mode every
    /// reading advances time by 1 µs, so busy-waits on the clock terminate.
    pub fn guest_now_us(&mut self) -> u64 {
        if let ClockMode::Virtual(t) = self.state.mode.get() {
            self.state.mode.set(ClockMode::Virtual(t + 1));
        }
        self.now_us()
    }

    /// The guest's UTC time as an NT system time (100 ns units since 1601).
    /// Virtual runs start at a fixed date; real runs read the host's wall
    /// clock. Both add `wall_offset_us`.
    pub fn system_time(&mut self) -> u64 {
        let unix_us = if self.is_virtual() {
            VIRTUAL_START_UNIX * 1_000_000 + self.guest_now_us() - self.epoch_us
        } else {
            let _ = self.guest_now_us();
            let wall_us = self.state.raw_wall_us();
            let anchor = self.state.wall_anchor.get();
            if anchor.valid
                && wall_us >= anchor.wall_us
                && wall_us - anchor.wall_us < WALL_ANCHOR_REFRESH_US
            {
                anchor.unix_us + (wall_us - anchor.wall_us)
            } else {
                // Bracket `SystemTime::now()` with `raw_wall_us()` so a thread
                // preemption between the two reads cannot skew the anchor
                // backwards on the next refresh.
                let (sample_wall_us, mut unix_us) = {
                    let mut best_wall = wall_us;
                    let mut best_unix = 0u64;
                    for _ in 0..3 {
                        let before = self.state.raw_wall_us();
                        let unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_micros() as u64)
                            .unwrap_or(0);
                        let after = self.state.raw_wall_us();
                        best_wall = before + (after.saturating_sub(before)) / 2;
                        best_unix = unix;
                        if after.saturating_sub(before) <= 200 {
                            break;
                        }
                    }
                    (best_wall, best_unix)
                };
                // Clamp sub-50 ms backward jitter (preemption or minor NTP
                // slew) so consecutive reads stay monotonic, while still
                // honoring real wall-clock steps.
                if anchor.valid && sample_wall_us >= anchor.wall_us {
                    let expected = anchor.unix_us + (sample_wall_us - anchor.wall_us);
                    if unix_us < expected && expected - unix_us < 50_000 {
                        unix_us = expected;
                    }
                }
                self.state.wall_anchor.set(WallAnchor {
                    wall_us: sample_wall_us,
                    unix_us,
                    valid: true,
                });
                unix_us
            }
        };
        (UNIX_EPOCH_SYSTEM_TIME + unix_us * 10).saturating_add_signed(self.wall_offset_us * 10)
    }

    /// Virtual mode: move time forward to `us` (never backwards). Real mode: no-op.
    pub fn advance_to(&mut self, us: u64) {
        if let ClockMode::Virtual(t) = self.state.mode.get() {
            self.state
                .mode
                .set(ClockMode::Virtual(t.max(us.saturating_sub(self.epoch_us))));
        }
    }

    /// Explicit user-requested time skipping. The scheduler must first prove
    /// there are no runnable contexts and select an eligible timed deadline.
    /// This never changes a device clock or compensates a passive host stall.
    pub fn skip_to(&mut self, deadline: u64) -> u64 {
        if matches!(
            self.state.mode.get(),
            ClockMode::Real {
                paused_at: Some(_),
                ..
            }
        ) {
            return 0;
        }
        let delta = deadline.saturating_sub(self.now_us());
        match self.state.mode.get() {
            ClockMode::Virtual(time) => self
                .state
                .mode
                .set(ClockMode::Virtual(time.saturating_add(delta))),
            ClockMode::Real { .. } => self
                .state
                .active_skip_us
                .set(self.state.active_skip_us.get().saturating_add(delta)),
        }
        delta
    }

    /// Freeze guest-visible real time while the frontend is backgrounded.
    pub fn pause(&mut self) {
        self.now_us();
        let mut mode = self.state.mode.get();
        if let ClockMode::Real { paused_at, .. } = &mut mode {
            paused_at.get_or_insert_with(Instant::now);
        }
        self.state.mode.set(mode);
    }

    /// Continue real time without counting the interval spent in the background.
    pub fn resume(&mut self) {
        let mut mode = self.state.mode.get();
        if let ClockMode::Real {
            paused_at,
            paused_for_us,
            ..
        } = &mut mode
            && let Some(at) = paused_at.take()
        {
            *paused_for_us += at.elapsed().as_micros() as u64;
        }
        self.state.mode.set(mode);
    }
}

/// Back-to-back reads which prove a context is only polling the clock. Bounded
/// per-item loops read the clock back to back too: Siglus stamps each of 256
/// keys, twice a frame, and a 64-read streak stretched its frames to 200 ms.
pub const POLL_STREAK: u32 = 2048;
/// Longest gap between two reads of one poll: a loop doing real work between
/// reads is not a busy-wait, however often it asks for the time.
const POLL_GAP_US: u64 = 50;

/// The last clock read and how many reads on that context came back to back,
/// with no productive service work and almost no guest time between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockPoll {
    context: Option<CtxId>,
    activity: u64,
    read_us: u64,
    streak: u32,
}

impl ClockPoll {
    fn next_streak(&self, context: CtxId, activity: u64, now: u64) -> u32 {
        if self.context == Some(context)
            && self.activity == activity
            && now.saturating_sub(self.read_us) <= POLL_GAP_US
        {
            self.streak.saturating_add(1)
        } else {
            1
        }
    }

    fn record(&mut self, context: CtxId, activity: u64, now: u64) {
        self.streak = self.next_streak(context, activity, now);
        (self.context, self.activity, self.read_us) = (Some(context), activity, now);
    }
}

impl Clock {
    /// Record one clock read by `context`: the time it observes, or the next
    /// millisecond and the activity its wait starts from once a streak of
    /// reads proves a busy wait.
    fn poll_read(&mut self, context: CtxId) -> Result<u64, (u64, u64)> {
        let now = self.guest_now_us();
        let mut poll = self.state.poll.get();
        let activity = self.activity();
        // An overslept idle tick is already paid for. Advance the machine clock
        // before returning, so QPC, deadlines and other threads see the same time.
        let next_ms = crate::sched::next_tick(now + 1);
        let deferred = self.state.real_progress.get().deferred_us != 0;
        let same_tick = poll.read_us / crate::sched::TICK_US == now / crate::sched::TICK_US;
        poll.record(context, activity, now);
        if deferred && same_tick {
            poll.read_us += self.state.credit_deferred(next_ms - now);
        }
        self.state.poll.set(poll);
        if deferred || poll.streak < POLL_STREAK {
            Ok(poll.read_us)
        } else {
            Err((next_ms, activity))
        }
    }

    /// The time `context` observes when the wait [`Self::poll_read`] asked for ends.
    fn poll_woke(&mut self, context: CtxId, activity: u64) -> u64 {
        let now = self.guest_now_us();
        let mut poll = self.state.poll.get();
        if poll.context == Some(context) && poll.activity == activity {
            poll.read_us = now;
        } else {
            poll.record(context, self.activity(), now);
        }
        self.state.poll.set(poll);
        now
    }
}

/// Read the guest clock for a polling API. A context that does nothing but reread
/// the clock is busy-waiting; once a streak proves it, each read waits for the
/// next millisecond, as a preempted thread would observe, so the spin idles the
/// context and time skipping can reach the time it waits for.
pub fn poll_clock(
    env: &mut Env<'_>,
    finish: impl FnOnce(&mut Env<'_>, u64) -> Outcome + 'static,
) -> Outcome {
    env.sys.poll_observation(crate::Observation::Clock);
    match env.sys.clock.poll_read(env.context) {
        Ok(now) => finish(env, now),
        Err((until, activity)) => Outcome::block_timed(Wait::ClockPoll(until), move |env, _| {
            let now = env.sys.clock.poll_woke(env.context, activity);
            finish(env, now)
        }),
    }
}

/// [`poll_clock`] for a caller that owns [`crate::Services`] without a [`crate::Sys`].
pub fn poll_clock_service(
    env: &mut ServiceEnv<'_>,
    finish: impl FnOnce(&mut ServiceEnv<'_>, u64) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    env.services.poll_observation(crate::Observation::Clock);
    match env.services.clock.poll_read(env.context) {
        Ok(now) => finish(env, now),
        Err((until, activity)) => {
            ServiceOutcome::block_timed(Wait::ClockPoll(until), move |env, _| {
                let now = env.services.clock.poll_woke(env.context, activity);
                finish(env, now)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Allowance, Clock, MAX_PASSIVE_STEP_US, RealProgress};

    // spec: PROC-CLOCK-3, NAT-BODY-18
    #[test]
    fn body_clock_poll_admission_is_shared_and_does_not_change_state_before_waiting() {
        let clock = Clock::virtual_time();
        for _ in 0..super::POLL_STREAK - 1 {
            assert!(unsafe { Clock::body_poll(clock.body_pointer(), clock.epoch_us, 0) }.is_some());
        }
        let before = (clock.now_us(), clock.state.poll.get());
        assert_eq!(
            unsafe { Clock::body_poll(clock.body_pointer(), clock.epoch_us, 0) },
            None
        );
        assert_eq!((clock.now_us(), clock.state.poll.get()), before);
        clock.work();
        assert!(unsafe { Clock::body_poll(clock.body_pointer(), clock.epoch_us, 0) }.is_some());
        assert_eq!(clock.state.poll.get().streak, 1);
        assert!(unsafe { Clock::body_poll(clock.body_pointer(), clock.epoch_us, 1) }.is_some());
        assert_eq!(clock.state.poll.get().streak, 1);
    }

    // spec: WINE-SES-4
    #[test]
    fn a_date_offset_moves_the_wall_clock_alone() {
        const DAY_US: i64 = 86_400_000_000;
        let mut clock = Clock::virtual_time();
        let (wall, elapsed) = (clock.system_time(), clock.now_us());
        for days in [53, -16_800] {
            clock.wall_offset_us = days * DAY_US;
            // Each reading moves virtual time a little, far less than a second.
            let moved = clock.system_time().cast_signed() - wall.cast_signed();
            assert!((0..10_000_000).contains(&(moved - days * DAY_US * 10)));
            assert!(clock.now_us() - elapsed < 1_000_000);
        }
    }

    // spec: NAT-BODY-2
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn counter_scaling_preserves_microseconds_without_floating_point() {
        for frequency in [32768, 1_000_000, 19_200_000, 24_000_000, 1_000_000_000] {
            let clock = super::CounterClock::scaled(0, frequency);
            for ticks in [0, 1, frequency - 1, frequency, frequency + 1, 1 << 48] {
                let reference = u128::from(ticks) * 1_000_000 / u128::from(frequency);
                let got = u128::from(clock.micros(ticks));
                assert!((reference..=reference + 1).contains(&got));
            }
        }
    }

    #[test]
    fn passive_stalls_are_discarded_without_future_catch_up_or_clock_rewind() {
        let mut progress = RealProgress::default();
        assert_eq!(progress.observe(5000, Allowance::Working, 0), 5000);
        assert_eq!(
            progress.observe(2_005_000, Allowance::Working, 0),
            5000 + MAX_PASSIVE_STEP_US
        );
        assert_eq!(
            progress.observe(2_005_001, Allowance::Working, 0),
            5001 + MAX_PASSIVE_STEP_US
        );
        assert_eq!(
            progress.observe(2_000_000, Allowance::Working, 0),
            5001 + MAX_PASSIVE_STEP_US
        );
        assert_eq!(progress.clamps, 1);
        assert_eq!(progress.discarded_us, 2_000_000 - MAX_PASSIVE_STEP_US);
    }

    #[test]
    fn intentional_long_waits_are_not_slowed_but_late_wakeup_is_bounded() {
        let mut exact = RealProgress::default();
        assert_eq!(
            exact.observe(1_000_000, Allowance::Until(2_000_000), 1_000_000),
            1_000_000
        );
        assert_eq!(exact.clamps, 0);
        let mut late = RealProgress::default();
        assert_eq!(
            late.observe(4_000_000, Allowance::Until(2_000_000), 1_000_000),
            1_000_000 + MAX_PASSIVE_STEP_US
        );
        assert_eq!(
            late.observe(4_000_001, Allowance::Working, 1_000_000),
            1_000_001 + MAX_PASSIVE_STEP_US
        );
        // Early input consumes actual elapsed time and cannot lend its unused
        // idle allowance to a later stall while contexts are runnable.
        let mut early = RealProgress::default();
        assert_eq!(
            early.observe(10_000, Allowance::Until(1_000_000), 0),
            10_000
        );
        assert_eq!(
            early.observe(800_000, Allowance::Working, 0),
            10_000 + MAX_PASSIVE_STEP_US
        );
    }

    #[test]
    fn active_skip_and_background_pause_are_separate_from_passive_stalls() {
        let mut clock = Clock::real();
        let start = clock.now_us();
        assert!(clock.skip_to(start + 10_000_000) > 9_000_000);
        assert!(clock.now_us() >= start + 10_000_000);
        assert_eq!(clock.passive_stalls(), (0, 0));
        clock.pause();
        let paused = clock.now_us();
        assert_eq!(clock.skip_to(paused + 10_000_000), 0);
        assert_eq!(clock.now_us(), paused);
        clock.resume();
        assert!(clock.now_us() >= paused);
        let mut indefinite = RealProgress::default();
        assert_eq!(
            indefinite.observe(3_600_000_000, Allowance::UnboundedWait, 0),
            3_600_000_000
        );
    }

    #[test]
    fn paused_real_clock_does_not_advance() {
        let mut clock = Clock::real();
        clock.pause();
        let stopped = clock.now_us();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(clock.now_us(), stopped);
        clock.resume();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(clock.now_us() > stopped);
    }

    fn poll_machine(clock: Clock) -> crate::Machine<adv_cpu::JitCpu> {
        struct EmptyResolver;
        impl crate::Resolver for EmptyResolver {
            fn host_fn(&self, _: &str, _: &str) -> Option<crate::HostFn> {
                None
            }
            fn provides(&self, _: &str) -> bool {
                false
            }
        }
        crate::Machine::new(
            adv_cpu::JitCpu::new(crate::layout::PARK_ADDR, false).unwrap(),
            EmptyResolver,
            clock,
        )
        .unwrap()
    }

    // spec: PROC-CLOCK-3
    #[test]
    fn a_peer_read_while_blocked_cannot_be_rewound_on_resume() {
        let mut machine = poll_machine(Clock::virtual_time());
        let mut env = crate::Env {
            cpu: &mut machine.cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context: 0,
            thunk: 0,
        };
        let mut last = 0;
        for _ in 0..super::POLL_STREAK - 1 {
            match super::poll_clock(&mut env, |_, us| crate::Outcome::Return((us / 1000) as u32)) {
                crate::Outcome::Return(ms) => last = ms,
                _ => panic!("expected immediate return before streak"),
            }
        }
        let target_ms = last + 1;
        let then =
            match super::poll_clock(&mut env, |_, us| crate::Outcome::Return((us / 1000) as u32)) {
                crate::Outcome::Block {
                    wait: crate::Wait::ClockPoll(at),
                    then,
                    ..
                } => {
                    assert_eq!(at, u64::from(target_ms) * 1000);
                    then
                }
                _ => panic!("expected ClockPoll block"),
            };
        env.sys
            .clock
            .advance_to(u64::from(target_ms + 3) * 1000 + 250);
        let peer =
            unsafe { Clock::body_poll(env.sys.clock.body_pointer(), env.sys.clock.epoch_us, 1) }
                .unwrap();
        let first = then(&mut env, crate::Resume::Woke(crate::WakeReason::Timeout));
        assert!(matches!(first, crate::Outcome::Return(ms) if ms == (peer / 1000) as u32));
        assert_eq!(env.sys.clock.state.poll.get().streak, 1);
    }

    // spec: PROC-CLOCK-3, PROC-CLOCK-6
    #[test]
    fn late_idle_polls_advance_the_shared_clock_at_each_tick() {
        // Machine setup can exceed the passive step limit on a busy host.
        let mut clock = Clock::real();
        clock.pause();
        let mut machine = poll_machine(clock);
        let mut env = crate::Env {
            cpu: &mut machine.cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context: 0,
            thunk: 0,
        };
        let read = |env: &mut crate::Env<'_>| {
            super::poll_clock(env, |_, us| crate::Outcome::Return((us / 1000) as u32))
        };
        for _ in 1..super::POLL_STREAK {
            assert!(matches!(read(&mut env), crate::Outcome::Return(_)));
        }
        let crate::Outcome::Block {
            wait: crate::Wait::ClockPoll(deadline),
            then,
            ..
        } = read(&mut env)
        else {
            panic!("expected a clock wait");
        };
        let advance = |clock: &Clock, delta| {
            let mut progress = clock.state.real_progress.get();
            progress.observe(
                progress.observed_us + delta,
                clock.state.allowance.get(),
                clock.epoch_us,
            );
            clock.state.real_progress.set(progress);
        };
        let clock = &mut env.sys.clock;
        clock.idle_until_poll(deadline);
        advance(clock, deadline - clock.now_us() + 3250);
        clock.begin_work();
        let first = then(&mut env, crate::Resume::Woke(crate::WakeReason::Timeout));
        assert!(matches!(first, crate::Outcome::Return(ms) if u64::from(ms) == deadline / 1000));
        assert_eq!(env.sys.clock.qpc(), deadline * 10);
        // The admission gap only proves a busy wait. It cannot discard time.
        advance(&env.sys.clock, 60);
        for tick in 1..=3 {
            let clock = &env.sys.clock;
            let before = clock.now_us();
            assert_eq!(
                unsafe { Clock::body_poll(clock.body_pointer(), clock.epoch_us, 0) },
                None
            );
            assert_eq!(clock.now_us(), before);
            let expected = deadline + tick * 1000;
            assert!(
                matches!(read(&mut env), crate::Outcome::Return(ms) if u64::from(ms) == expected / 1000)
            );
            assert_eq!(env.sys.clock.qpc(), expected * 10);
        }
        env.sys.clock.work();
        assert_eq!(env.sys.clock.now_us(), deadline + 3310);
        assert_eq!(env.sys.clock.passive_stalls(), (0, 0));
    }
}
