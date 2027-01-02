//! Translated execution on AArch64 hosts.
//!
//! Tier-1 units come from `translate::jit`. A dispatch does not leave translated code: the
//! `dispatch` stub calls `dispatch`, which finds or translates the target
//! unit and, for a static target, patches the link point into a direct
//! branch, so hot paths chain without even that call. Each unit's safepoint
//! checks the countdown, which `run` sets from the fuel and `SLICE`, so a
//! chain returns within its budget. A link is undone when its target is
//! dropped. Dynamic targets go through the indirect table, which the helper
//! fills, and returns through the shadow stack; both are emptied whenever a
//! unit is dropped, so they only ever lead to live units.
//!
//! Faults (A64-MEM-5, A64-MEM-9): every host instruction that may fault has a side-table
//! site naming its guest instruction. The signal handler only checks that the
//! PC is such a site, records it and v8-v23, and resumes
//! at the fault stub. The owner publishes the site's dirty SIMD prefix before
//! interpreting the instruction. Because a
//! translated instruction commits nothing before its last possible fault
//! (A64-FLAG-3), the owner then rebuilds the flags from the site's carry and
//! PF/AF recipe and interprets that one instruction from the exact prior
//! state: the interpreter either completes it (a soft page) or reports the
//! precise guest fault.
//!
//! Soft pages (A64-MEM-6): an instruction whose unchecked sites fault
//! `CHECK_AFTER` times is checked from then on. The unit that faulted goes,
//! and its next translation checks each access of the instruction against
//! the page class table derived from `Memory::native_permissions`. Both tables belong to Memory; native execution keeps
//! pointers, without retaining Arc snapshots that would force whole-table copies.
//! Mapping changes and code discovery refresh changed pages before reentry.
//!
//! Code invalidation: the store registers the front end's dependencies with
//! `watch_code`, which write-protects them in the window, so any store to
//! them reaches the interpreter or Rust and marks the page dirty. Dirty
//! pages drop their units before the next dispatch.
//!
//! The execution plane spans `run` and `store`. The `plan` arbiter records
//! decisions, and the store publishes links. The Tier-1 translator and `compile` produce
//! typed artifacts. `offload` alone consumes worker jobs.
//! See A64-OPT-11, A64-OPT-12, A64-OPT-13 and A64-OPT-14.

use crate::translate::lower::stubs;
use rustc_hash::FxHashMap;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

use adv_cpu_core::CpuState;
use adv_cpu_core::backend::OfferGate;
use adv_cpu_core::memory::accessible;
use adv_cpu_core::memory::{Memory, READ, WRITE};
use adv_cpu_core::trap::{Bridge, call_host, call_trap};

use crate::runtime::{self, Enter, Exit, Runtime, SavedShadow, ShadowStack, alias_base};
use crate::translate::front::{self, Unit, trace::Redirect};
use crate::translate::jit::Features;
use crate::translate::lower::Stubs;
use crate::translate::lower::resident::ResidentCold;
use crate::translate::opt;

use diagnostics::{FpDiagnostics, RegionSpeculation};
use store::{EMPTY, FaultCapture, Faults, InterpreterCause, on_fault};

pub(crate) mod compile;
mod diagnostics;
mod offload;
mod plan;
mod reload;
mod run;
mod store;
#[cfg(test)]
mod testing;

/// Offer gates for runs whose handler publishes none: no offer is possible,
/// or Rust decides every arrival.
static CLEAR_GATE: OfferGate = OfferGate {
    stale: AtomicU32::new(0),
    split_over: AtomicU32::new(0),
    split_deadline: AtomicU64::new(u64::MAX),
};
static STALE_GATE: OfferGate = OfferGate {
    stale: AtomicU32::new(1),
    split_over: AtomicU32::new(0),
    split_deadline: AtomicU64::new(u64::MAX),
};

use crate::policy::tier1::{CHAIN_LEN, FALLBACK_CACHE_LEN, INITIAL_CACHE_LEN, MAX_CACHE_LEN};

/// Most guest instructions one `run` completes, so the owner still sees
/// deadlines and interrupts while linked units loop.
pub(crate) const SLICE: u64 = runtime::COMPUTATION_SLICE as u64;
pub(crate) use crate::policy::tier1::PROMOTION;

/// Doubling copies fill the 1 MiB table with a few memcpys; an element-wise
/// fill dominates executor creation in unoptimized test builds.
fn empty_table() -> Box<[[u64; 2]]> {
    let mut table = Vec::with_capacity(runtime::TABLE_LEN);
    table.push(EMPTY);
    while table.len() < runtime::TABLE_LEN {
        table.extend_from_within(..table.len().min(runtime::TABLE_LEN - table.len()));
    }
    table.into_boxed_slice()
}

#[cfg(test)]
pub(crate) use crate::policy::tier1::CHECK_AFTER;

/// Page class table entries: every guest page.
const CLASSES: usize = 1 << 20;

/// Which guest accesses check their page first (A64-MEM-7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Checks {
    /// Those of instructions that faulted `CHECK_AFTER` times.
    Adaptive,
    /// All of them, for tests.
    All,
    /// All of them, every one through the owner, for tests.
    Slow,
}

/// Host features from the OS (with `ADV_HOST_FEATURES` override applied).
fn features() -> Features {
    let host = adv_cpu_core::HostFeatures::get();
    Features {
        flagm: host.contains(adv_cpu_core::HostFeatures::FLAGM),
        flagm2: host.contains(adv_cpu_core::HostFeatures::FLAGM2),
        frintts: host.contains(adv_cpu_core::HostFeatures::FRINTTS),
        afp: host.contains(adv_cpu_core::HostFeatures::AFP),
        rpres: host.contains(adv_cpu_core::HostFeatures::RPRES),
    }
}

/// One trip through translated code.
/// How runs ended and what the cache went through, for reports.
#[derive(Clone, Debug, Default)]
pub(crate) struct Diagnostics {
    pub first_visits: u64,
    pub untracked: u64,
    pub first_declined: u64,
    pub first_quick_decodes: u64,
    pub first_full_decodes: u64,
    pub empty: u64,
    pub interprets: u64,
    pub faults: u64,
    pub dispatches: u64,
    pub dropped_units: u64,
    pub clears: u64,
    /// Entries promoted to loop traces.
    pub promotions: u64,
    /// Empty units translated, by `Fetcher::failure`.
    pub empty_units: [u64; 4],
    /// Checked accesses `access` performed and refused.
    pub accesses: u64,
    pub refused: u64,
    /// Faults at checked sites, refusals included.
    pub checked_faults: u64,
    /// Host calls that left translated code because guest state or mappings changed.
    pub helper_exits: u64,
    /// Clean host calls that left translated code only due to a deadline or pending work.
    pub helper_preemptions: u64,
    /// Calls translated code made to begin or end probe attempts (A64-CTL-16).
    pub probe_calls: u64,
    /// Generated exits by raw reason when the JIT map is enabled.
    pub exit_counts: std::collections::BTreeMap<u16, u64>,
    pub x87_value_completions: u64,
    pub x87_value_dispatches: u64,
    /// Proofs whose head loop splits, and how its blocks ran.
    pub split_proofs: u64,
    pub split: offload::SplitCounts,
    /// Detached optimized forms entered by the ordinary owner run loop.
    #[cfg_attr(not(test), expect(dead_code, reason = "reported by Debug"))]
    pub optimized_runs: u64,
    /// Admitted resident entries when the JIT map is enabled.
    pub resident_entries: u64,
    /// Settled heads with a detached proof and a declined resident form.
    pub proof_without_resident: u64,
    #[cfg_attr(not(test), expect(dead_code, reason = "reported by Debug"))]
    pub alone_evaluations: u64,
    /// Training events delivered after a site has stopped sampling links.
    pub rust_decisions_on_decided_sites: u64,
    /// Resident form exits that went through Rust (A64-OPT-9).
    pub resident_cold_exits: u64,
    pub resident_cold_exits_by_reason: std::collections::BTreeMap<ResidentCold, u64>,
    pub resident_cuts_by_reason: std::collections::BTreeMap<ResidentCold, u64>,
    pub resident_refusals_by_reason: std::collections::BTreeMap<ResidentCold, u64>,
    pub resident_demotions_by_reason: std::collections::BTreeMap<ResidentCold, u64>,
    pub resident_page_crossings: u64,
    /// `Block(0)` numerical domain guard misses reported to the owner (never `Validation`).
    pub resident_domain_guard_misses: u64,
    /// Numerical domain guards refused after cumulative profitability failed.
    pub resident_domain_guard_refusals: u64,
    pub plan_events: std::collections::BTreeMap<&'static str, u64>,
    pub sensor_decisions: std::collections::BTreeMap<&'static str, u64>,
    /// Fills of the whole indirect table, which also reset the shadow stack.
    pub global_invalidations: u64,
    /// Floating-point protocol, speculation, versioning, spill, and fast-path counters.
    pub fp: FpDiagnostics,
}

pub(crate) struct Run {
    pub exit: Exit,
    /// Guest instructions completed.
    pub retired: u32,
    /// New code bytes emitted from entry through exit processing.
    pub translated: usize,
}

/// What `dispatch` works on during one `run`.
struct Owner {
    native: *mut Native,
    memory: *mut Memory,
    /// The run's trap `Bridge`, or null when traps go to the owner.
    bridge: *mut std::ffi::c_void,
    error: Option<String>,
    internal_discovered: Vec<BackEdgeSample>,
}

struct BackEdgeSample {
    generation: u64,
    source: u32,
    unit: usize,
    at: CpuState,
}

/// Overwrites the vector registers a C callee may change, so that a stub
/// which keeps a live one unsaved fails its test on every host. What a
/// callback itself uses depends on the compiler and the C library.
#[cfg(all(test, target_arch = "aarch64"))]
fn scrub_vectors() {
    macro_rules! scrub {
        ($($v:tt)*) => {
            // SAFETY: only writes registers declared as clobbered.
            unsafe {
                std::arch::asm!(
                    $(concat!("movi ", $v, ".16b, #0xa5"),)*
                    $(out($v) _,)*
                    options(nomem, nostack, preserves_flags)
                );
            }
        };
    }
    scrub!("v0" "v1" "v2" "v3" "v4" "v5" "v6" "v7" "v16" "v17" "v18" "v19" "v20" "v21" "v22" "v23"
           "v24" "v25" "v26" "v27" "v28" "v29" "v30" "v31");
}

unsafe extern "C" fn plan_observation(
    runtime: *mut Runtime,
    eip: u32,
    point: usize,
    kind: u16,
) -> u32 {
    #[cfg(all(test, target_arch = "aarch64"))]
    scrub_vectors();
    // SAFETY: the threshold stub publishes the head's state and keeps the
    // live Tier-1 registers on its stack while the owner records the sample.
    let (owner, cpu) = unsafe { (&mut *((*runtime).owner as *mut Owner), &*(*runtime).cpu) };
    let native = unsafe { &mut *owner.native };
    if kind == runtime::CHECK_OFFER {
        native.count_plan_event("offer_check");
        native.plans.job(eip).unwrap().defer_offer();
        // SAFETY: the sampled offer runs on this memory's execution owner.
        let memory = unsafe { &*owner.memory };
        return u32::from(native.job_offer_due(eip, cpu, memory));
    }
    if kind == runtime::RESIDENT_VERSION_MISS {
        native.count_plan_event("resident_version_miss");
        native.diagnostics.fp.fp_version_misses += 1;
        let mut at = cpu.clone();
        at.eip = eip;
        native.retry_resident(&at);
        return 0;
    }
    if kind == runtime::RESIDENT_LINK_SAMPLE {
        native.count_plan_event("resident_link_sample");
        native.sample_resident_link(cpu, eip, point);
        return 0;
    }
    native.count_plan_event("internal_discovery");
    let mut at = cpu.clone();
    let edge = native.code.internal_edges[&eip]
        .iter()
        .find(|edge| edge.point == point)
        .unwrap();
    at.eip = eip;
    owner.internal_discovered.push(BackEdgeSample {
        generation: native.code.generation,
        source: edge.source,
        unit: edge.unit,
        at,
    });
    native.stop_counting(eip);
    0
}

/// Performs the checked access. Refusal records the fault site and returns
/// its publication continuation and register capture. Code stores replay
/// at the owner so the write can invalidate affected units.
unsafe extern "C" fn access(
    runtime: *mut Runtime,
    address: u32,
    site: usize,
    value: u32,
    kind: u32,
) -> runtime::AccessResult {
    // SAFETY: as in `dispatch`.
    let owner = unsafe { &mut *((*runtime).owner as *mut Owner) };
    let (native, memory) = unsafe { (&mut *owner.native, &mut *owner.memory) };
    native.diagnostics.accesses += 1;
    if let Some(paths) = &mut native.code.slow_paths
        && let Some(site) = native.code.faults.site(site)
    {
        *paths.accesses.entry(site.eip).or_default() += 1;
    }
    let width = (kind & 31) as usize;
    // SAFETY: the runtime is live; the cold path shares this transfer field.
    let vector = unsafe { &mut (*runtime).value_frame.operand };
    let done = if memory.traps(address, width) {
        None
    } else if kind & runtime::ACCESS_STORE != 0 {
        let scalar = value.to_le_bytes();
        let bytes = if width > 4 {
            &vector[..width]
        } else {
            &scalar[..width]
        };
        (accessible(memory, address, width as u8, WRITE)
            && !memory.stores_code(address, width)
            && memory.write(address, bytes).is_ok())
        .then_some(0)
    } else if width > 4 {
        (accessible(memory, address, width as u8, READ)
            && memory.read_into(address, &mut vector[..width]).is_ok())
        .then_some(0)
    } else {
        let mut bytes = [0; 4];
        (accessible(memory, address, width as u8, READ)
            && memory.read_into(address, &mut bytes[..width]).is_ok())
        .then(|| {
            let shift = 32 - 8 * width as u32;
            let value = u32::from_le_bytes(bytes) << shift;
            if kind & runtime::ACCESS_SIGNED != 0 {
                ((value as i32) >> shift) as u32
            } else {
                value >> shift
            }
        })
    };
    match done {
        Some(value) => runtime::AccessResult {
            value: u64::from(value),
            recovery: std::ptr::null_mut(),
        },
        None => {
            native.diagnostics.refused += 1;
            let faults = &native.code.faults;
            faults.capture.pc.set(site);
            faults.capture.second_lane.set(false);
            let resume = faults.site(site).map_or(0, |site| site.resume);
            runtime::AccessResult {
                value: if resume != 0 {
                    site.wrapping_add_signed(resume as isize) as u64
                } else {
                    0
                },
                recovery: faults.capture.registers.as_ptr(),
            }
        }
    }
}

/// Evaluates the prepared operation on only the supplied values.
unsafe extern "C" fn value(runtime: *mut Runtime, index: u32) -> u32 {
    // SAFETY: the generated call belongs to the current owner run.
    let runtime = unsafe { &mut *runtime };
    let owner = unsafe { &mut *(runtime.owner as *mut Owner) };
    let native = unsafe { &mut *owner.native };
    native.note_value_call(index);
    let helper = native.code.helper(index);
    let operation = helper.value.as_ref().expect("a prepared value instruction");
    let x87 = operation.x87_operands();
    if let Some(x87) = &x87
        && !x87.restore_fx
    {
        // SAFETY: generated code publishes the x87 sub-state before calling,
        // leaving the pairs of x87 runs and MMX writes pending.
        let cpu = unsafe { &mut *runtime.cpu };
        cpu.commit_mmx();
        runtime.value_frame.x87.clone_from(&cpu.x87);
    }
    match operation.evaluate(&mut runtime.value_frame) {
        adv_cpu_core::floating::ValueOutcome::Complete => {
            if let Some(x87) = x87 {
                if native.code.slow_paths.is_some() {
                    native.diagnostics.x87_value_completions += 1;
                }
                // SAFETY: the run owns the CPU through its value call.
                let cpu = unsafe { &mut *runtime.cpu };
                // The result replaces pairs and MMX writes the call left pending.
                cpu.replace_x87(&runtime.value_frame.x87);
                if x87.restore_fx {
                    cpu.xmm = runtime.value_frame.xmm;
                    cpu.mxcsr = runtime.value_frame.mxcsr;
                }
            }
            0
        }
        adv_cpu_core::floating::ValueOutcome::Exception(vector) => u32::from(vector),
        adv_cpu_core::floating::ValueOutcome::Unsupported => runtime::VALUE_UNSUPPORTED,
        adv_cpu_core::floating::ValueOutcome::Store { .. } => runtime::VALUE_STORE_READY,
    }
}

/// Access stub for a LOCK read-modify-write in shared storage.
unsafe extern "C" fn locked_access(
    runtime: *mut Runtime,
    index: u32,
    nzcv: u32,
    parity: u32,
    adjust: u32,
    direction: u32,
) -> u32 {
    // SAFETY: the call is made by the current owner against its live frame.
    let runtime = unsafe { &mut *runtime };
    let owner = unsafe { &mut *(runtime.owner as *mut Owner) };
    let native = unsafe { &mut *owner.native };
    native.note_value_call(index);
    let operation = native
        .code
        .helper(index)
        .locked_value
        .expect("prepared locked operation");
    let frame = &mut runtime.value_frame;
    // SAFETY: as below.
    if unsafe { &*owner.memory }.traps(frame.address, operation.width()) {
        return 1;
    }
    frame.eflags = (nzcv >> 24 & 0xc0)
        | (!nzcv >> 29 & 1)
        | (nzcv >> 17 & 0x800)
        | (u32::from((parity as u8).count_ones().is_multiple_of(2)) << 2)
        | (adjust & 0x10)
        | (direction << 10);
    u32::from(
        operation
            .update(
                unsafe { &mut *owner.memory },
                frame.address,
                &mut frame.regs,
                &mut frame.eflags,
            )
            .is_err(),
    )
}

impl Native {
    fn note_value_call(&mut self, index: u32) {
        let pc = self.code.helper(index).pc;
        #[cfg(test)]
        {
            *self.code.value_counts.entry(pc).or_default() += 1;
        }
        if let Some(paths) = &mut self.code.slow_paths {
            *paths.values.entry(pc).or_default() += 1;
        }
    }
}

/// Transfer the staged value operand independently of semantic evaluation.
unsafe extern "C" fn value_access(runtime: *mut Runtime, width: u32, phase: u32) -> u32 {
    // SAFETY: the emitted calls run on the memory's owner using its live frame.
    let runtime = unsafe { &mut *runtime };
    let owner = unsafe { &mut *(runtime.owner as *mut Owner) };
    let memory = unsafe { &mut *owner.memory };
    let at = runtime.value_frame.address;
    let bytes = &mut runtime.value_frame.operand[..width as usize];
    // Phase 2 completes a store phase 1 admitted.
    if phase != 2 && memory.traps(at, bytes.len()) {
        return runtime::VALUE_ACCESS_REFUSED;
    }
    let ready = match phase {
        0 => {
            adv_cpu_core::floating::check_access(memory, 0, at, bytes.len(), false).is_ok()
                && memory.read_into(at, bytes).is_ok()
        }
        1 => {
            adv_cpu_core::floating::check_access(memory, 0, at, bytes.len(), true).is_ok()
                && !memory.stores_code(at, bytes.len())
        }
        3 => !memory.stores_code(at, bytes.len()) && memory.write(at, bytes).is_ok(),
        _ => {
            if memory.write(at, bytes).is_err() {
                return runtime::VALUE_ACCESS_REFUSED;
            }
            // SAFETY: the write completed before the staged x87 result commits.
            let cpu = unsafe { &mut *runtime.cpu };
            cpu.x87.clone_from(&runtime.value_frame.x87);
            cpu.refresh_mmx();
            let native = unsafe { &mut *owner.native };
            if native.code.slow_paths.is_some() {
                native.diagnostics.x87_value_completions += 1;
            }
            true
        }
    };
    if ready {
        0
    } else {
        runtime::VALUE_ACCESS_REFUSED
    }
}

/// Called by the `call` stub: EIP in bits 0-31, thunk in 32-47, INT length
/// in 48-51, and bit 63 for an unrecognized INT (A64-CTL-12); bit 62 marks
/// a probe site instead (A64-CTL-16).
unsafe extern "C" fn call(runtime: *mut Runtime, site: u64, _countdown: u64) -> u64 {
    const LEAVE: u32 = Exit::Dispatch.raw() + 1;
    // SAFETY: as in `dispatch`.
    let owner = unsafe { &mut *((*runtime).owner as *mut Owner) };
    let (native, memory) = unsafe { (&mut *owner.native, &mut *owner.memory) };
    let cpu = unsafe { &mut *(*runtime).cpu };
    // Host calls and probes read and write extended x87 registers.
    cpu.commit_pairs();
    let pc = site as u32;
    if site >> 62 & 1 != 0 {
        native.diagnostics.probe_calls += 1;
        probe(native, memory, cpu, pc, (site >> 60 & 3) as u8);
        return 0;
    }
    let len = (site >> 48 & 15) as u8;
    if owner.bridge.is_null() {
        cpu.eip = pc;
        return u64::from(Exit::Event(runtime::Event::Software { vector: 0x2e, len }).raw() + 1);
    }
    if native.pending_work() {
        cpu.eip = pc;
        return (-1i64 as u64) << 32 | u64::from(LEAVE);
    }
    // SAFETY: as in `dispatch`.
    let bridge = unsafe { &mut *owner.bridge.cast::<Bridge<'_>>() };
    // The INT has committed its next PC, before anything its handler does.
    if native.probed(pc) {
        use runtime::{PROBE_BEGIN, PROBE_END};
        probe(native, memory, cpu, pc, PROBE_BEGIN | PROBE_END);
    }
    let next = pc.wrapping_add(u32::from(len));
    cpu.eip = next;
    let before = (memory.epoch, memory.dirty_pages.len());
    let thunk = (site >> 32 & 0xffff) as u32;
    match host(native, memory, bridge, cpu, before, next, |b, c| {
        if site >> 63 != 0 {
            call_trap(b, c, 0x2e)
        } else {
            call_host(b, c, thunk)
        }
    }) {
        HostOutcome::Continue => 0,
        HostOutcome::Exit => {
            native.diagnostics.helper_exits += 1;
            if let Some(paths) = &mut native.code.slow_paths {
                *paths.helper_exits.entry(pc).or_default() += 1;
            }
            u64::from(LEAVE)
        }
        HostOutcome::Preempted => {
            native.diagnostics.helper_preemptions += 1;
            u64::from(LEAVE)
        }
    }
}

/// Begins and ends attempts at a probed instruction for translated code,
/// which has stored the guest in `cpu`: its hit is published at the
/// instruction's commit, before anything it causes.
fn probe(native: &mut Native, memory: &Memory, cpu: &mut CpuState, pc: u32, what: u8) {
    if native.probe_state.is_null() {
        return;
    }
    // SAFETY: the executor points these at its probes and sink for the
    // run, and nothing else uses them while translated code runs.
    let (probes, sink) = unsafe { (&mut *native.probe_state, (*native.probe_sink).as_ref()) };
    if what & runtime::PROBE_BEGIN != 0 {
        let eip = std::mem::replace(&mut cpu.eip, pc);
        probes.begin(cpu, memory, sink);
        cpu.eip = eip;
    }
    if what & runtime::PROBE_END != 0 && probes.attempting(pc) {
        probes.end(adv_cpu_core::probe::Attempt::Committed, cpu, memory, sink);
    }
}

enum HostOutcome {
    Continue,
    Exit,
    Preempted,
}

/// Makes a host call from translated code with `call`, the guest in `cpu`.
/// `Continue` resumes at `next`: the call returned there and changed no code
/// or mapping, and no deadline, interrupt or stop is due. `Preempted` means
/// only a deadline or pending work prevented continuation; `Exit` means the
/// call itself changed guest state, mappings or status.
fn host(
    native: &mut Native,
    memory: &mut Memory,
    bridge: &mut Bridge<'_>,
    cpu: &mut CpuState,
    (epoch, dirty): (u64, usize),
    next: u32,
    call: impl FnOnce(&mut Bridge<'_>, &mut CpuState) -> u32,
) -> HostOutcome {
    // Generated accesses are paused. Let host mapping changes update the
    // raw permissions in place instead of copying the whole table.
    let status = call(bridge, cpu);
    if status != 0
        && let Some(word) = &native.interrupt
    {
        word.fetch_or(
            adv_sync::pending::WORK,
            std::sync::atomic::Ordering::Release,
        );
    }
    if status != 0 || memory.epoch != epoch || memory.dirty_pages.len() != dirty || cpu.eip != next
    {
        HostOutcome::Exit
    } else if native.pending_work() || native.past() {
        HostOutcome::Preempted
    } else {
        if !memory.is_attached()
            && let Err(error) = memory.attach()
        {
            bridge.error = Some(error);
            return HostOutcome::Exit;
        }
        HostOutcome::Continue
    }
}

/// Read the owner's counter without synchronizing guest architectural state.
unsafe extern "C" fn timestamp(runtime: *mut Runtime) -> u64 {
    // SAFETY: generated code runs with this owner's live bridge.
    let owner = unsafe { &mut *((*runtime).owner as *mut Owner) };
    // SAFETY: Executor installs its live bridge before every native entry.
    let clock = unsafe { (*owner.native).clock };
    unsafe { &mut *clock.cast::<Bridge<'_>>() }.read_timestamp()
}

/// The virtual counter, which reads in a few nanoseconds where
/// `Instant::now` takes tens.
fn ticks() -> u64 {
    let value: u64;
    // SAFETY: EL0 may read the virtual counter on every supported OS.
    unsafe { std::arch::asm!("mrs {}, cntvct_el0", out(reg) value, options(nomem, nostack)) };
    value
}

/// `at` as a virtual counter value.
pub(crate) fn deadline(at: std::time::Instant) -> u64 {
    let frequency: u64;
    // SAFETY: as in `ticks`.
    unsafe { std::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack)) };
    let left = at.saturating_duration_since(std::time::Instant::now());
    let left = left.as_nanos() * u128::from(frequency) / 1_000_000_000;
    ticks().saturating_add(u64::try_from(left).unwrap_or(u64::MAX))
}

pub(crate) struct Native {
    code: store::CodeStore<compile::ResidentRecovery>,
    /// Saved return addresses are usable only while this token is current.
    shadow_generation: Arc<()>,
    /// Reused when a guest context starts with no return predictions.
    shadow_spare: Option<Arc<ShadowStack>>,
    decodes: front::Decodes,
    scratch_decodes: front::Decodes,
    tier1_scratch: Option<Arc<Unit>>,
    plans: plan::Arbiter,
    pub(crate) images: std::rc::Rc<std::cell::RefCell<Vec<(u32, u32)>>>,
    bridge: *mut std::ffi::c_void,
    pub(crate) interrupt: Option<Arc<std::sync::atomic::AtomicU32>>,
    pub(crate) pending_mask: u32,
    /// Whether entries run once before they are translated.
    pub(crate) first_visits: bool,
    pub(crate) checks: Checks,
    /// Faults at unchecked sites so far.
    pub(crate) unchecked_faults: u64,
    /// The run's wall deadline as a virtual counter value.
    pub(crate) deadline: Option<u64>,
    resident_checkpoint: Option<u32>,
    /// Diagnostic counts of how runs end; see `Diagnostics`.
    pub(crate) diagnostics: Diagnostics,
    /// Per-region speculation failure and replay counts, keyed by region head EIP.
    pub(crate) region_speculation: std::collections::BTreeMap<u32, RegionSpeculation>,
    pub(crate) retired_forms: Option<[u64; 5]>,
    /// The memory epoch last classified, and the all-slow test table.
    classified_epoch: Option<u64>,
    classes: Option<Arc<Vec<u8>>>,
    #[cfg(test)]
    classifications: u64,
    #[cfg(test)]
    front_units: u64,
    /// Stop addresses seen so far; units end before all of them.
    stops: Vec<u32>,
    /// Probed addresses, sorted, and where their attempts begin
    /// (EXEC-PROBE-1): units end before each, and the unit at one holds
    /// only it.
    probes: Vec<(u32, adv_cpu_core::probe::Begin)>,
    /// The executor's probes and sink while it runs translated code.
    pub(crate) probe_state: *mut adv_cpu_core::probe::Probes,
    pub(crate) probe_sink: *const Option<adv_cpu_core::probe::Sink>,
    /// Budget exits an entry needs before it is promoted; zero translates
    /// every entry with loop traces.
    pub(crate) promotion: u8,
    pub(crate) count_resident_entries: bool,
    /// The frame's pace when the owner last reached a loop whose blocks
    /// split (A64-TR-9).
    pub(crate) pace: std::cell::Cell<Option<adv_cpu_core::backend::Pace>>,
    offload: offload::Offload,
    worker_jobs: FxHashMap<u32, offload::WorkerJob<Arc<Unit>>>,
    scoped_jobs: offload::ScopedJobs<Arc<Unit>>,
    pub(crate) scoped_offer: Option<runtime::ScopedOffer>,
    /// Where `opt_exit` saves an inline form's spill cells.
    inline_saved: Vec<u128>,
    /// Builds optimized forms, which `install_optimized` adopts.
    compiler: compile::Compiler,
    pub(crate) features: Features,
    runtime: Box<Runtime>,
    /// Set after a full-cache clear when the lease was blocked from growing in
    /// place; the next top-level `run` entry tries to relocate safely.
    want_relocate: bool,
    /// Lightweight working-set heat sampler for compacting hot 32-bit Tier-1
    /// units into `ArenaKind::Hot` (<= 1 MiB = <= 64 × 16 KiB iTLB pages).
    hot_sample_ticks: u32,
    hot_samples: [(u32, u8); 64],
    compacted_bytes: usize,
    compacted_eips: rustc_hash::FxHashSet<u32>,
    compact_stalled_used: Option<usize>,
    /// Live timestamp bridge, including runs without a trap handler.
    pub(crate) clock: *mut std::ffi::c_void,
}

impl Native {
    pub(crate) fn value_histogram(&self) -> FxHashMap<u32, u64> {
        self.code
            .slow_paths
            .as_ref()
            .map_or_else(FxHashMap::default, |paths| {
                paths
                    .values
                    .iter()
                    .map(|(&eip, &count)| (eip, count))
                    .collect()
            })
    }

    pub(crate) fn note_interpretation(
        &mut self,
        eip: u32,
        event: runtime::Event,
        invalid_encoding: bool,
    ) {
        use runtime::Event;
        let Some(paths) = &mut self.code.slow_paths else {
            return;
        };
        let cause = match event {
            Event::Replay => InterpreterCause::HostFault,
            Event::CheckedAccess => InterpreterCause::OperandFault,
            Event::DebugFlags => InterpreterCause::DebugFlags,
            Event::PendingX87 => InterpreterCause::Trap(16),
            Event::System => InterpreterCause::System,
            Event::Fetch if invalid_encoding => InterpreterCause::InvalidEncoding,
            Event::Fetch => InterpreterCause::Fetch,
            _ => unreachable!("completed event"),
        };
        *paths.interpreter.entry((eip, cause)).or_default() += 1;
    }

    #[cfg(test)]
    pub(crate) fn value_calls_at(&self, pc: u32) -> u64 {
        self.code.value_counts.get(&pc).copied().unwrap_or_default()
    }

    /// Whether the first form at `head` keeps accesses off its frame for a
    /// slice, and whether it keeps stores off what loads read each time.
    #[cfg(test)]
    pub(crate) fn slice_guards(&self, head: u32) -> [bool; 2] {
        let guards = &self.code.resident(head).unwrap().versions[0].domain_guards;
        crate::translate::opt::front::slice_guards(head).map(|id| guards.contains(&id))
    }

    #[cfg(test)]
    pub(crate) fn span_counts(
        &self,
        head: u32,
    ) -> [u64; crate::translate::lower::resident::COUNTERS] {
        let mut counts = self.code.version_stats.as_ref().unwrap()[&head]
            .spans
            .each_ref()
            .map(Cell::get);
        if let Some(row) = self.row_ledger(head) {
            counts[21] = row.failures[0];
            counts[22] = row.failures[1..].iter().sum();
        }
        counts
    }

    fn row_ledger(&self, eip: u32) -> Option<plan::RowLedger> {
        let site = self.code.resident(eip)?;
        let feedback = site.row_feedback.as_ref()?;
        let head = self.plans.resident(eip)?;
        if head.declined() {
            return Some(head.row);
        }
        let mut row = plan::RowLedger::default();
        for (index, version) in site.versions.iter().enumerate() {
            if let Some(price) = version.row_price {
                let measured =
                    plan::RowLedger::priced(price, version.row_counts(), version.row_failures());
                row.add(head.row_version(index, measured));
            }
        }
        row.router(
            site.row_router_words,
            feedback.failures.each_ref().map(Cell::get),
        );
        Some(row)
    }

    pub(crate) fn policy_diagnostics(&self) -> Option<String> {
        use std::fmt::Write as _;
        self.code.version_stats.as_ref()?;
        let mut heads: Vec<_> = self.plans.residents().collect();
        heads.sort_unstable_by_key(|&(eip, _)| eip);
        let mut report = String::new();
        for (eip, head) in heads {
            let Some(row) = self.row_ledger(eip) else {
                continue;
            };
            let state = if head.declined() {
                "declined"
            } else {
                "resident"
            };
            let _ = write!(
                report,
                " {eip:#010x} {state} saved={} wasted={} budget={} row_entries={} rows={} row_failures={}",
                row.total.saved,
                row.total.wasted,
                crate::policy::proved::ROW_PROBE_WORDS,
                row.entries,
                row.rows,
                row.failures.iter().sum::<u64>(),
            );
        }
        Some(report)
    }

    pub(crate) fn version_diagnostics(&self) -> Option<String> {
        use std::fmt::Write as _;
        let stats = self.code.version_stats.as_ref()?;
        let mut entries: Vec<_> = stats.iter().collect();
        entries.sort_unstable_by_key(|(eip, _)| **eip);
        let mut output = String::new();
        for (&eip, stats) in entries {
            let mut counts = stats.spans.each_ref().map(Cell::get);
            if let Some(row) = self.row_ledger(eip) {
                let reasons = row.failures;
                counts[21] = reasons[0];
                counts[22] = reasons[1..].iter().sum();
                let _ = write!(
                    output,
                    " row failures {eip:#010x} [target {}, range {}, alias {}, parameter {}, count {}, span {}]",
                    reasons[0], reasons[1], reasons[2], reasons[3], reasons[4], reasons[5]
                );
            }
            let (jobs, offers, splits) = (0..plan::VERSIONS as u8)
                .filter_map(|version| self.scoped_jobs.get(&(eip, version)))
                .fold((0, 0u64, 0), |(jobs, offers, splits), job| {
                    (
                        jobs + 1,
                        offers + job.policy.scope_offers.get(),
                        splits + job.policy.scope_splits.get(),
                    )
                });
            if jobs != 0 {
                let declines = offers.saturating_sub(splits);
                let _ = write!(
                    output,
                    " row splits {eip:#010x} [offers {offers}, declines {declines}, splits {splits}]"
                );
            }
            if counts[23] != 0 {
                let _ = write!(
                    output,
                    " row arrivals {eip:#010x} [total {}, short {}]",
                    counts[23], counts[24]
                );
            }
            if counts.iter().any(|&n| n != 0) {
                let _ = write!(
                    output,
                    " span {eip:#010x}=[entries {}, mmx misses {}, range misses {}, batches {}, ordered classes {:?}, row entries {}, target misses {}, row misses {}]",
                    counts[0],
                    counts[1],
                    counts[2],
                    counts[3],
                    &counts[4..20],
                    counts[20],
                    counts[21],
                    counts[22]
                );
            }
            let versions = self.code.tier1_chain(eip).map_or_else(
                || usize::from(self.code.tier1(eip).is_some()),
                |chain| chain.versions.len(),
            );
            let arrivals = std::array::from_fn::<_, { CHAIN_LEN }, _>(|n| stats.arrivals[n].get());
            let _ = write!(
                output,
                " {eip:#010x}=[builds {}, misses {}, joins {}, versions {versions}, arrivals {arrivals:?}, resident next {}, resident tier1 {}]",
                stats.built,
                stats.misses,
                stats.joins,
                stats.resident_misses[0].get(),
                stats.resident_misses[1].get()
            );
        }
        for (&reason, &count) in &self.diagnostics.exit_counts {
            let exit = Exit::from_raw(u32::from(reason)).expect("recorded exit");
            let _ = write!(output, " exit {exit:?}={count}");
        }
        if let Some(paths) = &self.code.slow_paths {
            for (name, sites) in [
                ("access", &paths.accesses),
                ("checked_fault", &paths.checked_faults),
                ("helper_exit", &paths.helper_exits),
                ("resident_cold_exit", &paths.resident_cold_exits),
            ] {
                for (&eip, &count) in sites {
                    let _ = write!(output, " {name} {eip:#010x}={count}");
                }
            }
            for (&(eip, cause), &count) in &paths.interpreter {
                let _ = write!(output, " interpreter {eip:#010x} {cause:?}={count}");
            }
            for (&eip, &count) in &paths.values {
                let _ = write!(output, " value {eip:#010x}={count}");
            }
        }
        for (&eip, spec) in &self.region_speculation {
            let _ = write!(
                output,
                " region_speculation {eip:#010x}=[failures {}, replays {}, replayed_instructions {}, validation_failures {}]",
                spec.failures, spec.replays, spec.replayed_instructions, spec.validation_failures
            );
        }
        Some(output)
    }
}

unsafe extern "C" fn resident_access(
    runtime: *mut Runtime,
    address: u32,
    site: usize,
    value: u32,
    kind: u32,
) -> u64 {
    if kind & runtime::ACCESS_STORE != 0 {
        // SAFETY: the owner and memory are live as in `access`.
        let owner = unsafe { &*((*runtime).owner as *const Owner) };
        let memory = unsafe { &*owner.memory };
        let last = address.wrapping_add((kind & 31) - 1);
        if [address, last]
            .into_iter()
            .any(|at| memory.file_page_copy_on_write(at).is_some() && memory.shared_range(at, 1))
        {
            return 1 << 32;
        }
    }
    // SAFETY: same owner and arguments as the Tier-1 stub.
    let result = unsafe { access(runtime, address, site, value, kind) };
    if result.recovery.is_null() {
        result.value
    } else {
        1 << 32
    }
}

fn build_stubs(afp: bool) -> (stubs::Stubs, usize) {
    let mut stubs = stubs::stubs_for(afp);
    let access_entry = stubs.code.len() * 4;
    stubs.code.extend(opt::back::access_stub_for(
        resident_access as *const () as u64,
        afp,
    ));
    (stubs, access_entry)
}

fn record_stubs(base: usize, stubs: &stubs::Stubs, access_entry: usize) {
    crate::jit_map::record_stubs(
        base,
        base + 4 * stubs.code.len(),
        &[
            (stubs.enter, "enter"),
            (stubs.opt_enter, "opt_enter"),
            (stubs.exit, "exit"),
            (stubs.resident_exit, "resident_exit"),
            (stubs.fault, "fault"),
            (stubs.dispatch, "dispatch"),
            (stubs.lookup, "lookup"),
            (stubs.lookup_slow, "lookup_slow"),
            (stubs.ret_miss, "ret_miss"),
            (stubs.shadow_reset, "shadow_reset"),
            (stubs.access, "access"),
            (access_entry, "resident_access"),
            (stubs.call, "call"),
            (stubs.x87.pair_to_extended, "x87_pair_to_extended"),
            (stubs.x87.pair_from_extended, "x87_pair_from_extended"),
            (stubs.x87.fetch, "x87_fetch"),
            (stubs.x87.match_slot, "x87_match_slot"),
            (stubs.x87.publish[0][0], "x87_publish"),
            (stubs.x87.free, "x87_free"),
            (stubs.x87.tags, "x87_tags"),
            (stubs.x87.materialize_mmx, "materialize_mmx"),
            (stubs.x87.value_call, "x87_value_call"),
        ],
    );
}

impl Native {
    /// `window` is the host address of guest address 0 in the guest's
    /// `GuestWindow`, which must outlive this.
    pub fn new(window: usize) -> Result<Self, String> {
        Self::with_lease(window, INITIAL_CACHE_LEN, FALLBACK_CACHE_LEN)
    }

    fn with_lease(window: usize, initial: usize, fallback: usize) -> Result<Self, String> {
        adv_cpu_core::fault_recovery::install_translated(on_fault)?;
        let features = features();
        let (stubs, access_entry) = build_stubs(features.afp);
        let (cache, base) = store::place_stubs(initial, MAX_CACHE_LEN, fallback, &stubs.code)?;
        record_stubs(base, &stubs, access_entry);
        // SAFETY: `enter` and `opt_enter` follow the C calling convention with
        // the signature of `Enter`; see the entry emitters in `translate::lower::stubs`.
        let enter = Enter(base + stubs.enter);
        let opt_enter = Enter(base + stubs.opt_enter);
        let mut table = empty_table();
        let shadow = Arc::new(ShadowStack::new()?);
        let mut runtime = Box::new(Runtime::new(std::ptr::null_mut(), window as u64));
        runtime.table = table.as_mut_ptr() as u64;
        runtime.resident_access = (base + access_entry) as u64;
        runtime.resident_checkpoint_exit = base + stubs.exit;
        runtime.plan_observation = plan_observation as *const () as u64;
        runtime.helper = run::dispatch as *const () as u64;
        runtime.lookup_miss = run::lookup_miss as *const () as u64;
        runtime.access = access as *const () as u64;
        runtime.value = value as *const () as u64;
        runtime.value_access = value_access as *const () as u64;
        runtime.locked_access = locked_access as *const () as u64;
        runtime.call = call as *const () as u64;
        runtime.timestamp = timestamp as *const () as u64;
        runtime.shadow_top = shadow.top();
        runtime.shadow = shadow.top();
        let mut native = Self {
            decodes: front::Decodes::default(),
            scratch_decodes: front::Decodes::default(),
            tier1_scratch: None,
            code: store::CodeStore {
                resident_exit: base + stubs.resident_exit,
                rows: FxHashMap::default(),
                table_sources: FxHashMap::default(),
                stub_len: cache.used(),
                faults: Faults {
                    start: base,
                    end: Cell::new(cache.next()),
                    sites: Vec::new(),
                    extra_sites: Vec::new(),
                    stub: base + stubs.fault,
                    capture: FaultCapture::default(),
                    guard: shadow.guard(),
                    reset: base + stubs.shadow_reset,
                    resume: &raw mut runtime.resume,
                },
                cache,
                enter,
                opt_enter,
                stubs: Stubs {
                    exit: base + stubs.exit,
                    dispatch: base + stubs.dispatch,
                    lookup: base + stubs.lookup,
                    lookup_slow: base + stubs.lookup_slow,
                    ret_miss: base + stubs.ret_miss,
                    access: base + stubs.access,
                    call: base + stubs.call,
                    fault: base + stubs.fault,
                    opt_exit: base + stubs.opt_exit,
                    x87: Some(stubs.x87.at(base)),
                },
                tier1: FxHashMap::default(),
                tier1_chains: FxHashMap::default(),
                reload: Default::default(),
                chains: FxHashMap::default(),
                version_stats: crate::jit_map::enabled().then(FxHashMap::default),
                slow_paths: crate::jit_map::enabled().then(store::SlowPaths::default),
                #[cfg(test)]
                value_counts: FxHashMap::default(),
                pages: FxHashMap::default(),
                pages_by_unit: FxHashMap::default(),
                links: Default::default(),
                points: Vec::new(),
                back_points: FxHashMap::default(),
                direct_points: FxHashMap::default(),
                point_facts: FxHashMap::default(),
                internal_edges: FxHashMap::default(),
                tier1_words: FxHashMap::default(),
                uses_permissions: false,
                defer_sync: false,
                chunks: Vec::new(),
                current: 0,
                generation: 0,
                table,
                shadow,
            },
            shadow_generation: Arc::new(()),
            shadow_spare: None,
            plans: plan::Arbiter::new(
                std::env::var_os("ADV_A64_BASELINE").is_some_and(|value| value == "1"),
            ),
            images: Default::default(),
            bridge: std::ptr::null_mut(),
            interrupt: None,
            pending_mask: u32::MAX,
            first_visits: true,
            checks: Checks::Adaptive,
            unchecked_faults: 0,
            deadline: None,
            resident_checkpoint: None,
            diagnostics: Diagnostics::default(),
            region_speculation: std::collections::BTreeMap::new(),
            classified_epoch: None,
            #[cfg(test)]
            classifications: 0,
            #[cfg(test)]
            front_units: 0,
            classes: None,
            retired_forms: None,
            stops: Vec::new(),
            probes: Vec::new(),
            probe_state: std::ptr::null_mut(),
            probe_sink: std::ptr::null(),
            promotion: PROMOTION,
            count_resident_entries: crate::jit_map::enabled(),
            pace: std::cell::Cell::new(None),
            offload: offload::Offload::default(),
            worker_jobs: FxHashMap::default(),
            scoped_jobs: FxHashMap::default(),
            scoped_offer: None,
            inline_saved: Vec::new(),
            compiler: compile::Compiler::new(),
            features,
            runtime,
            want_relocate: false,
            hot_sample_ticks: 0,
            hot_samples: [(0, 0); 64],
            compacted_bytes: 0,
            compacted_eips: rustc_hash::FxHashSet::default(),
            compact_stalled_used: None,
            clock: std::ptr::null_mut(),
        };
        native.code.select_chunk(0);
        Ok(native)
    }

    /// Relocates a pool-backed cache to a strictly larger contiguous range at a
    /// safe top-level `run` boundary (no active translated frames, no installed
    /// fault handler, and no running offload workers).
    pub(super) fn relocate_cache(&mut self) {
        self.want_relocate = false;
        // Computation sessions borrow the store and drain their workers on
        // return. Join pending compiler work before retiring any placement.
        self.install_optimized(true);
        let target = self.code.cache.len().saturating_mul(2);
        let Some(base) = self.code.cache.relocate(target) else {
            self.reclaim_chunk();
            return;
        };
        let (stubs, access_entry) = build_stubs(
            adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP),
        );
        let placed = self
            .code
            .cache
            .append(&stubs.code)
            .expect("stubs fit relocated cache");
        debug_assert_eq!(placed, base);
        self.code.stub_len = self.code.cache.used();
        self.clear_state();
        self.code.enter = Enter(base + stubs.enter);
        self.code.opt_enter = Enter(base + stubs.opt_enter);
        self.code.resident_exit = base + stubs.resident_exit;
        self.code.faults.start = base;
        self.code.faults.end.set(self.code.cache.next());
        self.code.faults.stub = base + stubs.fault;
        self.code.faults.reset = base + stubs.shadow_reset;
        self.code.stubs = Stubs {
            exit: base + stubs.exit,
            dispatch: base + stubs.dispatch,
            lookup: base + stubs.lookup,
            lookup_slow: base + stubs.lookup_slow,
            ret_miss: base + stubs.ret_miss,
            access: base + stubs.access,
            call: base + stubs.call,
            fault: base + stubs.fault,
            opt_exit: base + stubs.opt_exit,
            x87: Some(stubs.x87.at(base)),
        };
        self.runtime.resident_access = (base + access_entry) as u64;
        self.runtime.resident_checkpoint_exit = base + stubs.exit;
        record_stubs(base, &stubs, access_entry);
        self.code.cache.sync();
    }

    /// No translated frame, recovery or borrowed worker session remains.
    fn reclaim_chunk(&mut self) {
        let index = self.code.cache.reclaim_index(self.code.chunks.len());
        let owners = std::mem::take(&mut self.code.chunks[index].owners);
        let _w = crate::cache::write_batch();
        for eip in owners {
            self.diagnostics.dropped_units += u64::from(self.drop_unit(eip));
        }
        self.plans.reset_samples();
        for eip in self
            .plans
            .residents()
            .map(|(eip, _)| eip)
            .collect::<Vec<_>>()
        {
            self.plans.resident_mut(eip).unwrap().link_samples.clear();
        }
        self.forget_dynamic();
        self.code.retire_chunk(index);
        self.compacted_bytes = 0;
        self.compacted_eips.clear();
        self.compact_stalled_used = None;
        self.hot_samples = [(0, 0); 64];
        self.code.sync();
    }

    pub(crate) fn count_forms(&mut self, enabled: bool) {
        self.retired_forms = enabled.then_some([0; 5]);
        if enabled {
            crate::jit_map::enable_memory();
        }
    }

    pub(crate) fn worker_retired(&self) -> u64 {
        self.offload.worker_retired
    }

    pub(crate) fn whole_worker_jobs(&self) -> u64 {
        self.offload.whole_worker_jobs
    }

    pub(crate) fn set_body_services(&mut self, services: adv_cpu_core::body::Services) {
        self.runtime.body.services = services;
    }

    pub(crate) fn use_tier1_only(&mut self) {
        self.plans.baseline_only = true;
    }

    pub(crate) fn tier1_only(&self) -> bool {
        self.plans.baseline_only
    }

    pub(crate) fn set_spin_yield(&mut self, enabled: bool) {
        self.runtime.spin_yield = u32::from(enabled);
    }

    pub(crate) fn translation_decodes(&self) -> front::DecodeCounts {
        let cached = self.decodes.counts;
        let scratch = self.scratch_decodes.counts;
        front::DecodeCounts {
            quick: cached.quick + scratch.quick,
            full: cached.full + scratch.full,
            code_reads: cached.code_reads + scratch.code_reads,
        }
    }

    pub(super) fn is_stop(&self, eip: u32) -> bool {
        // Linked edges must visit the execution owner before guest readers.
        self.stops.contains(&eip)
            || self
                .probes
                .binary_search_by_key(&eip, |&(pc, _)| pc)
                .is_ok_and(|i| self.probes[i].1 == adv_cpu_core::probe::Begin::Owner)
    }

    /// Whether the instruction at `eip` is probed.
    pub(super) fn probed(&self, eip: u32) -> bool {
        self.probes
            .binary_search_by_key(&eip, |&(pc, _)| pc)
            .is_ok()
    }

    /// Probe `probes` from now on, dropping the units decoded from the
    /// pages of every address that gains, loses or changes a probe.
    pub(crate) fn set_probes(&mut self, mut probes: Vec<(u32, adv_cpu_core::probe::Begin)>) {
        probes.sort_unstable_by_key(|&(pc, _)| pc);
        probes.dedup_by_key(|&mut (pc, _)| pc);
        let old = std::mem::replace(&mut self.probes, probes);
        let gone = |from: &[_], site| !from.contains(site);
        let changed: Vec<u32> = (old.iter().filter(|site| gone(&self.probes, site)))
            .chain(self.probes.iter().filter(|site| gone(&old, site)))
            .map(|&(pc, _)| pc)
            .collect();
        if changed.is_empty() {
            return;
        }
        self.code.reload.clear();
        let _w = crate::cache::write_batch();
        let mut dropped = false;
        for pc in changed {
            let page = pc & !0xfff;
            for (eip, _) in self.code.pages.remove(&page).unwrap_or_default() {
                dropped |= self.drop_unit(eip);
            }
        }
        if dropped {
            self.forget_shadow();
        }
    }

    fn pending_work(&self) -> bool {
        self.interrupt.as_ref().is_some_and(|word| {
            word.load(std::sync::atomic::Ordering::Acquire) & self.pending_mask != 0
        })
    }

    /// Whether the run's deadline has passed.
    pub(crate) fn past(&self) -> bool {
        self.deadline.is_some_and(|at| ticks() >= at)
    }

    #[cfg(test)]
    pub(crate) fn switch_counts(&self) -> (usize, usize) {
        (
            self.code.rows.values().map(Vec::len).sum(),
            self.code
                .rows
                .values()
                .flatten()
                .filter(|&&(_, point, stub)| {
                    let value = u64::from(self.code.cache.word(point))
                        | (u64::from(self.code.cache.word(point + 4)) << 32);
                    value != stub as u64
                })
                .count(),
        )
    }

    #[cfg(test)]
    pub(crate) fn discard_switch_target(&mut self, eip: u32) {
        assert!(self.drop_unit(eip));
        self.forget_shadow();
    }

    #[cfg(test)]
    pub(crate) fn channel_batches(&self) -> u64 {
        self.runtime.channel_batches
    }

    #[cfg(test)]
    pub(crate) fn native_batches(&self) -> u64 {
        self.runtime.native_batches
    }

    #[cfg(test)]
    pub(crate) fn vector_regions(&self) -> u64 {
        self.runtime.vector_regions
    }

    pub(crate) fn flush_fp_runtime(&mut self) {
        let counters = self.runtime.fp.take();
        self.diagnostics.fp.absorb_runtime(counters);
    }

    pub(crate) fn assert_fp_boundary_clean(&self) {
        debug_assert_eq!(
            self.runtime.fpsr_owner,
            crate::runtime::FPSR_CLEAN,
            "boundary must observe clean FPSR ownership (A64F-FP-5)"
        );
        debug_assert_eq!(
            self.runtime.active_fpcr, self.runtime.host_fpcr,
            "boundary must run under restored host FPCR (A64F-FP-5)"
        );
    }

    pub(crate) fn record_region_speculation(&mut self, head: u32, speculation: RegionSpeculation) {
        self.diagnostics.fp.record_speculation(speculation);
        self.region_speculation
            .entry(head)
            .or_default()
            .merge(speculation);
    }

    pub(crate) fn record_opt_spills(
        &mut self,
        spills: usize,
        vector_spills: usize,
        spill_cells: usize,
    ) {
        self.diagnostics.fp.fp_opt_spills += spills as u64;
        self.diagnostics.fp.fp_opt_vector_spills += vector_spills as u64;
        self.diagnostics.fp.fp_opt_spill_cells += spill_cells as u64;
    }

    #[cfg(test)]
    pub(crate) fn region_speculation(&self, head: u32) -> RegionSpeculation {
        self.region_speculation
            .get(&head)
            .copied()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn vector_strips(&self) -> u64 {
        self.diagnostics.fp.fp_vector_strips + self.runtime.fp.vector_strips
    }

    #[cfg(test)]
    pub(crate) fn unit_address(&self, eip: u32) -> Option<usize> {
        self.code.tier1(eip).map(|entry| entry.unit)
    }

    /// Guest instructions whose accesses check their page.
    pub(crate) fn checked_count(&self) -> usize {
        self.plans.checked_count()
    }

    fn front_unit(
        &mut self,
        memory: &mut Memory,
        eip: u32,
        loops: bool,
        summarize: bool,
        observed: Option<&[u32; 8]>,
    ) -> Arc<Unit> {
        #[cfg(test)]
        {
            self.front_units += 1;
        }
        let transient = self.plans.baseline_only || accessible(memory, eip, 1, WRITE);
        let decodes = if transient {
            &mut self.scratch_decodes
        } else {
            &mut self.decodes
        };
        let handler = if self.bridge.is_null() {
            None
        } else {
            // SAFETY: preparation stays within this owner's bridge call.
            unsafe { &*self.bridge.cast::<Bridge<'_>>() }
                .handler
                .as_ref()
        };
        let mut storage = if summarize {
            Arc::default()
        } else {
            self.tier1_scratch.take().unwrap_or_default()
        };
        let unit = Arc::get_mut(&mut storage).unwrap();
        unit.images.clone_from(&self.images.borrow());
        let existing = &|pc| !loops && !summarize && self.code.tier1(pc).is_some();
        unit.build_cached(
            memory,
            eip,
            crate::translate::front::trace::Boundaries {
                stops: &self.stops,
                probes: &self.probes,
            },
            &|pc, word| handler.and_then(|handler| handler.host_thunk(pc, word)),
            &|pc| {
                let handler = handler?;
                let (target, original) = handler.redirect(pc)?;
                Some(Redirect {
                    target,
                    original,
                    checks: handler.redirect_checks(pc),
                    body: handler.direct_body(pc),
                })
            },
            existing,
            (loops, observed),
            decodes,
        );
        self.code.watch_pages(memory, eip, unit.code(), decodes);
        unit.prepare_regions(memory, &|pc, code| {
            handler.map_or_else(Vec::new, |handler| handler.native_region(pc, code))
        });
        if summarize {
            unit.capture_summaries(decodes);
        }
        if transient {
            decodes.recycle();
        }
        storage
    }

    fn classify(&mut self, memory: &mut Memory) {
        if self.classified_epoch == Some(memory.epoch) {
            return;
        }
        #[cfg(test)]
        {
            self.classifications += 1;
        }
        self.runtime.alias = alias_base(memory);
        self.runtime.alias_classes =
            (memory.perms.as_ptr() as usize).wrapping_sub((memory.base >> 12) as usize) as u64;
        self.runtime.code_lines = (memory.code_lines() as usize)
            .wrapping_sub((memory.base >> 12) as usize * size_of::<u64>())
            as u64;
        memory.fast.body_table((memory.base >> 12) as usize);
        // Drop this temporary Arc before a helper can modify the tables.
        drop(memory.native_permissions());
        self.runtime.classes = if self.checks == Checks::Slow {
            self.classes
                .get_or_insert_with(|| Arc::new(vec![0; CLASSES]))
                .as_ptr()
        } else {
            memory.fast.native_table((memory.base >> 12) as usize)
        } as u64;
        self.runtime.body = adv_cpu_core::body::BodyContext {
            window: self.runtime.window as *mut u8,
            alias: self.runtime.alias as *mut u8,
            classes: if self.checks == Checks::Slow {
                self.runtime.classes as *const u8
            } else {
                memory.fast.body_table((memory.base >> 12) as usize)
            },
            services: self.runtime.body.services,
            memory: self.runtime.body.memory,
        };
        self.classified_epoch = Some(memory.epoch);
    }
}

#[cfg(test)]
mod tests {
    use adv_cpu_core::memory::Memory;
    use adv_cpu_core::virtual_memory::GuestWindow;

    use super::store::{Linked, recover};
    use super::*;
    use crate::encode::Size::{W, X};
    use crate::encode::{Reg, b, ldr, ldr_reg, ldur, movk, movz, sub_imm};
    use crate::translate::{self, Carry, Operand, Recipe, Sense, Site};

    const X19: Reg = Reg::new(19);
    const X23: Reg = Reg::new(23);
    const X27: Reg = Reg::new(27);
    const STOP: u32 = 0xffff_0000;

    /// Guest memory over the whole window and its translator.
    fn native() -> (Memory, Native) {
        native_at_host_size(adv_cpu_core::virtual_memory::host_page_size().unwrap())
    }

    fn native_at_host_size(host_size: usize) -> (Memory, Native) {
        let memory = Memory::window_at_host_size(0, GuestWindow::guest_span(), host_size).unwrap();
        let mut native = Native::new(memory.window_base().unwrap()).unwrap();
        native.observe_stop(STOP);
        (memory, native)
    }

    /// A unit at `eip` that loads EAX with `load` (a site of `eip`) and then
    /// dispatches to `eip + 3`.
    fn install(native: &mut Native, eip: u32, load: u32) {
        let at = native.code.cache.next();
        let next = eip + 3;
        // Nothing is prepaid: the exit charges the countdown.
        let site = Site {
            eip,
            refund: 0,
            sense: Sense::Subtraction,
            carry: Carry::Host,
            nz: None,
            overflow: crate::translate::lower::flags::Overflow::Host,
            recipe: Recipe::Canonical,
            simd_dirty: 0,
            resume: 0,
            opt_record: None,
            checked: false,
            pair_second: None,
        };
        let words = [
            load,
            sub_imm(X, Reg::new(9), Reg::new(9), 1, false),
            movz(W, Reg::new(0), Exit::Dispatch.word(), 0),
            movz(W, Reg::new(1), next as u16, 0),
            movk(W, Reg::new(1), (next >> 16) as u16, 16),
            b((native.code.stubs.exit as i64 - (at + 20) as i64) as i32),
        ];
        let unit = native
            .code
            .install_unit(eip, &words, &[(0, site)], 1, &[], Default::default())
            .unwrap();
        native.code.set_tier1(eip, unit, false, None);
    }

    // spec: A64A-PLACE-2 A64A-ROLE-5
    #[test]
    fn proved_link_enters_past_the_guards() {
        use super::store::{Tier1Chain, Version};
        use crate::facts::Key;

        let (_, mut native) = native();
        let point = native.code.cache.append(&[b(4)]).unwrap();
        let eip = 0x1010;
        let key = Key::x87(0x027f, false);
        let version = native
            .code
            .install_unit(
                eip,
                &[b(4), b(4), b(4)],
                &[],
                1,
                &[],
                crate::translate::lower::VersionLayout {
                    body: 4,
                    miss: Some(8),
                },
            )
            .unwrap();
        native.code.set_tier1(
            eip,
            version,
            false,
            Some(Tier1Chain {
                unit: Arc::default(),
                mask: key.mask(),
                helpers: 0,
                versions: vec![Version {
                    key,
                    entry: version,
                }],
            }),
        );
        native.code.point_facts.insert(point, key);
        native.patch(point, eip, version.unit);
        assert_eq!(
            native.code.cache.word(point),
            store::branch(point, version.body)
        );
        assert!(native.code.invalidate_unit(eip));
        assert!(native.code.tier1(eip).is_none());
        assert!(native.code.tier1_chain(eip).is_none());
        assert_eq!(native.code.cache.word(point), b(4));
    }

    // spec: A64A-PLACE-2
    #[test]
    fn empty_fact_key_emits_the_original_integer_unit() {
        use crate::facts::Key;

        let (mut memory, native, stop) = resident_loop(&[0x31, 0xc0, 0x40]);
        let mut work = compile::Workspace::default();
        let at = native.code.cache.next();
        compile::translate(
            &mut work,
            &mut memory,
            HEAD,
            &[stop],
            &|_| false,
            0,
            Features::default(),
            at,
            native.code.stubs,
            &|_, _| None,
            &|_| None,
            &|_, _| Vec::new(),
            0x027f,
            false,
        );
        let original = work.words().to_vec();
        assert_eq!(work.unit.fact_mask(), 0);
        translate::jit::lower_tier1(
            &mut work.code,
            &work.unit,
            HEAD,
            &|_| false,
            0,
            Features::default(),
            at,
            native.code.stubs,
            work.resident_links,
            Key::default(),
            0,
        );
        assert_eq!(work.words(), original);
        assert_eq!(work.code.version.body, 0);
        assert_eq!(work.code.version.miss, None);
    }

    fn cpu(eip: u32, esp: u32, ecx: u32) -> CpuState {
        let mut cpu = CpuState {
            eip,
            eflags: 0x202,
            ..CpuState::default()
        };
        cpu.regs[0] = 0x5a5a_5a5a;
        cpu.regs[1] = ecx;
        cpu.regs[4] = esp;
        cpu
    }

    const OUTSIDE: u32 = 0x1_0000;
    const HEAD: u32 = 0x1_4000;
    const DATA: u32 = 0x2_0000;
    const OUTPUT: u32 = 0x3_0000;
    // mov [edi],eax; add edi,4; dec ecx; jne HEAD; int3
    const STORE_LOOP: &[u8] = &[0x89, 0x07, 0x83, 0xc7, 4, 0x49, 0x75, 0xf8, 0xcc];

    fn load_code(memory: &mut Memory, code: &[u8], extra: u8) {
        memory.map(HEAD, 4096, READ | WRITE).unwrap();
        memory.write(HEAD, code).unwrap();
        memory
            .protect(HEAD, 4096, READ | adv_cpu_core::EXEC | extra)
            .unwrap();
    }

    // spec: A64-CTL-10 A64-OPT-8
    #[test]
    fn reload_rediscovers_a_loop_with_a_separate_backedge_unit() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.count_resident_entries = true;
        // More than one Tier-1 trace. The final unit jumps back to HEAD.
        let mut body = vec![0x40; 120]; // inc eax
        body.extend_from_slice(&[0x49, 0x75, (-123i8) as u8]); // dec ecx; jnz HEAD
        let stop = HEAD + body.len() as u32;
        native.observe_stop(stop);
        for iteration in 1..=6 {
            load_code(&mut memory, &body, 0);
            let mut state = cpu(HEAD, 0, 200);
            let entries = native.diagnostics.resident_entries;
            for _ in 0..32 {
                if state.eip == stop {
                    break;
                }
                enter(&mut native, &mut memory, stop, &mut state);
            }
            assert_eq!(state.eip, stop, "load {iteration}");
            assert_eq!(state.regs[0], 0x5a5a_5a5a + 120 * 200);
            assert!(
                native.diagnostics.resident_entries > entries,
                "load {iteration}"
            );
            memory.unmap(HEAD, 4096).unwrap();
            native.invalidate(&mut memory);
        }
    }

    // spec: A64-CTL-10 A64A-ROLE-2
    #[test]
    fn reload_preserves_hot_placements_and_replaces_cold_ones() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        const CAP: u32 = store::reload::LIMIT as u32;
        const COUNT: u32 = CAP + CAP / 2;
        let stop = HEAD + 0x4000;
        native.observe_stop(stop);
        let mut code = Vec::new();
        for i in 0..COUNT {
            code.push(0xb8); // mov eax, i
            code.extend_from_slice(&i.to_le_bytes());
            code.push(0xe9); // jmp stop
            code.extend_from_slice(&(stop - HEAD - 10 * (i + 1)).to_le_bytes());
        }
        // Retire a quarter of the address range and keep enough pressure
        // for a full CLOCK sweep, independent of page invalidation order.
        for iteration in 1..=8 {
            memory.map(HEAD, 0x4000, READ | WRITE).unwrap();
            memory.write(HEAD, &code).unwrap();
            memory
                .protect(HEAD, 0x4000, READ | adv_cpu_core::EXEC)
                .unwrap();
            let before = native.front_units;
            let range = if iteration <= 4 {
                0..CAP + 76
            } else {
                CAP / 4..COUNT
            };
            for i in range {
                let mut state = cpu(HEAD + 10 * i, 0, 0);
                enter(&mut native, &mut memory, stop, &mut state);
                assert_eq!(state.regs[0], i);
            }
            let rebuilt = native.front_units - before;
            match iteration {
                3 | 4 => assert_eq!(rebuilt, 76),
                5..=7 => assert!(rebuilt <= CAP as u64 / 2),
                8 => assert_eq!(rebuilt, CAP as u64 / 4),
                _ => {}
            }
            memory.unmap(HEAD, 0x4000).unwrap();
            native.invalidate(&mut memory);
        }
    }

    // spec: A64-CTL-10 A64A-ROLE-2
    #[test]
    fn reload_requires_matching_read_only_bytes_and_checked_sites() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        let stop = HEAD + 5;
        native.observe_stop(stop);
        let mut addresses = Vec::new();
        for (index, value) in [1, 1, 1, 2, 2, 2].into_iter().enumerate() {
            if index == 2 {
                native.plans.mark_checked(OUTSIDE);
            } else if index == 4 {
                native.plans.mark_checked(HEAD);
            }
            let extra = if index == 5 { WRITE } else { 0 };
            load_code(&mut memory, &[0xb8, value, 0, 0, 0], extra);
            let mut state = cpu(HEAD, 0, 0);
            assert_eq!(enter(&mut native, &mut memory, stop, &mut state).retired, 1);
            assert_eq!(state.regs[0], u32::from(value));
            addresses.push(native.unit_address(HEAD).unwrap());
            assert_eq!(native.code.pages_by_unit[&HEAD], [HEAD]);
            memory.unmap(HEAD, 4096).unwrap();
            native.invalidate(&mut memory);
            assert!(native.unit_address(HEAD).is_none());
        }
        assert_ne!(addresses[0], addresses[1]);
        assert_eq!(addresses[1], addresses[2]);
        assert_ne!(addresses[2], addresses[3]);
        assert_ne!(addresses[3], addresses[4]);
        assert_ne!(addresses[4], addresses[5]);
    }

    // spec: A64-CTL-10 A64A-ROLE-5
    #[test]
    fn detached_source_does_not_keep_a_link_to_a_replaced_target() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        let stop = DATA + 5;
        native.observe_stop(stop);
        let mut jump = [0xe9, 0, 0, 0, 0];
        jump[1..].copy_from_slice(&(DATA - HEAD - 5).to_le_bytes());
        let mut addresses = Vec::new();
        for value in [1, 2, 3, 4] {
            memory.map(DATA, 4096, READ | WRITE).unwrap();
            memory.write(DATA, &[0xb8, value, 0, 0, 0]).unwrap();
            memory
                .protect(DATA, 4096, READ | adv_cpu_core::EXEC)
                .unwrap();
            enter(&mut native, &mut memory, stop, &mut cpu(DATA, 0, 0));
            load_code(&mut memory, &jump, 0);
            let mut state = cpu(HEAD, 0, 0);
            enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!(state.regs[0], u32::from(value));
            addresses.push(native.unit_address(HEAD).unwrap());
            memory.unmap(HEAD, 4096).unwrap();
            native.invalidate(&mut memory);
            memory.unmap(DATA, 4096).unwrap();
            native.invalidate(&mut memory);
        }
        assert_eq!(addresses[1], addresses[2]);
        assert_eq!(addresses[2], addresses[3]);
    }

    // spec: A64-CTL-10 A64-CTL-1
    #[test]
    fn reload_respects_new_stops_and_cache_clears() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.observe_stop(HEAD + 2);
        for i in 0..6 {
            if i == 2 {
                native.clear();
            }
            let stop = if i == 5 { HEAD + 1 } else { HEAD + 2 };
            native.observe_stop(stop);
            load_code(&mut memory, &[0x40, 0x40], 0);
            let mut state = cpu(HEAD, 0, 0);
            let before = native.front_units;
            enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!(state.eip, stop);
            assert_eq!(state.regs[0], 0x5a5a_5a5a + (stop - HEAD));
            assert_eq!(before == native.front_units, i == 4);
            memory.unmap(HEAD, 4096).unwrap();
            native.invalidate(&mut memory);
        }
    }

    // spec: A64-CTL-10 A64A-ROLE-2
    #[test]
    fn reload_keeps_the_floating_point_guard_and_version_miss() {
        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.observe_stop(HEAD + 4);
        for (index, mxcsr) in [0x1fa0, 0x1fa0, 0x5fa0, 0x1fa0].into_iter().enumerate() {
            load_code(&mut memory, &[0xf3, 0x0f, 0x58, 0xc1], 0); // addss xmm0, xmm1
            let mut state = cpu(HEAD, 0, 0);
            state.mxcsr = mxcsr;
            state.xmm[0] = u128::from(1.0f32.to_bits()).to_le_bytes();
            state.xmm[1] = u128::from(1e-8f32.to_bits()).to_le_bytes();
            let before = native.front_units;
            enter(&mut native, &mut memory, HEAD + 4, &mut state);
            assert_eq!(before == native.front_units, index == 2);
            assert_eq!(
                u128::from_le_bytes(state.xmm[0]) as u32,
                1.0f32.to_bits() + u32::from(index == 2)
            );
            memory.unmap(HEAD, 4096).unwrap();
            native.invalidate(&mut memory);
        }
    }

    // spec: A64A-ROLE-2 A64A-PLACE-4
    #[test]
    fn writable_unkeyed_units_release_front_end_storage_after_placement() {
        let (mut memory, mut native) = native();
        let stop = HEAD + 5;
        native.observe_stop(stop);
        native.first_visits = false;
        memory
            .map(HEAD, 4096, READ | WRITE | adv_cpu_core::EXEC)
            .unwrap();
        let mut storage = None;
        for value in [1, 2] {
            memory.write(HEAD, &[0xb8, value, 0, 0, 0]).unwrap(); // mov eax, value
            let mut state = cpu(HEAD, 0, 0);
            assert_eq!(enter(&mut native, &mut memory, stop, &mut state).retired, 1);
            assert_eq!(state.eip, stop);
            assert_eq!(state.regs[0], u32::from(value));
            assert!(native.scratch_decodes.is_empty());
            assert!(native.code.tier1_chain(HEAD).is_none());
            assert!(!native.code.tier1_words.contains_key(&HEAD));
            let reused = Arc::as_ptr(native.tier1_scratch.as_ref().unwrap());
            assert_eq!(*storage.get_or_insert(reused), reused);
            assert_eq!(native.code.pages_by_unit[&HEAD], [HEAD]);
        }
        assert_eq!(native.diagnostics.dropped_units, 1);
        native.clear();
        assert!(!native.code.pages_by_unit.contains_key(&HEAD));
        assert!(!native.code.pages.contains_key(&HEAD));
    }

    // spec: A64A-FALL-3
    #[test]
    fn fact_transfer_at_an_unkeyed_entry_reuses_the_tier1_body() {
        use crate::facts::{self, Key};

        let (mut memory, mut native, _) = resident_loop(STORE_LOOP);
        native.code.version_stats = Some(FxHashMap::default());
        let ordinary = native.translate(&mut memory, HEAD, Key::default()).unwrap();
        assert_eq!(ordinary.unit, ordinary.body);
        let observed = Key::read(&resident_cpu(HEAD, 1), facts::ALL);
        assert_eq!(
            native.miss_version(&mut memory, HEAD, observed).unwrap(),
            ordinary.body,
        );
        assert!(native.code.version_stats.as_ref().unwrap().is_empty());
    }

    // spec: A64A-ROLE-2, A64A-PLACE-4
    #[test]
    fn tier1_and_resident_rebuilds_reuse_the_site_unit() {
        let (mut memory, mut native, _) = resident_loop(STORE_LOOP);
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        let first = native.translation_decodes();
        native.plans.mark_checked(HEAD);
        native.replace_unit(&mut memory, HEAD, crate::facts::Key::default());
        assert_eq!(native.translation_decodes(), first);

        native.discover(&mut memory, HEAD, HEAD, resident_cpu(HEAD, 20));
        native.install_optimized(true);
        let discovered = native.translation_decodes();
        assert_eq!(
            discovered, first,
            "resident discovery shares the cold prefix"
        );
        assert!(!native.code.resident(HEAD).unwrap().versions.is_empty());
        native.rebuild_resident_versions(HEAD);
        native.install_optimized(true);
        assert_eq!(native.translation_decodes(), discovered);

        native.clear();
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        assert_eq!(native.translation_decodes(), discovered);

        memory.protect(HEAD, 4096, READ | WRITE).unwrap();
        memory.write(HEAD, &[0x89, 0x17]).unwrap(); // mov [edi],edx
        memory
            .protect(HEAD, 4096, READ | adv_cpu_core::EXEC)
            .unwrap();
        native.invalidate(&mut memory);
        assert!(native.code.tier1(HEAD).is_none());
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        assert!(native.translation_decodes().quick > discovered.quick);
    }

    // spec: A64A-ROLE-2
    #[test]
    fn promotion_decodes_only_the_new_trace_suffix() {
        let mut body = vec![0x90; translate::MAX_INSTRUCTIONS];
        body.extend_from_slice(&[0x49, 0x75, (-(body.len() as i32 + 3)) as u8, 0xcc]);
        let (mut memory, mut native, _) = resident_loop(&body);
        native.promotion = 1;
        native.first_visits = true;
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        let cold = native.translation_decodes();
        assert_eq!(cold.quick, translate::MAX_INSTRUCTIONS as u64);
        native.sample(&mut memory, &resident_cpu(HEAD, 20));
        let hot = native.translation_decodes();
        assert_eq!(hot.quick - cold.quick, 2);
        assert_eq!(hot.full, cold.full);
        assert_eq!(hot.code_reads - cold.code_reads, 2);
    }

    fn resident_cpu(eip: u32, count: u32) -> CpuState {
        let mut state = cpu(eip, 0, count);
        state.regs[7] = OUTPUT;
        state
    }

    fn resident_loop(body: &[u8]) -> (Memory, Native, u32) {
        resident_loop_in(native(), body)
    }

    fn resident_loop_in(
        (mut memory, mut native): (Memory, Native),
        body: &[u8],
    ) -> (Memory, Native, u32) {
        use adv_cpu_core::memory::EXEC;

        memory.map(OUTSIDE, 0x8000, READ | WRITE).unwrap();
        memory.map(OUTPUT, 0x4000, READ | WRITE).unwrap();
        let mut jump = vec![0x31, 0xc0, 0x0f, 0x84]; // xor eax,eax; jz HEAD
        jump.extend_from_slice(&(HEAD - OUTSIDE - 8).to_le_bytes());
        memory.write(OUTSIDE, &jump).unwrap();
        let mut indirect = vec![0xb8];
        indirect.extend_from_slice(&HEAD.to_le_bytes());
        indirect.extend_from_slice(&[0xff, 0xe0]);
        memory.write(OUTSIDE + 16, &indirect).unwrap();
        memory.write(HEAD, body).unwrap();
        memory.protect(OUTSIDE, 0x8000, READ | EXEC).unwrap();
        let stop = HEAD + body.len() as u32 - 1;
        native.observe_stop(stop);
        native.first_visits = false;
        (memory, native, stop)
    }

    fn enter(native: &mut Native, memory: &mut Memory, stop: u32, cpu: &mut CpuState) -> Run {
        native
            .run(cpu, memory, stop, 4096, std::ptr::null_mut())
            .unwrap()
            .unwrap()
    }

    // spec: A64-CTL-8 A64-OPT-9
    #[test]
    fn interrupted_resident_head_resumes_through_its_entry() {
        use std::sync::atomic::Ordering::Relaxed;

        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        native.count_resident_entries = true;
        assert!(native.force_resident(&mut memory, HEAD));
        memory.map(OUTPUT + 0x4000, 0x10000, READ | WRITE).unwrap();
        let pending = Arc::new(AtomicU32::new(adv_sync::pending::DEADLINE));
        native.interrupt = Some(pending.clone());
        native.pending_mask = adv_sync::pending::DEADLINE;

        let count = 20_000;
        let mut state = resident_cpu(OUTSIDE, count);
        let mut execute = |native: &mut Native, state: &mut CpuState| {
            native
                .run(state, &mut memory, stop, 2 * SLICE, std::ptr::null_mut())
                .unwrap()
                .unwrap()
        };
        let first = execute(&mut native, &mut state);
        assert_eq!(state.eip, HEAD);
        assert_eq!(first.retired, 2 + (count - state.regs[1]) * 4);
        assert_eq!(native.diagnostics.resident_entries, 1);

        native.code.resident(HEAD).unwrap().sample.set(1);
        pending.store(0, Relaxed);
        let second = execute(&mut native, &mut state);
        assert_eq!(state.eip, stop);
        assert_eq!(first.retired + second.retired, 2 + count * 4);
        assert_eq!(native.diagnostics.resident_entries, 2);
        assert_eq!(native.code.resident(HEAD).unwrap().sample.get(), 1);
    }

    fn outside_link(native: &Native, head: u32) -> Linked {
        let links = native.code.links.of(head);
        *links.iter().find(|edge| !edge.back).unwrap()
    }

    // spec: A64-OPT-11 A64-OPT-12 A64-OPT-14
    #[test]
    fn worker_only_links_offer_again_after_backoff() {
        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        native.prepare_job(&mut memory, stop, &resident_cpu(HEAD, 20));
        native.set_computation_offer(true, None);
        let gate = native.code.offer(HEAD).unwrap().0;
        assert!(native.plans.resident(HEAD).unwrap().declined());
        native.plans.job(HEAD).unwrap().back_off(2);
        for _ in 0..2 {
            let mut state = resident_cpu(OUTSIDE, 1);
            let result = enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!((result.exit, state.eip), (Exit::Dispatch, stop));
        }
        let mut state = resident_cpu(OUTSIDE, 1);
        let result = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((result.exit, state.eip), (Exit::Computation, HEAD));
        assert_eq!(native.plans.job(HEAD).unwrap().reoffer.get(), plan::REOFFER);
        let link = outside_link(&native, HEAD);
        assert_eq!(native.code.cache.word(link.point), link.branch(gate));
        assert_eq!(native.diagnostics.optimized_runs, 0);
        assert_eq!(native.diagnostics.rust_decisions_on_decided_sites, 0);
    }

    // spec: A64-OPT-12 A64-OPT-13
    #[test]
    fn baseline_plans_preserve_tier1_results_and_counters() {
        let run = |baseline_only, count| {
            let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
            native.plans.baseline_only = baseline_only;
            native.count_resident_entries = true;
            let mut state = resident_cpu(OUTSIDE, count);
            let first = enter(&mut native, &mut memory, stop, &mut state);
            let mut retired = u64::from(first.retired);
            while state.eip != stop {
                retired += u64::from(enter(&mut native, &mut memory, stop, &mut state).retired);
            }
            let diag = &native.diagnostics;
            assert_eq!(diag.rust_decisions_on_decided_sites, 0);
            assert_eq!(diag.optimized_runs, 0);
            assert_eq!(diag.alone_evaluations, 0);
            if baseline_only {
                assert!(native.plans.resident(HEAD).is_none());
                assert_eq!(diag.resident_entries, 0);
            }
            let memory = memory
                .read_data(OUTPUT, (count * 4) as usize)
                .unwrap()
                .to_vec();
            (state, retired, memory, diag.tier1_counts())
        };
        let (state, retired, memory, counters) = run(false, 8);
        let baseline = run(true, 8);
        assert_eq!(
            (state, retired, memory),
            (baseline.0, baseline.1, baseline.2)
        );
        assert_eq!(counters, baseline.3);

        let enabled = run(false, plan::HOT + 1);
        let baseline = run(true, plan::HOT + 1);
        assert_eq!(
            (enabled.0, enabled.1, enabled.2),
            (baseline.0, baseline.1, baseline.2)
        );
    }

    // spec: A64-CTL-1, A64-OPT-9
    #[test]
    fn run_charges_a_new_cross_domain_veneer_on_direct_resident_dispatch() {
        let memory = Memory::window(0, GuestWindow::guest_span()).unwrap();
        let len = store::DOMAIN + store::CHUNK;
        let native = Native::with_lease(memory.window_base().unwrap(), len, len).unwrap();
        let (mut memory, mut native, stop) = resident_loop_in((memory, native), STORE_LOOP);
        // Leave the forward jump unresolved, then install only the resident
        // form in the next domain. The first dispatch patches its transition.
        native.first_visits = true;
        native
            .translate(&mut memory, OUTSIDE, crate::facts::Key::default())
            .unwrap();
        for _ in 0..store::DOMAIN / store::CHUNK {
            assert!(native.code.grow_chunk());
        }
        native.discover(&mut memory, HEAD, OUTSIDE, resident_cpu(HEAD, 4));
        native.install_optimized(true);
        assert!(native.code.tier1(HEAD).is_none());
        assert!(native.code.resident(HEAD).unwrap().entry().is_some());

        for expected in [12, 0] {
            let mut state = resident_cpu(OUTSIDE, 4);
            let before = native.code.cache.emitted();
            let run = enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!((state.eip, run.retired), (stop, 18));
            assert_eq!(native.code.cache.emitted() - before, expected);
            assert_eq!(run.translated, expected);
        }
    }

    // spec: A64-OPT-8, A64-OPT-9
    #[test]
    fn resident_links_survive_tier1_promotion() {
        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        let invalidations = native.diagnostics.global_invalidations;
        let mut state = resident_cpu(OUTSIDE + 16, plan::HOT);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 2 + 4 * plan::HOT));
        assert_eq!(native.plans.counter_at(HEAD).unwrap().get(), 1);
        assert!(!native.plans.resident(HEAD).is_some());
        let unit = native.code.tier1(HEAD).unwrap().unit;
        let table = runtime::table_slot(HEAD);
        assert_eq!(native.code.table[table], [u64::from(HEAD), unit as u64]);

        let mut state = resident_cpu(OUTSIDE, 5);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 22));
        let edge = &native.code.internal_edges[&HEAD][0];
        let (back, transition, original_target, resident) =
            (edge.point, edge.transition, edge.target, edge.link);
        let link = outside_link(&native, HEAD);
        let (outside, unresolved) = (link.point, link.original);
        let arrival = link.direct.unwrap();
        assert_eq!(native.code.resident(HEAD).unwrap().versions.len(), 1);
        let resident_entry = native.code.resident(HEAD).unwrap().entry().unwrap();
        assert_eq!(
            native.code.cache.word(back),
            store::branch(back, transition)
        );
        assert_eq!(
            native.code.cache.word(resident),
            store::branch(resident, resident_entry)
        );
        assert_eq!(
            native.code.cache.word(outside),
            store::branch(outside, arrival)
        );
        assert_eq!(native.code.table[table][1], unit as u64);

        native.promotion = 1;
        native.sample(
            &mut memory,
            &CpuState {
                eip: HEAD,
                ..CpuState::default()
            },
        );
        let new = native.code.tier1(HEAD).unwrap().unit;
        assert_ne!(new, unit);
        assert_eq!(native.diagnostics.promotions, 1);
        assert_eq!(
            native.code.cache.word(back),
            store::branch(back, transition)
        );
        assert_eq!(
            native.code.cache.word(resident),
            store::branch(resident, resident_entry)
        );
        assert_eq!(
            native.code.cache.word(outside),
            store::branch(outside, arrival)
        );
        assert_eq!(native.code.table[table][1], new as u64);
        let fallback = native.code.resident(HEAD).unwrap().versions[0].cold;
        assert_eq!(
            native.code.cache.word(fallback),
            store::branch(fallback, new)
        );
        assert_eq!(native.diagnostics.global_invalidations, invalidations);

        memory.protect(HEAD, 0x4000, READ | WRITE).unwrap();
        memory.write(HEAD, &[0x90]).unwrap();
        native.invalidate(&mut memory);
        assert!(!native.plans.resident(HEAD).is_some());
        assert_eq!(
            native.code.cache.word(back),
            store::branch(back, original_target)
        );
        assert_eq!(native.code.cache.word(outside), unresolved);
        assert_eq!(native.code.table[table], EMPTY);
    }

    // spec: A64A-ROLE-5 A64A-PLACE-2 A64A-PLACE-3 A64-OPT-8
    #[test]
    fn shared_chain_settled_arrivals_keep_their_word_budget() {
        fn target(native: &Native, point: usize) -> usize {
            let word = native.code.cache.word(point);
            assert_eq!(word >> 26, 0b000101);
            point.wrapping_add_signed(((word << 6) as i32 >> 4) as isize)
        }

        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        native.promotion = 0;
        native.count_resident_entries = true;
        assert!(native.force_resident(&mut memory, HEAD));
        let ordinary = native.code.tier1(HEAD).unwrap();
        let resident = native.code.resident(HEAD).unwrap();
        let (probe, checked) = (resident.versions[0].probe, resident.versions[0].entry);
        native.code.settle_sample(HEAD);
        assert_eq!(target(&native, probe), checked);

        for (start, retired) in [(HEAD, 4), (OUTSIDE + 16, 6), (OUTSIDE + 16, 6)] {
            let before = native.diagnostics.resident_entries;
            let mut state = resident_cpu(start, 1);
            let run = enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!((state.eip, run.retired), (stop, retired));
            assert_eq!(native.diagnostics.resident_entries, before);
        }
        assert_eq!(native.code.tier1(HEAD).unwrap().body, ordinary.unit);
        let slot = &native.code.table[runtime::table_slot(HEAD)];
        assert_eq!(*slot, [u64::from(HEAD), ordinary.unit as u64]);

        let before = native.diagnostics.resident_entries;
        let mut state = resident_cpu(OUTSIDE, 1);
        assert_eq!(enter(&mut native, &mut memory, stop, &mut state).retired, 6);
        assert_eq!(native.diagnostics.resident_entries, before + 1);
        let outside = outside_link(&native, HEAD);
        let transition = target(&native, outside.point);
        assert_eq!(Some(transition), outside.direct);
        assert_eq!(target(&native, transition + 4), probe);
        // Branch, ADR, branch, settled sensor. The former trampoline
        // added one more branch before the same checked form.
        let outside_words = 1 + (transition + 8 - transition) / 4 + 1;
        assert!(outside_words <= 5);

        let edge = native.code.internal_edges[&HEAD]
            .iter()
            .find(|edge| edge.back)
            .unwrap();
        assert_eq!(target(&native, edge.point), edge.transition);
        assert_eq!(target(&native, edge.link), probe);
        let publication_words = (edge.link - edge.transition) / 4;
        let back_words = 1 + publication_words + 1 + 1;
        assert!(back_words <= 1 + publication_words + 1 + 2);

        let version = &native.code.resident(HEAD).unwrap().versions[0];
        let (key, proved) = (version.key, version.proved.unwrap());
        let point = outside_link(&native, HEAD).point;
        native.code.point_facts.insert(point, key);
        native
            .code
            .repoint_resident_edges(HEAD, Some(probe), false, false);
        native.code.sync();
        assert_eq!(target(&native, transition + 4), proved);
        let offer_words = native
            .plans
            .job(HEAD)
            .map_or(0, |job| if job.splits { 8 } else { 3 });
        assert!(target(&native, proved + (offer_words + 3) * 4) > checked);
        let mut state = resident_cpu(OUTSIDE, 1);
        assert_eq!(enter(&mut native, &mut memory, stop, &mut state).retired, 6);

        let stubs = native.code.stubs;
        let afp = native.features.afp;
        let dispatch_words = if afp { 20 } else { 19 };
        let enter_br = if afp { 41 } else { 37 };
        assert_eq!((stubs.lookup_slow - stubs.lookup) / 4, 11);
        assert_eq!((stubs.lookup - stubs.dispatch) / 4 - 2, dispatch_words);
        assert_eq!(
            native.code.cache.word(stubs.lookup + 10 * 4),
            crate::encode::br(crate::encode::Reg::new(17))
        );
        assert_eq!(
            native
                .code
                .cache
                .word(stubs.dispatch + (dispatch_words - 1) * 4),
            crate::encode::br(crate::encode::Reg::new(0))
        );
        assert_eq!(
            native.code.cache.word(native.code.enter.0 + enter_br * 4),
            crate::encode::br(crate::encode::Reg::new(17))
        );
    }

    // spec: A64-OPT-9
    #[test]
    fn resident_discovery_builds_a_pointer_loop_without_a_proof() {
        let (mut memory, mut native, stop) = resident_loop(&[0x8b, 0x36, 0x49, 0x75, 0xfb, 0xcc]);
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        memory.write(DATA, &DATA.to_le_bytes()).unwrap();
        let mut state = resident_cpu(OUTSIDE, plan::HOT + 1);
        state.regs[6] = DATA;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 2 + 3 * (plan::HOT + 1)));
        assert!(!native.worker_jobs.contains_key(&HEAD));
        let head = native.code.resident(HEAD).unwrap();
        let edge = &native.code.internal_edges[&HEAD][0];
        assert_eq!(head.versions.len(), 1);
        assert_eq!(
            native.code.cache.word(edge.point),
            store::branch(edge.point, edge.transition)
        );
        assert_eq!(
            native.code.cache.word(edge.link),
            store::branch(edge.link, head.entry().unwrap())
        );
        let outside = outside_link(&native, HEAD);
        let transition = outside.direct.unwrap();
        assert_eq!(
            native.code.cache.word(outside.point),
            store::branch(outside.point, transition)
        );
    }

    // spec: A64-OPT-8, A64-OPT-9
    #[test]
    fn internal_back_edges_discover_in_place_and_publish_only_on_transition() {
        let mut body = vec![0x90];
        for value in 0..8 {
            body.extend_from_slice(&[0xb8, value, 0, 0, 0]); // mov eax, imm32
        }
        body.extend_from_slice(STORE_LOOP);
        let latch = body.len() - 2;
        body[latch] = (-(latch as i32)) as u8; // jne HEAD + 1
        let (mut memory, mut native, stop) = resident_loop(&body);
        native.promotion = 0;
        let head = HEAD + 1;
        let mut state = resident_cpu(HEAD, plan::HOT);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 1 + 12 * plan::HOT));
        assert_eq!(native.plans.counter_at(head).unwrap().get(), 1);
        assert!(!native.plans.resident(head).is_some());

        let mut state = resident_cpu(HEAD, 2);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 25));
        assert!(native.code.tier1(head).is_none());
        let edges = &native.code.internal_edges[&head];
        assert!(edges.iter().any(|edge| !edge.back));
        for edge in edges {
            assert_eq!(
                native.code.cache.word(edge.point),
                store::branch(edge.point, edge.transition)
            );
        }
        assert_eq!(
            native.code.resident(head).unwrap().versions[0].at.regs[1],
            1
        );

        let mut state = resident_cpu(HEAD, 3);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 37));
        assert_eq!(
            native.code.resident(head).unwrap().versions[0]
                .slot
                .entries
                .get(),
            1
        );
        assert!(native.code.tier1(head).is_none());

        let mut state = resident_cpu(HEAD, 2);
        state.mxcsr ^= 0x2000;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 25));
        assert!(native.code.tier1(head).is_some());

        memory.protect(HEAD, 0x4000, READ | WRITE).unwrap();
        memory.write(head, &[0xcc]).unwrap();
        native.invalidate(&mut memory);
        assert!(!native.plans.resident(head).is_some());
        for edge in &native.code.internal_edges[&head] {
            assert_eq!(
                native.code.cache.word(edge.point),
                store::branch(edge.point, edge.target)
            );
        }
    }

    /// The counterpart of the AMD64 `known_boundaries` tests.
    // spec: A64-CTL-10
    #[test]
    fn known_boundaries_are_translated_once_until_their_bytes_change() {
        const ENTRY: u32 = 0x1_0000;
        let (mut memory, mut native) = native();
        native.first_visits = false;
        memory.map(ENTRY, 4096, 7).unwrap();
        memory.write(ENTRY, &[0xcc, 0xcc, 0xcc]).unwrap();
        let mut arrive = |memory: &mut Memory| {
            let mut cpu = resident_cpu(ENTRY, 0);
            let run = enter(&mut native, memory, ENTRY + 1, &mut cpu);
            (cpu.eip, run.retired, run.translated != 0)
        };
        assert_eq!(arrive(&mut memory), (ENTRY, 1, true));
        for _ in 0..1000 {
            assert_eq!(arrive(&mut memory), (ENTRY, 1, false));
        }
        memory.write(ENTRY, &[0x40]).unwrap(); // inc eax
        assert_eq!(arrive(&mut memory), (ENTRY + 1, 1, true));
        assert_eq!(arrive(&mut memory), (ENTRY + 1, 1, false));
    }

    // spec: A64-CTL-15, A64-OPT-8
    #[test]
    fn spin_back_edges_stay_in_tier1_and_yield() {
        // mov eax,[esi]; test eax,eax; je HEAD; int3
        let (mut memory, mut native, stop) =
            resident_loop(&[0x8b, 0x06, 0x85, 0xc0, 0x74, 0xfa, 0xcc]);
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        native.promotion = 0;
        let mut state = resident_cpu(HEAD, 0);
        state.regs[6] = DATA;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert!(run.retired > 3 * plan::HOT);
        assert!(native.plans.counter_at(HEAD).is_none());
        assert!(!native.plans.resident(HEAD).is_some());
        assert!(!native.force_resident(&mut memory, HEAD));

        state.eip = HEAD;
        native.set_spin_yield(true);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!(
            (run.exit, run.retired, state.eip),
            (Exit::Reschedule, 3, HEAD)
        );
    }

    // spec: A64-OPT-9, PROC-CLOCK-7
    #[test]
    fn resident_clock_polls_mark_observation_and_resample() {
        const PAGE: u32 = 0x7ffe_0000;
        let (mut memory, mut native, stop) = resident_loop(&[
            0xa1, 0x20, 3, 0xfe, 0x7f, // mov eax,[clock]
            0x8b, 0x15, 0x20, 3, 0xfe, 0x7f, // mov edx,[clock]
            0x85, 0xc0, // test eax,eax
            0x75, 9, // jne stop
            0x88, 0x0d, 0x20, 3, 2, 0, // mov [DATA + 0x320],cl
            0x49, 0x75, 0xe8, // dec ecx; jne HEAD
            0xcc,
        ]);
        // The second view updates the shared clock between polls.
        let storage = memory.map_shared_audio(PAGE, 0x4000).unwrap();
        memory
            .map_shared_file(DATA, 0x4000, storage, READ | WRITE, false)
            .unwrap();
        assert!(native.force_resident(&mut memory, HEAD));
        assert!(
            native.code.resident(HEAD).unwrap().versions[0]
                .plain_sites
                .is_empty()
        );
        for pc in [HEAD, HEAD + 5] {
            assert!(
                native
                    .code
                    .faults
                    .sites
                    .iter()
                    .flatten()
                    .any(|&(_, site)| { site.eip == pc && site.opt_record.is_some() })
            );
        }

        // Start after the loads, so only a resident arrival marks the clock.
        let mut state = resident_cpu(HEAD + 11, 0x100);
        state.regs[0] = 0;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((run.exit, run.retired), (Exit::Dispatch, 16));
        let head = native.code.resident(HEAD).unwrap();
        assert_eq!(head.sample.get(), plan::SAMPLE - 1);
        assert_eq!(head.versions[0].slot.retry.get(), plan::MISSES);
        assert_eq!(
            (state.eip, state.regs[0], state.regs[2]),
            (stop, 0xff, 0xff)
        );
        assert_ne!(state.clock_read, 0);
    }

    // spec: A64-OPT-8
    #[test]
    fn resident_context_misses_chain_three_versions_and_keep_checked_entry() {
        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        enter(
            &mut native,
            &mut memory,
            stop,
            &mut resident_cpu(OUTSIDE, plan::HOT + 1),
        );
        for mode in 1..=2 {
            let mut state = resident_cpu(OUTSIDE, 10);
            state.mxcsr = 0x1f80 | mode << 13;
            for _ in 0..4 {
                enter(&mut native, &mut memory, stop, &mut state);
                if native.code.resident(HEAD).unwrap().versions.len() == mode as usize + 1 {
                    break;
                }
                state.eip = OUTSIDE;
            }
            assert_eq!(
                native.code.resident(HEAD).unwrap().versions.len(),
                mode as usize + 1
            );
            let versions = &native.code.resident(HEAD).unwrap().versions;
            let previous = &versions[mode as usize - 1];
            assert_eq!(
                native.code.cache.word(previous.next),
                store::branch(previous.next, versions[mode as usize].entry)
            );
            assert_eq!(
                native.code.cache.word(previous.miss),
                store::branch(previous.miss, versions[mode as usize].entry)
            );
        }
        let resident = native.code.resident(HEAD).unwrap();
        let before: Vec<_> = resident
            .versions
            .iter()
            .map(|v| v.slot.retry.get())
            .collect();
        resident.sample.set(8);
        let mut state = resident_cpu(OUTSIDE, 2);
        state.mxcsr = 0x7f80;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 10));
        let resident = native.code.resident(HEAD).unwrap();
        assert_eq!(resident.versions.len(), plan::VERSIONS);
        assert!(
            resident
                .versions
                .iter()
                .zip(before)
                .all(|(v, before)| v.slot.retry.get() == before)
        );
        let last = resident.versions.last().unwrap();
        assert_eq!(
            native.code.cache.word(last.next),
            store::branch(last.next, native.code.resident_fallback(HEAD).unwrap())
        );

        for _ in 0..2 * plan::SAMPLE {
            let mut state = resident_cpu(OUTSIDE, 10);
            state.mxcsr = 0x5f80;
            enter(&mut native, &mut memory, stop, &mut state);
        }
        let resident = native.code.resident(HEAD).unwrap();
        let transition = outside_link(&native, HEAD).direct.unwrap();
        let patch = transition + 4;
        assert_eq!(
            native.code.cache.word(patch),
            store::branch(patch, resident.versions[0].probe)
        );
    }

    // spec: A64A-FALL-3 A64-OPT-8
    #[test]
    fn a_second_resident_version_needs_no_link_sample_word() {
        let (mut memory, mut native, stop) = resident_loop(&[0x8b, 0x36, 0x49, 0x75, 0xfb, 0xcc]);
        native.code.version_stats = Some(FxHashMap::default());
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        memory.write(DATA, &DATA.to_le_bytes()).unwrap();
        assert!(native.force_resident(&mut memory, HEAD));
        assert!(native.code.offer(HEAD).is_none());

        for _ in 0..plan::MISSES {
            let mut state = resident_cpu(OUTSIDE, 2);
            state.regs[6] = DATA;
            state.mxcsr ^= 0x2000;
            let run = enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!((state.eip, state.regs[6], run.retired), (stop, DATA, 8));
        }
        assert_eq!(native.code.resident(HEAD).unwrap().versions.len(), 2);
        let mut state = resident_cpu(OUTSIDE, 2);
        state.regs[6] = DATA;
        state.mxcsr ^= 0x2000;
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, state.regs[6], run.retired), (stop, DATA, 8));
        let misses = &native.code.version_stats.as_ref().unwrap()[&HEAD].resident_misses;
        assert!(misses[0].get() > 0);
        assert!(misses[1].get() >= u64::from(plan::MISSES));
    }

    // spec: A64-MEM-7, A64-OPT-8
    #[test]
    fn replacing_a_checked_tier1_unit_keeps_dynamic_links() {
        let (mut memory, mut native, stop) = resident_loop(&[0x8b, 0x06, 0x49, 0x75, 0xfb, 0xcc]);
        memory.map(DATA, 0x4000, 0).unwrap();
        let invalidations = native.diagnostics.global_invalidations;
        let mut state = resident_cpu(OUTSIDE + 16, 2);
        state.regs[6] = DATA;
        assert_eq!(
            enter(&mut native, &mut memory, stop, &mut state).exit,
            Exit::Event(crate::runtime::Event::Replay)
        );
        let old = native.code.tier1(HEAD).unwrap().unit;
        for _ in 1..CHECK_AFTER {
            assert_eq!(
                enter(&mut native, &mut memory, stop, &mut state).exit,
                Exit::Event(crate::runtime::Event::Replay)
            );
        }
        let new = native.code.tier1(HEAD).unwrap().unit;
        assert_ne!(new, old);
        assert!(native.plans.checked(HEAD));
        assert_eq!(
            native.code.table[runtime::table_slot(HEAD)],
            [u64::from(HEAD), new as u64]
        );
        assert_eq!(native.diagnostics.global_invalidations, invalidations);
    }

    // spec: A64-OPT-8
    #[test]
    fn the_compile_pool_installs_two_heads_and_ignores_a_stale_result() {
        use adv_cpu_core::memory::EXEC;
        let (mut memory, mut native, _) = resident_loop(STORE_LOOP);
        let other = HEAD + 0x4000;
        let stale = other + 0x4000;
        for entry in [other, stale] {
            memory.map(entry, 0x4000, READ | WRITE).unwrap();
            memory.write(entry, STORE_LOOP).unwrap();
            memory.protect(entry, 0x4000, READ | EXEC).unwrap();
            native.observe_stop(entry + STORE_LOOP.len() as u32 - 1);
        }
        native.compiler = compile::Compiler::background();
        for entry in [HEAD, other, stale] {
            native
                .translate(
                    &mut memory,
                    entry,
                    crate::facts::Key::read(&CpuState::default(), crate::facts::ALL),
                )
                .unwrap();
            native.discover(&mut memory, entry, entry, resident_cpu(entry, 4));
        }
        memory.protect(stale, 0x4000, READ | WRITE).unwrap();
        memory.write(stale, &[0x90]).unwrap();
        native.invalidate(&mut memory);
        native.install_optimized(true);
        for eip in [HEAD, other] {
            assert_eq!(native.code.resident(eip).unwrap().versions.len(), 1);
        }
        assert!(!native.plans.resident(stale).is_some());
        assert!(!native.worker_jobs.contains_key(&stale));
    }

    // spec: A64-OPT-8, A64-OPT-9
    #[test]
    fn a_plain_page_miss_rebuilds_without_the_fact() {
        // mov eax,[esi]; add ebx,eax; dec ecx; jne HEAD; int3
        let (mut memory, mut native, stop) =
            resident_loop(&[0x8b, 0x06, 0x01, 0xc3, 0x49, 0x75, 0xf9, 0xcc]);
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        native.plans.mark_checked(HEAD);
        assert!(native.force_resident(&mut memory, HEAD));
        let first = &native.code.resident(HEAD).unwrap().versions[0];
        assert!(first.plain_sites.contains(&HEAD));
        let old = first.entry;

        memory.unmap(DATA, 0x4000).unwrap();
        memory.map_shared_audio(DATA, 0x1000).unwrap();
        let mut state = resident_cpu(OUTSIDE, 2);
        state.regs[6] = DATA;
        enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!(
            native.code.resident(HEAD).unwrap().versions[0].slot.env[0].get(),
            2
        );
        for _ in 1..plan::MISSES.div_ceil(2) {
            let mut state = resident_cpu(OUTSIDE, 2);
            state.regs[6] = DATA;
            enter(&mut native, &mut memory, stop, &mut state);
        }
        let resident = native.plans.resident(HEAD).unwrap();
        assert!(resident.refused.contains(&HEAD));
        assert_ne!(native.code.resident(HEAD).unwrap().versions[0].entry, old);
        assert!(
            !native.code.resident(HEAD).unwrap().versions[0]
                .plain_sites
                .contains(&HEAD)
        );
    }

    // spec: A64-OPT-9
    #[test]
    fn repeated_frame_aliases_rebuild_without_cached_frame_cells() {
        // mov eax,[esp+4]; mov [edi],ecx; dec ecx; jne HEAD; int3
        let (mut memory, mut native, stop) =
            resident_loop(&[0x8b, 0x44, 0x24, 4, 0x89, 0x0f, 0x49, 0x75, 0xf7, 0xcc]);
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        native.count_resident_entries = true;
        let mut state = resident_cpu(HEAD, 4);
        state.regs[4] = DATA;
        state.regs[7] = DATA + 4;
        assert!(native.force_resident_at(&mut memory, state.clone()));
        let first = &native.code.resident(HEAD).unwrap().versions[0];
        assert!(first.plain_sites.contains(&u32::MAX));
        let old = first.entry;
        state.eip = OUTSIDE;
        native.compiler = compile::Compiler::background();
        // Entering past the request would race the compiler: the new form could
        // install midway and count misses of its own.
        let rebuild = |native: &mut Native, memory: &mut Memory| {
            for _ in 0..crate::policy::resident::DOMAIN_MISS_SAMPLE {
                enter(native, memory, stop, &mut state.clone());
                if native.plans.resident(HEAD).unwrap().pending.is_some() {
                    break;
                }
            }
            native.install_optimized(true);
        };

        // The entry guard goes first, then the check at the store.
        rebuild(&mut native, &mut memory);
        let resident = native.plans.resident(HEAD).unwrap();
        let [guard, _] = crate::translate::opt::front::slice_guards(HEAD);
        assert!(resident.refused_domains.contains(&guard));
        assert!(!native.slice_guards(HEAD)[0]);
        rebuild(&mut native, &mut memory);
        let resident = native.plans.resident(HEAD).unwrap();
        let site = (HEAD + 4, ResidentCold::FrameDisjoint);
        assert_eq!(resident.cold_counts[&site], 2);
        assert_eq!(native.diagnostics.resident_refusals_by_reason[&site.1], 1);
        assert_ne!(native.code.resident(HEAD).unwrap().versions[0].entry, old);
        assert!(
            !native.code.resident(HEAD).unwrap().versions[0]
                .plain_sites
                .contains(&u32::MAX)
        );
        // The frame's cell is now a load that the store reaches as well.
        assert_eq!(native.slice_guards(HEAD), [false, true]);
        rebuild(&mut native, &mut memory);
        assert_eq!(native.slice_guards(HEAD), [false; 2]);

        let before = native.diagnostics.resident_entries;
        let cold = native.diagnostics.resident_cold_exits;
        for _ in 0..100 {
            let mut state = state.clone();
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
            assert_eq!(state.regs[0], 2);
        }
        assert_eq!(native.diagnostics.resident_entries - before, 100);
        assert_eq!(native.diagnostics.resident_cold_exits, cold);
    }

    // spec: A64-MEM-7, A64-OPT-9
    #[test]
    fn unchecked_host_faults_rebuild_one_stream_as_checked() {
        // A 4 KiB shared page is soft only under larger host pages; a host
        // with 4 KiB pages shows it in the window and never faults.
        let (mut memory, mut native, stop) = resident_loop_in(
            native_at_host_size(0x4000),
            &[
                0x8b, 0x06, 0x8b, 0x56, 4, 0x83, 0xc6, 8, 0x89, 0x07, 0x83, 0xc7, 4, 0x49, 0x75,
                0xf0, 0xcc,
            ],
        );
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        memory.map_shared_audio(DATA + 0x4000, 0x1000).unwrap();
        assert!(native.force_resident(&mut memory, HEAD));
        let old = native.code.resident(HEAD).unwrap().versions[0].entry;
        let mut state = resident_cpu(OUTSIDE, 3);
        state.regs[6] = DATA + 0x4000 - 4;
        enter(&mut native, &mut memory, stop, &mut state);
        let resident = native.plans.resident(HEAD).unwrap();
        assert_eq!(
            resident.cold_counts[&(HEAD + 2, ResidentCold::HostFault)],
            1
        );
        assert_eq!(native.code.resident(HEAD).unwrap().versions[0].entry, old);
        for expected in 1..=plan::CHECKED_FAULTS {
            let mut state = resident_cpu(OUTSIDE, 3);
            state.regs[6] = DATA + 0x4000;
            enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!(native.diagnostics.resident_cold_exits, expected + 1);
            assert_eq!(state.eip, HEAD);
        }
        let resident = native.plans.resident(HEAD).unwrap();
        assert_eq!(resident.checked.len(), 2);
        assert!(resident.checked.contains(&HEAD) && resident.checked.contains(&(HEAD + 2)));
        assert_ne!(native.code.resident(HEAD).unwrap().versions[0].entry, old);
        let checked_entry = native.code.resident(HEAD).unwrap().versions[0].entry;

        for _ in 0..100 {
            let mut state = resident_cpu(OUTSIDE, 3);
            state.regs[6] = DATA + 0x4000 - 4;
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
        }
        assert_eq!(
            native.diagnostics.resident_cold_exits,
            plan::CHECKED_FAULTS + 1
        );
        assert_eq!(
            native.code.resident(HEAD).unwrap().versions[0].entry,
            checked_entry
        );
    }

    fn repeated_optional_cold_site(
        (instruction, site_offset): (&[u8], u32),
        reason: ResidentCold,
        checked: bool,
        setup: impl FnOnce(&mut Memory, &mut CpuState),
    ) {
        // test ebx,ebx; jz latch; <instruction>; dec ecx; jne HEAD; int3
        let mut body = vec![0x85, 0xdb, 0x74, instruction.len() as u8];
        body.extend_from_slice(instruction);
        body.extend_from_slice(&[0x49, 0x75, (-(body.len() as i8 + 3)) as u8, 0xcc]);
        let (mut memory, mut native, stop) = resident_loop(&body);
        let site = HEAD + 4 + site_offset;
        if checked {
            native.checks = Checks::All;
        }
        let mut state = resident_cpu(HEAD, 4);
        state.regs[3] = 1;
        setup(&mut memory, &mut state);
        native.count_resident_entries = true;
        assert!(native.force_resident_at(&mut memory, state.clone()));
        let old = native.code.resident(HEAD).unwrap().versions[0].entry;
        state.eip = OUTSIDE;
        for _ in 0..2 {
            enter(&mut native, &mut memory, stop, &mut state.clone());
        }
        let head = native.plans.resident(HEAD).unwrap();
        let cold = 2;
        assert_eq!(head.cold_counts.get(&(site, reason)), Some(&cold));
        assert!(head.cuts.contains(&site));
        assert_eq!(native.diagnostics.resident_cuts_by_reason[&reason], 1);
        assert_ne!(native.code.resident(HEAD).unwrap().versions[0].entry, old);

        let first = enter(&mut native, &mut memory, stop, &mut state.clone());
        assert!(first.retired > 0);
        assert_eq!(native.diagnostics.resident_cold_exits, cold);

        let entries = native.diagnostics.resident_entries;
        for _ in 0..100 {
            let mut state = state.clone();
            state.regs[3] = 0;
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
        }
        assert!(native.diagnostics.resident_entries >= entries + 100);
        assert_eq!(native.diagnostics.resident_cold_exits, cold);
    }

    // spec: A64-OPT-4, A64-OPT-9
    #[test]
    fn repeated_validation_cuts_before_the_instruction() {
        // mulss xmm0,xmm1 overflows and would set a clear MXCSR bit.
        repeated_optional_cold_site(
            (&[0xf3, 0x0f, 0x59, 0xc1], 0),
            ResidentCold::Validation,
            false,
            |_, state| {
                state.mxcsr = 0x1fa0;
                state.xmm[0][..4].copy_from_slice(&f32::MAX.to_le_bytes());
                state.xmm[1][..4].copy_from_slice(&2f32.to_le_bytes());
            },
        );
    }

    // spec: A64-MEM-7, A64-OPT-9
    #[test]
    fn repeated_blocked_access_cuts_before_the_instruction() {
        // mov eax,[esi]
        repeated_optional_cold_site(
            (&[0x8b, 0x06], 0),
            ResidentCold::BlockedAccess,
            true,
            |memory, state| {
                memory.map(DATA, 0x4000, 0).unwrap();
                state.regs[6] = DATA;
            },
        );
    }

    // spec: A64-MEM-7, A64-OPT-9
    #[test]
    fn repeated_checked_host_fault_cuts_before_the_instruction() {
        // mov eax,[esi]; lea esi,[esi+4] (the load must run in the loop).
        repeated_optional_cold_site(
            (&[0x8b, 0x06, 0x8d, 0x76, 4], 0),
            ResidentCold::HostFault,
            true,
            |memory, state| {
                memory.map(DATA, 0x4000, READ | WRITE).unwrap();
                state.regs[6] = DATA;
                // SAFETY: the test owns this mapped window page. Keep the
                // permission table readable to exercise a checked host fault.
                assert_eq!(
                    unsafe {
                        libc::mprotect(
                            (memory.window_base().unwrap() + DATA as usize) as *mut libc::c_void,
                            0x4000,
                            libc::PROT_NONE,
                        )
                    },
                    0
                );
            },
        );
    }

    // spec: A64-OPT-5, A64-OPT-9
    #[test]
    fn repeated_page_cross_cuts_before_the_instruction() {
        // movzx eax,byte [esi]; mov [esi],eax
        repeated_optional_cold_site(
            (&[0x0f, 0xb6, 0x06, 0x89, 0x06], 3),
            ResidentCold::PageCross,
            false,
            |memory, state| {
                memory.map(DATA, 0x4000, READ | WRITE).unwrap();
                memory.protect(DATA + 0x1000, 0x3000, READ).unwrap();
                state.regs[6] = DATA + 0xfff;
            },
        );
    }

    // spec: A64-OPT-9, A64-OPT-14
    #[test]
    fn rare_page_cross_exits_keep_the_site_resident() {
        // movzx eax,byte [esi]; mov [esi],eax; dec ecx; jne HEAD; int3
        let (mut memory, mut native, stop) =
            resident_loop(&[0x0f, 0xb6, 0x06, 0x89, 0x06, 0x49, 0x75, 0xf8, 0xcc]);
        memory.map(DATA, 0x8000, READ | WRITE).unwrap();
        memory.protect(DATA + 0x4000, 0x4000, READ).unwrap();
        assert!(native.force_resident(&mut memory, HEAD));
        let entry = native.code.resident(HEAD).unwrap().versions[0].entry;
        let mut crossing = resident_cpu(OUTSIDE, 4);
        crossing.regs[6] = DATA + 0x3fff;
        enter(&mut native, &mut memory, stop, &mut crossing.clone());

        // One admitted invocation runs hundreds of iterations without crossing.
        let mut plain = resident_cpu(OUTSIDE, 512);
        plain.regs[6] = DATA;
        while plain.eip != stop {
            enter(&mut native, &mut memory, stop, &mut plain);
        }
        enter(&mut native, &mut memory, stop, &mut crossing);
        let head = native.plans.resident(HEAD).unwrap();
        assert_eq!(head.cold_counts[&(HEAD + 3, ResidentCold::PageCross)], 2);
        assert!(head.cuts.is_empty() && !head.declined());
        assert_eq!(native.code.resident(HEAD).unwrap().versions[0].entry, entry);
    }

    // spec: A64-OPT-9
    #[test]
    fn repeated_division_cuts_before_the_instruction() {
        // div esi with a zero divisor.
        repeated_optional_cold_site((&[0xf7, 0xf6], 0), ResidentCold::Division, false, |_, _| {});
    }

    // spec: A64-OPT-6, A64-OPT-9
    #[test]
    fn repeated_misaligned_access_cuts_before_the_instruction() {
        // movaps xmm0,[esi] off its alignment.
        repeated_optional_cold_site(
            (&[0x0f, 0x28, 0x06], 0),
            ResidentCold::Alignment,
            false,
            |memory, state| {
                memory.map(DATA, 0x4000, READ | WRITE).unwrap();
                state.regs[6] = DATA + 8;
            },
        );
    }

    // spec: A64-MEM-7, A64-OPT-9
    #[test]
    fn repeated_blocked_access_on_every_iteration_declines_the_head() {
        // mov eax,[esi]; lea esi,[esi+4]; dec ecx; jne HEAD; int3
        let (mut memory, mut native, stop) =
            resident_loop(&[0x8b, 0x06, 0x8d, 0x76, 4, 0x49, 0x75, 0xf8, 0xcc]);
        memory.map(DATA, 0x4000, 0).unwrap();
        native.checks = Checks::All;
        assert!(native.force_resident(&mut memory, HEAD));
        let mut state = resident_cpu(OUTSIDE, 4);
        state.regs[6] = DATA;
        for _ in 0..2 {
            enter(&mut native, &mut memory, stop, &mut state.clone());
        }
        assert!(native.plans.resident(HEAD).unwrap().declined());
        assert_eq!(
            native.diagnostics.resident_demotions_by_reason[&ResidentCold::BlockedAccess],
            1
        );
        for _ in 0..100 {
            let mut state = state.clone();
            assert_eq!(
                enter(&mut native, &mut memory, stop, &mut state).exit,
                Exit::Event(crate::runtime::Event::Replay)
            );
            assert_eq!(state.eip, HEAD);
        }
        assert_eq!(native.diagnostics.resident_cold_exits, 2);
    }

    fn probation_loop(trips: u32) -> (Memory, Native, u32) {
        let mut body = Vec::new();
        for value in 0..6 {
            body.extend_from_slice(&[0xb8, value, 0, 0, 0]);
        }
        body.extend_from_slice(STORE_LOOP);
        let latch = body.len() - 2;
        body[latch] = (-(latch as i32 + 1)) as u8;
        let (mut memory, mut native, stop) = resident_loop(&body);
        native.count_resident_entries = true;
        native
            .translate(
                &mut memory,
                HEAD,
                crate::facts::Key::read(&CpuState::default(), crate::facts::ALL),
            )
            .unwrap();
        native.discover(&mut memory, HEAD, HEAD, resident_cpu(HEAD, trips));
        native.install_optimized(true);
        (memory, native, stop)
    }

    // spec: A64-OPT-8
    #[test]
    fn outside_arrival_runs_the_first_iteration_in_resident_until_demotion() {
        let (mut memory, mut native, stop) = probation_loop(2);
        let invalidations = native.diagnostics.global_invalidations;
        let mut state = resident_cpu(OUTSIDE, 2);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!(state.eip, stop);
        let slot = &native.code.resident(HEAD).unwrap().versions[0].slot;
        assert_eq!(slot.entries.get(), 1);
        // Only the two instructions leading into the loop retire in Tier 1.
        assert_eq!(u64::from(run.retired) - slot.countdown[1].get(), 2);

        for _ in 1..300 {
            let mut state = resident_cpu(OUTSIDE, 2);
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
        }
        assert!(native.plans.resident(HEAD).unwrap().declined());
        assert_eq!(native.diagnostics.global_invalidations, invalidations);
        let outside = outside_link(&native, HEAD);
        assert_eq!(
            native.code.cache.word(outside.point),
            outside.branch(native.code.offer(HEAD).unwrap().0)
        );
        let fallback = native.code.offer(HEAD).unwrap().1;
        assert_eq!(
            native.code.cache.word(fallback),
            store::branch(fallback, native.code.tier1(HEAD).unwrap().unit)
        );
        let edge = native.code.internal_edges[&HEAD]
            .iter()
            .find(|edge| edge.back)
            .unwrap();
        let offer = native.code.offer(HEAD).unwrap().0;
        assert_eq!(
            native.code.cache.word(edge.point),
            store::branch(edge.point, edge.sensor.unwrap().0)
        );
        assert_eq!(
            native.code.cache.word(edge.link),
            store::branch(edge.link, offer)
        );
    }

    // spec: A64A-ROLE-8, A64A-PLACE-3, A64-OPT-8
    #[test]
    fn resident_probation_keeps_long_invocations() {
        let (mut memory, mut native, stop) = probation_loop(100);
        let invalidations = native.diagnostics.global_invalidations;
        let version = &native.code.resident(HEAD).unwrap().versions[0];
        assert!(version.probation);
        let patches = version.accounting.clone();
        let sensors = version.probation_sensors.clone();
        for _ in 0..300 {
            let mut state = resident_cpu(OUTSIDE, 100);
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
        }
        assert!(!native.plans.resident(HEAD).unwrap().declined());
        assert_eq!(native.diagnostics.global_invalidations, invalidations);
        assert!(
            patches
                .into_iter()
                .all(|(point, _)| native.code.cache.word(point) == crate::encode::NOP)
        );
        assert!(
            sensors
                .into_iter()
                .all(|(point, _)| native.code.cache.word(point)
                    == crate::encode::b((runtime::SENSOR_BYTES + 4) as i32))
        );
    }

    // spec: A64-OPT-8 A64-OPT-9
    #[test]
    fn resident_probation_withdraws_only_the_unprofitable_version() {
        let (mut memory, mut native, stop) = probation_loop(100);
        native.promotion = 0;
        let mut invoke = |native: &mut Native, trips, mxcsr| {
            let mut state = resident_cpu(OUTSIDE, trips);
            state.mxcsr = mxcsr;
            let mut retired = 0;
            while state.eip != stop {
                retired += enter(native, &mut memory, stop, &mut state).retired;
            }
            assert_eq!(retired, 2 + 10 * trips);
        };
        for _ in 0..300 {
            invoke(&mut native, 100, 0x1f80);
        }
        let kept = &native.code.resident(HEAD).unwrap().versions[0];
        assert!(!kept.probation);
        let entry = kept.entry;
        for _ in 0..300 {
            invoke(&mut native, 2, 0x3f80);
        }
        assert!(!native.plans.resident(HEAD).unwrap().declined());
        let versions = &native.code.resident(HEAD).unwrap().versions;
        assert_eq!(versions[0].entry, entry);
        assert!(versions[0].enabled);
        assert!(!versions[1].enabled);
        let before = native.diagnostics.resident_entries;
        for _ in 0..32 {
            invoke(&mut native, 100, 0x1f80);
        }
        assert_eq!(native.diagnostics.resident_entries - before, 32);
    }

    // spec: A64-OPT-8
    #[test]
    fn rejected_resident_append_rearms_the_tail_retry() {
        // fldz; fstp st(0); addss xmm0,xmm1; dec ecx; jne HEAD; int3
        let (mut memory, mut native, stop) = resident_loop(&[
            0xd9, 0xee, 0xdd, 0xd8, 0xf3, 0x0f, 0x58, 0xc1, 0x49, 0x75, 0xf5, 0xcc,
        ]);
        native.promotion = 0;
        native.count_resident_entries = true;
        let mut at = resident_cpu(HEAD, 4);
        at.mxcsr = 0x1fa0;
        at.x87.status = 0x20;
        assert!(native.force_resident_at(&mut memory, at));
        let mut invoke = |native: &mut Native, mxcsr, control| {
            let mut state = resident_cpu(OUTSIDE, 4);
            state.mxcsr = mxcsr;
            state.x87.control = control;
            state.x87.status = 0x20;
            let run = enter(native, &mut memory, stop, &mut state);
            assert_eq!((state.eip, run.retired), (stop, 22));
        };
        for _ in 0..plan::MISSES {
            invoke(&mut native, 0x3fa0, 0x027f);
        }
        native.install_optimized(true);
        let site = native.code.resident(HEAD).unwrap();
        assert_eq!(site.versions.len(), 1);
        let version = &site.versions[0];
        assert_eq!(
            native.code.cache.word(version.miss),
            store::branch(version.miss, version.retry)
        );
        // Each rejection doubled the period the tail counts down.
        assert!(version.slot.retry.get() > plan::MISSES);

        let before = native.diagnostics.resident_entries;
        for _ in 0..32 {
            invoke(&mut native, 0x1fa0, 0x037f);
        }
        assert_eq!(native.code.resident(HEAD).unwrap().versions.len(), 2);
        assert!(native.diagnostics.resident_entries > before);
    }

    // spec: A64-OPT-8
    #[test]
    fn invalidated_resident_head_rediscoverable_from_a_surviving_backedge() {
        let mut body = vec![0x90];
        for value in 0..8 {
            body.extend_from_slice(&[0xb8, value, 0, 0, 0]);
        }
        body.extend_from_slice(STORE_LOOP);
        let latch = body.len() - 2;
        body[latch] = (-(latch as i32)) as u8; // jne HEAD + 1
        let (mut memory, mut native, stop) = resident_loop(&body);
        let head = HEAD + 1;
        native.promotion = 0;
        native.count_resident_entries = true;
        let mut state = resident_cpu(HEAD, plan::HOT + 1);
        enter(&mut native, &mut memory, stop, &mut state);
        assert!(native.code.resident(head).unwrap().entry().is_some());

        // Invalidate a dependency of the resident trace alone.
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        native
            .code
            .watch_pages(&mut memory, head, &[(DATA, 1)], &mut native.decodes);
        let tier1 = native.code.tier1(HEAD).unwrap().unit;
        memory.write(DATA, &[42]).unwrap();
        native.invalidate(&mut memory);
        assert!(native.plans.resident(head).is_none());
        assert_eq!(native.code.tier1(HEAD).unwrap().unit, tier1);

        let events = native.diagnostics.plan_events["internal_discovery"];
        let mut state = resident_cpu(HEAD, plan::HOT);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 1 + 12 * plan::HOT));
        assert_eq!(native.plans.counter_at(head).unwrap().get(), 1);
        assert_eq!(native.diagnostics.plan_events["internal_discovery"], events);

        let mut state = resident_cpu(HEAD, 2);
        let run = enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!((state.eip, run.retired), (stop, 25));
        assert_eq!(
            native.diagnostics.plan_events["internal_discovery"],
            events + 1
        );
        assert!(native.plans.resident(head).is_some());
    }

    // spec: A64-OPT-8 A64-TR-9
    #[test]
    fn paced_offers_price_the_current_trip_count() {
        use adv_cpu_core::backend::{Completion, Pace, host_tick_hz};
        use adv_cpu_core::trap::ExecutionTrap;
        use std::sync::atomic::Ordering::Relaxed;
        use std::time::Duration;

        struct FixedPace(OfferGate);
        impl ExecutionTrap for FixedPace {
            fn offer_gate(&self) -> Option<&OfferGate> {
                Some(&self.0)
            }

            fn pace(&self) -> Option<Pace> {
                Some(Pace {
                    limit_ns: if self.0.split_over.load(Relaxed) != 0 {
                        0
                    } else {
                        3_600_000_000_000
                    },
                    ..Pace::default()
                })
            }

            fn call(&mut self, _: &mut CpuState, _: &mut Memory, _: u32) -> Result<bool, String> {
                unreachable!()
            }
        }

        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        let mut jump = vec![0x89, 0xd1, 0x31, 0xc0, 0x0f, 0x84]; // mov ecx,edx; xor eax,eax; jz HEAD
        jump.extend_from_slice(&(HEAD - OUTSIDE - 10).to_le_bytes());
        memory.protect(OUTSIDE, 4096, READ | WRITE).unwrap();
        memory.write(OUTSIDE, &jump).unwrap();
        memory
            .protect(OUTSIDE, 4096, READ | adv_cpu_core::EXEC)
            .unwrap();
        native.prepare_job(&mut memory, stop, &resident_cpu(HEAD, 1024));
        let mut linked = resident_cpu(OUTSIDE, 1);
        linked.regs[2] = 1;
        enter(&mut native, &mut memory, stop, &mut linked);
        native.set_computation_offer(true, None);
        let mut frame = FixedPace(OfferGate {
            stale: AtomicU32::new(0),
            split_over: AtomicU32::new(0),
            split_deadline: AtomicU64::new(ticks() + 3_600 * host_tick_hz()),
        });
        let mut bridge = Bridge {
            timestamp: Default::default(),
            memory: &mut memory,
            error: None,
            trap: None,
            calls: 0,
            handler: Some(&mut frame),
            parked: false,
            deadline: None,
            clock_due: true,
            unclocked_bytes: 0,
            bulk_calls: 0,
            bulk_bytes: 0,
            cliffs: Default::default(),
            scratch: Default::default(),
        };
        for over in [0, 1, 0] {
            bridge
                .handler
                .as_ref()
                .unwrap()
                .offer_gate()
                .unwrap()
                .split_over
                .store(over, Relaxed);
            let job = native.plans.job(HEAD).unwrap();
            assert!(job.per_iteration.get().is_none());
            job.reoffer.set(1);
            let mut cpu = resident_cpu(HEAD, 1024);
            let result = native
                .run(&mut cpu, &mut memory, stop, 4096, (&raw mut bridge).cast())
                .unwrap()
                .unwrap();
            assert_eq!(result.exit == Exit::Computation, over != 0);
        }
        for source in [HEAD, OUTSIDE] {
            for trained in [8, 1024] {
                for trips in [8, 1024] {
                    let job = native.plans.job(HEAD).unwrap();
                    assert!(job.splits);
                    let elapsed = Duration::from_secs(u64::from(trained) * 10);
                    plan::JobPlan::learn(
                        job,
                        &Completion {
                            id: 0,
                            context: None,
                            retired: u64::from(trained) * 4,
                            optimized: 0,
                            elapsed,
                            helpers: Duration::ZERO,
                            requires_owner: false,
                        },
                        trained,
                        0,
                        elapsed,
                        50_000.0,
                    );
                    job.reoffer.set(1);
                    let mut cpu = resident_cpu(source, trips);
                    if source == OUTSIDE {
                        cpu.regs[1] = if trips == 8 { 1024 } else { 8 };
                        cpu.regs[2] = trips;
                    }
                    let result = native
                        .run(&mut cpu, &mut memory, stop, 4096, (&raw mut bridge).cast())
                        .unwrap()
                        .unwrap();
                    let offered = result.exit == Exit::Computation;
                    assert_eq!(offered, trips == 1024);
                }
            }
        }
    }

    // spec: A64A-FALL-2 A64-OPT-8
    #[test]
    fn sampled_arrivals_still_check_earlier_resident_versions() {
        let (mut memory, mut native, stop) = resident_loop(STORE_LOOP);
        native.count_resident_entries = true;
        assert!(native.force_resident(&mut memory, HEAD));
        let mut invoke = |native: &mut Native, mxcsr, trips| {
            let mut cpu = resident_cpu(OUTSIDE, trips);
            cpu.mxcsr = mxcsr;
            let run = enter(native, &mut memory, stop, &mut cpu);
            assert_eq!((cpu.eip, run.retired), (stop, 2 + 4 * trips));
        };
        for mxcsr in [0x3f80, 0x5f80] {
            for _ in 0..plan::MISSES {
                invoke(&mut native, mxcsr, 10);
            }
            native.install_optimized(true);
        }
        assert_eq!(native.code.resident(HEAD).unwrap().versions.len(), 3);
        for _ in 0..2 * plan::SAMPLE {
            invoke(&mut native, 0x5f80, 10);
        }
        let site = native.code.resident(HEAD).unwrap();
        let point = outside_link(&native, HEAD).direct.unwrap() + 4;
        assert_eq!(
            native.code.cache.word(point),
            store::branch(point, site.versions[0].probe)
        );

        let before = native.diagnostics.resident_entries;
        for _ in 0..32 {
            invoke(&mut native, 0x1f80, 1);
        }
        assert_eq!(native.diagnostics.resident_entries - before, 32);
    }

    // spec: A64A-PLACE-3 A64-OPT-9
    #[test]
    fn clean_resident_completions_close_a_cold_window() {
        // test ebx,ebx; jz latch; div esi; dec ecx; jne HEAD
        let (mut memory, mut native, stop) =
            resident_loop(&[0x85, 0xdb, 0x74, 2, 0xf7, 0xf6, 0x49, 0x75, 0xf7, 0xcc]);
        native.count_resident_entries = true;
        assert!(native.force_resident(&mut memory, HEAD));
        let patches = native.code.resident(HEAD).unwrap().versions[0]
            .accounting
            .clone();
        let count_calls = |native: &Native| {
            patches
                .iter()
                .filter(|&&(point, call)| native.code.cache.word(point) == call)
                .count()
        };
        assert_eq!(count_calls(&native), 0);

        let mut state = resident_cpu(OUTSIDE, 1);
        state.regs[3] = 1;
        enter(&mut native, &mut memory, stop, &mut state);
        assert_eq!(native.diagnostics.resident_cold_exits, 1);
        assert!(native.plans.resident(HEAD).unwrap().cold_window.is_some());
        assert!(count_calls(&native) > 0);

        for _ in 0..plan::PROBATION {
            let mut state = resident_cpu(OUTSIDE, 8);
            let run = enter(&mut native, &mut memory, stop, &mut state);
            assert_eq!((state.eip, run.retired), (stop, 34));
        }
        let version = &native.code.resident(HEAD).unwrap().versions[0];
        assert_eq!(version.slot.entries.get(), u64::from(plan::PROBATION));
        assert_eq!(native.diagnostics.resident_cold_exits, 1);
        assert!(native.plans.resident(HEAD).unwrap().cold_window.is_none());
        assert_eq!(count_calls(&native), 0);
    }

    // spec: A64A-ROLE-8, A64A-PLACE-3
    #[test]
    fn cold_recoveries_finish_probation_without_a_normal_completion() {
        let (_memory, mut native, _) = probation_loop(2);
        let head = native.plans.resident_mut(HEAD).unwrap();
        head.checked.insert(HEAD);
        assert!(head.probation[0].is_some());
        for _ in 0..plan::PROBATION {
            native.resident_cold_exit((HEAD, 0), HEAD, ResidentCold::HostFault, false, 0, 0);
        }
        assert!(native.plans.resident(HEAD).unwrap().declined());
    }

    // spec: A64A-ROLE-8, A64-CTL-1, A64-OPT-8
    #[test]
    fn cache_clear_discards_pending_resident_events() {
        let (mut memory, mut native, _stop) = probation_loop(100);
        let sample = BackEdgeSample {
            generation: native.code.generation,
            source: HEAD,
            unit: native.code.tier1(HEAD).unwrap().unit,
            at: resident_cpu(HEAD, 100),
        };
        // Hold an optimized completion across the clear as well as the
        // deferred discovery. The next Tier-1 placement can reuse its address.
        native.rebuild_resident_versions(HEAD);
        native.clear();
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        assert_eq!(native.code.tier1(HEAD).unwrap().unit, sample.unit);
        assert!(native.code.resident(HEAD).is_none());
        assert!(!native.worker_jobs.contains_key(&HEAD));
        native.install_optimized(true);
        native.apply_back_edge_sample(&mut memory, sample);
        assert!(native.plans.resident(HEAD).is_none());
    }

    // spec: A64-REG-6, A64-MEM-1
    #[test]
    fn the_window_is_aligned_and_biases_the_stack_registers() {
        let (memory, native) = native();
        let base = memory.window_base().unwrap();
        assert_eq!(base % (1 << 32), 0);
        assert!(base >= adv_cpu_core::virtual_memory::WINDOW_GUARD);
        assert_eq!(native.runtime.window, base as u64);
    }

    // spec: A64-MEM-8, A64-CTL-8
    #[test]
    fn raw_permissions_remain_owned_by_memory() {
        use adv_cpu_core::memory::{EXEC, READ, WRITE};
        use adv_cpu_core::trap::ExecutionTrap;

        struct Mapping(bool);
        impl ExecutionTrap for Mapping {
            fn call(
                &mut self,
                _: &mut CpuState,
                memory: &mut Memory,
                vector: u32,
            ) -> Result<bool, String> {
                assert_eq!(vector, 0x2e);
                assert_eq!(Arc::strong_count(&memory.perms), 1);
                if self.0 {
                    let before = Arc::as_ptr(&memory.perms);
                    memory.protect(0x8000, 0x1000, READ)?;
                    assert_eq!(Arc::as_ptr(&memory.perms), before);
                }
                Ok(false)
            }
        }

        for change_mapping in [false, true] {
            let (mut memory, mut native) = native();
            memory.map(0x1000, 0x1000, READ | WRITE | EXEC).unwrap();
            memory.map(0x8000, 0x1000, READ | WRITE).unwrap();
            memory.write(0x8000, &42u32.to_le_bytes()).unwrap();
            // mov eax, 7; int 0x2e; mov eax, [ecx]
            let code = [0xb8, 7, 0, 0, 0, 0xcd, 0x2e, 0x8b, 0x01];
            memory.write(0x1000, &code).unwrap();
            let stop = 0x1000 + code.len() as u32;
            native.first_visits = false;
            native.checks = Checks::All;
            let mut cpu = cpu(0x1000, 0, 0x8000);
            let mut mapping = Mapping(change_mapping);
            let mut bridge = Bridge {
                timestamp: Default::default(),
                memory: &mut memory,
                error: None,
                trap: None,
                calls: 0,
                handler: Some(&mut mapping),
                parked: false,
                deadline: None,
                clock_due: true,
                unclocked_bytes: 0,
                bulk_calls: 0,
                bulk_bytes: 0,
                cliffs: Default::default(),
                scratch: Default::default(),
            };
            let bridge_ptr = (&raw mut bridge).cast();
            let run = native
                .run(&mut cpu, &mut memory, stop, 100, bridge_ptr)
                .unwrap()
                .unwrap();
            assert!(bridge.error.is_none(), "{:?}", bridge.error);
            assert_eq!(bridge.calls, 1);
            assert_eq!(Arc::strong_count(&memory.perms), 1);
            if change_mapping {
                assert_eq!((cpu.eip, cpu.regs[0]), (0x1007, 7));
                assert_eq!(run.exit, Exit::Dispatch);
                native
                    .run(&mut cpu, &mut memory, stop, 100, bridge_ptr)
                    .unwrap();
            }
            assert_eq!((cpu.eip, cpu.regs[0]), (stop, 42));
            let before = Arc::as_ptr(&memory.perms);
            memory.unmap(0x8000, 0x1000).unwrap();
            assert_eq!(Arc::as_ptr(&memory.perms), before);
        }
    }

    #[test]
    fn a_readable_guest_page_loads_directly() {
        let (mut memory, mut native) = native();
        memory.map(0x2_0000, 0x4000, 1).unwrap();
        memory
            .write(0x2_0004, &0x1234_5678u32.to_le_bytes())
            .unwrap();
        install(
            &mut native,
            0x1000,
            ldr_reg(W, X19, X27, Reg::new(20), false), // mov eax, [ecx]
        );
        let mut cpu = cpu(0x1000, 0x8000, 0x2_0004);
        let run = native
            .run(&mut cpu, &mut memory, STOP, 1, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!((run.exit, run.retired), (Exit::Dispatch, 1));
        assert_eq!(cpu.regs[0], 0x1234_5678);
        assert_eq!(cpu.eip, 0x1003);
    }

    // spec: A64-CTL-9
    #[test]
    fn a_new_stop_cuts_only_the_units_from_its_page() {
        use adv_cpu_core::memory::{EXEC, READ};

        let (mut memory, mut native) = native();
        memory.map(0x1000, 0x2000, READ | WRITE).unwrap();
        // 0x1000: mov eax, 1; jmp 0x2000
        memory
            .write(0x1000, &[0xb8, 1, 0, 0, 0, 0xe9, 0xf6, 0x0f, 0, 0])
            .unwrap();
        // 0x1800: mov ebx, 5; int3
        memory.write(0x1800, &[0xbb, 5, 0, 0, 0, 0xcc]).unwrap();
        // 0x2000: add eax, 2; inc eax; int3
        memory
            .write(0x2000, &[0x83, 0xc0, 0x02, 0x40, 0xcc])
            .unwrap();
        memory.protect(0x1000, 0x2000, READ | EXEC).unwrap();
        native.first_visits = false;
        let to = |native: &mut Native, memory: &mut Memory, eip, stop| {
            let mut cpu = cpu(eip, 0x8000, 0);
            while cpu.eip != stop {
                native
                    .run(&mut cpu, memory, stop, 100, std::ptr::null_mut())
                    .unwrap();
            }
            cpu
        };
        to(&mut native, &mut memory, 0x1800, 0x1805);
        assert_eq!(to(&mut native, &mut memory, 0x1000, 0x2004).regs[0], 4);
        let (clears, kept) = (native.diagnostics.clears, native.unit_address(0x1800));
        assert!(kept.is_some());

        // The unit through 0x2003 must end there now; the other page keeps its unit.
        let cpu = to(&mut native, &mut memory, 0x1000, 0x2003);
        assert_eq!(cpu.regs[0], 3);
        assert_eq!(native.unit_address(0x1800), kept);
        assert_eq!(native.diagnostics.clears, clears);
    }

    // spec: A64-MEM-1, A64-MEM-5, A64-MEM-9
    #[test]
    fn faults_in_guards_and_inaccessible_pages_resume_at_the_site() {
        let (mut memory, mut native) = native();
        // A page the guest cannot read stays inaccessible in the window.
        memory.map(0xa_0000, 0x1000, 0).unwrap();
        // push/pop past 0 and past 4 GiB, an unmapped and an unreadable page.
        install(&mut native, 0x1000, ldur(W, X19, X23, -4));
        install(&mut native, 0x2000, ldr(W, X19, X23, 4));
        install(
            &mut native,
            0x3000,
            ldr_reg(W, X19, X27, Reg::new(20), false),
        );
        for (eip, esp, ecx) in [
            (0x1000, 0, 0),
            (0x2000, 0xffff_fffc, 0),
            (0x3000, 0x8000, 0x9_0000),
            (0x3000, 0x8000, 0xa_0000),
        ] {
            let mut cpu = cpu(eip, esp, ecx);
            let before = cpu.clone();
            let run = native
                .run(&mut cpu, &mut memory, STOP, 1, std::ptr::null_mut())
                .unwrap()
                .unwrap();
            assert_eq!(
                (run.exit, run.retired),
                (Exit::Event(crate::runtime::Event::Replay), 0),
                "{eip:#x}"
            );
            assert_eq!(
                cpu, before,
                "{eip:#x}: state is exactly that before the instruction"
            );
        }
    }

    // spec: A64-FLAG-3, A64-FLAG-5, A64-MEM-10
    #[test]
    fn a_fault_rebuilds_flags_from_the_sites_sense_and_recipe() {
        let mut cpu = cpu(0, 0, 0);
        cpu.regs[0] = 0x10;
        // After `add eax, 1` gave 0x10: C set means CF clear in addition
        // sense, which the stub read as CF set; 0x10 has odd parity, and
        // 0x0f ^ 1 ^ 0x10 has bit 4 set.
        cpu.eflags = 0x202 | 1 | 0x04;
        recover(
            &mut cpu,
            Site {
                eip: 0x1234,
                refund: 3,
                sense: Sense::Addition,
                carry: Carry::Host,
                nz: None,
                overflow: crate::translate::lower::flags::Overflow::Host,
                recipe: Recipe::AddResult(Operand::Guest(0), Operand::Imm(1)),
                checked: false,
                simd_dirty: 0,
                resume: 0,
                opt_record: None,
                pair_second: None,
            },
            [0; 2],
        );
        assert_eq!(cpu.eip, 0x1234);
        assert_eq!(cpu.eflags, 0x202 | 0x10);
    }
    // spec: A64-CTL-6
    #[test]
    fn j1_indirect_slots_fold_high_bits_keep_low_bits_and_clear_on_discard() {
        let (_, mut native) = native();
        let targets = [0x1000, 0x1001, 0x41000];
        install(&mut native, targets[0], ldr_reg(W, X19, X27, X19, false));
        for (index, target) in targets.into_iter().enumerate() {
            for other in &targets[..index] {
                assert_ne!(runtime::table_slot(target), runtime::table_slot(*other));
            }
            native.code.table[runtime::table_slot(target)] = [u64::from(target), 42];
        }
        native.discard_switch_target(targets[0]);
        assert_eq!(native.code.table[runtime::table_slot(targets[0])], EMPTY);
        assert_eq!(
            native.code.table[runtime::table_slot(targets[1])],
            [u64::from(targets[1]), 42]
        );
        assert_eq!(
            native.code.table[runtime::table_slot(targets[2])],
            [u64::from(targets[2]), 42]
        );
        native.clear();
        assert!(native.code.table.iter().all(|entry| *entry == EMPTY));
    }
    // spec: A64-MEM-8, EXEC-CALL-3
    #[test]
    fn one_page_changes_keep_both_native_tables_in_place() {
        let (mut memory, mut native) = native();
        memory.map(0x8000, 0x2000, READ | WRITE).unwrap();
        native.classify(&mut memory);
        let raw = memory.perms.as_ptr();
        let classes = native.runtime.classes;
        let body_classes = native.runtime.body.classes;
        let owner = memory.native_permissions();
        let derived = owner.as_ptr();
        drop(owner);
        memory.protect(0x8000, 0x1000, READ).unwrap();
        native.classify(&mut memory);
        assert_eq!(native.runtime.classes, classes);
        assert_eq!(memory.perms.as_ptr(), raw);
        assert_eq!(memory.native_permissions().as_ptr(), derived);
        assert_eq!(native.runtime.body.classes, body_classes);
        assert_eq!(memory.perms[8], READ);
        assert_eq!(unsafe { *(classes as *const u8).add(8) } & 7, READ);
        assert_eq!(unsafe { *body_classes.add(9) } & 7, READ | WRITE);
        memory.map(0xa000, 0x1000, READ | WRITE).unwrap();
        native.classify(&mut memory);
        assert_eq!(memory.perms.as_ptr(), raw);
        assert_eq!(native.runtime.classes, classes);
        memory.unmap(0xa000, 0x1000).unwrap();
        native.classify(&mut memory);
        assert_eq!(memory.perms.as_ptr(), raw);
        assert_eq!(native.runtime.classes, classes);
        memory.watch_code(0x9000, 1);
        native.classify(&mut memory);
        assert_eq!(native.runtime.classes, classes);
        assert_eq!(
            unsafe { *(classes as *const u8).add(9) } & 7,
            READ | WRITE | adv_cpu_core::memory::EXEC
        );
    }

    // spec: EXEC-CALL-2
    #[test]
    fn unchanged_epochs_do_not_classify_aliases() {
        let (mut memory, mut native) = native();
        memory.map(0x8000, 0x1000, READ | WRITE).unwrap();
        native.classify(&mut memory);
        let classifications = native.classifications;
        for _ in 0..20 {
            native.classify(&mut memory);
        }
        assert_eq!(native.classifications, classifications);
        memory.protect(0x8000, 0x1000, READ).unwrap();
        native.classify(&mut memory);
        assert_eq!(native.classifications, classifications + 1);
    }

    // spec: A64-TR-3 A64A-ROLE-2
    #[test]
    fn budget_exits_in_promoted_callee_do_not_rebuild_traces() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        let outer = OUTSIDE;
        let inner = HEAD + 0x2000;
        let stack_base = 0x30_0000u32;
        let stack = stack_base + 0x1000;
        memory.map(outer, 0x8000, READ | WRITE).unwrap();
        memory.map(stack_base, 0x2000, READ | WRITE).unwrap();

        // Outer non-loop caller pushes return address on the shadow stack
        // while calling a distant inner loop: mov edx, inner; call edx; int3.
        let mut caller = vec![0xba];
        caller.extend_from_slice(&inner.to_le_bytes());
        caller.extend_from_slice(&[0xff, 0xd2, 0xcc]);
        let stop = outer + caller.len() as u32 - 1;
        memory.write(outer, &caller).unwrap();

        // Inner loop: add eax, 1; dec ecx; jne inner; ret.
        let callee = [0x83, 0xc0, 0x01, 0x49, 0x75, 0xfa, 0xc3];
        memory.write(inner, &callee).unwrap();
        memory.protect(outer, 0x8000, READ | EXEC).unwrap();

        native.observe_stop(stop);
        native.first_visits = false;
        native.promotion = 1;
        native.set_computation_offer(true, None);

        let trips = 600_000u32;
        let mut state = cpu(outer, stack, trips);

        let mut budget_exits = 0u32;
        let mut settled_exits = 0u32;
        let mut settled = None;
        while state.eip != stop {
            let run = native
                .run(&mut state, &mut memory, stop, SLICE, std::ptr::null_mut())
                .unwrap()
                .unwrap();
            if run.exit == Exit::Dispatch && state.eip != stop {
                budget_exits += 1;
                if let Some((units, decodes, promotions)) = settled {
                    settled_exits += 1;
                    assert_eq!(native.front_units, units);
                    assert_eq!(native.translation_decodes(), decodes);
                    assert_eq!(native.diagnostics.promotions, promotions);
                }
            }
            // Wait until the inner loop is promoted and any resident discovery settles.
            if settled.is_none() && budget_exits >= 4 && native.plans.promoted(inner) {
                native.install_optimized(true);
                settled = Some((
                    native.front_units,
                    native.translation_decodes(),
                    native.diagnostics.promotions,
                ));
            }
            assert!(budget_exits < 200, "inner loop failed to finish");
        }

        assert!(settled.is_some(), "inner loop settled after promotion");
        assert!(
            settled_exits >= 20,
            "expected >= 20 settled budget exits, got {settled_exits}"
        );
        assert_eq!(state.regs[0], 0x5a5a_5a5au32.wrapping_add(trips));
        assert_eq!(state.regs[1], 0);
    }

    // spec: A64-OPT-2, A64-OPT-9
    #[test]
    fn domain_guard_miss_keeps_profitable_specialization_and_refuses_unprofitable_without_touching_plain_sites()
     {
        // HEAD:
        //   fld qword ptr [esp+0x20]    ; dd 44 24 20
        //   fmul st(0), st(1)           ; d8 c9
        //   fadd dword ptr [esp+0x28]   ; d8 44 24 28
        //   fistp dword ptr [esp+0x10]  ; db 5c 24 10
        //   mov eax, dword ptr [esp+0x10] ; 8b 44 24 10
        //   mov dword ptr [edi+edx*4], eax ; 89 04 97
        //   fadd st(0), st(1)           ; d8 c1
        //   inc edx                     ; 42
        //   cmp edx, ebx                ; 39 da
        //   jl HEAD                     ; 7c e4
        //   int3                        ; cc
        let body: &[u8] = &[
            0xdd, 0x44, 0x24, 0x20, 0xd8, 0xc9, 0xd8, 0x44, 0x24, 0x28, 0xdb, 0x5c, 0x24, 0x10,
            0x8b, 0x44, 0x24, 0x10, 0x89, 0x04, 0x97, 0xd8, 0xc1, 0x42, 0x39, 0xda, 0x7c, 0xe4,
            0xcc,
        ];

        let make_cpu = |eip: u32, cols: u32| {
            let mut state = resident_cpu(eip, 1);
            state.regs[2] = 0; // edx = 0
            state.regs[3] = cols; // ebx = cols
            state.regs[4] = OUTPUT; // esp
            state.regs[7] = OUTPUT + 0x1000; // edi
            state.x87.control = 0x023f;
            state.x87.status = 0x20;
            state.x87.push(adv_cpu_core::floating::fast::extended(0.25));
            state.x87.push(adv_cpu_core::floating::fast::extended(0.0));
            state
        };
        let write_frame = |memory: &mut Memory, slope: f64, base: f32| {
            memory.write(OUTPUT + 0x20, &slope.to_le_bytes()).unwrap();
            memory.write(OUTPUT + 0x28, &base.to_le_bytes()).unwrap();
        };
        let read_i32s = |memory: &Memory, cols: u32| -> Vec<i32> {
            memory
                .read(OUTPUT + 0x1000, cols as usize * 4)
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| i32::from_le_bytes(*c))
                .collect()
        };

        let run_to_stop =
            |native: &mut Native, memory: &mut Memory, stop: u32, state: &mut CpuState| {
                let mut steps = 0;
                while state.eip != stop {
                    let run = enter(native, memory, stop, state);
                    assert_eq!(run.exit, Exit::Dispatch);
                    steps += 1;
                    assert!(steps <= 8, "stuck at eip={:#x}", state.eip);
                }
            };

        // Case 1: Profitable specialization settles through real probation,
        // archives in-domain work, and survives rare out-of-domain misses
        // without triggering Validation cold exits, cut_pays, or refusal.
        {
            let (mut memory, mut native, stop) = resident_loop(body);
            native.count_resident_entries = true;
            write_frame(&mut memory, 4.0, 10.0);
            let at = make_cpu(HEAD, 16);
            native
                .translate(
                    &mut memory,
                    HEAD,
                    crate::facts::Key::read(&at, crate::facts::ALL),
                )
                .unwrap();
            native.discover(&mut memory, HEAD, HEAD, at);
            native.install_optimized(true);
            let version = &native.code.resident(HEAD).unwrap().versions[0];
            // The range guard, then the one for the frame.
            assert_eq!(version.domain_guards.len(), 2);
            assert!(!version.plain_sites.is_empty());
            assert!(
                native.plans.resident(HEAD).unwrap().probation[0].is_some(),
                "real discovery should start probation"
            );

            // Warm up in-domain calls past probation so finish_probation archives
            // profitable in-domain iteration savings into domain_history.
            for _ in 0..plan::PROBATION + 4 {
                let mut state = make_cpu(OUTSIDE, 16);
                run_to_stop(&mut native, &mut memory, stop, &mut state);
                let got = read_i32s(&memory, 16);
                let want: Vec<i32> = (0..16).map(|i| 10 + i).collect();
                assert_eq!(got, want);
            }
            assert!(
                native.plans.resident(HEAD).unwrap().probation[0].is_none(),
                "probation should have settled as profitable"
            );
            assert!(
                native.plans.resident(HEAD).unwrap().domain_history[0].1 >= 256 * 16,
                "expected archived in-domain iterations"
            );
            assert_eq!(native.diagnostics.resident_cold_exits, 0);
            assert_eq!(native.diagnostics.resident_domain_guard_misses, 0);

            // Trigger rare out-of-domain misses (bound(y) = 2e9 * 2 + 10 > 2.147e9)
            // enough times to hit DOMAIN_MISS_SAMPLE and evaluate profitability.
            write_frame(&mut memory, 2_000_000_000.0, 10.0);
            for _ in 0..crate::policy::resident::DOMAIN_MISS_SAMPLE {
                let mut state = make_cpu(OUTSIDE, 4);
                run_to_stop(&mut native, &mut memory, stop, &mut state);
                assert_eq!(
                    read_i32s(&memory, 4),
                    vec![10, 500_000_010, 1_000_000_010, 1_500_000_010]
                );
            }
            assert_eq!(
                native.diagnostics.resident_cold_exits, 0,
                "domain guard miss must never be attributed as ResidentCold::Validation"
            );
            assert!(
                native.diagnostics.resident_domain_guard_misses >= 1,
                "expected sampled PlanEvent::DomainGuardMiss"
            );
            assert_eq!(
                native.diagnostics.resident_domain_guard_refusals, 0,
                "profitable specialization must not be withdrawn by rare misses"
            );
            assert!(
                native
                    .plans
                    .resident(HEAD)
                    .unwrap()
                    .refused_domains
                    .is_empty()
            );
            assert!(native.code.resident(HEAD).unwrap().versions[0].enabled);
        }

        // Case 2: Repeated unprofitable out-of-domain misses refuse ONLY the
        // numerical domain guard while leaving plain_sites intact, and rebuild
        // without domain guards.
        {
            let (mut memory, mut native, stop) = resident_loop(body);
            native.count_resident_entries = true;
            write_frame(&mut memory, 4.0, 10.0);
            assert!(native.force_resident_at(&mut memory, make_cpu(HEAD, 16)));
            let guard_id = native.code.resident(HEAD).unwrap().versions[0].domain_guards[0];
            let initial_plain = native.code.resident(HEAD).unwrap().versions[0]
                .plain_sites
                .clone();
            assert!(!initial_plain.is_empty());

            // Run only out-of-domain calls so cumulative profitability is negative.
            write_frame(&mut memory, 2_000_000_000.0, 10.0);
            for _ in 0..crate::policy::resident::DOMAIN_MISS_SAMPLE {
                let mut state = make_cpu(OUTSIDE, 4);
                run_to_stop(&mut native, &mut memory, stop, &mut state);
                assert_eq!(
                    read_i32s(&memory, 4),
                    vec![10, 500_000_010, 1_000_000_010, 1_500_000_010]
                );
            }
            native.install_optimized(true);

            assert_eq!(native.diagnostics.resident_cold_exits, 0);
            assert!(native.diagnostics.resident_domain_guard_misses >= 1);
            assert!(native.diagnostics.resident_domain_guard_refusals >= 1);
            let plan = native.plans.resident(HEAD).unwrap();
            assert!(plan.refused_domains.contains(&guard_id));
            assert!(
                plan.refused.is_empty(),
                "domain guard refusal must not touch plain_sites refusal set"
            );
            let rebuilt = native
                .code
                .resident(HEAD)
                .unwrap()
                .versions
                .iter()
                .find(|v| v.enabled)
                .expect("rebuilt enabled general resident version");
            assert!(!rebuilt.domain_guards.contains(&guard_id));
            assert_eq!(rebuilt.plain_sites, initial_plain);

            // Both out-of-domain and in-domain calls run cleanly on the rebuilt form.
            let mut state = make_cpu(OUTSIDE, 4);
            run_to_stop(&mut native, &mut memory, stop, &mut state);
            assert_eq!(
                read_i32s(&memory, 4),
                vec![10, 500_000_010, 1_000_000_010, 1_500_000_010]
            );
            write_frame(&mut memory, 4.0, 10.0);
            let mut state = make_cpu(OUTSIDE, 16);
            run_to_stop(&mut native, &mut memory, stop, &mut state);
            let want: Vec<i32> = (0..16).map(|i| 10 + i).collect();
            assert_eq!(read_i32s(&memory, 16), want);
            assert_eq!(native.diagnostics.resident_cold_exits, 0);
        }
    }

    // spec: A64-CTL-10
    #[test]
    fn same_page_invalidation_keeps_untouched_cache_lines() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        let first = HEAD;
        let second = HEAD + 0x100;
        let stop_a = first + 2;
        let stop_b = second + 2;
        memory.map(HEAD, 0x1000, READ | WRITE).unwrap();
        // Two independent units on different 64-byte lines of the same page:
        // inc eax; inc eax; int3
        memory.write(first, &[0x40, 0x40, 0xcc]).unwrap();
        memory.write(second, &[0x40, 0x40, 0xcc]).unwrap();
        memory.protect(HEAD, 0x1000, READ | WRITE | EXEC).unwrap();
        native.observe_stop(stop_a);
        native.observe_stop(stop_b);

        for (entry, stop) in [(first, stop_a), (second, stop_b)] {
            let mut state = cpu(entry, 0x8000, 0);
            native
                .run(&mut state, &mut memory, stop, SLICE, std::ptr::null_mut())
                .unwrap()
                .unwrap();
            assert_eq!(state.eip, stop);
        }
        assert!(native.code.tier1(first).is_some());
        assert!(native.code.tier1(second).is_some());

        // Write more than DIRTY_RANGES times to the first unit's 64-byte line only.
        for i in 0..(adv_cpu_core::memory::DIRTY_RANGES + 16) {
            let byte = if i % 2 == 0 { 0x40 } else { 0x90 };
            memory.write(first, &[byte]).unwrap();
        }
        assert!(memory.dirty_ranges.is_none());
        native.invalidate(&mut memory);
        assert!(native.code.tier1(first).is_none());
        assert!(native.code.tier1(second).is_some());
        assert_eq!(native.diagnostics.dropped_units, 1);
    }

    // spec: A64-TR-3
    #[test]
    fn cold_traces_stop_at_existing_units_and_keep_promoted_loops_whole() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        let entry_a = HEAD;
        let entry_b = HEAD + 8;
        let stop = HEAD + 24;
        memory.map(HEAD, 0x1000, READ | WRITE).unwrap();
        // 24 x `inc eax` followed by `int3`
        let mut code = vec![0x40; 24];
        code.push(0xcc);
        memory.write(entry_a, &code).unwrap();
        memory.protect(HEAD, 0x1000, READ | EXEC).unwrap();
        native.observe_stop(stop);

        // Compile `entry_b` first.
        let mut state_b = cpu(entry_b, 0x8000, 0);
        state_b.regs[0] = 0;
        native
            .run(&mut state_b, &mut memory, stop, SLICE, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(state_b.regs[0], 16);
        assert!(native.code.tier1(entry_b).is_some());

        // Building `entry_a` cold must stop at `entry_b` instead of duplicating all 16 tail ops.
        let cold = native.front_unit(&mut memory, entry_a, false, false, None);
        assert_eq!(cold.trace.len(), 8);
        // Promoted loop builds ignore existing Tier-1 boundaries.
        let promoted = native.front_unit(&mut memory, entry_a, true, false, None);
        assert_eq!(promoted.trace.len(), 24);

        // Running `entry_a` still executes all 24 increments cleanly via direct link to `entry_b`.
        let mut state_a = cpu(entry_a, 0x8000, 0);
        state_a.regs[0] = 0;
        while state_a.eip != stop {
            native
                .run(&mut state_a, &mut memory, stop, SLICE, std::ptr::null_mut())
                .unwrap()
                .unwrap();
        }
        assert_eq!(state_a.regs[0], 24);
    }

    // spec: A64-CTL-1
    #[test]
    fn far_branch_overflow_beyond_cache_limit_is_reported_without_panicking() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        memory.map(HEAD, 0x1000, READ | WRITE).unwrap();
        memory.write(HEAD, &[0x40, 0xcc]).unwrap();
        memory.protect(HEAD, 0x1000, READ | EXEC).unwrap();
        native.observe_stop(HEAD + 1);
        let unit = native.front_unit(&mut memory, HEAD, false, false, None);
        let mut work = compile::Workspace::default();
        work.lower_tier1(
            &unit,
            HEAD,
            &|_| false,
            0,
            native.features,
            native.code.stubs.exit + (128 << 20),
            native.code.stubs,
            true,
            crate::facts::Key::default(),
            0,
        );
        assert!(work.placement().far_overflow);
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn safe_point_relocate_grows_cache_and_preserves_execution_and_fault_recovery() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        let initial_len = native.code.cache.len();
        assert_eq!(initial_len, INITIAL_CACHE_LEN);
        let entry = HEAD;
        let callee = HEAD + 0x40;
        let stop = entry + 12;
        memory.map(HEAD, 0x1000, READ | WRITE).unwrap();
        memory.map(0x30_0000, 0x4000, READ | WRITE).unwrap();
        // call callee; mov eax, [ecx]; int3
        let mut main_code = vec![0xe8];
        let rel = (callee as i32) - (entry as i32 + 5);
        main_code.extend_from_slice(&rel.to_le_bytes());
        main_code.extend_from_slice(&[0x8b, 0x01, 0x90, 0x90, 0x90, 0x90, 0x90, 0xcc]);
        memory.write(entry, &main_code).unwrap();
        // callee: add eax, 7; ret
        memory.write(callee, &[0x83, 0xc0, 0x07, 0xc3]).unwrap();
        memory.protect(HEAD, 0x1000, READ | EXEC).unwrap();
        native.observe_stop(stop);

        // Pin a neighbor lease and request safe-point relocation.
        let _neighbor = Native::new(memory.window_base().unwrap()).unwrap();
        native.want_relocate = true;

        // First run triggers safe-point relocation before translating and faults on unmapped [ecx].
        let mut faulting = cpu(entry, 0x30_1000, 0x90_0000);
        faulting.regs[0] = 10;
        let run = native
            .run(
                &mut faulting,
                &mut memory,
                stop,
                SLICE,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert!(native.code.cache.len() > initial_len);
        assert!(!native.want_relocate);
        assert_eq!(run.exit, Exit::Event(runtime::Event::Replay));
        assert_eq!(faulting.eip, entry + 5);
        assert_eq!(faulting.regs[0], 17);

        // Second run with valid [ecx] completes cleanly on the relocated stubs and cache.
        memory
            .write(0x30_0800, &0x1234_5678u32.to_le_bytes())
            .unwrap();
        let mut ok = cpu(entry, 0x30_1000, 0x30_0800);
        ok.regs[0] = 10;
        while ok.eip != stop {
            native
                .run(&mut ok, &mut memory, stop, SLICE, std::ptr::null_mut())
                .unwrap()
                .unwrap();
        }
        assert_eq!(ok.regs[0], 0x1234_5678);
    }

    // spec: A64-OPT-2
    #[test]
    fn shared_mapping_alias_prevents_cross_store_forwarding() {
        // HEAD:
        //   mov dword ptr [edi], 1          ; c7 07 01 00 00 00
        //   mov dword ptr [edi+0x4000], 2   ; c7 87 00 40 00 00 02 00 00 00
        //   mov eax, dword ptr [edi]        ; 8b 07
        //   dec ecx                         ; 49
        //   jne HEAD                        ; 75 eb
        //   int3                            ; cc
        let body: &[u8] = &[
            0xc7, 0x07, 0x01, 0x00, 0x00, 0x00, 0xc7, 0x87, 0x00, 0x40, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x8b, 0x07, 0x49, 0x75, 0xeb, 0xcc,
        ];
        let (mut memory, mut native, stop) = resident_loop(body);
        native.count_resident_entries = true;
        // Map the same shared backing page at two virtual addresses 0x4000 apart.
        let alias_a = DATA + 0x10_0000;
        let alias_b = alias_a + 0x4000;
        let storage = memory.map_shared_audio(alias_a, 0x1000).unwrap();
        memory
            .map_shared_file(alias_b, 0x1000, storage, READ | WRITE, false)
            .unwrap();

        let mut at = resident_cpu(HEAD, 4);
        at.regs[7] = alias_a;
        assert!(native.force_resident_at(&mut memory, at));

        let mut state = resident_cpu(OUTSIDE, 4);
        state.regs[7] = alias_a;
        let before = native.diagnostics.resident_entries;
        while state.eip != stop {
            enter(&mut native, &mut memory, stop, &mut state);
        }
        assert_eq!(state.eip, stop);
        assert!(native.diagnostics.resident_entries > before);
        assert_eq!(
            state.regs[0], 2,
            "store to aliased view [p+0x4000] must invalidate forwarded [p]"
        );
    }

    // spec: A64-OPT-8, A64-OPT-9
    #[test]
    fn hit_only_domain_guards_are_priced_at_probation_end() {
        // One FMUL -> FADD pair whose binary64 multiplicand needs an ExactF32
        // entry guard (ordinal 1) beside the base range guard (ordinal 0).
        //   HEAD:
        //     fld qword ptr [esp+0x20]       ; dd 44 24 20
        //     fmul st(0), st(1)              ; d8 c9
        //     fadd dword ptr [esp+0x30]      ; d8 44 24 30
        //     fistp dword ptr [esp+0x10]     ; db 5c 24 10
        //     mov eax, dword ptr [esp+0x10]  ; 8b 44 24 10
        //     mov dword ptr [edi+edx*4], eax ; 89 04 97
        //     fadd st(0), st(1)              ; d8 c1
        //     fstp dword ptr [esp+0x18]      ; d9 5c 24 18
        //     fld dword ptr [esp+0x18]       ; d9 44 24 18
        //     inc edx                        ; 42
        //     cmp edx, ebx                   ; 39 da
        //     jl HEAD                        ; 7c dc
        //     int3                           ; cc
        let body: &[u8] = &[
            0xdd, 0x44, 0x24, 0x20, 0xd8, 0xc9, 0xd8, 0x44, 0x24, 0x30, 0xdb, 0x5c, 0x24, 0x10,
            0x8b, 0x44, 0x24, 0x10, 0x89, 0x04, 0x97, 0xd8, 0xc1, 0xd9, 0x5c, 0x24, 0x18, 0xd9,
            0x44, 0x24, 0x18, 0x42, 0x39, 0xda, 0x7c, 0xdc, 0xcc,
        ];
        let make_cpu = |eip: u32, cols: u32| {
            let mut state = resident_cpu(eip, 1);
            state.regs[2] = 0; // edx
            state.regs[3] = cols; // ebx
            state.regs[4] = OUTPUT; // esp
            state.regs[7] = OUTPUT + 0x1000; // edi
            state.x87.control = 0x023f;
            state.x87.status = 0x20;
            state.x87.push(adv_cpu_core::floating::fast::extended(0.25));
            state.x87.push(adv_cpu_core::floating::fast::extended(0.0));
            state
        };
        let run = |cols: u32| {
            let (mut memory, mut native, stop) = resident_loop(body);
            native.count_resident_entries = true;
            memory.write(OUTPUT + 0x20, &4.0f64.to_le_bytes()).unwrap();
            memory.write(OUTPUT + 0x30, &10.0f32.to_le_bytes()).unwrap();
            let at = make_cpu(HEAD, cols);
            native
                .translate(
                    &mut memory,
                    HEAD,
                    crate::facts::Key::read(&at, crate::facts::ALL),
                )
                .unwrap();
            native.discover(&mut memory, HEAD, HEAD, at);
            native.install_optimized(true);
            let version = &native.code.resident(HEAD).unwrap().versions[0];
            assert_eq!(version.domain_guards.len(), 3);
            assert_eq!(version.domain_saved_per_iter[1], 1);
            let fma_guard = version.domain_guards[1];
            for _ in 0..plan::PROBATION + 4 {
                let mut state = make_cpu(OUTSIDE, cols);
                let mut steps = 0;
                while state.eip != stop {
                    assert_eq!(
                        enter(&mut native, &mut memory, stop, &mut state).exit,
                        Exit::Dispatch
                    );
                    steps += 1;
                    assert!(steps <= 8, "stuck at eip={:#x}", state.eip);
                }
                let got: Vec<i32> = memory
                    .read(OUTPUT + 0x1000, cols as usize * 4)
                    .unwrap()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| i32::from_le_bytes(*c))
                    .collect();
                assert_eq!(got, (0..cols as i32).map(|i| 10 + i).collect::<Vec<_>>());
            }
            assert_eq!(native.diagnostics.resident_domain_guard_misses, 0);
            let refused = native
                .plans
                .resident(HEAD)
                .unwrap()
                .refused_domains
                .contains(&fma_guard);
            (
                refused,
                native.plans.resident(HEAD).unwrap().probation[0].is_none(),
            )
        };

        // A long loop amortizes the entry check over many one-word savings.
        let (refused, settled) = run(64);
        assert!(settled, "probation should have settled");
        assert!(!refused, "a single FMA pair pays on a long loop");

        // One iteration per entry never repays the check. The guard never
        // misses, so only the probation window's hit counts can refuse it.
        let (refused, _) = run(1);
        assert!(refused, "a hit-only unprofitable guard must be refused");
    }

    #[test]
    fn domain_guard_misses_and_margin_are_tracked_per_ordinal() {
        // Two-channel PC=53 affine loop emitting two independent Block(0) domain guards:
        // ordinal 0 (base range) and ordinal 1 (ExactF32 for FMA contraction).
        //   HEAD:
        //     fld qword ptr [esp+0x20]         ; dd 44 24 20
        //     fmul st(0), st(1)                ; d8 c9
        //     fadd dword ptr [esp+0x30]        ; d8 44 24 30
        //     fistp dword ptr [esp+0x10]       ; db 5c 24 10
        //     mov eax, dword ptr [esp+0x10]    ; 8b 44 24 10
        //     mov dword ptr [edi+edx*4], eax   ; 89 04 97
        //     fld qword ptr [esp+0x28]         ; dd 44 24 28
        //     fmul st(0), st(1)                ; d8 c9
        //     fadd dword ptr [esp+0x34]        ; d8 44 24 34
        //     fistp dword ptr [esp+0x10]       ; db 5c 24 10
        //     mov eax, dword ptr [esp+0x10]    ; 8b 44 24 10
        //     mov dword ptr [edi+edx*4+0x100], eax ; 89 84 97 00 01 00 00
        //     fadd st(0), st(1)                ; d8 c1
        //     fstp dword ptr [esp+0x18]        ; d9 5c 24 18
        //     fld dword ptr [esp+0x18]         ; d9 44 24 18
        //     inc edx                          ; 42
        //     cmp edx, ebx                     ; 39 da
        //     jl HEAD                          ; 7c c3
        //     int3                             ; cc
        let body: &[u8] = &[
            0xdd, 0x44, 0x24, 0x20, 0xd8, 0xc9, 0xd8, 0x44, 0x24, 0x30, 0xdb, 0x5c, 0x24, 0x10,
            0x8b, 0x44, 0x24, 0x10, 0x89, 0x04, 0x97, 0xdd, 0x44, 0x24, 0x28, 0xd8, 0xc9, 0xd8,
            0x44, 0x24, 0x34, 0xdb, 0x5c, 0x24, 0x10, 0x8b, 0x44, 0x24, 0x10, 0x89, 0x84, 0x97,
            0x00, 0x01, 0x00, 0x00, 0xd8, 0xc1, 0xd9, 0x5c, 0x24, 0x18, 0xd9, 0x44, 0x24, 0x18,
            0x42, 0x39, 0xda, 0x7c, 0xc3, 0xcc,
        ];
        let make_cpu = |eip: u32, cols: u32| {
            let mut state = resident_cpu(eip, 1);
            state.regs[2] = 0; // edx
            state.regs[3] = cols; // ebx
            state.regs[4] = OUTPUT; // esp
            state.regs[7] = OUTPUT + 0x1000; // edi
            state.x87.control = 0x023f;
            state.x87.status = 0x20;
            state.x87.push(adv_cpu_core::floating::fast::extended(0.25));
            state.x87.push(adv_cpu_core::floating::fast::extended(0.0));
            state
        };
        let write_frame = |memory: &mut Memory, s0: f64, s1: f64, b0: f32, b1: f32| {
            memory.write(OUTPUT + 0x20, &s0.to_le_bytes()).unwrap();
            memory.write(OUTPUT + 0x28, &s1.to_le_bytes()).unwrap();
            memory.write(OUTPUT + 0x30, &b0.to_le_bytes()).unwrap();
            memory.write(OUTPUT + 0x34, &b1.to_le_bytes()).unwrap();
        };

        let (mut memory, mut native, stop) = resident_loop(body);
        native.count_resident_entries = true;
        write_frame(&mut memory, 4.0, 2.0, 10.0, 20.0);
        assert!(native.force_resident_at(&mut memory, make_cpu(HEAD, 8)));

        let version = &native.code.resident(HEAD).unwrap().versions[0];
        assert_eq!(version.domain_guards.len(), 3);
        let range_guard = version.domain_guards[0];
        let fma_guard = version.domain_guards[1];
        assert_eq!(version.domain_guard_words.len(), 3);
        assert_eq!(version.domain_saved_per_iter.len(), 3);
        assert!(version.domain_saved_per_iter[0] >= 12);
        assert_eq!(version.domain_saved_per_iter[1], 2);

        // Pass non-binary32 f64 slopes that stay well inside ordinal 0's range
        // window, so ONLY ordinal 1 (ExactF32) misses.
        let non_f32 = f64::from_bits(4.0f64.to_bits() + 1);
        write_frame(&mut memory, non_f32, non_f32, 10.0, 20.0);
        // Run enough misses to cross DOMAIN_MISS_SAMPLE without subsidizing
        // ordinal 1 from ordinal 0's saved_per_iter.
        for _ in 0..crate::policy::resident::DOMAIN_MISS_SAMPLE {
            let mut state = make_cpu(OUTSIDE, 4);
            while state.eip != stop {
                enter(&mut native, &mut memory, stop, &mut state);
            }
        }
        let version = &native.code.resident(HEAD).unwrap().versions[0];
        assert_eq!(
            version.slot.domain_misses[0].get(),
            0,
            "ordinal 1 misses must not pollute ordinal 0 miss count"
        );
        assert!(
            native
                .plans
                .resident(HEAD)
                .unwrap()
                .refused_domains
                .contains(&fma_guard),
            "unprofitable ordinal 1 (ExactF32) must be refused on its own marginal merit"
        );
        assert!(
            !native
                .plans
                .resident(HEAD)
                .unwrap()
                .refused_domains
                .contains(&range_guard),
            "ordinal 0 (base range guard) must remain intact when only ordinal 1 misses"
        );
        assert!(native.region_speculation(HEAD).failures >= 1);
        assert_eq!(native.region_speculation(HEAD).replays, 0);
    }

    #[test]
    fn fp_diagnostics_serialization_and_runtime_hooks() {
        use adv_cpu_core::Engine;

        let cpu = crate::Cpu::new(0x12000, true).unwrap();
        let report = cpu.report_fields();
        for name in [
            "fpcr_writes: 0",
            "fpsr_reads: 0",
            "fpsr_folds: 0",
            "fpsr_isolations: 0",
            "fp_speculation_failures: 0",
            "fp_speculation_replays: 0",
            "fp_replayed_instructions: 0",
            "fp_validation_failures: 0",
            "fp_versions: 0",
            "fp_version_misses: 0",
            "fp_version_joins: 0",
            "fp_opt_spills: 0",
            "fp_opt_vector_spills: 0",
            "fp_opt_spill_cells: 0",
            "fp_fast_completions: 0",
            "fp_vector_strips: 0",
        ] {
            assert!(
                report.contains(name),
                "report_fields missing {name:?} in:\n{report}"
            );
        }

        // Verify Runtime::fp offsets and emitter helpers stay well-formed.
        let mut asm = crate::asm::Asm::new();
        runtime::emit_inc_fp_counter(
            &mut asm,
            runtime::FP_FPSR_ISOLATIONS,
            1,
            crate::encode::Reg::new(16),
        );
        runtime::emit_add_fp_counter(
            &mut asm,
            runtime::FP_FAST_COMPLETIONS,
            crate::encode::Reg::new(3),
            crate::encode::Reg::new(16),
        );
        assert_eq!(asm.finish().len(), 6);

        let mut fp = FpDiagnostics::default();
        fp.absorb_runtime(runtime::FpCounters {
            fpcr_writes: 4,
            fpsr_reads: 3,
            fpsr_folds: 2,
            fpsr_isolations: 5,
            fast_completions: 11,
            vector_strips: 7,
            strip_bails: 2,
            strip_replays: 8,
        });
        assert_eq!(fp.fpcr_writes, 4);
        assert_eq!(fp.fpsr_reads, 3);
        assert_eq!(fp.fpsr_folds, 2);
        assert_eq!(fp.fpsr_isolations, 5);
        assert_eq!(fp.fp_fast_completions, 11);
        assert_eq!(fp.fp_vector_strips, 7);
        assert_eq!(fp.fp_speculation_failures, 2);
        assert_eq!(fp.fp_speculation_replays, 2);
        assert_eq!(fp.fp_replayed_instructions, 8);
        assert_eq!(fp.fp_validation_failures, 2);

        // Per-region speculation entries render in version_diagnostics when enabled.
        let (_, mut native) = native();
        native.code.version_stats = Some(FxHashMap::default());
        native.record_region_speculation(
            0x401000,
            RegionSpeculation {
                failures: 3,
                replays: 2,
                replayed_instructions: 14,
                validation_failures: 1,
            },
        );
        let versions = native.version_diagnostics().unwrap();
        assert!(
            versions.contains(
                "region_speculation 0x00401000=[failures 3, replays 2, replayed_instructions 14, validation_failures 1]"
            ),
            "unexpected version_diagnostics:\n{versions}"
        );
    }

    #[test]
    fn fp_counters_track_fpcr_writes_fpsr_reads_and_folds() {
        const ENTRY: u32 = 0x1_0000;
        let setup_code = |bytes: &[u8]| {
            let (mut memory, mut native) = native();
            native.first_visits = false;
            memory.map(ENTRY, 4096, 7).unwrap();
            memory.write(ENTRY, bytes).unwrap();
            (memory, native)
        };
        let f32_xmm = |v: f32| u128::from(v.to_bits()).to_le_bytes();

        // 1) addss xmm0, xmm1; int3
        //    Under non-default rounding (RC=down, 0x3f80) with PE already set (0x3fa0):
        //    - With FEAT_AFP: Tier-1 lazily syncs FPCR (1 write) + arms FPSR,
        //      and root exit folds FPSR (1 read, 1 fold) + restores FPCR (1 write).
        //    - Without FEAT_AFP: Tier-1 emits `rounded_op` (2 FPCR writes, 0 FPSR reads).
        let (mut memory, mut native) = setup_code(&[0xf3, 0x0f, 0x58, 0xc1, 0xcc]);
        let mut cpu = CpuState {
            eip: ENTRY,
            mxcsr: 0x3fa0, // RC=down, masked, PE=1
            ..CpuState::default()
        };
        cpu.xmm[0] = f32_xmm(1.0);
        cpu.xmm[1] = f32_xmm(0.25);
        enter(&mut native, &mut memory, ENTRY + 4, &mut cpu);
        assert_eq!(native.diagnostics.fp.fpcr_writes, 2);
        let afp = adv_cpu_core::HostFeatures::get().contains(adv_cpu_core::HostFeatures::AFP);
        assert_eq!(native.diagnostics.fp.fpsr_reads, u64::from(afp));
        assert_eq!(native.diagnostics.fp.fpsr_folds, u64::from(afp));

        // 2) Same unit under default rounding (0x1f80) with PE=0 and inexact add
        //    (1.0f32 + 1e-8f32) takes `floating_cold` -> 1 FPSR read + 1 FPSR fold.
        let mut cpu = CpuState {
            eip: ENTRY,
            mxcsr: 0x1f80,
            ..CpuState::default()
        };
        cpu.xmm[0] = f32_xmm(1.0);
        cpu.xmm[1] = f32_xmm(1e-8);
        enter(&mut native, &mut memory, ENTRY + 4, &mut cpu);
        assert_eq!(cpu.mxcsr & 0x20, 0x20, "PE must be folded into MXCSR");
        assert!(native.diagnostics.fp.fpsr_reads >= 1);
        assert!(native.diagnostics.fp.fpsr_folds >= 1);

        // 3) cvttps2dq xmm0, xmm1 with PE=0 -> exercises packed_to_int FPSR path.
        let (mut memory, mut native) = setup_code(&[0xf3, 0x0f, 0x5b, 0xc1, 0xcc]);
        let mut cpu = CpuState {
            eip: ENTRY,
            mxcsr: 0x1f80,
            ..CpuState::default()
        };
        let lanes: [u32; 4] = [
            1.5f32.to_bits(),
            (-2.25f32).to_bits(),
            3.75f32.to_bits(),
            4.0f32.to_bits(),
        ];
        cpu.xmm[1] = lanes
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        enter(&mut native, &mut memory, ENTRY + 4, &mut cpu);
        assert_eq!(cpu.mxcsr & 0x20, 0x20);
        assert!(native.diagnostics.fp.fpsr_reads >= 1);
        assert!(native.diagnostics.fp.fpsr_folds >= 1);
    }

    #[test]
    fn fp_counters_track_versions_misses_and_joins() {
        const ENTRY: u32 = 0x1_0000;
        let (mut memory, mut native) = native();
        native.first_visits = false;
        memory.map(ENTRY, 4096, 7).unwrap();
        // addss xmm0, xmm1; int3 — specialized by MXCSR fact key.
        memory
            .write(ENTRY, &[0xf3, 0x0f, 0x58, 0xc1, 0xcc])
            .unwrap();
        // Run with distinct MXCSR classes (RN, RD, RU, RZ, DAZ) to build
        // CHAIN_LEN versions and trigger a version join on overflow.
        for mxcsr in [0x1fa0u32, 0x3fa0, 0x5fa0, 0x7fa0, 0x1fc0] {
            let mut cpu = CpuState {
                eip: ENTRY,
                mxcsr,
                ..CpuState::default()
            };
            cpu.xmm[0] = u128::from(1.0f32.to_bits()).to_le_bytes();
            cpu.xmm[1] = u128::from(2.0f32.to_bits()).to_le_bytes();
            enter(&mut native, &mut memory, ENTRY + 4, &mut cpu);
        }
        assert!(
            native.diagnostics.fp.fp_versions >= 3,
            "expected multiple versions built: {:?}",
            native.diagnostics.fp
        );
        assert!(
            native.diagnostics.fp.fp_version_misses >= 3,
            "expected version misses: {:?}",
            native.diagnostics.fp
        );
        assert!(
            native.diagnostics.fp.fp_version_joins >= 1,
            "expected chain join after exceeding CHAIN_LEN: {:?}",
            native.diagnostics.fp
        );
    }

    #[test]
    fn fp_counters_track_region_speculation_and_opt_spills() {
        // Simple resident x87 loop:
        //   HEAD:
        //     fld dword ptr [esi]   ; d9 06
        //     fadd st(0), st(1)     ; d8 c1
        //     fstp dword ptr [edi]  ; d9 1f
        //     add esi, 4            ; 83 c6 04
        //     add edi, 4            ; 83 c7 04
        //     dec ecx               ; 49
        //     jnz HEAD              ; 75 f1
        //     int3                  ; cc
        let body: &[u8] = &[
            0xd9, 0x06, 0xd8, 0xc1, 0xd9, 0x1f, 0x83, 0xc6, 0x04, 0x83, 0xc7, 0x04, 0x49, 0x75,
            0xf1, 0xcc,
        ];
        let (mut memory, mut native, stop) = resident_loop(body);
        let input = OUTPUT + 0x400;
        for i in 0..8u32 {
            memory
                .write(input + i * 4, &(i as f32 + 1.0).to_le_bytes())
                .unwrap();
        }
        let make_cpu = |eip: u32, count: u32| {
            let mut state = resident_cpu(eip, count);
            state.regs[6] = input;
            state.regs[7] = OUTPUT;
            state.x87.control = 0x023f;
            state.x87.status = 0x20;
            state.x87.push(adv_cpu_core::floating::fast::extended(1.0));
            state
        };
        assert!(native.force_resident_at(&mut memory, make_cpu(HEAD, 8)));
        assert!(native.diagnostics.fp.fp_versions >= 2);

        // Inject a NaN at index 2 to force a `ResidentCold::Validation` recovery.
        memory
            .write(input + 2 * 4, &0x7fc0_0001u32.to_le_bytes())
            .unwrap();
        let mut state = make_cpu(OUTSIDE, 4);
        let mut steps = 0;
        while state.eip != stop {
            let run = enter(&mut native, &mut memory, stop, &mut state);
            steps += 1;
            if run.exit == Exit::Event(runtime::Event::Fetch)
                || native.region_speculation(HEAD).validation_failures >= 1
            {
                break;
            }
            assert!(steps <= 16, "stuck at {:#x} ({:?})", state.eip, run.exit);
        }
        let region = native.region_speculation(HEAD);
        assert!(region.failures >= 1, "expected region failure: {region:?}");
        assert!(region.replays >= 1, "expected region replay: {region:?}");
        assert!(
            region.validation_failures >= 1,
            "expected validation failure: {region:?}"
        );
        assert!(native.diagnostics.fp.fp_speculation_failures >= region.failures);
        assert!(native.diagnostics.fp.fp_speculation_replays >= region.replays);
        assert!(native.diagnostics.fp.fp_validation_failures >= region.validation_failures);

        // Verify opt register allocator spill counters distinguish real vector spills.
        use crate::translate::opt::ir::{End, FpOp, Func, Head, Op, Source, Type};
        use crate::translate::opt::recovery::{IrRecord, Location};
        let empty_record = |eip: u32| IrRecord {
            eip: eip.into(),
            refund: 0,
            regs: [None; 8],
            eflags: None,
            flag_groups: Vec::new(),
            x87: None,
            xmm: [None; 8],
            mmx: [None; 8],
            mmx_meta: None,
            upper: None,
            frame: Vec::new(),
        };
        let mut func = Func {
            kept: (1 << 24) - 1,
            ..Func::default()
        };
        let entry_rec = func.record(empty_record(HEAD));
        let b = func.block(Some(Head { record: entry_rec }));
        let seed = func.param(b, Type::F64);
        func.entry.push(Source::X87(0));
        // Keep 30 live F64 values simultaneously (exceeds available V registers).
        let mut live = Vec::with_capacity(30);
        for k in 0..30usize {
            let lhs = if k == 0 { seed } else { live[k - 1] };
            let v = func.push(b, Op::Fp(FpOp::Add, lhs, seed, true)).unwrap();
            live.push(v);
        }
        let mut acc = live[0];
        for &v in &live[1..] {
            acc = func.push(b, Op::Fp(FpOp::Add, acc, v, true)).unwrap();
        }
        let bits = func
            .push(
                b,
                Op::Bits {
                    value: acc,
                    to: Type::I64,
                },
            )
            .unwrap();
        let mut exit_rec = empty_record(HEAD + 4);
        exit_rec.eflags = Some(Location::Constant(0));
        exit_rec.frame.push((0, 8, Location::At(bits)));
        let done = func.record(exit_rec);
        func.end(b, End::Exit(done));
        let lowered = opt::back::lower(&func);
        assert!(lowered.spills > 0, "expected allocator spills");
        assert!(
            lowered.vector_spills > 0,
            "expected vector allocator spills"
        );
        assert!(lowered.spill_cells > 0, "expected spill cells");
        native.record_opt_spills(lowered.spills, lowered.vector_spills, lowered.spill_cells);
        assert!(native.diagnostics.fp.fp_opt_spills >= lowered.spills as u64);
        assert!(native.diagnostics.fp.fp_opt_vector_spills >= lowered.vector_spills as u64);
        assert!(native.diagnostics.fp.fp_opt_spill_cells >= lowered.spill_cells as u64);
    }

    // spec: A64-OPT-8 A64A-PLACE-4
    #[test]
    fn install_optimized_budgets_nonblocking_slices_and_drains_on_wait() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.set_async_compilation(true);
        let heads: Vec<u32> = (0..7).map(|i| HEAD + i * 0x100).collect();
        memory.map(HEAD, 0x4000, READ | EXEC).unwrap();
        memory.map(OUTPUT, 0x4000, READ | WRITE).unwrap();
        for &head in &heads {
            memory.write(head, STORE_LOOP).unwrap();
            let mut state = cpu(head, DATA, 8);
            state.regs[7] = OUTPUT;
            native
                .translate(&mut memory, head, crate::facts::Key::default())
                .unwrap();
            native.discover(&mut memory, head, head, state);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while native.compiler.ready_count() < heads.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for background compiles: ready={}",
                native.compiler.ready_count()
            );
            std::thread::yield_now();
        }
        assert_eq!(native.compiler.ready_count(), heads.len());
        native.install_optimized(false);
        let expected_left = heads.len() - crate::policy::resident::MAX_INSTALLS_PER_RUN;
        assert_eq!(native.compiler.ready_count(), expected_left);
        assert_eq!(native.compiler.pending_count(), expected_left);
        let installed = heads
            .iter()
            .filter(|&&h| {
                native
                    .plans
                    .resident(h)
                    .is_some_and(|p| p.pending.is_none())
            })
            .count();
        assert_eq!(installed, crate::policy::resident::MAX_INSTALLS_PER_RUN);

        // Blocking wait drains every remaining ready optimization deterministically.
        native.install_optimized(true);
        assert_eq!(native.compiler.ready_count(), 0);
        assert_eq!(native.compiler.pending_count(), 0);
        assert!(heads.iter().all(|&h| {
            native
                .plans
                .resident(h)
                .is_some_and(|p| p.pending.is_none())
        }));
    }

    // spec: A64-CTL-4 A64-CTL-7 A64-CTL-10 A64-MEM-5 A64-TR-3 A64A-PLACE-3
    #[test]
    fn nested_calls_and_joining_arms_share_the_entry_reservation() {
        for longer in [false, true] {
            let (mut memory, mut native) = native();
            native.first_visits = false;
            let stop = HEAD + 8;
            native.observe_stop(stop);
            // call wrapper; dec ecx; jnz HEAD
            let mut code = vec![0xe8, 27, 0, 0, 0, 0x49, 0x75, 0xf8];
            code.resize(32, 0x90);
            code.extend([0xe8, 27, 0, 0, 0, 0xc3]); // call leaf; ret
            code.resize(64, 0x90);
            // test edx,edx; jnz other; mov eax,[esi]; jmp join; join: ret
            code.extend([0x85, 0xd2, 0x75, 5, 0x8b, 6, 0xeb, 0, 0xc3]);
            if longer {
                code.push(0x42); // inc edx
            }
            code.extend([0x8b, 7, 0xeb, 0xfb - u8::from(longer)]); // mov eax,[edi]; jmp join
            load_code(&mut memory, &code, WRITE);
            memory.map(DATA, 0x4000, READ | WRITE).unwrap();
            let key = crate::facts::Key::default();
            native.translate(&mut memory, HEAD + 64, key).unwrap();
            native.translate(&mut memory, HEAD + 32, key).unwrap();
            let entry = native.translate(&mut memory, HEAD, key).unwrap();
            assert_eq!(entry.retired, 10);
            native.drop_unit(HEAD);
            native.promotion = 0;
            let entry = native.translate(&mut memory, HEAD, key).unwrap();
            let price = 10 + u32::from(longer);
            assert_eq!(entry.retired, price);
            // The entry and latch each emit one SUB x9, x9, #price.
            let sub = sub_imm(X, Reg::new(9), Reg::new(9), 0, false);
            let words = native.compiler.tier1.words();
            assert_eq!(words.iter().filter(|&&w| w & !0x3ffc00 == sub).count(), 2);
            assert_eq!(
                native
                    .compiler
                    .tier1
                    .internal_links()
                    .iter()
                    .filter(|edge| edge.counter.is_some())
                    .count(),
                1
            );
            for arm in [0, 1] {
                let mut state = cpu(HEAD, DATA + 4096, 2);
                state.regs[2] = arm;
                state.regs[6] = DATA;
                state.regs[7] = DATA;
                let run = native
                    .run(&mut state, &mut memory, stop, 1, std::ptr::null_mut())
                    .unwrap()
                    .unwrap();
                assert_eq!(state.eip, HEAD);
                assert_eq!(run.retired, if arm == 0 { 10 } else { price });
                state.regs[7] = 0;
                state.regs[2] = 1;
                let run = enter(&mut native, &mut memory, stop, &mut state);
                assert_eq!(run.exit, Exit::Event(runtime::Event::Replay));
                assert_eq!(state.eip, HEAD + 73 + u32::from(longer));
                assert_eq!(run.retired, 4 + u32::from(longer));
            }
            memory.write(HEAD + 64, &[0x90]).unwrap();
            native.invalidate(&mut memory);
            assert!(native.code.tier1(HEAD).is_none());
        }
    }

    // spec: A64-TR-2 A64-TR-3
    #[test]
    fn translate_caps_eager_main_path_successors() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        let code = HEAD;
        let helper = HEAD + 8 * u32::from(crate::policy::tier1::MAX_DEPTH);
        let targets: Vec<u32> = (0..7).map(|i| HEAD + 0x400 + i * 0x40).collect();
        memory.map(code, 0x4000, READ | EXEC).unwrap();
        memory.map(DATA, 0x4000, READ | WRITE).unwrap();
        let call_rel = |from: u32, to: u32| -> [u8; 5] {
            let rel = to.wrapping_sub(from + 5).to_le_bytes();
            [0xe8, rel[0], rel[1], rel[2], rel[3]]
        };
        // Reach the inline depth limit so each call in helper is a link.
        for from in (code..helper).step_by(8) {
            memory.write(from, &call_rel(from, from + 8)).unwrap();
            memory.write(from + 5, &[0xc3]).unwrap();
        }
        let stop = code + 5;
        native.observe_stop(stop);

        let mut helper_bytes = Vec::new();
        for &target in &targets {
            let at = helper + helper_bytes.len() as u32;
            helper_bytes.extend_from_slice(&call_rel(at, target));
        }
        helper_bytes.push(0xc3);
        memory.write(helper, &helper_bytes).unwrap();
        for &target in &targets {
            // inc eax; ret
            memory.write(target, &[0x40, 0xc3]).unwrap();
        }
        // Pre-translate the last target so we also verify already-translated
        // targets beyond the eager cap stay linked.
        native
            .translate(&mut memory, targets[6], crate::facts::Key::default())
            .unwrap();
        native
            .translate(&mut memory, code, crate::facts::Key::default())
            .unwrap();
        let newly_translated = targets[..6]
            .iter()
            .filter(|&&t| native.code.tier1(t).is_some())
            .count();
        assert_eq!(newly_translated, crate::policy::tier1::MAX_EAGER_SUCCESSORS);
        assert!(native.code.tier1(targets[6]).is_some());

        // Executing from HEAD still runs all 7 callees cleanly to `stop`.
        let mut state = cpu(code, DATA + 0x1000, 0);
        state.regs[0] = 0;
        let run = native
            .run(&mut state, &mut memory, stop, 4096, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(run.exit, Exit::Dispatch);
        assert_eq!(state.eip, stop);
        assert_eq!(state.regs[0], 7);
    }

    // spec: A64A-ROLE-2 A64A-ROLE-4 A64-OPT-1
    #[test]
    fn discover_defers_summaries_and_lowers_relocatable_computation_identically() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.set_async_compilation(true);
        memory.map(HEAD, 0x4000, READ | EXEC).unwrap();
        memory.map(OUTPUT, 0x4000, READ | WRITE).unwrap();
        memory.write(HEAD, STORE_LOOP).unwrap();
        let mut state = cpu(HEAD, DATA, 8);
        state.regs[7] = OUTPUT;
        native
            .translate(&mut memory, HEAD, crate::facts::Key::default())
            .unwrap();
        native.discover(&mut memory, HEAD, HEAD, state.clone());
        // Summaries were NOT built synchronously on the execution thread.
        let site_unit = Arc::clone(native.code.resident(HEAD).unwrap().unit.as_ref().unwrap());
        assert!(site_unit.trace.x86.is_empty());

        native.install_optimized(true);
        let job = native.worker_jobs.get(&HEAD).expect("compiled worker job");
        assert_eq!(job.unit.trace.x86.len(), job.unit.trace.insts.len());
        assert!(job.unit.trace.x86.iter().all(Option::is_some));

        // Relocatable lowering + placement fixup matches direct lowering word-for-word.
        let mut reloc_code = crate::translate::jit::Code::default();
        let mut reloc = compile::lower_computation_relocatable(
            &job.unit,
            &mut reloc_code,
            HEAD,
            native.features,
            (
                state.x87.control,
                state.x87.status & 0x20 != 0,
                Some(&job.proof),
            ),
        )
        .expect("relocatable computation");
        let at = native.code.next();
        let mut direct_code = crate::translate::jit::Code::default();
        let direct = compile::lower_computation(
            &job.unit,
            &mut direct_code,
            HEAD,
            native.features,
            at,
            native.code.stubs,
            (
                state.x87.control,
                state.x87.status & 0x20 != 0,
                Some(&job.proof),
            ),
        )
        .expect("direct computation");
        let direct_words = direct.words.to_vec();
        let direct_sites = direct.sites.to_vec();
        let direct_marks = direct.marks.to_vec();
        let placed = native
            .code
            .place_worker_relocatable(&mut reloc.words, &reloc.far, &reloc.sites)
            .expect("place relocatable");
        assert_eq!(placed.entry, at);
        assert_eq!(reloc.words, direct_words);
        assert_eq!(reloc.sites, direct_sites);
        assert_eq!(reloc.marks, direct_marks);
    }

    // spec: A64-CTL-5 A64-CTL-6
    #[test]
    fn targeted_invalidation_clears_only_discarded_indirect_slot() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        let a = 0x1_0000u32;
        let b = 0x2_0000u32;
        assert_ne!(runtime::table_slot(a), runtime::table_slot(b));
        memory.map(a, 0x4000, READ | WRITE | EXEC).unwrap();
        memory.map(b, 0x4000, READ | WRITE | EXEC).unwrap();
        memory.write(a, &[0x40, 0xc3]).unwrap();
        memory.write(b, &[0x40, 0xc3]).unwrap();
        let ua = native
            .translate(&mut memory, a, crate::facts::Key::default())
            .unwrap()
            .unit;
        let ub = native
            .translate(&mut memory, b, crate::facts::Key::default())
            .unwrap()
            .unit;
        native.code.publish_indirect(a, ua);
        native.code.publish_indirect(b, ub);
        // Simulate a non-empty shadow stack.
        native.runtime.shadow = native.runtime.shadow_top - 16;
        let invalidations = native.diagnostics.global_invalidations;

        // Writing watched code at `a` invalidates only `a`'s indirect slot and resets shadow stack.
        memory.write(a, &[0x90]).unwrap();
        native.invalidate(&mut memory);
        assert_eq!(native.code.table[runtime::table_slot(a)], EMPTY);
        assert_eq!(
            native.code.table[runtime::table_slot(b)],
            [u64::from(b), ub as u64]
        );
        assert_eq!(native.runtime.shadow, native.runtime.shadow_top);
        assert_eq!(native.diagnostics.global_invalidations, invalidations);
    }

    // spec: A64-CTL-6
    #[test]
    fn two_way_indirect_table_survives_set_collisions_and_clears_on_write_and_flush() {
        use adv_cpu_core::memory::EXEC;

        let (mut memory, mut native) = native();
        native.first_visits = false;
        native.count_resident_entries = true;

        // Two distinct guest pages that hash to the exact same 2-way set:
        // (0x1_0000 ^ (0x1_0000 >> 15)) & 0x7fff == 2
        // (0x1_8001 ^ (0x1_8001 >> 15)) & 0x7fff == (1 ^ 3) == 2
        let a = 0x1_0000u32;
        let b = 0x1_8001u32;
        let caller = 0x2_0000u32;
        let stop = 0x2_0020u32;
        assert_eq!(runtime::table_set(a), runtime::table_set(b));
        assert_eq!(runtime::table_slot(a), runtime::table_slot(b));
        assert_ne!(runtime::table_set(caller), runtime::table_set(a));

        memory.map(a, 0x4000, READ | WRITE | EXEC).unwrap();
        memory
            .map(b & !0x3fff, 0x4000, READ | WRITE | EXEC)
            .unwrap();
        memory.map(caller, 0x4000, READ | WRITE | EXEC).unwrap();
        // Target A: add eax, 1; ret
        memory.write(a, &[0x83, 0xc0, 0x01, 0xc3]).unwrap();
        // Target B: add eax, 10; ret
        memory.write(b, &[0x83, 0xc0, 0x0a, 0xc3]).unwrap();
        // Caller loop: call ebx; xchg ebx, edx; dec ecx; jnz loop; nop (stop)
        // 0x20000: ff d3       call ebx
        // 0x20002: 87 da       xchg edx, ebx
        // 0x20004: 49          dec ecx
        // 0x20005: 75 f9       jnz 0x20000
        // 0x20007: e9 14 00 00 00  jmp stop (0x20020)
        memory
            .write(
                caller,
                &[
                    0xff, 0xd3, 0x87, 0xda, 0x49, 0x75, 0xf9, 0xe9, 0x14, 0x00, 0x00, 0x00,
                ],
            )
            .unwrap();
        memory.write(stop, &[0x90]).unwrap();

        // Eager population on translate() places BOTH colliding targets into
        // the two ways of their shared set before any indirect call runs.
        let ua = native
            .translate(&mut memory, a, crate::facts::Key::default())
            .unwrap()
            .unit;
        let ub = native
            .translate(&mut memory, b, crate::facts::Key::default())
            .unwrap()
            .unit;
        assert_eq!(native.code.lookup_indirect(a), Some(ua));
        assert_eq!(native.code.lookup_indirect(b), Some(ub));
        let set_base = runtime::table_slot(a);
        assert_eq!(native.code.table[set_base], [u64::from(a), ua as u64]);
        assert_eq!(native.code.table[set_base + 1], [u64::from(b), ub as u64]);

        // Alternating indirect calls between colliding targets A and B must hit
        // inline in the 2-way table with ZERO `lookup_miss` exits!
        let stack = 0x3_0000u32;
        memory.map(stack, 0x4000, READ | WRITE).unwrap();
        let mut state = CpuState {
            eip: caller,
            regs: [0, 20, b, a, stack + 0x800, 0, 0, 0],
            ..CpuState::default()
        };
        let misses_before = native
            .diagnostics
            .plan_events
            .get("lookup_miss")
            .copied()
            .unwrap_or(0);
        native.observe_stop(stop);
        let run = native
            .run(&mut state, &mut memory, stop, 10_000, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(state.eip, stop);
        // 10 calls to A (+1) and 10 calls to B (+10).
        assert_eq!(state.regs[0], 110);
        assert!(run.retired > 0);
        let misses_after = native
            .diagnostics
            .plan_events
            .get("lookup_miss")
            .copied()
            .unwrap_or(0);
        assert_eq!(
            misses_after, misses_before,
            "2-way set-associative table + eager placement must incur zero lookup_miss exits on colliding pair"
        );

        // Code write to A clears only A and promotes surviving B into way 0.
        memory.write(a, &[0x90]).unwrap();
        native.invalidate(&mut memory);
        assert_eq!(native.code.lookup_indirect(a), None);
        assert_eq!(native.code.lookup_indirect(b), Some(ub));
        assert_eq!(native.code.table[set_base], [u64::from(b), ub as u64]);
        assert_eq!(native.code.table[set_base + 1], EMPTY);

        // Cache clear empties every way across the entire table.
        native.clear();
        assert_eq!(native.code.lookup_indirect(b), None);
        assert!(native.code.table.iter().all(|entry| *entry == EMPTY));
    }

    // spec: A64-MEM-6 A64-VER-2
    #[test]
    fn mixed_16k_watched_sibling_store_upgrades_to_checked_on_first_fault() {
        use adv_cpu_core::memory::EXEC;

        let mut memory = Memory::window_at_host_size(0, GuestWindow::guest_span(), 16384).unwrap();
        let mut native = Native::new(memory.window_base().unwrap()).unwrap();
        native.first_visits = false;
        // Same 16 KiB host page: 0x1_0000 (code, watched) and 0x1_1000..0x1_4000 (writable data, unwatched).
        let code_page = 0x1_0000u32;
        let sibling_data = 0x1_1000u32;
        memory.map(code_page, 0x1000, READ | WRITE | EXEC).unwrap();
        memory.map(sibling_data, 0x3000, READ | WRITE).unwrap();
        // mov [edi], eax; int3
        memory.write(code_page, &[0x89, 0x07, 0xcc]).unwrap();
        let stop = code_page + 2;
        native.observe_stop(stop);

        // First translate watches `code_page` (write-protecting the whole 16 KiB host page).
        native
            .translate(&mut memory, code_page, crate::facts::Key::default())
            .unwrap();
        assert!(memory.mixed_watched_sibling_store(sibling_data));
        // Data on the watched page itself is NOT a sibling false-sharing store.
        assert!(!memory.mixed_watched_sibling_store(code_page + 0x800));

        let old_unit = native.code.tier1(code_page).unwrap().unit;
        let mut state = cpu(code_page, 0, 0);
        state.regs[0] = 0xdead_beef;
        state.regs[7] = sibling_data;
        let before = native.code.cache.emitted();
        let run = native
            .run(&mut state, &mut memory, stop, 64, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(run.exit, Exit::Event(runtime::Event::Replay));
        // Upgraded immediately on the very first fault instead of waiting for CHECK_AFTER.
        assert_eq!(native.unchecked_faults, 1);
        assert!(native.plans.checked(code_page));
        assert_ne!(native.code.tier1(code_page).unwrap().unit, old_unit);
        assert!(run.translated > 0);
        assert_eq!(run.translated, native.code.cache.emitted() - before);

        // Re-running now executes the checked store through the alias with zero further faults.
        let run2 = native
            .run(&mut state, &mut memory, stop, 64, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(run2.exit, Exit::Dispatch);
        assert_eq!(run2.translated, 0);
        assert_eq!(state.eip, stop);
        assert_eq!(native.unchecked_faults, 1);
        assert_eq!(
            memory.read(sibling_data, 4).unwrap(),
            &0xdead_beefu32.to_le_bytes()
        );
    }

    // spec: A64-CTL-1, A64-CTL-4
    #[test]
    fn hot_tier1_compaction_packs_32bit_working_set_into_hot_arena() {
        use crate::cache::{ArenaKind, HOT_COLD_ARENA};
        use crate::encode::NOP;
        use adv_cpu_core::memory::EXEC;

        let mut memory = Memory::window_at_host_size(0, GuestWindow::guest_span(), 16384).unwrap();
        let mut native = Native::new(memory.window_base().unwrap()).unwrap();
        native.first_visits = false;
        let code_page = 0x1_0000u32;
        let stack_page = 0x2_0000u32;
        memory.map(code_page, 0x4000, READ | EXEC).unwrap();
        memory.map(stack_page, 0x4000, READ | WRITE).unwrap();
        let callee = code_page + 0x100;
        // 75 NOPs consume trace room below `INLINE_ROOM` so `call callee` stays
        // a real inter-unit link rather than being inlined into `head`.
        let mut head = vec![0x90; 75];
        head.extend_from_slice(&[0x83, 0xc0, 0x01, 0xe8]);
        let call_next = code_page + head.len() as u32 + 4;
        head.extend_from_slice(&(callee.wrapping_sub(call_next) as i32).to_le_bytes());
        let stop = call_next;
        head.push(0xcc);
        memory.write(code_page, &head).unwrap();
        memory.write(callee, &[0x83, 0xc0, 0x05, 0xc3]).unwrap();
        native.observe_stop(stop);

        // Place both units initially in Cold and run once.
        let mut state = cpu(code_page, stack_page + 0x800, 0);
        state.regs[0] = 0;
        let run = native
            .run(&mut state, &mut memory, stop, 200, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(run.exit, Exit::Dispatch);
        assert_eq!((state.eip, state.regs[0]), (stop, 6));
        let cold_head = native.code.tier1(code_page).unwrap().unit;
        let cold_callee = native.code.tier1(callee).unwrap().unit;

        // Advance past 2 * HOT_COLD_ARENA so working-set heat sampling activates.
        let pad = vec![NOP; HOT_COLD_ARENA / 2];
        assert!(native.code.cache.append(&pad).is_some());

        // Repeatedly execute short slices (never hitting SLICE budget):
        // working-set sampling must compact both head and callee into ArenaKind::Hot.
        for _ in 0..32 {
            let mut s = cpu(code_page, stack_page + 0x800, 0);
            s.regs[0] = 10;
            let r = native
                .run(&mut s, &mut memory, stop, 200, std::ptr::null_mut())
                .unwrap()
                .unwrap();
            assert_eq!(r.exit, Exit::Dispatch);
            assert_eq!((s.eip, s.regs[0]), (stop, 16));
        }
        assert!(native.compacted_eips.contains(&code_page));
        assert!(native.compacted_eips.contains(&callee));
        assert!(native.compacted_bytes > 0);
        let hot_range = native
            .code
            .cache
            .split_arena_range(ArenaKind::Hot)
            .expect("32-bit hot sub-arena opened");
        assert_eq!(hot_range.start & ((16 << 10) - 1), 0);
        let hot_head = native.code.tier1(code_page).unwrap().unit;
        let hot_callee = native.code.tier1(callee).unwrap().unit;
        assert_ne!(hot_head, cold_head);
        assert_ne!(hot_callee, cold_callee);
        assert!(hot_range.contains(&hot_head));
        assert!(hot_range.contains(&hot_callee));
        assert!(hot_head.abs_diff(hot_callee) < 4096);
    }
}
