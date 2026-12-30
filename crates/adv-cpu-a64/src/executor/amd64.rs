//! Long-mode dispatch and host-only code ownership. A lease stays with
//! its execution owner across guest context switches.
use adv_cpu_core::{
    GuestVa,
    amd64::{Amd64State, Exit64, SparseMemory, Tier0},
    code_pool::{CodeLease, CodePool},
};
use std::ops::Range;

/// A selected native entry must expose the same stop boundaries as Tier 0.
#[derive(Clone, Copy, Debug)]
pub enum ExecutionMode {
    Tier0,
    Tier1(fn(&mut Amd64Executor) -> Option<Exit64>),
    Tier2(fn(&mut Amd64Executor) -> Option<Exit64>),
}

/// A native return is valid only for the matching guest return slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowReturn {
    pub host_continuation: usize,
    pub guest_return_rip: GuestVa,
    pub return_slot_rsp: GuestVa,
}

#[derive(Default)]
pub struct CodeStore {
    domains: Vec<CodeLease>,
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
}

impl Amd64Executor {
    pub fn new(memory: SparseMemory) -> Self {
        Self {
            state: Amd64State::new(0),
            memory,
            code: CodeStore::default(),
            tier0: Tier0::default(),
        }
    }

    /// Native tiers are reserved until the store can publish AMD64 entries.
    pub fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Tier0
    }

    pub fn step(&mut self) -> Option<Exit64> {
        match self.execution_mode() {
            ExecutionMode::Tier0 => self.tier0.step(&mut self.state, &mut self.memory),
            ExecutionMode::Tier1(entry) | ExecutionMode::Tier2(entry) => entry(self),
        }
    }

    pub fn fault_address(&self) -> Option<GuestVa> {
        self.tier0.fault_address()
    }
}
