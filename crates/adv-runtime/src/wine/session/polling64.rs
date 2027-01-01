//! Polling rounds of an AMD64 process (PROC-CLOCK-5, PROC-CLOCK-6,
//! PROC-CLOCK-7). [`PollProgress`] holds the proof that a thread only polls,
//! as for i386 contexts. This module tells it what each turn of a [`Session64`]
//! thread did, and decides when all threads that can run have polled once.
//!
//! No round here is timeless: nothing reports the guest's loads from the
//! shared clock fields, so every round ends on the next tick at the latest.
//! That also bounds how long a store the host cannot see stays unnoticed, such
//! as another process's store to a shared section.
use super::*;
use adv_machine::{Observation, PollProgress, Wait, sched};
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

    /// The native body at `entry` ran with `size` as its third argument, which
    /// is a length for all that take one.
    pub fn body(&mut self, entry: u64, size: u64) {
        // Otherwise it holds whatever the caller left, such as a pointer.
        const LONGEST: u64 = 1 << 28;
        self.progress
            .body(entry, if size < LONGEST { size } else { 0 });
    }
}

/// The round that the process's threads are in.
#[derive(Default)]
pub(super) struct Round {
    /// Until the first yield, ordinary scheduling needs no polling scans.
    active: bool,
    generation: (u64, u64, Option<u64>),
    /// The tick that ends its wait, once every thread has polled.
    until: Option<u64>,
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
            poller.progress.yielded(rip);
            poller.yielded = true;
            poller.polled = true;
            self.round.active = true;
        }
        if work {
            services.clock.work();
        }
    }

    /// Thread `id` takes the CPU. What another than a proven poller does can be
    /// what the others poll for, so they look again before any wait.
    pub(super) fn dispatched(&mut self, id: usize) {
        if !self.threads[id].poller.proven() {
            self.begin_round();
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
        for slot in &mut self.threads {
            slot.poller.polled = false;
        }
    }

    /// The tick until which every thread that can run waits, if all of them
    /// have only polled since the last one or the last delivery.
    pub(super) fn polling_until(&mut self) -> Option<u64> {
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
        let generation = services.poll_generation();
        let old = std::mem::replace(&mut self.round.generation, generation);
        if generation != old {
            for slot in &mut self.threads {
                slot.poller.progress.new_work();
            }
        }
        if (generation.1, generation.2) != (old.1, old.2)
            || self.round.until.is_some_and(|at| at <= now)
        {
            self.begin_round();
            return None;
        }
        let busy = self.workers.files.busy();
        let ready = self.threads.iter().filter(|slot| slot.runnable(busy));
        if ready.clone().next().is_none() || !ready.clone().all(|slot| slot.poller.polled) {
            return None;
        }
        let deliveries = self.host.services.poll_wake.is_some();
        // A family has no skip source during a slice, only the held key.
        let skipping = || {
            self.time_skip.as_ref().is_some_and(|source| source(false))
                || self.family_slice && self.held_input.as_ref().is_some_and(|held| held())
        };
        let progress = ready.map(|slot| &slot.poller.progress);
        if !PollProgress::round_waits(progress, false, deliveries, skipping) {
            return None;
        }
        if self.round.until.is_none() {
            self.round.until = Some(sched::next_tick(now + 1));
            self.host.services.scheduling.polling_rounds += 1;
        }
        self.round.until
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
