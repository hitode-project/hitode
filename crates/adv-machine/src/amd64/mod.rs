//! AMD64 execution with a sparse address space. The NT layer owns the guest
//! wire formats and turns stops into exception dispatch or continuation.
mod vm;
pub use adv_cpu::amd64::{
    Amd64Cpu, Amd64State, ArchitecturalState64, Backend64, Exit64, FaultKind64, MemoryError,
    Permissions, ScalarStepError as Fault, SparseMemory, StateError64,
};
mod watch;
use adv_cpu::{GuestVa, amd64::Access};
use rustc_hash::FxHashMap;
use std::{ops::Range, time::Duration};
pub use vm::{END as USER_END, GRANULE, PAGE, Placement, RW, RX, SharedRegion64, Vm64};

pub const RSP: usize = 4;

/// The backend keeps its code cache and run controls across guest switches.
/// Lend it the machine's single address space for the whole execution slice.
pub trait Cpu64: Backend64 {
    fn execute(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
        steps: Option<u64>,
    ) -> Exit64;

    /// Select the host-only shadow return stack bounds for the active guest thread.
    fn set_stack_bounds(&mut self, _bounds: Range<u64>) {}
}

impl Cpu64 for Amd64Cpu {
    fn set_stack_bounds(&mut self, bounds: Range<u64>) {
        Amd64Cpu::set_stack_bounds(self, bounds);
    }

    fn execute(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
        steps: Option<u64>,
    ) -> Exit64 {
        std::mem::swap(&mut self.executor.state, state);
        std::mem::swap(&mut self.executor.memory, memory);
        let exit = match steps {
            None => self.run(None),
            Some(budget) => {
                let deadline = self.execution_budget();
                let limit = deadline.map(|d| {
                    let hz = adv_cpu::backend::host_tick_hz();
                    let ticks = d.as_nanos().saturating_mul(u128::from(hz)) / 1_000_000_000;
                    (
                        d,
                        adv_cpu::backend::host_ticks(),
                        u64::try_from(ticks).unwrap_or(u64::MAX),
                    )
                });
                let mut exit = None;
                for _ in 0..budget {
                    if let Some((budget, start, ticks)) = limit
                        && (budget.is_zero()
                            || adv_cpu::backend::host_ticks().wrapping_sub(start) >= ticks)
                    {
                        exit = Some(Exit64::BudgetExceeded {
                            rip: GuestVa(self.executor.state.rip),
                            budget,
                        });
                        break;
                    }
                    if self.host_interrupt_pending() {
                        exit = Some(Exit64::Interrupted {
                            rip: GuestVa(self.executor.state.rip),
                        });
                        break;
                    }
                    if let Some(stop) = self.executor.step() {
                        exit = Some(stop);
                        break;
                    }
                }
                exit.unwrap_or_else(|| Exit64::BudgetExceeded {
                    rip: GuestVa(self.executor.state.rip),
                    budget: deadline.unwrap_or(Duration::ZERO),
                })
            }
        };
        std::mem::swap(&mut self.executor.memory, memory);
        std::mem::swap(&mut self.executor.state, state);
        exit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop64 {
    HostCall(u32),
    Syscall(u32),
    Breakpoint,
    Fault(Fault),
    Budget,
    Reschedule,
    Backend(Exit64),
}

type Handler64 = Box<dyn FnMut(&mut Amd64State, &mut SparseMemory) -> Result<(), String>>;

struct Thunk64 {
    id: u32,
    handler: Option<Handler64>,
    call_site: bool,
}

/// INT3 followed by RET. Unbound calls leave the return to the guest.
/// Unregistered INT3 instructions remain guest breakpoints.
#[derive(Default)]
pub struct ThunkTable64(FxHashMap<u64, Thunk64>);

impl Vm64 {
    /// Place position-independent guest code on executable pages of its own.
    pub fn install_code(&mut self, code: &[u8]) -> Result<GuestVa, MemoryError> {
        let size = code.len() as u64;
        let base = self.allocate(Placement::ApertureTopDown, size)?;
        let ready = self.memory.write(base.0, code);
        if let Err(error) = ready.and_then(|()| self.protect(base, size, RX)) {
            self.unmap(base)?;
            return Err(error);
        }
        Ok(base)
    }

    pub fn install_thunks(&mut self, ids: &[u32]) -> Result<GuestVa, MemoryError> {
        let base = self.install_code(&[0xcc, 0xc3].repeat(ids.len()))?;
        for (i, &id) in ids.iter().enumerate() {
            self.thunks.0.insert(
                base.0 + i as u64 * 2,
                Thunk64 {
                    id,
                    handler: None,
                    call_site: false,
                },
            );
        }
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
        Self::new_below(vm, reserve, commit, USER_END)
    }

    pub fn new_below(
        vm: &mut Vm64,
        reserve: u64,
        commit: u64,
        upper: u64,
    ) -> Result<Self, MemoryError> {
        let round = |n: u64| {
            n.checked_next_multiple_of(PAGE)
                .ok_or(MemoryError::AddressOverflow)
        };
        let reserve = round(reserve)?;
        let commit = round(commit)?;
        if commit == 0 || commit >= reserve {
            return Err(MemoryError::InvalidPageRange);
        }
        let base = vm.reserve_below(Placement::ApertureTopDown, reserve, upper, GRANULE)?;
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
        if growing && let Err(error) = vm.protect(old, PAGE, RW) {
            if start.0 < end {
                vm.decommit(start, end - start.0)?;
            }
            return Err(error);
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
        let base = vm.allocate(Placement::ApertureTopDown, size.max(1))?;
        vm.memory.write(base.0, &self.data)?;
        Ok(base)
    }
}

/// Witness that `base` belongs to a committed page inside `reservation` at
/// `(space, generation)`. Any release or unmap of a committed reservation must
/// unmap the page and advance `mapping_generation`, invalidating this witness.
#[derive(Clone, Copy, PartialEq, Eq)]
struct VerifiedFs {
    space: u64,
    base: u64,
    reservation: u64,
    generation: u64,
}

impl VerifiedFs {
    fn check(vm: &Vm64, fs: GuestVa, reservation: Option<u64>) -> Option<Self> {
        let reservation = reservation?;
        vm.memory.page_permissions(fs.0).is_some().then_some(Self {
            space: vm.memory.id(),
            base: fs.0,
            reservation,
            generation: vm.memory.mapping_generation(),
        })
    }
}

/// The owner supplies the per-thread resources, including the NT exception
/// stack. No host code pointers or memory mappings move between contexts.
pub struct Context64<T> {
    pub state: ArchitecturalState64,
    pub thread: T,
    space: u64,
    fs_reservation: Option<u64>,
    fs_verified: Option<VerifiedFs>,
}

impl<T> Context64<T> {
    pub fn new(vm: &Vm64, state: ArchitecturalState64, thread: T) -> Self {
        let fs_reservation = if state.fs_base.0 < GRANULE {
            None
        } else {
            vm.reservation_id(state.fs_base)
        };
        Self {
            fs_verified: VerifiedFs::check(vm, state.fs_base, fs_reservation),
            fs_reservation,
            state,
            thread,
            space: vm.memory.id(),
        }
    }

    /// Pair FS with this allocation's lifetime, including while parked.
    pub fn bind_fs(&mut self, vm: &Vm64, fs: GuestVa) {
        self.state.fs_base = fs;
        self.fs_reservation = if fs.0 < GRANULE {
            None
        } else {
            vm.reservation_id(fs)
        };
        self.fs_verified = VerifiedFs::check(vm, fs, self.fs_reservation);
    }

    pub fn belongs_to(&self, vm: &Vm64) -> bool {
        self.space == vm.memory.id()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SwitchError {
    #[error("context belongs to a different AMD64 process")]
    AddressSpace,
    #[error("the parked thread's TLS reservation has been retired")]
    RetiredTls,
    #[error(transparent)]
    State(#[from] StateError64),
}

pub struct Machine64<C = Amd64Cpu> {
    cpu: C,
    pub vm: Vm64,
    pub state: Amd64State,
    watch: watch::Watch,
    active_fs: Option<VerifiedFs>,
    stack_bounds: Option<Range<u64>>,
}

// Keep the ABI and segment bases in the same architectural state.
impl<C> std::ops::Deref for Machine64<C> {
    type Target = Amd64State;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl<C> std::ops::DerefMut for Machine64<C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Machine64 {
    pub fn new(max_pages: usize) -> Self {
        Self::from_cpu(Amd64Cpu::new(SparseMemory::new(max_pages)))
    }

    #[cfg(unix)]
    pub fn with_aperture(
        max_pages: usize,
        base: GuestVa,
        width: usize,
    ) -> Result<Self, MemoryError> {
        Amd64Cpu::with_aperture(max_pages, base, width).map(Self::from_cpu)
    }

    #[cfg(unix)]
    pub fn with_adaptive_aperture(max_pages: usize) -> Result<Self, MemoryError> {
        SparseMemory::with_adaptive_aperture(max_pages)
            .map(Amd64Cpu::new)
            .map(Self::from_cpu)
    }

    pub fn from_cpu(mut cpu: Amd64Cpu) -> Self {
        let memory = std::mem::replace(&mut cpu.executor.memory, SparseMemory::new(0));
        let state = std::mem::replace(&mut cpu.executor.state, Amd64State::new(0));
        Self {
            cpu,
            vm: Vm64::new(memory),
            state,
            watch: Default::default(),
            active_fs: None,
            stack_bounds: None,
        }
    }

    // Entry validation needs the live executable pages even between slices.
    fn with_memory<T>(&mut self, f: impl FnOnce(&mut adv_cpu::Amd64Executor) -> T) -> T {
        let executor = &mut self.cpu.executor;
        std::mem::swap(&mut executor.memory, &mut self.vm.memory);
        let result = f(executor);
        std::mem::swap(&mut executor.memory, &mut self.vm.memory);
        result
    }

    pub fn interpreter_fallbacks(&self) -> u64 {
        self.cpu.interpreter_fallbacks()
    }

    /// Guest instructions charged so far (PROC-CLOCK-5).
    pub fn charged_instructions(&self) -> u64 {
        self.cpu.charged_instructions()
    }

    /// Current executable guest addresses and their hit counts, hottest first.
    pub fn observed_entries(&mut self) -> Vec<(u64, u32)> {
        self.with_memory(|executor| executor.observed_entries())
            .into_iter()
            .map(|(rip, hits)| (rip.0, hits))
            .collect()
    }

    /// Predecode executable guest addresses without counting them as visits.
    pub fn warm_entries(&mut self, entries: &[u64]) -> usize {
        let entries: Vec<_> = entries.iter().copied().map(GuestVa).collect();
        self.with_memory(|executor| executor.warm_entries(&entries))
    }

    /// Spend one bounded step, between two slices, on translating entries
    /// that an earlier run reached. Return whether another step has work left.
    pub fn prepare_entries(&mut self, next: impl FnMut() -> Option<u64>) -> bool {
        self.with_memory(|executor| executor.prepare_entries(next))
    }

    /// What became of the prepared entries whose addresses are in `within`.
    pub fn prepared_entries(&self, within: std::ops::Range<u64>) -> adv_cpu::amd64::Prepared {
        self.cpu.executor.prepared_entries(within)
    }
}

impl<C> Machine64<C> {
    /// Bind a guest-callable address for the lifetime of its executable page.
    /// The handler owns the return or transfers the intact frame to guest code.
    pub fn register_host_thunk(
        &mut self,
        id: u32,
        handler: impl FnMut(&mut Amd64State, &mut SparseMemory) -> Result<(), String> + 'static,
    ) -> Result<GuestVa, MemoryError> {
        let entry = self.vm.install_thunks(&[id])?;
        self.vm.thunks.0.get_mut(&entry.0).unwrap().handler = Some(Box::new(handler));
        Ok(entry)
    }

    /// Check a direct call site before binding a family of related functions.
    pub fn image_call(&self, site: GuestVa, target: GuestVa) -> Option<[u8; 5]> {
        let mut call = [0; 5];
        let memory = &self.vm.memory;
        if site.0 % PAGE > PAGE - 5
            || memory.page_permissions(site.0) != Some(RX)
            || memory.read(site.0, &mut call).is_err()
            || call[0] != 0xe8
            || (site.0 + 5)
                .wrapping_add_signed(i64::from(i32::from_le_bytes(call[1..].try_into().unwrap())))
                != target.0
        {
            return None;
        }
        Some(call)
    }

    /// Redirect a direct CALL without changing the mapped image. The caller
    /// must establish the instruction boundary and the target's ABI.
    pub fn register_image_call(
        &mut self,
        site: GuestVa,
        target: GuestVa,
        id: u32,
        handler: impl FnMut(&mut Amd64State, &mut SparseMemory) -> Result<(), String> + 'static,
    ) -> bool {
        let Some(call) = self.image_call(site, target) else {
            return false;
        };
        self.vm.memory.bind_call(site.0, call);
        self.vm.thunks.0.insert(
            site.0,
            Thunk64 {
                id,
                handler: Some(Box::new(handler)),
                call_site: true,
            },
        );
        true
    }

    /// Dispatch a HostCall at its original RIP. Bare traps belong to the caller.
    pub fn dispatch_host_call(&mut self, id: u32) -> Result<bool, String> {
        let entry = self.state.rip.wrapping_sub(1);
        let Some(handler) = self
            .vm
            .thunks
            .0
            .get_mut(&entry)
            .filter(|thunk| thunk.id == id)
            .and_then(|thunk| thunk.handler.as_mut())
        else {
            return Ok(false);
        };
        self.state.rip = entry;
        handler(&mut self.state, &mut self.vm.memory)?;
        Ok(true)
    }

    pub fn capture<T>(&self, thread: T) -> Context64<T> {
        Context64::new(&self.vm, self.state.capture_architecture(), thread)
    }

    /// Validate the entire incoming state before publishing either half.
    pub fn switch<T>(
        &mut self,
        active: &mut T,
        next: &mut Context64<T>,
    ) -> Result<(), SwitchError> {
        if !next.belongs_to(&self.vm) {
            return Err(SwitchError::AddressSpace);
        }
        let space = self.vm.memory.id();
        let generation = self.vm.memory.mapping_generation();
        let incoming_verified = if let Some(expected) = next.fs_reservation {
            if let Some(verified) = next.fs_verified
                && verified.space == space
                && verified.base == next.state.fs_base.0
                && verified.reservation == expected
                && verified.generation == generation
            {
                Some(verified)
            } else {
                if self.vm.reservation_id(next.state.fs_base) != Some(expected) {
                    return Err(SwitchError::RetiredTls);
                }
                VerifiedFs::check(&self.vm, next.state.fs_base, Some(expected))
            }
        } else {
            None
        };
        let current = self.state.capture_architecture();
        self.state.restore_architecture(&next.state)?;
        let (outgoing_res, outgoing_verified) = if current.fs_base.0 < GRANULE {
            (None, None)
        } else if let Some(verified) = self.active_fs
            && verified.space == space
            && verified.base == current.fs_base.0
            && verified.generation == generation
        {
            (Some(verified.reservation), Some(verified))
        } else {
            let res = self.vm.reservation_id(current.fs_base);
            let verified = VerifiedFs::check(&self.vm, current.fs_base, res);
            (res, verified)
        };
        self.active_fs = incoming_verified;
        next.fs_reservation = outgoing_res;
        next.fs_verified = outgoing_verified;
        next.state = current;
        std::mem::swap(active, &mut next.thread);
        Ok(())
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
}

impl<C: Cpu64> Machine64<C> {
    pub fn execution_budget(&self) -> Option<Duration> {
        self.cpu.execution_budget()
    }

    pub fn set_execution_budget(&mut self, budget: Option<Duration>) {
        self.cpu.set_execution_budget(budget);
    }

    pub fn set_stack_bounds(&mut self, bounds: Range<u64>) {
        if self.stack_bounds.as_ref() != Some(&bounds) {
            self.cpu.set_stack_bounds(bounds.clone());
            self.stack_bounds = Some(bounds);
        }
    }

    /// Bounded instruction slices are also used for bootstrap constructors.
    pub fn run(&mut self, budget: u64) -> Stop64 {
        self.execute(Some(budget))
    }

    /// Let Backend64 enforce the host time budget and interrupts.
    pub fn run_until_exit(&mut self) -> Stop64 {
        if self.watching_state() {
            self.run_watched()
        } else {
            self.execute(None)
        }
    }

    fn execute(&mut self, steps: Option<u64>) -> Stop64 {
        let exit = self
            .cpu
            .execute(&mut self.state, &mut self.vm.memory, steps);
        self.stop(exit)
    }

    /// What `exit` asks of the machine's owner.
    fn stop(&mut self, exit: Exit64) -> Stop64 {
        match exit {
            Exit64::Syscall { .. } => Stop64::Syscall(self.state.regs[0] as u32),
            Exit64::BudgetExceeded { .. } => Stop64::Budget,
            Exit64::Reschedule => Stop64::Reschedule,
            Exit64::Fault(fault) => {
                use FaultKind64 as Kind;
                let access = |address: GuestVa, access| {
                    if self.vm.memory.page_permissions(address.0).is_some() {
                        MemoryError::PermissionDenied {
                            address: address.0,
                            access,
                        }
                    } else {
                        MemoryError::Unmapped(address.0)
                    }
                };
                Stop64::Fault(match fault.kind {
                    Kind::Breakpoint => {
                        if let Some(thunk) = self.vm.thunks.0.get(&fault.rip.0) {
                            if thunk.call_site {
                                let rsp = self.state.regs[RSP].wrapping_sub(8);
                                if let Err(error) =
                                    self.vm.memory.write(rsp, &(fault.rip.0 + 5).to_le_bytes())
                                {
                                    self.state.rip = fault.rip.0;
                                    return Stop64::Fault(Fault::Write(error));
                                }
                                self.state.regs[RSP] = rsp;
                            }
                            self.state.rip = fault.rip.0 + 1;
                            return Stop64::HostCall(thunk.id);
                        }
                        return Stop64::Breakpoint;
                    }
                    Kind::Read(at) => Fault::Read(access(at, Access::Read)),
                    Kind::Write(at) => Fault::Write(access(at, Access::Write)),
                    Kind::Fetch(at) => Fault::Fetch(access(at, Access::Execute)),
                    Kind::InvalidInstruction => Fault::InvalidEncoding,
                    Kind::IntegerDivideByZero => Fault::DivideError,
                    Kind::IntegerOverflow => Fault::IntegerOverflow,
                    Kind::GeneralProtection => Fault::GeneralProtection,
                    Kind::SimdFloatingPoint => Fault::SimdException,
                    Kind::X87FloatingPoint => Fault::X87Exception,
                    _ => return Stop64::Backend(exit),
                })
            }
            _ => Stop64::Backend(exit),
        }
    }
}

#[cfg(test)]
mod tests;
