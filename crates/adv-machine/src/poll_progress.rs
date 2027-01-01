//! Productive polling (PROC-CLOCK-5): a real core runs a Sleep(0) loop at full
//! speed. A loop that repeats an earlier yield interval, the same host calls,
//! guest instructions and yield site, observes nothing new, so its polling
//! round may wait. A loop doing new work between yields, such as skipping text,
//! must run on at once, even when only its instruction count tells it apart.
//! Explicit observations also admit an earlier quiet round (PROC-CLOCK-7),
//! provided the machine sees no intervening delivery or productive host call.
//!
//! Between observations a guest is deterministic. An interval that read no
//! clock and saw no event changes only through its own computation or another
//! context's memory. One longer than a memory spin's lap, the yield call and a
//! test, is computing, such as a script interpreter yielding after a fixed
//! number of steps, and is never a repeat. What an interval observed also
//! bounds its round: a quiet interval that read no clock sees nothing new
//! before the next delivery or deadline (PROC-CLOCK-6). An unclassified host
//! call may read anything, so it keeps the clock's ticks.
//!
//! The i386 scheduler and the AMD64 session own their threads differently. They
//! share these intervals, what a call observes and when a round may wait.

/// Recent yield intervals a repeat may match; covers loops with several yields.
const HISTORY: usize = 4;
/// Repeats before a loop counts as polling. Iteration-paced work breaks its
/// repeats within a few dozen yields; a loop waiting for time or input does not.
const STREAK: u32 = 64;
/// Consecutive repeats before a quiet-only interval may wait early (PROC-CLOCK-7).
/// Requiring a full `HISTORY` window of consecutive repeats prevents active
/// script loops that occasionally revisit an opcode within the 4-entry history
/// from triggering false millisecond idles, while still idling genuine quiet
/// poll loops in fewer than 10 iterations.
const QUIET_STREAK: u32 = HISTORY as u32;
/// Guest instructions above which an interval that observed nothing computes.
/// A memory spin's lap, Sleep(0) through its system call and a flag test,
/// takes tens; a stepped interpreter's slice takes thousands or more.
const SPIN_LAP: u64 = 1024;

/// What a host call that is not work tells the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    /// It gave up the processor; it read nothing.
    Yield,
    /// It read the message queue.
    Event,
    /// An immediate object wait timed out. Only a full streak permits rest.
    Object,
    /// It read a clock.
    Clock,
}

/// Proof and timing of a complete real-time polling round.
pub struct PollRound {
    pub(crate) settled: bool,
    pub(crate) timeless: bool,
    pub(crate) paced: bool,
}

impl PollRound {
    /// No context read a clock or did work: only a delivery or a deadline can
    /// change what the calls of this round observe. Guest memory may still
    /// change, so a caller also needs a proof that the round's state returned.
    pub fn timeless(&self) -> bool {
        self.timeless
    }

    /// Each ready context reports whether it ran and yielded this round and
    /// its interval history. The early quiet proof needs a retained wake.
    /// Skipping always requires the full proof, even for paced frames.
    pub fn waiting<'a>(
        mut ready: impl Iterator<Item = (bool, &'a PollProgress)> + Clone,
        deliveries: bool,
        paced: impl FnOnce() -> bool,
        skipping: impl FnOnce() -> bool,
    ) -> Option<Self> {
        // In a mixed workload the round usually fails here. Do not read
        // other contexts' histories until all ready contexts have yielded.
        let (polled, first) = ready.next()?;
        if !polled || ready.clone().any(|(polled, _)| !polled) {
            return None;
        }
        let mut settled = first.settled();
        let mut quiet = first.quiet();
        let mut timeless = first.timeless();
        for (_, progress) in ready {
            settled &= progress.settled();
            quiet &= progress.quiet();
            timeless &= progress.timeless();
        }
        let paced = paced();
        (settled || (paced || deliveries && quiet) && !skipping()).then_some(Self {
            settled,
            timeless,
            paced,
        })
    }
}

/// The yield intervals of a context.
#[derive(Clone, Copy, Debug, Default)]
pub struct PollProgress {
    /// Order-sensitive hash of the host calls since the last yield.
    current: u64,
    /// Guest instructions completed since the last yield.
    retired: u64,
    history: [u64; HISTORY],
    next: usize,
    /// Consecutive intervals that matched an earlier one.
    repeats: u32,
    /// This interval contains unclassified or productive work.
    work: bool,
    /// This interval read a clock or saw an event.
    sensed: bool,
    object: bool,
    /// This interval read a clock.
    clock: bool,
    quiet: bool,
    /// The last closed interval read a clock.
    read_clock: bool,
    /// Message peeks it is inside, whose nested calls are part of the peek.
    peeks: u32,
}

impl PollProgress {
    pub fn begin_peek(&mut self) {
        self.peeks += 1;
    }

    /// True when the peek found something, which is new work.
    pub fn end_peek(&mut self, empty: bool) -> bool {
        self.peeks -= 1;
        if !empty {
            self.new_work();
        }
        !empty
    }

    pub(crate) fn peeking(&self) -> bool {
        self.peeks != 0
    }

    /// What a call observed, given what its implementation reported.
    pub fn classify(&self, reported: Option<Observation>) -> Option<Observation> {
        reported.or(self.peeking().then_some(Observation::Event))
    }

    /// A native body did the work of guest code over `bytes` of memory.
    pub fn body(&mut self, entry: u64, bytes: u64) {
        self.mix(entry);
        self.ran(bytes);
    }

    pub fn call(&mut self, thunk: u64, observation: Option<Observation>) {
        self.work |= observation.is_none();
        self.object |= observation == Some(Observation::Object);
        self.sensed |= matches!(
            observation,
            Some(Observation::Event | Observation::Clock | Observation::Object)
        );
        if observation == Some(Observation::Clock) {
            self.read_clock();
        }
        self.mix(thunk ^ 0x100);
    }

    /// Guest code read a clock without a host call: RDTSC, a direct body or a
    /// shared clock field.
    pub(crate) fn read_clock(&mut self) {
        self.sensed = true;
        self.clock = true;
    }

    /// A direct body read the message queue without a host call.
    pub(crate) fn saw_event(&mut self) {
        self.sensed = true;
    }

    /// Guest instructions completed by one run of the context.
    pub fn ran(&mut self, retired: u64) {
        self.retired = self.retired.wrapping_add(retired);
    }

    /// A new interval may have changed what another process polls.
    pub(crate) fn repeated(&self) -> bool {
        self.repeats != 0
    }

    /// The context yielded at `site`, closing its interval.
    pub fn yielded(&mut self, site: u64) {
        let retired = std::mem::take(&mut self.retired);
        self.mix(retired);
        self.mix(site);
        let interval = std::mem::take(&mut self.current);
        let computing = !std::mem::take(&mut self.sensed) && retired > SPIN_LAP;
        let repeat = !computing && self.history.contains(&interval);
        let work = std::mem::take(&mut self.work);
        self.repeats = if repeat {
            self.repeats.saturating_add(1)
        } else {
            0
        };
        let required = if std::mem::take(&mut self.object) {
            STREAK
        } else {
            QUIET_STREAK
        };
        self.quiet = !work && self.repeats >= required;
        self.read_clock = std::mem::take(&mut self.clock);
        self.history[self.next] = interval;
        self.next = (self.next + 1) % HISTORY;
    }

    /// The context yielded after an interval whose state is witnessed. How
    /// many instructions it took tells nothing more, so the history stays.
    pub fn witnessed(&mut self) {
        self.current = 0;
        self.retired = 0;
        self.sensed = false;
        self.object = false;
        self.quiet = !std::mem::take(&mut self.work);
        self.read_clock = std::mem::take(&mut self.clock);
    }

    /// Its last `STREAK` intervals were repeats: it only polls.
    pub fn settled(&self) -> bool {
        self.repeats >= STREAK
    }

    pub fn quiet(&self) -> bool {
        self.quiet
    }

    /// Its last interval read a clock, so the next tick may change it.
    #[cfg(test)]
    pub(crate) fn reads_clock(&self) -> bool {
        self.read_clock
    }

    /// Its last interval was quiet and read no clock: only a delivery or a
    /// deadline can change what it observes.
    pub(crate) fn timeless(&self) -> bool {
        self.quiet && !self.read_clock
    }

    pub fn new_work(&mut self) {
        self.work = true;
        self.quiet = false;
    }

    fn mix(&mut self, value: u64) {
        self.current = mixed(self.current, value);
    }
}

/// An order-sensitive hash of `value` after `hash`.
fn mixed(hash: u64, value: u64) -> u64 {
    (hash.rotate_left(7) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

const RETRY_ROUNDS: u32 = 16;
type Yielded = (crate::CtxId, Option<u32>, adv_cpu::ArchitecturalState);

/// Only a candidate for an event wait pays for a checked lap. The active
/// proof never crosses a host return or a delivery.
#[derive(Default)]
pub(crate) struct Proof {
    before: Option<Vec<Yielded>>,
    retry: u32,
}

impl Proof {
    pub(super) fn active(&self) -> bool {
        self.before.is_some()
    }
}

impl<B: adv_cpu::backend::Backend> crate::Machine<B> {
    fn poll_registers(&mut self) -> Option<Vec<Yielded>> {
        let mut ready = Vec::new();
        for entry in self.sys.wakes.entries() {
            let id = entry.id;
            let ctx = &self.sys.contexts[id as usize];
            if !ctx.is_ready() {
                continue;
            }
            let site = match &ctx.state {
                crate::State::Ready {
                    resume: Some(crate::ReadyResume::Woke { origin, .. }),
                } => Some(origin.ret_eip),
                crate::State::Ready { resume: None } => None,
                _ => return None,
            };
            let regs = if self.loaded == Some(id) {
                self.cpu.capture_architecture().ok()?
            } else {
                self.cpu
                    .saved_architecture(self.regs.get(id as usize)?.as_ref()?)?
            };
            ready.push((id, site, regs));
        }
        Some(ready)
    }

    pub(super) fn end_poll_proof(&mut self) {
        if self.poll_proof.before.take().is_some() {
            self.poll_proof.retry = RETRY_ROUNDS;
            self.cpu.finish_poll();
        }
    }

    /// None requests one further round in Tier 0. A failed proof keeps the
    /// ordinary millisecond cadence and backs off for sixteen such rounds.
    pub(super) fn poll_returned(&mut self) -> Option<bool> {
        if let Some(before) = self.poll_proof.before.take() {
            let same = self.cpu.finish_poll() && self.poll_registers().as_ref() == Some(&before);
            if !same {
                self.poll_proof.retry = RETRY_ROUNDS;
                self.sys.clock.work();
            }
            return Some(same);
        }
        if self.poll_proof.retry != 0 {
            self.poll_proof.retry -= 1;
            return Some(false);
        }
        if let Some(before) = self.poll_registers()
            && self.cpu.watch_poll(1 << 14)
        {
            self.poll_proof.before = Some(before);
            return None;
        }
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YIELD: u32 = 9;

    /// One interval: `calls`, `retired` instructions, then a Sleep(0).
    fn interval(progress: &mut PollProgress, calls: &[(u32, Option<Observation>)], retired: u64) {
        for &(call, observation) in calls {
            progress.call(call.into(), observation);
        }
        progress.ran(retired);
        progress.call(YIELD.into(), Some(Observation::Yield));
        progress.yielded(0x40);
    }

    // spec: PROC-CLOCK-5
    #[test]
    fn a_different_high_half_is_a_new_call_or_yield_site() {
        for (call, site) in [(1u64 << 32, 0), (0, 1u64 << 32)] {
            let mut progress = PollProgress::default();
            for _ in 0..=STREAK {
                interval(&mut progress, &[], 10);
            }
            assert!(progress.settled());
            progress.ran(10);
            progress.call(call + u64::from(YIELD), Some(Observation::Yield));
            progress.yielded(site + 0x40);
            assert!(!progress.settled());
        }
    }

    #[test]
    fn two_yield_loops_settle_and_new_work_unsettles_at_once() {
        let mut progress = PollProgress::default();
        for _ in 0..STREAK {
            interval(&mut progress, &[(1, None), (2, None), (3, None)], 10);
            interval(&mut progress, &[(4, None)], 10);
        }
        assert!(progress.settled());
        interval(
            &mut progress,
            &[(1, None), (5, None), (2, None), (3, None)],
            10,
        );
        assert!(!progress.settled());
        interval(&mut progress, &[(4, None)], 10);
        interval(&mut progress, &[(3, None), (2, None), (1, None)], 10);
        assert!(!progress.settled(), "order is part of the interval");
    }

    #[test]
    fn direct_body_peeks_are_observations_not_computation() {
        // A hundred empty peeks completed in guest code, then the handoff.
        let mut progress = PollProgress::default();
        for _ in 0..=STREAK {
            progress.saw_event();
            interval(&mut progress, &[], 3_000);
        }
        assert!(progress.settled() && progress.timeless());
    }

    #[test]
    fn one_more_instruction_is_new_work() {
        let mut progress = PollProgress::default();
        for _ in 0..=STREAK {
            interval(&mut progress, &[(1, None)], 10);
        }
        assert!(progress.settled());
        interval(&mut progress, &[(1, None)], 11);
        assert!(!progress.settled());
    }

    #[test]
    fn a_computing_interval_never_repeats() {
        // A stepped interpreter: the same slice, then Sleep(0), observing nothing.
        let mut progress = PollProgress::default();
        for _ in 0..=STREAK {
            interval(&mut progress, &[], 30_000);
            assert!(!progress.quiet() && !progress.settled());
        }
    }

    #[test]
    fn a_heavy_clock_poll_repeats_and_reads_the_clock() {
        // GetTickCount between heavy slices, read from the shared clock page.
        let mut progress = PollProgress::default();
        for _ in 0..=STREAK {
            progress.read_clock();
            interval(&mut progress, &[], 30_000);
        }
        assert!(progress.quiet() && progress.settled() && progress.reads_clock());
        assert!(!progress.timeless());
        // timeGetTime as a host call counts the same.
        for _ in 0..=QUIET_STREAK {
            interval(&mut progress, &[(2, Some(Observation::Clock))], 30_000);
        }
        assert!(progress.quiet() && progress.reads_clock());
    }

    #[test]
    fn event_polls_and_memory_spins_repeat_without_the_clock() {
        let mut progress = PollProgress::default();
        for _ in 0..=QUIET_STREAK {
            interval(&mut progress, &[(3, Some(Observation::Event))], 30_000);
        }
        assert!(progress.timeless());
        let mut spin = PollProgress::default();
        for _ in 0..=QUIET_STREAK {
            interval(&mut spin, &[], 40);
        }
        assert!(spin.timeless());
        // An unclassified call may read something that changes with time.
        let mut unknown = PollProgress::default();
        for _ in 0..=STREAK {
            interval(&mut unknown, &[(4, None)], 40);
        }
        assert!(unknown.settled() && !unknown.timeless());
    }

    // spec: PROC-CLOCK-5, PROC-CLOCK-7
    #[test]
    fn a_round_waits_for_the_proof_its_contexts_and_skipping_allow() {
        let polled = |laps, observation| {
            let mut progress = PollProgress::default();
            for _ in 0..=laps {
                interval(&mut progress, &[(1, observation)], 10);
            }
            progress
        };
        let quiet = polled(QUIET_STREAK, Some(Observation::Clock));
        let settled = polled(STREAK, None);
        let busy = polled(0, None);
        let waits = |ready: &[&PollProgress], paced, deliveries, skipping| {
            PollRound::waiting(
                ready.iter().map(|&p| (true, p)),
                deliveries,
                || paced,
                || skipping,
            )
            .is_some()
        };
        assert!(!waits(&[], true, true, false));
        // A full proof needs nothing else, a quiet one a wake and no skipping.
        assert!(waits(&[&settled], false, false, true));
        assert!(waits(&[&quiet], false, true, false));
        assert!(!waits(&[&quiet], false, false, false));
        assert!(!waits(&[&quiet], false, true, true));
        // One context without a proof keeps all of them running.
        assert!(!waits(&[&settled, &busy], false, true, false));
        assert!(!waits(&[&quiet, &busy], false, true, false));
        // The same proof must cover the entire round.
        assert!(!waits(&[&settled, &quiet], false, true, false));
        // A paced frame stands in for the proof, except while skipping.
        assert!(waits(&[&busy], true, false, false));
        assert!(!waits(&[&busy], true, false, true));
    }

    // spec: PROC-CLOCK-6, PROC-CLOCK-7
    #[test]
    fn every_ready_context_must_poll_and_one_clock_read_bounds_the_round() {
        let mut event = PollProgress::default();
        let mut clock = PollProgress::default();
        for _ in 0..=QUIET_STREAK {
            interval(&mut event, &[(1, Some(Observation::Event))], 10);
            interval(&mut clock, &[(2, Some(Observation::Clock))], 10);
        }
        let round = |polled, other| {
            let ready = [(true, &event), (polled, other)];
            PollRound::waiting(ready.into_iter(), true, || false, || false)
        };
        assert!(round(false, &clock).is_none());
        assert!(!round(true, &clock).unwrap().timeless);
        assert!(round(true, &event).unwrap().timeless);
    }

    // spec: PROC-CLOCK-7
    #[test]
    fn calls_inside_a_peek_are_part_of_it_until_it_finds_something() {
        let mut progress = PollProgress::default();
        let peek = |progress: &mut PollProgress, empty| {
            progress.begin_peek();
            let inner = progress.classify(None);
            assert_eq!(inner, Some(Observation::Event));
            progress.call(7, inner);
            let found = progress.end_peek(empty);
            assert_eq!(progress.classify(None), None);
            interval(progress, &[], 10);
            found
        };
        for _ in 0..=QUIET_STREAK {
            assert!(!peek(&mut progress, true));
        }
        assert!(progress.quiet());
        assert!(peek(&mut progress, false));
        assert!(!progress.quiet());
    }

    // spec: PROC-CLOCK-5, PROC-CLOCK-7
    #[test]
    fn interleaved_quiet_intervals_do_not_idle_early() {
        // A script loop that peeks and yields per opcode repeats common opcodes
        // within the 4-slot history window while still executing varied work.
        let mut progress = PollProgress::default();
        for step in 0..200u64 {
            let retired = if step % 3 == 0 { 1287 } else { 1500 + step };
            progress.saw_event();
            progress.read_clock();
            interval(&mut progress, &[], retired);
            assert!(
                !progress.quiet() && !progress.settled(),
                "false quiet idle at step {step}"
            );
        }
    }
}
