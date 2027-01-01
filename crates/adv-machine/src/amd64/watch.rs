//! Running guest code under a witness, to prove that a polling round changes
//! nothing (PROC-CLOCK-6). Translated code reaches most memory without leaving
//! a trace, so the code of such a round runs in Tier 0, one instruction at a
//! time, until the proof ends or its allowance is spent.
use super::{Cpu64, Exit64, Machine64, Stop64};
use adv_cpu::GuestVa;
use adv_cpu::amd64::Tier0;
use adv_cpu::timestamp::Counter;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Watch {
    /// Its decoded instructions serve every later proof.
    interpreter: Option<Box<Tier0>>,
    active: Option<Active>,
    ran: u64,
}

struct Active {
    /// Instructions the guest may still run before the proof is given up.
    left: u64,
    /// RDTSC moves it, which makes time part of the state.
    tsc: Counter,
}

impl<C> Machine64<C> {
    /// Witness the state from here on, for at most `steps` instructions.
    pub fn watch_state(&mut self, steps: u64) {
        self.vm.memory.watch_state();
        self.watch.active = Some(Active {
            left: steps,
            tsc: self.state.tsc.clone(),
        });
    }

    pub fn forget_state(&mut self) {
        self.vm.memory.forget_state();
        self.watch.active = None;
    }

    pub fn watching_state(&self) -> bool {
        self.watch.active.is_some()
    }

    /// Instructions run under the witness since the last call, after which
    /// `steps` more may run.
    pub fn renew_watch(&mut self, steps: u64) -> u64 {
        if let Some(active) = &mut self.watch.active {
            active.left = steps;
        }
        std::mem::take(&mut self.watch.ran)
    }

    /// Whether guest memory is as it was when the witness began, without any
    /// access to memory with another owner and without RDTSC. None when that
    /// cannot be told. The caller compares the registers of its threads.
    pub fn state_returned(&self) -> Option<bool> {
        let active = self.watch.active.as_ref()?;
        (active.tsc == self.state.tsc)
            .then(|| self.vm.memory.state_returned())
            .flatten()
    }
}

impl<C: Cpu64> Machine64<C> {
    /// The checked lap and any subsequent translated code share one host budget.
    #[cold]
    pub(super) fn run_watched(&mut self) -> Stop64 {
        let budget = self.execution_budget();
        let start = Instant::now();
        let active = self.watch.active.as_mut().unwrap();
        let interpreter = self.watch.interpreter.get_or_insert_default();
        let mut check = 0;
        while active.left != 0 {
            if check == 0 {
                if budget.is_some_and(|limit| start.elapsed() >= limit) {
                    return Stop64::Budget;
                }
                if self.cpu.host_interrupt_pending() {
                    return Stop64::Backend(Exit64::Interrupted {
                        rip: GuestVa(self.state.rip),
                    });
                }
                check = 256;
            }
            check -= 1;
            if self.vm.memory.has_instruction_probe(self.state.rip) {
                self.forget_state();
                return self.stop(Exit64::Probe);
            }
            active.left -= 1;
            self.watch.ran += 1;
            if let Some(exit) = interpreter.step(&mut self.state, &mut self.vm.memory) {
                return self.stop(exit);
            }
        }
        self.forget_state();
        if let Some(limit) = budget {
            self.set_execution_budget(Some(limit.saturating_sub(start.elapsed())));
        }
        let stop = self.execute(None);
        self.set_execution_budget(budget);
        stop
    }
}
