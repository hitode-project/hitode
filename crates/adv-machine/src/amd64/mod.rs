//! AMD64 execution with a sparse address space. The NT layer owns the guest
//! wire formats and turns stops into exception dispatch or continuation.
mod vm;
pub use adv_cpu::amd64::{
    GuestAddressSpace as SparseMemory, MemoryError, Permissions, ScalarState as Amd64State,
    ScalarStepError as Fault,
};
use adv_cpu::{GuestAbi, GuestVa};
use std::collections::BTreeMap;
pub use vm::{PAGE, Placement, RW, RX, Vm64};

pub const RSP: usize = 4;

/// The machine owns architectural state across exits and backend changes.
pub trait Cpu64 {
    fn step(&mut self, state: &mut Amd64State, memory: &mut SparseMemory) -> Result<(), Fault>;
}

pub struct Tier0;
impl Cpu64 for Tier0 {
    fn step(&mut self, state: &mut Amd64State, memory: &mut SparseMemory) -> Result<(), Fault> {
        state.step(memory).map(|_| ())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop64 {
    HostCall(u32),
    Syscall(u32),
    Breakpoint,
    Fault(Fault),
    Budget,
}

/// INT3 followed by RET. The guest performs the return after host dispatch.
/// Unregistered INT3 instructions remain guest breakpoints.
#[derive(Default)]
pub struct ThunkTable64(BTreeMap<u64, u32>);

impl Vm64 {
    pub fn install_thunks(&mut self, ids: &[u32]) -> Result<GuestVa, MemoryError> {
        let size = ids.len() as u64 * 2;
        let base = self.allocate(Placement::TopDown, size)?;
        for (i, &id) in ids.iter().enumerate() {
            let at = base.0 + i as u64 * 2;
            self.memory.write(at, &[0xcc, 0xc3])?;
            self.thunks.0.insert(at, id);
        }
        self.protect(base, size, RX)?;
        Ok(base)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Stack64 {
    pub bottom: GuestVa,
    pub limit: GuestVa,
    pub top: GuestVa,
}

impl Stack64 {
    pub fn new(vm: &mut Vm64, reserve: u64, commit: u64) -> Result<Self, MemoryError> {
        let round = |n: u64| {
            n.checked_next_multiple_of(PAGE)
                .ok_or(MemoryError::AddressOverflow)
        };
        let reserve = round(reserve)?;
        let commit = round(commit)?;
        if commit == 0 || commit >= reserve {
            return Err(MemoryError::InvalidPageRange);
        }
        let base = vm.reserve(Placement::TopDown, reserve)?;
        let top = GuestVa(base.0 + reserve);
        let mut stack = Self {
            bottom: GuestVa(base.0 + PAGE),
            limit: top,
            top,
        };
        if let Err(e) = stack.grow(vm, GuestVa(top.0 - commit)) {
            vm.unmap(base)?;
            return Err(e);
        }
        Ok(stack)
    }

    /// Keep the lowest page inaccessible even after all usable pages commit.
    pub fn grow(&mut self, vm: &mut Vm64, limit: GuestVa) -> Result<(), MemoryError> {
        if limit < self.bottom || limit >= self.limit || !limit.0.is_multiple_of(PAGE) {
            return Err(MemoryError::InvalidPageRange);
        }
        let start = GuestVa(if limit > self.bottom {
            limit.0 - PAGE
        } else {
            limit.0
        });
        // The active guard remains inaccessible until its replacement is ready.
        let old = GuestVa(self.limit.0 - PAGE);
        let growing = self.limit != self.top;
        let end = if growing { old.0 } else { self.limit.0 };
        if start.0 < end {
            vm.commit(start, end - start.0, RW)?;
            if start != limit
                && let Err(error) = vm.guard(start)
            {
                vm.decommit(start, end - start.0)?;
                return Err(error);
            }
        }
        if growing {
            vm.protect(old, PAGE, RW)?;
        }
        self.limit = limit;
        Ok(())
    }
}

/// The loader supplies relocated, initialized template bytes. The remainder
/// of each per-thread allocation starts zeroed.
pub struct TlsTemplate {
    pub data: Vec<u8>,
    pub zero_fill: u32,
}

impl TlsTemplate {
    pub fn instantiate(&self, vm: &mut Vm64) -> Result<GuestVa, MemoryError> {
        let size = self.data.len() as u64 + u64::from(self.zero_fill);
        let base = vm.allocate(Placement::TopDown, size.max(1))?;
        vm.memory.write(base.0, &self.data)?;
        Ok(base)
    }
}

pub struct Machine64<C = Tier0> {
    pub cpu: C,
    pub vm: Vm64,
    pub state: Amd64State,
    pub abi: GuestAbi,
}

impl Machine64 {
    pub fn new(max_pages: usize) -> Self {
        Self::with_cpu(Tier0, SparseMemory::new(max_pages))
    }
}

impl<C: Cpu64> Machine64<C> {
    pub fn with_cpu(cpu: C, memory: SparseMemory) -> Self {
        Self {
            cpu,
            vm: Vm64::new(memory),
            state: Amd64State::new(0),
            abi: GuestAbi::MsX64,
        }
    }

    /// MS x64 integer argument, skipping the return slot and four home slots.
    pub fn argument(&self, index: usize) -> Result<u64, MemoryError> {
        if let Some(&reg) = [1, 2, 8, 9].get(index) {
            return Ok(self.state.regs[reg]);
        }
        let mut bytes = [0; 8];
        let at = (index as u64)
            .checked_mul(8)
            .and_then(|n| n.checked_add(8))
            .and_then(|n| self.state.regs[RSP].checked_add(n))
            .ok_or(MemoryError::AddressOverflow)?;
        self.vm.memory.read(at, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn run(&mut self, budget: u64) -> Stop64 {
        for _ in 0..budget {
            if let Err(e) = self.cpu.step(&mut self.state, &mut self.vm.memory) {
                if matches!(e, Fault::Unsupported(_)) {
                    let rip = self.state.rip;
                    let byte = |at| {
                        self.vm
                            .memory
                            .with_executable_bytes(at, |b| b.first().copied())
                            .ok()
                            .flatten()
                    };
                    match byte(rip) {
                        Some(0xcc) => {
                            if let Some(&id) = self.vm.thunks.0.get(&rip) {
                                self.state.rip += 1;
                                return Stop64::HostCall(id);
                            }
                            return Stop64::Breakpoint;
                        }
                        Some(0x0f) if byte(rip.wrapping_add(1)) == Some(5) => {
                            self.state.rip = rip.wrapping_add(2);
                            self.state.regs[1] = self.state.rip;
                            self.state.regs[11] = self.state.rflags;
                            return Stop64::Syscall(self.state.regs[0] as u32);
                        }
                        _ => {}
                    }
                }
                return Stop64::Fault(e);
            }
        }
        Stop64::Budget
    }
}

#[cfg(test)]
mod tests;
