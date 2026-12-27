//! Host-side scheduling allowances, independent of guest time and instruction fuel.
use crate::CtxId;
use std::time::{Duration, Instant};

/// The default *guest context* quantum inside a real-time host slice.
/// This is not a Sleep duration and does not advance the guest clock.
pub const DEFAULT_QUANTUM: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    Hard,
    HostSlice,
    Reschedule,
}

/// Ties favor hard failure, then returning to the host, then internal rescheduling.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Allowance {
    pub duration: Duration,
    pub limit: Limit,
}

impl Allowance {
    pub fn choose(
        hard: Option<Duration>,
        host: Option<Duration>,
        reschedule: Option<Duration>,
    ) -> Option<Self> {
        [
            (hard, Limit::Hard),
            (host, Limit::HostSlice),
            (reschedule, Limit::Reschedule),
        ]
        .into_iter()
        .filter_map(|(duration, limit)| duration.map(|duration| Self { duration, limit }))
        .min_by_key(|a| a.duration)
    }
}

/// How long a creator runs on before the thread it starts, about the median
/// start delay on Windows.
const HEAD_START: Duration = Duration::from_micros(100);
/// Guest instructions a creator also completes in its head start, about what a
/// 3 GHz processor retires in the 17 µs before Windows starts a thread at the
/// earliest. Translating the creator's code can take the whole time.
const HEAD_START_WORK: u64 = 50_000;
/// The head start ends after runs that add up to this, whatever the creator
/// completed.
const HEAD_START_LIMIT: Duration = Duration::from_millis(1);
/// What creators and their new threads run ahead of the normal order before it
/// has a turn, so that creating threads cannot starve the others.
const AHEAD_LIMIT: Duration = Duration::from_millis(2);

/// Threads that have not started, each behind its creator (PROC-MACH-14).
/// Empty except just after a thread is created or resumed.
#[derive(Default)]
pub(crate) struct Starting {
    threads: Vec<Start>,
    /// What these ran since the last turn of the normal order.
    ahead: Duration,
}

struct Start {
    id: CtxId,
    creator: CtxId,
    /// When the thread was released, until its creator's run ends.
    created: Option<Instant>,
    ran: Duration,
    retired: u64,
    /// The head start is over and the thread takes its first turn.
    due: bool,
}

impl Starting {
    pub fn hold(&mut self, id: CtxId, creator: CtxId) {
        self.threads.push(Start {
            id,
            creator,
            created: Some(Instant::now()),
            ran: Duration::ZERO,
            retired: 0,
            due: false,
        });
    }

    /// Whether `id` waits behind a creator that can still run.
    pub fn holds(&self, id: CtxId, ready: impl Fn(CtxId) -> bool) -> bool {
        self.threads
            .iter()
            .any(|s| s.id == id && !s.due && ready(s.creator))
    }

    /// The context that runs ahead of the normal order: a thread that is due,
    /// or a creator in its head start.
    pub fn next(&self, ready: impl Fn(CtxId) -> bool) -> Option<CtxId> {
        if self.ahead >= AHEAD_LIMIT {
            return None;
        }
        let due = self.threads.iter().filter(|s| s.due).map(|s| s.id);
        let creators = self.threads.iter().filter(|s| !s.due).map(|s| s.creator);
        due.chain(creators).find(|&id| ready(id))
    }

    /// The normal order had a turn.
    pub fn took_turn(&mut self) {
        self.ahead = Duration::ZERO;
    }

    /// The rest of `creator`'s head start, or another part of it for its work.
    pub fn remaining(&self, creator: CtxId) -> Option<Duration> {
        self.threads
            .iter()
            .filter(|s| !s.due && s.creator == creator)
            .map(|s| HEAD_START.saturating_sub(s.ran))
            .map(|left| if left.is_zero() { HEAD_START } else { left })
            .min()
    }

    /// Spends the head start with the creator's own execution only, so a
    /// quantum or deadline that ends its turn early does not end the head start.
    pub fn ran(&mut self, id: CtxId, started: Instant, elapsed: Duration, retired: u64) {
        if self.threads.is_empty() {
            return;
        }
        let mut ahead = false;
        self.threads.retain_mut(|s| {
            if s.id == id {
                ahead = true;
                return false;
            }
            if s.due || s.creator != id {
                return true;
            }
            ahead = true;
            // The run that released the thread counts from there. How much of
            // its work came after is unknown.
            let time = if let Some(at) = s.created.take() {
                elapsed.saturating_sub(at.saturating_duration_since(started))
            } else {
                s.retired += retired;
                elapsed
            };
            // One long translation spends only one part of the limit.
            s.ran += time.min(HEAD_START);
            s.due =
                s.ran >= HEAD_START_LIMIT || s.ran >= HEAD_START && s.retired >= HEAD_START_WORK;
            true
        });
        if ahead {
            self.ahead += elapsed;
        }
    }

    /// The creator blocked, yielded or waits for its peers.
    pub fn release(&mut self, creator: CtxId) {
        for s in self.threads.iter_mut().filter(|s| s.creator == creator) {
            s.due = true;
        }
    }

    pub fn retire(&mut self, id: CtxId) {
        self.threads.retain(|s| s.id != id);
        self.release(id);
    }
}

/// Owner-lane service per guest context. Includes inline native/interpreted work,
/// synchronous API handlers; excludes background worker time
/// and continuations resumed outside Backend::run. Not CPU utilization.
#[derive(Clone, Debug, Default)]
pub struct ContextRunStats {
    pub runs: u64,
    pub owner_wall_ns: u64,
    pub host_calls: u64,
    pub competing_wall_ns: u64,
}

/// Cheap cumulative diagnostics. Wake lateness is sampled when the scheduler observes
/// a timed wait becoming ready, NOT when that thread subsequently executes.
/// Counters are host observations; no timing is inferred from guest instruction fuel.
#[derive(Clone, Debug, Default)]
pub struct SchedulingStats {
    pub contexts: Vec<ContextRunStats>,
    pub external_interrupts: u64,
    pub internal_preemptions: u64,
    pub polling_rounds: u64,
    /// Polling rounds that waited for a vsync after a frame (PROC-CLOCK-4).
    pub frame_spin_waits: u64,
    pub timed_wakes: u64,
    pub timed_wake_lateness_us_total: u64,
    pub timed_wake_lateness_us_max: u64,
    pub timed_wakes_over_1ms: u64,
    pub bounded_cpu_runs: u64,
    pub cpu_budget_overrun_us_total: u64,
    pub cpu_budget_overrun_us_max: u64,
    pub wake_priority_dispatches: u64,
    pub wake_dispatches: u64,
    pub wake_ready_queue_us_total: u64,
    pub wake_ready_queue_us_max: u64,
    pub timed_dispatches: u64,
    pub timed_dispatch_lateness_us_total: u64,
    pub timed_dispatch_lateness_us_max: u64,
    pub frame_host_yields: u64,
    pub active_time_skips: u64,
    pub active_time_skip_us: u64,
    /// Waits released only by the pre-idle scan: a state change skipped its signal.
    pub missed_signal_wakes: u64,
}

/// Only runnable peers (or waits whose signal can change inside guest execution)
/// require a periodic quantum. Timed sleepers alone require just their deadline.
pub(crate) fn reschedule_after(
    quantum: Duration,
    competitive: bool,
    wake: Option<Duration>,
) -> Option<Duration> {
    [competitive.then_some(quantum), wake]
        .into_iter()
        .flatten()
        .min()
}

impl SchedulingStats {
    pub(crate) fn context_run(&mut self, id: usize, wall: Duration, calls: u64, competing: bool) {
        self.contexts
            .resize_with(self.contexts.len().max(id + 1), Default::default);
        let row = &mut self.contexts[id];
        let ns = wall.as_nanos().min(u128::from(u64::MAX)) as u64;
        row.runs += 1;
        row.owner_wall_ns = row.owner_wall_ns.saturating_add(ns);
        row.host_calls += calls;
        row.competing_wall_ns =
            row.competing_wall_ns
                .saturating_add(if competing { ns } else { 0 });
    }

    pub(crate) fn dispatch(
        &mut self,
        stamp: Option<crate::wake_queue::WakeStamp>,
        now: u64,
        promoted: bool,
    ) {
        self.wake_priority_dispatches += u64::from(promoted);
        if let Some(stamp) = stamp {
            let queued = now.saturating_sub(stamp.observed_us);
            self.wake_dispatches += 1;
            self.wake_ready_queue_us_total = self.wake_ready_queue_us_total.saturating_add(queued);
            self.wake_ready_queue_us_max = self.wake_ready_queue_us_max.max(queued);
            if let Some(deadline) = stamp.deadline_us {
                let late = now.saturating_sub(deadline);
                self.timed_dispatches += 1;
                self.timed_dispatch_lateness_us_total =
                    self.timed_dispatch_lateness_us_total.saturating_add(late);
                self.timed_dispatch_lateness_us_max = self.timed_dispatch_lateness_us_max.max(late);
            }
        }
    }

    pub(crate) fn timed_wake(&mut self, now_us: u64, deadline_us: u64) {
        let late = now_us.saturating_sub(deadline_us);
        self.timed_wakes += 1;
        self.timed_wake_lateness_us_total = self.timed_wake_lateness_us_total.saturating_add(late);
        self.timed_wake_lateness_us_max = self.timed_wake_lateness_us_max.max(late);
        self.timed_wakes_over_1ms += u64::from(late > 1_000);
    }

    pub(crate) fn cpu_run(&mut self, requested: Duration, actual: Duration) {
        let excess = actual
            .saturating_sub(requested)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        self.bounded_cpu_runs += 1;
        self.cpu_budget_overrun_us_total = self.cpu_budget_overrun_us_total.saturating_add(excess);
        self.cpu_budget_overrun_us_max = self.cpu_budget_overrun_us_max.max(excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn us(n: u64) -> Option<Duration> {
        Some(Duration::from_micros(n))
    }
    // spec: PROC-MACH-14
    #[test]
    fn a_head_start_counts_only_the_creators_time_after_creation() {
        let mut starting = Starting::default();
        let begun = Instant::now();
        starting.hold(2, 1);
        assert!(starting.holds(2, |_| true));
        assert!(
            !starting.holds(2, |_| false),
            "a blocked creator holds nobody"
        );
        assert!(!starting.holds(3, |_| true));
        // The run began long before it created the thread.
        let created = starting.threads[0].created.unwrap();
        let early = begun.checked_sub(HEAD_START * 4).unwrap();
        let before = created.duration_since(early);
        let work = HEAD_START_WORK;
        starting.ran(1, early, before + HEAD_START / 4, work);
        assert!(starting.holds(2, |_| true));
        assert_eq!(starting.remaining(1), Some(HEAD_START * 3 / 4));
        assert_eq!(starting.remaining(3), None);
        // Another context's run spends nothing.
        starting.ran(3, begun, HEAD_START * 4, work);
        assert!(starting.holds(2, |_| true));
        starting.ran(1, begun, HEAD_START / 2, work);
        assert!(starting.holds(2, |_| true));
        starting.ran(1, begun, HEAD_START / 4, 0);
        assert!(!starting.holds(2, |_| true));
        // Time spent on translation leaves the creator its work, within the
        // limit.
        starting.retire(2);
        starting.hold(2, 1);
        starting.ran(1, begun, Duration::ZERO, 0);
        starting.ran(1, begun, HEAD_START_LIMIT * 2, work / 2);
        assert!(starting.holds(2, |_| true));
        assert_eq!(starting.remaining(1), Some(HEAD_START));
        starting.ran(1, begun, Duration::ZERO, work / 2);
        assert!(!starting.holds(2, |_| true));
        starting.retire(2);
        starting.hold(2, 1);
        starting.ran(1, begun, Duration::ZERO, 0);
        for _ in 0..10 {
            assert!(starting.holds(2, |_| true));
            starting.ran(1, begun, HEAD_START, 0);
        }
        assert!(!starting.holds(2, |_| true));
        // Then the thread takes its turn, unless these had enough of them.
        assert_eq!(starting.next(|_| true), None);
        starting.took_turn();
        assert_eq!(starting.next(|_| true), Some(2));
        starting.ran(2, begun, DEFAULT_QUANTUM, 0);
        assert!(starting.threads.is_empty());
        starting.hold(2, 1);
        assert_eq!(starting.next(|_| true), Some(1));
        assert_eq!(starting.next(|_| false), None);
        starting.retire(2);
        starting.hold(4, 1);
        starting.release(1);
        assert!(!starting.holds(4, |_| true));
        starting.retire(4);
        starting.hold(5, 1);
        starting.retire(5);
        assert!(starting.threads.is_empty());
    }
    #[test]
    fn no_quantum_poll_when_only_timed_sleepers_remain() {
        let quantum = Duration::from_micros(1000);
        assert_eq!(reschedule_after(quantum, false, us(16_667)), us(16_667));
        assert_eq!(reschedule_after(quantum, false, None), None);
        assert_eq!(reschedule_after(quantum, true, us(16_667)), us(1000));
        assert_eq!(reschedule_after(quantum, true, us(125)), us(125));
        assert_eq!(reschedule_after(quantum, false, us(0)), us(0));
    }
    #[test]
    fn dispatch_latency_includes_ready_queue_time() {
        let mut stats = SchedulingStats::default();
        stats.dispatch(
            Some(crate::wake_queue::WakeStamp {
                observed_us: 1500,
                deadline_us: Some(1000),
                priority: Default::default(),
            }),
            2500,
            true,
        );
        assert_eq!(stats.wake_ready_queue_us_total, 1000);
        assert_eq!(stats.timed_dispatch_lateness_us_total, 1500);
        stats.dispatch(
            Some(crate::wake_queue::WakeStamp {
                observed_us: 3000,
                deadline_us: None,
                priority: Default::default(),
            }),
            3000,
            false,
        );
        assert_eq!(stats.wake_dispatches, 2);
        assert_eq!(stats.timed_dispatches, 1);
        assert_eq!(stats.wake_priority_dispatches, 1);
    }
    #[test]
    fn earliest_deadline_limits_cpu_not_the_host_slice() {
        let a = Allowance::choose(us(30_000_000), us(8_000), us(125)).unwrap();
        assert_eq!(a.limit, Limit::Reschedule);
        assert_eq!(a.duration, Duration::from_micros(125));
    }
    #[test]
    fn hard_deadline_wins_ties() {
        assert_eq!(
            Allowance::choose(us(100), us(100), us(100)).unwrap().limit,
            Limit::Hard
        );
    }
    #[test]
    fn host_slice_wins_a_quantum_tie() {
        assert_eq!(
            Allowance::choose(None, us(100), us(100)).unwrap().limit,
            Limit::HostSlice
        );
    }
    #[test]
    fn absent_quantum_preserves_existing_budget() {
        assert_eq!(
            Allowance::choose(us(500), us(800), None).unwrap().limit,
            Limit::Hard
        );
        assert!(Allowance::choose(None, None, None).is_none());
    }
    #[test]
    fn zero_is_observable_and_must_not_enter_cpu() {
        assert_eq!(
            Allowance::choose(us(500), us(800), us(0)).unwrap().duration,
            Duration::ZERO
        );
    }
    #[test]
    fn telemetry_distinguishes_lateness_and_backend_overrun() {
        let mut stats = SchedulingStats::default();
        stats.timed_wake(5_000, 1_000);
        stats.timed_wake(10_000, 10_000);
        stats.cpu_run(Duration::from_micros(100), Duration::from_micros(350));
        stats.cpu_run(Duration::from_micros(100), Duration::from_micros(10));
        assert_eq!(stats.timed_wakes, 2);
        assert_eq!(stats.timed_wakes_over_1ms, 1);
        assert_eq!(stats.timed_wake_lateness_us_max, 4_000);
        assert_eq!(stats.cpu_budget_overrun_us_total, 250);
        assert_eq!(stats.bounded_cpu_runs, 2);
    }
}
