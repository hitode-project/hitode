//! Long-mode dispatch and host-only code ownership. A lease stays with
//! its execution owner across guest context switches.
use adv_cpu_core::{
    GuestVa,
    amd64::{Amd64State, Exit64, SparseMemory, Tier0},
    code_pool::{CodeLease, CodePool},
};
use std::ops::Range;

#[cfg(native)]
mod abi;
#[cfg(native)]
mod address;
#[cfg(all(native, test))]
mod address_tests;
#[cfg(native)]
mod compile;
#[cfg(native)]
mod dataflow;
#[cfg(native)]
mod fault;
#[cfg(all(native, test))]
mod flag_tests;
#[cfg(native)]
mod flags;
#[cfg(native)]
mod fp;
#[cfg(native)]
mod integer;
#[cfg(all(native, test))]
mod kernel_tests;
#[cfg(native)]
mod kernels;
#[cfg(native)]
mod lower;
#[cfg(native)]
mod memory;
#[cfg(native)]
mod offload;
#[cfg(native)]
mod packed;
#[cfg(native)]
mod plan;
#[cfg(native)]
mod shadow;
#[cfg(native)]
mod ssa;
#[cfg(all(native, test))]
mod ssa_front_tests;
#[cfg(all(native, test))]
mod ssa_guard_tests;
#[cfg(all(native, test))]
mod ssa_run_tests;
#[cfg(all(native, test))]
mod ssa_tests;
#[cfg(native)]
mod store;
#[cfg(native)]
mod strings;
#[cfg(all(native, test))]
mod tests;
#[cfg(native)]
mod tier1;
#[cfg(native)]
mod tier2;

/// A selected native entry must expose the same stop boundaries as Tier 0.
#[derive(Clone, Copy, Debug)]
pub enum ExecutionMode {
    Tier0,
    Tier1(fn(&mut Amd64Executor) -> Option<Exit64>),
    Tier2(fn(&mut Amd64Executor) -> Option<Exit64>),
}

/// A native return is valid only for the matching guest return slot.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowReturn {
    pub host_continuation: usize,
    pub guest_return_rip: GuestVa,
    pub return_slot_rsp: GuestVa,
}

/// Entries translated ahead of the guest and how many the owner observed running.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Prepared {
    pub placed: usize,
    pub used: usize,
    /// Units discarded across the process because their bytes changed.
    pub total_stale: usize,
}

#[derive(Default)]
pub struct CodeStore {
    domains: Vec<CodeLease>,
    #[cfg(native)]
    native: store::Store,
}

impl CodeStore {
    /// Return offsets within the prepared host pool. Tier 0 needs no lease.
    pub fn lease_domain(&mut self, pool: &CodePool, bytes: usize) -> Option<Range<usize>> {
        let lease = pool.lease(bytes)?;
        let range = lease.range();
        self.domains.push(lease);
        Some(range)
    }
}

pub struct Amd64Executor {
    pub state: Amd64State,
    pub memory: SparseMemory,
    pub code: CodeStore,
    tier0: Tier0,
    /// Instructions that Tier 0 was given.
    interpreted: u64,
}

impl Amd64Executor {
    pub fn new(memory: SparseMemory) -> Self {
        Self {
            state: Amd64State::new(0),
            memory,
            code: CodeStore::default(),
            tier0: Tier0::default(),
            interpreted: 0,
        }
    }

    /// Select the host-only return stack retained for this guest fiber.
    /// Bounds are the half-open range of guest addresses in its stack.
    #[cfg(native)]
    pub fn set_stack_bounds(&mut self, bounds: Range<u64>) {
        self.code.native.select(bounds);
    }

    /// Observed executable entries, hottest first. Tier 1 uses bounded dispatch
    /// counts and does not profile linked hops. Warming an address does
    /// not count as execution, and stale page versions contribute no hits.
    /// A code write after the last dispatch retires only what it reaches.
    pub fn observed_entries(&mut self) -> Vec<(GuestVa, u32)> {
        let counts: rustc_hash::FxHashMap<u64, u32> =
            self.tier0.observations(&self.memory).collect();
        #[cfg(native)]
        self.code.native.sync(&self.memory);
        #[cfg(native)]
        let counts = self.code.native.observe(&self.memory, counts);
        let mut entries: Vec<_> = counts
            .into_iter()
            .map(|(rip, hits)| (GuestVa(rip), hits))
            .collect();
        entries.sort_unstable_by_key(|&(rip, hits)| (std::cmp::Reverse(hits), rip.0));
        entries
    }

    /// Predecode only executable bytes in the current address space. The
    /// first actual dispatch still owns the entry hit.
    pub fn warm_entries(&mut self, entries: &[GuestVa]) -> usize {
        entries
            .iter()
            .filter(|rip| self.tier0.warm(rip.0, &mut self.memory))
            .count()
    }

    /// Spend one bounded step, between two slices, on translating entries
    /// that an earlier run reached. `next` gives addresses in the current
    /// address space. Return whether another step has work left. Tier 0
    /// decodes on demand, so without native code there is none.
    #[cfg_attr(not(native), allow(unused_variables))]
    pub fn prepare_entries(&mut self, next: impl FnMut() -> Option<u64>) -> bool {
        #[cfg(native)]
        {
            self.code.native.prepare_entries(&mut self.memory, next)
        }
        #[cfg(not(native))]
        {
            false
        }
    }

    /// What became of the prepared entries whose addresses are in `within`.
    #[cfg_attr(not(native), allow(unused_variables))]
    pub fn prepared_entries(&self, within: Range<u64>) -> Prepared {
        #[cfg(native)]
        {
            self.code.native.prepared(within)
        }
        #[cfg(not(native))]
        {
            Prepared::default()
        }
    }

    pub fn execution_mode(&self) -> ExecutionMode {
        #[cfg(native)]
        if self.state.rflags & 0x10100 == 0 && self.code.native.ready(&self.memory, self.state.rip)
        {
            if self.code.native.optimized(self.state.rip) {
                return ExecutionMode::Tier2(Self::step_native);
            }
            return ExecutionMode::Tier1(Self::step_native);
        }
        ExecutionMode::Tier0
    }

    #[cfg(native)]
    fn step_native(&mut self) -> Option<Exit64> {
        self.dispatch(1)
    }

    #[cfg(native)]
    fn dispatch(&mut self, fuel: impl Into<Option<u64>>) -> Option<Exit64> {
        Self::dispatch_inner(
            &mut self.code,
            &mut self.tier0,
            &mut self.interpreted,
            &mut self.state,
            &mut self.memory,
            fuel.into(),
        )
    }

    #[cfg(native)]
    pub(crate) fn dispatch_with(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
        fuel: impl Into<Option<u64>>,
    ) -> Option<Exit64> {
        Self::dispatch_inner(
            &mut self.code,
            &mut self.tier0,
            &mut self.interpreted,
            state,
            memory,
            fuel.into(),
        )
    }

    #[cfg(native)]
    fn dispatch_inner(
        code: &mut CodeStore,
        tier0: &mut Tier0,
        interpreted: &mut u64,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
        fuel: Option<u64>,
    ) -> Option<Exit64> {
        use store::Run;
        let result = if state.rflags & 0x10100 == 0 {
            code.native.run(memory, state, fuel, tier0)
        } else {
            Run::Interpret
        };
        code.native.completed = matches!(result, Run::Complete);
        match result {
            Run::Complete => None,
            Run::Replay => {
                *interpreted += 1;
                tier0.replay(state, memory)
            }
            Run::Interpret if fuel.is_none() && memory.has_instruction_probe(state.rip) => {
                Some(Exit64::Probe)
            }
            Run::Interpret => {
                *interpreted += 1;
                tier0.step(state, memory)
            }
        }
    }

    pub fn step(&mut self) -> Option<Exit64> {
        self.run_chunk(1)
    }

    pub fn step_with(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
    ) -> Option<Exit64> {
        #[cfg(native)]
        {
            self.dispatch_with(state, memory, 1)
        }
        #[cfg(not(native))]
        {
            self.interpreted += 1;
            self.tier0.step(state, memory)
        }
    }

    /// Guest instructions charged so far (PROC-CLOCK-5). Native slices add the
    /// fuel they spent when they end. Tier 1 refunds the unused tail
    /// on side exits. Optimized iterations may count in full.
    pub fn charged_instructions(&self) -> u64 {
        #[cfg(native)]
        let native = self.code.native.charged;
        #[cfg(not(native))]
        let native = 0;
        native + self.interpreted
    }

    /// Ordinary steps delegated to Tier 0 by the native dispatcher.
    pub fn interpreter_fallbacks(&self) -> u64 {
        if cfg!(native) {
            self.tier0.ordinary_steps()
        } else {
            0
        }
    }

    /// Background loop regions installed by this execution owner.
    pub fn async_tier2_compilations(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.async_tier2_compilations
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    pub fn offloaded_loop_runs(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.offloaded_loop_runs
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    pub fn offloaded_iterations(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.offloaded_iterations
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    /// Slices in which a whole-loop NEON kernel ran.
    pub fn kernel_runs(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.counts.kernel_runs
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    /// Guest iterations that NEON kernels completed.
    pub fn kernel_iterations(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.counts.kernel_iterations
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    /// Slices that ran a loop in the optimizer's form.
    pub fn optimized_loop_runs(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.counts.ssa_runs
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    /// Guest iterations that began in the optimizer's forms.
    pub fn optimized_iterations(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.counts.ssa_iterations
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    /// Slices that an access ended early in the optimizer's form.
    pub fn optimized_recoveries(&self) -> u64 {
        #[cfg(native)]
        {
            self.code.native.ssa_recoveries
        }
        #[cfg(not(native))]
        {
            0
        }
    }

    pub(crate) fn run_slice(&mut self) -> Option<Exit64> {
        #[cfg(native)]
        {
            self.dispatch(None)
        }
        #[cfg(not(native))]
        {
            if self.memory.has_instruction_probe(self.state.rip) {
                return Some(Exit64::Probe);
            }
            self.step()
        }
    }

    pub(crate) fn run_slice_with(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
    ) -> Option<Exit64> {
        #[cfg(native)]
        {
            self.dispatch_with(state, memory, None)
        }
        #[cfg(not(native))]
        {
            if memory.has_instruction_probe(state.rip) {
                return Some(Exit64::Probe);
            }
            self.step_with(state, memory)
        }
    }

    pub(crate) fn run_chunk(&mut self, _fuel: u64) -> Option<Exit64> {
        #[cfg(native)]
        {
            self.dispatch(_fuel)
        }
        #[cfg(not(native))]
        {
            self.interpreted += 1;
            self.tier0.step(&mut self.state, &mut self.memory)
        }
    }

    pub(crate) fn reset_pause_budget(&mut self) {
        #[cfg(native)]
        {
            self.code.native.reset_pause_budget();
        }
    }

    pub(crate) fn take_paused(&mut self) -> bool {
        #[cfg(native)]
        {
            std::mem::take(&mut self.code.native.paused)
        }
        #[cfg(not(native))]
        {
            false
        }
    }

    pub fn fault_address(&self) -> Option<GuestVa> {
        #[cfg(native)]
        if self.code.native.completed {
            return None;
        }
        self.tier0.fault_address()
    }
}
