//! Execution owner of the a64 engine.
//!
//! On AArch64 hosts entries run translated code from their second visit
//! (A64-TR-2); elsewhere, and in interpreter-only executors, the
//! core interpreter runs blocks directly. Exits, traps, fuel and deadlines
//! follow the x64 executor's interpreter path exactly, so both engines
//! pass the same semantic tests.

pub(crate) mod amd64;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use adv_cpu_core::instruction_trace::Trace;
use adv_cpu_core::interpreter::{Execution, Interpreter, Step};
use adv_cpu_core::probe::{Attempt, Timing};
use adv_cpu_core::tier_verify::VerifyStats;
#[cfg(native)]
use adv_cpu_core::tier_verify::{self, Check, Verifier};
use adv_cpu_core::trap::{Bridge, ExecutionTrap, call_trap};
use adv_cpu_core::{CpuState, Memory, Region, RunOutcome};

pub use crate::runtime::ExecutionContext;
use crate::runtime::{Event, Exit};

// Interpreted instructions per decoded block, as in the x64 executor.
use crate::policy::tier1::BLOCK_UNITS;

/// Execution counters. Names match the x64 executor where the meaning is
/// shared; native and translation counters stay zero without translated code.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub interpreter_entries: u64,
    pub interpreter_instructions: u64,
    pub native_entries: u64,
    pub native_blocks: u64,
    pub compilations: u64,
    pub native_regions: u64,
    pub native_code_bytes: u64,
    pub invalidations: u64,
    pub code_revalidations: u64,
    pub trap_calls: u64,
    pub bulk_calls: u64,
    pub bulk_bytes: u64,
    pub cliffs: Box<adv_cpu_core::Cliffs>,
    pub verification: VerifyStats,
}

pub struct Executor {
    pub(crate) images: std::rc::Rc<std::cell::RefCell<Vec<(u32, u32)>>>,
    pub state: CpuState,
    pub stats: Stats,
    pub(crate) memory: Memory,
    /// Whether every instruction runs in the interpreter.
    pub(crate) interpreter_only: bool,
    /// Instructions translated code left to the interpreter, by EIP.
    pub(crate) histogram: rustc_hash::FxHashMap<u32, u64>,
    /// Faults of translated code, by EIP.
    pub(crate) faults: rustc_hash::FxHashMap<u32, u64>,
    interpreter: Interpreter,
    timestamp: adv_cpu_core::timestamp::Counter,
    interrupt: Arc<AtomicU32>,
    host_interrupts: bool,
    diagnostics: u8,
    alarm: Option<adv_sync::pending::Deadline>,
    deadline: Option<Instant>,
    #[cfg(native)]
    offered: Option<(u32, Option<crate::runtime::ScopedOffer>)>,
    computation_resume: Option<(u32, Exit)>,
    /// Retirement past the preceding slice, paid before another unit enters.
    fuel_debt: u64,
    /// `ADV_INTERP_TRACE_*` observations of an interpreter-only executor.
    pub(crate) instruction_trace: Option<Box<Trace>>,
    /// Where this run's probe hits go (EXEC-PROBE-1).
    probe_sink: Option<adv_cpu_core::probe::Sink>,
    /// `ADV_JIT_VERIFY` checks, and how often each entry has been checked.
    #[cfg(native)]
    verifier: Option<Box<Verifier>>,
    #[cfg(native)]
    verified: rustc_hash::FxHashMap<u32, u8>,
    /// Translated code; `None` when every instruction is interpreted, so
    /// such an executor maps no code cache and installs no fault handler.
    #[cfg(native)]
    native: Option<crate::native::Native>,
    #[cfg(native)]
    native_warning: Option<String>,
}

impl Executor {
    pub fn new(base: u32, len: usize) -> Result<Self, String> {
        #[cfg(native)]
        let memory = {
            let mut memory = Memory::window(base, len)?;
            memory.map(base, len, 0)?;
            memory
        };
        #[cfg(not(native))]
        let memory = Memory::new(base, len)?;
        Self::create(memory, true)
    }

    pub fn address_space() -> Result<Self, String> {
        Self::create(Self::space()?, true)
    }

    /// A 4 GiB address space whose every instruction is interpreted.
    pub(crate) fn interpreted_address_space() -> Result<Self, String> {
        Self::create(Self::space()?, false)
    }

    fn space() -> Result<Memory, String> {
        // A compact window holds the 2 GiB user space of 32-bit Windows.
        #[cfg(native)]
        return Memory::window(0, adv_cpu_core::virtual_memory::GuestWindow::guest_span());
        #[cfg(not(native))]
        Memory::reserve(0, 1usize << 32)
    }

    fn create(memory: Memory, translate: bool) -> Result<Self, String> {
        #[cfg(native)]
        let (native, native_warning) = match translate {
            true => match crate::native::Native::new(
                memory
                    .window_base()
                    .ok_or("a64 guest memory must live in a guest window")?,
            ) {
                Ok(native) => (Some(native), None),
                Err(error) => {
                    let warning = format!("A64 JIT unavailable; using Tier 0: {error}");
                    log::warn!("{warning}");
                    (None, Some(warning))
                }
            },
            false => (None, None),
        };
        let images = std::rc::Rc::default();
        #[cfg(native)]
        let images = native
            .as_ref()
            .map_or(images, |n| std::rc::Rc::clone(&n.images));
        Ok(Self {
            images,
            state: CpuState::default(),
            stats: Stats::default(),
            memory,
            interpreter_only: !translate,
            histogram: Default::default(),
            faults: Default::default(),
            interpreter: Interpreter::new(),
            timestamp: Default::default(),
            interrupt: Arc::new(AtomicU32::new(0)),
            host_interrupts: true,
            diagnostics: 0,
            alarm: None,
            deadline: None,
            #[cfg(native)]
            offered: None,
            computation_resume: None,
            fuel_debt: 0,
            instruction_trace: (!translate).then(Trace::from_env).flatten(),
            probe_sink: None,
            #[cfg(native)]
            verifier: translate.then(Verifier::from_env).flatten(),
            #[cfg(native)]
            verified: Default::default(),
            #[cfg(native)]
            native,
            #[cfg(native)]
            native_warning,
        })
    }

    /// Runs every instruction in the interpreter, without a trap handler.
    #[cfg(test)]
    pub(crate) fn run_interpreted(&mut self, stop: u32, budget: u64) -> Result<RunOutcome, String> {
        let saved = std::mem::replace(&mut self.interpreter_only, true);
        let result = self.run_execution(stop, budget, None);
        self.interpreter_only = saved;
        result
    }

    pub(crate) fn count_tier0(&mut self, enabled: bool) {
        self.interpreter.frame_retired = enabled.then_some(0);
        self.interpreter.frame_rep_elements = 0;
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.count_forms(enabled);
        }
    }

    pub(crate) fn tier0_instructions(&self) -> Option<u64> {
        self.interpreter.frame_retired
    }

    pub(crate) fn retired_forms(&self) -> Option<[u64; 5]> {
        let retired = self.interpreter.frame_retired?;
        #[allow(unused_mut)]
        let mut forms = [0; 5];
        #[cfg(native)]
        if let Some(native) = &self.native {
            forms = native.retired_forms.unwrap_or_default();
        }
        forms[3] += retired;
        forms[4] += self.interpreter.frame_rep_elements;
        Some(forms)
    }

    /// Install `probes` in place of the installed ones (EXEC-PROBE-1).
    /// An executor that translates refuses instructions whose commit its
    /// code cannot see.
    pub fn set_probes(
        &mut self,
        mut probes: Vec<adv_cpu_core::probe::Probe>,
    ) -> Vec<adv_cpu_core::probe::Refusal> {
        #[allow(unused_mut)]
        let mut refused = Vec::new();
        #[cfg(native)]
        if self.native.is_some() {
            probes.retain(|probe| {
                if matches!(probe.timing, Timing::Entry | Timing::Callback) {
                    return true;
                }
                let reason = untranslatable(probe);
                refused.extend(reason.map(|reason| Refusal::new(probe, reason)));
                reason.is_none()
            });
        }
        let (probes, invalid) = adv_cpu_core::probe::Probes::new(probes);
        refused.extend(invalid);
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.set_probes(probes.sites().collect());
        }
        self.state.probe = None;
        self.interpreter.set_probes(probes);
        refused
    }

    pub fn probe_counts(&self) -> adv_cpu_core::probe::Counts {
        self.interpreter.probes().counts
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    pub fn memory_mut(&mut self) -> &mut Memory {
        &mut self.memory
    }

    pub fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), String> {
        self.memory.write(addr, bytes)
    }

    pub fn protect(&mut self, addr: u32, len: usize, perms: u8) -> Result<(), String> {
        self.memory.protect(addr, len, perms)
    }

    pub fn map(&mut self, addr: u32, len: usize, perms: u8) -> Result<(), String> {
        self.memory.map(addr, len, perms)
    }

    pub fn unmap(&mut self, addr: u32, len: usize) -> Result<(), String> {
        self.memory.unmap(addr, len)
    }

    /// A translation hint. Units are formed on demand, so nothing is required
    /// ahead of execution.
    pub fn add_region(&mut self, _region: Region) -> Result<(), String> {
        Ok(())
    }

    /// Replaces all translation hints with one region; see `add_region`.
    pub fn set_region(&mut self, region: Region) -> Result<(), String> {
        self.add_region(region)
    }

    /// Retirement past the last slice, which the next slice pays first.
    pub fn fuel_debt(&self) -> u64 {
        self.fuel_debt
    }

    pub fn save_context(&self) -> Result<ExecutionContext, String> {
        #[cfg(native)]
        if let Some(native) = &self.native {
            native.assert_fp_boundary_clean();
        }
        let mut cpu = self.state.clone();
        cpu.refresh_mmx();
        Ok(ExecutionContext {
            cpu,
            #[cfg(native)]
            offered: self.offered,
            #[cfg(native)]
            shadow: self
                .native
                .as_ref()
                .and_then(crate::native::Native::save_shadow),
            resume: self.computation_resume,
            fuel_debt: self.fuel_debt,
        })
    }

    pub fn restore_context(&mut self, context: &ExecutionContext) -> Result<(), String> {
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.assert_fp_boundary_clean();
            native.restore_shadow(context.shadow.as_ref())?;
        }
        self.state = context.cpu.clone();
        self.state.refresh_mmx();
        #[cfg(native)]
        {
            self.offered = context.offered;
        }
        self.computation_resume = context.resume;
        self.fuel_debt = context.fuel_debt;
        Ok(())
    }

    #[cfg(native)]
    pub(crate) fn with_computation(
        &mut self,
        retired: &mut u64,
        wake: Option<adv_sync::WakeEvent>,
        deadline: Option<Instant>,
        visit: &mut dyn FnMut(
            &mut dyn adv_cpu_core::backend::Computation<Option<ExecutionContext>>,
        ),
    ) {
        self.set_deadline(deadline);
        let mask = adv_sync::pending::DEADLINE
            | if self.host_interrupts {
                adv_sync::pending::INTERRUPT
            } else {
                0
            };
        if let Some(native) = &mut self.native
            && self.verifier.is_none()
        {
            native.with_computation(
                &mut self.memory,
                retired,
                (self.interrupt.clone(), mask),
                wake,
                visit,
            );
        }
        self.set_deadline(None);
    }

    pub fn set_async_compilation(&mut self, enabled: bool) {
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.set_async_compilation(enabled);
        }
        #[cfg(not(native))]
        let _ = enabled;
    }

    /// Keep ordinary translation without optimized forms. Set before execution.
    pub fn use_tier1_only(&mut self) {
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.use_tier1_only();
        }
    }

    pub fn tier1_only(&self) -> bool {
        #[cfg(native)]
        if let Some(native) = &self.native {
            return native.tier1_only();
        }
        false
    }

    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        if deadline.is_some() && self.alarm.is_none() {
            self.alarm = Some(adv_sync::pending::Deadline::new(self.interrupt.clone()));
        }
        if let Some(alarm) = &self.alarm {
            alarm.set(deadline, &self.interrupt);
        }
    }

    pub fn set_host_interrupt_flag(&mut self, interrupt: Arc<AtomicU32>) {
        self.alarm = None;
        self.interrupt = interrupt;
        self.set_deadline(self.deadline);
    }

    pub fn host_interrupt_pending(&self) -> bool {
        self.host_interrupts
            && self.interrupt.load(Ordering::Acquire) & adv_sync::pending::INTERRUPT != 0
    }

    pub fn set_host_interrupts(&mut self, enabled: bool) {
        self.host_interrupts = enabled;
    }

    pub fn run(&mut self, stop: u32, budget: u64) -> Result<RunOutcome, String> {
        self.run_execution(stop, budget, None)
    }

    /// Execute with a caller-owned raw trap handler; `interpreter_only`
    /// keeps this run out of translated code.
    pub fn run_with_traps(
        &mut self,
        stop: u32,
        budget: u64,
        handler: &mut dyn ExecutionTrap,
        interpreter_only: bool,
    ) -> Result<RunOutcome, String> {
        let saved = self.interpreter_only;
        self.interpreter_only |= interpreter_only;
        let result = self.run_execution(stop, budget, Some(handler));
        self.interpreter_only = saved;
        result
    }

    pub(crate) fn worker_retired(&self) -> u64 {
        #[cfg(native)]
        if let Some(native) = &self.native {
            return native.worker_retired();
        }
        0
    }

    pub(crate) fn whole_worker_jobs(&self) -> u64 {
        #[cfg(native)]
        if let Some(native) = &self.native {
            return native.whole_worker_jobs();
        }
        0
    }

    pub(crate) fn exhaustive_budget_exceeded(&self) -> u64 {
        crate::translate::opt::front::passes::exhaustive_budget_exceeded()
    }

    /// Diagnostic counts of the translated runs, as `name: value` pairs.
    pub fn diagnostics(&self) -> String {
        #[cfg(native)]
        if let Some(native) = &self.native {
            let mut report = format!(
                "{:?} translation_decodes {:?} unchecked faults {} checked {}",
                native.diagnostics,
                native.translation_decodes(),
                native.unchecked_faults,
                native.checked_count()
            );
            if let Some(versions) = native.version_diagnostics() {
                report.push_str(" tier1 versions");
                report.push_str(&versions);
            }
            if let Some(policy) = native.policy_diagnostics() {
                report.push_str(" optimization policy");
                report.push_str(&policy);
            }
            return report;
        }
        #[cfg(native)]
        if let Some(warning) = &self.native_warning {
            return warning.clone();
        }
        String::new()
    }

    #[cfg(all(test, native))]
    pub(crate) fn value_calls_at(&self, pc: u32) -> u64 {
        self.native.as_ref().unwrap().value_calls_at(pc)
    }

    /// Slow-path runs by EIP: interpreted after an exit, after a fault, and
    /// run by value calls. Counts only grow, so callers diff two readings.
    pub fn slow_path_sites(&self) -> Vec<(u32, [u64; 3])> {
        let mut sites = rustc_hash::FxHashMap::<u32, [u64; 3]>::default();
        #[cfg(native)]
        if let Some(native) = &self.native {
            for (eip, count) in native.value_histogram() {
                sites.entry(eip).or_default()[2] += count;
            }
        }
        for (which, histogram) in [&self.histogram, &self.faults].into_iter().enumerate() {
            for (&eip, &count) in histogram {
                sites.entry(eip).or_default()[which] += count;
            }
        }
        sites.into_iter().collect()
    }

    /// The form of the instruction at `eip` as the code there decodes now.
    pub fn instruction_form(&self, eip: u32) -> Option<crate::translate::front::tags::Code> {
        crate::translate::front::instruction_form(&self.memory, eip)
    }

    /// Instructions by form, most frequent first, as the code at their
    /// EIPs decodes now: those interpreted after an exit, after a fault, or
    /// (`which` 2) run by value calls.
    pub fn interpreted_forms(&self, which: u8) -> Vec<(crate::translate::front::tags::Code, u64)> {
        let mut forms = rustc_hash::FxHashMap::<_, u64>::default();
        #[cfg(native)]
        let helpers = self
            .native
            .as_ref()
            .map(crate::native::Native::value_histogram)
            .unwrap_or_default();
        #[cfg(not(native))]
        let helpers = rustc_hash::FxHashMap::default();
        let histogram = match which {
            0 => &self.histogram,
            1 => &self.faults,
            _ => &helpers,
        };
        for (&eip, &count) in histogram {
            if let Some(form) = self.instruction_form(eip) {
                *forms.entry(form).or_default() += count;
            }
        }
        let mut forms: Vec<_> = forms.into_iter().collect();
        forms.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
        forms
    }

    fn run_execution(
        &mut self,
        stop: u32,
        budget: u64,
        handler: Option<&mut dyn ExecutionTrap>,
    ) -> Result<RunOutcome, String> {
        let diagnostics = handler.as_ref().map_or(0, |handler| handler.diagnostics());
        let yield_on_spin = handler.as_ref().is_some_and(|h| h.allow_spin_yield());
        self.interpreter.yield_on_spin = yield_on_spin;
        if self.diagnostics != diagnostics {
            self.diagnostics = diagnostics;
            self.memory.count_host_access(diagnostics != 0);
            #[cfg(native)]
            if let Some(native) = &mut self.native {
                native.clear();
            }
        }
        // Another process of the family may have used the shared window.
        self.memory.attach()?;
        let mut bridge = Bridge {
            timestamp: std::mem::take(&mut self.timestamp),
            memory: &mut self.memory,
            error: None,
            trap: None,
            calls: 0,
            handler,
            parked: false,
            deadline: self.deadline,
            clock_due: true,
            unclocked_bytes: 0,
            bulk_calls: 0,
            bulk_bytes: 0,
            cliffs: std::mem::take(&mut self.stats.cliffs),
            scratch: Default::default(),
        };
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            native.set_spin_yield(yield_on_spin);
            native.set_computation_offer(
                self.verifier.is_none() && bridge.handler.is_some(),
                self.offered
                    .take()
                    .map(|(pc, _)| pc)
                    .filter(|&pc| pc == self.state.eip),
            );
            native.set_body_services(
                bridge
                    .handler
                    .as_ref()
                    .map_or_else(Default::default, |h| h.body_services()),
            );
            native.deadline = self.deadline.map(crate::native::deadline);
            native.interrupt = Some(self.interrupt.clone());
            native.pending_mask = if self.host_interrupts {
                u32::MAX
            } else {
                !adv_sync::pending::INTERRUPT
            };
            self.interrupt.fetch_and(
                !(adv_sync::pending::STOP | adv_sync::pending::WORK),
                Ordering::AcqRel,
            );
        }
        self.probe_sink = bridge.handler.as_ref().and_then(|h| h.probe_sink());
        // Observations follow only interpreter-only runs, as in the x64 engine.
        let mut trace = self
            .interpreter_only
            .then(|| self.instruction_trace.take())
            .flatten();
        let result = self.run_inner(stop, budget, &mut bridge, trace.as_deref_mut());
        self.interpreter.probes_mut().park(&mut self.state);
        #[cfg(native)]
        if let Some(native) = &mut self.native {
            self.offered = self
                .offered
                .or(native.take_offer_skip().map(|pc| (pc, None)));
        }
        if let Some(trace) = &mut trace {
            trace.boundary(&result, &self.state, &self.memory);
        }
        if trace.is_some() {
            self.instruction_trace = trace;
        }
        self.probe_sink = None;
        // Export canonical floating state at every public CPU boundary.
        self.state.refresh_mmx();
        self.stats.trap_calls += bridge.calls;
        self.stats.bulk_calls += bridge.bulk_calls;
        self.stats.bulk_bytes += bridge.bulk_bytes;
        self.stats.cliffs = bridge.cliffs;
        self.timestamp = bridge.timestamp;
        result
    }

    /// Publishes the hardware fault address of an access starting at `start`.
    fn fault_address(&mut self, start: u32, permission: u8) -> u32 {
        let address = adv_cpu_core::interpreter::fault_address(&self.memory, start, permission);
        self.state.fault_addr = address;
        address
    }

    /// Runs translated code from EIP; `None` where the host has none.
    #[cfg(native)]
    fn run_native(&mut self, stop: u32, bridge: &mut Bridge<'_>) -> Result<Option<Exit>, String> {
        let Some(native) = self.native.as_mut().filter(|_| !self.interpreter_only) else {
            return Ok(None);
        };
        let fuel = self.state.fuel;
        native.clock = (bridge as *mut Bridge<'_>).cast();
        native.probe_state = self.interpreter.probes_mut();
        native.probe_sink = &self.probe_sink;
        // Host calls run in place only with a handler to take them.
        let traps = if bridge.handler.is_some() {
            bridge.memory = &mut self.memory;
            (bridge as *mut Bridge<'_>).cast()
        } else {
            std::ptr::null_mut()
        };
        let entry = self.state.eip;
        let due = self.verifier.is_some()
            && self
                .verified
                .get(&entry)
                .is_none_or(|&n| n < tier_verify::ENTRIES);
        let run = if due {
            // The interpreter goes first and restores what it changed; the
            // unit then runs alone, with host calls left to the owner.
            let n = self.verified.entry(entry).or_default();
            *n += 1;
            let verifier = self.verifier.as_mut().unwrap();
            let counted = self.interpreter.frame_retired.take();
            let trace = verifier.record(
                entry,
                stop,
                &mut self.interpreter,
                &mut self.state,
                &mut self.memory,
            );
            self.interpreter.frame_retired = counted;
            let trace = trace?;
            let fuel = fuel.min(tier_verify::MAX_STEPS as u64);
            let run = native.run(
                &mut self.state,
                &mut self.memory,
                stop,
                fuel,
                std::ptr::null_mut(),
            )?;
            if let Some(run) = &run
                && !matches!(run.exit, Exit::FirstVisit | Exit::Untracked)
            {
                let check = trace.check_retired(run.retired as usize, &self.state, &self.memory);
                let strict = verifier.strict;
                record_verification(&mut self.stats.verification, strict, check)?;
            }
            Ok(run)
        } else {
            native.run(&mut self.state, &mut self.memory, stop, fuel, traps)
        };
        if let Some(error) = bridge.error.take() {
            return Err(error);
        }
        let Some(run) = run? else {
            return Ok(None);
        };
        if run.exit != Exit::Untracked {
            self.stats.native_entries += 1;
        }
        if run.translated != 0 {
            self.stats.compilations += 1;
            self.stats.native_code_bytes += run.translated as u64;
        }
        self.stats.invalidations = native.diagnostics.dropped_units;
        self.charge(run.retired);
        Ok(Some(run.exit))
    }

    fn charge(&mut self, retired: u32) {
        let retired = u64::from(retired);
        self.fuel_debt += retired.saturating_sub(self.state.fuel);
        self.state.fuel = self.state.fuel.saturating_sub(retired);
    }

    /// Whether the wall deadline has passed. Translated runs compare the
    /// virtual counter every time; otherwise reading the clock costs as
    /// much as a short run, so it is polled every few iterations, and one
    /// call is capped by its fuel anyway.
    fn past_deadline(&self, polls: u32) -> bool {
        #[cfg(native)]
        if let Some(native) = &self.native
            && native.deadline.is_some()
        {
            return native.past();
        }
        polls.is_multiple_of(16) && self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    #[cfg(not(native))]
    fn run_native(&mut self, _stop: u32, _bridge: &mut Bridge<'_>) -> Result<Option<Exit>, String> {
        Ok(None)
    }

    /// Begin or continue the attempt at a probed instruction and run it in
    /// the interpreter; `repeating` tells whether it is a REP instruction.
    fn run_probed(&mut self, units: u32, repeating: &mut bool) -> Execution {
        let sink = self.probe_sink.as_ref();
        (self.interpreter.probes_mut()).begin(&mut self.state, &self.memory, sink);
        let execution;
        (execution, *repeating) =
            self.interpreter
                .run_instruction(&mut self.state, &mut self.memory, units);
        execution
    }

    fn run_inner(
        &mut self,
        stop: u32,
        budget: u64,
        bridge: &mut Bridge<'_>,
        mut trace: Option<&mut Trace>,
    ) -> Result<RunOutcome, String> {
        self.interpreter.observe_transfers = trace.is_some();
        self.state.refresh_mmx();
        let paid = self.fuel_debt.min(budget);
        self.fuel_debt -= paid;
        self.state.fuel = budget - paid;
        let mut polls = 0u32;
        loop {
            if bridge.parked {
                return Ok(RunOutcome::Parked);
            }
            if self.state.eip == stop {
                return Ok(RunOutcome::ReachedStop);
            }
            polls = polls.wrapping_add(1);
            if self.past_deadline(polls) {
                return Ok(RunOutcome::Budget);
            }
            if self.state.fuel == 0 {
                return Ok(RunOutcome::Budget);
            }
            if self.host_interrupt_pending() {
                return Ok(RunOutcome::Interrupted);
            }
            if self
                .state
                .rep
                .as_ref()
                .is_some_and(|rep| rep.pc != self.state.eip)
            {
                self.state.rep = None;
            }
            if !self.interpreter.probes().is_empty() {
                self.interpreter.probes_mut().left(&mut self.state);
            }
            let has_hw_bp = self.state.debug_regs[5] & 0xff != 0;
            if has_hw_bp || self.memory.has_trapped_pages() {
                let _pages = self.memory.trap_pages(self.state.data_breakpoint_pages())?;
                #[cfg(native)]
                if let Some(native) = &mut self.native {
                    for page in _pages {
                        native.cut(page, page + 1);
                    }
                }
            }
            let data_breakpoints = has_hw_bp && self.state.has_data_breakpoints();
            if has_hw_bp {
                #[cfg(native)]
                if let Some(native) = &mut self.native {
                    for addr in self.state.exec_breakpoints().into_iter().flatten() {
                        native.observe_stop(addr);
                    }
                }
                if self.state.eflags & (1 << 16) == 0 {
                    let hit = self.state.exec_breakpoint_hit(self.state.eip);
                    if hit != 0 {
                        self.state.debug_regs[4] = (self.state.debug_regs[4] & !0xf) | hit;
                        let pc = self.state.eip;
                        if bridge.handler.is_none() {
                            return Ok(RunOutcome::Trap { pc, vector: 1 });
                        }
                        self.state.fuel = self.state.fuel.saturating_sub(1);
                        bridge.memory = &mut self.memory;
                        call_trap(bridge, &mut self.state, 1);
                        if let Some(error) = bridge.error.take() {
                            return Err(error);
                        }
                        continue;
                    }
                }
            }
            let entry = if self.interpreter.probes().is_empty() {
                None
            } else {
                self.interpreter.probes().get(self.state.eip)
            };
            if let Some(probe) = entry
                && probe.timing == Timing::Callback
                && self.probe_sink.is_some()
                && !self.interpreter.probes().attempting(self.state.eip)
                && self.state.probe.is_none()
                && self.memory.matches(probe.pc, &probe.bytes)
                && let Some(handler) = bridge.handler.as_mut()
            {
                if handler.probe_callback(&mut self.state, &mut self.memory, probe.id)? {
                    return Ok(RunOutcome::Parked);
                }
                if self.state.eip != probe.pc {
                    continue;
                }
            }
            // Interpreted runs reach the owner's target too (A64-CTL-14).
            if let Some(handler) = bridge.handler.as_ref()
                && let Some((target, original)) = handler
                    .required_redirect(self.state.eip)
                    .or_else(|| handler.redirect(self.state.eip))
                && self
                    .memory
                    .read_data(self.state.eip, original.len())
                    .is_ok_and(|bytes| bytes.as_ref() == original)
                && handler
                    .redirect_checks(self.state.eip)
                    .iter()
                    .all(|(at, original)| {
                        self.memory
                            .read_data(*at, original.len())
                            .is_ok_and(|bytes| bytes.as_ref() == original.as_ref())
                    })
            {
                // The intact redirect consumes the entry. Its inputs are
                // final before the thunk sees the call.
                if entry.is_some_and(|p| matches!(p.timing, Timing::Entry | Timing::Callback)) {
                    let probes = self.interpreter.probes_mut();
                    let sink = self.probe_sink.as_ref();
                    if probes.begin(&mut self.state, &self.memory, sink) {
                        probes.end(Attempt::Committed, &self.state, &self.memory, sink);
                    }
                }
                self.state.eip = target;
                continue;
            }
            let single_step = self.state.eflags & (1 << 8) != 0;
            let had_rf = self.state.eflags & (1 << 16) != 0;
            // A restored TF or RF needs precise instruction boundaries.
            let precise_flags = self.state.eflags & ((1 << 8) | (1 << 16)) != 0;
            // Breakpoints compare every instruction the interpreter runs.
            let units = if has_hw_bp {
                1
            } else {
                self.state.fuel.min(BLOCK_UNITS) as u32
            };
            let (units, observed) = trace.as_deref_mut().map_or((units, None), |trace| {
                trace.prepare(units, &self.state, &self.memory)
            });
            let resume = self
                .computation_resume
                .take()
                .filter(|(pc, exit)| *pc == self.state.eip && matches!(exit, Exit::Event(_)));
            let mut interpreted = true;
            // The interpreter runs a probed instruction alone, so it is seen
            // to commit (EXEC-PROBE-1); translated code publishes its own.
            let mut pc = self.state.eip;
            let mut probed = entry.is_some();
            let mut repeating = false;
            // A guest callback has already returned to the owner. Complete
            // its instruction precisely, even at an indirect call or return.
            let owner = entry.is_some_and(|p| matches!(p.timing, Timing::Entry | Timing::Callback));
            let mut data_hit = 0;
            if data_breakpoints
                && (observed.is_some() || owner || precise_flags || resume.is_some())
            {
                data_hit = self.state.data_breakpoint_hit(&self.memory);
            }
            let (execution, last_units) = if observed.is_some() || owner {
                let execution = if probed {
                    self.run_probed(1, &mut repeating)
                } else {
                    self.interpreter
                        .run_chunk(&mut self.state, &mut self.memory, 1)
                };
                (execution, execution.units)
            } else if let Some(exit) = match resume {
                _ if precise_flags => Some(Exit::Event(Event::DebugFlags)),
                Some((_, exit)) => Some(exit),
                None => {
                    let exit = self.run_native(stop, bridge)?;
                    // Translated code may have run on to another instruction.
                    pc = self.state.eip;
                    if data_breakpoints {
                        data_hit = self.state.data_breakpoint_hit(&self.memory);
                    }
                    probed = self.interpreter.probes().at(pc);
                    exit
                }
            } {
                match exit {
                    Exit::Dispatch | Exit::Budget => continue,
                    #[cfg(native)]
                    Exit::FirstVisit if probed => {
                        let execution = self.run_probed(units, &mut repeating);
                        (execution, execution.units)
                    }
                    #[cfg(native)]
                    Exit::FirstVisit if has_hw_bp => self.interpreter.run_block(
                        &mut self.state,
                        &mut self.memory,
                        units,
                        stop,
                        None,
                    ),
                    #[cfg(native)]
                    Exit::FirstVisit => {
                        let fuel = self.state.fuel.min(crate::native::SLICE) as u32;
                        let visit = self.interpreter.run_first_visit(
                            &mut self.state,
                            &mut self.memory,
                            stop,
                            fuel,
                        );
                        let diagnostics = &mut self.native.as_mut().unwrap().diagnostics;
                        diagnostics.first_declined += u64::from(visit.slow);
                        diagnostics.first_quick_decodes += u64::from(visit.quick_decodes);
                        diagnostics.first_full_decodes += u64::from(visit.full_decodes);
                        (visit.execution, visit.last_units)
                    }
                    #[cfg(not(native))]
                    Exit::FirstVisit => unreachable!("no native dispatch"),
                    Exit::Untracked if probed => {
                        let execution = self.run_probed(units, &mut repeating);
                        (execution, execution.units)
                    }
                    Exit::Untracked => self.interpreter.run_block(
                        &mut self.state,
                        &mut self.memory,
                        units,
                        stop,
                        None,
                    ),
                    Exit::Computation => {
                        #[cfg(native)]
                        {
                            let scoped = self.native.as_mut().unwrap().scoped_offer.take();
                            self.offered = Some((self.state.eip, scoped));
                        }
                        return Ok(RunOutcome::Computation);
                    }
                    Exit::Plan(_) => unreachable!("plan events complete at the native boundary"),
                    Exit::Optimized => {
                        unreachable!("optimized forms run only on computation workers")
                    }
                    Exit::Recall => unreachable!("only computation entries can be recalled"),
                    Exit::Reschedule => return Ok(RunOutcome::Reschedule),
                    Exit::Yield => {
                        if let Some(handler) = bridge.handler.as_mut() {
                            bridge.parked =
                                handler.body_yield(&mut self.state, &mut self.memory)?;
                        }
                        continue;
                    }
                    Exit::Event(Event::Exception(vector)) => {
                        interpreted = false;
                        let step = Step::Trap {
                            pc: self.state.eip,
                            vector,
                        };
                        (Execution { step, units: 0 }, 0)
                    }
                    Exit::Event(Event::Unsupported(code)) => {
                        interpreted = false;
                        let code = crate::translate::front::tags::Code::try_from(usize::from(code))
                            .expect("prepared instruction form");
                        let step = Step::Unsupported {
                            pc: self.state.eip,
                            code,
                        };
                        (Execution { step, units: 0 }, 0)
                    }
                    Exit::Event(Event::Software { vector, len }) => {
                        interpreted = false;
                        let pc = self.state.eip;
                        self.state.eip = pc.wrapping_add(u32::from(len));
                        let step = Step::Trap { pc, vector };
                        (Execution { step, units: 0 }, 1)
                    }
                    Exit::Event(event) => {
                        let pc = self.state.eip;
                        match event {
                            Event::Replay => *self.faults.entry(pc).or_default() += 1,
                            Event::DebugFlags => (),
                            _ => *self.histogram.entry(pc).or_default() += 1,
                        }
                        let execution = if probed {
                            self.run_probed(1, &mut repeating)
                        } else {
                            self.interpreter
                                .run_chunk(&mut self.state, &mut self.memory, 1)
                        };
                        #[cfg(native)]
                        if let Some(native) = &mut self.native {
                            native.note_interpretation(
                                pc,
                                event,
                                matches!(execution.step, Step::InvalidInstruction { .. }),
                            );
                        }
                        (execution, execution.units)
                    }
                }
            } else if probed {
                let execution = self.run_probed(units, &mut repeating);
                (execution, execution.units)
            } else {
                self.interpreter
                    .run_block(&mut self.state, &mut self.memory, units, stop, None)
            };
            if interpreted {
                self.stats.interpreter_entries += 1;
                self.stats.interpreter_instructions += u64::from(execution.units);
                bridge
                    .cliffs
                    .interpreted(adv_cpu_core::InterpreterReason::Forced, execution.units);
            }
            #[cfg(native)]
            if execution.units != 0
                && let Some(native) = &mut self.native
            {
                native.progressed();
            }
            self.charge(execution.units);
            let step = match execution.step {
                Step::ReadTimestamp { pc, next } => {
                    let ticks = bridge.read_timestamp();
                    self.state.regs[0] = ticks as u32;
                    self.state.regs[2] = (ticks >> 32) as u32;
                    self.state.eip = next;
                    if single_step {
                        Step::Trap { pc, vector: 1 }
                    } else {
                        Step::Executed
                    }
                }
                Step::InvalidInstruction { pc } if bridge.handler.is_some() => {
                    Step::Trap { pc, vector: 6 }
                }
                other => other,
            };
            if probed && self.interpreter.probes().attempting(pc) {
                let attempt = Attempt::of(execution, pc, &self.state, repeating);
                let sink = self.probe_sink.as_ref();
                (self.interpreter.probes_mut()).end(attempt, &self.state, &self.memory, sink);
            }
            if let Some(observed) = observed {
                trace.as_deref_mut().unwrap().complete(
                    observed,
                    step,
                    execution.units,
                    &self.state,
                    &self.memory,
                );
            }
            let unfinished = (data_hit != 0 || had_rf)
                && self.state.eip == pc
                && self.state.at_repeated_string(&self.memory);
            let step = match step {
                // The access completed, so this is a trap. RF is set only
                // between the elements of a repeated string.
                Step::Executed | Step::Trap { vector: 1, .. }
                    if data_hit != 0 && execution.units != 0 =>
                {
                    self.state.debug_regs[4] = (self.state.debug_regs[4] & !0xf) | data_hit;
                    self.state.eflags &= !(1 << 16);
                    self.state.eflags |= u32::from(unfinished) << 16;
                    Step::Trap {
                        pc: self.state.eip,
                        vector: 1,
                    }
                }
                other => other,
            };
            match step {
                Step::Executed => {
                    if had_rf && execution.units != 0 {
                        self.state.eflags &= !(1 << 16);
                        // RF holds off a breakpoint until the last element.
                        if unfinished && self.state.exec_breakpoint_hit(pc) != 0 {
                            self.state.eflags |= 1 << 16;
                        }
                    }
                }
                Step::SpinBackedge => return Ok(RunOutcome::Reschedule),
                Step::ReadTimestamp { .. } => unreachable!("completed by the execution owner"),
                Step::ReadFault { pc, address } => {
                    let address = self.fault_address(address, adv_cpu_core::READ);
                    return Ok(RunOutcome::ReadFault { pc, address });
                }
                Step::WriteFault { pc, address } => {
                    let address = self.fault_address(address, adv_cpu_core::WRITE);
                    return Ok(RunOutcome::WriteFault { pc, address });
                }
                Step::FetchFault { pc, address } => {
                    self.state.fault_addr = address;
                    return Ok(RunOutcome::FetchFault { pc, address });
                }
                Step::InvalidInstruction { pc } => {
                    return Ok(RunOutcome::InvalidInstruction { pc });
                }
                Step::Unsupported { pc, code } => {
                    return Ok(RunOutcome::UnsupportedInstruction { pc, code });
                }
                Step::Trap { pc, vector } => {
                    // The synthetic scenario's diagnostic boundary.
                    if vector == 0x2d
                        && self.state.regs[0] == 0x4849_544f
                        && crate::jit_map::enabled()
                    {
                        crate::jit_map::optimized(
                            pc,
                            format_args!("mark\t{}\t{}", self.state.regs[1], self.diagnostics()),
                        );
                        continue;
                    }
                    if bridge.handler.is_none() {
                        return Ok(RunOutcome::Trap { pc, vector });
                    }
                    if last_units == 0 {
                        // A handler repeatedly returning to an unchanged fault
                        // must still yield to the machine scheduler.
                        self.state.fuel = self.state.fuel.saturating_sub(1);
                    }
                    bridge.memory = &mut self.memory;
                    call_trap(bridge, &mut self.state, u32::from(vector));
                    if let Some(error) = bridge.error.take() {
                        return Err(error);
                    }
                }
            }
        }
    }
}

/// Why translated code cannot see `probe`'s instruction commit: a return
/// or indirect transfer commits inside a dispatch, and an x87 instruction
/// keeps its stack in host registers. A conditional branch publishes as it
/// starts, so it can only read its inputs.
#[cfg(native)]
use adv_cpu_core::probe::Refusal;

#[cfg(native)]
fn untranslatable(probe: &adv_cpu_core::probe::Probe) -> Option<&'static str> {
    use adv_cpu_core::probe::{Flow, Timing};
    match Flow::of(&probe.bytes, probe.pc) {
        None => Some("not an instruction"),
        Some(Flow::Indirect) => Some("a return or indirect transfer"),
        Some(Flow::Conditional) if probe.timing == Timing::Outputs => {
            Some("a conditional branch's outputs")
        }
        _ if adv_cpu_core::probe::floating(&probe.bytes) => Some("an x87 instruction"),
        _ => None,
    }
}

/// Accounts one verified exit; strict mode stops at a mismatch.
#[cfg(native)]
fn record_verification(
    stats: &mut VerifyStats,
    strict: bool,
    check: Option<Result<Check, String>>,
) -> Result<(), String> {
    match check {
        None => stats.inconclusive += 1,
        Some(Ok(Check::Equal)) => stats.verified += 1,
        Some(Ok(Check::MxcsrFlags)) => stats.mxcsr_flags += 1,
        Some(Err(report)) => {
            stats.mismatches += 1;
            if strict {
                return Err(format!("tier verification: {report}"));
            }
            if stats.reports.len() < tier_verify::REPORTS {
                stats.reports.push(report);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod differential;
#[cfg(test)]
mod instruction_trace_tests {
    // These vectors contain address ranges, not the elements of each range.
    #![allow(clippy::single_range_in_vec_init)]
    use super::Executor;

    fn executor(base: u32, len: usize) -> Executor {
        Executor::new(base, len).unwrap()
    }

    /// Reserved memory is no guest window, so the executor only interprets.
    fn reserved(memory: adv_cpu_core::Memory) -> Executor {
        Executor::create(memory, false).unwrap()
    }

    fn run_interpreted(cpu: &mut Executor, stop: u32, budget: u64) -> adv_cpu_core::RunOutcome {
        cpu.run_interpreted(stop, budget).unwrap()
    }

    include!("../../adv-cpu-core/src/instruction_trace/executor_tests.rs");
}
#[cfg(all(test, native))]
mod host_call_tests;
#[cfg(test)]
mod probe_tests;

#[cfg(all(test, native))]
mod speed_tests {
    use super::*;

    // spec: A64-OPT-13
    #[test]
    fn disabling_tiering_keeps_native_units_but_prevents_loop_promotion() {
        use adv_cpu_core::engine::{Engine, EngineOptions};
        use adv_cpu_core::memory::{EXEC, READ, WRITE};

        let mut cpu = crate::Cpu::new(0x12000, true).unwrap();
        cpu.configure(&EngineOptions {
            tiered_compilation: false,
            ..EngineOptions::default()
        })
        .unwrap();
        let executor = cpu.executor_mut();
        assert!(executor.tier1_only());
        let head = 0x10000;
        executor.map(head, 4096, READ | WRITE).unwrap();
        executor.write(head, &[0x40, 0x49, 0x75, 0xfc]).unwrap(); // inc eax; dec ecx; jnz head
        executor.memory.protect(head, 4096, READ | EXEC).unwrap();
        executor.state.eip = head;
        executor.state.regs[1] = 4096;
        assert_eq!(
            executor.run(head + 4, 20000).unwrap(),
            RunOutcome::ReachedStop
        );
        assert_eq!(executor.state.regs[0], 4096);
        assert!(executor.stats.native_entries > 0);
        assert_eq!(
            executor.native.as_ref().unwrap().resident_arrivals(head),
            None
        );
    }

    // spec: A64-CTL-4 A64-CTL-5
    #[test]
    fn shadow_returns_follow_the_saved_guest_context() {
        use adv_cpu_core::memory::{EXEC, READ, WRITE};

        const OUTSIDE: u32 = 0x1_0000;
        const HEAD: u32 = OUTSIDE + 0x4000;
        const DATA: u32 = 0x2_0000;
        const SECOND: u32 = OUTSIDE + 0x100;
        const CALLEE: u32 = OUTSIDE + 0x200;
        let mut executor = Executor::address_space().unwrap();
        let memory = &mut executor.memory;
        memory.map(OUTSIDE, 0x8000, READ | WRITE).unwrap();
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        for addr in [OUTSIDE, SECOND] {
            let mut code = vec![0xff, 0xd6, 0xe9]; // call esi; jmp HEAD
            code.extend((HEAD - (addr + 7)).to_le_bytes());
            memory.write(addr, &code).unwrap();
        }
        let mut callee = vec![0x90; 128];
        callee.push(0xc3);
        memory.write(CALLEE, &callee).unwrap();
        memory.protect(OUTSIDE, 0x8000, READ | EXEC).unwrap();
        let native = executor.native.as_mut().unwrap();
        native.count_resident_entries = true;
        native.first_visits = false;
        let blank = executor.save_context().unwrap();
        let suspend = |executor: &mut Executor, entry, stack| {
            executor.restore_context(&blank).unwrap();
            executor.state.eip = entry;
            executor.state.regs[4] = stack;
            executor.state.regs[6] = CALLEE;
            let run = executor
                .native
                .as_mut()
                .unwrap()
                .run(
                    &mut executor.state,
                    &mut executor.memory,
                    HEAD,
                    1,
                    std::ptr::null_mut(),
                )
                .unwrap()
                .unwrap();
            assert_eq!((executor.state.eip, run.retired), (CALLEE, 1));
            executor.save_context().unwrap()
        };
        let a = suspend(&mut executor, OUTSIDE, DATA + 0x1000);
        let b = suspend(&mut executor, SECOND, DATA + 0x2000);
        let misses = |native: &crate::native::Native| {
            native
                .diagnostics
                .plan_events
                .get("lookup_miss")
                .copied()
                .unwrap_or_default()
        };
        let before = misses(executor.native.as_ref().unwrap());
        for (saved, stack) in [(&a, DATA + 0x1000), (&b, DATA + 0x2000)] {
            executor.restore_context(saved).unwrap();
            let native = executor.native.as_mut().unwrap();
            let run = native
                .run(
                    &mut executor.state,
                    &mut executor.memory,
                    HEAD,
                    4096,
                    std::ptr::null_mut(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                (executor.state.eip, executor.state.regs[4], run.retired),
                (HEAD, stack, 130)
            );
            assert!(native.save_shadow().is_none());
            assert_eq!(misses(native), before);
        }

        let saved = suspend(&mut executor, OUTSIDE, DATA + 0x1000);
        assert!(saved.shadow.is_some());
        executor.native.as_mut().unwrap().clear();
        executor.restore_context(&saved).unwrap();
        let native = executor.native.as_mut().unwrap();
        assert!(native.save_shadow().is_none());
        let run = native
            .run(
                &mut executor.state,
                &mut executor.memory,
                HEAD,
                4096,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (executor.state.eip, executor.state.regs[4], run.retired),
            (HEAD, DATA + 0x1000, 130)
        );
    }

    // spec: A64-CTL-7 A64-CTL-9
    #[test]
    fn slice_debt_follows_the_saved_execution_context() {
        let mut cpu = Executor::address_space().unwrap();
        let code = 0x10000;
        cpu.map(code, 0x4000, 7).unwrap();
        cpu.write(code, &[0x40; 8]).unwrap(); // INC EAX
        cpu.native.as_mut().unwrap().first_visits = false;
        cpu.state.eip = code;
        assert_eq!(cpu.run(code + 4, 1).unwrap(), RunOutcome::ReachedStop);
        assert_eq!(cpu.state.regs[0], 4);
        assert_eq!(cpu.fuel_debt, 3);

        let context = cpu.save_context().unwrap();
        for _ in 0..2 {
            cpu.restore_context(&context).unwrap();
            assert_eq!(cpu.run(code + 8, 2).unwrap(), RunOutcome::Budget);
            assert_eq!(cpu.state.eip, code + 4);
            assert_eq!(cpu.state.regs[0], 4);
            assert_eq!(cpu.run(code + 8, 2).unwrap(), RunOutcome::ReachedStop);
            assert_eq!(cpu.state.regs[0], 8);
        }
        assert_eq!(cpu.stats.interpreter_entries, 0);
    }
    use iced_x86::code_asm::*;

    // spec: WINE-UI-8, A64-TR-2, A64-TR-4
    #[test]
    fn speed_retired_forms_join_native_values_first_visits_and_rep() {
        const CODE: u32 = 0x10000;
        const FIRST: u32 = 0x11000;
        const DATA: u32 = 0x20000;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut again = a.create_label();
        a.mov(ebp, 3).unwrap();
        a.set_label(&mut again).unwrap();
        a.shrd(eax, edx, cl).unwrap(); // native form
        a.fnop().unwrap();
        a.mov(ecx, 5).unwrap();
        a.rep().movsb().unwrap();
        a.dec(ebp).unwrap();
        a.jnz(again).unwrap();
        let code = a.assemble(u64::from(CODE)).unwrap();
        let stop = CODE + code.len() as u32;
        let mut a = CodeAssembler::new(32).unwrap();
        a.nop().unwrap();
        a.jmp(u64::from(CODE)).unwrap();
        let first = a.assemble(u64::from(FIRST)).unwrap();
        for interpreted in [false, true] {
            let mut cpu = Executor::address_space().unwrap();
            cpu.interpreter_only = interpreted;
            cpu.map(CODE, 0x4000, 7).unwrap();
            cpu.map(DATA, 0x4000, 3).unwrap();
            cpu.write(CODE, &code).unwrap();
            cpu.write(FIRST, &first).unwrap();
            let start = |cpu: &mut Executor, pc| {
                cpu.state = CpuState::default();
                cpu.state.eip = pc;
                cpu.state.regs[6] = DATA + 0x100;
                cpu.state.regs[7] = DATA + 0x200;
            };
            assert_eq!(cpu.retired_forms(), None);
            // Warm the loop's entries without visiting FIRST.
            for _ in 0..3 {
                start(&mut cpu, CODE);
                assert_eq!(cpu.run(stop, 1000).unwrap(), RunOutcome::ReachedStop);
            }
            cpu.count_tier0(true);
            start(&mut cpu, FIRST);
            assert_eq!(cpu.run(stop, 1000).unwrap(), RunOutcome::ReachedStop);
            let expected = if interpreted {
                [0, 0, 0, 21, 15]
            } else {
                // Native REP elements count as translated work.
                [31, 0, 0, 2, 0]
            };
            assert_eq!(
                cpu.retired_forms(),
                Some(expected),
                "interpreted={interpreted}"
            );
            // A zero-length REP still retires an instruction, with no elements.
            cpu.count_tier0(true);
            start(&mut cpu, FIRST);
            cpu.write(FIRST, &[0xf3, 0xa4]).unwrap();
            cpu.state.eip = FIRST;
            assert_eq!(cpu.run(FIRST + 2, 10).unwrap(), RunOutcome::ReachedStop);
            assert_eq!(cpu.retired_forms().unwrap().iter().take(4).sum::<u64>(), 1);
            assert_eq!(cpu.retired_forms().unwrap()[4], 0);
        }
    }

    // spec: WINE-UI-8
    #[test]
    fn speed_retired_forms_count_partial_rep_and_single_steps() {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(0x10000, 0x4000, 7).unwrap();
        cpu.map(0x20000, 0x4000, 3).unwrap();
        cpu.write(0x10000, &[0xf3, 0xa4]).unwrap();
        cpu.native.as_mut().unwrap().first_visits = false;
        cpu.count_tier0(true);
        cpu.state.eip = 0x10000;
        cpu.state.regs[1] = 9;
        cpu.state.regs[6] = 0x20000;
        cpu.state.regs[7] = 0x20100;
        // The budget cut leaves after the last translated element.
        assert_eq!(cpu.run(0x10002, 4).unwrap(), RunOutcome::Budget);
        assert_eq!(cpu.retired_forms(), Some([4, 0, 0, 0, 0]));
        assert_eq!(cpu.run(0x10002, 20).unwrap(), RunOutcome::ReachedStop);
        assert_eq!(cpu.retired_forms(), Some([9, 0, 0, 0, 0]));
        cpu.count_tier0(true);
        cpu.write(0x11000, &[0x90]).unwrap();
        cpu.state.eip = 0x11000;
        cpu.state.eflags |= 1 << 8;
        assert!(matches!(
            cpu.run(0x11001, 10).unwrap(),
            RunOutcome::Trap { vector: 1, .. }
        ));
        assert_eq!(cpu.retired_forms(), Some([0, 0, 0, 1, 0]));
        cpu.count_tier0(true);
        cpu.write(0x12000, &[0xcc]).unwrap(); // an event delivered by the owner
        cpu.state.eip = 0x12000;
        cpu.state.eflags &= !(1 << 8);
        assert!(matches!(
            cpu.run(0x12001, 10).unwrap(),
            RunOutcome::Trap { vector: 3, .. }
        ));
        assert_eq!(cpu.retired_forms(), Some([1, 0, 0, 0, 0]));
    }

    // spec: WINE-UI-8, A64-MEM-5
    #[test]
    fn speed_retired_forms_refund_faulting_instructions_and_rep() {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(0x10000, 0x4000, 7).unwrap();
        cpu.map(0x20000, 0x4000, 3).unwrap();
        cpu.native.as_mut().unwrap().first_visits = false;
        cpu.count_tier0(true);
        // Native NEG reads successfully, but its store faults.
        cpu.write(0x10000, &[0xf7, 0x1b]).unwrap();
        cpu.protect(0x20000, 0x4000, 1).unwrap();
        cpu.state.eip = 0x10000;
        cpu.state.regs[3] = 0x20000;
        assert!(matches!(
            cpu.run(0x10002, 100).unwrap(),
            RunOutcome::WriteFault { .. }
        ));
        assert_eq!(cpu.retired_forms(), Some([0; 5]));
        // REP retains completed elements when its next source faults.
        cpu.count_tier0(true);
        cpu.protect(0x20000, 0x4000, 3).unwrap();
        cpu.write(0x11000, &[0xf3, 0xa4]).unwrap();
        cpu.state.eip = 0x11000;
        cpu.state.regs[1] = 5;
        cpu.state.regs[6] = 0x23ffe;
        cpu.state.regs[7] = 0x20000;
        assert!(matches!(
            cpu.run(0x11002, 100).unwrap(),
            RunOutcome::ReadFault { .. }
        ));
        assert_eq!(cpu.retired_forms(), Some([2, 0, 0, 0, 0]));
    }

    // spec: WINE-THR-5
    #[test]
    fn hardware_exec_breakpoint_fires_and_respects_rf() {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(0x10000, 0x4000, 7).unwrap();
        cpu.write(0x10000, &[0x90, 0x90, 0x90, 0x90]).unwrap();
        cpu.state.eip = 0x10000;
        // Enable local DR3 at 0x10002 and local DR0 at 0x10003.
        cpu.state.debug_regs[0] = 0x10003;
        cpu.state.debug_regs[3] = 0x10002;
        cpu.state.debug_regs[5] = 0x41;
        assert_eq!(
            cpu.run(0x10004, 100).unwrap(),
            RunOutcome::Trap {
                pc: 0x10002,
                vector: 1
            }
        );
        assert_eq!(cpu.state.eip, 0x10002);
        assert_eq!(cpu.state.debug_regs[4] & 0xf, 1 << 3);
        // Setting RF allows 0x10002 to execute once, clears RF, and hits DR0 at 0x10003.
        cpu.state.eflags |= 1 << 16;
        assert_eq!(
            cpu.run(0x10004, 100).unwrap(),
            RunOutcome::Trap {
                pc: 0x10003,
                vector: 1
            }
        );
        assert_eq!(cpu.state.eip, 0x10003);
        assert_eq!(cpu.state.eflags & (1 << 16), 0);
        assert_eq!(cpu.state.debug_regs[4] & 0xf, 1 << 0);
        cpu.state.eflags |= 1 << 16;
        assert_eq!(cpu.run(0x10004, 100).unwrap(), RunOutcome::ReachedStop);
        assert_eq!(cpu.state.eip, 0x10004);
    }

    /// Arms DR0 for any access to four bytes at `address`.
    fn watch(cpu: &mut Executor, address: u32) {
        cpu.state.debug_regs = [address, 0, 0, 0, 0, 0xf_0001];
    }

    // spec: WINE-THR-6, A64-MEM-15
    #[test]
    fn data_breakpoints_stop_translated_accesses_after_they_complete() {
        // Each instruction accesses [esi], and `jmp` returns to it.
        for code in [
            &[0x8b, 0x06][..],                           // mov eax, [esi]
            &[0x89, 0x06],                               // mov [esi], eax
            &[0x01, 0x06],                               // add [esi], eax
            &[0xf0, 0x0f, 0xc1, 0x06],                   // lock xadd [esi], eax
            &[0xff, 0x36],                               // push [esi]
            &[0xdb, 0x06],                               // fild dword [esi]
            &[0xd9, 0x1e],                               // fstp dword [esi]
            &[0x0f, 0x10, 0x06],                         // movups xmm0, [esi]
            &[0xa5, 0x83, 0xee, 0x04, 0x83, 0xef, 0x04], // movsd; back up
        ] {
            let mut cpu = Executor::address_space().unwrap();
            cpu.map(0x10000, 0x1000, 5).unwrap();
            cpu.map(0x20000, 0x8000, 3).unwrap();
            let mut program = code.to_vec();
            program.extend([0xeb, 0u8.wrapping_sub(code.len() as u8 + 2)]);
            cpu.write(0x10000, &program).unwrap();
            cpu.state.eip = 0x10000;
            let reset = |cpu: &mut Executor| {
                cpu.state.regs[4] = 0x27000;
                cpu.state.regs[6] = 0x20100;
                cpu.state.regs[7] = 0x24100;
                cpu.state.x87 = Default::default();
            };
            // Translated before the breakpoint exists.
            for _ in 0..8 {
                reset(&mut cpu);
                assert_eq!(cpu.run(0, 200).unwrap(), RunOutcome::Budget);
            }
            for round in 0..64 {
                reset(&mut cpu);
                cpu.state.eip = 0x10000;
                watch(&mut cpu, 0x20100);
                let next = 0x10000
                    + if code[0] == 0xa5 {
                        1
                    } else {
                        code.len() as u32
                    };
                let outcome = cpu.run(0, 200).unwrap();
                assert_eq!(
                    outcome,
                    RunOutcome::Trap {
                        pc: next,
                        vector: 1
                    },
                    "{code:x?} {round}"
                );
                assert_eq!(cpu.state.debug_regs[4], 1);
            }
            // Another breakpoint of the same page leaves these accesses alone.
            reset(&mut cpu);
            watch(&mut cpu, 0x20200);
            assert_eq!(cpu.run(0, 400).unwrap(), RunOutcome::Budget, "{code:x?}");
            assert!(cpu.memory.traps(0x20100, 4));
            // A thread without breakpoints gets the page back.
            cpu.state.debug_regs = [0; 6];
            reset(&mut cpu);
            assert_eq!(cpu.run(0, 400).unwrap(), RunOutcome::Budget, "{code:x?}");
            assert!(!cpu.memory.has_trapped_pages());
            assert!(cpu.memory.direct(0x20100, 4, true).is_some());
        }
    }

    // spec: WINE-THR-6, A64-MEM-15
    #[test]
    fn data_breakpoints_stop_repeated_strings_after_their_element() {
        // rep stosd, rep movsd, repe cmpsd, repne scasd over 0x40 elements.
        // Each watches the element at index 0x10 of one operand.
        for (code, source) in [
            (&[0xf3, 0xab][..], false),
            (&[0xf3, 0xa5], false),
            (&[0xf3, 0xa5], true),
            (&[0xf3, 0xa7], false),
            (&[0xf3, 0xa7], true),
            (&[0xf2, 0xaf], false),
        ] {
            let mut cpu = Executor::address_space().unwrap();
            cpu.map(0x10000, 0x1000, 5).unwrap();
            cpu.map(0x20000, 0x8000, 3).unwrap();
            let mut program = code.to_vec();
            program.extend([0xeb, 0xfe]);
            cpu.write(0x10000, &program).unwrap();
            let start = |cpu: &mut Executor| {
                cpu.state.eip = 0x10000;
                cpu.state.regs[0] = 7;
                cpu.state.regs[1] = 0x40;
                cpu.state.regs[6] = 0x20100;
                cpu.state.regs[7] = 0x24100;
                cpu.write(0x24000, &[0; 0x1000]).unwrap();
            };
            for _ in 0..8 {
                start(&mut cpu);
                assert_eq!(cpu.run(0, 200).unwrap(), RunOutcome::Budget);
            }
            for round in 0..16 {
                start(&mut cpu);
                watch(&mut cpu, if source { 0x20140 } else { 0x24140 });
                assert!(
                    matches!(cpu.run(0, 200).unwrap(), RunOutcome::Trap { vector: 1, .. }),
                    "{code:x?} {source} {round}"
                );
                assert_eq!(cpu.state.regs[1], 0x2f, "{code:x?} {source} {round}");
                assert_eq!(cpu.state.eip, 0x10000);
                assert_ne!(cpu.state.eflags & (1 << 16), 0, "the string is unfinished");
                // The rest of the string runs on from there.
                assert_eq!(cpu.run(0, 200).unwrap(), RunOutcome::Budget);
                assert_eq!(cpu.state.regs[1], 0, "{code:x?} {source} {round}");
            }
        }
    }

    // spec: WINE-THR-5
    #[test]
    fn resume_flag_covers_every_element_of_a_repeated_string() {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(0x10000, 0x1000, 5).unwrap();
        cpu.map(0x20000, 0x1000, 3).unwrap();
        cpu.write(0x10000, &[0xf3, 0xab, 0xeb, 0xfe]).unwrap(); // rep stosd
        for _ in 0..16 {
            cpu.state.eip = 0x10000;
            cpu.state.regs[1] = 0x40;
            cpu.state.regs[7] = 0x20000;
            cpu.state.debug_regs = [0x10000, 0, 0, 0, 0, 1];
            let stop = RunOutcome::Trap {
                pc: 0x10000,
                vector: 1,
            };
            assert_eq!(cpu.run(0, 200).unwrap(), stop);
            assert_eq!(cpu.state.regs[1], 0x40);
            assert_eq!(cpu.state.eflags & (1 << 16), 0);
            cpu.state.eflags |= 1 << 16;
            assert_eq!(cpu.run(0, 200).unwrap(), RunOutcome::Budget);
            assert_eq!((cpu.state.regs[1], cpu.state.eip), (0, 0x10002));
            assert_eq!(cpu.state.eflags & (1 << 16), 0);
        }
    }

    // spec: WINE-THR-6, A64-MEM-15
    #[test]
    fn data_breakpoints_stop_transfers_through_watched_words() {
        // Each transfer reads the word at 0x20100 and lands at 0x10100, or
        // reaches it through an entry that jumps through the word.
        for code in [
            &[0xff, 0x15, 0x00, 0x01, 0x02, 0x00][..], // call [0x20100]
            &[0xff, 0x25, 0x00, 0x01, 0x02, 0x00],     // jmp [0x20100]
            &[0xff, 0x16],                             // call [esi]
            &[0xe8, 0xfb, 0x01, 0x00, 0x00],           // call 0x10200
            // cmp eax, 4; ja 0x10100; jmp [0x20100+eax*4]
            &[
                0x83, 0xf8, 4, 0x0f, 0x87, 0xf7, 0, 0, 0, 0xff, 0x24, 0x85, 0, 1, 2, 0,
            ],
        ] {
            for writable in [false, true] {
                let mut cpu = Executor::address_space().unwrap();
                cpu.map(0x10000, 0x1000, 5).unwrap();
                cpu.map(0x20000, 0x1000, 3).unwrap();
                cpu.map(0x30000, 0x1000, 3).unwrap();
                cpu.write(0x10000, code).unwrap();
                cpu.write(0x10100, &[0xeb, 0xfe]).unwrap();
                cpu.write(0x10200, &[0xff, 0x25, 0, 1, 2, 0]).unwrap();
                for slot in 0..5 {
                    cpu.write(0x20100 + slot * 4, &0x10100u32.to_le_bytes())
                        .unwrap();
                }
                if !writable {
                    cpu.protect(0x20000, 0x1000, 1).unwrap();
                }
                let start = |cpu: &mut Executor| {
                    cpu.state.eip = 0x10000;
                    cpu.state.regs[0] = 0;
                    cpu.state.regs[4] = 0x30800;
                    cpu.state.regs[6] = 0x20100;
                };
                for _ in 0..16 {
                    start(&mut cpu);
                    assert_eq!(cpu.run(0, 20).unwrap(), RunOutcome::Budget);
                }
                for round in 0..64 {
                    // A thread without breakpoints runs in between.
                    cpu.state.debug_regs = [0; 6];
                    start(&mut cpu);
                    assert_eq!(cpu.run(0, 20).unwrap(), RunOutcome::Budget);
                    start(&mut cpu);
                    watch(&mut cpu, 0x20100);
                    let stop = RunOutcome::Trap {
                        pc: 0x10100,
                        vector: 1,
                    };
                    assert_eq!(cpu.run(0, 20).unwrap(), stop, "{code:x?} {round}");
                }
            }
        }
    }

    // spec: A64-MEM-15
    #[test]
    fn trapped_pages_survive_mapping_changes() {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(0x10000, 0x1000, 5).unwrap();
        cpu.map(0x20000, 0x1000, 3).unwrap();
        cpu.write(0x10000, &[0x8b, 0x06, 0xeb, 0xfc]).unwrap();
        cpu.state.regs[6] = 0x20000;
        let hit = |cpu: &mut Executor| {
            cpu.state.eip = 0x10000;
            watch(cpu, 0x20000);
            matches!(cpu.run(0, 100).unwrap(), RunOutcome::Trap { vector: 1, .. })
        };
        assert!(hit(&mut cpu));
        cpu.protect(0x20000, 0x1000, 1).unwrap();
        assert!(hit(&mut cpu));
        cpu.unmap(0x20000, 0x1000).unwrap();
        assert!(!hit(&mut cpu), "an access that faults does not trap");
        cpu.map(0x20000, 0x1000, 3).unwrap();
        assert!(hit(&mut cpu));
        assert!(hit(&mut cpu));
        cpu.state.debug_regs = [0; 6];
        assert_eq!(cpu.run(0, 100).unwrap(), RunOutcome::Budget);
        assert_eq!(cpu.memory.perms[0x20], 3);
    }
}
