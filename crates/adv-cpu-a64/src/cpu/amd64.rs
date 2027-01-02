//! Long-mode CPU boundary for the machine owner.
use crate::executor::amd64::Amd64Executor;
use adv_cpu_core::{
    amd64::{
        Amd64State, ArchitecturalState64, Backend64, Exit64, Guest64, GuestVa, MemFault64,
        MemoryError, Prot, Reg64, SparseMemory, StateError64, TrapAction64, TrapHandler64,
    },
    backend::{host_tick_hz, host_ticks},
};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

fn duration_to_ticks(budget: Duration, tick_hz: u64) -> u64 {
    let ticks = budget.as_nanos().saturating_mul(u128::from(tick_hz)) / 1_000_000_000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

pub struct Amd64Cpu {
    pub executor: Amd64Executor,
    budget: Option<Duration>,
    budget_ticks: Option<u64>,
    tick_hz: u64,
    interrupt: Arc<AtomicU32>,
    host_interrupts: bool,
}

impl Amd64Cpu {
    pub fn new(memory: SparseMemory) -> Self {
        let tick_hz = host_tick_hz();
        let budget = Some(Duration::from_secs(5));
        Self {
            executor: Amd64Executor::new(memory),
            budget,
            budget_ticks: budget.map(|d| duration_to_ticks(d, tick_hz)),
            tick_hz,
            interrupt: Arc::default(),
            host_interrupts: false,
        }
    }

    /// Select the host-only return stack retained for the active guest fiber.
    #[cfg_attr(not(native), allow(unused_variables))]
    pub fn set_stack_bounds(&mut self, bounds: Range<u64>) {
        #[cfg(native)]
        self.executor.set_stack_bounds(bounds);
    }

    pub fn interpreter_fallbacks(&self) -> u64 {
        self.executor.interpreter_fallbacks()
    }

    /// Guest instructions charged so far (PROC-CLOCK-5). Optimized loops
    /// may charge their final iteration in full.
    pub fn charged_instructions(&self) -> u64 {
        self.executor.charged_instructions()
    }

    pub fn async_tier2_compilations(&self) -> u64 {
        self.executor.async_tier2_compilations()
    }

    pub fn offloaded_loop_runs(&self) -> u64 {
        self.executor.offloaded_loop_runs()
    }

    pub fn offloaded_iterations(&self) -> u64 {
        self.executor.offloaded_iterations()
    }

    pub fn kernel_runs(&self) -> u64 {
        self.executor.kernel_runs()
    }

    pub fn kernel_iterations(&self) -> u64 {
        self.executor.kernel_iterations()
    }

    #[cfg(unix)]
    pub fn with_aperture(
        max_pages: usize,
        base: GuestVa,
        width: usize,
    ) -> Result<Self, MemoryError> {
        SparseMemory::with_aperture(max_pages, base, width).map(Self::new)
    }

    /// Execute directly on the caller's `state` and `memory` without swapping
    /// them into `self.executor`.
    pub fn run_with(
        &mut self,
        state: &mut Amd64State,
        memory: &mut SparseMemory,
        steps: Option<u64>,
    ) -> Exit64 {
        if let Some(step_budget) = steps {
            let mut start: Option<u64> = None;
            for step in 0..step_budget {
                let rip = GuestVa(state.rip);
                if let Some(budget) = self.budget
                    && (budget.is_zero()
                        || (step & 7 == 0
                            && start.is_some_and(|t0| {
                                host_ticks().wrapping_sub(t0) >= self.budget_ticks.unwrap_or(0)
                            })))
                {
                    return Exit64::BudgetExceeded { rip, budget };
                }
                if self.host_interrupt_pending() {
                    return Exit64::Interrupted { rip };
                }
                if let Some(stop) = self.executor.step_with(state, memory) {
                    return stop;
                }
                if self.budget.is_some() && start.is_none() {
                    start = Some(host_ticks());
                }
            }
            return Exit64::BudgetExceeded {
                rip: GuestVa(state.rip),
                budget: self.budget.unwrap_or(Duration::ZERO),
            };
        }
        self.executor.reset_pause_budget();
        let mut start: Option<u64> = None;
        let mut slices = 0u32;
        loop {
            let rip = GuestVa(state.rip);
            if let Some(budget) = self.budget
                && (budget.is_zero()
                    || (slices & 7 == 0
                        && start.is_some_and(|t0| {
                            host_ticks().wrapping_sub(t0) >= self.budget_ticks.unwrap_or(0)
                        })))
            {
                return Exit64::BudgetExceeded { rip, budget };
            }
            if self.host_interrupt_pending() {
                return Exit64::Interrupted { rip };
            }
            // Each REP element consumes one unit of the native slice.
            let Some(exit) = self.executor.run_slice_with(state, memory) else {
                if self.budget.is_some() && self.executor.take_paused() {
                    return Exit64::Reschedule;
                }
                slices = slices.wrapping_add(1);
                if self.budget.is_some() && start.is_none() {
                    start = Some(host_ticks());
                }
                continue;
            };
            return exit;
        }
    }
}

fn fault(addr: GuestVa, len: u64) -> impl FnOnce(MemoryError) -> MemFault64 {
    move |error| MemFault64 {
        addr: error.address().unwrap_or(addr),
        len,
    }
}

impl Guest64 for Amd64Cpu {
    fn reg(&self, reg: Reg64) -> u64 {
        self.executor.state.reg(reg)
    }

    fn set_reg(&mut self, reg: Reg64, value: u64) {
        self.executor.state.set_reg(reg, value);
    }

    fn capture_architecture(&self) -> ArchitecturalState64 {
        self.executor.state.capture_architecture()
    }

    fn restore_architecture(&mut self, state: &ArchitecturalState64) -> Result<(), StateError64> {
        self.executor.state.restore_architecture(state)
    }

    fn read(&self, addr: GuestVa, out: &mut [u8]) -> Result<(), MemFault64> {
        self.executor
            .memory
            .read(addr.0, out)
            .map_err(fault(addr, out.len() as u64))
    }

    fn write(&mut self, addr: GuestVa, data: &[u8]) -> Result<(), MemFault64> {
        self.executor
            .memory
            .write(addr.0, data)
            .map_err(fault(addr, data.len() as u64))
    }

    fn map(&mut self, addr: GuestVa, len: u64, prot: Prot) -> Result<(), MemFault64> {
        self.executor
            .memory
            .map_zeroed(addr.0, len, prot.into())
            .map_err(fault(addr, len))
    }

    fn unmap(&mut self, addr: GuestVa, len: u64) -> Result<(), MemFault64> {
        self.executor
            .memory
            .unmap(addr.0, len)
            .map_err(fault(addr, len))
    }

    fn protect(&mut self, addr: GuestVa, len: u64, prot: Prot) -> Result<(), MemFault64> {
        self.executor
            .memory
            .protect(addr.0, len, prot.into())
            .map_err(fault(addr, len))
    }
}

impl Backend64 for Amd64Cpu {
    fn set_execution_budget(&mut self, budget: Option<Duration>) {
        self.budget = budget;
        self.budget_ticks = budget.map(|d| duration_to_ticks(d, self.tick_hz));
    }

    fn execution_budget(&self) -> Option<Duration> {
        self.budget
    }

    fn set_host_interrupt_flag(&mut self, interrupt: Arc<AtomicU32>) {
        self.interrupt = interrupt;
    }

    fn set_host_interrupts(&mut self, enabled: bool) {
        self.host_interrupts = enabled;
    }

    fn host_interrupt_pending(&self) -> bool {
        self.host_interrupts
            && self.interrupt.load(Ordering::Relaxed) & adv_sync::pending::INTERRUPT != 0
            && self.interrupt.load(Ordering::Acquire) & adv_sync::pending::INTERRUPT != 0
    }

    fn fault_address(&self) -> Option<GuestVa> {
        self.executor.fault_address()
    }

    fn run(&mut self, mut handler: Option<&mut dyn TrapHandler64>) -> Exit64 {
        self.executor.reset_pause_budget();
        let mut start: Option<u64> = None;
        let mut slices = 0u32;
        loop {
            let rip = GuestVa(self.executor.state.rip);
            if let Some(budget) = self.budget
                && (budget.is_zero()
                    || (slices & 7 == 0
                        && start.is_some_and(|t0| {
                            host_ticks().wrapping_sub(t0) >= self.budget_ticks.unwrap_or(0)
                        })))
            {
                return Exit64::BudgetExceeded { rip, budget };
            }
            if self.host_interrupt_pending() {
                return Exit64::Interrupted { rip };
            }
            // Each REP element consumes one unit of the native slice.
            let Some(exit) = self.executor.run_slice() else {
                if self.budget.is_some() && self.executor.take_paused() {
                    return Exit64::Reschedule;
                }
                slices = slices.wrapping_add(1);
                if self.budget.is_some() && start.is_none() {
                    start = Some(host_ticks());
                }
                continue;
            };
            if let Exit64::Trap { .. } | Exit64::Syscall { .. } = exit
                && let Some(handler) = handler.as_deref_mut()
            {
                match handler.on_trap(self, exit) {
                    TrapAction64::Continue => {
                        slices = slices.wrapping_add(1);
                        if self.budget.is_some() && start.is_none() {
                            start = Some(host_ticks());
                        }
                        continue;
                    }
                    TrapAction64::Park => return Exit64::Parked,
                }
            }
            return exit;
        }
    }
}
