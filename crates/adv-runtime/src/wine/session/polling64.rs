//! Polling rounds of an AMD64 process (PROC-CLOCK-5, PROC-CLOCK-6,
//! PROC-CLOCK-7). [`PollProgress`] holds the proof that a thread only polls,
//! as for i386 contexts. This module tells it what each turn of a [`Session64`]
//! thread did, and decides when all threads that can run have polled once.
//!
//! What calls observe is no proof that a round may outlast the next tick.
//! Translated code loads the shared clock fields and memory that a device or
//! another process can store to without a report, and a loop that only counts
//! its laps repeats its calls as well. So a round that looks timeless first
//! has to return to its own state under a witness ([`Machine64::watch_state`]):
//! every register of the threads that can run, and every byte they stored to.
//! What such a round does next depends on nothing but deliveries and
//! deadlines, and its process sleeps like one whose threads all block.
//!
//! The witness stays over that sleep. After a wake the threads look again and,
//! finding nothing, are back in the proven state after a single lap. The first
//! sign of work, or a lap much longer than the proven one, ends the witness,
//! and translated code goes on from that instruction.
//!
//! [`Machine64::watch_state`]: adv_machine::amd64::Machine64::watch_state
use super::*;
use adv_machine::{
    Observation, PollProgress, PollRound, Wait, amd64::ArchitecturalState64, sched,
    services::PollGeneration,
};
use adv_nt::win32k::{Query, application_callback};

/// What a thread's turns show about its polling.
#[derive(Default)]
pub(super) struct Poller {
    progress: PollProgress,
    /// Its last turn ended in a yield.
    yielded: bool,
    /// It yielded since the round began.
    polled: bool,
    /// The queries it is inside, with the depth of Unix calls around each.
    queries: Vec<(usize, Query)>,
}

impl Poller {
    /// Repeated yield intervals show nothing but polling.
    fn proven(&self) -> bool {
        self.yielded && (self.progress.settled() || self.progress.quiet())
    }

    /// Guest code ran for `retired` instructions.
    pub fn ran(&mut self, retired: u64) {
        self.progress.ran(retired);
    }

    pub fn counter(&mut self, number: u32) {
        self.progress.call(number.into(), Some(Observation::Clock));
    }

    #[cfg(feature = "gpu")]
    pub fn command(&mut self, entry: u64, size: u64) {
        self.body(entry, size);
        self.progress.new_work();
    }

    /// Key queries need the full repeat proof. A changed key or result
    /// changes the interval even when the caller takes the same branch.
    pub fn key_state(&mut self, entry: u64, key: u32, state: u32) {
        self.progress.call(entry, Some(Observation::Event));
        self.progress.new_work();
        self.progress
            .body(u64::from(key) << 32 | u64::from(state), 0);
    }

    /// A bound body reports its length argument or zero. Graphics commands
    /// pass the raw third register, which may hold a pointer.
    pub fn body(&mut self, entry: u64, size: u64) {
        const LONGEST: u64 = 1 << 28;
        self.progress
            .body(entry, if size < LONGEST { size } else { 0 });
    }
}

/// Instructions the first witnessed round may run. Peeking takes a thread a
/// few thousand, so this covers a round of several threads.
const FIRST_ROUND: u64 = 1 << 14;
/// Rounds in which the state may return. A loop can yield at several places.
const LAPS: u32 = 4;
/// Ordinary rounds after a failed proof, at least and at most.
const REST: std::ops::RangeInclusive<u32> = 16..=1024;
/// A proof that is due again within this time costs more than it saves.
const SHORT_US: u64 = 4_000;
/// As many of them in a row end the witness.
const SHORT_SLEEPS: u32 = 8;

/// A thread's state where it yielded.
type Yielded = (usize, usize, usize, ArchitecturalState64);

/// The state that a proven round returns to.
struct Witness {
    objects: u64,
    threads: Vec<Yielded>,
    /// Rounds since the state last returned.
    laps: u32,
    /// It did return.
    held: bool,
}

/// The round that the process's threads are in.
#[derive(Default)]
pub(super) struct Round {
    /// Until the first yield, ordinary scheduling needs no polling scans.
    active: bool,
    generation: PollGeneration,
    /// How long it waits, once every thread has polled.
    until: Option<Pause>,
    witness: Option<Witness>,
    /// Ordinary rounds left before the next proof, and how many the last
    /// failure asked for.
    rest: u32,
    backoff: u32,
    /// When the last proof held, and how many held soon after another.
    proven: Option<u64>,
    short: u32,
}

/// How long a round waits, unless a delivery or a deadline ends it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pause {
    Tick(u64),
    /// Nothing else changes what it sees.
    Event,
}

impl Pause {
    pub fn tick(self) -> Option<u64> {
        match self {
            Self::Tick(at) => Some(at),
            Self::Event => None,
        }
    }
}

/// What host work can change for a poller without waking a thread.
#[derive(PartialEq, Eq)]
pub(super) struct Stirred {
    services: PollGeneration,
    server: u64,
    objects: u64,
}

/// A stop of the running thread, before the session handles it.
pub(super) struct Call {
    id: u64,
    query: Option<Query>,
    unix: usize,
    callback: bool,
}

impl Session64 {
    /// The call that `stop` enters, if it is one.
    pub(super) fn call(&mut self, stop: Stop64) -> Option<Call> {
        let regs = &self.machine.state.regs;
        let (id, query, callback) = match stop {
            Stop64::Syscall(number) => {
                // SYSCALL leaves the third argument in R8.
                (
                    u64::from(number),
                    Query::of(number, || Some(regs[8] as u32)),
                    false,
                )
            }
            Stop64::HostCall(_) => {
                let entry = self.machine.state.rip - 1;
                let callback =
                    entry == self.fronts.callback.0 && application_callback(regs[7] as u32);
                (entry, None, callback)
            }
            _ => return None,
        };
        // Only what this call reports counts as its own.
        self.host.services.take_poll_observation();
        let slot = &mut self.threads[self.current];
        if query.is_some() {
            slot.poller.progress.begin_peek();
        }
        Some(Call {
            id,
            query,
            unix: slot.unix.len(),
            callback,
        })
    }

    /// Record what `call` of thread `id` did, now that the session handled it.
    pub(super) fn called(&mut self, id: usize, call: Call) {
        let services = &mut self.host.services;
        let reported = services.take_poll_observation();
        let noted = services.take_poll_work();
        let slot = &mut self.threads[id];
        if slot.exited() {
            return;
        }
        let (rip, value) = match &slot.parked {
            Some((context, _)) => (context.state.rip.0, context.state.regs[0] as u32),
            None => (self.machine.state.rip, self.machine.state.regs[0] as u32),
        };
        let poller = &mut slot.poller;
        let observed = poller.progress.classify(reported);
        poller.progress.call(call.id, observed);
        let mut work = observed.is_none();
        if noted || call.callback {
            poller.progress.new_work();
            work = true;
        }
        if let Some(query) = call.query {
            poller.queries.push((call.unix, query));
        }
        // A query ends once the Unix calls it made have returned.
        while let Some(&(depth, query)) = poller.queries.last()
            && slot.unix.len() <= depth
        {
            poller.queries.pop();
            work |= poller.progress.end_peek(query.empty(value));
        }
        if reported == Some(Observation::Yield) {
            if self.machine.watching_state() {
                poller.progress.witnessed();
            } else {
                poller.progress.yielded(rip);
            }
            poller.yielded = true;
            poller.polled = true;
            self.round.active = true;
        }
        if work {
            services.clock.work();
        }
        if work || observed == Some(Observation::Clock) {
            // Whatever follows, it runs at full speed.
            self.end_witness(observed == Some(Observation::Clock));
        }
    }

    /// End the witness. One that `failed`, or never held, makes the next proof
    /// wait longer.
    pub(super) fn end_witness(&mut self, failed: bool) {
        let Some(witness) = self.round.witness.take() else {
            return;
        };
        let interrupted = !self.machine.watching_state();
        self.host.services.scheduling.witnessed_instructions += self.machine.renew_watch(0);
        self.machine.forget_state();
        if interrupted || failed || !witness.held {
            let backoff = (self.round.backoff * 2).clamp(*REST.start(), *REST.end());
            self.round.backoff = backoff;
            self.round.rest = backoff;
        }
    }

    /// Each thread that can run, as it stands at its yield.
    fn yielded_threads(&self) -> Vec<Yielded> {
        let busy = self.workers.files.busy();
        self.threads
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.runnable(busy))
            .map(|(id, slot)| {
                let state = match &slot.parked {
                    Some((context, _)) => context.state.clone(),
                    None => self.machine.state.capture_architecture(),
                };
                (id, slot.unix.len(), slot.callbacks.len(), state)
            })
            .collect()
    }

    /// Whether the round that just ended, whose calls read no clock if it is
    /// `timeless`, is proven to repeat until a delivery or a deadline.
    fn returned(&mut self, timeless: bool, now: u64) -> bool {
        if self.round.witness.is_none() {
            if !timeless || self.process.copies_foreign_bytes() {
                return false;
            }
            if self.round.rest != 0 {
                self.round.rest -= 1;
                return false;
            }
            self.round.witness = Some(Witness {
                objects: adv_nt::ntsync::changes(),
                threads: self.yielded_threads(),
                laps: 0,
                held: false,
            });
            self.machine.watch_state(FIRST_ROUND);
            return false;
        }
        let same = self.machine.state_returned();
        let threads = self.yielded_threads();
        let witness = self.round.witness.as_mut().unwrap();
        witness.laps += 1;
        if same.is_none() || witness.laps > LAPS {
            self.end_witness(true);
            return false;
        }
        if !timeless || same == Some(false) || threads != witness.threads {
            return false;
        }
        witness.laps = 0;
        witness.held = true;
        let last = self.round.proven.replace(now);
        if last.is_some_and(|last| now.saturating_sub(last) < SHORT_US) {
            self.round.short += 1;
        } else {
            self.round.short = 0;
            self.round.backoff = 0;
        }
        if self.round.short == SHORT_SLEEPS {
            self.round.short = 0;
            self.end_witness(true);
            return false;
        }
        // A delivery may lead through a little more code before nothing comes
        // of it. Real work is longer, and leaves the witness here.
        let ran = self.machine.renew_watch(0);
        self.machine.renew_watch((4 * ran).clamp(1024, FIRST_ROUND));
        self.host.services.scheduling.witnessed_instructions += ran;
        true
    }

    /// What host work has changed so far. None while no thread polls.
    pub(super) fn stirred(&self) -> Option<Stirred> {
        self.round.active.then(|| Stirred {
            services: self.host.services.poll_generation(),
            server: self.shared.driver.borrow().generation,
            objects: adv_nt::ntsync::changes(),
        })
    }

    /// A sleep without a tick ended, or the host had the session meanwhile.
    /// Whatever the reason, the threads look again before the next one.
    pub(super) fn end_event_round(&mut self) {
        if self.round.until == Some(Pause::Event) {
            self.begin_round();
        }
    }

    /// Thread `id` takes the CPU. What another than a proven poller does can be
    /// what the others poll for, so they look again before any wait.
    pub(super) fn dispatched(&mut self, id: usize) {
        if !self.threads[id].poller.proven() {
            self.begin_round();
            let polled = |witness: &Witness| witness.threads.iter().any(|t| t.0 == id);
            if !self.round.witness.as_ref().is_some_and(polled) {
                self.end_witness(false);
            }
        }
        // Until it yields again it may compute, even if preempted.
        let poller = &mut self.threads[id].poller;
        poller.yielded = false;
        poller.polled = false;
    }

    pub(super) fn begin_round(&mut self) {
        if !std::mem::take(&mut self.round.active) {
            return;
        }
        self.round.until = None;
        if let Some(witness) = &mut self.round.witness {
            witness.objects = adv_nt::ntsync::changes();
        }
        for slot in &mut self.threads {
            slot.poller.polled = false;
        }
    }

    /// How long every thread that can run waits, if all of them have only
    /// polled since the last tick or the last delivery. `stirred` says that
    /// host work after their last turns may have changed what they look at.
    pub(super) fn polling_until(&mut self, stirred: bool) -> Option<Pause> {
        let services = &self.host.services;
        if !self.round.active || services.clock.is_virtual() {
            return None;
        }
        // A previous poller may have done work and then blocked.
        if !self.threads[self.current].poller.polled {
            self.begin_round();
            return None;
        }
        let now = services.clock.now_us();
        let restart = self
            .round
            .generation
            .restart_round(services.poll_generation(), || {
                for slot in &mut self.threads {
                    slot.poller.progress.new_work();
                }
            });
        // A later system call can signal an object the same thread already
        // polled, before the scheduler next enters the server.
        let stirred = stirred
            || self
                .round
                .witness
                .as_ref()
                .is_some_and(|w| w.objects != adv_nt::ntsync::changes());
        let over = match self.round.until {
            Some(Pause::Tick(at)) => at <= now,
            Some(Pause::Event) => stirred,
            None => false,
        };
        if restart || over {
            self.begin_round();
            return None;
        }
        let busy = self.workers.files.busy();
        let ready = self
            .threads
            .iter()
            .filter(|slot| slot.runnable(busy))
            .map(|slot| (slot.poller.polled, &slot.poller.progress));
        // A family has no skip source during a slice, only the held key.
        let skipping = || {
            self.time_skip.as_ref().is_some_and(|source| source(false))
                || self.family_slice && self.held_input.as_ref().is_some_and(|held| held())
        };
        let round = PollRound::waiting(ready, services.poll_wake.is_some(), || false, skipping)?;
        if self.round.until.is_none() {
            let pause = if !self.returned(round.timeless(), now) {
                let tick = sched::next_tick(now + 1);
                Pause::Tick(self.frame_spin_round(tick, busy).unwrap_or(tick))
            } else if stirred {
                self.begin_round();
                return None;
            } else {
                self.host.services.scheduling.event_rounds += 1;
                Pause::Event
            };
            self.round.until = Some(pause);
            self.host.services.scheduling.polling_rounds += 1;
        }
        self.round.until
    }

    /// Frame spin (PROC-CLOCK-4): when every runnable thread completed a frame,
    /// passed one ordinary polling round since, and ran under 0.5 ms since its
    /// last round, wait for the first vsync after that frame instead of 1 ms.
    fn frame_spin_round(&mut self, soon: u64, busy: bool) -> Option<u64> {
        const SPIN_RUN_US: u64 = 500;
        let held = self.host.services.frame_pacer().is_none()
            || self.host.services.frame_pacer_input_held()
            || self.held_input.as_ref().is_some_and(|held| held())
            || self.time_skip.as_ref().is_some_and(|source| source(false));
        let mut wait = (!held).then_some(u64::MAX);
        let mut any = false;
        for slot in &mut self.threads {
            if !slot.runnable(busy) {
                continue;
            }
            any = true;
            wait = wait.zip(slot.frame_spin_until).and_then(|(w, until)| {
                (slot.frame_spin_rounds > 0 && slot.frame_spin_ran_us < SPIN_RUN_US && until > soon)
                    .then_some(w.min(until))
            });
            slot.frame_spin_rounds = slot.frame_spin_rounds.saturating_add(1);
            slot.frame_spin_ran_us = 0;
        }
        let wait = wait.filter(|_| any);
        if wait.is_some() {
            for slot in &mut self.threads {
                if slot.runnable(busy) {
                    slot.frame_spin_until = None;
                }
            }
            self.host.services.scheduling.frame_spin_waits += 1;
        }
        wait
    }

    /// Begin the host's wait until `until`, when no thread can run.
    pub(super) fn begin_idle(&mut self, until: Option<u64>) {
        let clock = &mut self.host.services.clock;
        let polled = |at| {
            self.threads
                .iter()
                .any(|slot| matches!(slot.wait(), Some(Wait::ClockPoll(t)) if *t == at))
        };
        match until {
            Some(at) if polled(at) => clock.idle_until_poll(at),
            _ => clock.begin_wait(until),
        }
    }

    /// The scheduler's observations of the process's own threads.
    pub fn scheduling(&self) -> &adv_machine::scheduling::SchedulingStats {
        &self.host.services.scheduling
    }
}
