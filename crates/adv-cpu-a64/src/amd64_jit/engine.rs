//! Native AMD64 block execution engine combining `Amd64BlockBuilder`,
//! continuous AArch64 block emission, `Amd64BlockCache`, direct linking,
//! Software TLBs, exact `EXEC-AMD64-26` accounting and precise fallback.

use super::cache::{Amd64BlockCache, Amd64BlockKey};
use super::disk::{Amd64DiskCache, collect_spans};
use super::stats::Amd64Stats;
use crate::asm::Asm;
use crate::encode::{self, Reg, Size};
use crate::translate::front::amd64::block::Amd64Op;
use crate::translate::front::amd64::block::{
    Amd64Block, Amd64BlockBuilder, Amd64BlockConfig, Amd64Terminator, FallbackReason,
};
use crate::translate::jit::amd64::{
    Amd64Exit, Amd64FaultKind, Amd64Runtime, CompiledAmd64Block,
    abi::{RT_OFF_KERNEL_TRAMPOLINE, RT_REG, VAL_REG, emit_ldr_x},
    alu::compile_block_with_options_profile,
};
#[cfg(test)]
use crate::translate::opt::back::amd64::compile_amd64_ssa_with_options;
use crate::translate::opt::back::amd64::compile_amd64_ssa_with_options_profile;
use crate::translate::opt::front::amd64::{
    lower_amd64_block, lower_amd64_cfg_loop, tier2_decline_reason,
};
use adv_cpu_core::GuestMode;
use adv_cpu_core::amd64::{Access, GuestAddressSpace, MemoryError, ScalarState, ScalarStepError};
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

struct Promotion {
    old: u32,
    reserved: u32,
    block: Amd64Block,
    detailed: bool,
    profile: bool,
}

impl Promotion {
    fn compile(self) -> (Self, Option<CompiledAmd64Block>) {
        let code = lower_amd64_block(&self.block).and_then(|unit| {
            compile_amd64_ssa_with_options_profile(
                &unit,
                self.reserved,
                self.detailed,
                self.profile,
            )
        });
        (self, code)
    }
}

// Only decoded instructions cross the thread boundary. The execution thread
// owns all guest memory, code installation, invalidation and branch patching.
struct Compiler {
    jobs: mpsc::SyncSender<Promotion>,
    results: mpsc::Receiver<(Promotion, Option<CompiledAmd64Block>)>,
    pending: usize,
}

impl Compiler {
    const LIMIT: usize = 32;

    fn start() -> Option<Self> {
        let (jobs, rx) = mpsc::sync_channel::<Promotion>(Self::LIMIT);
        let (tx, results) = mpsc::channel();
        std::thread::Builder::new()
            .name("amd64-tier2".into())
            .spawn(move || {
                crate::native::compile::set_compiler_priority();
                for job in rx {
                    if tx.send(job.compile()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            jobs,
            results,
            pending: 0,
        })
    }
}

const DEFAULT_TIER2_THRESHOLD: u32 = 16;

/// Parameters controlling one bounded native execution slice on `Amd64BlockEngine`.
#[derive(Clone, Debug)]
pub struct Amd64SliceConfig {
    pub budget: u64,
    pub root_rsp: u64,
    pub stack_committed_low: u64,
    pub stack_end: u64,
    pub thunk_range: Option<Range<u64>>,
}

/// Result of executing one bounded native slice on `Amd64BlockEngine`.
#[derive(Debug)]
pub enum Amd64SliceOutcome {
    /// Budget exhausted cleanly (no instruction in flight).
    BudgetExhausted { retired: u64 },
    /// Remaining budget is smaller than the next block; caller may step singly.
    BudgetPartial { remaining: u64, retired: u64 },
    /// Guest reached a builtin import thunk slot.
    ThunkEntry { retired: u64 },
    /// Plain `RET` at `root_rsp` — caller executes the checked root return step.
    RootReturn { retired: u64 },
    /// `RSP` moved below `stack_committed_low`; caller applies `EXEC-AMD64-18`.
    StackGrowth { prev_rsp: u64, retired: u64 },
    /// Unsupported instruction or non-default MXCSR state — caller runs 1 interp step.
    Fallback {
        reason: FallbackReason,
        retired: u64,
    },
    /// Architectural fault or divide error — caller routes through SEH.
    Fault {
        error: ScalarStepError,
        retired: u64,
    },
}

enum BlockLookup {
    Native {
        blend: Option<super::pixels::Blend>,
        id: u32,
        exec_addr: usize,
        inst_count: u32,
    },
    Fallback(FallbackReason),
}

#[derive(Clone, Copy)]
struct KernelEntry {
    plan: super::kernels::Kernel,
    inst_count: u32,
    detailed: bool,
}

extern "C" fn run_kernel_helper(rt: *mut Amd64Runtime, slot: u32, remaining: i64) -> i64 {
    if remaining <= 0 {
        return 0;
    }
    // SAFETY: `run_slice` sets `rt.state`, `rt.memory`, `rt.kernel_ctx`, and
    // `rt.kernel_ctx_len` to live engine-owned storage for the duration of `entry_fn`.
    let rt = unsafe { &mut *rt };
    let idx = slot as usize;
    if rt.kernel_ctx.is_null() || idx >= rt.kernel_ctx_len {
        return 0;
    }
    let entry = unsafe { *(rt.kernel_ctx as *const KernelEntry).add(idx) };
    if remaining < i64::from(entry.inst_count) {
        return 0;
    }
    let state = unsafe { &mut *rt.state };
    let memory = unsafe { &mut *rt.memory };
    let n = entry
        .plan
        .run(state, memory, remaining as u64, entry.inst_count);
    if n == 0 {
        return 0;
    }
    let retired = n * u64::from(entry.inst_count);
    rt.kernel_iterations += n;
    if entry.detailed {
        let c = entry.plan.counts();
        rt.executed_blocks += n;
        rt.self_loop_iterations += n;
        rt.pure_native_insts += n * u64::from(c.native);
        rt.checked_reads += n * u64::from(c.checked_read);
        rt.checked_writes += n * u64::from(c.checked_write);
    }
    retired as i64
}

fn prepend_kernel_prologue(compiled: &mut CompiledAmd64Block, slot: u32) {
    let mut prefix = Asm::new();
    prefix.emit(encode::movz(
        Size::X,
        Reg::new(0),
        (slot & 0xffff) as u16,
        0,
    ));
    if slot > 0xffff {
        prefix.emit(encode::movk(
            Size::X,
            Reg::new(0),
            ((slot >> 16) & 0xffff) as u16,
            16,
        ));
    }
    emit_ldr_x(&mut prefix, VAL_REG, RT_REG, RT_OFF_KERNEL_TRAMPOLINE);
    prefix.emit(encode::blr(VAL_REG));
    let prefix_words = prefix.finish();
    let shift_words = prefix_words.len() as u32;
    let shift_bytes = prefix_words.len() * 4;
    let mut words = Vec::with_capacity(prefix_words.len() + compiled.words.len());
    words.extend_from_slice(&prefix_words);
    words.extend_from_slice(&compiled.words);
    compiled.words = words;
    for site in &mut compiled.links {
        site.offset += shift_bytes;
    }
    for idx in &mut compiled.id_sites {
        *idx += shift_words;
    }
}

pub struct Amd64BlockEngine {
    cache: Amd64BlockCache,
    runtime: Box<Amd64Runtime>,
    builder: Amd64BlockBuilder,
    pub stats: Amd64Stats,
    visits: HashMap<u32, u32>,
    config_flags: u32,
    entry_fn: extern "C" fn(*mut Amd64Runtime, *const u32, i64) -> i64,
    /// Decoded Tier-1 blocks kept for hot Tier-2 SSA promotion.
    decoded: HashMap<u32, Amd64Block>,
    compiler: Option<Compiler>,
    /// Cached fallback RIPs `(mem_id, page_version, reason)` to avoid
    /// re-decoding known-unsupported instructions on every fallback.
    known_fallbacks: HashMap<u64, (u64, u64, FallbackReason)>,
    tier2_enabled: bool,
    tier2_threshold: u32,
    detailed_counters: bool,
    profile: Option<JitProfile>,
    profile_entries: Vec<u64>,
    kernel_entries: Vec<KernelEntry>,
    disk: Amd64DiskCache,
}

struct BlockProfileMeta {
    joined: bool,
    inst_count: u32,
    is_self_loop: bool,
    optimized: bool,
    code_bytes: u32,
    body: usize,
    spills: usize,
    mem: usize,
    decline_reason: Option<&'static str>,
    op_sig: String,
}

#[derive(Default)]
struct JitProfile {
    exit_budget: u64,
    exit_link_miss: u64,
    exit_indirect_miss: u64,
    exit_thunk: u64,
    exit_fallback: u64,
    exit_other: u64,
    block_meta: HashMap<u32, BlockProfileMeta>,
    decline_counts: HashMap<&'static str, u64>,
}

fn op_tag(op: &Amd64Op) -> &'static str {
    match op {
        Amd64Op::MovRR { .. } | Amd64Op::MovRImm { .. } => "MovR",
        Amd64Op::MovRM { .. } | Amd64Op::Movzx { .. } | Amd64Op::Movsx { .. } => "Ld",
        Amd64Op::MovMR { .. } | Amd64Op::MovMImm { .. } => "St",
        Amd64Op::Lea { .. } => "Lea",
        Amd64Op::AluRR { .. }
        | Amd64Op::AluRImm { .. }
        | Amd64Op::TestRR { .. }
        | Amd64Op::TestRImm { .. }
        | Amd64Op::IncR(_)
        | Amd64Op::DecR(_)
        | Amd64Op::NegR(_)
        | Amd64Op::NotR(_) => "Alu",
        Amd64Op::AluRM { .. }
        | Amd64Op::AluMR { .. }
        | Amd64Op::AluMImm { .. }
        | Amd64Op::TestRM { .. }
        | Amd64Op::TestMImm { .. }
        | Amd64Op::IncM { .. }
        | Amd64Op::DecM { .. }
        | Amd64Op::NegM { .. }
        | Amd64Op::NotM { .. } => "AluM",
        Amd64Op::ShiftImm { .. }
        | Amd64Op::ShiftCl { .. }
        | Amd64Op::ShiftMImm { .. }
        | Amd64Op::ShiftMCl { .. } => "Shift",
        Amd64Op::Mul1 { .. }
        | Amd64Op::Imul1 { .. }
        | Amd64Op::Imul2 { .. }
        | Amd64Op::Imul2M { .. }
        | Amd64Op::Imul3 { .. }
        | Amd64Op::Imul3M { .. } => "Mul",
        Amd64Op::Div1 { .. } | Amd64Op::Idiv1 { .. } => "Div",
        Amd64Op::StringOp { .. } => "Str",
        Amd64Op::SseMove { .. } | Amd64Op::SseMovGpr { .. } => "XmmMov",
        Amd64Op::SseArith { .. } => "XmmFlt",
        Amd64Op::SseIntArith { kind, .. } => {
            use crate::translate::front::amd64::block::Amd64SseIntKind::*;
            match kind {
                Same(..) => "Lane",
                Unpack(..) => "Unpack",
                Pack(..) => "Pack",
                MulHigh(..) | MulHighRound => "MulHi",
                MulAdd | MulAddBytes => "Madd",
                Shift(..) | ShiftBy(..) => "LaneShift",
                ShiftBytes(..) => "ByteShift",
                _ => "Shuffle",
            }
        }
        Amd64Op::SseLogic { .. } => "XmmLog",
        Amd64Op::SseCmp { .. } | Amd64Op::SsePackedCmp { .. } => "XmmCmp",
        Amd64Op::SseCvt { .. } => "XmmCvt",
        Amd64Op::SseExtractWord { .. }
        | Amd64Op::SseByteMask { .. }
        | Amd64Op::SseInsertWord { .. }
        | Amd64Op::SseMaskMove { .. } => "XmmShuf",
        Amd64Op::PushR(_)
        | Amd64Op::PushImm(_)
        | Amd64Op::PushM { .. }
        | Amd64Op::PopR(_)
        | Amd64Op::PopM { .. } => "Stk",
        Amd64Op::CallRel { .. } | Amd64Op::CallIndR(_) | Amd64Op::CallIndM(_) => "Call",
        Amd64Op::Ret { .. } => "Ret",
        Amd64Op::Jcc { .. }
        | Amd64Op::JmpRel { .. }
        | Amd64Op::JmpIndR(_)
        | Amd64Op::JmpIndM(_) => "Br",
        Amd64Op::CmovRR { .. }
        | Amd64Op::CmovRM { .. }
        | Amd64Op::SetccR { .. }
        | Amd64Op::SetccM { .. } => "Cond",
        _ => "Other",
    }
}

fn summarize_block_ops(block: &Amd64Block) -> String {
    let mut counts: HashMap<&'static str, u32> = HashMap::new();
    for inst in &block.insts {
        *counts.entry(op_tag(&inst.op)).or_default() += 1;
    }
    let mut pairs: Vec<(&'static str, u32)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    pairs
        .into_iter()
        .take(10)
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(",")
}

impl Amd64BlockEngine {
    pub fn new() -> Result<Self, String> {
        let cache = Amd64BlockCache::new()?;
        Self::from_cache(cache)
    }

    pub fn with_cache_limits(
        initial: usize,
        max_len: usize,
        fallback_len: usize,
    ) -> Result<Self, String> {
        let cache = Amd64BlockCache::with_limits(initial, max_len, fallback_len)?;
        Self::from_cache(cache)
    }

    fn from_cache(cache: Amd64BlockCache) -> Result<Self, String> {
        let mut runtime = Box::new(Amd64Runtime::new());
        runtime.exit_trampoline = cache.exit_addr();
        runtime.mem_read_trampoline = cache.mem_read_addr();
        runtime.mem_write_trampoline = cache.mem_write_addr();
        runtime.kernel_trampoline = cache.kernel_trampoline_addr();
        runtime.kernel_helper = run_kernel_helper;
        let entry_addr = cache.entry_addr();
        // SAFETY: `emit_entry_trampoline` implements this exact C ABI signature
        // and lives inside `cache` for the lifetime of `Amd64BlockEngine`.
        let entry_fn = unsafe {
            std::mem::transmute::<usize, extern "C" fn(*mut Amd64Runtime, *const u32, i64) -> i64>(
                entry_addr,
            )
        };
        Ok(Self {
            cache,
            runtime,
            builder: Amd64BlockBuilder::new(Amd64BlockConfig::default()),
            stats: Amd64Stats::default(),
            visits: HashMap::new(),
            config_flags: 0,
            entry_fn,
            decoded: HashMap::new(),
            compiler: None,
            known_fallbacks: HashMap::new(),
            tier2_enabled: true,
            tier2_threshold: DEFAULT_TIER2_THRESHOLD,
            detailed_counters: true,
            profile: None,
            profile_entries: Vec::new(),
            kernel_entries: Vec::new(),
            disk: Amd64DiskCache::disabled(),
        })
    }

    /// Persist optimized blocks, or baseline blocks in a Tier-1-only engine.
    /// Wine64 passes `{data_dir}/artifacts/amd64-code`. Disk caching stays off
    /// until this is called, so unit tests keep a cold cache.
    pub fn with_disk_cache(mut self, dir: PathBuf) -> Self {
        self.disk.set_root(dir);
        self.sync_disk_options();
        self
    }

    /// Enable or disable the persistent disk cache. `false` matches `--no-code-cache`.
    pub fn with_code_cache(mut self, enabled: bool) -> Self {
        self.disk.set_enabled(enabled);
        self
    }

    /// `(hits, misses, invalidations, stores)` for the persistent disk cache.
    pub fn disk_stats(&self) -> (u64, u64, u64, u64) {
        let stats = self.disk.stats();
        (stats.hits, stats.misses, stats.invalidations, stats.stores)
    }

    fn sync_disk_options(&mut self) {
        self.disk.set_compile_options(
            self.detailed_counters,
            self.profile.is_some(),
            self.config_flags,
        );
    }

    pub fn with_profile(mut self, enabled: bool) -> Self {
        if enabled && self.profile_entries.is_empty() {
            // Block IDs begin at one. A compiled probe remains live even if
            // profiling is switched off before the first budgeted entry.
            self.profile_entries.push(0);
        }
        self.profile = enabled.then(JitProfile::default);
        self.sync_disk_options();
        self
    }

    pub fn format_profile_summary(&self) -> Option<String> {
        let prof = self.profile.as_ref()?;
        // Weight visits by static instruction count. A fault can truncate a
        // visit, so this is a work estimate, separate from exact retirement.
        let mut tiers = [0u64; 2];
        let mut joined_regions = 0;
        let mut joined_visits = 0u64;
        let mut hot = Vec::new();
        for (&id, meta) in &prof.block_meta {
            let visits = self.profile_entries.get(id as usize).copied().unwrap_or(0);
            if meta.joined {
                joined_regions += 1;
                joined_visits += visits;
            }
            let work = visits.saturating_mul(u64::from(meta.inst_count));
            tiers[usize::from(meta.optimized)] += work;
            if work > 0 {
                hot.push((id, work));
            }
        }
        let total_ret = tiers.iter().sum::<u64>().max(1);
        let [t1_pct, t2_pct] = tiers.map(|n| n as f64 * 100.0 / total_ret as f64);
        hot.sort_by_key(|a| std::cmp::Reverse(a.1));
        let hot_str: Vec<String> = hot
            .into_iter()
            .take(6)
            .map(|(id, ret)| {
                let pct = ret as f64 * 100.0 / total_ret as f64;
                if let Some(m) = prof.block_meta.get(&id) {
                    let tier = if m.optimized { "T2" } else { "T1" };
                    let lp = if m.is_self_loop { "loop" } else { "blk" };
                    let rej = m.decline_reason.unwrap_or("-");
                    format!(
                        "[{tier}/{lp} {:.1}% insts={} bytes={} body={} spill_slots={} mem={} rej={rej} ops={}]",
                        pct, m.inst_count, m.code_bytes, m.body, m.spills, m.mem, m.op_sig
                    )
                } else {
                    format!("[? {:.1}%]", pct)
                }
            })
            .collect();
        let mut rej: Vec<(&'static str, u64)> =
            prof.decline_counts.iter().map(|(&k, &v)| (k, v)).collect();
        rej.sort_by_key(|a| std::cmp::Reverse(a.1));
        let rej_str: Vec<String> = rej
            .into_iter()
            .take(6)
            .map(|(k, v)| format!("{k}:{v}"))
            .collect();
        Some(format!(
            "[win64-jit-profile] compile={:.1}ms blocks={} opt={} blend_iters={} parallel_blend_iters={} batched_rows={} kernel_iters={} inv={} dispatches={} link_miss={} | weighted_visits T1={:.1}% T2={:.1}% | joined_regions={joined_regions} joined_visits={joined_visits} | exits(budget={} link={} ind={} thunk={} fb={} other={}) | t2_rej=[{}] | top_hot={}",
            self.stats.jit_compile_time.as_secs_f64() * 1000.0,
            self.stats.compiled_blocks,
            self.stats.optimized_blocks,
            self.stats.blend_iterations,
            self.stats.parallel_blend_iterations,
            self.stats.batched_rows,
            self.stats.kernel_iterations,
            self.stats.code_invalidations,
            self.stats.dispatches,
            self.stats.block_link_misses,
            t1_pct,
            t2_pct,
            prof.exit_budget,
            prof.exit_link_miss,
            prof.exit_indirect_miss,
            prof.exit_thunk,
            prof.exit_fallback,
            prof.exit_other,
            rej_str.join(", "),
            hot_str.join(" "),
        ))
    }

    /// Keep Tier-1 runnable while a bounded worker compiles sampled hot blocks.
    pub fn with_background_compilation(mut self) -> Self {
        self.compiler = Compiler::start();
        self
    }

    fn install_ready(&mut self, memory: &GuestAddressSpace) {
        while let Some(worker) = self.compiler.as_mut().filter(|w| w.pending > 0) {
            let (job, compiled) = match worker.results.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.compiler = None;
                    break;
                }
            };
            worker.pending -= 1;
            if let Some(old) = self.cache.get(job.old)
                && old.key.address_space_id == memory.id()
                && old
                    .key
                    .page_versions
                    .iter()
                    .all(|&(page, v)| memory.page_version(page) == Some(v))
            {
                self.finish_promotion(job, compiled, Instant::now(), memory);
            }
        }
    }

    pub fn with_tier2(mut self, enabled: bool) -> Self {
        self.tier2_enabled = enabled;
        self
    }

    pub fn with_tier2_threshold(mut self, threshold: u32) -> Self {
        self.tier2_threshold = threshold;
        self
    }

    /// Enable or disable per-block execution telemetry counters in emitted
    /// native code. Architectural retirement counts (`retired`) stay exact.
    pub fn with_detailed_counters(mut self, enabled: bool) -> Self {
        self.detailed_counters = enabled;
        if enabled {
            self.config_flags &= !0x2;
        } else {
            self.config_flags |= 0x2;
        }
        self.sync_disk_options();
        self
    }

    pub fn live_blocks(&self) -> usize {
        self.cache.live_blocks()
    }

    pub fn invalidate_range(&mut self, base: u64, len: u64) -> u64 {
        let end = base.saturating_add(len);
        self.known_fallbacks
            .retain(|&rip, _| rip < base || rip >= end);
        let removed = self
            .cache
            .invalidate_range_ids(base, len, &mut self.runtime);
        let count = removed.len() as u64;
        if count > 0 {
            for id in removed {
                self.decoded.remove(&id);
                self.visits.remove(&id);
            }
            self.stats.code_invalidations += count;
        }
        count
    }

    pub fn invalidate_all(&mut self, memory: &mut GuestAddressSpace) {
        self.cache.invalidate_all(&mut self.runtime);
        self.decoded.clear();
        self.visits.clear();
        self.known_fallbacks.clear();
        self.kernel_entries.clear();
        memory.clear_code_watches();
        self.stats.code_invalidations += 1;
    }

    /// Synchronize dirty code pages and memory mapping generations with the
    /// block cache and Software TLBs. Returns the number of invalidated blocks.
    pub fn sync_memory_changes(&mut self, memory: &mut GuestAddressSpace) -> u64 {
        let dirty = memory.take_dirty_code_pages();
        let mut invalidated = 0u64;
        if !dirty.is_empty() {
            self.known_fallbacks
                .retain(|&rip, _| !dirty.contains(&(rip & !0xfff)));
            let removed = self.cache.invalidate_pages_ids(&dirty, &mut self.runtime);
            invalidated = removed.len() as u64;
            for id in removed {
                self.decoded.remove(&id);
                self.visits.remove(&id);
            }
            self.stats.code_invalidations += invalidated;
        }
        self.runtime.sync_memory_generations(memory);
        invalidated
    }

    /// Execute one bounded native slice using an explicit [`Amd64SliceConfig`].
    pub fn run_slice_with_config(
        &mut self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        config: Amd64SliceConfig,
    ) -> Result<Amd64SliceOutcome, String> {
        self.run_slice(
            state,
            memory,
            config.budget,
            config.root_rsp,
            config.stack_committed_low,
            config.stack_end,
            config.thunk_range,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_slice(
        &mut self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        root_rsp: u64,
        stack_committed_low: u64,
        stack_end: u64,
        thunk_range: Option<Range<u64>>,
    ) -> Result<Amd64SliceOutcome, String> {
        if budget == 0 {
            return Ok(Amd64SliceOutcome::BudgetExhausted { retired: 0 });
        }

        // Sync SMC dirty pages and mapping generations before entering native code.
        let _ = self.sync_memory_changes(memory);
        self.install_ready(memory);
        self.runtime.root_rsp = root_rsp;
        self.runtime.stack_committed_low = stack_committed_low;
        self.runtime.stack_end = stack_end;
        if let Some(ref tr) = thunk_range {
            self.runtime.thunk_start = tr.start;
            self.runtime.thunk_end = tr.end;
        } else {
            self.runtime.thunk_start = u64::MAX;
            self.runtime.thunk_end = u64::MAX;
        }

        let mut remaining = budget as i64;
        let mut total_retired = 0u64;
        let mut pending_link: Option<(u32, usize, u64)> = None;
        let mut record_indirect_rip: Option<u64> = None;

        while remaining > 0 {
            if thunk_range.as_ref().is_some_and(|r| r.contains(&state.rip)) {
                return Ok(Amd64SliceOutcome::ThunkEntry {
                    retired: total_retired,
                });
            }

            let (block_id, exec_addr, inst_count, blend) =
                match self.lookup_or_compile(state.rip, memory, &thunk_range) {
                    Ok(BlockLookup::Native {
                        id,
                        exec_addr,
                        inst_count,
                        blend,
                    }) => (id, exec_addr, inst_count, blend),
                    Ok(BlockLookup::Fallback(reason)) => {
                        self.stats.record_fallback(reason);
                        return Ok(Amd64SliceOutcome::Fallback {
                            reason,
                            retired: total_retired,
                        });
                    }
                    Err(err) => {
                        return Ok(Amd64SliceOutcome::Fault {
                            error: ScalarStepError::Fetch(err),
                            retired: total_retired,
                        });
                    }
                };

            if let Some((from_id, site_idx, target_rip)) = pending_link.take()
                && blend.is_none()
                && target_rip == state.rip
            {
                self.cache.link_site(from_id, site_idx, block_id);
            }
            if record_indirect_rip == Some(state.rip) {
                if blend.is_none() {
                    self.runtime.record_indirect(state.rip, exec_addr);
                }
                record_indirect_rip = None;
            }

            if remaining < i64::from(inst_count) {
                return Ok(Amd64SliceOutcome::BudgetPartial {
                    remaining: remaining as u64,
                    retired: total_retired,
                });
            }

            // IDs increase across promotions and invalidations. Keep the backing
            // storage alive even if profiling is disabled after compilation.
            if !self.profile_entries.is_empty() {
                let n = self.cache.next_id() as usize;
                if self.profile_entries.len() < n {
                    self.profile_entries.resize(n, 0);
                }
                self.runtime.profile_entries = self.profile_entries.as_mut_ptr();
            }
            if let Some(plan) = blend {
                let (n, rows) = plan.run(state, memory, remaining as u64, inst_count);
                self.stats.batched_rows += rows;
                let retired = n * u64::from(inst_count) + rows * super::pixels::ROW_CONTROL;
                remaining -= retired as i64;
                total_retired += retired;
                self.stats.guest_instructions += retired;
                self.stats.blend_iterations += n;
                if cfg!(target_vendor = "apple") && n * 8 >= super::pixels::PARALLEL_BYTES as u64 {
                    self.stats.parallel_blend_iterations += n;
                }
                if self.detailed_counters {
                    self.stats.executed_blocks += n + 3 * rows;
                    self.stats.native_instructions += retired - 3 * n;
                    self.stats.checked_read_instructions += 2 * n;
                    self.stats.checked_write_instructions += n;
                }
                if let Some(visits) = self.profile_entries.get_mut(block_id as usize) {
                    *visits += n;
                }
            }
            // Enter native ARM64 code.
            if self.detailed_counters {
                self.runtime.reset_counters();
            } else {
                self.runtime.kernel_iterations = 0;
            }
            self.runtime.kernel_ctx = self.kernel_entries.as_ptr() as *const u8;
            self.runtime.kernel_ctx_len = self.kernel_entries.len();
            self.runtime.state = state as *mut ScalarState;
            self.runtime.memory = memory as *mut GuestAddressSpace;
            self.runtime.fault_kind = Amd64FaultKind::None as u32;
            self.runtime.fault_addr = 0;

            let exec_start = self.detailed_counters.then(Instant::now);
            let new_remaining =
                (self.entry_fn)(&mut *self.runtime, exec_addr as *const u32, remaining);
            if let Some(exec_start) = exec_start {
                self.stats.jit_execution_time += exec_start.elapsed();
            }
            self.stats.dispatches += 1;

            let retired = (remaining - new_remaining).max(0) as u64;
            remaining = new_remaining;
            total_retired += retired;

            self.stats.guest_instructions += retired;
            self.stats.kernel_iterations += self.runtime.kernel_iterations;
            if self.detailed_counters {
                self.stats.native_instructions += self.runtime.pure_native_insts;
                self.stats.checked_read_instructions += self.runtime.checked_reads;
                self.stats.checked_write_instructions += self.runtime.checked_writes;
                self.stats.executed_blocks += self.runtime.executed_blocks;
                let indirect_hits = self.runtime.block_link_hits;
                let direct_hits = self
                    .runtime
                    .executed_blocks
                    .saturating_sub(1)
                    .saturating_sub(self.runtime.self_loop_iterations)
                    .saturating_sub(indirect_hits);
                self.stats.block_link_hits += indirect_hits + direct_hits;
                self.stats.memory_slow_paths += self.runtime.memory_slow_paths;
            }

            let exit_reason = self.runtime.exit_reason;
            let exit_block_id = self.runtime.exit_block_id;
            let exit_rip = self.runtime.exit_rip;

            let into_thunk = (exit_reason == Amd64Exit::LinkMiss as u32
                || exit_reason == Amd64Exit::IndirectMiss as u32)
                && thunk_range
                    .as_ref()
                    .is_some_and(|range| range.contains(&exit_rip));
            if let Some(prof) = self.profile.as_mut() {
                match exit_reason {
                    _ if into_thunk => prof.exit_thunk += 1,
                    r if r == Amd64Exit::Budget as u32 => prof.exit_budget += 1,
                    r if r == Amd64Exit::LinkMiss as u32 => prof.exit_link_miss += 1,
                    r if r == Amd64Exit::IndirectMiss as u32 => prof.exit_indirect_miss += 1,
                    r if r == Amd64Exit::ThunkEntry as u32 => prof.exit_thunk += 1,
                    r if r == Amd64Exit::Fallback as u32
                        || r == Amd64Exit::MxcsrFallback as u32 =>
                    {
                        prof.exit_fallback += 1
                    }
                    _ => prof.exit_other += 1,
                }
            }

            match exit_reason {
                r if r == Amd64Exit::LinkMiss as u32 => {
                    if !into_thunk {
                        self.stats.block_link_misses += 1;
                    }
                    let from_id = self
                        .maybe_sample_hot_exit(exit_block_id, retired, memory)
                        .unwrap_or(exit_block_id);
                    // Identify an unlinked outgoing site targeting `exit_rip` so we patch it on next hit.
                    if !into_thunk
                        && let Some(site_idx) = self.cache.find_unlinked_site(from_id, exit_rip)
                    {
                        pending_link = Some((from_id, site_idx, exit_rip));
                    }
                    state.rip = exit_rip;
                }
                r if r == Amd64Exit::IndirectMiss as u32 => {
                    if !into_thunk {
                        self.stats.block_link_misses += 1;
                    }
                    let _ = self.maybe_sample_hot_exit(exit_block_id, retired, memory);
                    record_indirect_rip = Some(exit_rip);
                    state.rip = exit_rip;
                }
                r if r == Amd64Exit::SelfModifyingCode as u32 => {
                    let dirty = memory.take_dirty_code_pages();
                    self.known_fallbacks
                        .retain(|&rip, _| !dirty.contains(&(rip & !0xfff)));
                    let removed = self.cache.invalidate_pages_ids(&dirty, &mut self.runtime);
                    let count = removed.len() as u64;
                    for id in removed {
                        self.decoded.remove(&id);
                        self.visits.remove(&id);
                    }
                    self.stats.code_invalidations += count;
                    self.stats
                        .record_fallback(FallbackReason::SelfModifyingCode);
                    state.rip = exit_rip;
                }
                r if r == Amd64Exit::RootReturn as u32 => {
                    self.maybe_sample_hot_exit(exit_block_id, retired, memory);
                    self.stats.record_fallback(FallbackReason::RootReturn);
                    return Ok(Amd64SliceOutcome::RootReturn {
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::StackGrowth as u32 => {
                    return Ok(Amd64SliceOutcome::StackGrowth {
                        prev_rsp: self.runtime.prev_rsp,
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::ThunkEntry as u32 => {
                    return Ok(Amd64SliceOutcome::ThunkEntry {
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::Fallback as u32 => {
                    self.stats
                        .record_fallback(FallbackReason::UnsupportedInstruction);
                    return Ok(Amd64SliceOutcome::Fallback {
                        reason: FallbackReason::UnsupportedInstruction,
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::MxcsrFallback as u32 => {
                    self.stats.record_fallback(FallbackReason::MxcsrState);
                    return Ok(Amd64SliceOutcome::Fallback {
                        reason: FallbackReason::MxcsrState,
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::DivideError as u32 => {
                    self.stats.record_fallback(FallbackReason::DivideError);
                    return Ok(Amd64SliceOutcome::Fault {
                        error: ScalarStepError::DivideError,
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::Fault as u32 => {
                    let error = decode_fault(self.runtime.fault_kind, self.runtime.fault_addr);
                    self.stats.record_fallback(FallbackReason::Fault);
                    return Ok(Amd64SliceOutcome::Fault {
                        error,
                        retired: total_retired,
                    });
                }
                r if r == Amd64Exit::Budget as u32 => {
                    let _ = self.maybe_sample_hot_exit(exit_block_id, retired, memory);
                    if remaining <= 0 {
                        return Ok(Amd64SliceOutcome::BudgetExhausted {
                            retired: total_retired,
                        });
                    }
                    return Ok(Amd64SliceOutcome::BudgetPartial {
                        remaining: remaining as u64,
                        retired: total_retired,
                    });
                }
                _ => {
                    state.rip = exit_rip;
                }
            }
        }

        Ok(Amd64SliceOutcome::BudgetExhausted {
            retired: total_retired,
        })
    }

    fn maybe_sample_hot_exit(
        &mut self,
        exit_block_id: u32,
        retired: u64,
        memory: &GuestAddressSpace,
    ) -> Option<u32> {
        if !self.tier2_enabled || retired < 256 {
            return None;
        }
        // Boost promotion for hot loops that ran a long native slice.
        if retired >= 4096 && self.decoded.contains_key(&exit_block_id) {
            let v = self.visits.entry(exit_block_id).or_default();
            *v = v.saturating_add(8);
        }
        if let Some(new_id) = self.sample_for_promotion(exit_block_id, memory) {
            return Some(new_id);
        }
        self.sample_linked_chain(exit_block_id, memory);
        None
    }

    // Linked entries bypass lookup. Sample incoming predecessors via bounded BFS
    // on long native runs, outside generated code, with at most one promotion per exit.
    fn sample_linked_chain(&mut self, exit: u32, memory: &GuestAddressSpace) {
        // The queue doubles as the visited set. Bound the scan before
        // collecting predecessors so a high fan-in join never allocates.
        const LIMIT: usize = 8;
        let mut queue = [exit; LIMIT + 1];
        let mut len = 1;
        let mut cursor = 0;
        while cursor < len && len < queue.len() {
            let start = len;
            for prev in self.cache.incoming_predecessors(queue[cursor]) {
                if !queue[..len].contains(&prev) {
                    queue[len] = prev;
                    len += 1;
                    if len == queue.len() {
                        break;
                    }
                }
            }
            for &prev in &queue[start..len] {
                if self.sample_for_promotion(prev, memory).is_some() {
                    return;
                }
            }
            cursor += 1;
        }
    }

    fn sample_for_promotion(&mut self, hit_id: u32, memory: &GuestAddressSpace) -> Option<u32> {
        self.decoded.get(&hit_id)?;
        let visits = self.visits.entry(hit_id).or_default();
        *visits = visits.saturating_add(1);
        if *visits < self.tier2_threshold {
            return None;
        }
        self.visits.remove(&hit_id);
        let promote_start = Instant::now();
        let job = Promotion {
            old: hit_id,
            reserved: self.cache.reserve_id(),
            block: self.decoded.remove(&hit_id)?,
            detailed: self.detailed_counters,
            profile: self.profile.is_some(),
        };
        let job = if let Some(worker) = self
            .compiler
            .as_mut()
            .filter(|w| w.pending < Compiler::LIMIT)
        {
            match worker.jobs.try_send(job) {
                Ok(()) => {
                    worker.pending += 1;
                    return None;
                }
                Err(mpsc::TrySendError::Full(job) | mpsc::TrySendError::Disconnected(job)) => job,
            }
        } else {
            job
        };
        let (job, code) = job.compile();
        self.finish_promotion(job, code, promote_start, memory)
    }

    fn finish_promotion(
        &mut self,
        job: Promotion,
        compiled: Option<CompiledAmd64Block>,
        promote_start: Instant,
        memory: &GuestAddressSpace,
    ) -> Option<u32> {
        let hit_id = job.old;
        let decoded_block = &job.block;
        let decline_reason = if self.profile.is_some() {
            tier2_decline_reason(decoded_block)
        } else {
            None
        };
        let inst_count = decoded_block.insts.len() as u32;
        let is_self_loop = decoded_block.is_self_loop;
        let op_sig = self
            .profile
            .as_ref()
            .map(|_| summarize_block_ops(decoded_block));
        if let Some(compiled) = compiled {
            let code_bytes = compiled.words.len() * 4;
            let (body, spills, mem) = (
                compiled.body_bytes,
                compiled.spill_cells,
                compiled.memory_ops,
            );
            if self.disk.active()
                && let Some(spans) = collect_spans(memory, &decoded_block.spans)
            {
                self.disk
                    .store(decoded_block.entry_rip, &spans, &compiled, &spans);
            }
            let (new_id, evicted) = self
                .cache
                .promote_block(hit_id, job.reserved, compiled, &mut self.runtime)
                .expect("AMD64 block promotion");
            if evicted {
                self.stats.code_invalidations += 1;
                self.decoded.clear();
                self.visits.clear();
            }
            if let (Some(prof), Some(op_sig)) = (self.profile.as_mut(), op_sig) {
                prof.block_meta.insert(
                    new_id,
                    BlockProfileMeta {
                        joined: false,
                        inst_count,
                        is_self_loop,
                        optimized: true,
                        body,
                        spills,
                        mem,
                        code_bytes: code_bytes as u32,
                        decline_reason: None,
                        op_sig,
                    },
                );
            }
            self.stats.optimized_blocks += 1;
            self.stats.translated_code_bytes += code_bytes as u64;
            self.stats.jit_compile_time += promote_start.elapsed();
            Some(new_id)
        } else {
            if let Some(prof) = self.profile.as_mut() {
                let reason = decline_reason.unwrap_or("ssa_verify_or_back");
                *prof.decline_counts.entry(reason).or_default() += 1;
                if let Some(meta) = prof.block_meta.get_mut(&hit_id) {
                    meta.decline_reason = Some(reason);
                }
            }
            None
        }
    }

    fn lookup_or_compile(
        &mut self,
        rip: u64,
        memory: &mut GuestAddressSpace,
        thunk_range: &Option<Range<u64>>,
    ) -> Result<BlockLookup, MemoryError> {
        if let Some(hit) = self.cache.lookup(rip, memory.id(), self.config_flags, |p| {
            memory.page_version(p)
        }) {
            let hit_id = hit.id;
            let blend = hit.blend;
            let hit_exec = hit.exec_addr;
            let hit_inst_count = hit.inst_count;
            let hit_optimized = hit.optimized;
            self.stats.block_cache_hits += 1;

            if self.tier2_enabled
                && !hit_optimized
                && let Some(id) = self.sample_for_promotion(hit_id, memory)
            {
                let entry = self.cache.get(id).unwrap();
                return Ok(BlockLookup::Native {
                    id,
                    blend: entry.blend,
                    exec_addr: entry.exec_addr,
                    inst_count: entry.inst_count,
                });
            }

            return Ok(BlockLookup::Native {
                blend,
                id: hit_id,
                exec_addr: hit_exec,
                inst_count: hit_inst_count,
            });
        }

        if let Some(&(mem_id, page_ver, reason)) = self.known_fallbacks.get(&rip)
            && mem_id == memory.id()
            && memory.page_version(rip & !0xfff) == Some(page_ver)
        {
            return Ok(BlockLookup::Fallback(reason));
        }

        self.stats.block_cache_misses += 1;
        let compile_start = Instant::now();
        let block = self.builder.build(memory, rip, |addr| {
            thunk_range.as_ref().is_some_and(|r| r.contains(&addr))
        })?;
        if block.insts.is_empty() {
            self.stats.jit_compile_time += compile_start.elapsed();
            let reason = match block.terminator {
                Amd64Terminator::Fallback { reason, .. } => reason,
                _ => FallbackReason::UnsupportedInstruction,
            };
            if reason != FallbackReason::SelfModifyingCode
                && let Some(page_ver) = memory.page_version(rip & !0xfff)
            {
                self.known_fallbacks
                    .insert(rip, (memory.id(), page_ver, reason));
            }
            return Ok(BlockLookup::Fallback(reason));
        }

        let pre_kernel = self
            .tier2_enabled
            .then(|| super::kernels::Kernel::detect(&block))
            .flatten();
        let key_spans = (self.disk.active() && pre_kernel.is_none())
            .then(|| collect_spans(memory, &block.spans))
            .flatten();
        if let Some(ref spans) = key_spans
            && let Some(lookup) = self.install_disk_hit(rip, spans, memory, &block)
        {
            return Ok(lookup);
        }

        // Compile speculative regions before installing watches. A declined
        // region must never reach the linear Tier-1 emitter or widen its key.
        let next_id = self.cache.next_id();
        let joined = self
            .tier2_enabled
            .then(|| {
                let stop = |at| {
                    thunk_range
                        .as_ref()
                        .is_some_and(|range| range.contains(&at))
                };
                if let Some(region) = self.builder.loop_region(memory, &block, stop)
                    && let Some(unit) = lower_amd64_block(&region)
                    && let Some(code) = compile_amd64_ssa_with_options_profile(
                        &unit,
                        next_id,
                        self.detailed_counters,
                        self.profile.is_some(),
                    )
                {
                    return Some((region, code));
                }
                let vec_region = self.builder.vector_region(memory, &block, stop);
                if let Some(region) = vec_region.as_ref().filter(|r| r.is_self_loop)
                    && let Some(unit) = lower_amd64_block(region)
                    && let Some(code) = compile_amd64_ssa_with_options_profile(
                        &unit,
                        next_id,
                        self.detailed_counters,
                        self.profile.is_some(),
                    )
                {
                    return Some((region.clone(), code));
                }
                if let Some(cfg) = self.builder.cfg_loop(memory, &block, stop)
                    && let Some(unit) = lower_amd64_cfg_loop(&cfg)
                    && let Some(code) = compile_amd64_ssa_with_options_profile(
                        &unit,
                        next_id,
                        self.detailed_counters,
                        self.profile.is_some(),
                    )
                {
                    return Some((cfg.summary_block(), code));
                }
                let region = vec_region?;
                let unit = lower_amd64_block(&region)?;
                let code = compile_amd64_ssa_with_options_profile(
                    &unit,
                    next_id,
                    self.detailed_counters,
                    self.profile.is_some(),
                )?;
                Some((region, code))
            })
            .flatten();
        let is_joined = joined.is_some();
        let (block, joined_code) = match joined {
            Some((region, code)) => (region, Some(code)),
            None => (block, None),
        };

        let mut blend = self
            .tier2_enabled
            .then(|| super::pixels::Blend::detect(&block))
            .flatten();
        let mut row_spans = Vec::new();
        if let Some(plan) = &mut blend {
            plan.find_rows(
                &block,
                |at| {
                    if thunk_range.as_ref().is_some_and(|r| r.contains(&at)) {
                        return None;
                    }
                    self.builder
                        .build(memory, at, |pc| {
                            thunk_range.as_ref().is_some_and(|r| r.contains(&pc))
                        })
                        .ok()
                },
                &mut row_spans,
            );
        }

        let kernel = (self.tier2_enabled && blend.is_none())
            .then(|| super::kernels::Kernel::detect(&block))
            .flatten();

        // Watch every code span for SMC invalidation and collect page versions.
        let mut page_versions = Vec::new();
        for &(span_addr, span_len) in block.spans.iter().chain(&row_spans) {
            for dep in memory.watch_code(span_addr, span_len) {
                if !page_versions.contains(&dep) {
                    page_versions.push(dep);
                }
            }
        }
        // Flush write_tlb so newly watched code pages cannot be overwritten via a stale TLB slot.
        self.runtime.write_tlb.fill(Default::default());
        self.runtime.sync_memory_generations(memory);

        let key = Amd64BlockKey {
            rip,
            guest_mode: GuestMode::Amd64,
            address_space_id: memory.id(),
            page_versions,
            config_flags: self.config_flags,
        };
        let try_ssa = self.tier2_enabled && (block.is_self_loop || self.tier2_threshold == 0);
        let mut compiled = if let Some(code) = joined_code {
            code
        } else if try_ssa {
            if let Some(opt) = lower_amd64_block(&block).and_then(|unit| {
                compile_amd64_ssa_with_options_profile(
                    &unit,
                    next_id,
                    self.detailed_counters,
                    self.profile.is_some(),
                )
            }) {
                opt
            } else {
                compile_block_with_options_profile(
                    &block,
                    next_id,
                    self.detailed_counters,
                    self.profile.is_some(),
                )
            }
        } else {
            compile_block_with_options_profile(
                &block,
                next_id,
                self.detailed_counters,
                self.profile.is_some(),
            )
        };
        let is_optimized = compiled.optimized;
        let code_bytes = compiled.words.len() * 4;
        let prof_meta = self.profile.as_ref().map(|_| {
            let decline = if !is_optimized && try_ssa {
                Some(tier2_decline_reason(&block).unwrap_or("ssa_verify_or_back"))
            } else {
                None
            };
            BlockProfileMeta {
                joined: is_joined,
                inst_count: block.insts.len() as u32,
                is_self_loop: block.is_self_loop,
                optimized: is_optimized,
                body: compiled.body_bytes,
                spills: compiled.spill_cells,
                mem: compiled.memory_ops,
                code_bytes: code_bytes as u32,
                decline_reason: decline,
                op_sig: summarize_block_ops(&block),
            }
        });
        // Leave short-lived baseline code in memory. Promotion persists
        // hot blocks, and joined regions can already be optimized here.
        if kernel.is_none()
            && (is_optimized || !self.tier2_enabled)
            && let Some(ref spans) = key_spans
            && let Some(watched) = collect_spans(
                memory,
                &block
                    .spans
                    .iter()
                    .chain(&row_spans)
                    .copied()
                    .collect::<Vec<_>>(),
            )
        {
            self.disk.store(rip, spans, &compiled, &watched);
        }
        if let Some(plan) = kernel {
            let slot = self.kernel_entries.len() as u32;
            self.kernel_entries.push(KernelEntry {
                plan,
                inst_count: block.insts.len() as u32,
                detailed: self.detailed_counters,
            });
            prepend_kernel_prologue(&mut compiled, slot);
        }
        let (id, evicted) = self
            .cache
            .insert(key, compiled, &mut self.runtime)
            .expect("AMD64 block insertion");
        if evicted {
            self.stats.code_invalidations += 1;
            self.decoded.clear();
            self.visits.clear();
        }
        if let (Some(prof), Some(meta)) = (self.profile.as_mut(), prof_meta) {
            if let Some(reason) = meta.decline_reason {
                *prof.decline_counts.entry(reason).or_default() += 1;
            }
            prof.block_meta.insert(id, meta);
        }
        if is_optimized {
            if let Some(plan) = blend {
                self.cache.set_blend(id, plan);
            }
            self.stats.optimized_blocks += 1;
        } else if self.tier2_enabled && !try_ssa {
            self.decoded.insert(id, block);
        }
        self.stats.compiled_blocks += 1;
        self.stats.translated_code_bytes += code_bytes as u64;
        self.stats.jit_compile_time += compile_start.elapsed();
        let entry = self.cache.get(id).unwrap();
        Ok(BlockLookup::Native {
            id,
            blend: entry.blend,
            exec_addr: entry.exec_addr,
            inst_count: entry.inst_count,
        })
    }

    fn install_disk_hit(
        &mut self,
        rip: u64,
        key_spans: &[super::disk::DiskSpan],
        memory: &mut GuestAddressSpace,
        decoded: &Amd64Block,
    ) -> Option<BlockLookup> {
        let next_id = self.cache.next_id();
        let (compiled, watched) =
            self.disk
                .load(rip, key_spans, memory, next_id, self.tier2_enabled)?;
        let mut page_versions = Vec::new();
        for span in &watched {
            for dep in memory.watch_code(span.addr, span.bytes.len()) {
                if !page_versions.contains(&dep) {
                    page_versions.push(dep);
                }
            }
        }
        self.runtime.write_tlb.fill(Default::default());
        self.runtime.sync_memory_generations(memory);
        let key = Amd64BlockKey {
            rip,
            guest_mode: GuestMode::Amd64,
            address_space_id: memory.id(),
            page_versions,
            config_flags: self.config_flags,
        };
        let is_optimized = compiled.optimized;
        let try_ssa = self.tier2_enabled && (decoded.is_self_loop || self.tier2_threshold == 0);
        let (id, evicted) = self
            .cache
            .insert(key, compiled, &mut self.runtime)
            .expect("AMD64 block insertion");
        if evicted {
            self.stats.code_invalidations += 1;
            self.decoded.clear();
            self.visits.clear();
        }
        if !is_optimized && self.tier2_enabled && !try_ssa {
            self.decoded.insert(id, decoded.clone());
        }
        let entry = self.cache.get(id).unwrap();
        // Disk artifacts omit Tier-2 blend summaries (EXEC-AMD64-83). Reloaded
        // Tier-1 blocks therefore install with `blend: None` and re-qualify for
        // blending on subsequent hot execution through the normal visit path.
        Some(BlockLookup::Native {
            id,
            blend: entry.blend,
            exec_addr: entry.exec_addr,
            inst_count: entry.inst_count,
        })
    }
}

fn decode_fault(kind: u32, addr: u64) -> ScalarStepError {
    match kind {
        k if k == Amd64FaultKind::ReadUnmapped as u32 => {
            ScalarStepError::Read(MemoryError::Unmapped(addr))
        }
        k if k == Amd64FaultKind::ReadPermission as u32 => {
            ScalarStepError::Read(MemoryError::PermissionDenied {
                address: addr,
                access: Access::Read,
            })
        }
        k if k == Amd64FaultKind::WriteUnmapped as u32 => {
            ScalarStepError::Write(MemoryError::Unmapped(addr))
        }
        k if k == Amd64FaultKind::WritePermission as u32 => {
            ScalarStepError::Write(MemoryError::PermissionDenied {
                address: addr,
                access: Access::Write,
            })
        }
        k if k == Amd64FaultKind::NonCanonical as u32 => {
            ScalarStepError::Read(MemoryError::NonCanonical(addr))
        }
        k if k == Amd64FaultKind::WriteNonCanonical as u32 => {
            ScalarStepError::Write(MemoryError::NonCanonical(addr))
        }
        k if k == Amd64FaultKind::AddressOverflow as u32 => {
            ScalarStepError::Read(MemoryError::AddressOverflow)
        }
        k if k == Amd64FaultKind::WriteAddressOverflow as u32 => {
            ScalarStepError::Write(MemoryError::AddressOverflow)
        }
        k if k == Amd64FaultKind::MisalignedSimd as u32 => ScalarStepError::MisalignedSimd(addr),
        k if k == Amd64FaultKind::ZeroGsBase as u32 => ScalarStepError::GeneralProtection,
        _ => ScalarStepError::GeneralProtection,
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use adv_cpu_core::amd64::{PAGE_SIZE, Permissions};

    #[test]
    fn profile_counts_linked_entries_and_budgeted_loop_iterations_in_both_tiers() {
        const CODE: u64 = 0x1_4000_0000;
        let mut mem = GuestAddressSpace::new(4);
        // jmp next; add eax,1; dec ecx; jnz add; ret
        map_rx(
            &mut mem,
            CODE,
            &[0xeb, 0, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf9, 0xc3],
        );
        for tier2 in [false, true] {
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0)
                .with_detailed_counters(false)
                .with_profile(true);
            for _ in 0..3 {
                let mut state = ScalarState::new(CODE);
                state.regs[1] = 10;
                let _ = engine
                    .run_slice(&mut state, &mut mem, 13, 0, 0, 0, None)
                    .unwrap();
                assert_eq!(state.regs[0], 4);
                let out = engine
                    .run_slice(&mut state, &mut mem, 100, 0, 0, 0, None)
                    .unwrap();
                assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
                assert_eq!(state.regs[0], 10);
            }
            let mut counts: Vec<_> = engine
                .profile_entries
                .iter()
                .copied()
                .filter(|&n| n > 0)
                .collect();
            counts.sort_unstable();
            assert_eq!(counts, [3, 3, 30]);
            assert!(engine.format_profile_summary().unwrap().contains("93.8%"));
        }
    }

    #[test]
    fn promotes_self_loop_and_hot_straight_line_blocks_to_tier2() {
        const CODE: u64 = 0x1_4000_1000;
        const RW: Permissions = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        const RX: Permissions = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        // Loop: add eax, 1; dec ecx; jnz loop; fallthrough: add eax, 10; ret
        let prog = [
            0x83, 0xc0, 0x01, // add eax, 1
            0xff, 0xc9, // dec ecx
            0x75, 0xf9, // jnz CODE
            0x83, 0xc0, 0x0a, // add eax, 10
            0xc3, // ret
        ];
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(CODE, &prog).unwrap();
        mem.protect(CODE, PAGE_SIZE as u64, RX).unwrap();
        let mut state = ScalarState::new(CODE);
        state.regs[1] = 20;
        let mut engine = Amd64BlockEngine::new().unwrap().with_tier2_threshold(2);
        let outcome = engine
            .run_slice(&mut state, &mut mem, 10_000, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(outcome, Amd64SliceOutcome::RootReturn { .. }));
        assert_eq!(state.regs[0], 30);
        assert!(
            engine.stats.optimized_blocks >= 1,
            "expected Tier-2 SSA self-loop compilation"
        );

        // Straight-line block promoted after hitting tier2_threshold = 2.
        const LINE: u64 = 0x1_4000_2000;
        let straight = [
            0x83, 0xc0, 0x05, // add eax, 5
            0xeb, 0x00, // jmp $+0
        ];
        mem.map_zeroed(LINE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(LINE, &straight).unwrap();
        mem.protect(LINE, PAGE_SIZE as u64, RX).unwrap();
        let before = engine.stats.optimized_blocks;
        for _ in 0..4 {
            let mut s = ScalarState::new(LINE);
            let _ = engine
                .run_slice(&mut s, &mut mem, 2, u64::MAX, 0, 0, None)
                .unwrap();
            assert_eq!(s.regs[0], 5);
        }
        assert!(
            engine.stats.optimized_blocks > before,
            "expected straight-line block promoted to Tier-2"
        );
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn background_promotion_preserves_ids_and_discards_invalidated_code() {
        const CODE: u64 = 0x1_4000_1000;
        for invalidate in [false, true] {
            let mut mem = GuestAddressSpace::new(4);
            mem.map_zeroed(CODE, PAGE_SIZE as u64, RW).unwrap();
            // add eax,5; jmp next
            mem.write(CODE, &[0x83, 0xc0, 5, 0xeb, 0]).unwrap();
            mem.protect(CODE, PAGE_SIZE as u64, RX).unwrap();
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2_threshold(1)
                .with_background_compilation();
            for _ in 0..2 {
                engine.lookup_or_compile(CODE, &mut mem, &None).unwrap();
            }
            assert_eq!(engine.compiler.as_ref().unwrap().pending, 1);
            let reserved = engine.cache.next_id() - 1;
            if invalidate {
                engine.invalidate_all(&mut mem);
            }
            // Installation races neither new translations nor cache eviction.
            engine.cache.reserve_id();
            let start = Instant::now();
            while engine.compiler.as_ref().unwrap().pending != 0 {
                assert!(start.elapsed().as_secs() < 5);
                engine.install_ready(&mem);
                std::thread::yield_now();
            }
            if invalidate {
                assert_eq!(engine.live_blocks(), 0);
            } else {
                assert!(engine.cache.get(reserved).unwrap().optimized);
                let mut state = ScalarState::new(CODE);
                engine
                    .run_slice(&mut state, &mut mem, 2, u64::MAX, 0, 0, None)
                    .unwrap();
                assert_eq!(state.regs[0], 5);
            }
        }
    }

    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    const RO: Permissions = Permissions {
        read: true,
        write: false,
        execute: false,
    };
    const RX: Permissions = Permissions {
        read: true,
        write: false,
        execute: true,
    };
    const RWX: Permissions = Permissions {
        read: true,
        write: true,
        execute: true,
    };

    fn map_rx(mem: &mut GuestAddressSpace, addr: u64, code: &[u8]) {
        mem.map_zeroed(addr, PAGE_SIZE as u64, RW).unwrap();
        mem.write(addr, code).unwrap();
        mem.protect(addr, PAGE_SIZE as u64, RX).unwrap();
    }

    #[test]
    fn low_window_bypasses_cold_tlbs_but_checks_permissions_and_watches() {
        const CODE: u64 = 0x1_4000_3000;
        const DATA: u64 = 0x2_0000_0000;
        let mut mem = GuestAddressSpace::new_windowed(8);
        if mem.native_window().0 == 0 {
            return;
        }
        // mov rax,[rsi]; mov [rdi],rax; jmp next; ret
        map_rx(
            &mut mem,
            CODE,
            &[0x48, 0x8b, 0x06, 0x48, 0x89, 0x07, 0xeb, 0, 0xc3],
        );
        mem.map_zeroed(DATA, 8192, RW).unwrap();
        mem.write(DATA, &42u64.to_le_bytes()).unwrap();
        let dst = DATA + 4096;
        for tier2 in [false, true] {
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0);
            let run = |e: &mut Amd64BlockEngine, m: &mut GuestAddressSpace| {
                let mut state = ScalarState::new(CODE);
                state.regs[6] = DATA;
                state.regs[7] = dst;
                e.run_slice(&mut state, m, 100, 0, 0, 0, None).unwrap()
            };
            assert!(matches!(
                run(&mut engine, &mut mem),
                Amd64SliceOutcome::RootReturn { retired: 3 }
            ));
            assert_eq!(engine.stats.memory_slow_paths, 0);
            let mut bytes = [0; 8];
            mem.read(dst, &mut bytes).unwrap();
            assert_eq!(u64::from_le_bytes(bytes), 42);
            mem.protect(dst, 4096, RO).unwrap();
            assert!(matches!(
                run(&mut engine, &mut mem),
                Amd64SliceOutcome::Fault { retired: 1, .. }
            ));
            mem.protect(dst, 4096, RW).unwrap();
            mem.watch_code(dst, 8);
            assert!(matches!(
                run(&mut engine, &mut mem),
                Amd64SliceOutcome::RootReturn { retired: 3 }
            ));
            // SMC exits the native block, then the dispatcher resumes at the next RIP.
            assert_eq!(
                engine
                    .stats
                    .fallback_reasons
                    .get(&FallbackReason::SelfModifyingCode),
                Some(&1)
            );
            mem.clear_code_watches();
        }
    }

    #[test]
    fn high_sparse_addresses_hit_software_tlb() {
        const CODE: u64 = 0x1_4000_3000;
        let bases = [
            0x0000_0001_4000_8000u64,
            0x0000_7fff_0000_0000u64,
            0xffff_8000_0000_0000u64,
        ];
        // loop: mov rdx, [rsi]; add rax, rdx; mov [rdi], rax; dec ecx; jnz loop; ret
        let prog = [
            0x48, 0x8b, 0x16, // mov rdx, [rsi]
            0x48, 0x01, 0xd0, // add rax, rdx
            0x48, 0x89, 0x07, // mov [rdi], rax
            0xff, 0xc9, // dec ecx
            0x75, 0xf3, // jnz CODE
            0xc3, // ret
        ];
        for &data_base in &bases {
            let mut mem = GuestAddressSpace::new(8);
            map_rx(&mut mem, CODE, &prog);
            mem.map_zeroed(data_base, 2 * PAGE_SIZE as u64, RW).unwrap();
            mem.write(data_base, &7u64.to_le_bytes()).unwrap();
            let dst = data_base + PAGE_SIZE as u64;
            let mut state = ScalarState::new(CODE);
            state.regs[1] = 200; // ecx
            state.regs[6] = data_base; // rsi
            state.regs[7] = dst; // rdi
            let mut engine = Amd64BlockEngine::new().unwrap();
            let outcome = engine
                .run_slice(&mut state, &mut mem, 20_000, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(outcome, Amd64SliceOutcome::RootReturn { .. }));
            assert_eq!(state.regs[0], 1400);
            let mut out = [0u8; 8];
            mem.read(dst, &mut out).unwrap();
            assert_eq!(u64::from_le_bytes(out), 1400);
            assert_eq!(
                engine.stats.memory_slow_paths, 2,
                "expected 1 read TLB miss + 1 write TLB miss for base {data_base:#x}, got {}",
                engine.stats.memory_slow_paths
            );
        }
    }

    #[test]
    fn cross_page_reads_writes_and_ro_second_page_preserve_bytes() {
        const CODE: u64 = 0x1_4000_4000;
        const DATA: u64 = 0x2_0000_0000;
        let edge = DATA + PAGE_SIZE as u64 - 4;
        // mov rax, [rsi]; ret
        let read_prog = [0x48, 0x8b, 0x06, 0xc3];
        // mov [rsi], rax; ret
        let write_prog = [0x48, 0x89, 0x06, 0xc3];
        // movups xmm0, [rsi]; movups [rdi], xmm0; ret
        let xmm_prog = [0x0f, 0x10, 0x06, 0x0f, 0x11, 0x07, 0xc3];

        let mut mem = GuestAddressSpace::new(8);
        map_rx(&mut mem, CODE, &read_prog);
        map_rx(&mut mem, CODE + PAGE_SIZE as u64, &write_prog);
        map_rx(&mut mem, CODE + 2 * PAGE_SIZE as u64, &xmm_prog);
        mem.map_zeroed(DATA, 2 * PAGE_SIZE as u64, RW).unwrap();
        let initial: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        mem.write(edge, &initial).unwrap();

        let mut engine = Amd64BlockEngine::new().unwrap();
        let mut s = ScalarState::new(CODE);
        s.regs[6] = edge;
        let out = engine
            .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        assert_eq!(
            s.regs[0],
            u64::from_le_bytes(initial[..8].try_into().unwrap())
        );

        // Cross-page 16-byte XMM read/write.
        let mut s2 = ScalarState::new(CODE + 2 * PAGE_SIZE as u64);
        s2.regs[6] = edge;
        s2.regs[7] = edge - 0x40;
        let out = engine
            .run_slice(&mut s2, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        let mut got16 = [0u8; 16];
        mem.read(edge - 0x40, &mut got16).unwrap();
        assert_eq!(got16, initial);

        // Protect second page RO -> cross-page write MUST fail without mutating first page.
        mem.protect(DATA + PAGE_SIZE as u64, PAGE_SIZE as u64, RO)
            .unwrap();
        let mut s3 = ScalarState::new(CODE + PAGE_SIZE as u64);
        s3.regs[6] = edge;
        s3.regs[0] = 0xdead_beef_cafe_babe;
        let out = engine
            .run_slice(&mut s3, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(
            matches!(
                out,
                Amd64SliceOutcome::Fault {
                    error: ScalarStepError::Write(MemoryError::PermissionDenied {
                        address,
                        access: Access::Write,
                    }),
                    ..
                } if address == DATA + PAGE_SIZE as u64
            ),
            "unexpected outcome: {out:?}"
        );
        let mut check = [0u8; 8];
        mem.read(edge, &mut check).unwrap();
        assert_eq!(check, initial[..8]);

        // Unmap second page -> cross-page read MUST fail with Read(Unmapped).
        mem.unmap(DATA + PAGE_SIZE as u64, PAGE_SIZE as u64)
            .unwrap();
        let mut s4 = ScalarState::new(CODE);
        s4.regs[6] = edge;
        let out = engine
            .run_slice(&mut s4, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(
            matches!(
                out,
                Amd64SliceOutcome::Fault {
                    error: ScalarStepError::Read(MemoryError::Unmapped(addr)),
                    ..
                } if addr == DATA + PAGE_SIZE as u64
            ),
            "unexpected outcome: {out:?}"
        );
    }

    #[test]
    fn non_canonical_and_overflow_faults_match_interpreter_read_and_write() {
        const CODE: u64 = 0x1_4000_5000;
        let read_prog = [0x48, 0x8b, 0x06, 0xc3]; // mov rax, [rsi]; ret
        let write_prog = [0x48, 0x89, 0x06, 0xc3]; // mov [rsi], rax; ret
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &read_prog);
        map_rx(&mut mem, CODE + PAGE_SIZE as u64, &write_prog);
        let mut engine = Amd64BlockEngine::new().unwrap();

        for (rip, addr) in [
            (CODE, 0x0000_8000_0000_0000u64),
            (CODE + PAGE_SIZE as u64, 0x0000_8000_0000_0000u64),
            (CODE, 0xffff_ffff_ffff_fffcu64),
            (CODE + PAGE_SIZE as u64, 0xffff_ffff_ffff_fffcu64),
        ] {
            let mut interp = ScalarState::new(rip);
            interp.regs[6] = addr;
            let expected = interp.step(&mut mem).unwrap_err();

            let mut jit = ScalarState::new(rip);
            jit.regs[6] = addr;
            let out = engine
                .run_slice(&mut jit, &mut mem, 100, 0, 0, 0, None)
                .unwrap();
            match out {
                Amd64SliceOutcome::Fault { error, .. } => assert_eq!(error, expected),
                other => panic!("expected fault {expected:?}, got {other:?}"),
            }
            assert_eq!(jit.rip, rip);
        }
    }

    #[test]
    fn protect_and_unmap_remap_flush_tlb_and_invalidate_watched_code() {
        const CODE: u64 = 0x1_4000_6000;
        const DATA: u64 = 0x2_0000_2000;
        // mov rax, [rsi]; ret  |  mov [rsi], rax; ret
        let mut mem = GuestAddressSpace::new(6);
        map_rx(&mut mem, CODE, &[0x48, 0x8b, 0x06, 0xc3]);
        map_rx(&mut mem, CODE + PAGE_SIZE as u64, &[0x48, 0x89, 0x06, 0xc3]);
        mem.map_zeroed(DATA, PAGE_SIZE as u64, RW).unwrap();
        mem.write(DATA, &42u64.to_le_bytes()).unwrap();

        let mut engine = Amd64BlockEngine::new().unwrap();
        // Warm read and write TLBs.
        let mut s = ScalarState::new(CODE);
        s.regs[6] = DATA;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 42);
        let mut s = ScalarState::new(CODE + PAGE_SIZE as u64);
        s.regs[6] = DATA;
        s.regs[0] = 99;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));

        // Remove write permission -> write TLB must be flushed.
        mem.protect(DATA, PAGE_SIZE as u64, RO).unwrap();
        let mut s = ScalarState::new(CODE + PAGE_SIZE as u64);
        s.regs[6] = DATA;
        s.regs[0] = 123;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::Fault {
                error: ScalarStepError::Write(MemoryError::PermissionDenied {
                    address: DATA,
                    access: Access::Write,
                }),
                ..
            }
        ));

        // Unmap and remap zeroed at same VA -> read TLB must return 0, not stale 99.
        mem.unmap(DATA, PAGE_SIZE as u64).unwrap();
        mem.map_zeroed(DATA, PAGE_SIZE as u64, RW).unwrap();
        let mut s = ScalarState::new(CODE);
        s.regs[6] = DATA;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 0);
    }

    #[test]
    fn smc_via_gpr_simd_and_push_invalidates_cached_code() {
        const CODE: u64 = 0x1_4000_7000;
        const TARGET: u64 = CODE + 0x40;
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(CODE, PAGE_SIZE as u64, RWX).unwrap();
        // TARGET initially: mov eax, 1; ret
        let v1 = [0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3];
        mem.write(TARGET, &v1).unwrap();

        // Patcher A (GPR store): mov dword ptr [rsi], 2; jmp TARGET
        // At CODE+0x00
        let gpr_patch = [
            0xc7, 0x06, 0x02, 0x00, 0x00, 0x00, // mov dword ptr [rsi], 2
            0xeb, 0x38, // jmp +0x38 -> CODE+0x40 (TARGET)
        ];
        // Patcher B (SIMD store): movups [rsi], xmm0; jmp TARGET
        // At CODE+0x10
        let simd_patch = [
            0x0f, 0x11, 0x06, // movups [rsi], xmm0
            0xeb, 0x2b, // jmp +0x2b -> CODE+0x40 (TARGET)
        ];
        // Patcher C (PUSH onto watched code): push rax; jmp TARGET
        // At CODE+0x20
        let push_patch = [
            0x50, // push rax
            0xeb, 0x1d, // jmp +0x1d -> CODE+0x40 (TARGET)
        ];
        mem.write(CODE, &gpr_patch).unwrap();
        mem.write(CODE + 0x10, &simd_patch).unwrap();
        mem.write(CODE + 0x20, &push_patch).unwrap();

        let mut engine = Amd64BlockEngine::new().unwrap();
        // Warm TARGET cache -> returns 1.
        let mut s = ScalarState::new(TARGET);
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 1);

        // 1. GPR store patches imm32 at TARGET+1 to 2.
        let mut s = ScalarState::new(CODE);
        s.regs[6] = TARGET + 1;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 2);

        // 2. SIMD store writes `mov eax, 3; ret` directly over TARGET.
        let mut s = ScalarState::new(CODE + 0x10);
        s.regs[6] = TARGET;
        let mut v3 = [0u8; 16];
        v3[..6].copy_from_slice(&[0xb8, 0x03, 0x00, 0x00, 0x00, 0xc3]);
        s.xmm[0] = v3;
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 3);

        // 3. PUSH writes `mov eax, 4; ret` directly over TARGET (rsp = TARGET + 8 -> TARGET).
        let mut s = ScalarState::new(CODE + 0x20);
        s.regs[4] = TARGET + 8;
        s.regs[0] = u64::from_le_bytes([0xb8, 0x04, 0x00, 0x00, 0x00, 0xc3, 0x90, 0x90]);
        let inv_before = engine.stats.code_invalidations;
        let out = engine
            .run_slice(&mut s, &mut mem, 100, TARGET, 0, 0, None)
            .unwrap();
        assert!(
            matches!(out, Amd64SliceOutcome::RootReturn { .. }),
            "unexpected outcome: {out:?}"
        );
        assert_eq!(s.regs[0], 4);
        assert_eq!(s.regs[4], TARGET);
        assert!(
            engine.stats.code_invalidations > inv_before,
            "expected SMC invalidation on push over watched code"
        );
    }

    #[test]
    fn direct_branch_call_ret_and_indirect_blocks_link_and_reduce_dispatches() {
        const ENTRY: u64 = 0x1_4000_8000;
        const HELPER: u64 = 0x1_4000_9000;
        const LOOP: u64 = 0x1_4000_a000;
        const STACK: u64 = 0x2_0000_4000;
        let mut mem = GuestAddressSpace::new(8);
        // ENTRY: mov ecx, 50; jmp LOOP
        map_rx(
            &mut mem,
            ENTRY,
            &[0xb9, 50, 0, 0, 0, 0xe9, 0xf6, 0x1f, 0, 0],
        );
        // LOOP: call HELPER; dec ecx; jnz LOOP; ret  (separate blocks across call/ret!)
        // call disp = HELPER - (LOOP + 5) = -0x1005 = 0xffffeffb
        map_rx(
            &mut mem,
            LOOP,
            &[
                0xe8, 0xfb, 0xef, 0xff, 0xff, // call HELPER
                0xff, 0xc9, // dec ecx
                0x75, 0xf7, // jnz LOOP
                0xc3, // ret
            ],
        );
        // HELPER: add eax, 3; ret
        map_rx(&mut mem, HELPER, &[0x83, 0xc0, 0x03, 0xc3]);
        mem.map_zeroed(STACK, PAGE_SIZE as u64, RW).unwrap();

        let root_rsp = STACK + 0x800;
        let mut s = ScalarState::new(ENTRY);
        s.regs[4] = root_rsp;
        let mut engine = Amd64BlockEngine::new().unwrap();
        let out = engine
            .run_slice(
                &mut s,
                &mut mem,
                100_000,
                root_rsp,
                STACK,
                STACK + PAGE_SIZE as u64,
                None,
            )
            .unwrap();
        assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        assert_eq!(s.regs[0], 150);
        assert!(
            engine.stats.block_link_hits > 0,
            "expected direct/indirect block link hits, got {}",
            engine.stats.block_link_hits
        );
        assert!(
            engine.stats.dispatches < engine.stats.executed_blocks,
            "expected dispatches ({}) < executed_blocks ({})",
            engine.stats.dispatches,
            engine.stats.executed_blocks
        );
    }

    #[test]
    fn promote_block_relinks_incoming_edge_and_retires_old_tier1_block() {
        const ENTRY: u64 = 0x1_4000_b000;
        const HOT: u64 = 0x1_4000_c000;
        let mut mem = GuestAddressSpace::new(4);
        // ENTRY: jmp HOT
        map_rx(&mut mem, ENTRY, &[0xe9, 0xfb, 0x0f, 0x00, 0x00]);
        // HOT: add eax, 7; ret
        map_rx(&mut mem, HOT, &[0x83, 0xc0, 0x07, 0xc3]);

        let mut engine = Amd64BlockEngine::new().unwrap().with_tier2_threshold(2);
        let mut s = ScalarState::new(ENTRY);
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 7);
        let live_after_warmup = engine.live_blocks();

        // Trigger Tier-2 promotion of HOT (and ENTRY) without leaking old Tier-1 blocks.
        for _ in 0..5 {
            let mut s = ScalarState::new(ENTRY);
            assert!(matches!(
                engine
                    .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                    .unwrap(),
                Amd64SliceOutcome::RootReturn { .. }
            ));
            assert_eq!(s.regs[0], 7);
        }
        assert!(engine.stats.optimized_blocks >= 1);
        assert_eq!(
            engine.live_blocks(),
            live_after_warmup,
            "promoted Tier-1 block should be retired"
        );
    }

    #[test]
    fn invalidate_range_unpatches_incoming_direct_links() {
        const ENTRY: u64 = 0x1_4000_d000;
        const TARGET: u64 = 0x1_4000_e000;
        let mut mem = GuestAddressSpace::new(4);
        // ENTRY: jmp TARGET
        map_rx(&mut mem, ENTRY, &[0xe9, 0xfb, 0x0f, 0x00, 0x00]);
        // TARGET: mov eax, 11; ret
        map_rx(&mut mem, TARGET, &[0xb8, 11, 0, 0, 0, 0xc3]);

        let mut engine = Amd64BlockEngine::new().unwrap().with_tier2(false);
        for _ in 0..2 {
            let mut s = ScalarState::new(ENTRY);
            assert!(matches!(
                engine
                    .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                    .unwrap(),
                Amd64SliceOutcome::RootReturn { .. }
            ));
            assert_eq!(s.regs[0], 11);
        }
        assert!(engine.stats.block_link_hits > 0);
        assert_eq!(engine.live_blocks(), 2);

        // spec: EXEC-AMD64-72
        engine.runtime.record_indirect(ENTRY, 11);
        engine.runtime.record_indirect(TARGET, 22);
        // Unmap/patch TARGET page via invalidate_range -> ENTRY link must be unpatched!
        let dropped = engine.invalidate_range(TARGET, PAGE_SIZE as u64);
        assert_eq!(dropped, 1);
        assert_eq!(engine.live_blocks(), 1);
        assert_eq!(engine.runtime.indirect_slot(TARGET).unwrap().host_target, 0);
        assert_eq!(engine.runtime.indirect_slot(ENTRY).unwrap().host_target, 11);
        engine.runtime.flush_indirect();
        mem.protect(TARGET, PAGE_SIZE as u64, RW).unwrap();
        mem.write(TARGET, &[0xb8, 22, 0, 0, 0, 0xc3]).unwrap();
        mem.protect(TARGET, PAGE_SIZE as u64, RX).unwrap();
        let mut s = ScalarState::new(ENTRY);
        assert!(matches!(
            engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap(),
            Amd64SliceOutcome::RootReturn { .. }
        ));
        assert_eq!(s.regs[0], 22);
    }

    #[test]
    fn small_code_cache_eviction_recovers_cleanly() {
        const PAGE_BASE: u64 = 0x1_4001_0000;
        const BLOCKS: u64 = 200;
        let mut mem = GuestAddressSpace::new(BLOCKS as usize);
        for i in 0..BLOCKS {
            map_rx(
                &mut mem,
                PAGE_BASE + i * PAGE_SIZE as u64,
                &[0xb8, i as u8 + 1, 0, 0, 0, 0xc3],
            );
        }
        // A one-page cache forces repeated eviction while trampolines remain intact.
        let small = adv_cpu_core::virtual_memory::host_page_size().unwrap();
        let mut engine = Amd64BlockEngine::with_cache_limits(small, small, small).unwrap();
        for round in 0..2 {
            for i in 0..BLOCKS {
                let mut s = ScalarState::new(PAGE_BASE + i * PAGE_SIZE as u64);
                let out = engine
                    .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                    .unwrap();
                assert!(
                    matches!(out, Amd64SliceOutcome::RootReturn { .. }),
                    "round {round} page {i}: {out:?}"
                );
                assert_eq!(s.regs[0], i + 1);
            }
        }
        assert!(
            engine.stats.code_invalidations > 0,
            "expected cache evictions on the one-page pool"
        );
    }

    #[test]
    fn guarded_vector_loop_publishes_each_exit_after_a_backedge() {
        const BASE: u64 = 0x1_4002_0000;
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(BASE, 8192, RWX).unwrap();
        let code = BASE + 4096 - 8;
        // paddb xmm0,xmm1; cmp ecx,edx; je done
        // pxor xmm2,xmm1; cmp ecx,ebx; je done
        // paddb xmm2,xmm0; mov eax,[rsi]; dec ecx; jnz head; done: ret
        mem.write(
            code,
            &[
                0x66, 0x0f, 0xfc, 0xc1, 0x39, 0xd1, 0x74, 18, 0x66, 0x0f, 0xef, 0xd1, 0x39, 0xd9,
                0x74, 10, 0x66, 0x0f, 0xfc, 0xd0, 0x8b, 0x06, 0xff, 0xc9, 0x75, 0xe6, 0xc3,
            ],
        )
        .unwrap();
        let mut engine = Amd64BlockEngine::new().unwrap();
        for (first, second, valid, steps) in [
            (2, 0, true, 13),
            (0, 2, true, 16),
            (0, 0, true, 30),
            (3, 0, false, 3),
            (0, 0, false, 7),
        ] {
            let mut state = ScalarState::new(code);
            state.regs[1] = 3;
            state.regs[2] = first;
            state.regs[3] = second;
            state.regs[6] = if valid { BASE } else { 0 };
            state.xmm[1] = [5; 16];
            let mut reference = state.clone();
            for _ in 0..steps {
                reference.step(&mut mem).unwrap();
            }
            let out = engine
                .run_slice(&mut state, &mut mem, 100, 0, 0, 0, None)
                .unwrap();
            if !valid && first == 0 {
                assert!(
                    matches!(out, Amd64SliceOutcome::Fault { retired: 7, .. }),
                    "{out:?}"
                );
                assert_eq!(state.rip, reference.rip);
            } else {
                assert!(
                    matches!(out,Amd64SliceOutcome::RootReturn{retired} if retired==steps),
                    "{out:?}"
                );
            }
            assert_eq!(state.regs, reference.regs);
            assert_eq!(state.xmm, reference.xmm);
            assert_eq!(state.rflags, reference.rflags);
            let block = engine
                .cache
                .lookup(code, mem.id(), engine.config_flags, |p| mem.page_version(p))
                .unwrap();
            assert!(block.optimized && block.is_self_loop);
            assert_eq!(block.inst_count, 10);
            assert_eq!(block.key.page_versions.len(), 2);
        }
    }

    #[test]
    fn vector_region_recovers_branch_and_fault_state_across_pages() {
        const BASE: u64 = 0x1_4002_0000;
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(BASE, 8192, RWX).unwrap();
        let code = BASE + 4096 - 8;
        // pxor xmm0,xmm1; test ecx,ecx; jz done
        // paddb xmm0,xmm2; mov eax,[rdx]; dec ecx; jz other; done: ret; other: ret
        mem.write(
            code,
            &[
                0x66, 0x0f, 0xef, 0xc1, 0x85, 0xc9, 0x74, 10, 0x66, 0x0f, 0xfc, 0xc2, 0x8b, 0x02,
                0xff, 0xc9, 0x74, 1, 0xc3, 0xc3,
            ],
        )
        .unwrap();
        let mut engine = Amd64BlockEngine::new().unwrap();
        for (counter, valid) in [
            (0, false),
            (1, true),
            (2, true),
            (1, false),
            (0, false),
            (2, true),
        ] {
            let mut state = ScalarState::new(code);
            state.regs[1] = counter;
            state.regs[2] = if valid { BASE } else { 0 };
            state.xmm[0] = [37; 16];
            state.xmm[1] = [5; 16];
            state.xmm[2] = [3; 16];
            let mut reference = state.clone();
            let steps = if counter == 0 {
                3
            } else if valid {
                7
            } else {
                4
            };
            for _ in 0..steps {
                reference.step(&mut mem).unwrap();
            }
            let out = engine
                .run_slice(&mut state, &mut mem, 100, 0, 0, 0, None)
                .unwrap();
            if !valid && counter != 0 {
                assert!(matches!(out, Amd64SliceOutcome::Fault { retired: 4, .. }));
                assert_eq!(state.rip, reference.rip);
            } else {
                assert!(
                    matches!(out, Amd64SliceOutcome::RootReturn { retired } if retired == steps),
                    "{out:?}"
                );
            }
            assert_eq!(state.regs, reference.regs);
            assert_eq!(state.xmm, reference.xmm);
            assert_eq!(state.rflags, reference.rflags);
            let block = engine
                .cache
                .lookup(code, mem.id(), engine.config_flags, |p| mem.page_version(p))
                .unwrap();
            assert!(block.optimized && !block.is_self_loop);
            assert_eq!(block.inst_count, 7);
            assert_eq!(block.key.page_versions.len(), 2);
            if counter == 1 && !valid {
                mem.write(code + 10, &[0xf8]).unwrap(); // psubb
            }
        }
        assert!(engine.stats.code_invalidations > 0);
    }

    #[test]
    fn joined_loop_charges_only_executed_instructions_and_watches_the_tail() {
        const BASE: u64 = 0x1_4002_0000;
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(BASE, 8192, RWX).unwrap();
        let code = BASE + 4096 - 8;
        // test ecx,1; jz join; mov eax,edx; join: dec ecx; jnz head; ret
        mem.write(
            code,
            &[
                0xf7, 0xc1, 1, 0, 0, 0, 0x74, 2, 0x89, 0xd0, 0xff, 0xc9, 0x75, 0xf2, 0xc3,
            ],
        )
        .unwrap();
        let mut engine = Amd64BlockEngine::new().unwrap();
        for expected in [29, 41] {
            let before = engine.stats.native_instructions;
            let mut state = ScalarState::new(code);
            state.regs[1] = 4;
            state.regs[2] = 29;
            state.regs[3] = 41;
            let out = engine
                .run_slice(&mut state, &mut mem, 100, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(out, Amd64SliceOutcome::RootReturn { retired: 18 }));
            assert_eq!(engine.stats.native_instructions - before, 18);
            assert_eq!(state.regs[0], expected);
            let block = engine
                .cache
                .lookup(code, mem.id(), engine.config_flags, |p| mem.page_version(p))
                .unwrap();
            assert!(block.optimized && block.is_self_loop);
            assert_eq!(block.key.page_versions.len(), 2);
            if expected == 29 {
                mem.write(code + 9, &[0xd8]).unwrap(); // mov eax,ebx
            }
        }
        assert!(engine.stats.code_invalidations > 0);
    }

    #[test]
    fn loop_region_declines_skipped_loads_and_thunk_boundaries() {
        let base = 0x1_4002_0000;
        let mut mem = GuestAddressSpace::new(2);
        // test ecx,ecx; jz join; mov eax,[rdx]; join: dec ecx; jnz head
        mem.map_zeroed(base, 4096, RWX).unwrap();
        mem.write(
            base,
            &[0x85, 0xc9, 0x74, 2, 0x8b, 2, 0xff, 0xc9, 0x75, 0xf6],
        )
        .unwrap();
        let builder = Amd64BlockBuilder::new(Amd64BlockConfig::default());
        let head = builder.build(&mem, base, |_| false).unwrap();
        assert!(builder.loop_region(&mem, &head, |_| false).is_none());
        mem.write(base + 4, &[0x89, 0xd0]).unwrap();
        assert!(builder.loop_region(&mem, &head, |_| false).is_some());
        for boundary in [base + 4, base + 6, base + 8] {
            assert!(
                builder
                    .loop_region(&mem, &head, |at| at == boundary)
                    .is_none()
            );
        }
    }

    #[test]
    fn linked_loop_promotes_its_non_dispatch_entry_without_block_counters() {
        const A: u64 = 0x1_4002_1000;
        const B: u64 = A + 0x1000;
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, A, &[0x83, 0xc0, 0x01, 0xe9, 0xf8, 0x0f, 0, 0]);
        map_rx(
            &mut mem,
            B,
            &[0xff, 0xc9, 0x0f, 0x85, 0xf8, 0xef, 0xff, 0xff, 0xc3],
        );
        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2_threshold(3)
            .with_detailed_counters(false);
        let mut state = ScalarState::new(A);
        state.regs[1] = 100_000;
        for _ in 0..7 {
            let out = engine
                .run_slice(&mut state, &mut mem, 1024, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(
                out,
                Amd64SliceOutcome::BudgetExhausted { retired: 1024 }
            ));
            assert_eq!(state.rip, A);
        }
        assert_eq!(state.regs[0], 7 * 256);
        assert_eq!(engine.stats.optimized_blocks, 2);
        assert_eq!(engine.live_blocks(), 2);
        assert_eq!(engine.stats.block_link_misses, 2);
    }

    #[test]
    fn mid_loop_budget_interrupts_tier1_tier2_and_linked_two_block_loops() {
        const SELF_LOOP: u64 = 0x1_4002_0000;
        const BLK_A: u64 = 0x1_4002_1000;
        const BLK_B: u64 = 0x1_4002_2000;
        let mut mem = GuestAddressSpace::new(6);
        // SELF_LOOP: add eax, 1; dec ecx; jnz SELF_LOOP; ret
        map_rx(
            &mut mem,
            SELF_LOOP,
            &[0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9, 0xc3],
        );
        // BLK_A: add eax, 1; jmp BLK_B
        map_rx(&mut mem, BLK_A, &[0x83, 0xc0, 0x01, 0xe9, 0xf8, 0x0f, 0, 0]);
        // BLK_B: dec ecx; jnz BLK_A; ret  (disp = BLK_A - (BLK_B + 8) = -0x1008 = 0xffffeff8)
        map_rx(
            &mut mem,
            BLK_B,
            &[0xff, 0xc9, 0x0f, 0x85, 0xf8, 0xef, 0xff, 0xff, 0xc3],
        );

        for tier2 in [false, true] {
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0);
            // 1. Self-loop interrupted at budget 13 (4 full iters = 12 insts).
            let mut s = ScalarState::new(SELF_LOOP);
            s.regs[1] = 1000;
            let out = engine
                .run_slice(&mut s, &mut mem, 13, 0, 0, 0, None)
                .unwrap();
            assert!(
                matches!(
                    out,
                    Amd64SliceOutcome::BudgetPartial {
                        remaining: 1,
                        retired: 12
                    }
                ),
                "tier2={tier2}: {out:?}"
            );
            assert_eq!(s.regs[0], 4);
            assert_eq!(s.regs[1], 996);

            // 2. Two-block linked loop interrupted at budget 11 (2*2+2*2 + 2 = 10 insts).
            let mut s2 = ScalarState::new(BLK_A);
            s2.regs[1] = 1000;
            let out2 = engine
                .run_slice(&mut s2, &mut mem, 11, 0, 0, 0, None)
                .unwrap();
            assert!(
                matches!(
                    out2,
                    Amd64SliceOutcome::BudgetPartial {
                        remaining: 1,
                        retired: 10
                    }
                ),
                "tier2={tier2}: {out2:?}"
            );
            let mut interp = ScalarState::new(BLK_A);
            interp.regs[1] = 1000;
            for _ in 0..10 {
                interp.step(&mut mem).unwrap();
            }
            assert_eq!(s2.regs, interp.regs);
            assert_eq!(s2.rip, interp.rip);
            assert_eq!(s2.rflags & 0x8d5, interp.rflags & 0x8d5);
        }
    }

    #[test]
    fn bnd_prefixed_branches_and_addr32_lea_match_interpreter_tier1_and_tier2() {
        const CODE: u64 = 0x1_4003_0000;
        const HELPER: u64 = 0x1_4003_0100;
        const STACK: u64 = 0x2_0000_8000;
        let mut mem = GuestAddressSpace::new(6);
        mem.map_zeroed(STACK, PAGE_SIZE as u64, RW).unwrap();

        // Main:
        //   0x00: 67 49 8d 44 48 10    lea rax, [r8d + r9d*2 + 0x10]   (32-bit wrap!)
        //   0x06: 67 48 8d 1d 20 00 00 00  lea rbx, [eip + 0x20]       (32-bit RIP wrap!)
        //   0x0e: f2 e8 ed 00 00 00    bnd call HELPER (next=0x14, disp=0x100-0x14=0xec? Wait: 0x0e+6=0x14, 0x100-0x14=0xec)
        //   0x14: 83 f8 00             cmp eax, 0
        //   0x17: f2 75 03             bnd jne +3 (-> 0x1d)
        //   0x1a: b9 99 00 00 00       mov ecx, 0x99 (skipped)
        //   0x1d: f2 73 02             bnd jae +2 (-> 0x22)
        //   0x20: eb fe                jmp $-2 (skipped)
        //   0x22: f2 eb 02             bnd jmp +2 (-> 0x27)
        //   0x25: 90 90                nop; nop
        //   0x27: f2 c3                bnd ret
        let main_code = [
            0x67, 0x4b, 0x8d, 0x44, 0x48, 0x10, // lea rax, [r8d + r9d*2 + 0x10]
            0x67, 0x48, 0x8d, 0x1d, 0x20, 0x00, 0x00, 0x00, // lea rbx, [eip + 0x20]
            0xf2, 0xe8, 0xec, 0x00, 0x00, 0x00, // bnd call HELPER (CODE+0x100)
            0x83, 0xf8, 0x00, // cmp eax, 0
            0xf2, 0x75, 0x05, // bnd jne +5 (-> 0x1f)
            0xb9, 0x99, 0x00, 0x00, 0x00, // mov ecx, 0x99 (5 bytes, skipped)
            0xf2, 0x73, 0x02, // bnd jae +2 (-> 0x24)
            0xeb, 0xfe, // jmp $-2 (2 bytes, skipped)
            0xf2, 0xeb, 0x02, // bnd jmp +2 (-> 0x29)
            0x90, 0x90, // nop; nop
            0xf2, 0xc3, // bnd ret
        ];
        // HELPER at CODE+0x100: add rax, 1; bnd ret
        let helper_code = [0x48, 0x83, 0xc0, 0x01, 0xf2, 0xc3];

        mem.map_zeroed(CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(CODE, &main_code).unwrap();
        mem.write(HELPER, &helper_code).unwrap();
        mem.protect(CODE, PAGE_SIZE as u64, RX).unwrap();

        let root_rsp = STACK + 0x800;
        let mut init = ScalarState::new(CODE);
        init.regs[4] = root_rsp;
        // High upper 32 bits + overflow past 2^32 to verify 32-bit wrap & zero-extend.
        init.regs[8] = 0xaaaa_0000_ffff_fff0;
        init.regs[9] = 0xbbbb_0000_0000_0008;

        // Reference via interpreter until bnd ret at root_rsp.
        let mut interp = init.clone();
        for _ in 0..9 {
            interp.step(&mut mem).unwrap();
        }
        assert_eq!(interp.rip, CODE + 0x29);

        for tier2 in [false, true] {
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0);
            let mut jit = init.clone();
            let out = engine
                .run_slice(
                    &mut jit,
                    &mut mem,
                    1000,
                    root_rsp,
                    STACK,
                    STACK + PAGE_SIZE as u64,
                    None,
                )
                .unwrap();
            assert!(
                matches!(out, Amd64SliceOutcome::RootReturn { .. }),
                "tier2={tier2}: {out:?}"
            );
            assert_eq!(jit.regs, interp.regs, "tier2={tier2} GPR mismatch");
            assert_eq!(jit.rip, interp.rip, "tier2={tier2} RIP mismatch");
            assert_eq!(
                engine
                    .stats
                    .fallback_reasons
                    .get(&FallbackReason::UnsupportedInstruction),
                None,
                "tier2={tier2}: expected zero UnsupportedInstruction fallbacks"
            );
        }
    }

    #[test]
    fn thunk_range_exit_does_not_inflate_block_link_misses() {
        const CODE: u64 = 0x1_4003_2000;
        const THUNK: u64 = 0x1_4003_3000;
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(CODE, PAGE_SIZE as u64, RW).unwrap();
        // jmp THUNK (disp = 0x1000 - 5 = 0x0ffb)
        mem.write(CODE, &[0xe9, 0xfb, 0x0f, 0x00, 0x00]).unwrap();
        // jmp rax (indirect jump to THUNK)
        mem.write(CODE + 0x100, &[0xff, 0xe0]).unwrap();
        mem.protect(CODE, PAGE_SIZE as u64, RX).unwrap();

        let mut engine = Amd64BlockEngine::new().unwrap().with_profile(true);
        let thunk_range = Some(THUNK..(THUNK + 0x1000));

        let mut s1 = ScalarState::new(CODE);
        let out1 = engine
            .run_slice(&mut s1, &mut mem, 100, 0, 0, 0, thunk_range.clone())
            .unwrap();
        assert!(matches!(out1, Amd64SliceOutcome::ThunkEntry { .. }));
        assert_eq!(engine.stats.block_link_misses, 0);

        let mut s2 = ScalarState::new(CODE + 0x100);
        s2.regs[0] = THUNK;
        let out2 = engine
            .run_slice(&mut s2, &mut mem, 100, 0, 0, 0, thunk_range)
            .unwrap();
        assert!(matches!(out2, Amd64SliceOutcome::ThunkEntry { .. }));
        assert_eq!(engine.stats.block_link_misses, 0);
        let profile = engine.profile.as_ref().unwrap();
        assert_eq!(profile.exit_thunk, 2);
        assert_eq!(profile.exit_indirect_miss + profile.exit_link_miss, 0);
    }

    #[test]
    fn multi_predecessor_join_block_promotes_via_bfs_sampling() {
        const ENTRY1: u64 = 0x1_4004_0000;
        const ENTRY2: u64 = 0x1_4004_1000;
        const JOIN: u64 = 0x1_4004_2000;
        const BODY: u64 = 0x1_4004_3000;
        let mut mem = GuestAddressSpace::new(8);
        // ENTRY1: add eax, 1; jmp JOIN
        map_rx(
            &mut mem,
            ENTRY1,
            &[0x83, 0xc0, 0x01, 0xe9, 0xf8, 0x1f, 0, 0],
        );
        // ENTRY2: add eax, 2; jmp JOIN
        map_rx(
            &mut mem,
            ENTRY2,
            &[0x83, 0xc0, 0x02, 0xe9, 0xf8, 0x0f, 0, 0],
        );
        // JOIN: add eax, 3; jmp BODY
        map_rx(&mut mem, JOIN, &[0x83, 0xc0, 0x03, 0xe9, 0xf8, 0x0f, 0, 0]);
        // BODY: dec ecx; jnz JOIN; ret
        map_rx(
            &mut mem,
            BODY,
            &[0xff, 0xc9, 0x0f, 0x85, 0xf8, 0xef, 0xff, 0xff, 0xc3],
        );

        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2_threshold(3)
            .with_detailed_counters(false);

        // Warm up ENTRY1 -> JOIN, ENTRY2 -> JOIN, and BODY -> JOIN so JOIN
        // has 3 incoming linked predecessors (sole_predecessor would return None).
        for entry in [ENTRY1, ENTRY2] {
            let mut s = ScalarState::new(entry);
            s.regs[1] = 2;
            let out = engine
                .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        }

        let mut state = ScalarState::new(JOIN);
        state.regs[1] = 100_000;
        for _ in 0..8 {
            let out = engine
                .run_slice(&mut state, &mut mem, 1024, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(
                out,
                Amd64SliceOutcome::BudgetExhausted { retired: 1024 }
            ));
        }
        assert_eq!(state.regs[0], 8 * 256 * 3);
        assert!(
            engine.stats.optimized_blocks >= 2,
            "expected both JOIN and BODY to promote to Tier-2, got {}",
            engine.stats.optimized_blocks
        );
    }

    #[test]
    fn aligned_16b_movaps_and_shuffle_words_match_interpreter_and_shrink_code() {
        const MOVAPS_CODE: u64 = 0x1_4004_4000;
        const SHUF_ID_CODE: u64 = 0x1_4004_5000;
        const SHUF_REV_CODE: u64 = 0x1_4004_5100;
        const SHUF_CODE: u64 = 0x1_4004_6000;
        const DATA: u64 = 0x2_0001_0000;
        let mut mem = GuestAddressSpace::new(8);
        // movaps xmm0, [rsi]; movaps [rdi], xmm0; ret
        map_rx(
            &mut mem,
            MOVAPS_CODE,
            &[0x0f, 0x28, 0x06, 0x0f, 0x29, 0x07, 0xc3],
        );
        // pshuflw xmm0, xmm0, 0xe4; ret (identity) vs pshuflw xmm0, xmm0, 0x1b; ret (reverse)
        mem.map_zeroed(SHUF_ID_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(SHUF_ID_CODE, &[0xf2, 0x0f, 0x70, 0xc0, 0xe4, 0xc3])
            .unwrap();
        mem.write(SHUF_REV_CODE, &[0xf2, 0x0f, 0x70, 0xc0, 0x1b, 0xc3])
            .unwrap();
        mem.protect(SHUF_ID_CODE, PAGE_SIZE as u64, RX).unwrap();
        // pshuflw/pshufhw: identity (0xe4), partial identity (0xd8), reverse (0x1b),
        // broadcast (0x00), both in-place and two-register forms.
        let shuf_prog = [
            0xf2, 0x0f, 0x70, 0xc0, 0xe4, // pshuflw xmm0, xmm0, 0xe4 (identity no-op)
            0xf2, 0x0f, 0x70, 0xc8, 0xe4, // pshuflw xmm1, xmm0, 0xe4 (identity mov)
            0xf2, 0x0f, 0x70, 0xd0, 0xd8, // pshuflw xmm2, xmm0, 0xd8 (partial identity)
            0xf3, 0x0f, 0x70, 0xd8, 0xd8, // pshufhw xmm3, xmm0, 0xd8 (partial identity)
            0xf2, 0x0f, 0x70, 0xe0, 0x1b, // pshuflw xmm4, xmm0, 0x1b (reverse)
            0xf3, 0x0f, 0x70, 0xe8, 0x00, // pshufhw xmm5, xmm0, 0x00 (broadcast)
            0xf2, 0x0f, 0x70, 0xc0, 0x1b, // pshuflw xmm0, xmm0, 0x1b (in-place reverse)
            0xf3, 0x0f, 0x70, 0xc0, 0xd8, // pshufhw xmm0, xmm0, 0xd8 (in-place partial)
            0xc3, // ret
        ];
        map_rx(&mut mem, SHUF_CODE, &shuf_prog);
        mem.map_zeroed(DATA, PAGE_SIZE as u64, RW).unwrap();
        let pattern: [u8; 16] = [
            0x01, 0x10, 0x23, 0x32, 0x45, 0x54, 0x67, 0x76, 0x89, 0x98, 0xab, 0xba, 0xcd, 0xdc,
            0xef, 0xfe,
        ];
        mem.write(DATA, &pattern).unwrap();

        // Verify identity pshuflw emits fewer AArch64 words than non-identity in Tier-2 SSA.
        let builder = Amd64BlockBuilder::new(Amd64BlockConfig::default());
        let id_blk = builder.build(&mem, SHUF_ID_CODE, |_| false).unwrap();
        let rev_blk = builder.build(&mem, SHUF_REV_CODE, |_| false).unwrap();
        let id_compiled =
            compile_amd64_ssa_with_options(&lower_amd64_block(&id_blk).unwrap(), 1, false).unwrap();
        let rev_compiled =
            compile_amd64_ssa_with_options(&lower_amd64_block(&rev_blk).unwrap(), 2, false)
                .unwrap();
        assert!(
            id_compiled.words.len() < rev_compiled.words.len(),
            "expected identity pshuflw ({} words) < reverse pshuflw ({} words)",
            id_compiled.words.len(),
            rev_compiled.words.len()
        );

        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(true)
            .with_tier2_threshold(0);

        // Aligned movaps succeeds and copies all 16 bytes.
        let mut s = ScalarState::new(MOVAPS_CODE);
        s.regs[6] = DATA;
        s.regs[7] = DATA + 0x40;
        let out = engine
            .run_slice(&mut s, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        let mut got = [0u8; 16];
        mem.read(DATA + 0x40, &mut got).unwrap();
        assert_eq!(got, pattern);

        // Misaligned movaps still faults with MisalignedSimd.
        let mut bad = ScalarState::new(MOVAPS_CODE);
        bad.regs[6] = DATA + 4;
        bad.regs[7] = DATA + 0x40;
        let out = engine
            .run_slice(&mut bad, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(
            out,
            Amd64SliceOutcome::Fault {
                error: ScalarStepError::MisalignedSimd(addr),
                ..
            } if addr == DATA + 4
        ));

        // ShuffleWords Tier-2 execution matches interpreter byte-for-byte.
        let mut interp = ScalarState::new(SHUF_CODE);
        interp.xmm[0] = pattern;
        let mut jit = interp.clone();
        for _ in 0..8 {
            interp.step(&mut mem).unwrap();
        }
        let out = engine
            .run_slice(&mut jit, &mut mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
        assert_eq!(jit.xmm, interp.xmm);
    }

    #[test]
    fn multi_page_strip_bulk_copy_and_sse_blend_match_interpreter_with_overlaps_and_faults() {
        const COPY16_CODE: u64 = 0x1_0001_0000;
        const COPY1_CODE: u64 = 0x1_0001_1000;
        const BLEND8_CODE: u64 = 0x1_0001_2000;
        const SRC_BASE: u64 = 0x1_0010_0000;
        const DST_BASE: u64 = 0x1_0020_0000;
        const OVERLAP_BASE: u64 = 0x1_0030_0000;

        // 16-byte SSE copy self-loop matching real hot pattern:
        //   movups xmm0, [r8 + rcx]; mov rax, rcx; add rcx, 16; movaps [rax], xmm0; add edx, -1; jne -21; ret
        let copy16: [u8; 22] = [
            0x41, 0x0f, 0x10, 0x04, 0x08, // movups xmm0, [r8 + rcx]
            0x48, 0x89, 0xc8, // mov rax, rcx
            0x48, 0x83, 0xc1, 0x10, // add rcx, 16
            0x0f, 0x29, 0x00, // movaps [rax], xmm0
            0x83, 0xc2, 0xff, // add edx, -1
            0x75, 0xec, // jne -20 (to 0)
            0xc3, // ret
            0x90,
        ];
        // 1-byte copy self-loop:
        //   movzx eax, byte [r8]; lea r8, [r8+1]; mov [r10], al; inc r10; sub ecx, 1; jne -19; ret
        let copy1: [u8; 20] = [
            0x41, 0x0f, 0xb6, 0x00, // movzx eax, byte [r8]
            0x4d, 0x8d, 0x40, 0x01, // lea r8, [r8 + 1]
            0x41, 0x88, 0x02, // mov [r10], al
            0x49, 0xff, 0xc2, // inc r10
            0x83, 0xe9, 0x01, // sub ecx, 1
            0x75, 0xed, // jne -19 (to 0)
            0xc3, // ret
        ];
        // 8-byte SSE2 alpha cross-fade self-loop (dead-high-half packuswb + 4x unroll + multi-page):
        //   movsd xmm0, [rdx]; add rdx, 8; movsd xmm1, [rax]; punpcklbw xmm1, xmm2; punpcklbw xmm0, xmm2;
        //   psubw xmm1, xmm0; pmullw xmm1, xmm3; psraw xmm1, 7; paddw xmm1, xmm0; packuswb xmm1, xmm2;
        //   movsd [rax], xmm1; add rax, 8; add ecx, -1; jne loop; ret
        let blend8: [u8; 55] = [
            0xf2, 0x0f, 0x10, 0x02, // movsd xmm0, [rdx]
            0x48, 0x83, 0xc2, 0x08, // add rdx, 8
            0xf2, 0x0f, 0x10, 0x08, // movsd xmm1, [rax]
            0x66, 0x0f, 0x60, 0xca, // punpcklbw xmm1, xmm2
            0x66, 0x0f, 0x60, 0xc2, // punpcklbw xmm0, xmm2
            0x66, 0x0f, 0xf9, 0xc8, // psubw xmm1, xmm0
            0x66, 0x0f, 0xd5, 0xcb, // pmullw xmm1, xmm3
            0x66, 0x0f, 0x71, 0xe1, 0x07, // psraw xmm1, 7
            0x66, 0x0f, 0xfd, 0xc8, // paddw xmm1, xmm0
            0x66, 0x0f, 0x67, 0xca, // packuswb xmm1, xmm2
            0xf2, 0x0f, 0x11, 0x08, // movsd [rax], xmm1
            0x48, 0x83, 0xc0, 0x08, // add rax, 8
            0x83, 0xc1, 0xff, // add ecx, -1
            0x75, 0xca, // jne -54 (to 0)
            0xc3, // ret
        ];

        let pages = 14usize; // 56 KiB (> 1x 32 KiB qword perm chunk + tail pages)
        let buf_len = pages * PAGE_SIZE;
        let setup_mem = || {
            let mut mem = GuestAddressSpace::new_windowed(128);
            map_rx(&mut mem, COPY16_CODE, &copy16);
            map_rx(&mut mem, COPY1_CODE, &copy1);
            map_rx(&mut mem, BLEND8_CODE, &blend8);
            mem.map_zeroed(SRC_BASE, buf_len as u64, RW).unwrap();
            mem.map_zeroed(DST_BASE, buf_len as u64, RW).unwrap();
            mem.map_zeroed(OVERLAP_BASE, buf_len as u64, RW).unwrap();
            let src_bytes: Vec<u8> = (0..buf_len)
                .map(|i| ((i * 73 + 19) ^ (i >> 5)) as u8)
                .collect();
            let dst_bytes: Vec<u8> = (0..buf_len)
                .map(|i| ((i * 37 + 101) ^ (i >> 3)) as u8)
                .collect();
            mem.write(SRC_BASE, &src_bytes).unwrap();
            mem.write(DST_BASE, &dst_bytes).unwrap();
            mem.write(OVERLAP_BASE, &src_bytes).unwrap();
            mem
        };

        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(true)
            .with_tier2_threshold(0);

        // 1. Multi-page disjoint 16-byte copy (56 KiB - 16 B = 3583 iters) vs interpreter.
        {
            let mut mem_j = setup_mem();
            let mut mem_i = setup_mem();
            let count = (buf_len / 16 - 1) as u64;
            let mut st_j = ScalarState::new(COPY16_CODE);
            st_j.regs[1] = DST_BASE;
            st_j.regs[2] = count;
            st_j.regs[8] = SRC_BASE.wrapping_sub(DST_BASE);
            let mut st_i = st_j.clone();
            while st_i.rip != COPY16_CODE + 20 {
                st_i.step(&mut mem_i).unwrap();
            }
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, 1_000_000, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
            assert_eq!(st_j.regs, st_i.regs);
            assert_eq!(st_j.xmm[0], st_i.xmm[0]);
            let mut got = vec![0u8; buf_len];
            let mut want = vec![0u8; buf_len];
            mem_j.read(DST_BASE, &mut got).unwrap();
            mem_i.read(DST_BASE, &mut want).unwrap();
            assert_eq!(got, want);
        }

        // 2. 1-byte copy: disjoint, backward overlap (dst < src), and forward LZ77 overlap (dst > src).
        for (src, dst, count) in [
            (SRC_BASE + 3, DST_BASE + 5, 50_000u64),
            (OVERLAP_BASE + 5, OVERLAP_BASE + 1, 20_000u64),
            (OVERLAP_BASE + 1, OVERLAP_BASE + 8, 20_000u64),
        ] {
            let mut mem_j = setup_mem();
            let mut mem_i = setup_mem();
            let mut st_j = ScalarState::new(COPY1_CODE);
            st_j.regs[8] = src;
            st_j.regs[10] = dst;
            st_j.regs[1] = count;
            let mut st_i = st_j.clone();
            while st_i.rip != COPY1_CODE + 19 {
                st_i.step(&mut mem_i).unwrap();
            }
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, 2_000_000, 0, 0, 0, None)
                .unwrap();
            assert!(matches!(out, Amd64SliceOutcome::RootReturn { .. }));
            assert_eq!(st_j.regs, st_i.regs);
            let mut got = vec![0u8; count as usize];
            let mut want = vec![0u8; count as usize];
            mem_j.read(dst, &mut got).unwrap();
            mem_i.read(dst, &mut want).unwrap();
            assert_eq!(got, want, "copy1 mismatch src={src:#x} dst={dst:#x}");
        }

        // Exercise a full parallel strip, a budget boundary, overlap, and
        // non-zero widening bytes. Only the first two admit independent work.
        for (offset, pad, limit) in [(0, 0, 17001), (0, 0, 99), (8, 0, 101), (0, 1, 101)] {
            let len = 36 * PAGE_SIZE;
            let setup = || {
                let mut memory = GuestAddressSpace::new_windowed(128);
                map_rx(&mut memory, BLEND8_CODE, &blend8);
                for base in [SRC_BASE, DST_BASE] {
                    memory.map_zeroed(base, len as u64, RW).unwrap();
                    let bytes: Vec<_> = (0..len)
                        .map(|i| ((i * 37) ^ (i >> 5) ^ (base >> 20) as usize) as u8)
                        .collect();
                    memory.write(base, &bytes).unwrap();
                }
                memory
            };
            let mut memory = setup();
            let mut reference = setup();
            let mut state = ScalarState::new(BLEND8_CODE);
            state.regs[2] = SRC_BASE;
            state.regs[0] = if offset == 0 {
                DST_BASE
            } else {
                SRC_BASE + offset
            };
            state.regs[1] = 17001;
            state.xmm[2] = [pad; 16];
            state.xmm[3] = [77, 0, 255, 255, 128, 0, 1, 128, 0, 0, 64, 0, 200, 2, 37, 16];
            let mut expected = state.clone();
            let budget = limit * 14;
            for _ in 0..budget {
                expected.step(&mut reference).unwrap();
            }
            let before = engine.stats.blend_iterations;
            let result = engine
                .run_slice(&mut state, &mut memory, budget, 0, 0, 0, None)
                .unwrap();
            assert!(
                matches!(result,Amd64SliceOutcome::BudgetExhausted{retired} if retired==budget)
            );
            assert_eq!(
                engine.stats.blend_iterations - before,
                if offset == 0 && pad == 0 {
                    limit - 1
                } else {
                    0
                }
            );
            assert_eq!(state.regs, expected.regs);
            assert_eq!(state.rip, expected.rip);
            assert_eq!(state.xmm, expected.xmm);
            assert_eq!(state.rflags, expected.rflags);
            for base in [SRC_BASE, DST_BASE] {
                let mut got = vec![0; len];
                let mut want = vec![0; len];
                memory.read(base, &mut got).unwrap();
                reference.read(base, &mut want).unwrap();
                assert!(got == want);
            }
        }

        // A synthetic outer loop carries the row bases across inner iterations.
        {
            let mut code = vec![
                0x41, 0xff, 0xcc, // dec r12d
                0x4c, 0x89, 0xc0, // mov rax, r8
                0x4c, 0x89, 0xca, // mov rdx, r9
                0x44, 0x89, 0xe9, // mov ecx, r13d
                0x45, 0x85, 0xed, // test r13d, r13d
                0x74, 0x47, // je exit
            ];
            let entry = BLEND8_CODE + code.len() as u64;
            code.extend_from_slice(&blend8[..blend8.len() - 1]);
            code.extend_from_slice(&[
                0x45, 0x85, 0xf6, // test r14d, r14d
                0x74, 0x01, // je advance
                0xc3, // ret
                0x4d, 0x01, 0xd0, // add r8, r10
                0x4d, 0x01, 0xd9, // add r9, r11
                0x45, 0x85, 0xe4, // test r12d, r12d
                0x75, 0xa8, // jne header
                0xc3, // exit: ret
            ]);
            // Resume inside a row, including its very last iteration.
            // A cursor skew must disqualify that row but not the next one.
            for (stride, skipped, skew, extra, rows, fault) in [
                (640, 0, 0, 1, 2, false),
                (640, 0, 0, 75, 2, false),
                (648, 0, 0, 3, 2, false),
                (1024, 0, 0, 3, 2, false),
                (632, 0, 0, 3, 0, false),
                (640, 0, 0, 1, 0, true),
                (640, 79, 0, 1, 2, false),
                (640, 37, 0, 75, 2, false),
                (1024, 31, 0, 3, 2, false),
                (648, 23, 8, 3, 1, false),
                (640, 17, 0, 1, 0, true),
            ] {
                // In the fault case only the first two rows are mapped.
                let dst = if fault {
                    DST_BASE + PAGE_SIZE as u64 - 1280
                } else {
                    DST_BASE
                };
                // With a wide destination pitch, the final source load
                // ends exactly at the last byte of the readable page.
                let src = if stride == 1024 {
                    SRC_BASE + PAGE_SIZE as u64 - 2 * 640 - extra * 8
                } else {
                    SRC_BASE
                };
                let setup = || {
                    let mut mem = GuestAddressSpace::new_windowed(128);
                    map_rx(&mut mem, BLEND8_CODE, &code);
                    for base in [SRC_BASE, DST_BASE] {
                        mem.map_zeroed(base, PAGE_SIZE as u64, RW).unwrap();
                    }
                    mem.write(SRC_BASE, &[199; PAGE_SIZE]).unwrap();
                    mem
                };
                let mut memory = setup();
                let mut reference = setup();
                let mut state = ScalarState::new(entry);
                for (index, value) in [
                    (0, dst + skipped * 8),
                    (1, 80 - skipped),
                    (2, src + skipped * 8 + skew),
                    (8, dst),
                    (9, src),
                    (10, stride),
                    (11, 640),
                    (12, 2),
                    (13, 80),
                ] {
                    state.regs[index] = value;
                }
                state.xmm[3] = [64, 0].repeat(8).try_into().unwrap();
                let mut expected = state.clone();
                let budget = 2 * (80 * 14 + 12) + extra * 14 - skipped * 14;
                let error = (0..budget).find_map(|_| expected.step(&mut reference).err());
                assert_eq!(error.is_some(), fault);
                let before = engine.stats.batched_rows;
                let outcome = engine
                    .run_slice(&mut state, &mut memory, budget, 0, 0, 0, None)
                    .unwrap();
                if let Some(expected_error) = error {
                    assert!(
                        matches!(outcome, Amd64SliceOutcome::Fault {error,..} if error==expected_error)
                    );
                } else {
                    assert!(
                        matches!(outcome, Amd64SliceOutcome::BudgetExhausted {retired} if retired==budget)
                    );
                }
                assert_eq!(engine.stats.batched_rows - before, rows);
                assert_eq!(state.regs, expected.regs);
                assert_eq!(state.xmm, expected.xmm);
                assert_eq!(state.rflags, expected.rflags);
                assert_eq!(state.rip, expected.rip);
                let mut got = [0; PAGE_SIZE];
                let mut want = [0; PAGE_SIZE];
                memory.read(DST_BASE, &mut got).unwrap();
                reference.read(DST_BASE, &mut want).unwrap();
                assert_eq!(got, want);
            }
        }

        // 3. Multi-page 8-byte SSE2 alpha cross-fade (4x unroll + dead-high packuswb) + mid-range RO fault.
        {
            let mut mem_j = setup_mem();
            let mut mem_i = setup_mem();
            // Protect page 11 of DST as read-only so multi-page scan must stop at page 11 and fault identically.
            let ro_page = DST_BASE + 11 * PAGE_SIZE as u64;
            let ro = Permissions {
                read: true,
                write: false,
                execute: false,
            };
            mem_j.protect(ro_page, PAGE_SIZE as u64, ro).unwrap();
            mem_i.protect(ro_page, PAGE_SIZE as u64, ro).unwrap();

            let mut st_j = ScalarState::new(BLEND8_CODE);
            st_j.regs[2] = SRC_BASE + 8;
            st_j.regs[0] = DST_BASE + 8;
            st_j.regs[1] = (buf_len / 8 - 1) as u64;
            st_j.xmm[2] = [0u8; 16];
            // Weight = 77 in each u16 lane.
            st_j.xmm[3] = [77, 0, 77, 0, 77, 0, 77, 0, 77, 0, 77, 0, 77, 0, 77, 0];
            let mut st_i = st_j.clone();
            let interp_fault = loop {
                if let Err(e) = st_i.step(&mut mem_i) {
                    break e;
                }
            };
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, 2_000_000, 0, 0, 0, None)
                .unwrap();
            match out {
                Amd64SliceOutcome::Fault { error, .. } => {
                    assert_eq!(error, interp_fault);
                }
                other => panic!("expected fault at RO page, got {other:?}"),
            }
            assert_eq!(st_j.rip, st_i.rip);
            assert_eq!(st_j.regs, st_i.regs);
            assert_eq!(st_j.xmm, st_i.xmm);
            let mut got = vec![0u8; 11 * PAGE_SIZE];
            let mut want = vec![0u8; 11 * PAGE_SIZE];
            mem_j.read(DST_BASE, &mut got).unwrap();
            mem_i.read(DST_BASE, &mut want).unwrap();
            assert_eq!(got, want);
        }
    }
}
