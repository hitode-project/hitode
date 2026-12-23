//! Runs worker jobs under an owner-held code and memory lease.
//!
//! The service owns job artifacts, pacing and split execution. The arbiter's
//! offer plan caches positive and negative proof results by the registers,
//! parameter words and mapping generation the proof reads. The service reuses
//! evaluation scratch and checks active leases again before each submission.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use adv_cpu_core::backend::{Completion, Computation, Pace};
use adv_cpu_core::{CpuState, Memory};
use adv_sync::WakeEvent;
use rustc_hash::FxHashMap;

use super::plan::{Arbiter, JobPlan, REOFFER};
#[cfg(test)]
use super::plan::{WAKE_NS, helpers};
use super::plan::{WakeEstimate, rows_per_slice};
use super::store::{self, ACTIVE, Active, FaultCapture, WorkerCode, WorkerFaults, site_at};
use crate::runtime::SCOPE_CELLS;
use crate::runtime::{
    COMPUTATION_SLICE, Enter, ExecutionContext, Exit, Runtime, alias_base, record_branch,
};
use crate::translate::opt::Assumed;
use crate::translate::opt::computation::{Evaluation, Plan, Proof, Range, ScopeCell};
use crate::translate::opt::recovery;
use crate::translate::opt::recovery::{FlagRecipe, Host, Record};
use crate::translate::opt::{back::Lowered, front::Built, ir::Source};

#[derive(Default)]
pub(super) struct Offload {
    pub(super) admission: Admission,
    pub(super) enabled: bool,
    pub(super) worker_retired: u64,
    pub(super) whole_worker_jobs: u64,
    wake: WakeEstimate,
    scratch: ExecuteScratch,
}

#[derive(Default)]
struct AdmissionCache {
    pub generation: Option<(u64, u64)>,
    pub regs: [u32; 8],
    pub words: Vec<(u32, Option<u32>)>,
    pub evaluation: Evaluation,
    pub admitted: bool,
    pub split: Option<Option<Plan>>,
    #[cfg(test)]
    pub evaluations: u32,
}

pub(super) struct WorkerJob<U> {
    pub(super) code: Code,
    pub(super) proof: Proof,
    pub(super) unit: U,
    pub(super) retired: u32,
    pub(super) entry_registers: u8,
}

pub(super) struct ScopedJob<U> {
    pub(super) worker: WorkerJob<U>,
    pub(super) policy: JobPlan,
}

pub(super) type ScopedJobs<U> = FxHashMap<(u32, u8), ScopedJob<U>>;
type JobKey = (u32, Option<u8>);

#[derive(Clone)]
pub(super) struct Code {
    pub placed: WorkerCode,
    pub frame: Arc<[ScopeCell]>,
    pub scoped_mmx: u16,
    pub scoped_gpr: u32,
    /// Checked optimized forms of this job, most recently built first.
    pub optimized: Option<Arc<Optimized>>,
}

/// An optimized form of the same unit (A64-OPT-1).
pub(super) struct Optimized {
    pub code: WorkerCode,
    pub entry: Vec<Source>,
    pub assumed: Assumed,
    pub records: Vec<Record<Host>>,
    pub flags: Vec<FlagRecipe>,
    pub cells: usize,
    previous: Option<Arc<Optimized>>,
}

impl<U> WorkerJob<U> {
    pub(super) fn install<R>(
        &mut self,
        store: &mut store::CodeStore<R>,
        eip: u32,
        built: Built,
        mut lowered: Lowered,
    ) -> bool {
        let Some(placed) =
            store.place_worker_form(&mut lowered.words, lowered.exit, &lowered.sites)
        else {
            return false;
        };
        crate::jit_map::record(
            placed.entry,
            &lowered.words,
            eip,
            self.retired,
            &lowered.marks,
            "a64-opt",
        );
        self.code.optimized = Some(Arc::new(Optimized {
            code: placed,
            entry: built.func.entry,
            assumed: built.assumed,
            records: lowered.records,
            flags: lowered.flags,
            cells: lowered.spill_cells,
            previous: self.code.optimized.take(),
        }));
        true
    }
}

/// MXCSR exception flags, sticky across a loop's blocks.
const MXCSR_FLAGS: u32 = 0x3f;

#[derive(Default)]
struct ExecuteScratch {
    pub params: Vec<u128>,
    pub saved: Vec<u128>,
    pub capture: FaultCapture,
    /// Last `CodeCache::sync_generation` synchronized with `isb` on this thread (A64-CTL-3).
    pub synced_code_generation: u64,
    #[cfg(test)]
    pub isb_count: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub enter: Enter,
    pub opt_enter: Enter,
    pub window: u64,
    pub alias: u64,
    pub fault: usize,
    pub code_generation: u64,
}

struct Task {
    id: u32,
    context: ExecutionContext,
    entry: Entry,
    code: Code,
    once: bool,
    scoped: Option<ScopedBatch>,
    signals: Signals,
    done: SyncSender<Done>,
    wake: Option<WakeEvent>,
}

struct Done {
    completion: Completion<Option<ExecutionContext>>,
    deadline_recall: bool,
    rows: u32,
    scope: Option<Scope>,
    /// Whether the optimized form admitted the entry state, if there is one.
    admitted: Option<bool>,
    fp: crate::runtime::FpCounters,
    speculation: super::RegionSpeculation,
}

struct Scope {
    frame: [u32; SCOPE_CELLS],
    mmx: u16,
    gpr: u32,
    execution: Duration,
}

#[derive(Clone, Copy)]
struct ScopedBatch {
    rows: u32,
    size: Option<u32>,
    sample: bool,
}

impl ScopedBatch {
    fn new(rows: u32, policy: &JobPlan, row_work: u32, sample: bool) -> Self {
        Self {
            rows,
            size: policy
                .price(row_work)
                .map(|(retired, _)| rows_per_slice(retired)),
            sample,
        }
    }
}

const RECALL: u32 = 1;
const OWNER_NEEDED: u32 = 2;
/// The owner's own job also stops for its ordinary work.
const LOCAL: u32 = RECALL | OWNER_NEEDED;

pub(super) struct Notifications {
    pub pending: (Arc<AtomicU32>, u32),
    pub wake: Option<WakeEvent>,
}

#[derive(Clone)]
struct Signals {
    recall: Arc<AtomicU32>,
    pending: (Arc<AtomicU32>, u32),
}

impl Signals {
    fn requested(&self) -> bool {
        self.recall.load(Ordering::Acquire) != 0
            || self.pending.0.load(Ordering::Acquire) & self.pending.1 != 0
    }
}

enum Timing<'a> {
    Whole,
    Block(&'a mut Duration),
    Sample(&'a mut Duration),
}

fn run(
    runtime: &mut Runtime,
    id: u32,
    mut context: ExecutionContext,
    entry: Entry,
    (code, head_exit): (&Code, u32),
    (signals, recall_mask): (&Signals, u32),
    (scratch, timing): (&mut ExecuteScratch, Timing<'_>),
) -> Done {
    runtime.countdown = u64::from(COMPUTATION_SLICE);
    runtime.recall = signals.recall.as_ptr() as u64;
    runtime.recall_mask = recall_mask;
    runtime.computation_pending = signals.pending.0.as_ptr() as u64;
    runtime.computation_pending_mask = signals.pending.1;
    runtime.head_exit = head_exit;
    runtime.deferred = 0;
    if code.scoped_mmx != 0 {
        runtime.scope_written = 0;
    }
    if code.scoped_gpr != 0 {
        runtime.scope_gpr_written = 0;
    }
    let (started, execution) = match timing {
        Timing::Whole => (Some(Instant::now()), None),
        Timing::Block(execution) => (None, Some(execution)),
        Timing::Sample(execution) => (Some(Instant::now()), Some(execution)),
    };
    let cpu = context.cpu_mut();
    cpu.settle_flags();
    // Computation code reads extended registers, never pending pairs.
    if code.optimized.as_deref().is_none_or(|o| o.assumed.mmx)
        || cpu.mmx_mode != 0
        || cpu.x87_pairs.pending != 0
    {
        cpu.refresh_mmx();
    }
    let optimized = admit(code, cpu, entry.alias, &mut scratch.params);
    let (exit, retired, deferred, speculation) =
        execute(runtime, cpu, entry, code, optimized, scratch, execution);
    let fp = runtime.fp.take();
    let elapsed = started.map_or(Duration::ZERO, |at| at.elapsed());
    context.finish_computation(exit);
    Done {
        rows: 0,
        scope: None,
        admitted: code.optimized.as_ref().map(|_| optimized.is_some()),
        fp,
        speculation,
        deadline_recall: (exit == Exit::Recall || deferred)
            && signals.pending.0.load(Ordering::Acquire)
                & signals.pending.1
                & adv_sync::pending::DEADLINE
                != 0,
        completion: Completion {
            id,
            context: Some(context),
            retired,
            optimized: if optimized.is_some() { retired } else { 0 },
            elapsed,
            helpers: Duration::ZERO,
            requires_owner: exit != Exit::Dispatch,
        },
    }
}

/// A submitted scoped batch uses the same latch boundary as a split block.
/// Recall stops the next admission, after the current batch's frame is complete.
fn run_scoped(
    runtime: &mut Runtime,
    id: u32,
    mut context: ExecutionContext,
    entry: Entry,
    (code, batch): (&Code, ScopedBatch),
    signals: &Signals,
    scratch: &mut ExecuteScratch,
) -> Done {
    let quiet = Signals {
        recall: signals.recall.clone(),
        pending: (signals.pending.0.clone(), 0),
    };
    let started = Instant::now();
    let mut execution = Duration::ZERO;
    let (mut retired, mut optimized, mut rows, mut mmx, mut gpr) = (0, 0, 0, 0, 0);
    let mut fp = crate::runtime::FpCounters::default();
    let mut speculation = super::RegionSpeculation::default();
    let mut size = batch.size.unwrap_or(1);
    loop {
        let left = batch.rows - rows;
        let count = size.min(left);
        let head_exit = if count == left { 0 } else { count };
        let mut done = run(
            runtime,
            id,
            context,
            entry,
            (code, head_exit),
            (&quiet, 0),
            (scratch, Timing::Block(&mut execution)),
        );
        retired += done.completion.retired;
        optimized += done.completion.optimized;
        fp.merge(done.fp);
        speculation.merge(done.speculation);
        rows += count;
        mmx |= runtime.scope_written as u16;
        gpr |= runtime.scope_gpr_written;
        if rows == batch.rows || batch.sample || signals.requested() {
            done.completion.retired = retired;
            done.completion.optimized = optimized;
            done.completion.elapsed = started.elapsed();
            done.rows = rows;
            done.fp = fp;
            done.speculation = speculation;
            done.scope = Some(Scope {
                frame: runtime.scope_frame,
                mmx,
                gpr,
                execution,
            });
            return done;
        }
        if rows == 1 && batch.size.is_none() {
            size = rows_per_slice(retired.max(1));
        }
        context = done.completion.context.unwrap();
    }
}

/// Selects an optimized form whose facts hold and fills its entry cells.
fn admit<'a>(
    code: &'a Code,
    cpu: &CpuState,
    alias: u64,
    params: &mut Vec<u128>,
) -> Option<&'a Optimized> {
    std::iter::successors(code.optimized.as_deref(), |form| form.previous.as_deref()).find(|form| {
        // SAFETY: admission granted the frame's ranges.
        crate::translate::opt::admit_into(
            &form.entry,
            &form.assumed,
            cpu,
            params,
            |addr, width| unsafe {
                let mut bytes = [0; 8];
                let at = alias.wrapping_add(u64::from(addr)) as *const u8;
                std::ptr::copy_nonoverlapping(at, bytes.as_mut_ptr(), usize::from(width));
                u64::from_le_bytes(bytes)
            },
        )
    })
}

/// Enters `code`, or `optimized`, its admitted form, on this thread. The
/// caller sets the countdown, recall, head exit and limit fields of
/// `runtime`, and holds the admitted ranges unshared. Returns the exit,
/// with an optimized one resolved to `Recall` or `Dispatch`, and the
/// instructions retired.
fn execute(
    runtime: &mut Runtime,
    cpu: &mut CpuState,
    entry: Entry,
    code: &Code,
    optimized: Option<&Optimized>,
    scratch: &mut ExecuteScratch,
    execution: Option<&mut Duration>,
) -> (Exit, u64, bool, super::RegionSpeculation) {
    let host = |addr: u32| entry.alias.wrapping_add(u64::from(addr)) as *mut u8;
    let entry_esp = cpu.regs[ESP];
    let scoped_mmx = code.scoped_mmx;
    let code = optimized.map_or(&code.placed, |o| &o.code);
    if let Some(o) = optimized {
        if scratch.saved.len() < o.cells {
            scratch.saved.resize(o.cells, 0);
        }
        runtime.opt_params = scratch.params.as_ptr() as u64;
        runtime.recovery.saved = scratch.saved.as_mut_ptr() as u64;
        runtime.recovery.cells = o.cells as u64;
        runtime.recovery.recalled = 0;
    }
    scratch.capture.pc.set(0);
    scratch.capture.second_lane.set(false);
    let faults = WorkerFaults {
        code,
        stub: entry.fault,
        capture: &scratch.capture,
    };
    let countdown = runtime.countdown;
    let planned_head_exit = runtime.head_exit != 0;
    runtime.cpu = cpu;
    runtime.window = entry.window;
    runtime.shadow = entry.alias;
    runtime.completed = 0;
    let previous = ACTIVE.replace(Active::Worker(std::ptr::from_ref(&faults).cast()));
    // SAFETY: the caller retains this code and mapping through the call.
    // The proved form touches only its admitted ranges and this thread's state.
    let (returned, sample) = unsafe {
        // The publisher's ISB does not synchronize the worker's instruction stream;
        // run `isb` once per published code generation on this thread (A64-CTL-3).
        if entry.code_generation == 0 || scratch.synced_code_generation != entry.code_generation {
            std::arch::asm!("isb", options(nostack, preserves_flags));
            scratch.synced_code_generation = entry.code_generation;
            #[cfg(test)]
            {
                scratch.isb_count += 1;
            }
        }
        let target_enter = if optimized.is_some() {
            entry.opt_enter
        } else {
            entry.enter
        };
        let sample = execution.map(|time| (time, Instant::now()));
        (target_enter.run(runtime, code.entry), sample)
    };
    if let Some((time, at)) = sample {
        *time += at.elapsed();
    }
    ACTIVE.set(previous);
    runtime.cpu = std::ptr::null_mut();
    debug_assert_eq!(
        runtime.fpsr_owner,
        crate::runtime::FPSR_CLEAN,
        "worker exit must fold or discard hardware FPSR before merging sticky bits (A64-TR-9, A64F-FP-5)"
    );
    debug_assert_eq!(
        runtime.active_fpcr, runtime.host_fpcr,
        "worker exit must restore host FPCR (A64F-FP-5)"
    );
    let mut exit = Exit::from_raw(returned.reason as u32).expect("computation exit");
    if let Exit::Plan(event @ crate::runtime::PlanEvent::WorkerBranch(kind)) = exit {
        record_branch(
            cpu,
            (returned.reason >> 32) | (u64::from(kind) << 32),
            cpu.eip,
        );
        crate::jit_map::optimized(cpu.eip, format_args!("plan-event\t{}", event.name()));
    }
    // An optimized form may leave with a negative countdown.
    let mut retired = countdown.wrapping_sub(returned.remaining);
    let mut speculation = super::RegionSpeculation::default();
    if exit == Exit::Optimized {
        let o = optimized.expect("optimized entry");
        let recovery = &runtime.recovery;
        let record = &o.records[recovery.record as usize];
        // SAFETY: as above, the frame lies in the leased ranges.
        let (refund, mmx_meta) = recovery::materialize(
            record,
            &recovery.dump,
            &scratch.saved,
            &o.flags,
            cpu,
            |offset, bytes| unsafe {
                let at = host(entry_esp.wrapping_add_signed(offset));
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
            },
        );
        retired = retired.wrapping_sub(u64::from(refund));
        if scoped_mmx != 0 {
            runtime.scope_written = (mmx_meta & 0xff) | (u32::from(mmx_meta & 0x700 != 0) << 8);
        }
        // Every exit but a recall, failures included, continues where the
        // owner dispatches.
        exit = if recovery.recalled != 0 {
            Exit::Recall
        } else if planned_head_exit && runtime.head_exit == 0 {
            Exit::Dispatch
        } else {
            speculation.failures += 1;
            speculation.replays += 1;
            speculation.replayed_instructions += u64::from(refund);
            Exit::Dispatch
        };
    }
    if exit == Exit::Event(crate::runtime::Event::Replay) {
        let site = site_at(&code.sites, faults.capture.pc.get()).expect("faulting site");
        faults.capture.recover(cpu, site);
        retired -= u64::from(site.refund);
    }
    returned.commit_repeat(cpu);
    if optimized.is_none_or(|o| o.assumed.mmx) || cpu.mmx_mode != 0 {
        cpu.refresh_mmx();
    }
    (exit, retired, returned.deferred != 0, speculation)
}

/// How split loops ran, for reports.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SplitCounts {
    pub splits: u64,
    pub scoped: u64,
    pub blocks: u64,
    pub wakes: u64,
    /// Helpers that found no block left to claim.
    pub idle_wakes: u64,
    /// Total time from split setup to drain entry for helpers that claimed a block.
    pub claim_ns: u64,
    /// Guest instructions retired across owner and helper blocks in split jobs.
    pub split_retired: u64,
}

enum Job {
    Whole(Box<Task>),
    Blocks(Arc<Blocks>, SyncSender<Drained>),
    #[cfg(test)]
    Probe(Box<dyn FnOnce() + Send>),
}

/// An admitted head loop split into blocks of consecutive iterations
/// (A64-TR-9). Threads claim blocks in order, so completed blocks are a
/// prefix. Only the last block runs past the loop. A loop that writes its
/// frame runs each thread's blocks on a private copy below ESP.
struct Blocks {
    next: AtomicU32,
    stop: std::sync::atomic::AtomicBool,
    /// Thread indices: the owner is 0.
    threads: AtomicU32,
    count: u32,
    size: u32,
    plan: Plan,
    start: ExecutionContext,
    entry: Entry,
    code: Code,
    signals: Signals,
    submitted: Instant,
}

#[derive(Default)]
struct Drained {
    retired: u64,
    optimized: u64,
    elapsed: Duration,
    execution: Duration,
    sticky: u32,
    blocks: u32,
    /// From split setup to drain entry, even for a helper that arrived late.
    woke_after: Duration,
    /// The last block's completion and its thread.
    last: Option<LastBlock>,
    mmx: MmxJoin,
    gpr: Option<Box<GprJoin>>,
    fp: crate::runtime::FpCounters,
    speculation: super::RegionSpeculation,
}

impl Drained {
    fn merge(&mut self, other: Self) {
        self.blocks += other.blocks;
        self.retired += other.retired;
        self.optimized += other.optimized;
        self.execution += other.execution;
        self.sticky |= other.sticky;
        self.fp.merge(other.fp);
        self.speculation.merge(other.speculation);
        self.mmx.merge(other.mmx);
        if let Some(gpr) = other.gpr {
            if let Some(total) = &mut self.gpr {
                total.merge(&gpr);
            } else {
                self.gpr = Some(gpr);
            }
        }
        if let Some(last) = other.last
            && self
                .last
                .as_ref()
                .is_none_or(|prior| prior.index < last.index)
        {
            self.last = Some(last);
        }
    }

    fn record_scope(&mut self, index: u32, code: &Code, (mmx, gpr): (u16, u32), cpu: &CpuState) {
        if code.scoped_mmx != 0 {
            self.mmx.record(index, code.scoped_mmx & mmx, cpu);
        }
        if code.scoped_gpr != 0 {
            self.gpr
                .get_or_insert_with(Box::default)
                .record(index, gpr, cpu);
        }
    }

    fn publish_scope(
        self,
        code: &Code,
        frame: Option<&[u32; SCOPE_CELLS]>,
        start: &CpuState,
        cpu: &mut CpuState,
        alias: u64,
    ) {
        if let Some(frame) = frame {
            publish_frame(&code.frame, frame, start, alias);
        }
        if code.scoped_mmx != 0 {
            self.mmx.publish(code.scoped_mmx, start, cpu);
        }
        if let Some(gpr) = self.gpr {
            gpr.publish(code.scoped_gpr, start, cpu);
        }
    }
}

/// The latest completed writer of each byte, ordered by block index.
#[derive(Default)]
struct GprJoin {
    bytes: [Option<(u32, u8)>; 32],
}

impl GprJoin {
    fn record(&mut self, index: u32, mask: u32, cpu: &CpuState) {
        for (i, byte) in self.bytes.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                *byte = Some((index, cpu.regs[i / 4].to_le_bytes()[i % 4]));
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        for (at, next) in self.bytes.iter_mut().zip(other.bytes) {
            if let Some((index, _)) = next
                && at.is_none_or(|(prior, _)| prior < index)
            {
                *at = next;
            }
        }
    }

    fn publish(&self, mask: u32, start: &CpuState, cpu: &mut CpuState) {
        for (i, value) in self.bytes.iter().enumerate() {
            if mask & (1 << i) != 0 {
                let shift = (i % 4) * 8;
                let byte = value.map_or(start.regs[i / 4] >> shift, |(_, byte)| u32::from(byte));
                let reg = &mut cpu.regs[i / 4];
                *reg = (*reg & !(0xff << shift)) | ((byte & 0xff) << shift);
            }
        }
    }
}

/// The last block that actually wrote each omitted MMX component.
#[derive(Default)]
struct MmxJoin {
    slots: [Option<(u32, adv_cpu_core::X87Register)>; 8],
    env: Option<(u32, (u8, u16))>,
}

impl MmxJoin {
    fn record(&mut self, index: u32, mask: u16, cpu: &CpuState) {
        for (i, value) in self.slots.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                *value = Some((index, cpu.x87.regs[i]));
            }
        }
        if mask & (1 << 8) != 0 {
            self.env = Some((index, (cpu.x87.top() as u8, cpu.x87.tag)));
        }
    }

    fn merge(&mut self, other: Self) {
        fn latest<T>(at: &mut Option<(u32, T)>, next: Option<(u32, T)>) {
            if let Some((index, _)) = next
                && at.as_ref().is_none_or(|&(first, _)| first < index)
            {
                *at = next;
            }
        }
        for (at, next) in self.slots.iter_mut().zip(other.slots) {
            latest(at, next);
        }
        latest(&mut self.env, other.env);
    }

    fn publish(self, mask: u16, start: &CpuState, cpu: &mut CpuState) {
        for (i, value) in self.slots.into_iter().enumerate() {
            if mask & (1 << i) != 0 {
                cpu.x87.regs[i] = value.map_or(start.x87.regs[i], |(_, value)| value);
            }
        }
        if mask & (1 << 8) != 0 {
            let (top, tag) = self
                .env
                .map_or((start.x87.top() as u8, start.x87.tag), |(_, env)| env);
            cpu.x87.set_top(usize::from(top));
            cpu.x87.tag = tag;
        }
        cpu.refresh_mmx();
    }
}

struct LastBlock {
    index: u32,
    done: Completion<Option<ExecutionContext>>,
    thread: u32,
    frame: [u32; SCOPE_CELLS],
}

pub(super) const ESP: usize = 4;

/// The distance between private frames, in cache lines, which keeps each copy of the span
/// below every byte live at the real frame, including those between ESP and
/// a span that starts above it.
fn frame_stride((lo, hi): (i32, i32)) -> u32 {
    ((hi - lo.min(0)) as u32).next_multiple_of(64)
}

impl Blocks {
    /// The context at the head before outer iteration `first`.
    fn at(&self, first: u32) -> ExecutionContext {
        let mut context = self.start.clone();
        let cpu = context.cpu_mut();
        for (reg, affine) in cpu.regs.iter_mut().zip(self.plan.regs) {
            if let Some((start, step)) = affine {
                *reg = start.wrapping_add(step.wrapping_mul(first));
            }
        }
        context
    }

    fn host(&self, addr: u32) -> *mut u8 {
        self.entry.alias.wrapping_add(u64::from(addr)) as *mut u8
    }

    /// Stores the affine frame dwords before iteration `first` in the frame
    /// at `esp`.
    fn slots(&self, esp: u32, first: u32) {
        for &(offset, start, step) in self.plan.slots.iter().flatten() {
            let value = start.wrapping_add(step.wrapping_mul(first));
            let addr = esp.wrapping_add(offset as u32);
            // SAFETY: admission granted the frame span for writing.
            unsafe { self.host(addr).cast::<u32>().write_unaligned(value) };
        }
    }

    /// Copies the frame span from the frame at `from` to the frame at `to`.
    fn copy(&self, (lo, hi): (i32, i32), from: u32, to: u32) {
        let at = |esp: u32| self.host(esp.wrapping_add(lo as u32));
        // SAFETY: admission granted both spans, which are a stride apart.
        unsafe { std::ptr::copy_nonoverlapping(at(from), at(to), (hi - lo) as usize) };
    }

    /// The context before iteration `first` on thread `thread`'s frame.
    fn enter(&self, first: u32, thread: u32) -> ExecutionContext {
        let mut context = self.at(first);
        if let Some(frame) = self.plan.frame {
            let esp = self.start.cpu().regs[ESP];
            let private = esp.wrapping_sub((thread + 1) * frame_stride(frame));
            self.copy(frame, esp, private);
            self.slots(private, first);
            context.cpu_mut().regs[ESP] = private;
        }
        context
    }

    /// Moves the highest completed block's frame and ESP back to the real frame.
    fn settle(&self, cpu: &mut CpuState, thread: u32) {
        let Some(frame) = self.plan.frame else {
            return;
        };
        let esp = self.start.cpu().regs[ESP];
        let delta = (thread + 1) * frame_stride(frame);
        self.copy(frame, esp.wrapping_sub(delta), esp);
        cpu.regs[ESP] = cpu.regs[ESP].wrapping_add(delta);
    }

    fn drain(&self, runtime: &mut Runtime, scratch: &mut ExecuteScratch) -> Drained {
        let started = Instant::now();
        let thread = self.threads.fetch_add(1, Ordering::Relaxed);
        let mut out = Drained {
            woke_after: started - self.submitted,
            ..Drained::default()
        };
        // A block ignores recalls; a request only ends further claims.
        let quiet = Signals {
            recall: self.signals.recall.clone(),
            pending: (self.signals.pending.0.clone(), 0),
        };
        while !self.stop.load(Ordering::Acquire) {
            if self.signals.requested() {
                self.stop.store(true, Ordering::Release);
                break;
            }
            let index = self.next.fetch_add(1, Ordering::AcqRel);
            if index >= self.count {
                break;
            }
            out.blocks += 1;
            self.run_block(index, thread, runtime, scratch, &quiet, &mut out);
        }
        out.elapsed = started.elapsed();
        out
    }
    fn run_block(
        &self,
        index: u32,
        thread: u32,
        runtime: &mut Runtime,
        scratch: &mut ExecuteScratch,
        quiet: &Signals,
        out: &mut Drained,
    ) {
        let last = index + 1 == self.count;
        let iterations = if last { 0 } else { self.size };
        let context = self.enter(index * self.size, thread);
        let result = run(
            runtime,
            0,
            context,
            self.entry,
            (&self.code, iterations),
            (quiet, 0),
            (scratch, Timing::Block(&mut out.execution)),
        );
        out.fp.merge(result.fp);
        out.speculation.merge(result.speculation);
        let done = result.completion;
        let cpu = done.context.as_ref().expect("block context").cpu();
        assert!(
            last || (!done.requires_owner && cpu.eip == self.start.cpu().eip),
            "a proved block left its iterations"
        );
        out.retired += done.retired;
        out.optimized += done.optimized;
        out.sticky |= cpu.mxcsr & MXCSR_FLAGS;
        out.record_scope(
            index,
            &self.code,
            (runtime.scope_written as u16, runtime.scope_gpr_written),
            cpu,
        );
        out.last = Some(LastBlock {
            index,
            done,
            thread,
            frame: runtime.scope_frame,
        });
    }

    /// Once all claims have drained, publish either the final row or the
    /// prefix that completed before recall, before the owner runs guest code.
    fn finish(&self, id: u32, mut total: Drained) -> (Completion<Option<ExecutionContext>>, u32) {
        let claimed = self.next.load(Ordering::Acquire).min(self.count);
        let iterations = if claimed == self.count {
            self.plan.iterations
        } else {
            claimed * self.size
        };
        let Some(last) = total.last.take() else {
            return (
                Completion {
                    id,
                    context: Some(self.start.clone()),
                    retired: 0,
                    optimized: 0,
                    elapsed: Duration::ZERO,
                    helpers: Duration::ZERO,
                    requires_owner: false,
                },
                0,
            );
        };
        let mut completion = last.done;
        let cpu = completion.context.as_mut().unwrap().cpu_mut();
        self.settle(cpu, last.thread);
        cpu.mxcsr |= total.sticky;
        completion.id = id;
        completion.retired = total.retired;
        completion.optimized = total.optimized;
        total.publish_scope(
            &self.code,
            Some(&last.frame),
            self.start.cpu(),
            cpu,
            self.entry.alias,
        );
        (completion, iterations)
    }
}

#[cfg(target_vendor = "apple")]
fn performance_cores() -> Option<usize> {
    let mut count = 0i32;
    let mut size = std::mem::size_of_val(&count);
    // SAFETY: the output points to a writable int and the name is terminated.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.physicalcpu".as_ptr(),
            (&raw mut count).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && count > 0).then_some(count as usize)
}

#[cfg(any(target_os = "android", target_os = "linux", test))]
fn performance_cores_from_cpu_frequencies(
    cpus: &[(u32, u64)],
    allowed: Option<&[u32]>,
) -> Option<usize> {
    let mut iter = cpus.iter().copied().filter(|&(_, freq)| freq > 0);
    let (_, first) = iter.next()?;
    let (mut min, mut max) = (first, first);
    for (_, freq) in iter {
        min = min.min(freq);
        max = max.max(freq);
    }
    let count = cpus
        .iter()
        .filter(|&&(cpu, freq)| {
            freq > 0 && (min == max || freq > min) && allowed.is_none_or(|mask| mask.contains(&cpu))
        })
        .count();
    (count > 0).then_some(count)
}

/// Read-only query of the calling thread's allowed CPU set (`sched_getaffinity`).
/// Never pins threads or calls `sched_setaffinity` (AND-APP-8).
#[cfg(any(target_os = "android", target_os = "linux"))]
fn allowed_cpus() -> Option<Vec<u32>> {
    // SAFETY: `set` is zero-initialized and passed with its exact byte size to
    // the read-only `sched_getaffinity` query for the calling thread (pid 0).
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        let mut cpus = Vec::new();
        #[allow(clippy::unnecessary_cast)] // usize on Android Bionic, c_int on Linux glibc
        let limit = libc::CPU_SETSIZE as usize;
        for cpu in 0..limit {
            if libc::CPU_ISSET(cpu, &set) {
                cpus.push(cpu as u32);
            }
        }
        (!cpus.is_empty()).then_some(cpus)
    }
}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn performance_cores() -> Option<usize> {
    let cpus: Vec<(u32, u64)> = std::fs::read_dir("/sys/devices/system/cpu")
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let cpu = name.to_str()?.strip_prefix("cpu")?.parse::<u32>().ok()?;
            let path = entry.path().join("cpufreq/cpuinfo_max_freq");
            let freq = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
            Some((cpu, freq))
        })
        .collect();
    let allowed = allowed_cpus();
    performance_cores_from_cpu_frequencies(&cpus, allowed.as_deref())
}

#[cfg(not(any(target_vendor = "apple", target_os = "android", target_os = "linux")))]
fn performance_cores() -> Option<usize> {
    None
}

/// Sizes the offload pool to performance cores without pinning threads
/// (AND-APP-8), avoiding spills onto slow little cores during `Blocks::drain`.
fn worker_limit(parallelism: usize, performance: Option<usize>) -> usize {
    let cores = performance
        .filter(|&p| p > 0)
        .map_or(parallelism, |p| p.min(parallelism));
    cores
        .saturating_sub(1)
        .min(adv_cpu_core::PROCESSORS as usize - 1)
}

struct WorkerSlot {
    send: SyncSender<Job>,
    busy: Arc<AtomicBool>,
}

struct Pool {
    workers: Vec<WorkerSlot>,
    active: Arc<AtomicUsize>,
    limit: usize,
}

impl Pool {
    fn get() -> Option<&'static Self> {
        static POOL: OnceLock<Option<Pool>> = OnceLock::new();
        POOL.get_or_init(Self::new).as_ref()
    }

    fn new() -> Option<Self> {
        let parallelism = std::thread::available_parallelism().ok()?.get();
        let limit = worker_limit(parallelism, performance_cores());
        Self::with_limit(limit)
    }

    fn with_limit(limit: usize) -> Option<Self> {
        if limit == 0 {
            return None;
        }
        let active = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::with_capacity(limit);
        for _ in 0..limit {
            let (send, recv) = sync_channel::<Job>(1);
            let busy = Arc::new(AtomicBool::new(false));
            let worker_busy = busy.clone();
            let active = active.clone();
            if std::thread::Builder::new()
                .name("guest computation".into())
                .spawn(move || {
                    // These jobs produce the same interactive frame as the owner.
                    let _interactive =
                        adv_sync::interactive::enter(adv_sync::interactive::Role::Computation);
                    store::prepare_execution_thread();
                    let mut runtime = Runtime::new(std::ptr::null_mut(), 0);
                    let mut scratch = ExecuteScratch::default();
                    while let Ok(job) = recv.recv() {
                        let task = match job {
                            Job::Whole(task) => *task,
                            Job::Blocks(blocks, done) => {
                                let drained = blocks.drain(&mut runtime, &mut scratch);
                                worker_busy.store(false, Ordering::Release);
                                active.fetch_sub(1, Ordering::Release);
                                let _ = done.send(drained);
                                continue;
                            }
                            #[cfg(test)]
                            Job::Probe(f) => {
                                f();
                                worker_busy.store(false, Ordering::Release);
                                active.fetch_sub(1, Ordering::Release);
                                continue;
                            }
                        };
                        let result = if let Some(batch) = task.scoped {
                            run_scoped(
                                &mut runtime,
                                task.id,
                                task.context,
                                task.entry,
                                (&task.code, batch),
                                &task.signals,
                                &mut scratch,
                            )
                        } else {
                            run(
                                &mut runtime,
                                task.id,
                                task.context,
                                task.entry,
                                (&task.code, u32::from(task.once)),
                                (&task.signals, RECALL),
                                (&mut scratch, Timing::Whole),
                            )
                        };
                        if result.completion.requires_owner {
                            task.signals
                                .recall
                                .fetch_or(OWNER_NEEDED, Ordering::Release);
                        }
                        worker_busy.store(false, Ordering::Release);
                        active.fetch_sub(1, Ordering::Release);
                        let _ = task.done.send(result);
                        if let Some(wake) = task.wake {
                            wake.notify();
                        }
                    }
                })
                .is_ok()
            {
                workers.push(WorkerSlot { send, busy });
            }
        }
        let started = workers.len();
        (started != 0).then_some(Self {
            workers,
            active,
            limit: started,
        })
    }

    fn idle(&self) -> usize {
        self.limit - self.active.load(Ordering::Acquire)
    }

    fn submit(&self, task: Job) -> bool {
        if self
            .active
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |active| {
                (active < self.limit).then_some(active + 1)
            })
            .is_err()
        {
            return false;
        }
        let idx = loop {
            if let Some(idx) = (0..self.limit).find(|&idx| {
                self.workers[idx]
                    .busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            }) {
                break idx;
            }
            std::hint::spin_loop();
        };
        if self.workers[idx].send.try_send(task).is_err() {
            self.workers[idx].busy.store(false, Ordering::Release);
            self.active.fetch_sub(1, Ordering::Release);
            return false;
        }
        true
    }
}

#[inline]
fn granted(memory: &Memory, range: &Range) -> bool {
    let len = range.end.checked_sub(u64::from(range.start));
    len.is_some_and(|len| memory.computation_range(range.start, len as usize, range.write))
}

#[derive(Default)]
pub(super) struct Admission {
    sites: FxHashMap<JobKey, AdmissionCache>,
    spare: Vec<Vec<Range>>,
    pricing: Evaluation,
}

impl Admission {
    pub(super) fn invalidate(&mut self, key: JobKey) {
        self.sites.remove(&key);
    }

    pub(super) fn clear(&mut self) {
        self.sites.clear();
    }

    pub(super) fn split_iterations(
        &mut self,
        proof: &Proof,
        cpu: &CpuState,
        memory: &Memory,
    ) -> Option<u32> {
        self.loop_iterations(proof, cpu, memory, &[])
            .filter(|&n| n >= 2)
    }

    fn loop_iterations(
        &mut self,
        proof: &Proof,
        cpu: &CpuState,
        memory: &Memory,
        active: &[ActiveTask],
    ) -> Option<u32> {
        let alias = alias_base(memory);
        proof.split_iterations(cpu, &mut self.pricing, |addr| {
            parameter(memory, alias, active, addr)
        })
    }

    fn recheck(&mut self, key: JobKey, memory: &Memory, active: &[ActiveTask]) -> bool {
        self.sites[&key]
            .evaluation
            .admitted()
            .iter()
            .all(|range| !conflicts(range, active) && granted(memory, range))
    }

    fn ranges<'a>(
        &'a mut self,
        (key, job): (JobKey, &WorkerJob<impl Sized>),
        cpu: &CpuState,
        memory: &Memory,
        active: &[ActiveTask],
    ) -> Option<&'a [Range]> {
        let cache = self.sites.entry(key).or_default();
        let regs = std::array::from_fn(|i| {
            if job.entry_registers & (1 << i) != 0 {
                cpu.regs[i]
            } else {
                0
            }
        });
        let alias = alias_base(memory);
        let generation = (memory.identity(), memory.map_generation());
        if cache.generation != Some(generation)
            || cache.regs != regs
            || !cache
                .words
                .iter()
                .all(|&(addr, value)| parameter(memory, alias, active, addr) == value)
        {
            #[cfg(test)]
            {
                cache.evaluations += 1;
            }
            cache.generation = Some(generation);
            cache.regs = regs;
            cache.words.clear();
            cache.split = None;
            cache.admitted = job
                .proof
                .evaluate(cpu, &mut cache.evaluation, |addr| {
                    let value = parameter(memory, alias, active, addr);
                    cache.words.push((addr, value));
                    value
                })
                .is_some_and(|ranges| ranges.iter().all(|range| granted(memory, range)));
        }
        let ranges = cache.evaluation.admitted();
        (cache.admitted && ranges.iter().all(|range| !conflicts(range, active))).then_some(ranges)
    }
}

impl Admission {
    /// After `ranges`, the blocks of its head loop, if it splits.
    fn plan(
        &mut self,
        (key, proof): (JobKey, &Proof),
        cpu: &CpuState,
        memory: &Memory,
        active: &[ActiveTask],
    ) -> Option<Plan> {
        let alias = alias_base(memory);
        let cache = self.sites.get_mut(&key).unwrap();
        *cache.split.get_or_insert_with(|| {
            proof.plan(cpu, &mut cache.evaluation, |addr| {
                let value = parameter(memory, alias, active, addr);
                cache.words.push((addr, value));
                value
            })
        })
    }
}

impl Admission {
    /// Whether the evaluated computation may also write `region`, which it
    /// does not otherwise touch.
    fn private(
        &mut self,
        memory: &Memory,
        active: &[ActiveTask],
        region: &Range,
        key: JobKey,
    ) -> bool {
        let admitted = self.sites[&key].evaluation.admitted();
        let overlaps = |other: &Range| {
            u64::from(region.start) < other.end && u64::from(other.start) < region.end
        };
        !admitted.iter().any(overlaps) && !conflicts(region, active) && granted(memory, region)
    }
}

/// One ordinary four-byte parameter cell, after checking active write leases.
#[inline]
fn parameter(memory: &Memory, alias: u64, active: &[ActiveTask], addr: u32) -> Option<u32> {
    let range = Range {
        start: addr,
        end: u64::from(addr) + 4,
        write: false,
    };
    if (!active.is_empty() && conflicts(&range, active)) || !granted(memory, &range) {
        return None;
    }
    // SAFETY: `granted` verified `range` is committed,
    // readable, ordinary non-shared storage within `memory`'s private alias.
    Some(u32::from_le(unsafe {
        std::ptr::read_unaligned(alias.wrapping_add(u64::from(addr)) as *const u32)
    }))
}

struct ActiveTask {
    id: u32,
    entry: JobKey,
    iteration: bool,
    row_work: u32,
    ranges: Vec<Range>,
    start: Option<Box<CpuState>>,
}

fn conflicts(range: &Range, active: &[ActiveTask]) -> bool {
    // Admission allows only the one private reservation. Guest offsets in
    // that reservation cannot alias a different ordinary guest offset.
    active.iter().flat_map(|job| &job.ranges).any(|other| {
        (range.write || other.write)
            && u64::from(range.start) < other.end
            && u64::from(other.start) < range.end
    })
}

pub(super) struct Session<'a, U, R> {
    entry: Entry,
    jobs: &'a FxHashMap<u32, WorkerJob<U>>,
    plans: &'a Arbiter,
    scoped: &'a ScopedJobs<U>,
    code: &'a store::CodeStore<R>,
    memory: &'a Memory,
    admission: &'a mut Admission,
    retired: &'a mut u64,
    worker_retired: &'a mut u64,
    whole_worker_jobs: &'a mut u64,
    forms: &'a mut Option<[u64; 5]>,
    pool: &'static Pool,
    active: Vec<ActiveTask>,
    signals: Signals,
    wake: Option<WakeEvent>,
    send: SyncSender<Done>,
    recv: Receiver<Done>,
    runtime: Runtime,
    pace: Option<Pace>,
    counts: &'a mut SplitCounts,
    fp: &'a mut super::FpDiagnostics,
    region_speculation: &'a mut std::collections::BTreeMap<u32, super::RegionSpeculation>,
    wake_estimate: &'a mut WakeEstimate,
    scratch: &'a mut ExecuteScratch,
    scope_updates: Vec<u32>,
}

impl<'a, U, R> Session<'a, U, R> {
    pub(super) fn new(
        (entry, code): (Entry, &'a store::CodeStore<R>),
        (jobs, scoped, plans): (
            &'a FxHashMap<u32, WorkerJob<U>>,
            &'a ScopedJobs<U>,
            &'a Arbiter,
        ),
        memory: &'a Memory,
        offload: &'a mut Offload,
        (retired, forms): (&'a mut u64, &'a mut Option<[u64; 5]>),
        notifications: Notifications,
        (pace, counts, fp, region_speculation): (
            Option<Pace>,
            &'a mut SplitCounts,
            &'a mut super::FpDiagnostics,
            &'a mut std::collections::BTreeMap<u32, super::RegionSpeculation>,
        ),
    ) -> Option<Self> {
        let pool = Pool::get()?;
        let (send, recv) = sync_channel(pool.limit);
        Some(Self {
            entry,
            jobs,
            plans,
            scoped,
            code,
            memory,
            admission: &mut offload.admission,
            retired,
            worker_retired: &mut offload.worker_retired,
            whole_worker_jobs: &mut offload.whole_worker_jobs,
            forms,
            pool,
            wake: notifications.wake,
            send,
            recv,
            active: Vec::with_capacity(pool.limit),
            signals: Signals {
                recall: Arc::new(AtomicU32::new(0)),
                pending: notifications.pending,
            },
            runtime: Runtime::new(std::ptr::null_mut(), entry.window),
            pace,
            counts,
            fp,
            region_speculation,
            wake_estimate: &mut offload.wake,
            scratch: &mut offload.scratch,
            scope_updates: Vec::new(),
        })
    }

    pub(super) fn take_scope_updates(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.scope_updates)
    }

    fn job(&self, (eip, version): JobKey) -> Option<(&'a WorkerJob<U>, &'a JobPlan)> {
        match version {
            Some(version) => self
                .scoped
                .get(&(eip, version))
                .map(|job| (&job.worker, &job.policy)),
            None => Some((self.jobs.get(&eip)?, self.plans.job(eip).unwrap())),
        }
    }

    fn offer_key(&self, context: &ExecutionContext) -> Option<JobKey> {
        let eip = context.cpu().eip;
        let offer = context.scoped_offer();
        if let Some(offer) = offer {
            let job = self.scoped.get(&(eip, offer.version))?;
            if offer.generation != self.code.generation
                || offer.entry != job.worker.code.placed.entry
                || !self.code.offers_split(eip, usize::from(offer.version))
            {
                return None;
            }
        }
        Some((eip, offer.map(|offer| offer.version)))
    }

    fn prepare(
        &mut self,
        id: u32,
        context: &ExecutionContext,
        key: JobKey,
    ) -> Option<(&'a WorkerJob<U>, &'a JobPlan, &[Range], bool)> {
        let cpu = context.cpu();
        if self.signals.requested() || self.active.iter().any(|job| job.id == id) {
            return None;
        }
        if cpu.eflags & ((1 << 8) | (1 << 16)) != 0 || cpu.rep.is_some() || context.has_resume() {
            return None;
        }
        let (job, policy) = self.job(key)?;
        let iteration = policy.iteration();
        let Some(ranges) = self
            .admission
            .ranges((key, job), cpu, self.memory, &self.active)
        else {
            policy.back_off(REOFFER);
            return None;
        };
        Some((job, policy, ranges, iteration))
    }

    /// Runs the admitted head loop as blocks of about one budget slice, on
    /// the owner and the fewest idle workers that save what the frame's
    /// pace needs of its serial time.
    fn split(
        &mut self,
        id: u32,
        context: &ExecutionContext,
        (key, code, policy): (JobKey, &Code, &JobPlan),
        plan: Plan,
        (retired, ns): (u64, f64),
        pace: Pace,
    ) -> Option<Done> {
        let most = self.pool.idle().min(plan.iterations as usize - 1);
        let choice = super::plan::split_work(
            plan.iterations,
            (retired, ns),
            self.wake_estimate.ns,
            pace,
            most,
        );
        let (helpers, size) = choice.unwrap_or_default();
        crate::jit_map::optimized(
            key.0,
            format_args!(
                "split_price\t{}\t{retired}\t{ns:?}\t{}\t{}\t{}\t{}\t{}\t{most}\t{helpers}\t{size}",
                plan.iterations,
                self.wake_estimate.ns,
                pace.work_ns,
                pace.last_ns,
                pace.saved_ns,
                pace.limit_ns,
            ),
        );
        let Some((helpers, size)) = choice else {
            if most > 0
                && self.wake_estimate.ns > super::plan::WAKE_NS
                && super::plan::split_work(
                    plan.iterations,
                    (retired, ns),
                    super::plan::WAKE_NS,
                    pace,
                    most,
                )
                .is_some()
            {
                self.wake_estimate.on_skipped_split();
            }
            return None;
        };
        let count = plan.iterations.div_ceil(size);
        // Private frames lie below ESP, one stride per thread.
        if let Some(frame) = plan.frame {
            let stride = frame_stride(frame);
            let below = (helpers as u32 + 1) * stride;
            let start = context.cpu().regs[ESP]
                .wrapping_sub(below)
                .wrapping_add(frame.0 as u32);
            let region = Range {
                start,
                end: u64::from(start) + u64::from(below - stride) + (frame.1 - frame.0) as u64,
                write: true,
            };
            if !self
                .admission
                .private(self.memory, &self.active, &region, key)
            {
                return None;
            }
        }
        let started = Instant::now();
        let scoped = policy.scoped;
        let mut start = context.clone();
        start.cpu_mut().settle_flags();
        if code.scoped_mmx != 0 {
            start.cpu_mut().refresh_mmx();
        }
        let blocks = Arc::new(Blocks {
            next: AtomicU32::new(0),
            stop: std::sync::atomic::AtomicBool::new(false),
            threads: AtomicU32::new(0),
            count,
            size,
            plan,
            start,
            entry: self.entry,
            code: code.clone(),
            signals: self.signals.clone(),
            submitted: started,
        });
        let (send, recv) = sync_channel(helpers);
        let submitted = (0..helpers)
            .take_while(|_| {
                (!scoped || self.admission.recheck(key, self.memory, &self.active))
                    && self.pool.submit(Job::Blocks(blocks.clone(), send.clone()))
            })
            .count();
        if submitted == 0 {
            return None;
        }
        let mut total = blocks.drain(&mut self.runtime, self.scratch);
        let mut helped = Duration::ZERO;
        self.counts.splits += 1;
        self.counts.scoped += u64::from(scoped);
        if scoped {
            policy.scope_splits.set(policy.scope_splits.get() + 1);
        }
        self.counts.wakes += submitted as u64;
        let mut wakes = [0u64; adv_cpu_core::PROCESSORS as usize];
        let mut claimed = 0usize;
        let mut earliest = u64::MAX;
        for _ in 0..submitted {
            let drained = recv.recv().expect("block helper");
            let ns = drained.woke_after.as_nanos() as u64;
            if drained.blocks == 0 {
                self.counts.idle_wakes += 1;
                earliest = earliest.min(ns);
            } else {
                self.counts.claim_ns += ns;
                if claimed < wakes.len() {
                    wakes[claimed] = ns;
                    claimed += 1;
                }
            }
            helped += drained.elapsed;
            *self.worker_retired += drained.retired;
            total.merge(drained);
        }
        if claimed > 0 {
            let wakes = &mut wakes[..claimed];
            wakes.sort_unstable();
            self.wake_estimate.record(wakes[claimed / 2]);
        } else if !blocks.stop.load(Ordering::Acquire) {
            // If even the first helper missed every block, ignoring that
            // observation would keep offering the same unprofitable split.
            self.wake_estimate.record(earliest);
        }
        self.counts.blocks += u64::from(total.blocks);
        let execution = total.execution;
        let fp = total.fp;
        let speculation = total.speculation;
        let row_work = context.scoped_offer().map_or(0, |offer| offer.row_work);
        if scoped && claimed > 0 {
            // A recall may complete only a prefix. The entry sensor saw
            // the full offer, so retain its size for future measurements.
            policy.shared(plan.iterations, row_work);
        }
        let (mut completion, iterations) = blocks.finish(id, total);
        self.counts.split_retired += completion.retired;
        completion.elapsed = started.elapsed();
        completion.helpers = helped;
        JobPlan::learn(
            policy,
            &completion,
            iterations,
            row_work,
            execution,
            self.wake_estimate.ns as f64,
        );
        Some(Done {
            completion,
            deadline_recall: blocks.stop.load(Ordering::Acquire),
            admitted: None,
            rows: if scoped { iterations } else { 0 },
            scope: None,
            fp,
            speculation,
        })
    }

    fn account(
        &mut self,
        key: JobKey,
        iteration: bool,
        row_work: u32,
        done: Done,
    ) -> Completion<Option<ExecutionContext>> {
        let (eip, version) = key;
        self.fp.absorb_runtime(done.fp);
        if done.fp.strip_bails != 0 {
            self.region_speculation
                .entry(eip)
                .or_default()
                .merge(super::RegionSpeculation {
                    failures: done.fp.strip_bails,
                    replays: done.fp.strip_bails,
                    replayed_instructions: done.fp.strip_replays,
                    validation_failures: done.fp.strip_bails,
                });
        }
        if done.speculation.failures != 0 || done.speculation.replays != 0 {
            self.fp.record_speculation(done.speculation);
            self.region_speculation
                .entry(eip)
                .or_default()
                .merge(done.speculation);
        }
        if let Some(version) = version {
            self.code.resident(eip).unwrap().versions[usize::from(version)].account_rows(
                done.rows,
                row_work,
                done.completion.retired,
            );
        }
        let (_, policy) = self.job(key).unwrap();
        policy.observe(
            eip,
            iteration,
            done.deadline_recall,
            &done.completion,
            COMPUTATION_SLICE,
        );
        if let Some(admitted) = done.admitted {
            policy.admitted(admitted);
        }
        let retired = done.completion.retired;
        *self.retired += retired;
        if let Some(forms) = self.forms {
            forms[0] += retired;
        }
        done.completion
    }

    fn finish_scope(&mut self, key: JobKey, start: &CpuState, row_work: u32, done: &mut Done) {
        let (job, policy) = self.job(key).unwrap();
        let scope = done.scope.take().unwrap();
        let cpu = done.completion.context.as_mut().unwrap().cpu_mut();
        let mut total = Drained::default();
        total.record_scope(0, &job.code, (scope.mmx, scope.gpr), cpu);
        total.publish_scope(&job.code, Some(&scope.frame), start, cpu, self.entry.alias);
        JobPlan::learn(
            policy,
            &done.completion,
            done.rows,
            row_work,
            scope.execution,
            self.wake_estimate.ns as f64,
        );
        self.scope_updates.push(key.0);
    }

    fn accept(&mut self, mut done: Done) -> Completion<Option<ExecutionContext>> {
        let index = self
            .active
            .iter()
            .position(|job| job.id == done.completion.id)
            .expect("active computation");
        let (key, start) = (self.active[index].entry, self.active[index].start.take());
        if let Some(start) = start {
            self.finish_scope(key, &start, self.active[index].row_work, &mut done);
        }
        let job = self.active.swap_remove(index);
        self.admission.spare.push(job.ranges);
        *self.worker_retired += done.completion.retired;
        if done.completion.retired > 0 {
            *self.whole_worker_jobs += 1;
        }
        self.account(job.entry, job.iteration, job.row_work, done)
    }
}

fn publish_frame(cells: &[ScopeCell], values: &[u32; SCOPE_CELLS], start: &CpuState, alias: u64) {
    for (&ScopeCell { base, offset }, &value) in cells.iter().zip(values) {
        let address = start.regs[usize::from(base)].wrapping_add_signed(offset);
        // SAFETY: the owner still holds the write lease on this dword.
        unsafe { (alias.wrapping_add(u64::from(address)) as *mut u32).write_unaligned(value) };
    }
}

impl<U, R> Computation<Option<ExecutionContext>> for Session<'_, U, R> {
    fn submit(&mut self, id: u32, context: &Option<ExecutionContext>) -> bool {
        let Some(context) = context.as_ref() else {
            return false;
        };
        if self.active.len() == self.pool.limit {
            return false;
        }
        let Some(key) = self.offer_key(context) else {
            return false;
        };
        let mut grant = self.admission.spare.pop().unwrap_or_default();
        grant.clear();
        let Some((job, policy, ranges, iteration)) = self.prepare(id, context, key) else {
            self.admission.spare.push(grant);
            return false;
        };
        grant.extend_from_slice(ranges);
        let row_work = context.scoped_offer().map_or(0, |offer| offer.row_work);
        let scoped = if policy.scoped {
            let Some(plan) =
                self.admission
                    .plan((key, &job.proof), context.cpu(), self.memory, &self.active)
            else {
                self.admission.spare.push(grant);
                return false;
            };
            if policy.needs_sample(plan.iterations, row_work) {
                self.admission.spare.push(grant);
                return false;
            }
            Some(ScopedBatch::new(plan.iterations, policy, row_work, false))
        } else {
            None
        };
        let code = job.code.clone();
        if self.pool.submit(Job::Whole(Box::new(Task {
            id,
            context: context.clone(),
            code,
            once: iteration,
            scoped,
            entry: self.entry,
            signals: self.signals.clone(),
            done: self.send.clone(),
            wake: self.wake.clone(),
        }))) {
            self.active.push(ActiveTask {
                id,
                entry: key,
                iteration,
                row_work,
                ranges: grant,
                start: scoped.map(|_| Box::new(context.cpu().clone())),
            });
            true
        } else {
            self.admission.spare.push(grant);
            false
        }
    }

    fn run_local(
        &mut self,
        id: u32,
        context: &Option<ExecutionContext>,
    ) -> Option<Completion<Option<ExecutionContext>>> {
        let context = context.as_ref()?;
        let key = self.offer_key(context)?;
        let guest_entry = key.0;
        let (job, policy, _, iteration) = self.prepare(id, context, key)?;
        let code = &job.code;
        let plan = if job.proof.splits() {
            self.admission
                .plan((key, &job.proof), context.cpu(), self.memory, &self.active)
        } else {
            None
        };
        let row_work = context.scoped_offer().map_or(0, |offer| offer.row_work);
        if policy.scoped {
            let plan = plan?;
            if !self.active.is_empty()
                || policy.per_iteration.get().is_none()
                || policy.needs_sample(plan.iterations, row_work)
            {
                let mut done = run_scoped(
                    &mut self.runtime,
                    id,
                    context.clone(),
                    self.entry,
                    (
                        code,
                        ScopedBatch::new(plan.iterations, policy, row_work, self.active.is_empty()),
                    ),
                    &self.signals,
                    self.scratch,
                );
                self.finish_scope(key, context.cpu(), row_work, &mut done);
                return Some(self.account(key, false, row_work, done));
            }
        }
        if let Some(plan) = plan
            && let Some(pace) = self.pace
            && let Some(per_iteration) = policy.price(row_work)
            && let Some(done) =
                self.split(id, context, (key, code, policy), plan, per_iteration, pace)
        {
            if policy.scoped {
                self.scope_updates.push(guest_entry);
            }
            return Some(self.account(key, false, row_work, done));
        }
        if policy.scoped {
            return None;
        }
        let mut execution = Duration::ZERO;
        let timing = if plan.is_some() {
            Timing::Sample(&mut execution)
        } else {
            Timing::Whole
        };
        let done = run(
            &mut self.runtime,
            id,
            context.clone(),
            self.entry,
            (code, u32::from(iteration)),
            (&self.signals, LOCAL),
            (self.scratch, timing),
        );
        if let Some(plan) = plan
            && !done.completion.requires_owner
        {
            let end = done.completion.context.as_ref().unwrap().cpu();
            let iterations = if end.eip != guest_entry {
                plan.iterations
            } else if iteration {
                1
            } else if done.deadline_recall {
                // A whole job can return an exact prefix at its head.
                self.admission
                    .loop_iterations(&job.proof, end, self.memory, &self.active)
                    .map_or(0, |left| plan.iterations - left)
            } else {
                0
            };
            JobPlan::learn(
                policy,
                &done.completion,
                iterations,
                0,
                execution,
                self.wake_estimate.ns as f64,
            );
        }
        Some(self.account(key, iteration, row_work, done))
    }

    fn poll(&mut self) -> Option<Completion<Option<ExecutionContext>>> {
        self.recv.try_recv().ok().map(|done| self.accept(done))
    }

    fn wait(&mut self, timeout: Option<Duration>) -> Option<Completion<Option<ExecutionContext>>> {
        if self.active.is_empty() {
            return None;
        }
        let done = match timeout {
            Some(timeout) => self.recv.recv_timeout(timeout).ok()?,
            None => self.recv.recv().ok()?,
        };
        Some(self.accept(done))
    }

    fn recall(&mut self) {
        self.signals.recall.fetch_or(RECALL, Ordering::Release);
    }
}

impl<U, R> Drop for Session<'_, U, R> {
    fn drop(&mut self) {
        self.recall();
        while self.wait(None).is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use adv_cpu_core::memory::{EXEC, READ, WRITE};
    use iced_x86::code_asm::*;

    use super::super::compile::{self, Workspace};
    use super::super::plan::Mode;
    use super::super::store::WorkerCode;
    use super::*;
    use crate::Executor;
    use crate::native::Native;
    use crate::translate;
    use crate::translate::opt::computation::Evaluation;

    const CODE: u32 = 0x1_0000;
    const INPUT: u32 = 0x2_0000;
    const OUTPUT: u32 = 0x4_0000;
    const COUNT: u32 = 40_000;
    const SPACE: u32 = 0x4_0000;

    /// The pool is process-wide: tests that need its workers take turns,
    /// or a parallel test's blocks can fill it.
    fn exclusive_pool() -> std::sync::MutexGuard<'static, ()> {
        static POOL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        POOL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn fixture(a: &mut CodeAssembler) -> (Executor, Native) {
        let words = a.assemble(u64::from(CODE)).unwrap();
        let mut executor = Executor::interpreted_address_space().unwrap();
        let memory = executor.memory_mut();
        memory.map(CODE, 0x4000, READ | WRITE).unwrap();
        memory.write(CODE, &words).unwrap();
        memory.protect(CODE, 0x4000, READ | EXEC).unwrap();
        let mut native = Native::new(memory.window_base().unwrap()).unwrap();
        native.promotion = 0;
        (executor, native)
    }

    fn state(
        executor: &mut Executor,
        eip: u32,
        output: u32,
        count: u32,
    ) -> Option<ExecutionContext> {
        executor.state.eip = eip;
        executor.state.regs[1] = count;
        executor.state.regs[6] = INPUT;
        executor.state.regs[7] = output;
        Some(executor.save_context().unwrap())
    }

    // spec: A64A-PLACE-3 A64-CTL-7 A64-CTL-9 A64-CTL-10 A64-TR-9
    #[test]
    fn disjoint_jobs_keep_their_prefixes_across_recall_and_refill() {
        let _pool = exclusive_pool();
        let mut a = CodeAssembler::new(32).unwrap();
        a.nop().unwrap();
        let mut loop_head = a.create_label();
        a.set_label(&mut loop_head).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(loop_head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let memory = executor.memory_mut();
        // Only the workers use the first source: it is one guest page in
        // a mixed host page on a 16 KiB host.
        memory.map(INPUT, 4096, READ | WRITE | EXEC).unwrap();
        memory.write(INPUT, &0x1234_5678u32.to_le_bytes()).unwrap();
        memory.map(INPUT + 0x4000, 0x4000, READ | WRITE).unwrap();
        memory
            .map(OUTPUT, (SPACE * 3) as usize, READ | WRITE | EXEC)
            .unwrap();
        let head = CODE + 1;
        let mut cpu = adv_cpu_core::CpuState {
            eip: CODE,
            ..Default::default()
        };
        cpu.regs[1] = COUNT;
        cpu.regs[6] = INPUT + 0x4000;
        cpu.regs[7] = OUTPUT + SPACE * 2;
        native.first_visits = false;
        native.observe_stop(stop);
        assert!(native.force_resident(memory, head));
        cpu.eip = head;
        native.set_computation_offer(true, None);
        let entry = native
            .run(&mut cpu, memory, stop, 1 << 16, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(entry.exit, Exit::Computation);
        assert_eq!(entry.retired, 0);
        // The next linked arrival is the next scheduled offer sample.
        native.plans.job(head).unwrap().reoffer.set(1);
        cpu.eip = CODE;
        let incoming = native
            .run(&mut cpu, memory, stop, 1 << 16, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(incoming.exit, Exit::Computation);
        assert_eq!((cpu.eip, incoming.retired), (head, 1));

        let version = &native.code.resident(head).unwrap().versions[0];
        let (probe, entry) = (version.probe, version.entry);
        let bypass = store::branch(probe, entry);
        native.code.cache.patch(probe, bypass);
        assert_eq!(native.code.cache.word(probe), crate::encode::b(20));
        let first = state(&mut executor, head, OUTPUT, COUNT);
        let second = state(&mut executor, head, OUTPUT + SPACE, COUNT);
        let mut retired = 0;
        let mut got = None;
        let notifications = (Arc::new(AtomicU32::new(0)), 0);
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            notifications,
            None,
            &mut |scope| {
                assert!(scope.submit(1, &first));
                assert!(!scope.submit(2, &first));
                let local = scope
                    .run_local(2, &second)
                    .expect("disjoint local computation");
                assert!(!local.requires_owner);
                assert_eq!(local.retired, u64::from(COUNT) * 5);
                assert_eq!(local.context.as_ref().unwrap().cpu().regs[1], 0);
                let worker = scope
                    .wait(Some(Duration::from_secs(5)))
                    .expect("worker completion");
                assert_eq!(worker.id, 1);
                assert_eq!(worker.retired, u64::from(COUNT) * 5);
                assert_eq!(worker.context.as_ref().unwrap().cpu().regs[1], 0);
                got = Some((local, worker));
            },
        );
        let (local, worker) = got.expect("resident pool");
        assert_eq!(retired, local.retired + worker.retired);
        let memory = executor.memory();
        assert_eq!(
            memory.read(OUTPUT + 4 * (COUNT - 1), 4).unwrap(),
            [0x78, 0x56, 0x34, 0x12]
        );
        let local_end = OUTPUT + SPACE + local.retired as u32 / 5 * 4;
        assert_eq!(
            memory.read(local_end - 4, 4).unwrap(),
            [0x78, 0x56, 0x34, 0x12]
        );
        assert_eq!(memory.read(local_end, 4).unwrap(), [0; 4]);

        // With the owner deadline pending, the same local entry finishes the
        // iteration after the first exhausted budget and returns at its head
        // (A64-CTL-8), with the exact completed prefix.
        let local = run(
            &mut Runtime::new(std::ptr::null_mut(), 0),
            3,
            second.unwrap(),
            Entry {
                enter: native.code.enter,
                opt_enter: native.code.opt_enter,
                window: native.runtime.window,
                alias: alias_base(executor.memory()),
                fault: native.code.stubs.fault,
                code_generation: native.code.sync_generation(),
            },
            (&native.worker_jobs.get(&head).unwrap().code, 0),
            (
                &Signals {
                    recall: Arc::new(AtomicU32::new(0)),
                    pending: (
                        Arc::new(AtomicU32::new(adv_sync::pending::DEADLINE)),
                        adv_sync::pending::DEADLINE,
                    ),
                },
                LOCAL,
            ),
            (&mut ExecuteScratch::default(), Timing::Whole),
        )
        .completion;
        assert!(!local.requires_owner);
        assert_eq!(local.retired, u64::from(COMPUTATION_SLICE / 5 * 5 + 5));
        let left = local.context.as_ref().unwrap().cpu().regs[1];
        assert_eq!(u64::from(COUNT - left) * 5, local.retired);

        let memory = executor.memory_mut();
        memory.write(head, &[0xcc]).unwrap();
        native.invalidate(memory);
        assert!(!native.worker_jobs.contains_key(&head));
    }

    // spec: A64-OPT-9, A64-TR-9
    #[test]
    fn scoped_rows_split_under_the_lease_and_match_serial() {
        scoped_split(false, false, false, None);
    }

    // spec: A64-OPT-9
    #[test]
    fn scoped_rows_use_host_frame_cells_and_preserve_guest_bytes() {
        scoped_split(true, false, false, None);
    }

    // spec: A64-OPT-9
    #[test]
    fn scoped_rows_join_the_latest_actual_mmx_writers_before_the_tail() {
        scoped_split(true, true, false, None);
        scoped_split(true, true, true, None);
    }

    // spec: A64-OPT-10, A64-TR-9
    #[test]
    fn scoped_rows_batch_conditional_stores_under_a_sign_latch() {
        scoped_split(false, false, false, Some(0x39));
    }

    const ROW_SLOT: u32 = 0x8_0000;
    const ROW_STACK: u32 = ROW_SLOT + 0x4000;
    const ROW_MISS: u32 = ROW_STACK + 0x4000;
    const ROWS: u32 = 128;

    fn routed_rows() -> (Executor, Native, CpuState, u32, [u32; 3]) {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut row = a.create_label();
        let mut stop = a.create_label();
        a.set_label(&mut row).unwrap();
        a.call(dword_ptr(ebx)).unwrap();
        a.dec(edx).unwrap();
        a.jnz(row).unwrap();
        a.jmp(stop).unwrap();
        let mut targets = [a.create_label(), a.create_label(), a.create_label()];
        let mut inner_heads = [a.create_label(), a.create_label()];
        for (i, target) in targets.iter_mut().enumerate() {
            a.set_label(target).unwrap();
            if i != 0 {
                let inner = &mut inner_heads[i - 1];
                a.mov(ecx, 8).unwrap();
                a.set_label(inner).unwrap();
                a.movq(mm0, qword_ptr(esi)).unwrap();
                a.por(mm0, [mm6, mm7][i - 1]).unwrap();
                a.movntq(qword_ptr(edi), mm0).unwrap();
                a.add(esi, 8).unwrap();
                a.add(edi, 8).unwrap();
                a.dec(ecx).unwrap();
                a.jne(*inner).unwrap();
            }
            a.ret().unwrap();
        }
        a.set_label(&mut stop).unwrap();
        a.int3().unwrap();
        let image = a
            .assemble_options(
                u64::from(CODE),
                iced_x86::BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
            )
            .unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        native.first_visits = false;
        for head in inner_heads {
            native.keep_ordinary(image.label_ip(&head).unwrap() as u32);
        }
        let memory = executor.memory_mut();
        for start in [INPUT, OUTPUT, ROW_SLOT, ROW_STACK] {
            memory.map(start, 0x4000, READ | WRITE).unwrap();
        }
        memory.map_shared_audio(ROW_MISS, 0x4000).unwrap();
        memory.attach().unwrap();
        let mut cpu = CpuState {
            eip: CODE,
            regs: [0, 0, ROWS, ROW_SLOT, ROW_STACK + 0x100, 0, INPUT, OUTPUT],
            ..CpuState::default()
        };
        cpu.x87.regs[6] = adv_cpu_core::X87Register::from_parts(0x1111, 0xffff);
        cpu.x87.regs[7] = adv_cpu_core::X87Register::from_parts(0x2222, 0xffff);
        cpu.refresh_mmx();
        let stop = image.label_ip(&stop).unwrap() as u32;
        native.observe_stop(stop);
        (
            executor,
            native,
            cpu,
            stop,
            targets.map(|label| image.label_ip(&label).unwrap() as u32),
        )
    }

    fn row_run(
        native: &mut Native,
        memory: &mut Memory,
        cpu: &mut CpuState,
        stop: u32,
    ) -> crate::native::Run {
        native
            .run(cpu, memory, stop, 1 << 16, std::ptr::null_mut())
            .unwrap()
            .unwrap()
    }

    // spec: A64-OPT-9
    #[test]
    fn row_alias_refusal_retries_after_the_stream_moves() {
        use crate::policy::proved::{ROW_SAMPLE, RowFailure};

        let (mut executor, mut native, mut start, stop, [_, target, _]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &target.to_le_bytes()).unwrap();
        native.count_resident_entries = true;
        assert!(native.force_resident_at(memory, start.clone()));
        let site = native.code.resident(CODE).unwrap();
        site.row_feedback.as_ref().unwrap().next.set(ROW_SAMPLE);
        assert!(native.code.install_row_retry(CODE));
        let entry = native.code.resident(CODE).unwrap().entry();
        native
            .code
            .repoint_resident_edges(CODE, entry, false, false);
        native.code.sync();

        // The ordinary first row brings the input to the call frame.
        // One row later the moving span has passed it.
        start.regs[6] = start.regs[4] - 16 - 64;
        let run = row_run(&mut native, memory, &mut start, stop);
        assert_eq!((start.eip, run.retired), (stop, 61 * ROWS + 1));
        let version = &native.code.resident(CODE).unwrap().versions[0];
        assert_eq!(version.row_failures()[RowFailure::Alias as usize], 1);
        assert_eq!(native.diagnostics.resident_entries, 1);
    }

    // spec: A64-OPT-8 A64-CTL-10
    #[test]
    fn slot_discovery_watches_only_code_reached_from_an_unchanged_base() {
        let mut a = CodeAssembler::new(32).unwrap();
        a.mov(ebp, esi).unwrap();
        let call = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32;
        a.call(dword_ptr(ebp + 4)).unwrap();
        a.int3().unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        let memory = executor.memory_mut();
        memory.map(INPUT, 0x4000, READ | WRITE | EXEC).unwrap();
        memory.write(INPUT, &[0xc3]).unwrap(); // ret
        let mut regs = [0; 8];
        regs[5] = INPUT + 0x100;
        memory.write(regs[5] + 4, &INPUT.to_le_bytes()).unwrap();

        let unit = native.front_unit(memory, call, true, false, Some(&regs));
        assert!(unit.trace.insts[0].guarded_slot.is_none());
        assert!(!memory.stores_code(INPUT, 1));

        memory.protect(INPUT, 0x4000, READ | EXEC).unwrap();
        let unit = native.front_unit(memory, CODE, true, false, Some(&regs));
        assert!(unit.trace.insts[1].guarded_slot.is_none());
        assert!(!memory.stores_code(INPUT, 1));

        let unit = native.front_unit(memory, call, true, false, Some(&regs));
        assert_eq!(
            unit.trace.insts[0].op,
            translate::front::decode::Op::Call(INPUT)
        );
        assert!(unit.trace.insts[0].guarded_slot.is_some());
        assert!(memory.stores_code(INPUT, 1));
    }

    // spec: A64-OPT-8
    #[test]
    fn slot_discovery_rejects_an_out_of_line_callee() {
        let external = CODE + 0x100;
        let stale = CODE + 0x200;
        let actual = CODE + 0x300;
        let mut a = CodeAssembler::new(32).unwrap();
        a.call(u64::from(external)).unwrap();
        a.call(dword_ptr(eax + 4)).unwrap();
        a.int3().unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        let memory = executor.memory_mut();
        memory.protect(CODE, 0x4000, READ | WRITE).unwrap();
        let mut callee = vec![0xb8];
        callee.extend((INPUT + 0x200).to_le_bytes());
        callee.push(0xc3);
        memory.write(external, &callee).unwrap();
        memory.write(stale, &[0xc3]).unwrap();
        memory.write(actual, &[0xc3]).unwrap();
        memory.protect(CODE, 0x4000, READ | EXEC).unwrap();
        memory.map(INPUT, 0x4000, READ | WRITE).unwrap();
        memory.write(INPUT + 0x104, &stale.to_le_bytes()).unwrap();
        memory.write(INPUT + 0x204, &actual.to_le_bytes()).unwrap();
        native.observe_stop(external);
        let mut regs = [0; 8];
        regs[0] = INPUT + 0x100;
        let unit = native.front_unit(memory, CODE, true, false, Some(&regs));
        let call = &unit.trace.insts[1];
        assert_eq!(call.pc, CODE + 5);
        assert!(
            call.guarded_slot.is_none(),
            "resolved using stale EAX: {:?}",
            call.op
        );
    }

    // spec: A64A-ROLE-2 A64-CTL-10
    #[test]
    fn rebuilding_a_cross_page_unit_keeps_one_reverse_dependency() {
        let destination = CODE + 0x1000;
        let mut a = CodeAssembler::new(32).unwrap();
        a.jmp(u64::from(destination)).unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        let memory = executor.memory_mut();
        memory.protect(CODE, 0x4000, READ | WRITE | EXEC).unwrap();
        for first in [0x90, 0x40, 0x90, 0x40, 0x90] {
            memory.write(destination, &[first, 0xc3]).unwrap();
            native.invalidate(memory);
            let unit = native.front_unit(memory, CODE, false, false, None);
            assert!(unit.code().iter().any(|&(at, _)| at == destination));
        }
        assert_eq!(
            native
                .code
                .pages
                .get(&CODE)
                .unwrap()
                .iter()
                .map(|&(eip, _)| eip)
                .collect::<Vec<_>>(),
            vec![CODE]
        );
    }

    // spec: A64-OPT-8 A64-OPT-14
    #[test]
    fn unpriced_first_target_leaves_the_router_open() {
        let (mut executor, mut native, start, stop, [unpriced, priced, _]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &unpriced.to_le_bytes()).unwrap();
        assert!(!native.force_resident_at(memory, start.clone()));
        assert!(!native.plans.resident(CODE).unwrap().declined());
        assert_eq!(native.plans.resident(CODE).unwrap().row_targets, [unpriced]);

        let mut cpu = start.clone();
        assert_eq!(
            row_run(&mut native, memory, &mut cpu, stop).exit,
            Exit::Dispatch
        );
        assert_eq!((cpu.eip, cpu.regs[2]), (stop, 0));
        let feedback = native
            .code
            .resident(CODE)
            .unwrap()
            .row_feedback
            .as_deref()
            .unwrap();
        assert_eq!(feedback.failures[0].get(), 0);

        memory.write(ROW_SLOT, &priced.to_le_bytes()).unwrap();
        let mut cpu = start.clone();
        assert_eq!(
            row_run(&mut native, memory, &mut cpu, stop).exit,
            Exit::Dispatch
        );
        let versions = &native.code.resident(CODE).unwrap().versions;
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].row_target.unwrap().value, priced);

        memory.write(ROW_SLOT, &unpriced.to_le_bytes()).unwrap();
        let mut cpu = start;
        assert_eq!(
            row_run(&mut native, memory, &mut cpu, stop).exit,
            Exit::Dispatch
        );
        assert_eq!((cpu.eip, cpu.regs[2]), (stop, 0));
        let feedback = native
            .code
            .resident(CODE)
            .unwrap()
            .row_feedback
            .as_deref()
            .unwrap();
        assert_eq!(feedback.failures[0].get(), 1);
    }

    // spec: A64-OPT-8 A64-OPT-9
    #[test]
    fn routed_versions_each_offer_their_own_scoped_job() {
        let (mut executor, mut native, start, stop, [_, first, second]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &first.to_le_bytes()).unwrap();
        assert!(native.force_resident_at(memory, start.clone()));
        memory.write(ROW_SLOT, &second.to_le_bytes()).unwrap();
        row_run(&mut native, memory, &mut start.clone(), stop);
        assert_eq!(native.scoped_jobs.len(), 2);
        native.pace.set(Some(Pace::default()));
        native.set_computation_offer(true, None);
        for (index, target) in [first, second].into_iter().enumerate() {
            let index = index as u8;
            memory.write(ROW_SLOT, &target.to_le_bytes()).unwrap();
            let mut cpu = start.clone();
            let run = row_run(&mut native, memory, &mut cpu, stop);
            assert_eq!(run.exit, Exit::Computation);
            let offer = native.scoped_offer.take().unwrap();
            assert_eq!(offer.version, index);
            assert_eq!(
                offer.entry,
                native.scoped_jobs[&(CODE, index)].worker.code.placed.entry
            );
        }
        assert_ne!(
            native.scoped_jobs[&(CODE, 0)].worker.code.placed.entry,
            native.scoped_jobs[&(CODE, 1)].worker.code.placed.entry
        );
        native.drop_unit(CODE);
        assert!(native.scoped_jobs.is_empty());
    }

    // spec: A64-OPT-9
    #[test]
    fn failed_row_version_keeps_the_other_target_and_its_job() {
        let (mut executor, mut native, start, stop, [_, first, second]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &first.to_le_bytes()).unwrap();
        assert!(native.force_resident_at(memory, start.clone()));
        memory.write(ROW_SLOT, &second.to_le_bytes()).unwrap();
        row_run(&mut native, memory, &mut start.clone(), stop);
        assert_eq!(native.scoped_jobs.len(), 2);

        memory.write(ROW_SLOT, &first.to_le_bytes()).unwrap();
        let mut miss = start.clone();
        miss.regs[6] = ROW_MISS;
        for _ in 0..4 {
            row_run(&mut native, memory, &mut miss.clone(), stop);
        }
        let versions = &native.code.resident(CODE).unwrap().versions;
        assert!(!versions[0].enabled);
        assert!(versions[1].enabled);
        assert!(!native.scoped_jobs.contains_key(&(CODE, 0)));

        memory.write(ROW_SLOT, &second.to_le_bytes()).unwrap();
        native.set_computation_offer(true, None);
        let mut cpu = start;
        assert_eq!(
            row_run(&mut native, memory, &mut cpu, stop).exit,
            Exit::Computation
        );
        assert_eq!(native.scoped_offer.take().unwrap().version, 1);
    }

    // spec: A64-OPT-9 A64-OPT-14
    #[test]
    fn a_declined_scoped_offer_leaves_guest_state_at_the_head() {
        use adv_cpu_core::trap::Bridge;

        let (mut executor, mut native, start, stop, [_, priced, _]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &priced.to_le_bytes()).unwrap();
        native.code.version_stats = Some(FxHashMap::default());
        assert!(native.force_resident_at(memory, start.clone()));
        native.set_computation_offer(true, None);
        let snapshot = |memory: &Memory| {
            [OUTPUT, ROW_STACK].map(|at| memory.read(at, 0x4000).unwrap().to_vec())
        };
        let mut checkpoint = start.clone();
        let offered = row_run(&mut native, memory, &mut checkpoint, stop);
        assert_eq!(offered.exit, Exit::Computation);
        assert!(native.scoped_offer.take().is_some());
        let offered_memory = snapshot(memory);
        for at in [OUTPUT, ROW_STACK] {
            memory.write(at, &[0; 0x4000]).unwrap();
        }
        let mut bridge = Bridge {
            timestamp: Default::default(),
            memory,
            error: None,
            trap: None,
            calls: 0,
            handler: None,
            parked: false,
            deadline: None,
            clock_due: true,
            unclocked_bytes: 0,
            bulk_calls: 0,
            bulk_bytes: 0,
            cliffs: Default::default(),
            scratch: Default::default(),
        };
        let mut cpu = start.clone();
        let run = native
            .run(&mut cpu, memory, stop, 1 << 16, (&raw mut bridge).cast())
            .unwrap()
            .unwrap();
        assert_eq!(native.scoped_jobs[&(CODE, 0)].policy.scope_offers.get(), 2);
        assert_eq!((run.exit, run.retired), (Exit::Dispatch, offered.retired));
        assert!(native.scoped_offer.is_none());
        // Only the first indirect call records routing feedback.
        cpu.last_indirect_branch = checkpoint.last_indirect_branch;
        assert_eq!(cpu, checkpoint);
        assert_eq!(snapshot(memory), offered_memory);
    }

    // spec: A64-OPT-8 A64-OPT-9
    #[test]
    fn split_heavy_row_ledger_keeps_the_driver() {
        row_ledger(16);
    }

    // spec: A64-OPT-9
    #[test]
    fn failure_heavy_row_ledger_withdraws_the_driver() {
        row_ledger(0);
    }

    fn row_ledger(splits: u64) {
        let _pool = exclusive_pool();
        let (mut executor, mut native, start, stop, [_, priced, _]) = routed_rows();
        let memory = executor.memory_mut();
        memory.write(ROW_SLOT, &priced.to_le_bytes()).unwrap();
        assert!(native.force_resident_at(memory, start.clone()));
        let feedback = native
            .code
            .resident(CODE)
            .unwrap()
            .row_feedback
            .as_deref()
            .unwrap();
        feedback.next.set(1);
        let mut miss = start.clone();
        miss.regs[6] = ROW_MISS;
        row_run(&mut native, memory, &mut miss, stop);
        assert_eq!(
            native
                .row_ledger(CODE)
                .unwrap()
                .failures
                .iter()
                .sum::<u64>(),
            1
        );
        let measured = native.code.accounted(CODE);
        let costs = native.code.resident(CODE).unwrap().versions[0]
            .row_price
            .unwrap();
        let mut retired = 0;
        let rows = (0..splits)
            .map(|_| {
                let policy = &native.scoped_jobs[&(CODE, 0)].policy;
                policy.per_iteration.set(Some((59, 1_000_000.0)));
                policy.split_minimum.set(2);
                native.pace.set(Some(Pace::default()));
                native.set_computation_offer(true, None);
                let mut cpu = start.clone();
                let run = row_run(&mut native, memory, &mut cpu, stop);
                assert_eq!(run.exit, Exit::Computation);
                assert_eq!(cpu.eip, CODE);
                let offer = native.scoped_offer.take().expect("resident split offer");
                let rows = cpu.regs[2];
                let context = Some(ExecutionContext {
                    cpu,
                    offered: Some((CODE, Some(offer))),
                    shadow: None,
                    resume: None,
                    fuel_debt: 0,
                });
                native.with_computation(
                    memory,
                    &mut retired,
                    (Arc::new(AtomicU32::new(0)), 0),
                    None,
                    &mut |session| assert!(session.run_local(1, &context).is_some()),
                );
                native.set_computation_offer(false, None);
                u64::from(rows)
            })
            .sum::<u64>();
        assert_eq!(native.diagnostics.split.scoped, splits);
        assert_eq!(
            native.code.accounted(CODE),
            (measured.0 + splits, measured.1 + rows)
        );

        let mut miss = start;
        miss.regs[6] = ROW_MISS;
        row_run(&mut native, memory, &mut miss, stop);
        let site = native.code.resident(CODE).unwrap();
        let failures = native
            .row_ledger(CODE)
            .unwrap()
            .failures
            .iter()
            .sum::<u64>();
        assert_eq!(failures, 33);
        assert_eq!(
            site.versions.len(),
            usize::from(splits != 0),
            "{splits} admissions, {rows} rows, {failures} failures, guard and savings costs {costs:?}"
        );
        assert_eq!(native.plans.resident(CODE).unwrap().declined(), splits == 0);
        if let Some(version) = site.versions.first() {
            let expected = (
                version.slot.entries.get() + splits,
                version.slot.countdown[1].get() + retired,
            );
            assert_eq!(native.code.finish_probation(CODE, 0), expected);
        }
    }

    fn scoped_split(frame: bool, conditional_mmx: bool, raw: bool, shuffle: Option<u8>) {
        let _pool = exclusive_pool();
        const ROWS: u32 = 128;
        let width = if shuffle.is_some() { 65u32 } else { 8 };
        const FRAME_PAGE: u32 = 0x8_0000;
        let original_frame = [0xa6; 0x4000];
        let mut a = CodeAssembler::new(32).unwrap();
        a.nop().unwrap();
        let mut row = a.create_label();
        a.set_label(&mut row).unwrap();
        let mut callee = a.create_label();
        if frame {
            a.mov(dword_ptr(esp + 8), esi).unwrap();
            a.mov(esi, dword_ptr(esp + 8)).unwrap();
            a.mov(dword_ptr(ebx + 4), esi).unwrap();
            a.call(callee).unwrap();
        }
        if conditional_mmx {
            let mut skip = a.create_label();
            a.cmp(edx, ROWS / 2).unwrap();
            a.jbe(skip).unwrap();
            a.movq(mm1, qword_ptr(esi)).unwrap();
            a.set_label(&mut skip).unwrap();
        }
        let step = if conditional_mmx { 16 } else { 8 };
        a.mov(ecx, width - u32::from(shuffle.is_some())).unwrap();
        let mut pixel = a.create_label();
        a.set_label(&mut pixel).unwrap();
        if conditional_mmx {
            a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
            a.por(xmm0, xmm7).unwrap();
            a.movdqu(xmmword_ptr(edi), xmm0).unwrap();
        } else if let Some(order) = shuffle {
            let mut skip = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.test(eax, 16).unwrap();
            a.jz(skip).unwrap();
            a.pshufw(mm1, mm0, i32::from(order)).unwrap();
            a.paddusb(mm1, mm7).unwrap();
            a.movq(qword_ptr(edi), mm1).unwrap();
            a.set_label(&mut skip).unwrap();
        } else {
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.por(mm0, mm7).unwrap();
            a.movntq(qword_ptr(edi), mm0).unwrap();
        }
        a.add(esi, step).unwrap();
        a.add(edi, step).unwrap();
        a.dec(ecx).unwrap();
        if shuffle.is_some() {
            a.jns(pixel).unwrap();
        } else {
            a.jnz(pixel).unwrap();
        }
        a.dec(edx).unwrap();
        a.jnz(row).unwrap();
        if conditional_mmx {
            a.movd(eax, mm1).unwrap();
        }
        if frame {
            let mut done = a.create_label();
            a.jmp(done).unwrap();
            a.set_label(&mut callee).unwrap();
            a.mov(esi, dword_ptr(ebx + 4)).unwrap();
            a.ret().unwrap();
            a.set_label(&mut done).unwrap();
        }
        a.int3().unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let head = CODE + 1;
        let len = (ROWS * width * step as u32) as usize;
        let input: Vec<u8> = (0..len as u32).map(|n| n.wrapping_mul(37) as u8).collect();
        {
            let memory = executor.memory_mut();
            memory
                .map(INPUT, len.next_multiple_of(0x4000), READ | WRITE)
                .unwrap();
            memory
                .map(OUTPUT, len.next_multiple_of(0x4000), READ | WRITE)
                .unwrap();
            memory.write(INPUT, &input).unwrap();
            if frame {
                memory
                    .map(FRAME_PAGE, original_frame.len(), READ | WRITE)
                    .unwrap();
                memory.write(FRAME_PAGE, &original_frame).unwrap();
            }
        }
        let mut cpu = CpuState {
            eip: head,
            regs: [
                0,
                0,
                ROWS,
                FRAME_PAGE + 0x200,
                FRAME_PAGE + 0x100,
                0,
                INPUT,
                OUTPUT,
            ],
            ..CpuState::default()
        };
        cpu.x87.regs[7] = adv_cpu_core::X87Register::from_parts(0xff00_0000_ff00_0000, 0x3fff);
        cpu.refresh_mmx();
        if conditional_mmx {
            cpu.x87.set_top(3);
        }
        executor.memory_mut().attach().unwrap();
        native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                0,
                std::ptr::null_mut(),
            )
            .unwrap();
        assert!(native.force_resident_at(executor.memory_mut(), cpu.clone()));
        let scoped = native.scoped_jobs.get_mut(&(head, 0)).unwrap();
        let code = &mut scoped.worker.code;
        if conditional_mmx {
            assert_eq!(code.scoped_mmx, (1 << 1) | (1 << 8));
            if raw {
                code.optimized = None;
            } else {
                assert!(code.optimized.is_some());
            }
        }
        let job = &scoped.policy;
        assert!(job.scoped);
        assert_eq!(code.frame.len(), usize::from(frame) * 3);
        job.per_iteration
            .set(Some((u64::from(width) * 7 + 3, 20_000.0)));
        native.pace.set(Some(Pace::default()));
        native.set_computation_offer(true, None);
        let start = cpu.clone();
        let first = native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                1 << 16,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(first.exit, Exit::Computation);
        let context = Some(ExecutionContext {
            cpu,
            offered: Some((head, native.scoped_offer.take())),
            shadow: None,
            resume: None,
            fuel_debt: 0,
        });
        let map_bytes = len.next_multiple_of(0x4000);
        executor
            .memory_mut()
            .protect(OUTPUT, map_bytes, READ)
            .unwrap();
        let mut denied_retired = 0;
        native.with_computation(
            executor.memory_mut(),
            &mut denied_retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |session| assert!(session.run_local(1, &context).is_none()),
        );
        assert_eq!(denied_retired, 0);
        executor
            .memory_mut()
            .protect(OUTPUT, map_bytes, READ | WRITE)
            .unwrap();
        let mut split = None;
        let mut retired = 0;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |session| {
                split = session.run_local(1, &context);
            },
        );
        let split = split.expect("leased split");
        assert_eq!(native.diagnostics.split.scoped, 1);
        assert_eq!(split.retired, retired);
        let mut parallel = split.context.unwrap().cpu;
        if conditional_mmx {
            assert_eq!(parallel.x87.top(), 0);
            assert_eq!(parallel.x87.tag, 0);
            assert_ne!(parallel.mmx[1], 0);
        }
        native.set_computation_offer(false, None);
        for _ in 0..64 {
            if parallel.eip == stop {
                break;
            }
            retired += u64::from(
                native
                    .run(
                        &mut parallel,
                        executor.memory_mut(),
                        stop,
                        1 << 16,
                        std::ptr::null_mut(),
                    )
                    .unwrap()
                    .unwrap()
                    .retired,
            );
        }
        let split_memory = executor.memory().read(OUTPUT, len).unwrap().to_vec();
        executor.memory_mut().write(OUTPUT, &vec![0; len]).unwrap();
        let frame_after_split = frame.then(|| {
            executor
                .memory()
                .read(FRAME_PAGE, original_frame.len())
                .unwrap()
                .to_vec()
        });
        if frame {
            executor
                .memory_mut()
                .write(FRAME_PAGE, &original_frame)
                .unwrap();
        }
        let mut serial = start;
        let mut serial_retired = 0;
        for _ in 0..64 {
            if serial.eip == stop {
                break;
            }
            let run = native
                .run(
                    &mut serial,
                    executor.memory_mut(),
                    stop,
                    1 << 16,
                    std::ptr::null_mut(),
                )
                .unwrap()
                .unwrap();
            serial_retired += u64::from(run.retired);
        }
        for state in [&mut serial, &mut parallel] {
            state.settle_flags();
            state.refresh_mmx();
        }
        assert_eq!(serial.eip, stop);
        assert_eq!(parallel.eip, serial.eip);
        assert_eq!(serial.regs, parallel.regs);
        assert_eq!(serial.eflags, parallel.eflags);
        assert_eq!(serial.mmx, parallel.mmx);
        assert_eq!(serial.x87, parallel.x87);
        assert_eq!(serial_retired, u64::from(first.retired) + retired);
        assert_eq!(executor.memory().read(OUTPUT, len).unwrap(), split_memory);
        if let Some(split) = frame_after_split {
            assert_eq!(
                executor
                    .memory()
                    .read(FRAME_PAGE, original_frame.len())
                    .unwrap(),
                split
            );
            for untouched in [0..0xfc, 0x100..0x108, 0x10c..0x204, 0x208..split.len()] {
                assert_eq!(split[untouched.clone()], original_frame[untouched]);
            }
        }
    }

    // spec: A64-TR-9, A64-OPT-9
    #[test]
    fn scoped_rows_publish_byte_writers_and_private_cells_at_completion_and_recall() {
        let _pool = exclusive_pool();
        const ROWS: u32 = 128;
        const WIDTH: u32 = 8;
        const PITCH: u32 = (WIDTH / 2 + 1) * 16;
        const FRAME: u32 = 0x8_0000;
        let mut a = CodeAssembler::new(32).unwrap();
        a.nop().unwrap();
        let mut row = a.create_label();
        let mut pixel = a.create_label();
        let mut test = a.create_label();
        let mut callee = a.create_label();
        let mut tail = a.create_label();
        let mut stop = a.create_label();
        a.set_label(&mut row).unwrap();
        a.mov(dword_ptr(ebx + 4), edx).unwrap();
        a.mov(dword_ptr(ebx + 4), esi).unwrap();
        a.mov(dword_ptr(ebx + 8), edx).unwrap();
        a.mov(ecx, WIDTH).unwrap();
        a.sub(ecx, 2).unwrap();
        a.jmp(test).unwrap();
        a.set_label(&mut pixel).unwrap();
        a.movaps(xmm0, xmmword_ptr(esi)).unwrap();
        a.movaps(xmmword_ptr(edi), xmm0).unwrap();
        a.mov(ebp, dword_ptr(esi)).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        a.sub(ecx, 2).unwrap();
        a.set_label(&mut test).unwrap();
        a.jns(pixel).unwrap();
        a.call(callee).unwrap();
        a.add(ebx, 4).unwrap();
        a.call(callee).unwrap();
        a.sub(ebx, 4).unwrap();
        a.imul_2(ebp, dword_ptr(ebx + 8)).unwrap();
        a.mov(dword_ptr(edi + 4), ebp).unwrap();

        let mut skip_full = a.create_label();
        a.cmp(edx, 110).unwrap();
        a.jbe(skip_full).unwrap();
        a.mov(eax, dword_ptr(esi + 8)).unwrap();
        a.set_label(&mut skip_full).unwrap();
        let mut skip_word = a.create_label();
        a.cmp(edx, 102).unwrap();
        a.jne(skip_word).unwrap();
        a.mov(ax, 0x5678).unwrap();
        a.set_label(&mut skip_word).unwrap();
        let mut skip_pair = a.create_label();
        a.cmp(edx, 95).unwrap();
        a.jne(skip_pair).unwrap();
        a.mov(ah, 0x42).unwrap();
        a.mov(al, 0x64).unwrap();
        a.set_label(&mut skip_pair).unwrap();
        let mut skip_byte = a.create_label();
        a.cmp(edx, 80).unwrap();
        a.jne(skip_byte).unwrap();
        a.mov(al, byte_ptr(esi)).unwrap();
        a.mov(byte_ptr(edi), al).unwrap();
        a.set_label(&mut skip_byte).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        a.dec(edx).unwrap();
        a.jne(row).unwrap();
        a.set_label(&mut tail).unwrap();
        a.mov(ecx, eax).unwrap();
        a.add(ecx, dword_ptr(ebx + 4)).unwrap();
        a.set_label(&mut stop).unwrap();
        a.int3().unwrap();
        a.set_label(&mut callee).unwrap();
        a.add(ebp, dword_ptr(ebx + 4)).unwrap();
        a.ret().unwrap();
        let labels = a
            .assemble_options(
                u64::from(CODE),
                iced_x86::BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
            )
            .unwrap();
        let head = labels.label_ip(&row).unwrap() as u32;
        let tail = labels.label_ip(&tail).unwrap() as u32;
        let stop = labels.label_ip(&stop).unwrap() as u32;

        let len = (ROWS * PITCH) as usize;
        let mut input: Vec<_> = (0..len).map(|i| (i ^ (i >> 5)) as u8).collect();
        let last_dword = ((ROWS - 111) * PITCH + PITCH - 8) as usize;
        input[last_dword..last_dword + 4].copy_from_slice(&0x2456_8899u32.to_le_bytes());
        input[((ROWS - 80) * PITCH + PITCH - 16) as usize] = 0x33;
        for (raw, recall) in [(false, true), (false, false), (true, true), (true, false)] {
            let (mut serial, mut native) = fixture(&mut a);
            let memory = serial.memory_mut();
            for at in [INPUT, OUTPUT, FRAME] {
                memory.map(at, 0x4000, READ | WRITE).unwrap();
            }
            memory.write(INPUT, &input).unwrap();
            let reset = |memory: &mut Memory| {
                memory.write(OUTPUT, &vec![0; len]).unwrap();
                memory.write(FRAME, &[0xa6; 0x400]).unwrap();
            };
            reset(memory);
            let start = CpuState {
                eip: head,
                regs: [
                    0x1337_0033,
                    0,
                    ROWS,
                    FRAME + 0x200,
                    FRAME + 0x100,
                    0,
                    INPUT,
                    OUTPUT,
                ],
                ..CpuState::default()
            };
            memory.attach().unwrap();
            assert!(native.force_resident_at(memory, start.clone()));
            let job = &native.scoped_jobs[&(head, 0)].worker;
            let frame = job.proof.scope_frame().unwrap();
            assert_eq!(frame.cells.len(), 3);
            let accesses: Vec<_> = job.unit.trace.insts.iter().zip(&frame.access).collect();
            assert!(accesses.iter().any(|(a, x)| {
                x.is_some()
                    && accesses
                        .iter()
                        .any(|(b, y)| a.pc == b.pc && y.is_some() && x != y)
            }));
            assert_eq!(job.code.scoped_gpr, 0xf);
            assert!(job.code.optimized.is_some());
            let mut evaluation = Evaluation::default();
            let memory = serial.memory();
            let read = |addr| {
                let bytes = memory.read(addr, 4).ok()?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            };
            job.proof
                .evaluate(&start, &mut evaluation, read)
                .expect("admitted test ranges");
            let plan = job
                .proof
                .plan(&start, &mut evaluation, read)
                .expect("disjoint test rows");
            let offer = crate::runtime::ScopedOffer {
                row_work: 0,
                version: 0,
                entry: job.code.placed.entry,
                generation: native.code.generation,
            };
            let context = Some(ExecutionContext {
                cpu: start.clone(),
                offered: Some((head, Some(offer))),
                shadow: None,
                resume: None,
                fuel_debt: 0,
            });
            native.pace.set(Some(Pace::default()));
            let snapshot = |memory: &Memory| {
                [
                    memory.read(OUTPUT, len).unwrap().to_vec(),
                    memory.read(FRAME, 0x400).unwrap().to_vec(),
                ]
            };
            if raw {
                native
                    .scoped_jobs
                    .get_mut(&(head, 0))
                    .unwrap()
                    .worker
                    .code
                    .optimized = None;
            }
            reset(serial.memory_mut());
            let mut retired = 0;
            let mut completion = None;
            native.scoped_jobs[&(head, 0)]
                .policy
                .per_iteration
                .set(Some((64, 20_000.0)));
            native.set_computation_offer(true, None);
            if recall {
                let job = &native.scoped_jobs[&(head, 0)].worker;
                let memory = serial.memory();
                // Eight claims are in flight when recall arrives.
                let blocks = Blocks {
                    next: AtomicU32::new(8),
                    stop: std::sync::atomic::AtomicBool::new(false),
                    threads: AtomicU32::new(0),
                    count: ROWS / 8,
                    size: 8,
                    plan,
                    start: context.clone().unwrap(),
                    entry: Entry {
                        enter: native.code.enter,
                        opt_enter: native.code.opt_enter,
                        window: native.runtime.window,
                        alias: alias_base(memory),
                        fault: native.code.stubs.fault,
                        code_generation: native.code.sync_generation(),
                    },
                    code: job.code.clone(),
                    signals: Signals {
                        recall: Arc::new(AtomicU32::new(RECALL)),
                        pending: (Arc::new(AtomicU32::new(0)), 0),
                    },
                    submitted: Instant::now(),
                };
                let mut runtime = Runtime::new(std::ptr::null_mut(), 0);
                let mut scratch = ExecuteScratch::default();
                let mut total = blocks.drain(&mut runtime, &mut scratch);
                assert_eq!(total.blocks, 0);
                let mut even = Drained::default();
                let mut odd = Drained::default();
                for index in 0..8 {
                    let out = if index % 2 == 0 { &mut even } else { &mut odd };
                    blocks.run_block(
                        index,
                        index % 2,
                        &mut runtime,
                        &mut scratch,
                        &blocks.signals,
                        out,
                    );
                }
                total.merge(odd);
                total.merge(even);
                let (prefix, rows) = blocks.finish(1, total);
                assert_eq!(rows, 64);
                completion = Some(prefix);
            } else {
                native.with_computation(
                    serial.memory_mut(),
                    &mut retired,
                    (Arc::new(AtomicU32::new(0)), 0),
                    None,
                    &mut |session| completion = session.run_local(1, &context),
                );
            }
            let completed = completion.unwrap();
            assert_eq!(completed.optimized, if raw { 0 } else { completed.retired });
            let mut parallel = completed.context.unwrap().cpu;
            assert_eq!(parallel.regs[0], 0x2456_4233);
            assert_eq!(parallel.eip, if recall { head } else { tail });
            if recall {
                let prefix = snapshot(serial.memory());
                reset(serial.memory_mut());
                serial.state = start.clone();
                assert_eq!(
                    serial.run(stop, completed.retired).unwrap(),
                    adv_cpu_core::RunOutcome::Budget,
                );
                assert_eq!(serial.state.eip, head);
                assert_eq!(serial.state.regs[0], parallel.regs[0]);
                assert_eq!(prefix, snapshot(serial.memory()));
            } else {
                assert_ne!(native.diagnostics.split.scoped, 0);
            }
            let mut retired = completed.retired;
            for _ in 0..64 {
                if parallel.eip == stop {
                    break;
                }
                let run = native
                    .run(
                        &mut parallel,
                        serial.memory_mut(),
                        stop,
                        1 << 16,
                        std::ptr::null_mut(),
                    )
                    .unwrap()
                    .unwrap();
                retired += u64::from(run.retired);
            }
            let image = snapshot(serial.memory());
            reset(serial.memory_mut());
            serial.state = start.clone();
            let budget = 1 << 16;
            assert_eq!(
                serial.run(stop, budget).unwrap(),
                adv_cpu_core::RunOutcome::ReachedStop,
            );
            assert_eq!(retired, budget - serial.state.fuel);
            for cpu in [&mut parallel, &mut serial.state] {
                cpu.fuel = 0;
                // The interpreter records inlined returns for dispatch.
                cpu.last_indirect_branch = Default::default();
                cpu.settle_flags();
            }
            assert_eq!(parallel, serial.state, "raw={raw}, recall={recall}");
            assert_eq!(image, snapshot(serial.memory()));
        }
    }

    // spec: A64-TR-9
    #[test]
    fn performance_core_sizing_excludes_little_clusters_without_pinning() {
        let indexed = |freqs: &[u64]| -> Vec<(u32, u64)> {
            freqs
                .iter()
                .enumerate()
                .map(|(cpu, &freq)| (cpu as u32, freq))
                .collect()
        };
        assert_eq!(performance_cores_from_cpu_frequencies(&[], None), None);
        assert_eq!(
            performance_cores_from_cpu_frequencies(&indexed(&[0, 0]), None),
            None
        );
        // Homogeneous SoCs keep all allowed cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(&indexed(&[2_000_000; 4]), None),
            Some(4)
        );
        assert_eq!(
            performance_cores_from_cpu_frequencies(&indexed(&[2_400_000; 8]), None),
            Some(8)
        );
        assert_eq!(
            performance_cores_from_cpu_frequencies(&indexed(&[2_400_000; 8]), Some(&[0, 2, 4])),
            Some(3)
        );
        // 4 big + 4 little -> 4 performance cores (3 helpers + owner).
        let four_big_four_little = indexed(&[
            1_800_000, 1_800_000, 1_800_000, 1_800_000, 2_400_000, 2_400_000, 2_400_000, 2_400_000,
        ]);
        assert_eq!(
            performance_cores_from_cpu_frequencies(&four_big_four_little, None),
            Some(4)
        );
        // Affinity restricting to 4 little + 2 of the 4 big cores counts only those 2 perf cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(
                &four_big_four_little,
                Some(&[0, 1, 2, 3, 4, 5])
            ),
            Some(2)
        );
        assert_eq!(worker_limit(6, Some(2)), 1);
        // Affinity restricting to only 2 big cores counts 2 perf cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(&four_big_four_little, Some(&[4, 5])),
            Some(2)
        );
        // Affinity restricting exclusively to homogeneous little cores falls back to parallelism.
        assert_eq!(
            performance_cores_from_cpu_frequencies(&four_big_four_little, Some(&[0, 1, 2, 3])),
            None
        );
        assert_eq!(worker_limit(4, None), 3);

        // 2 big + 6 little -> 2 performance cores (1 helper + owner).
        assert_eq!(
            performance_cores_from_cpu_frequencies(
                &indexed(&[
                    1_800_000, 1_800_000, 1_800_000, 1_800_000, 1_800_000, 1_800_000, 2_200_000,
                    2_200_000,
                ]),
                None
            ),
            Some(2)
        );
        // 1 prime + 3 big + 4 little -> 4 performance cores (excludes little, keeps prime+big).
        let one_three_four = indexed(&[
            2_000_000, 2_000_000, 2_000_000, 2_000_000, 2_800_000, 2_800_000, 2_800_000, 3_200_000,
        ]);
        assert_eq!(
            performance_cores_from_cpu_frequencies(&one_three_four, None),
            Some(4)
        );
        // Affinity with 2 big + 1 prime still counts all 3 allowed performance cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(&one_three_four, Some(&[4, 5, 7])),
            Some(3)
        );
        // Affinity with 2 little + 1 big + 1 prime counts only the 2 allowed performance cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(&one_three_four, Some(&[0, 1, 4, 7])),
            Some(2)
        );
        // 1 prime + 3 big + 2 mid + 2 little -> 6 non-little cores.
        assert_eq!(
            performance_cores_from_cpu_frequencies(
                &indexed(&[
                    2_270_000, 2_270_000, 2_960_000, 2_960_000, 3_150_000, 3_150_000, 3_150_000,
                    3_300_000,
                ]),
                None
            ),
            Some(6)
        );

        assert_eq!(worker_limit(8, Some(4)), 3);
        assert_eq!(worker_limit(6, Some(2)), 1);
        assert_eq!(worker_limit(2, Some(4)), 1);
        assert_eq!(worker_limit(1, Some(1)), 0);
        assert_eq!(worker_limit(8, None), 7);
        assert_eq!(worker_limit(8, Some(0)), 7);
        assert_eq!(
            worker_limit(64, Some(64)),
            adv_cpu_core::PROCESSORS as usize - 1
        );
    }

    // spec: A64-TR-9
    #[test]
    fn helpers_save_the_share_past_their_wake() {
        // A 400 us loop that must lose 10%: one helper once wakes are known
        // to take 12 us, none while a wake is assumed to take 50 us.
        assert_eq!(helpers(400_000.0, (12_000.0, 1e9), 40_000.0, 7), 1);
        assert_eq!(helpers(400_000.0, (50_000.0, 1e9), 40_000.0, 7), 0);
        // Half of it needs two; a held key takes every helper worth one.
        assert_eq!(helpers(400_000.0, (12_000.0, 1e9), 200_000.0, 7), 2);
        assert_eq!(helpers(400_000.0, (12_000.0, 1e9), 400_000.0, 7), 7);
        assert_eq!(helpers(400_000.0, (12_000.0, 1e9), 0.0, 7), 0);
    }

    // spec: A64-TR-9
    #[test]
    fn wake_estimate_rejects_isolated_outliers() {
        let mut wake = WakeEstimate::default();
        assert_eq!(wake.ns, WAKE_NS);
        wake.record(1_600_000);
        assert_eq!(wake.ns, WAKE_NS);
        wake.record(12_000);
        wake.record(12_000);
        assert_eq!(wake.ns, 12_000);
        for outlier in [1, 1_600_000] {
            wake.record(outlier);
            assert_eq!(wake.ns, 12_000);
            wake.record(12_000);
            wake.record(12_000);
        }
    }

    // spec: A64-TR-9
    #[test]
    fn learn_prices_execution_and_keeps_rows_splittable_after_a_cold_wake() {
        let mut job = JobPlan::new(true, true);
        job.scoped = true;
        let rows = 240;
        let execution = Duration::from_nanos(115_200);
        let done = Completion {
            id: 1,
            context: None,
            retired: 24_000,
            optimized: 24_000,
            elapsed: Duration::from_millis(2),
            helpers: Duration::from_millis(1),
            requires_owner: false,
        };
        for first in [12_000, 1_600_000] {
            let mut wake = WakeEstimate::default();
            wake.record(first);
            for _ in 0..10 {
                wake.record(12_000);
            }
            JobPlan::learn(&job, &done, rows, 0, execution, wake.ns as f64);
            assert_eq!(job.cost(), 115_200);
            assert_eq!(job.per_iteration.get(), Some((100, 480.0)));
            assert_eq!(job.split_minimum.get(), 225);
            assert!(job.split_minimum.get() <= u64::from(rows));
            let serial = job.estimated_cost(rows, 0) as f64;
            assert_eq!(helpers(serial, (wake.ns as f64, serial), 10_000.0, 1), 1);
        }
        // A narrow strip must neither offer itself again nor suppress
        // wider work at the same head, even with the same row count.
        JobPlan::learn(&job, &done, rows, 3, execution, 32_000.0);
        let minimum = job.split_minimum.get();
        assert!(u64::from(rows) * 4 < minimum);
        assert!(u64::from(rows) * 16 >= minimum);
        assert_eq!(job.price(15), Some((400, 1920.0)));
        assert_eq!(job.estimated_cost(rows, 15), 460_800);

        // A fast pass over the same range can fall below break-even. Keep
        // a route to time a later pass on the owner without a helper wake.
        assert_eq!(job.scope_threshold(true), Some(minimum));
        job.shared(rows, 3);
        assert_eq!(job.scope_threshold(true), Some(u64::from(rows) * 4));
        assert!(job.needs_sample(rows, 3));
        assert!(!job.needs_sample(rows, 15));
        assert!(job.sample_offer());
        assert!(!(1..REOFFER).any(|_| job.sample_offer()));
        assert!(job.sample_offer());
        JobPlan::learn(&job, &done, rows, 3, Duration::from_millis(1), 32_000.0);
        assert!(!job.needs_sample(rows, 3));

        // Slow wakes in a row price a split out, but the loop is still offered
        // for the estimate to decay.
        JobPlan::learn(&job, &done, 1080, 0, Duration::from_millis(7), 1_600_000.0);
        assert!(job.split_minimum.get() <= 1080);
        assert_eq!(
            helpers(7e6, (1_600_000.0, 7e6), 10_000.0, 1),
            0,
            "a wake this slow does not pay"
        );
    }

    const SRC: u32 = 0x100_0000;
    const DST: u32 = 0x200_0000;
    const N: u32 = 1 << 20;

    /// Offers the head loop at CODE, runs it from `start` once whole and
    /// once split, and checks that both leave the same state and memory
    /// `check`. `reset` restores memory before each run.
    fn whole_then_split(
        executor: &mut Executor,
        native: &mut Native,
        start: &Option<ExecutionContext>,
        stop: u32,
        reset: impl Fn(&mut Memory),
        check: &[(u32, usize)],
    ) -> (u64, ExecutionContext) {
        let mut cpu = start.as_ref().unwrap().cpu().clone();
        native.prepare_job(executor.memory_mut(), stop, &cpu);
        native.set_computation_offer(true, None);
        let offer = native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                1 << 16,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(offer.exit, Exit::Computation);
        assert!(native.worker_jobs[&CODE].proof.splits());
        native.pace.set(Some(Pace::default()));
        let mut results = Vec::new();
        let mut memories = Vec::new();
        // Keep the first job's retirement sample and give the second a
        // serial estimate that warrants a split on every host.
        for run in 0..2 {
            if run == 1 {
                let sample = &native.plans.job(CODE).unwrap().per_iteration;
                let (retired, _) = sample.get().unwrap();
                sample.set(Some((retired, 1_000_000.0 / f64::from(N))));
            }
            reset(executor.memory_mut());
            let mut retired = 0;
            native.with_computation(
                executor.memory_mut(),
                &mut retired,
                (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
                None,
                &mut |scope| results.push(scope.run_local(1, start).expect("admitted loop")),
            );
            assert_eq!(retired, results.last().unwrap().retired);
            let memory = executor.memory();
            memories.push(
                check
                    .iter()
                    .map(|&(at, len)| memory.read(at, len).unwrap().to_vec())
                    .collect::<Vec<_>>(),
            );
        }
        assert!(memories[0] == memories[1], "split memory differs");
        let split = native.diagnostics.split;
        assert_eq!(split.splits, 1);
        assert!(split.wakes >= 1 && split.blocks > 2);
        let [whole, blocks] = results.as_slice() else {
            unreachable!()
        };
        assert_eq!(whole.helpers, Duration::ZERO);
        assert!(!blocks.requires_owner);
        assert_eq!(blocks.retired, whole.retired);
        let (whole, blocks) = (
            whole.context.as_ref().unwrap(),
            blocks.context.as_ref().unwrap(),
        );
        assert_eq!(blocks.cpu().eip, stop);
        assert_eq!(blocks.cpu(), whole.cpu());
        (results[0].retired, whole.clone())
    }

    /// Blocks of the offered loop, stopped after claiming `claimed` of 8.
    fn stopped_blocks(
        executor: &Executor,
        native: &Native,
        start: &Option<ExecutionContext>,
        claimed: u32,
    ) -> Blocks {
        let (proof, cpu) = (
            &native.worker_jobs[&CODE].proof,
            start.as_ref().unwrap().cpu(),
        );
        let mut scratch = Evaluation::default();
        let read = |addr| {
            let bytes = executor.memory().read(addr, 4).ok()?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        };
        proof.evaluate(cpu, &mut scratch, read).unwrap();
        let plan = proof.plan(cpu, &mut scratch, read);
        Blocks {
            next: AtomicU32::new(claimed),
            stop: std::sync::atomic::AtomicBool::new(true),
            threads: AtomicU32::new(0),
            count: 8,
            size: N / 8,
            plan: plan.expect("blocks"),
            start: start.clone().unwrap(),
            entry: Entry {
                enter: native.code.enter,
                opt_enter: native.code.opt_enter,
                window: native.runtime.window,
                alias: alias_base(executor.memory()),
                fault: native.code.stubs.fault,
                code_generation: native.code.sync_generation(),
            },
            code: native.worker_jobs[&CODE].code.clone(),
            signals: Signals {
                recall: Arc::new(AtomicU32::new(0)),
                pending: (Arc::new(AtomicU32::new(0)), 0),
            },
            submitted: Instant::now(),
        }
    }

    // spec: A64-TR-9
    #[test]
    fn recalled_split_publishes_the_completed_prefix_context() {
        const STACK: u32 = 0x80_0000;
        const FRAME: u32 = STACK + 0x1000 - 4;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, ecx).unwrap();
        a.mov(dword_ptr(esp - 4), eax).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 4;
        let memory = executor.memory_mut();
        memory.map(OUTPUT, len, READ | WRITE).unwrap();
        memory.map(STACK, 0x2000, READ | WRITE).unwrap();
        let initial_slot = 0x1234_5678u32.to_le_bytes();
        memory.write(FRAME, &initial_slot).unwrap();

        let mut start = state(&mut executor, CODE, OUTPUT, N).unwrap();
        start.cpu_mut().regs[0] = 0xdead_beef;
        start.cpu_mut().regs[ESP] = FRAME + 4;
        start.cpu_mut().eflags = 0x8d7;
        native.prepare_job(executor.memory_mut(), stop, start.cpu());
        native.code.sync();
        let start = Some(start);

        let blocks = stopped_blocks(&executor, &native, &start, 0);
        let (empty, iterations) = blocks.finish(1, Drained::default());
        assert_eq!((empty.retired, iterations), (0, 0));
        assert_eq!(empty.context.unwrap().cpu(), start.as_ref().unwrap().cpu());
        assert_eq!(executor.memory().read(FRAME, 4).unwrap(), initial_slot);

        let blocks = stopped_blocks(&executor, &native, &start, 2);
        assert!(blocks.plan.frame.is_some());
        let (mut first, mut second) = (Drained::default(), Drained::default());
        let mut runtime = Runtime::new(std::ptr::null_mut(), blocks.entry.window);
        let mut scratch = ExecuteScratch::default();
        for (index, drained) in [&mut first, &mut second].into_iter().enumerate() {
            blocks.run_block(
                index as u32,
                index as u32,
                &mut runtime,
                &mut scratch,
                &blocks.signals,
                drained,
            );
        }
        second.merge(first);
        let (recalled, iterations) = blocks.finish(1, second);
        let retired = u64::from(2 * blocks.size * 6);
        assert_eq!((recalled.retired, iterations), (retired, 2 * blocks.size));
        assert!(!recalled.requires_owner);
        let memory = executor.memory();
        let output = memory.read(OUTPUT, len).unwrap().to_vec();
        let frame = memory.read(FRAME, 4).unwrap().to_vec();

        executor.restore_context(start.as_ref().unwrap()).unwrap();
        let memory = executor.memory_mut();
        memory.fill(OUTPUT, &[0], len).unwrap();
        memory.write(FRAME, &initial_slot).unwrap();
        executor.run(stop, retired).unwrap();
        let mut serial = executor.save_context().unwrap();
        let mut recalled = recalled.context.unwrap();
        assert_eq!(recalled.cpu().eip, CODE);
        assert_eq!(
            recalled.cpu_mut().capture_architecture(),
            serial.cpu_mut().capture_architecture()
        );
        assert_eq!(executor.memory().read(OUTPUT, len).unwrap(), output);
        assert_eq!(executor.memory().read(FRAME, 4).unwrap(), frame);
    }

    // spec: A64-CTL-7 A64-CTL-8 A64-TR-9
    #[test]
    fn a_single_context_runs_its_head_loop_as_exact_blocks() {
        let _pool = exclusive_pool();
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        // head: dst[i] = (src[i] + dst[i]) >> 1, in place.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(eax, dword_ptr(edi)).unwrap();
        a.shr(eax, 1).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 4;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..N).flat_map(|i| (i * 7).to_le_bytes()).collect();
        let dst: Vec<u8> = (0..N).flat_map(|i| (i ^ 0x5555).to_le_bytes()).collect();
        memory.write(SRC, &src).unwrap();
        let expected: Vec<u8> = (0..N)
            .flat_map(|i| ((i * 7 + (i ^ 0x5555)) >> 1).to_le_bytes())
            .collect();
        executor.state.eip = CODE;
        executor.state.regs[1] = N;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        let start = Some(executor.save_context().unwrap());
        let reset = |memory: &mut Memory| memory.write(DST, &dst).unwrap();
        let (retired, _) = whole_then_split(
            &mut executor,
            &mut native,
            &start,
            stop,
            reset,
            &[(DST, len)],
        );
        assert_eq!(retired, u64::from(N) * 8);
        assert_eq!(executor.memory().read(DST, len).unwrap(), expected);
        // The head can still run vector strips before its scalar exit.
        // Check tails on either side of a strip and the first untouched word.
        for size in [255u32, 256, 257] {
            reset(executor.memory_mut());
            let mut blocks = stopped_blocks(&executor, &native, &start, 1);
            blocks.size = size;
            let mut runtime = Runtime::new(std::ptr::null_mut(), blocks.entry.window);
            let mut drained = Drained::default();
            blocks.run_block(
                0,
                0,
                &mut runtime,
                &mut ExecuteScratch::default(),
                &blocks.signals,
                &mut drained,
            );
            let (prefix, _) = blocks.finish(1, drained);
            assert_eq!(prefix.retired, u64::from(size) * 8);
            assert_eq!(prefix.context.unwrap().cpu().regs[1], N - size);
            let end = size as usize * 4;
            assert_eq!(executor.memory().read(DST, end).unwrap(), &expected[..end]);
            assert_eq!(
                executor.memory().read(DST + size * 4, 4).unwrap(),
                &dst[end..end + 4]
            );
            assert!(
                (1..=3).contains(&runtime.vector_regions),
                "{}",
                runtime.vector_regions
            );
        }
    }

    // spec: A64-OPT-1 A64-OPT-6
    #[test]
    fn an_admitted_x87_loop_runs_its_optimized_form_exactly() {
        const N: u32 = 4096;
        // head: dst[i] *= src[i] in binary64.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(edi)).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 8;
        let value = |i: u32, scale: f64| 1.0 + f64::from(i) / scale;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..N)
            .flat_map(|i| value(i, 1024.0).to_le_bytes())
            .collect();
        let dst: Vec<u8> = (0..N).flat_map(|i| value(i, 3.0).to_le_bytes()).collect();
        memory.write(SRC, &src).unwrap();
        memory.write(DST, &dst).unwrap();
        let expected: Vec<u8> = (0..N)
            .flat_map(|i| (value(i, 1024.0) * value(i, 3.0)).to_le_bytes())
            .collect();
        executor.state.eip = CODE;
        executor.state.regs[1] = N;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        executor.state.x87.status = 0x20;
        let start = Some(executor.save_context().unwrap());
        let mut cpu = start.as_ref().unwrap().cpu().clone();
        native.prepare_job(executor.memory_mut(), stop, &cpu);
        let mut alternate = cpu.clone();
        alternate.x87.status |= 0x100;
        let job = native.worker_jobs.get_mut(&CODE).unwrap();
        let built = crate::translate::opt::front::build(&job.unit, &job.proof, &alternate).unwrap();
        let lowered = crate::translate::opt::back::lower(&built.func);
        job.install(&mut native.code, CODE, built, lowered);
        native.set_computation_offer(true, None);
        let offer = native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                1 << 16,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(offer.exit, Exit::Computation);
        let mut retired = 0;
        let mut done = None;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |scope| done = scope.run_local(1, &start),
        );
        let done = done.expect("admitted loop");
        assert_eq!(done.retired, u64::from(N) * 7);
        assert_eq!(done.optimized, done.retired);
        assert_eq!(executor.memory().read(DST, len).unwrap(), expected);
        let cpu = done.context.as_ref().unwrap().cpu();
        assert_eq!(cpu.eip, stop);
        assert_eq!(
            (cpu.regs[1], cpu.regs[6], cpu.regs[7]),
            (0, SRC + N * 8, DST + N * 8)
        );
        assert_eq!(cpu.x87.tag, 0xffff);
    }

    // spec: A64-OPT-8 A64-OPT-9 A64-TR-9
    #[test]
    fn declined_resident_x87_blocks_still_offer_worker_jobs() {
        use iced_x86::BlockEncoderOptions;

        let _pool = exclusive_pool();
        const BYTES: u32 = 1 << 18;
        const STACK: u32 = 0x300_0000;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut outer = a.create_label();
        let mut byte_loop = a.create_label();
        let mut byte_exit = a.create_label();
        let mut stop = a.create_label();
        let mut convert = a.create_label();
        let mut floor = a.create_label();
        let mut rounded = a.create_label();

        a.nop().unwrap();
        a.set_label(&mut outer).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(esi + 8)).unwrap();
        a.call(convert).unwrap();
        a.mov(edx, eax).unwrap();
        a.fld(qword_ptr(esi + 16)).unwrap();
        a.fstp(qword_ptr(esp)).unwrap();
        a.call(floor).unwrap();
        a.fnstcw(word_ptr(esp + 8)).unwrap();
        a.movzx(eax, word_ptr(esp + 8)).unwrap();
        a.or(eax, 0xc00).unwrap();
        a.mov(word_ptr(esp + 12), ax).unwrap();
        a.fldcw(word_ptr(esp + 12)).unwrap();
        a.fistp(dword_ptr(esp + 16)).unwrap();
        a.fldcw(word_ptr(esp + 8)).unwrap();
        a.add(edx, dword_ptr(esp + 16)).unwrap();
        a.mov(ecx, 64).unwrap();
        a.set_label(&mut byte_loop).unwrap();
        a.movzx(eax, byte_ptr(esi + ecx + 23)).unwrap();
        a.add(eax, edx).unwrap();
        a.mov(byte_ptr(edi + ecx - 1), al).unwrap();
        a.dec(ecx).unwrap();
        a.jne(byte_loop).unwrap();
        a.set_label(&mut byte_exit).unwrap();
        a.dec(ebx).unwrap();
        a.jne(outer).unwrap();
        a.set_label(&mut stop).unwrap();
        a.int3().unwrap();

        a.set_label(&mut convert).unwrap();
        a.push(ebp).unwrap();
        a.mov(ebp, esp).unwrap();
        a.sub(esp, 8).unwrap();
        a.and(esp, -8).unwrap();
        a.fstp(qword_ptr(esp)).unwrap();
        a.cvttsd2si(eax, qword_ptr(esp)).unwrap();
        a.leave().unwrap();
        a.ret().unwrap();

        a.set_label(&mut floor).unwrap();
        a.sub(esp, 8).unwrap();
        a.stmxcsr(dword_ptr(esp + 4)).unwrap();
        a.fnstcw(word_ptr(esp)).unwrap();
        a.movq(xmm0, qword_ptr(esp + 12)).unwrap();
        a.cvttsd2si(eax, xmm0).unwrap();
        a.cvtsi2sd(xmm1, eax).unwrap();
        a.ucomisd(xmm0, xmm1).unwrap();
        a.jae(rounded).unwrap();
        a.dec(eax).unwrap();
        a.set_label(&mut rounded).unwrap();
        a.mov(dword_ptr(esp + 4), eax).unwrap();
        a.fild(dword_ptr(esp + 4)).unwrap();
        a.add(esp, 8).unwrap();
        a.ret().unwrap();

        let code = a
            .assemble_options(
                u64::from(CODE),
                BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
            )
            .unwrap();
        let head = code.label_ip(&outer).unwrap() as u32;
        let inner = code.label_ip(&byte_loop).unwrap() as u32;
        let inner_stop = code.label_ip(&byte_exit).unwrap() as u32;
        let stop = code.label_ip(&stop).unwrap() as u32;
        let (mut executor, mut native) = fixture(&mut a);
        native.first_visits = false;
        let memory = executor.memory_mut();
        memory
            .map(SRC, BYTES as usize + 0x4000, READ | WRITE)
            .unwrap();
        memory.map(DST, BYTES as usize, READ | WRITE).unwrap();
        memory.map(STACK, 0x1_0000, READ | WRITE).unwrap();
        let input: Vec<_> = [5.25f64, 2.0, -3.25]
            .into_iter()
            .flat_map(f64::to_le_bytes)
            .chain((0..BYTES).map(|i| i as u8))
            .collect();
        memory.write(SRC, &input).unwrap();
        let mut cpu = CpuState {
            eip: CODE,
            ..Default::default()
        };
        cpu.regs[3] = 4;
        cpu.regs[ESP] = STACK + 0x8000;
        cpu.regs[6] = SRC;
        cpu.regs[7] = DST;
        cpu.x87.control = 0x37e;
        cpu.mxcsr = 0x1f80;
        native.observe_stop(stop);
        native
            .translate(
                memory,
                CODE,
                crate::facts::Key::read(&cpu, crate::facts::ALL),
            )
            .unwrap();
        let mut at = cpu.clone();
        at.eip = head;
        assert!(!native.force_resident_at(memory, at));
        assert!(native.worker_jobs.contains_key(&head));
        native.set_computation_offer(true, None);
        let offer = native
            .run(&mut cpu, memory, stop, 1 << 26, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(
            (offer.exit, cpu.eip, cpu.regs[3]),
            (Exit::Computation, head, 3)
        );

        executor.state = cpu;
        let start = Some(executor.save_context().unwrap());
        assert_eq!(
            executor.run(stop, 1 << 26).unwrap(),
            crate::RunOutcome::ReachedStop
        );
        let serial = executor.state.capture_architecture();
        let expected = executor
            .memory()
            .read(DST, BYTES as usize)
            .unwrap()
            .to_vec();
        let pending = (Arc::new(AtomicU32::new(0)), 0);
        let mut retired = 0;
        if Pool::get().is_some() {
            executor
                .memory_mut()
                .fill(DST, &[0], BYTES as usize)
                .unwrap();
            native.with_computation(
                executor.memory_mut(),
                &mut retired,
                pending.clone(),
                None,
                &mut |scope| {
                    assert!(scope.submit(1, &start));
                    let done = scope.wait(None).unwrap();
                    assert!(!done.requires_owner);
                    assert_eq!(
                        done.context.unwrap().cpu_mut().capture_architecture(),
                        serial
                    );
                },
            );
            assert!(retired > 0);
            assert_eq!(native.offload.worker_retired, retired);
            assert_eq!(native.offload.whole_worker_jobs, 1);
            assert_eq!(
                executor.memory().read(DST, BYTES as usize).unwrap(),
                expected
            );
        }

        if Pool::get().is_some_and(|pool| pool.limit >= 2) {
            executor.restore_context(start.as_ref().unwrap()).unwrap();
            assert_eq!(
                executor.run(inner, 1000).unwrap(),
                crate::RunOutcome::ReachedStop
            );
            executor.state.regs[1] = BYTES;
            let start = Some(executor.save_context().unwrap());
            assert_eq!(
                executor.run(inner_stop, 1 << 26).unwrap(),
                crate::RunOutcome::ReachedStop
            );
            let serial = executor.state.capture_architecture();
            let expected = executor
                .memory()
                .read(DST, BYTES as usize)
                .unwrap()
                .to_vec();
            native.prepare_job(
                executor.memory_mut(),
                inner_stop,
                start.as_ref().unwrap().cpu(),
            );
            let policy = native.plans.job(inner).unwrap();
            assert!(policy.splits);
            policy.per_iteration.set(Some((5, 50.0)));
            native.pace.set(Some(Pace::default()));
            executor
                .memory_mut()
                .fill(DST, &[0], BYTES as usize)
                .unwrap();
            native.with_computation(
                executor.memory_mut(),
                &mut retired,
                pending,
                None,
                &mut |scope| {
                    let done = scope.run_local(1, &start).unwrap();
                    assert!(!done.requires_owner);
                    assert!(done.helpers > Duration::ZERO);
                    assert_eq!(
                        done.context.unwrap().cpu_mut().capture_architecture(),
                        serial
                    );
                },
            );
            assert_eq!(native.diagnostics.split.splits, 1);
            assert!(native.diagnostics.split.blocks > 2);
            assert_eq!(
                executor.memory().read(DST, BYTES as usize).unwrap(),
                expected
            );
        }
    }

    // spec: A64-OPT-1 A64-TR-9 A64F-FP-4
    #[test]
    fn an_admitted_mmx_pixel_loop_splits_and_matches_serial() {
        let _pool = exclusive_pool();
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        // head: dst[i] = ((src[i] * alpha) >> 8) + dst[i] per 8-bit channel.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movd(mm0, dword_ptr(esi)).unwrap();
        a.movd(mm1, dword_ptr(edi)).unwrap();
        a.punpcklbw(mm0, mm7).unwrap();
        a.punpcklbw(mm1, mm7).unwrap();
        a.pmullw(mm0, mm6).unwrap();
        a.psrlw(mm0, 8).unwrap();
        a.paddw(mm0, mm1).unwrap();
        a.packuswb(mm0, mm7).unwrap();
        a.movd(dword_ptr(edi), mm0).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 4;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..N)
            .flat_map(|i| (i.wrapping_mul(0x1357_2461)).to_le_bytes())
            .collect();
        let dst: Vec<u8> = (0..N)
            .flat_map(|i| (i ^ 0x2468_1357).to_le_bytes())
            .collect();
        memory.write(SRC, &src).unwrap();
        let expected: Vec<u8> = src
            .iter()
            .zip(&dst)
            .map(|(&s, &d)| {
                ((u16::from(s) * 0x40) >> 8)
                    .saturating_add(u16::from(d))
                    .min(255) as u8
            })
            .collect();
        executor.state.eip = CODE;
        executor.state.regs[1] = N;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        executor.state.x87.status = 5 << 11;
        executor.state.x87.tag = 0x5555;
        executor.state.x87.regs = std::array::from_fn(|n| {
            adv_cpu_core::X87Register::from_parts(
                if n == 7 { 0 } else { 0x0040_0040_0040_0040 },
                0x3fff,
            )
        });
        executor.state.refresh_mmx();
        let start = Some(executor.save_context().unwrap());
        let reset = |memory: &mut Memory| memory.write(DST, &dst).unwrap();
        let (retired, final_context) = whole_then_split(
            &mut executor,
            &mut native,
            &start,
            stop,
            reset,
            &[(DST, len)],
        );
        assert_eq!(retired, u64::from(N) * 13);
        assert_eq!(executor.memory().read(DST, len).unwrap(), expected);
        let cpu = final_context.cpu();
        assert_eq!(cpu.x87.top(), 0);
        assert_eq!(cpu.x87.tag, 0);
        assert_eq!(cpu.x87.regs[0].sign_exponent(), 0xffff);
        assert_eq!(cpu.x87.regs[1].sign_exponent(), 0xffff);
        assert_eq!(cpu.x87.regs[6].sign_exponent(), 0x3fff);
        assert_eq!(cpu.x87.regs[7].sign_exponent(), 0x3fff);

        // A block must also finish when no optimized version accepts its entry.
        reset(executor.memory_mut());
        let mut blocks = stopped_blocks(&executor, &native, &start, 1);
        blocks.code.optimized = None;
        let mut drained = Drained::default();
        blocks.run_block(
            0,
            0,
            &mut Runtime::new(std::ptr::null_mut(), blocks.entry.window),
            &mut ExecuteScratch::default(),
            &blocks.signals,
            &mut drained,
        );
        let (prefix, _) = blocks.finish(1, drained);
        assert_eq!(prefix.retired, u64::from(blocks.size) * 13);
        let bytes = blocks.size as usize * 4;
        assert_eq!(
            executor.memory().read(DST, bytes).unwrap(),
            &expected[..bytes]
        );
        assert_eq!(
            prefix.context.unwrap().cpu().x87.regs[7].sign_exponent(),
            0x3fff
        );
    }

    // spec: A64-OPT-1 A64-TR-9
    #[test]
    fn an_admitted_masked_store_loop_splits_and_matches_serial() {
        let _pool = exclusive_pool();
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        // head: the first twelve bytes of dst[i] = src[i] + xmm6, per dword.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movups(xmm0, xmmword_ptr(esi)).unwrap();
        a.paddd(xmm0, xmm6).unwrap();
        a.maskmovdqu(xmm0, xmm7).unwrap();
        a.add(esi, 16).unwrap();
        a.add(edi, 16).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let count = N;
        let len = count as usize * 16;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..count * 4)
            .flat_map(|i| (i.wrapping_mul(0x1357_2461)).to_le_bytes())
            .collect();
        let dst: Vec<u8> = (0..count * 4)
            .flat_map(|i| (i ^ 0x2468_1357).to_le_bytes())
            .collect();
        memory.write(SRC, &src).unwrap();
        let expected: Vec<u8> = src
            .chunks(4)
            .zip(dst.chunks(4))
            .enumerate()
            .flat_map(|(i, (s, d))| {
                if i % 4 == 3 {
                    d.to_vec()
                } else {
                    let s = u32::from_le_bytes(s.try_into().unwrap());
                    s.wrapping_add(0x0101_0101).to_le_bytes().to_vec()
                }
            })
            .collect();
        executor.state.eip = CODE;
        executor.state.regs[1] = count;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        executor.state.xmm[6] = [1; 16];
        executor.state.xmm[7] = std::array::from_fn(|n| if n < 12 { 0x80 } else { 0x7f });
        let start = Some(executor.save_context().unwrap());
        let reset = |memory: &mut Memory| memory.write(DST, &dst).unwrap();
        let (retired, _) = whole_then_split(
            &mut executor,
            &mut native,
            &start,
            stop,
            reset,
            &[(DST, len)],
        );
        assert_eq!(retired, u64::from(count) * 7);
        assert_eq!(executor.memory().read(DST, len).unwrap(), expected);
    }

    // spec: A64-TR-9
    #[test]
    fn copy_loops_counted_by_shifted_and_masked_lengths_split_and_match_serial() {
        let _pool = exclusive_pool();
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        const FROM: u32 = 0x1000_0000;
        const TO: u32 = 0x3000_0000;
        const LEN: u32 = 0x17;
        const STRIDE: u32 = 0x20;
        // Each row copies LEN bytes: LEN >> 2 dwords, guarded against zero,
        // then LEN & 3 bytes, as inlined copies do.
        let mut a = CodeAssembler::new(32).unwrap();
        let (mut head, mut words, mut bytes, mut tail, mut next) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut head).unwrap();
        a.mov(ecx, dword_ptr(ebx)).unwrap();
        a.mov(eax, ecx).unwrap();
        a.xor(edx, edx).unwrap();
        a.shr(ecx, 2).unwrap();
        a.je(tail).unwrap();
        a.set_label(&mut words).unwrap();
        a.movss(xmm0, dword_ptr(esi + edx)).unwrap();
        a.movss(dword_ptr(edi + edx), xmm0).unwrap();
        a.add(edx, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(words).unwrap();
        a.set_label(&mut tail).unwrap();
        a.and(eax, 3).unwrap();
        a.je(next).unwrap();
        a.set_label(&mut bytes).unwrap();
        a.mov(cl, byte_ptr(esi + edx)).unwrap();
        a.mov(byte_ptr(edi + edx), cl).unwrap();
        a.inc(edx).unwrap();
        a.dec(eax).unwrap();
        a.jne(bytes).unwrap();
        a.set_label(&mut next).unwrap();
        a.add(esi, STRIDE).unwrap();
        a.add(edi, STRIDE).unwrap();
        a.dec(ebp).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * STRIDE as usize;
        let rows = N;
        let memory = executor.memory_mut();
        memory.map(FROM, len, READ | WRITE).unwrap();
        memory.map(TO, len, READ | WRITE).unwrap();
        memory.map(INPUT, 0x4000, READ | WRITE).unwrap();
        memory.write(INPUT, &LEN.to_le_bytes()).unwrap();
        let src: Vec<u8> = (0..len as u32)
            .map(|i| (i.wrapping_mul(37) >> 3) as u8)
            .collect();
        let dst = vec![0xa5u8; len];
        memory.write(FROM, &src).unwrap();
        let expected: Vec<u8> = (0..len)
            .map(|i| {
                if (i as u32 % STRIDE) < LEN {
                    src[i]
                } else {
                    0xa5
                }
            })
            .collect();
        executor.state.eip = CODE;
        executor.state.regs[3] = INPUT;
        executor.state.regs[5] = rows;
        executor.state.regs[6] = FROM;
        executor.state.regs[7] = TO;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        let start = Some(executor.save_context().unwrap());
        let reset = |memory: &mut Memory| memory.write(TO, &dst).unwrap();
        whole_then_split(
            &mut executor,
            &mut native,
            &start,
            stop,
            reset,
            &[(TO, len)],
        );
        assert_eq!(executor.memory().read(TO, len).unwrap(), expected);
    }

    // spec: A64-OPT-1 A64-TR-9 A64F-FP-4
    #[test]
    fn an_mmx_accumulator_loop_refuses_split_and_runs_serially() {
        const COUNT: u32 = 4096;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.paddw(mm0, qword_ptr(esi)).unwrap();
        a.movq(qword_ptr(edi), mm0).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = COUNT as usize * 8;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        let mut acc = [1u16, 2, 3, 4];
        let mut src = Vec::with_capacity(len);
        let mut expected_dst = Vec::with_capacity(len);
        for i in 0..COUNT {
            for (lane, acc_lane) in acc.iter_mut().enumerate() {
                let w = ((i * 5 + lane as u32) as u16).wrapping_mul(17);
                *acc_lane = acc_lane.wrapping_add(w);
                src.extend_from_slice(&w.to_le_bytes());
                expected_dst.extend_from_slice(&acc_lane.to_le_bytes());
            }
        }
        memory.write(SRC, &src).unwrap();
        let expected_mm0 = u64::from_le_bytes(
            acc.iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        );
        let seed_mm0 = u64::from_le_bytes(
            [1u16, 2, 3, 4]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        );
        executor.state.eip = CODE;
        executor.state.regs[1] = COUNT;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        executor.state.x87.regs[0] = adv_cpu_core::X87Register::from_parts(seed_mm0, 0x3fff);
        executor.state.refresh_mmx();
        let start = Some(executor.save_context().unwrap());
        let mut cpu = start.as_ref().unwrap().cpu().clone();
        native.prepare_job(executor.memory_mut(), stop, &cpu);
        native.set_computation_offer(true, None);
        let offer = native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                1 << 16,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(offer.exit, Exit::Computation);
        assert!(!native.worker_jobs[&CODE].proof.splits());
        let mut retired = 0;
        let mut done = None;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |scope| done = scope.run_local(1, &start),
        );
        let done = done.expect("admitted serial loop");
        assert_eq!(done.retired, u64::from(COUNT) * 6);
        assert_eq!(done.optimized, done.retired);
        assert_eq!(executor.memory().read(DST, len).unwrap(), expected_dst);
        let cpu = done.context.as_ref().unwrap().cpu();
        assert_eq!(cpu.mmx[0], expected_mm0);
        assert_eq!(cpu.x87.regs[0].sign_exponent(), 0xffff);
    }

    // spec: A64-OPT-1 A64F-FP-4
    #[test]
    fn pending_x87_exception_denies_mmx_computation_admission() {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.paddw(mm0, qword_ptr(esi)).unwrap();
        a.movq(qword_ptr(edi), mm0).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let words = a.assemble(u64::from(CODE)).unwrap();
        let stop = CODE + words.len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(SRC, 0x4000, READ | WRITE)
            .unwrap();
        executor
            .memory_mut()
            .map(DST, 0x4000, READ | WRITE)
            .unwrap();
        executor.state.eip = CODE;
        executor.state.regs[1] = 4;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        executor.state.x87.control = 0x27f;
        executor.state.x87.status = 0;
        executor.state.refresh_mmx();
        let clean = Some(executor.save_context().unwrap());
        executor.state.x87.control = 0x27e;
        executor.state.x87.status = 0x81;
        let pending = Some(executor.save_context().unwrap());
        let mut cpu = clean.as_ref().unwrap().cpu().clone();
        native.prepare_job(executor.memory_mut(), stop, &cpu);
        native.set_computation_offer(true, None);
        let offer = native
            .run(
                &mut cpu,
                executor.memory_mut(),
                stop,
                1 << 16,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(offer.exit, Exit::Computation);
        // Install the optimized form first, then enter with a pending x87 exception.
        let mut retired = 0;
        let mut clean_done = None;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |scope| clean_done = scope.run_local(1, &clean),
        );
        assert!(clean_done.unwrap().optimized > 0);
        assert!(native.worker_jobs[&CODE].code.optimized.is_some());
        let mut pending_done = None;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |scope| pending_done = scope.run_local(2, &pending),
        );
        let done = pending_done.unwrap();
        assert_eq!(done.optimized, 0);
        assert_eq!(done.retired, 0);
        assert!(done.requires_owner);
        let mut owner_cpu = done.context.unwrap().cpu().clone();
        assert_eq!(owner_cpu.eip, CODE);
        // Owner fallback runs the ordinary path and leaves to raise #MF at CODE.
        native.set_computation_offer(false, None);
        let fallback = native
            .run(
                &mut owner_cpu,
                executor.memory_mut(),
                stop,
                1000,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (fallback.exit, fallback.retired, owner_cpu.eip),
            (Exit::Event(crate::runtime::Event::PendingX87), 0, CODE)
        );
        let mut native_exec = Executor::address_space().unwrap();
        let mut interp_exec = Executor::interpreted_address_space().unwrap();
        interp_exec.interpreter_only = true;
        for exec in [&mut native_exec, &mut interp_exec] {
            exec.memory_mut().map(CODE, 0x4000, READ | WRITE).unwrap();
            exec.memory_mut().write(CODE, &words).unwrap();
            exec.memory_mut()
                .protect(CODE, 0x4000, READ | EXEC)
                .unwrap();
            exec.memory_mut().map(SRC, 0x4000, READ | WRITE).unwrap();
            exec.memory_mut().map(DST, 0x4000, READ | WRITE).unwrap();
            exec.state = owner_cpu.clone();
        }
        let native_out = native_exec.run(stop, 1000).unwrap();
        let interp_out = interp_exec.run(stop, 1000).unwrap();
        assert_eq!(
            native_out,
            adv_cpu_core::RunOutcome::Trap {
                pc: CODE,
                vector: 16
            }
        );
        assert_eq!(native_out, interp_out);
        native_exec.state.fuel = 0;
        interp_exec.state.fuel = 0;
        assert_eq!(native_exec.state, interp_exec.state);
    }

    // spec: A64-OPT-1 A64-OPT-6 A64F-FP-4 A64-VER-1
    #[test]
    fn mmx_optimized_matches_interpreter_across_flagm_cuts_and_faults() {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movd(mm0, dword_ptr(esi)).unwrap();
        a.movd(mm1, dword_ptr(edi)).unwrap();
        a.punpcklbw(mm0, mm7).unwrap();
        a.punpcklbw(mm1, mm7).unwrap();
        a.pmullw(mm0, mm6).unwrap();
        a.psrlw(mm0, 8).unwrap();
        a.paddw(mm0, mm1).unwrap();
        a.packuswb(mm0, mm7).unwrap();
        a.movd(dword_ptr(edi), mm0).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let words = a.assemble(u64::from(CODE)).unwrap();
        let stop = CODE + words.len() as u32 - 1;
        let host = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize).max(0x4000);
        for flagm in [false, true] {
            for emms_before in [false, true] {
                // Case 1: budget cut (deadline recall) + full resume vs interpreter.
                const COUNT: u32 = 8192;
                let len = (COUNT as usize * 4).max(host);
                let mut a_prog = CodeAssembler::new(32).unwrap();
                let mut h = a_prog.create_label();
                a_prog.set_label(&mut h).unwrap();
                a_prog.movd(mm0, dword_ptr(esi)).unwrap();
                a_prog.movd(mm1, dword_ptr(edi)).unwrap();
                a_prog.punpcklbw(mm0, mm7).unwrap();
                a_prog.punpcklbw(mm1, mm7).unwrap();
                a_prog.pmullw(mm0, mm6).unwrap();
                a_prog.psrlw(mm0, 8).unwrap();
                a_prog.paddw(mm0, mm1).unwrap();
                a_prog.packuswb(mm0, mm7).unwrap();
                a_prog.movd(dword_ptr(edi), mm0).unwrap();
                a_prog.add(esi, 4).unwrap();
                a_prog.add(edi, 4).unwrap();
                a_prog.dec(ecx).unwrap();
                a_prog.jne(h).unwrap();
                a_prog.int3().unwrap();
                let src: Vec<u8> = (0..COUNT)
                    .flat_map(|i| i.wrapping_mul(0x1357_2461).to_le_bytes())
                    .collect();
                let dst: Vec<u8> = (0..COUNT)
                    .flat_map(|i| (i ^ 0x2468_1357).to_le_bytes())
                    .collect();
                let init = |exec: &mut Executor, count: u32, start_src: u32| {
                    exec.memory_mut().write(SRC, &src).unwrap();
                    exec.memory_mut().write(DST, &dst).unwrap();
                    exec.state.eip = CODE;
                    exec.state.eflags = 0x202;
                    exec.state.regs = [0; 8];
                    exec.state.regs[1] = count;
                    exec.state.regs[6] = start_src;
                    exec.state.regs[7] = DST;
                    exec.state.mxcsr = 0x1f80;
                    exec.state.x87.control = 0x27f;
                    if emms_before {
                        exec.state.x87.status = 0;
                        exec.state.x87.tag = 0xffff;
                    } else {
                        exec.state.x87.status = 5 << 11;
                        exec.state.x87.tag = 0x5555;
                    }
                    exec.state.x87.regs = std::array::from_fn(|n| {
                        adv_cpu_core::X87Register::from_parts(
                            if n == 7 { 0 } else { 0x0040_0040_0040_0040 },
                            0x3fff,
                        )
                    });
                    exec.state.refresh_mmx();
                };
                let (mut executor, mut native) = fixture(&mut a_prog);
                native.features.flagm = flagm;
                executor.memory_mut().map(SRC, len, READ | WRITE).unwrap();
                executor.memory_mut().map(DST, len, READ | WRITE).unwrap();
                init(&mut executor, COUNT, SRC);
                let mut interp = Executor::interpreted_address_space().unwrap();
                interp.interpreter_only = true;
                interp.memory_mut().map(CODE, 0x4000, READ | WRITE).unwrap();
                interp.memory_mut().write(CODE, &words).unwrap();
                interp
                    .memory_mut()
                    .protect(CODE, 0x4000, READ | EXEC)
                    .unwrap();
                interp.memory_mut().map(SRC, len, READ | WRITE).unwrap();
                interp.memory_mut().map(DST, len, READ | WRITE).unwrap();
                init(&mut interp, COUNT, SRC);

                let start = Some(executor.save_context().unwrap());
                let mut cpu = start.as_ref().unwrap().cpu().clone();
                native.prepare_job(executor.memory_mut(), stop, &cpu);
                native.set_computation_offer(true, None);
                let offer = native
                    .run(
                        &mut cpu,
                        executor.memory_mut(),
                        stop,
                        1 << 16,
                        std::ptr::null_mut(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(offer.exit, Exit::Computation);
                native.install_optimized(true);
                let prepared = &native.worker_jobs[&CODE];
                assert!(prepared.code.optimized.is_some());
                let entry = Entry {
                    enter: native.code.enter,
                    opt_enter: native.code.opt_enter,
                    window: native.runtime.window,
                    alias: alias_base(executor.memory()),
                    fault: native.code.stubs.fault,
                    code_generation: native.code.sync_generation(),
                };
                let signals = Signals {
                    recall: Arc::new(AtomicU32::new(0)),
                    pending: (
                        Arc::new(AtomicU32::new(adv_sync::pending::DEADLINE)),
                        adv_sync::pending::DEADLINE,
                    ),
                };
                let mut retired = 0;
                let cut = run(
                    &mut Runtime::new(std::ptr::null_mut(), 0),
                    1,
                    start.clone().unwrap(),
                    entry,
                    (&prepared.code, 0),
                    (&signals, LOCAL),
                    (&mut ExecuteScratch::default(), Timing::Whole),
                )
                .completion;
                assert!(cut.optimized > 0 && cut.retired < u64::from(COUNT) * 13);
                assert_eq!(
                    interp.run(stop, cut.retired).unwrap(),
                    adv_cpu_core::RunOutcome::Budget
                );
                interp.state.refresh_mmx();
                let mid = cut.context.as_ref().unwrap().cpu();
                assert_eq!(
                    (mid.eip, mid.regs, mid.eflags),
                    (interp.state.eip, interp.state.regs, interp.state.eflags)
                );
                assert_eq!(
                    (mid.x87.top(), mid.x87.tag),
                    (interp.state.x87.top(), interp.state.x87.tag)
                );
                assert_eq!(mid.mmx[2..], interp.state.mmx[2..]);
                assert_eq!(mid.x87.regs[2..], interp.state.x87.regs[2..]);
                assert_eq!(
                    executor.memory().read(DST, COUNT as usize * 4).unwrap(),
                    interp.memory().read(DST, COUNT as usize * 4).unwrap()
                );
                let mut rest = None;
                native.with_computation(
                    executor.memory_mut(),
                    &mut retired,
                    (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
                    None,
                    &mut |scope| rest = scope.run_local(2, &cut.context),
                );
                let rest = rest.expect("resumed mmx job");
                assert_eq!(rest.optimized, rest.retired);
                assert_eq!(cut.retired + rest.retired, u64::from(COUNT) * 13);
                assert_eq!(
                    interp.run(stop, 200_000).unwrap(),
                    adv_cpu_core::RunOutcome::ReachedStop
                );
                interp.state.refresh_mmx();
                interp.state.fuel = 0;
                assert_eq!(rest.context.as_ref().unwrap().cpu(), &interp.state);
                assert_eq!(
                    executor.memory().read(DST, COUNT as usize * 4).unwrap(),
                    interp.memory().read(DST, COUNT as usize * 4).unwrap()
                );

                // Case 2: unmapped page-crossing fault on iter 1 vs iter 2+.
                for iter1 in [true, false] {
                    let start_src = if iter1 {
                        SRC + len as u32 - 2
                    } else {
                        SRC + len as u32 - 6
                    };
                    init(&mut executor, 8, start_src);
                    init(&mut interp, 8, start_src);
                    let f_start = executor.save_context().unwrap();
                    let clean_signals = Signals {
                        recall: Arc::new(AtomicU32::new(0)),
                        pending: (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
                    };
                    let fault_entry = Entry {
                        alias: native.runtime.window,
                        ..entry
                    };
                    let done = run(
                        &mut Runtime::new(std::ptr::null_mut(), 0),
                        3,
                        f_start,
                        fault_entry,
                        (&native.worker_jobs[&CODE].code, 0),
                        (&clean_signals, LOCAL),
                        (&mut ExecuteScratch::default(), Timing::Whole),
                    );
                    assert_eq!(done.admitted, Some(true));
                    let faulted = done.completion;
                    assert!(!faulted.requires_owner);
                    assert_eq!(faulted.retired, if iter1 { 0 } else { 13 });
                    let outcome = interp.run(stop, 10_000).unwrap();
                    assert!(matches!(
                        outcome,
                        adv_cpu_core::RunOutcome::ReadFault { .. }
                    ));
                    interp.state.refresh_mmx();
                    let fault_cpu = faulted.context.as_ref().unwrap().cpu();
                    assert_eq!(
                        (fault_cpu.eip, fault_cpu.regs, fault_cpu.eflags),
                        (interp.state.eip, interp.state.regs, interp.state.eflags)
                    );
                    assert_eq!(
                        (fault_cpu.x87.top(), fault_cpu.x87.tag),
                        (interp.state.x87.top(), interp.state.x87.tag)
                    );
                    if iter1 {
                        interp.state.fuel = 0;
                        interp.state.fault_addr = 0;
                        assert_eq!(fault_cpu, &interp.state);
                    } else {
                        assert_eq!(fault_cpu.mmx[2..], interp.state.mmx[2..]);
                        assert_eq!(fault_cpu.x87.regs[2..], interp.state.x87.regs[2..]);
                    }
                    assert_eq!(
                        executor.memory().read(DST, 32).unwrap(),
                        interp.memory().read(DST, 32).unwrap()
                    );
                }
            }
        }
    }

    // spec: A64-TR-9
    #[test]
    fn blocks_run_frame_writing_iterations_on_private_frames() {
        let _pool = exclusive_pool();
        fn word(executor: &Executor, addr: u32) -> u32 {
            u32::from_le_bytes(executor.memory().read(addr, 4).unwrap().try_into().unwrap())
        }
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        const STACK: u32 = 0x300_0000;
        const ESP_START: u32 = STACK + 0x8000;
        // head: the source pointer lives in an affine frame dword, the sum
        // in a private one, and a push and pop move ESP inside the body.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(ebx, dword_ptr(esp + 12)).unwrap();
        a.mov(eax, dword_ptr(ebx)).unwrap();
        a.add(dword_ptr(esp + 12), 4).unwrap();
        a.mov(dword_ptr(esp + 8), eax).unwrap();
        a.mov(edx, dword_ptr(esp + 8)).unwrap();
        a.add(edx, dword_ptr(edi)).unwrap();
        a.shr(edx, 1).unwrap();
        a.push(edx).unwrap();
        a.pop(eax).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 4;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        memory.map(STACK, 0x1_0000, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..N).flat_map(|i| (i * 7).to_le_bytes()).collect();
        let dst: Vec<u8> = (0..N).flat_map(|i| (i ^ 0x5555).to_le_bytes()).collect();
        memory.write(SRC, &src).unwrap();
        executor.state.eip = CODE;
        executor.state.regs[1] = N;
        executor.state.regs[4] = ESP_START;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        let start = Some(executor.save_context().unwrap());
        let reset = |memory: &mut Memory| {
            memory.write(DST, &dst).unwrap();
            memory.write(STACK, &[0; 0x1_0000]).unwrap();
            memory.write(ESP_START + 12, &SRC.to_le_bytes()).unwrap();
        };
        // The real frame span is [ESP - 4, ESP + 16).
        let check = [(DST, len), (ESP_START - 4, 20)];
        let (_, whole) = whole_then_split(&mut executor, &mut native, &start, stop, reset, &check);
        assert_eq!(whole.cpu().regs[4], ESP_START);
        let last = ((N - 1) * 7 + ((N - 1) ^ 0x5555)) >> 1;
        assert_eq!(word(&executor, DST + 4 * (N - 1)), last);
        assert_eq!(word(&executor, ESP_START + 12), SRC + 4 * N);
        assert_eq!(word(&executor, ESP_START - 4), last);
    }

    // spec: A64-TR-9
    #[test]
    fn private_frames_stay_below_the_words_at_esp() {
        let _pool = exclusive_pool();
        fn word(executor: &Executor, addr: u32) -> u32 {
            u32::from_le_bytes(executor.memory().read(addr, 4).unwrap().try_into().unwrap())
        }
        if Pool::get().is_none_or(|pool| pool.limit < 2) {
            return;
        }
        const STACK: u32 = 0x300_0000;
        const ESP_START: u32 = STACK + 0x8000;
        // Saved registers sit at [ESP, ESP + 16); the loop's frame span,
        // [ESP + 16, ESP + 0x44), is narrower than a stride but ends above it.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(esp + 16), eax).unwrap();
        a.mov(edx, dword_ptr(esp + 16)).unwrap();
        a.mov(dword_ptr(edi), edx).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.sub(dword_ptr(esp + 0x40), 1).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = N as usize * 4;
        let memory = executor.memory_mut();
        memory.map(SRC, len, READ | WRITE).unwrap();
        memory.map(DST, len, READ | WRITE).unwrap();
        memory.map(STACK, 0x1_0000, READ | WRITE).unwrap();
        let src: Vec<u8> = (0..N).flat_map(|i| (i * 7).to_le_bytes()).collect();
        memory.write(SRC, &src).unwrap();
        executor.state.eip = CODE;
        executor.state.regs[4] = ESP_START;
        executor.state.regs[6] = SRC;
        executor.state.regs[7] = DST;
        executor.state.mxcsr = 0x1f80;
        let start = Some(executor.save_context().unwrap());
        let saved: Vec<u8> = (1..=4u32)
            .flat_map(|i| (i * 0x1111_1111).to_le_bytes())
            .collect();
        let reset = |memory: &mut Memory| {
            memory.write(DST, &vec![0; len]).unwrap();
            memory.write(STACK, &[0; 0x1_0000]).unwrap();
            memory.write(ESP_START, &saved).unwrap();
            memory.write(ESP_START + 0x40, &N.to_le_bytes()).unwrap();
        };
        let check = [(DST, len), (ESP_START, 0x44)];
        let (_, whole) = whole_then_split(&mut executor, &mut native, &start, stop, reset, &check);
        assert_eq!(whole.cpu().regs[4], ESP_START);
        assert_eq!(executor.memory().read(ESP_START, 16).unwrap(), saved);
        assert_eq!(word(&executor, DST + 4 * (N - 1)), (N - 1) * 7);
    }

    // spec: A64-OPT-1 A64-OPT-14
    #[test]
    fn page_grants_follow_protection_and_watch_code() {
        let _pool = exclusive_pool();
        let mut a = CodeAssembler::new(32).unwrap();
        a.nop().unwrap();
        let mut loop_head = a.create_label();
        a.set_label(&mut loop_head).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(loop_head).unwrap();
        let head = CODE + 1;
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        {
            let memory = executor.memory_mut();
            memory.map(INPUT, 0x2_0000, READ | WRITE).unwrap();
            memory.map(OUTPUT, 0x2_0000, READ | WRITE).unwrap();
        }
        native.first_visits = false;
        native.set_computation_offer(true, None);
        let mut init_regs = [0u32; 8];
        init_regs[1] = 20_000;
        init_regs[6] = INPUT;
        init_regs[7] = OUTPUT;
        let mut cpu = CpuState {
            eip: CODE,
            regs: init_regs,
            ..Default::default()
        };
        cpu.eip = head;
        native.prepare_job(executor.memory_mut(), stop, &cpu);
        let prepared = &native.worker_jobs[&head];
        let key = (head, None);
        let memory = executor.memory();

        // Initial check and sliding pointers inside the first page and across
        // the second page must all be admitted.
        cpu.eip = head;
        cpu.regs[1] = 4;
        cpu.regs[6] = INPUT;
        cpu.regs[7] = OUTPUT;
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, memory, &[])
                .is_some()
        );
        cpu.regs[6] = INPUT + 64;
        cpu.regs[7] = OUTPUT + 64;
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, memory, &[])
                .is_some()
        );
        cpu.regs[6] = INPUT + 0x1000;
        cpu.regs[7] = OUTPUT + 0x1000;
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, memory, &[])
                .is_some()
        );

        let evaluations = native.offload.admission.sites[&key].evaluations;
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, memory, &[])
                .is_some()
        );
        assert_eq!(
            native.offload.admission.sites[&key].evaluations,
            evaluations
        );
        // Removing read permission on the cached first input page invalidates it.
        executor.memory_mut().protect(INPUT, 4096, 0).unwrap();
        cpu.regs[6] = INPUT + 64;
        cpu.regs[7] = OUTPUT + 64;
        assert!(
            !native
                .offload
                .admission
                .ranges((key, prepared), &cpu, executor.memory(), &[])
                .is_some()
        );

        let evaluations = native.offload.admission.sites[&key].evaluations;
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, executor.memory(), &[])
                .is_none()
        );
        assert_eq!(
            native.offload.admission.sites[&key].evaluations,
            evaluations
        );

        // Restoring permissions re-admits; watching code inside the output page
        // rejects writes into the watched line while respecting exact ranges.
        executor
            .memory_mut()
            .protect(INPUT, 4096, READ | WRITE)
            .unwrap();
        assert!(
            native
                .offload
                .admission
                .ranges((key, prepared), &cpu, executor.memory(), &[])
                .is_some()
        );

        executor.memory_mut().watch_code(OUTPUT + 128, 64);
        cpu.regs[6] = INPUT + 128;
        cpu.regs[7] = OUTPUT + 128;
        assert!(
            !native
                .offload
                .admission
                .ranges((key, prepared), &cpu, executor.memory(), &[])
                .is_some()
        );
    }

    // spec: A64-CTL-10 A64-TR-9
    #[test]
    fn changing_the_middle_code_page_revokes_the_prepared_loop() {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        let nop = [0x66, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0];
        for _ in 0..930 {
            a.db(&nop).unwrap();
        }
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        assert!((CODE + 8192..CODE + 12288).contains(&stop));
        let (mut executor, mut native) = fixture(&mut a);
        let context = state(&mut executor, CODE, OUTPUT, 2);
        let memory = executor.memory_mut();
        let mut cpu = context.as_ref().unwrap().cpu().clone();
        native.prepare_job(memory, stop, &cpu);
        native.set_computation_offer(true, None);
        let result = native
            .run(&mut cpu, memory, stop, 1 << 16, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!(result.exit, Exit::Computation);
        assert!(native.unit_address(CODE).is_some());
        assert!(native.worker_jobs.contains_key(&CODE));
        let middle = CODE + 4096u32.div_ceil(nop.len() as u32) * nop.len() as u32;
        memory.write(middle, &[0xcc]).unwrap();
        native.invalidate(memory);
        assert!(native.unit_address(CODE).is_none());
        assert!(!native.worker_jobs.contains_key(&CODE));
    }

    // spec: A64A-ROLE-8 A64-CTL-4 A64-CTL-6 A64-CTL-9 A64-OPT-11
    #[test]
    fn an_inlined_return_mismatch_exits_with_the_committed_transfer() {
        const TARGET: u32 = CODE + 0x80;
        const STACK: u32 = OUTPUT + 0x5000;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut callee = a.create_label();
        let mut again = a.create_label();
        let mut end = a.create_label();
        a.call(callee).unwrap();
        a.set_label(&mut again).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.dec(ecx).unwrap();
        a.jne(again).unwrap();
        a.jmp(end).unwrap();
        a.set_label(&mut callee).unwrap();
        a.mov(dword_ptr(esp), TARGET).unwrap();
        a.mov(eax, 17).unwrap();
        a.ret().unwrap();
        a.set_label(&mut end).unwrap();
        a.int3().unwrap();
        let ret = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 2;

        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(OUTPUT, 0x8000, READ | WRITE)
            .unwrap();
        let mut initial = state(&mut executor, CODE, OUTPUT, 2).unwrap();
        initial.cpu_mut().regs[4] = STACK;
        let mut serial = initial.cpu().clone();
        let memory = executor.memory_mut();
        native.prepare_job(memory, TARGET, &serial);
        native.set_computation_offer(true, None);
        assert_eq!(
            native
                .run(&mut serial, memory, TARGET, 64, std::ptr::null_mut())
                .unwrap()
                .unwrap()
                .exit,
            Exit::Computation
        );
        native.set_computation_offer(false, None);
        let owner = native
            .run(&mut serial, memory, TARGET, 64, std::ptr::null_mut())
            .unwrap()
            .unwrap();
        assert_eq!((owner.exit, owner.retired), (Exit::Dispatch, 4));
        assert_eq!(native.diagnostics.optimized_runs, 0);
        assert_eq!(
            (serial.eip, serial.regs[4], serial.regs[0]),
            (TARGET, STACK, 17)
        );
        assert_eq!(
            serial.last_indirect_branch,
            adv_cpu_core::IndirectBranch {
                source: ret,
                target: TARGET,
                kind: adv_cpu_core::IndirectBranchKind::Return,
            }
        );
        memory.write(STACK - 4, &[0; 4]).unwrap();

        let dispatches = native.diagnostics.dispatches;
        let mut retired = 0;
        let mut done = None;
        let context = Some(initial);
        native.with_computation(
            memory,
            &mut retired,
            (Arc::new(AtomicU32::new(0)), 0),
            None,
            &mut |jobs| done = jobs.run_local(1, &context),
        );
        let done = done.expect("admitted inline call");
        assert!(done.requires_owner);
        assert_eq!((done.retired, retired), (4, 4));
        assert_eq!(done.context.unwrap().cpu(), &serial);
        assert_eq!(native.diagnostics.dispatches, dispatches);
        assert_eq!(memory.read(STACK - 4, 4).unwrap(), TARGET.to_le_bytes());
        assert_eq!(memory.read(OUTPUT, 4).unwrap(), [0; 4]);
    }

    // spec: A64-MEM-5 A64-MEM-9
    #[test]
    fn private_fault_capture_preserves_the_exact_prefix() {
        let _pool = exclusive_pool();
        let mut a = CodeAssembler::new(32).unwrap();
        a.mov(eax, 42).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.mov(ecx, dword_ptr(esi)).unwrap();
        a.int3().unwrap();
        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(OUTPUT, 0x4000, READ | WRITE)
            .unwrap();
        let mut work = Workspace::default();
        work.unit.build(
            executor.memory_mut(),
            CODE,
            &[],
            &|_, _| None,
            &|_| None,
            true,
        );
        let at = native.code.cache.next();
        let mut scratch = translate::Code::default();
        let emitted = compile::lower_computation(
            &work.unit,
            &mut scratch,
            CODE,
            native.features,
            at,
            native.code.stubs,
            (0x37f, false, None),
        )
        .unwrap();
        assert_eq!(native.code.cache.append(emitted.words), Some(at));
        native.code.cache.sync();
        let code = Code {
            frame: Arc::new([]),
            scoped_mmx: 0,
            scoped_gpr: 0,
            placed: WorkerCode {
                entry: at,
                end: at + emitted.words.len() * 4,
                sites: emitted
                    .sites
                    .iter()
                    .map(|&(offset, site)| (at + offset, site))
                    .collect(),
            },
            optimized: None,
        };
        let entry = Entry {
            enter: native.code.enter,
            opt_enter: native.code.opt_enter,
            window: native.runtime.window,
            // Point this fixture at the protected view to inject a fault.
            alias: native.runtime.window,
            fault: native.code.stubs.fault,
            code_generation: native.code.sync_generation(),
        };
        let first = state(&mut executor, CODE, OUTPUT, 31).unwrap();
        let mut second = state(&mut executor, CODE, OUTPUT + 4, 57).unwrap();
        second.cpu_mut().regs[6] += 0x4000;
        let (send, recv) = sync_channel(2);
        let signals = Signals {
            recall: Arc::new(AtomicU32::new(0)),
            pending: (Arc::new(AtomicU32::new(0)), 0),
        };
        let pool = Pool::get().expect("resident pool");
        // Inject an inaccessible read to exercise recovery. This does not
        // change any mapping during either run; the output bytes are disjoint.
        assert!(pool.submit(Job::Whole(Box::new(Task {
            id: 1,
            context: first,
            entry,
            code: code.clone(),
            once: false,
            scoped: None,
            signals: signals.clone(),
            done: send,
            wake: None,
        }))));
        let local = run(
            &mut Runtime::new(std::ptr::null_mut(), 0),
            2,
            second,
            entry,
            (&code, 0),
            (&signals, LOCAL),
            (&mut ExecuteScratch::default(), Timing::Whole),
        )
        .completion;
        for result in [
            local,
            recv.recv_timeout(Duration::from_secs(5))
                .unwrap()
                .completion,
        ] {
            assert!(result.requires_owner);
            assert_eq!(result.retired, 2);
            let context = result.context.unwrap();
            assert!(context.has_resume());
            assert_eq!(context.cpu().eip, CODE + 7);
            assert_eq!(context.cpu().regs[0], 42);
            assert_eq!(context.cpu().regs[1], if result.id == 1 { 31 } else { 57 });
            executor.restore_context(&context).unwrap();
            assert_eq!(
                executor.run(0, 16).unwrap(),
                adv_cpu_core::RunOutcome::ReadFault {
                    pc: CODE + 7,
                    address: if result.id == 1 {
                        INPUT
                    } else {
                        INPUT + 0x4000
                    },
                }
            );
        }
        assert_eq!(
            executor.memory().read(OUTPUT, 8).unwrap(),
            [42, 0, 0, 0, 42, 0, 0, 0]
        );
    }

    // spec: A64-CTL-7 A64-CTL-8 A64-TR-9 A64F-FP-7
    #[test]
    fn outer_iteration_returns_canonical_state_and_can_be_readmitted() {
        const INNER: u32 = 20_000;
        const ROWS: u32 = 3;
        let mut a = CodeAssembler::new(32).unwrap();
        let mut outer = a.create_label();
        let mut inner = a.create_label();
        a.set_label(&mut outer).unwrap();
        a.mov(ecx, INNER).unwrap();
        a.set_label(&mut inner).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fst(dword_ptr(edi)).unwrap();
        a.paddd(xmm0, xmm1).unwrap();
        a.movd(dword_ptr(edi + 4), xmm0).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(inner).unwrap();
        a.dec(ebx).unwrap();
        a.jne(outer).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        let len = (INNER * ROWS * 8) as usize;
        executor
            .memory_mut()
            .map(OUTPUT, 0x80000, READ | WRITE)
            .unwrap();
        let mut start = state(&mut executor, CODE, OUTPUT, 0).unwrap();
        let cpu = start.cpu_mut();
        cpu.regs[3] = ROWS;
        cpu.x87.control = 0x037f;
        cpu.x87.tag = 0xfff0;
        cpu.x87.regs[0] = adv_cpu_core::X87Register::from_parts(1 << 63, 0x3fff);
        cpu.x87.regs[1] = cpu.x87.regs[0];
        cpu.xmm[1] = [3; 16];
        cpu.eflags = 0x8d7;
        native.prepare_job(executor.memory_mut(), stop, start.cpu());
        native.set_computation_offer(true, None);
        assert_eq!(
            native
                .run(
                    &mut start.cpu().clone(),
                    executor.memory_mut(),
                    stop,
                    1 << 16,
                    std::ptr::null_mut(),
                )
                .unwrap()
                .unwrap()
                .exit,
            Exit::Computation,
        );
        native.code.cache.sync();

        // A separate ordinary translator stops at the same original head.
        let mut owner = Native::new(native.runtime.window as usize).unwrap();
        owner.first_visits = false;
        owner.keep_ordinary(CODE + 5); // The inner head follows mov ecx,imm32.
        owner.observe_stop(stop);
        let mut serial = start.clone();
        let mut first = None;
        let mut total = 0;
        loop {
            let result = owner
                .run(
                    serial.cpu_mut(),
                    executor.memory_mut(),
                    CODE,
                    1 << 16,
                    std::ptr::null_mut(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(result.exit, Exit::Dispatch);
            total += u64::from(result.retired);
            if serial.cpu().eip == CODE {
                serial.cpu_mut().refresh_mmx();
                first.get_or_insert_with(|| (serial.clone(), total));
            } else if serial.cpu().eip == stop {
                break;
            }
        }
        serial.cpu_mut().refresh_mmx();
        let (expected_first, first_retired) = first.unwrap();
        assert_eq!(first_retired, u64::from(INNER) * 7 + 3);
        assert_eq!(total, first_retired * u64::from(ROWS));
        let expected = executor.memory().read(OUTPUT, len).unwrap().to_vec();
        executor.memory_mut().fill(OUTPUT, &[0], len).unwrap();

        // Only actual deadline recalls activate the alternate fixed form.
        let entry = Entry {
            enter: native.code.enter,
            opt_enter: native.code.opt_enter,
            window: native.runtime.window,
            alias: alias_base(executor.memory()),
            fault: native.code.stubs.fault,
            code_generation: native.code.sync_generation(),
        };
        let prepared = native.plans.job(CODE).unwrap();
        let pending = Signals {
            recall: Arc::new(AtomicU32::new(0)),
            pending: (
                Arc::new(AtomicU32::new(adv_sync::pending::DEADLINE)),
                adv_sync::pending::DEADLINE,
            ),
        };
        for _ in 0..2 {
            let done = run(
                &mut Runtime::new(std::ptr::null_mut(), 0),
                1,
                start.clone(),
                entry,
                (&native.worker_jobs[&CODE].code, 0),
                (&pending, RECALL),
                (&mut ExecuteScratch::default(), Timing::Whole),
            );
            assert!(done.deadline_recall);
            prepared.observe(
                CODE,
                false,
                done.deadline_recall,
                &done.completion,
                COMPUTATION_SLICE,
            );
        }
        assert!(prepared.mode.get() == Mode::Trial);

        // A recalled iteration still finishes at its head (A64-CTL-8).
        let recalled = Signals {
            recall: Arc::new(AtomicU32::new(RECALL)),
            pending: (Arc::new(AtomicU32::new(0)), 0),
        };
        let done = run(
            &mut Runtime::new(std::ptr::null_mut(), 0),
            1,
            start.clone(),
            entry,
            (&native.worker_jobs[&CODE].code, 1),
            (&recalled, RECALL),
            (&mut ExecuteScratch::default(), Timing::Whole),
        )
        .completion;
        assert!(!done.requires_owner);
        assert_eq!(done.retired, first_retired);
        assert_eq!(done.context.unwrap().cpu(), expected_first.cpu());
        executor.memory_mut().fill(OUTPUT, &[0], len).unwrap();

        let mut context = Some(start);
        let mut retired = 0;
        native.with_computation(
            executor.memory_mut(),
            &mut retired,
            (Arc::new(AtomicU32::new(0)), adv_sync::pending::DEADLINE),
            None,
            &mut |scope| {
                let done = scope.run_local(1, &context).expect("outer iteration");
                assert!(!done.requires_owner);
                assert_eq!(done.retired, first_retired);
                assert_eq!(done.context.as_ref().unwrap().cpu(), expected_first.cpu());
                context = done.context;
                while context.as_ref().unwrap().cpu().eip != stop {
                    let done = scope.run_local(1, &context).expect("fresh root admission");
                    assert!(!done.requires_owner);
                    context = done.context;
                }
            },
        );
        assert_eq!(retired, total);
        assert_eq!(context.as_ref().unwrap().cpu(), serial.cpu());
        assert_eq!(executor.memory().read(OUTPUT, len).unwrap(), expected);

        // A short row disables only that form, even if old whole-job
        // completions arrive after the trial has been selected.
        let prepared = native.plans.job(CODE).unwrap();
        prepared.mode.set(Mode::Trial);
        let mut sample = Done {
            completion: Completion {
                id: 1,
                context: Some(expected_first),
                retired: first_retired,
                optimized: 0,
                elapsed: Duration::from_micros(10),
                helpers: Duration::ZERO,
                requires_owner: false,
            },
            deadline_recall: false,
            admitted: None,
            rows: 0,
            scope: None,
            fp: crate::runtime::FpCounters::default(),
            speculation: crate::native::RegionSpeculation::default(),
        };
        prepared.observe(
            CODE,
            false,
            sample.deadline_recall,
            &sample.completion,
            COMPUTATION_SLICE,
        );
        assert!(prepared.mode.get() == Mode::Trial);
        prepared.observe(
            CODE,
            true,
            sample.deadline_recall,
            &sample.completion,
            COMPUTATION_SLICE,
        );
        assert!(prepared.mode.get() == Mode::WholeOnly);
        prepared.mode.set(Mode::Trial);
        sample.completion.elapsed = Duration::from_micros(100);
        prepared.observe(
            CODE,
            true,
            sample.deadline_recall,
            &sample.completion,
            COMPUTATION_SLICE,
        );
        assert!(prepared.mode.get() == Mode::Iteration);
    }

    // spec: A64-CTL-7 A64-CTL-8 A64-TR-9 A64F-FP-7
    #[test]
    fn floating_and_integer_state_agree_after_refills_and_recall() {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fst(dword_ptr(edi)).unwrap();
        a.paddd(xmm0, xmm1).unwrap();
        a.movd(dword_ptr(edi + 4), xmm0).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(OUTPUT, SPACE as usize * 2, READ | WRITE)
            .unwrap();
        let mut start = state(&mut executor, CODE, OUTPUT, COUNT).unwrap();
        let cpu = start.cpu_mut();
        cpu.x87.control = 0x037f;
        cpu.x87.tag = 0xfff0;
        cpu.x87.regs[0] = adv_cpu_core::X87Register::from_parts(1 << 63, 0x3fff);
        cpu.x87.regs[1] = cpu.x87.regs[0];
        cpu.xmm[1] = [3; 16];
        cpu.eflags = 0x8d7;

        native.prepare_job(executor.memory_mut(), stop, start.cpu());
        native.set_computation_offer(true, None);
        let mut state = start.cpu().clone();
        assert_eq!(
            native
                .run(
                    &mut state,
                    executor.memory_mut(),
                    stop,
                    1 << 16,
                    std::ptr::null_mut()
                )
                .unwrap()
                .unwrap()
                .exit,
            Exit::Computation
        );
        let entry = Entry {
            enter: native.code.enter,
            opt_enter: native.code.opt_enter,
            window: native.runtime.window,
            alias: alias_base(executor.memory()),
            fault: native.code.stubs.fault,
            code_generation: native.code.sync_generation(),
        };
        let code = native
            .worker_jobs
            .get(&CODE)
            .expect("prepared x87 and SIMD")
            .code
            .clone();
        native.code.cache.sync();
        native.set_computation_offer(false, None);
        let mut serial = start.clone();
        let run_owner =
            |context: &mut ExecutionContext, native: &mut Native, executor: &mut Executor| {
                let mut retired = 0;
                while context.cpu().eip != stop {
                    let result = native
                        .run(
                            context.cpu_mut(),
                            executor.memory_mut(),
                            stop,
                            1 << 16,
                            std::ptr::null_mut(),
                        )
                        .unwrap()
                        .unwrap();
                    assert_eq!(result.exit, Exit::Dispatch);
                    assert_ne!(result.retired, 0);
                    retired += u64::from(result.retired);
                }
                context.cpu_mut().refresh_mmx();
                retired
            };
        let total = run_owner(&mut serial, &mut native, &mut executor);
        assert_eq!(total, u64::from(COUNT) * 7);
        let len = COUNT as usize * 8;
        let expected = executor.memory().read(OUTPUT, len).unwrap().to_vec();
        for pending in [0, adv_sync::pending::DEADLINE] {
            executor.memory_mut().fill(OUTPUT, &[0], len).unwrap();
            let signals = Signals {
                recall: Arc::new(AtomicU32::new(0)),
                pending: (
                    Arc::new(AtomicU32::new(pending)),
                    adv_sync::pending::DEADLINE,
                ),
            };
            let done = run(
                &mut Runtime::new(std::ptr::null_mut(), 0),
                3,
                start.clone(),
                entry,
                (&code, 0),
                (&signals, LOCAL),
                (&mut ExecuteScratch::default(), Timing::Whole),
            )
            .completion;
            // A pending deadline finishes the iteration and returns at the head.
            assert!(!done.requires_owner);
            if pending != 0 {
                assert_eq!(done.retired, u64::from(COMPUTATION_SLICE / 7 * 7 + 7));
            }
            let mut context = done.context.unwrap();
            let suffix = run_owner(&mut context, &mut native, &mut executor);
            assert_eq!(done.retired + suffix, total);
            assert_eq!(context.cpu(), serial.cpu());
            assert_eq!(executor.memory().read(OUTPUT, len).unwrap(), expected);
        }
    }

    // spec: A64-TR-9
    #[test]
    fn per_worker_pool_wakes_workers_concurrently() {
        use std::collections::HashSet;
        use std::sync::Barrier;

        let pool = Pool::with_limit(4).expect("4-worker pool");
        assert_eq!(pool.idle(), 4);
        // 5-party barrier (4 workers + main thread) keeps all 4 workers occupied
        // until the saturation check finishes, then proves all 4 wake concurrently.
        let barrier = Arc::new(Barrier::new(5));
        let (tx, rx) = sync_channel(4);
        for _ in 0..4 {
            let barrier = barrier.clone();
            let tx = tx.clone();
            assert!(pool.submit(Job::Probe(Box::new(move || {
                // Only passes if all 4 dedicated channels wake concurrently.
                barrier.wait();
                tx.send(std::thread::current().id()).unwrap();
            }))));
        }
        // Pool is guaranteed saturated while workers are held at the barrier.
        assert!(!pool.submit(Job::Probe(Box::new(|| {}))));
        barrier.wait();
        let mut threads = HashSet::new();
        for _ in 0..4 {
            threads.insert(
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("parallel wake"),
            );
        }
        assert_eq!(threads.len(), 4, "each job must wake a distinct worker");
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.idle() != 4 {
            assert!(Instant::now() < deadline, "pool idle count did not recover");
            std::thread::yield_now();
        }
    }

    // spec: A64-CTL-8
    #[test]
    fn recall_grace_bounds_deferred_worker_checkpoints() {
        const {
            assert!(
                crate::policy::worker::RECALL_GRACE <= 8,
                "RECALL_GRACE should stay bounded for low-latency recall"
            );
        }
        // Outer loop (ecx) with a long inner loop (edx) so a recall set before
        // entry exhausts RECALL_GRACE checkpoints before returning to the head.
        let mut a = CodeAssembler::new(32).unwrap();
        let mut outer = a.create_label();
        let mut inner = a.create_label();
        a.set_label(&mut outer).unwrap();
        a.mov(edx, 1_000_000).unwrap();
        a.set_label(&mut inner).unwrap();
        a.add(eax, 1).unwrap();
        a.dec(edx).unwrap();
        a.jne(inner).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(outer).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(OUTPUT, SPACE as usize, READ | WRITE)
            .unwrap();
        let start = state(&mut executor, CODE, OUTPUT, 4).unwrap();
        native.prepare_job(executor.memory_mut(), stop, start.cpu());
        let entry = Entry {
            enter: native.code.enter,
            opt_enter: native.code.opt_enter,
            window: native.runtime.window,
            alias: alias_base(executor.memory()),
            fault: native.code.stubs.fault,
            code_generation: native.code.sync_generation(),
        };
        let code = native.worker_jobs[&CODE].code.clone();
        native.code.cache.sync();
        let signals = Signals {
            recall: Arc::new(AtomicU32::new(RECALL)),
            pending: (Arc::new(AtomicU32::new(0)), 0),
        };
        let done = run(
            &mut Runtime::new(std::ptr::null_mut(), 0),
            1,
            start,
            entry,
            (&code, 0),
            (&signals, RECALL),
            (&mut ExecuteScratch::default(), Timing::Whole),
        );
        assert!(done.completion.requires_owner, "expected recall exit");
        let max_retired =
            u64::from(crate::policy::worker::RECALL_GRACE + 1) * u64::from(COMPUTATION_SLICE);
        assert!(
            done.completion.retired <= max_retired,
            "retired {} exceeded bounded grace {}",
            done.completion.retired,
            max_retired
        );
    }

    /// Verifies generation-gated worker ISB synchronization (A64-CTL-3).
    #[test]
    fn worker_isb_is_gated_by_code_sync_generation() {
        let mut a = CodeAssembler::new(32).unwrap();
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.add(edi, 4).unwrap();
        a.add(eax, 1).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.int3().unwrap();
        let stop = CODE + a.assemble(u64::from(CODE)).unwrap().len() as u32 - 1;
        let (mut executor, mut native) = fixture(&mut a);
        executor
            .memory_mut()
            .map(OUTPUT, SPACE as usize, READ | WRITE)
            .unwrap();
        let start = state(&mut executor, CODE, OUTPUT, 8).unwrap();
        native.prepare_job(executor.memory_mut(), stop, start.cpu());
        native.code.sync();
        let code = native.worker_jobs[&CODE].code.clone();
        let gen1 = native.code.sync_generation();
        assert_ne!(gen1, 0);
        let mut entry = Entry {
            enter: native.code.enter,
            opt_enter: native.code.opt_enter,
            window: native.runtime.window,
            alias: alias_base(executor.memory()),
            fault: native.code.stubs.fault,
            code_generation: gen1,
        };
        let signals = Signals {
            recall: Arc::new(AtomicU32::new(0)),
            pending: (Arc::new(AtomicU32::new(0)), 0),
        };
        let mut runtime = Runtime::new(std::ptr::null_mut(), 0);
        let mut scratch = ExecuteScratch::default();
        let _ = run(
            &mut runtime,
            1,
            start.clone(),
            entry,
            (&code, 0),
            (&signals, RECALL),
            (&mut scratch, Timing::Whole),
        );
        assert_eq!(scratch.isb_count, 1);
        let _ = run(
            &mut runtime,
            2,
            start.clone(),
            entry,
            (&code, 0),
            (&signals, RECALL),
            (&mut scratch, Timing::Whole),
        );
        assert_eq!(
            scratch.isb_count, 1,
            "same code_generation must not run redundant isb"
        );
        entry.code_generation = gen1 + 1;
        let _ = run(
            &mut runtime,
            3,
            start,
            entry,
            (&code, 0),
            (&signals, RECALL),
            (&mut scratch, Timing::Whole),
        );
        assert_eq!(
            scratch.isb_count, 2,
            "new code_generation must synchronize worker pipeline with isb"
        );
    }
}
