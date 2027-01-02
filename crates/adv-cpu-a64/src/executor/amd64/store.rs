//! Publish complete units at a quiescent owner boundary. Before the next
//! dispatch, code writes retire the units of changed pages and give every
//! direct branch into them its exit to the owner back.
use super::{
    abi::{self, Site},
    compile::{Compiler64, Job},
    fault, flags,
    kernels::Kernel,
    memory::{MAX_MAPPING_RESTORES, Original, RESTORE_GRANULE_SHIFT, Redirects},
    offload::{OffloadPlan, Outcome, Pool},
    plan::{self, Bridge, Relink},
    shadow::{Fiber, Ibt, LoopCounts, Runtime},
    ssa, tier1, tier2,
};
use crate::{
    cache::{ArenaKind, CHUNK, CodeCache, DOMAIN, HOT_COLD_ARENA, relocate_split_code},
    encode as a,
    policy::{
        amd64::{HOT, PAUSE_BURST, TRACE},
        tier1::{Heat, LOOP_LIMIT, MAX_CACHE_LEN, MAX_INSTRUCTIONS},
    },
    translate::front::amd64::{
        FlowControl, Instruction, K, M, call_target, decode_path, orient_branches, paths,
        trace_until, watch_path,
    },
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, LegacyValue, SimdValue, SparseMemory, Tier0},
    fault_recovery,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::ops::Range;

mod links;
mod warm;

use links::{Edges, Patch, link};

/// A guest address and the emission position of its first placement. Together
/// they tell an entry from a later translation at the same address.
type Origin = (u64, usize);

const VENEER_WORDS: usize = 3;
const VENEER_SLOTS: usize = 256;
const VENEER_SLAB_BYTES: usize = VENEER_SLOTS * VENEER_WORDS * 4;
/// Cap on cumulative hot-section bytes compacted into `ArenaKind::Hot` per
/// epoch so steady-state hot working sets pack into at most two 512 KiB
/// sub-arenas (64 × 16 KiB pages, within Apple Silicon L1 iTLB).
const COMPACT_BUDGET: usize = 1 << 20;
/// Minimum free veneer slots reserved in any chunk before allowing cross-domain
/// hot compaction into the current domain's `hot_arena`.
const VENEER_RESERVE: usize = 64;
/// Sample working-set heat every `HEAT_SAMPLE_STRIDE` normal serial exits.
const HEAT_SAMPLE_STRIDE: u32 = 4;
/// Heat samples required before seeding a unit for `hot_arena` compaction.
const COMPACT_HEAT: u8 = 3;
/// Maximum units compacted in one synchronous DFS trace batch (`write_batch` +
/// single `cache.sync`). Kept modest so scene transitions compact smoothly
/// without multi-millisecond synchronous pauses on the emulation thread.
const MAX_COMPACT_BATCH: usize = 12;
/// Maximum DFS call/jump depth when packing a hot seed and its callees.
const MAX_COMPACT_DEPTH: u8 = 6;
/// Maximum direct children enqueued per compacted unit.
const MAX_COMPACT_CHILDREN: usize = 4;
/// Maximum pending seeds buffered in `compact_queue`.
const MAX_COMPACT_QUEUE: usize = 256;
/// Post-fill cold sample threshold before considering a scene-transition epoch
/// rotation.
const ROTATE_COLD_SAMPLES: u16 = 256;
/// Cap on epoch rotations per 128 MiB branch domain.
const MAX_ROTATIONS_PER_DOMAIN: u8 = 6;
/// Sentinel `compact_epoch` for entries excluded from compaction.
const COMPACT_EXCLUDED: u16 = u16::MAX;

#[inline]
const fn next_compact_epoch(epoch: u16) -> u16 {
    let next = epoch.wrapping_add(1);
    if next == 0 || next == COMPACT_EXCLUDED {
        1
    } else {
        next
    }
}

/// One independently reusable range. An older body can still be linked
/// after a checked rebuild, so record every placement, not just the last.
#[derive(Default)]
pub(super) struct Chunk {
    /// Tier 1 entry, exit, memory and ret-miss routines shared only within this chunk.
    stubs: Option<(usize, usize, [usize; 4], usize)>,
    /// Lazy cross-domain veneer slab `(next_pc, end_pc)` reserved once per chunk.
    veneers: Option<(usize, usize)>,
    owners: Vec<Origin>,
    /// Monotonically ascending hot fault sites from split sub-arena placements.
    sites: Vec<Site>,
    /// Contiguous (SSA / unsplit) and rare out-of-order fault sites, kept sorted.
    extra_sites: Vec<Site>,
    // Emitted code names each kernel by address.
    #[allow(clippy::vec_box)]
    kernels: Vec<Box<Kernel>>,
}

impl Chunk {
    pub(super) fn alloc_veneer(&mut self) -> Option<usize> {
        let (next, end) = self.veneers.as_mut()?;
        if *next + VENEER_WORDS * 4 > *end {
            return None;
        }
        let at = *next;
        *next += VENEER_WORDS * 4;
        Some(at)
    }

    pub(super) fn free_veneers(&self) -> usize {
        match self.veneers {
            Some((next, end)) => end.saturating_sub(next) / (VENEER_WORDS * 4),
            None => VENEER_SLOTS,
        }
    }
}

type Runs = Box<[(u64, usize)]>;

enum Promotion {
    MonoSha256,
    None,
    Discover,
    Counting(Box<(Heat, Vec<Instruction>)>),
    Pending(Box<(u64, Runs)>),
    /// Runs in execution order, frozen for checked and bounded rebuilds.
    Stitched(Box<Runs>),
}

struct Region {
    root: usize,
    /// True when `root` starts with its own `abi::enter` prologue (`optimize`).
    /// False for bare Tier-1 bodies entered via their chunk's shared stub.
    has_enter: bool,
    plan: Option<OffloadPlan>,
    ssa: Option<ssa::Installed>,
    bridge: Bridge,
    /// What joins this region to its neighbors once the owner need not see
    /// every arrival: its linked entry and its exits.
    links: Option<(usize, Vec<tier1::Link>)>,
}

struct Entry {
    /// The emission position of this entry's first placement. A checked
    /// rebuild keeps it, but a new translation after a code write does not.
    born: usize,
    root: usize,
    counter: usize,
    body: usize,
    /// Backedges which wait for the region. One from another entry makes this
    /// entry its dependent, so its source cannot retire first. Boxed because
    /// >99% of entries are not loop heads.
    #[allow(clippy::box_collection)]
    back: Option<Box<Vec<Patch>>>,
    region: Option<Box<Region>>,
    promotion: Promotion,
    /// Index into the kernels of the chunk containing the Tier 1 body.
    kernel: Option<u32>,
    count: u64,
    /// Guest IP of the final instruction (used to preserve loop-discovery
    /// `latch` metadata if this entry is compacted into `ArenaKind::Hot`).
    tail_ip: u64,
    /// Until the owner asks for this entry, its bytes count against prewarming.
    ahead: u32,
    /// Bitmask of guest GPRs (`0..16`, bit 4 = `RSP`) guarded at the entry.
    entry_guarded_regs: u16,
    /// Epoch in which this entry was placed in `ArenaKind::Hot` (`0` = cold,
    /// `COMPACT_EXCLUDED` = excluded from compaction).
    compact_epoch: u16,
    guards: tier1::GuardPolicy,
    /// Saturating working-set heat sample counter for active `hot_arena` compaction.
    hot_hits: u8,
    can_discover: bool,
    sampled: bool,
    /// True once a caller linked a dead-flag-eliding fast branch directly to
    /// this entry; an entry guard failure must rebuild and execute this entry
    /// so its flag-killing prefix runs before returning to the owner.
    fast_flag_entry: bool,
}

impl Entry {
    #[inline]
    pub(super) fn back_slice(&self) -> &[Patch] {
        self.back.as_deref().map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub(super) fn has_back(&self) -> bool {
        self.back.as_deref().is_some_and(|v| !v.is_empty())
    }

    #[inline]
    pub(super) fn push_back(&mut self, patch: Patch) {
        self.back
            .get_or_insert_with(|| Box::new(Vec::new()))
            .push(patch);
    }

    #[inline]
    pub(super) fn take_back(&mut self) -> Vec<Patch> {
        self.back.take().map_or_else(Vec::new, |b| *b)
    }

    #[inline]
    pub(super) fn is_compacted(&self, epoch: u16) -> bool {
        self.compact_epoch == epoch
    }
}

fn code_pages(insns: &[Instruction]) -> impl Iterator<Item = u64> {
    paths(insns).flat_map(|part| {
        let last = part.last().unwrap().next_ip().wrapping_sub(1);
        (part[0].ip() >> 12..=last >> 12).map(|page| page << 12)
    })
}

impl Redirects {
    fn redirect(&mut self, cache: &mut CodeCache, site: Site, addr: u64) {
        let pc = cache.base() + site.offset;
        self.insert_original(pc, || Original {
            rip: site.tlb_rip.unwrap(),
            word: cache.word(pc),
            addr,
            width: site.width,
            write: site.write,
        });
        cache.patch(
            pc,
            a::b(site.resume.wrapping_sub(site.offset) as isize as i32),
        );
    }

    /// Re-check redirected sites on unlocked granules after a mapping/protection
    /// upgrade (e.g. VirtualProtect or clearing PAGE_GUARD on a 16 KiB host
    /// granule) and restore sites whose faulting operand is now directly accessible.
    fn restore_on_mapping_change(
        &mut self,
        cache: &mut CodeCache,
        memory: &SparseMemory,
        unlocked_ranges: Option<&[(u64, u64)]>,
    ) {
        if self.by_granule.is_empty() {
            return;
        }
        let mut restored_pcs: Vec<(usize, Original)> = Vec::new();
        let mut seen_pcs: rustc_hash::FxHashSet<usize> = rustc_hash::FxHashSet::default();
        let mut inspect_bucket = |pcs: &[usize]| {
            for &pc in pcs {
                if !seen_pcs.insert(pc) {
                    continue;
                }
                let Some(&orig) = self.originals.get(&pc) else {
                    continue;
                };
                if self.mapping_restores.get(&orig.rip).copied().unwrap_or(0)
                    >= MAX_MAPPING_RESTORES
                {
                    continue;
                }
                if memory.directly_accessible(orig.addr, orig.width as usize, orig.write) {
                    restored_pcs.push((pc, orig));
                }
            }
        };
        if let Some(ranges) = unlocked_ranges {
            let total_granules: u64 = ranges
                .iter()
                .map(|&(start, last)| {
                    (last >> RESTORE_GRANULE_SHIFT)
                        .saturating_sub(start >> RESTORE_GRANULE_SHIFT)
                        .saturating_add(1)
                })
                .fold(0u64, u64::saturating_add);
            if total_granules <= self.by_granule.len() as u64 {
                for &(start, last) in ranges {
                    let first_g = start >> RESTORE_GRANULE_SHIFT;
                    let last_g = last >> RESTORE_GRANULE_SHIFT;
                    for g in first_g..=last_g {
                        if let Some(pcs) = self.by_granule.get(&g) {
                            inspect_bucket(pcs);
                        }
                    }
                }
            } else {
                for (&g, pcs) in &self.by_granule {
                    let matches = ranges.iter().any(|&(start, last)| {
                        g >= (start >> RESTORE_GRANULE_SHIFT)
                            && g <= (last >> RESTORE_GRANULE_SHIFT)
                    });
                    if matches {
                        inspect_bucket(pcs);
                    }
                }
            }
        } else {
            for pcs in self.by_granule.values() {
                inspect_bucket(pcs);
            }
        }
        if restored_pcs.is_empty() {
            return;
        }
        let _batch = crate::cache::write_batch();
        for (pc, orig) in restored_pcs {
            self.remove_original(pc);
            self.known.remove(&orig.rip);
            self.fault_counts.remove(&orig.rip);
            *self.mapping_restores.entry(orig.rip).or_default() += 1;
            cache.patch(pc, orig.word);
        }
        cache.sync();
    }
}

#[derive(Clone, Copy)]
struct Placement {
    root: usize,
    cold: Option<usize>,
}

fn append(
    cache: &mut CodeCache,
    chunks: &mut Vec<Chunk>,
    redirects: &mut Redirects,
    unit: &mut tier1::Unit,
    split: bool,
    arena: ArenaKind,
) -> Result<Placement, usize> {
    let total_bytes = unit.words.len() * 4;
    let hot_bytes = unit.hot_end * 4;
    let cold_bytes = total_bytes.saturating_sub(hot_bytes);
    let use_split = split
        && hot_bytes > 0
        && (cold_bytes > 0 || arena == ArenaKind::Hot)
        && total_bytes <= HOT_COLD_ARENA;

    let active_chunk = (use_split && cache.split_arena_remaining_for(arena) >= total_bytes)
        .then(|| cache.split_arena_chunk(arena, CHUNK))
        .flatten()
        .filter(|&idx| {
            chunks
                .get(idx)
                .is_some_and(|c| c.veneers.is_some() && (unit.stubs.is_none() || c.stubs.is_some()))
        });

    let (index, stubs, veneers) = if let Some(idx) = active_chunk {
        let c = &chunks[idx];
        (idx, c.stubs, c.veneers)
    } else {
        let cur_index = cache.used() / CHUNK;
        let cur_stubs = chunks.get(cur_index).and_then(|chunk| chunk.stubs);
        let cur_veneers = chunks.get(cur_index).and_then(|chunk| chunk.veneers);
        let stub_words = unit.stubs.as_ref().map(|bind| abi::stubs(bind.guest));
        let stub_bytes = stub_words.as_ref().map_or(0, |(w, _, _, _)| w.len() * 4);
        let cur_extra = if unit.stubs.is_some() && cur_stubs.is_none() {
            stub_bytes
        } else {
            0
        } + if cur_veneers.is_none() {
            VENEER_SLAB_BYTES
        } else {
            0
        };
        let rem_in_chunk = CHUNK - cache.used() % CHUNK;
        let need = if rem_in_chunk >= cur_extra + total_bytes {
            cur_extra + total_bytes
        } else {
            stub_bytes + VENEER_SLAB_BYTES + total_bytes
        };
        if !cache.ensure_in_domain(need, CHUNK) {
            return Err(need);
        }
        let idx = cache.used() / CHUNK;
        let mut stubs = chunks.get(idx).and_then(|chunk| chunk.stubs);
        let mut veneers = chunks.get(idx).and_then(|chunk| chunk.veneers);
        if let Some((words, exit, memory, ret_miss)) = stub_words.filter(|_| stubs.is_none()) {
            let enter = cache.append(&words).expect("reserved Tier 1 stubs");
            stubs = Some((
                enter,
                enter + exit,
                memory.map(|at| enter + at),
                enter + ret_miss,
            ));
        }
        if veneers.is_none() {
            let start = cache
                .append(&[a::NOP; VENEER_SLOTS * VENEER_WORDS])
                .expect("reserved chunk veneer slab");
            veneers = Some((start, start + VENEER_SLAB_BYTES));
        }
        if use_split
            && cache
                .split_arena_chunk(arena, CHUNK)
                .is_some_and(|old| old != idx)
        {
            cache.close_split_arena(arena);
        }
        (idx, stubs, veneers)
    };

    let (placement, hot_off, cold_off) = if use_split {
        let split_pos = cache
            .reserve_split_in_arena(arena, hot_bytes, cold_bytes, CHUNK, HOT_COLD_ARENA)
            .expect("reserved split AMD64 body");
        debug_assert_eq!((split_pos.hot - cache.base()) / CHUNK, index);
        if cold_bytes > 0 {
            debug_assert_eq!((split_pos.cold - cache.base()) / CHUNK, index);
        }
        let cold_delta = if cold_bytes > 0 {
            split_pos.cold as isize - (split_pos.hot + hot_bytes) as isize
        } else {
            0
        };
        if cold_bytes > 0 {
            let data_ranges = unit.cold_data.as_slice();
            let (hot_words, cold_words) = unit.words.split_at_mut(unit.hot_end);
            let relocated = relocate_split_code(hot_words, cold_words, cold_delta, data_ranges);
            assert!(relocated, "AMD64 Tier-1 split relocation exceeded reach");
        }
        if let Some(bind) = &unit.stubs {
            let (_enter, leave, memory, ret_miss) = stubs.expect("chunk stubs initialized");
            let addr_of = |at: usize| {
                if at < hot_bytes {
                    split_pos.hot + at
                } else {
                    split_pos.cold + (at - hot_bytes)
                }
            };
            for &(at, kind) in &bind.memory_calls {
                let target = memory[kind as usize];
                unit.words[at / 4] = a::bl((target as isize - addr_of(at) as isize) as i32);
            }
            if let Some(at) = bind.ret_miss {
                unit.words[at / 4] = a::b((ret_miss as isize - addr_of(at) as isize) as i32);
            }
            unit.words[bind.exit / 4] = a::b((leave as isize - addr_of(bind.exit) as isize) as i32);
        }
        cache.write_split(
            split_pos,
            &unit.words[..unit.hot_end],
            &unit.words[unit.hot_end..],
        );
        if cold_delta != 0 {
            for l in &mut unit.links {
                if l.offset >= hot_bytes {
                    l.offset = (l.offset as isize + cold_delta) as usize;
                }
                if l.cold >= hot_bytes {
                    l.cold = (l.cold as isize + cold_delta) as usize;
                }
            }
        }
        (
            Placement {
                root: split_pos.hot,
                cold: (cold_bytes > 0).then_some(split_pos.cold),
            },
            split_pos.hot - cache.base(),
            split_pos.cold - cache.base(),
        )
    } else {
        if let Some(bind) = &unit.stubs {
            let (_enter, leave, memory, ret_miss) = stubs.expect("chunk stubs initialized");
            let root = cache.next();
            for &(at, kind) in &bind.memory_calls {
                let target = memory[kind as usize];
                unit.words[at / 4] = a::bl((target as isize - (root + at) as isize) as i32);
            }
            if let Some(at) = bind.ret_miss {
                unit.words[at / 4] = a::b((ret_miss as isize - (root + at) as isize) as i32);
            }
            unit.words[bind.exit / 4] = a::b((leave as isize - (root + bind.exit) as isize) as i32);
        }
        let start = cache.used();
        let root = cache.append(&unit.words).expect("reserved AMD64 body");
        (Placement { root, cold: None }, start, start + hot_bytes)
    };

    if index >= chunks.len() {
        chunks.resize_with(index + 1, Chunk::default);
    }
    let chunk = &mut chunks[index];
    chunk.stubs = stubs;
    chunk.veneers = veneers;
    for mut s in unit.sites.iter().copied() {
        let in_cold = s.offset >= hot_bytes;
        s.offset = if in_cold {
            cold_off + (s.offset - hot_bytes)
        } else {
            hot_off + s.offset
        };
        s.resume = if s.resume < hot_bytes {
            hot_off + s.resume
        } else {
            cold_off + (s.resume - hot_bytes)
        };
        if let Some(&(addr, _, _)) = s.tlb_rip.and_then(|rip| redirects.known.get(&rip)) {
            redirects.redirect(cache, s, addr);
        }
        chunk.push_site(s, !use_split || in_cold);
    }
    Ok(placement)
}

impl Chunk {
    fn push_site(&mut self, site: Site, extra: bool) {
        if !extra
            && self
                .sites
                .last()
                .is_none_or(|last| site.offset > last.offset)
        {
            self.sites.push(site);
            return;
        }
        if self
            .extra_sites
            .last()
            .is_none_or(|last| site.offset > last.offset)
        {
            self.extra_sites.push(site);
        } else {
            let at = self
                .extra_sites
                .partition_point(|existing| existing.offset < site.offset);
            self.extra_sites.insert(at, site);
        }
    }
}

pub(super) enum Run {
    Complete,
    Interpret,
    Replay,
}

pub(super) struct Store {
    cache: Option<CodeCache>,
    compiler: Option<Compiler64>,
    pub async_tier2_compilations: u64,
    compacted_bytes: usize,
    compact_epoch: u16,
    compact_domain: usize,
    compact_rotations: u8,
    heat_ticks: u32,
    cold_sample_hits: u16,
    hot_sample_hits: u16,
    compact_stalled_used: Option<usize>,
    compact_queue: VecDeque<u64>,
    pool: Option<Pool>,
    pub offloaded_loop_runs: u64,
    pub offloaded_iterations: u64,
    /// Guest instructions charged, summed from the fuel each slice spent.
    pub charged: u64,
    pub counts: LoopCounts,
    sample_offset: u64,
    pub ssa_recoveries: u64,
    pub features: Option<HostFeatures>,
    cached_features: HostFeatures,
    values: FxHashMap<u64, SimdValue>,
    legacy: FxHashMap<u64, LegacyValue>,
    unavailable: bool,
    identity: (u64, u64),
    mapping_unlock_generation: u64,
    entries: FxHashMap<u64, Entry>,
    chunks: Vec<Chunk>,
    pages: FxHashMap<u64, (u64, Vec<Origin>)>,
    edges: Edges,
    prefixes: FxHashMap<(u64, u64), usize>,
    redirects: Redirects,
    counters: Vec<u64>,
    free_counters: Vec<usize>,
    ibt: Ibt,
    fibers: Vec<Fiber>,
    current: usize,
    warm: warm::Warm,
    pub completed: bool,
    pub paused: bool,
    pause_budget: u32,
    #[cfg(test)]
    pub exact_values: usize,
    #[cfg(test)]
    pub faults: usize,
    #[cfg(test)]
    pub rep_blocks: u64,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            cache: None,
            compiler: None,
            async_tier2_compilations: 0,
            compacted_bytes: 0,
            compact_epoch: 1,
            compact_domain: 0,
            compact_rotations: 0,
            heat_ticks: 0,
            cold_sample_hits: 0,
            hot_sample_hits: 0,
            compact_stalled_used: None,
            compact_queue: VecDeque::new(),
            pool: None,
            offloaded_loop_runs: 0,
            offloaded_iterations: 0,
            charged: 0,
            counts: LoopCounts::default(),
            sample_offset: 0,
            ssa_recoveries: 0,
            features: None,
            cached_features: HostFeatures::get(),
            values: FxHashMap::default(),
            legacy: FxHashMap::default(),
            unavailable: false,
            identity: (0, 0),
            mapping_unlock_generation: 0,
            entries: FxHashMap::default(),
            chunks: Vec::new(),
            pages: FxHashMap::default(),
            edges: Edges::default(),
            prefixes: FxHashMap::default(),
            redirects: Redirects::default(),
            counters: Vec::new(),
            free_counters: Vec::new(),
            ibt: Ibt::default(),
            fibers: Vec::new(),
            current: 0,
            warm: warm::Warm::default(),
            completed: false,
            paused: false,
            pause_budget: 0,
            #[cfg(test)]
            exact_values: 0,
            #[cfg(test)]
            faults: 0,
            #[cfg(test)]
            rep_blocks: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Dispatch {
    entry_pc: usize,
    body: usize,
    counter: usize,
    has_enter: bool,
    ordinary: bool,
    promotable: bool,
    mono_sha256: bool,
}

/// Linked code sees only the runtime prefix. Its loop helper borrows
/// the frozen entry table for this one chain.
#[repr(C)]
struct Chain<'a> {
    runtime: Runtime,
    entries: &'a FxHashMap<u64, Entry>,
}

/// The table is frozen while a serial chain runs. Resolve the current
/// installation, never an address captured before a checked rebuild.
unsafe extern "C" fn cached_loop(
    state: *mut Amd64State,
    chain: *mut Chain<'_>,
    fuel: u64,
    rip: u64,
) -> u64 {
    // SAFETY: Store::serial lends the state and runtime to this invocation.
    // No region or counter can be replaced before the chain returns.
    let (state, chain) = unsafe { (&mut *state, &mut *chain) };
    let run = &mut chain.runtime;
    state.rip = rip;
    let Some(entry) = chain.entries.get(&rip) else {
        return fuel;
    };
    let Some(region) = &entry.region else {
        return fuel;
    };
    let Some(form) = &region.ssa else { return fuel };
    if !matches!(region.bridge, Bridge::Linked(_)) {
        return fuel;
    }
    let memory = unsafe { &*run.memory };
    let Some((charged, iterations)) = form.cached(region.root, memory, state, fuel, run) else {
        return fuel;
    };
    let counts = unsafe { &mut *run.counts };
    counts.ssa_runs += 1;
    counts.ssa_iterations += iterations;
    let hits = unsafe { &mut *run.counters.add(entry.counter) };
    *hits += iterations;
    fuel - charged
}

impl Store {
    #[cfg(test)]
    pub fn depth(&self) -> usize {
        self.fibers[self.current].depth()
    }

    pub fn select(&mut self, bounds: Range<u64>) {
        self.current = self
            .fibers
            .iter()
            .position(|f| f.bounds == bounds)
            .unwrap_or_else(|| {
                self.fibers.push(Fiber::new(bounds));
                self.fibers.len() - 1
            })
    }

    #[inline]
    fn host_features(&self) -> HostFeatures {
        self.features.unwrap_or(self.cached_features)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.pages.clear();
        self.edges.clear();
        self.counters.clear();
        self.free_counters.clear();
        self.values.clear();
        self.legacy.clear();
        self.chunks.clear();
        self.redirects.clear_originals();
        self.compacted_bytes = 0;
        self.compact_epoch = 1;
        self.compact_domain = 0;
        self.compact_rotations = 0;
        self.heat_ticks = 0;
        self.cold_sample_hits = 0;
        self.hot_sample_hits = 0;
        self.compact_stalled_used = None;
        self.compact_queue.clear();
        self.warm.reset();
        self.reset_links();
        if let Some(cache) = &mut self.cache {
            cache.truncate(0);
        }
    }

    /// No generated frame or worker holds the cache here. A larger lease
    /// changes the base. Otherwise only reuse the oldest chunk, in order.
    fn rollover(&mut self, bytes: usize) {
        self.stop_warming();
        self.compact_stalled_used = None;
        let cache = self.cache.as_mut().unwrap();
        if cache.resume_growth(bytes) {
            return;
        }
        if cache.relocate(cache.len() * 2).is_some() {
            self.clear();
            return;
        }
        let index = cache.reclaim_index(self.chunks.len());
        let Range { start, end } = cache.chunk_range(index);
        let base = cache.base();
        self.redirects
            .retain_originals(|pc| !(start..end).contains(&(pc - base)));
        let owners = std::mem::take(&mut self.chunks[index].owners);
        self.retire(owners);
        // Bounded prefixes have no owner in their chunk.
        self.reset_links();
        // Every source with code in this chunk is gone, so no branch left in
        // the tables can patch what comes next.
        self.edges.forget_dead(&self.entries);
        self.pages.retain(|_, (_, users)| {
            users.retain(|&origin| links::live(&self.entries, origin));
            !users.is_empty()
        });
        self.values
            .retain(|ip, _| self.pages.contains_key(&(ip & !4095)));
        self.legacy
            .retain(|ip, _| self.pages.contains_key(&(ip & !4095)));
        self.chunks[index].stubs = None;
        self.chunks[index].veneers = None;
        self.chunks[index].sites.clear();
        self.chunks[index].extra_sites.clear();
        self.chunks[index].kernels.clear();
        self.cache.as_mut().unwrap().select(start, end);
    }

    // Mono emits and patches new code while its native runtime stays hot.
    // A changed page retires its traces and what depends on them. Branches
    // from other traces go back to the owner. The cache owns the retired
    // bytes and their fault sites until their chunk rolls over.
    fn invalidate(&mut self, memory: &SparseMemory) {
        let mut stale = Vec::new();
        if let Some(page) = memory.single_code_change(self.identity.1) {
            if let Some((_, users)) = self.pages.remove(&page) {
                stale = users;
            }
        } else {
            self.pages.retain(|&base, (version, users)| {
                if memory.page_version(base) == Some(*version) {
                    return true;
                }
                stale.append(users);
                false
            });
        }
        self.redirects.reset_state();
        self.retire(stale);
    }

    /// Nothing can reach a retired body afterwards: not a branch, a
    /// prediction, an indirect target or a prefix.
    fn retire(&mut self, mut stale: Vec<Origin>) {
        let mut retired = Vec::new();
        while let Some((rip, born)) = stale.pop() {
            let std::collections::hash_map::Entry::Occupied(placed) = self.entries.entry(rip)
            else {
                continue;
            };
            if placed.get().born != born {
                continue;
            }
            let mut entry = placed.remove();
            self.warm.release(entry.ahead);
            self.free_counters.push(entry.counter);
            self.edges
                .dependents(&self.entries, (rip, entry.born), &mut stale);
            self.ibt.remove(rip);
            retired.push((rip, entry.take_back()));
        }
        if retired.is_empty() {
            return;
        }
        let cache = self.cache.as_mut().unwrap();
        self.edges
            .release(cache, &mut self.chunks, &self.entries, retired);
        cache.sync();
        self.prefixes
            .retain(|(rip, _), _| self.entries.contains_key(rip));
        self.reset_fibers();
    }

    fn reset_fibers(&mut self) {
        for f in &mut self.fibers {
            *f = Fiber::new(f.bounds.clone())
        }
    }

    fn reset_links(&mut self) {
        self.ibt.clear();
        self.prefixes.clear();
        self.redirects.reset_state();
        self.reset_fibers();
    }

    pub fn ready(&self, memory: &SparseMemory, rip: u64) -> bool {
        self.identity == (memory.id(), memory.code_generation()) && self.entries.contains_key(&rip)
    }

    pub fn observe(
        &self,
        memory: &SparseMemory,
        mut counts: FxHashMap<u64, u32>,
    ) -> FxHashMap<u64, u32> {
        if self.identity == (memory.id(), memory.code_generation()) {
            for (&rip, entry) in &self.entries {
                let native = self.counters[entry.counter];
                if native != 0 {
                    let hits = counts.entry(rip).or_default();
                    *hits = hits.saturating_add(u32::try_from(native).unwrap_or(u32::MAX));
                }
            }
        }
        counts
    }

    pub fn optimized(&self, rip: u64) -> bool {
        self.entries.get(&rip).is_some_and(|e| e.region.is_some())
    }

    fn drain(&mut self) {
        let Some(first) = self.compiler.as_mut().and_then(Compiler64::poll) else {
            return;
        };
        let _batch = crate::cache::write_batch();
        let mut dirty = false;
        let mut next = Some(first);
        while let Some(mut result) = next {
            next = self.compiler.as_mut().and_then(Compiler64::poll);
            // A surviving ticket still owns the same watched instructions
            // even if a write changed another page in this address space.
            if result.identity.0 != self.identity.0 {
                continue;
            }
            let Some(entry) = self.entries.get(&result.rip) else {
                continue;
            };
            // A checked rebuild or a rollover can replace the entry even
            // without a guest code write.
            let Promotion::Pending(b) = &entry.promotion else {
                continue;
            };
            if b.0 != result.ticket {
                continue;
            }
            let bridge = (result.ssa.as_ref().is_some_and(|s| s.linkable)
                && entry.has_back()
                && entry.kernel.is_none()
                && result.kernel.is_none()
                && result.plan.is_none())
            .then(|| {
                let offset = result.unit.words.len() * 4;
                result.unit.words.extend(abi::cached_loop(
                    result.rip,
                    cached_loop as *const () as usize,
                ));
                offset
            });
            let placed = if result.ssa.is_some() {
                // Both bodies live in the same chunk, including their recovery sites.
                let private = result.ssa.as_ref().map_or(0, |ssa| ssa.words.len());
                let bytes = (result.unit.words.len() + private) * 4
                    + VENEER_SLAB_BYTES
                    + result
                        .unit
                        .stubs
                        .as_ref()
                        .map_or(0, |s| abi::stubs(s.guest).0.len() * 4);
                while !self.cache.as_mut().unwrap().ensure_in_domain(bytes, CHUNK) {
                    self.rollover(bytes);
                    if !self.entries.contains_key(&result.rip) {
                        break;
                    }
                }
                if !self.entries.contains_key(&result.rip) {
                    continue;
                }
                let cache = self.cache.as_mut().unwrap();
                append(
                    cache,
                    &mut self.chunks,
                    &mut self.redirects,
                    &mut result.unit,
                    false,
                    ArenaKind::Cold,
                )
                .expect("reserved optimized body")
            } else {
                let mut placed = None;
                while placed.is_none() {
                    let cache = self.cache.as_mut().unwrap();
                    match append(
                        cache,
                        &mut self.chunks,
                        &mut self.redirects,
                        &mut result.unit,
                        true,
                        ArenaKind::Hot,
                    ) {
                        Ok(pos) => placed = Some(pos),
                        Err(need) => {
                            self.rollover(need);
                            if !self.entries.contains_key(&result.rip) {
                                break;
                            }
                        }
                    }
                }
                let Some(pos) = placed else {
                    continue;
                };
                pos
            };
            let Some(entry) = self.entries.get_mut(&result.rip) else {
                continue;
            };
            let cache = self.cache.as_mut().unwrap();
            let root = placed.root;
            self.chunks[(root - cache.base()) / CHUNK]
                .owners
                .push((result.rip, entry.born));
            let hot_bytes = result.unit.hot_end * 4;
            dirty = true;
            let ssa = result.ssa.and_then(|ssa| {
                let offset = cache.used();
                let start = cache.append(&ssa.words)?;
                let chunk = &mut self.chunks[offset / CHUNK];
                for site in ssa.sites.iter().map(|site| Site {
                    offset: site.offset + offset,
                    resume: site.resume + offset,
                    ..*site
                }) {
                    chunk.push_site(site, true);
                }
                let count = result.count as u32;
                crate::jit_map::record64(start, &ssa.words, result.rip, count, "a64-ssa");
                Some(ssa.install(start - root))
            });
            if let Some(kernel) = result.kernel {
                let kernels = &mut self.chunks[(entry.root - cache.base()) / CHUNK].kernels;
                entry.kernel = Some(kernels.len() as u32);
                kernels.push(Box::new(kernel));
            }
            let owned = entry.kernel.is_some() || result.plan.is_some() || ssa.is_some();
            if ssa.is_none() {
                entry.compact_epoch = self.compact_epoch;
                entry.hot_hits = 0;
                self.compacted_bytes += hot_bytes;
            }
            if let Some(cold) = placed.cold {
                crate::jit_map::record64(
                    root,
                    &result.unit.words[..result.unit.hot_end],
                    result.rip,
                    result.count as u32,
                    "a64-opt",
                );
                crate::jit_map::record64(
                    cold,
                    &result.unit.words[result.unit.hot_end..],
                    result.rip,
                    0,
                    "a64-opt-cold",
                );
            } else {
                crate::jit_map::record64(
                    root,
                    &result.unit.words,
                    result.rip,
                    result.count as u32,
                    "a64-opt",
                );
            }
            if let Some(runs) = result.runs {
                entry.promotion = Promotion::Stitched(Box::new(runs));
                self.prefixes.retain(|&(head, _), _| head != result.rip);
            } else {
                entry.promotion = Promotion::None;
                self.async_tier2_compilations += 1;
            }
            entry.entry_guarded_regs = result.unit.entry_guarded_regs;
            entry.count = result.count;
            entry.region = Some(Box::new(Region {
                root,
                has_enter: result.unit.stubs.is_none(),
                plan: result.plan,
                ssa,
                bridge: bridge.map_or(Bridge::None, Bridge::Pending),
                links: Some((result.unit.entry, result.unit.links)),
            }));
            if !owned {
                self.join_inner(result.rip, false);
            }
        }
        if dirty && let Some(cache) = self.cache.as_mut() {
            cache.sync();
        }
    }

    /// Repoints an identical Tier-1 entry whose code was compacted into
    /// `ArenaKind::Hot`, preserving `fast_flags` direct callers, loop-discovery
    /// `latch` metadata, and `entry.region`. Caller synchronizes icache.
    fn compact_relink(&mut self, rip: u64, root: usize, start: usize, links: Vec<tier1::Link>) {
        let entry = self.entries.get_mut(&rip).unwrap();
        let cache = self.cache.as_mut().unwrap();
        let body = root + start;
        entry.root = root;
        entry.body = body;
        let origin = (rip, entry.born);
        let latch = entry.tail_ip;
        let stitched = matches!(entry.promotion, Promotion::Stitched(_));
        let discovering = matches!(entry.promotion, Promotion::Discover);
        if !matches!(entry.promotion, Promotion::MonoSha256) {
            self.ibt.update(rip, body);
        }
        let mut list = self.edges.linked.take(rip);
        while let Some(patch) = self.edges.linked.pop(&mut list) {
            if links::live(&self.entries, patch.source) {
                self.edges.enter(cache, &mut self.chunks, rip, patch, body);
            }
        }
        if !discovering {
            let entry = self.entries.get_mut(&rip).unwrap();
            for patch in entry.take_back() {
                self.edges.enter(cache, &mut self.chunks, rip, patch, body);
            }
        }
        for l in &links {
            let mut patch = Patch::new(l, root, origin);
            if !stitched
                && !l.call
                && l.target < rip
                && latch.wrapping_sub(l.target) < 15 * LOOP_LIMIT as u64
            {
                patch.latch = Some(latch);
            }
            self.edges
                .connect(cache, &mut self.chunks, &mut self.entries, patch, l.target);
        }
    }

    /// Runs a region between its neighbors without the owner. The owner
    /// tries a kernel, a split or a private body at every arrival,
    /// so a region with one of these stays apart.
    fn join(&mut self, rip: u64) {
        let _batch = crate::cache::write_batch();
        self.join_inner(rip, true);
    }

    fn join_inner(&mut self, rip: u64, sync: bool) {
        let entry = self.entries.get_mut(&rip).unwrap();
        let region = entry.region.as_mut().unwrap();
        let Some((start, links)) = region.links.take() else {
            return;
        };
        let root = region.root;
        let cache = self.cache.as_mut().unwrap();
        let body = root + start;
        entry.body = body;
        let origin = (rip, entry.born);
        if !matches!(entry.promotion, Promotion::MonoSha256) {
            self.ibt.update(rip, body);
        }
        let mut list = self.edges.linked.take(rip);
        while let Some(mut patch) = self.edges.linked.pop(&mut list) {
            if links::live(&self.entries, patch.source) {
                if patch.fast_flags {
                    let cold = patch.cold;
                    link(cache, &mut self.chunks, &mut patch, cold);
                } else {
                    self.edges.enter(cache, &mut self.chunks, rip, patch, body);
                }
            }
        }
        let entry = self.entries.get_mut(&rip).unwrap();
        for mut patch in entry.take_back() {
            if patch.fast_flags {
                let cold = patch.cold;
                link(cache, &mut self.chunks, &mut patch, cold);
            } else {
                self.edges
                    .enter(cache, &mut self.chunks, rip, patch, entry.body);
            }
        }
        for l in &links {
            let patch = Patch::new(l, root, origin);
            self.edges
                .connect(cache, &mut self.chunks, &mut self.entries, patch, l.target);
        }
        if sync {
            cache.sync();
        }
    }

    /// Whether the region runs between its neighbors without the owner.
    #[cfg(test)]
    pub fn joined(&self, rip: u64) -> bool {
        let region = self.entries[&rip].region.as_ref();
        region.is_some_and(|region| region.links.is_none())
    }

    #[cfg(test)]
    pub fn checked(&self, rip: u64) -> bool {
        let g = self.entries[&rip].guards;
        g.checked || g.rejected_regs != 0
    }

    #[cfg(test)]
    pub fn guard_state(&self, rip: u64) -> (u16, bool, u16) {
        let e = &self.entries[&rip];
        (
            e.guards.rejected_regs,
            e.guards.checked,
            e.entry_guarded_regs,
        )
    }

    #[cfg(test)]
    pub fn linked_form(&self, rip: u64) -> bool {
        matches!(
            self.entries[&rip].region.as_ref().unwrap().bridge,
            Bridge::Linked(_)
        )
    }

    #[cfg(test)]
    pub fn reused_proof(&self, rip: u64) -> bool {
        let region = self.entries[&rip].region.as_ref().unwrap();
        region.ssa.as_ref().unwrap().reused_proof()
    }

    /// The addresses of the region's private body.
    #[cfg(test)]
    pub fn private(&self, rip: u64) -> Option<Range<usize>> {
        let region = self.entries[&rip].region.as_ref()?;
        Some(region.ssa.as_ref()?.span(region.root))
    }

    /// Every address that linked code can branch to.
    #[cfg(test)]
    pub fn bodies(&self) -> Vec<usize> {
        let entries = self.entries.values().map(|entry| entry.body);
        entries.chain(self.ibt.bodies()).collect()
    }

    #[cfg(test)]
    pub fn finish_compilation(&mut self) {
        // The workers run at a low priority, so a busy host can hold them
        // back for seconds. The limit only ends a test that hangs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while self.compiler.as_ref().is_some_and(|c| c.outstanding != 0) {
            self.drain();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[cfg(test)]
    pub(super) fn cache_mut(&mut self) -> Option<&mut CodeCache> {
        self.cache.as_mut()
    }

    /// Select callees, continuations and jumps with one instruction allowance.
    /// Only complete frames are published. Branches not selected here remain
    /// ordinary exits, with their original flags and stack.
    fn extend(
        &self,
        memory: &mut SparseMemory,
        insns: &mut Vec<Instruction>,
        state: Option<&Amd64State>,
        limit: usize,
    ) {
        let hits = |ip| {
            self.entries
                .get(&ip)
                .map_or(0, |e| self.counters[e.counter])
        };
        let start = insns.len();
        let mut complete = start;
        let mut returns = Vec::new();
        while insns.len() < limit {
            let last = insns.last().unwrap();
            let target = match last.mnemonic() {
                M::Call => {
                    let to = if last.is_call_near() {
                        last.near_branch_target()
                    } else {
                        let Some(to) = state.and_then(|s| call_target(memory, s, insns)) else {
                            break;
                        };
                        if hits(to) == 0 {
                            break;
                        }
                        to
                    };
                    if to == last.next_ip()
                        || adv_cpu_core::amd64::check_target(last.next_ip()).is_err()
                    {
                        break;
                    }
                    returns.push(last.next_ip());
                    to
                }
                M::Ret if last.op_count() == 0 => {
                    let Some(to) = returns.pop() else { break };
                    to
                }
                M::Jmp if last.is_jmp_short_or_near() => {
                    let to = last.near_branch_target();
                    if returns.is_empty()
                        && limit < TRACE
                        && (to <= last.ip()
                            || (self.entries.contains_key(&to) || to >> 12 != insns[0].ip() >> 12)
                                && !plan::hot(hits(to)))
                    {
                        break;
                    }
                    to
                }
                _ if last.is_jcc_short_or_near() && last.near_branch_target() > last.next_ip() => {
                    last.near_branch_target()
                }
                _ => break,
            };
            if insns.iter().any(|i| i.ip() == target) {
                break;
            }
            let room = limit - insns.len();
            let mut part = decode_path(memory, target, room + 1, u64::MAX);
            let Some(end) = part.last() else { break };
            let blocked =
                !returns.is_empty() && !matches!(end.mnemonic(), M::Call | M::Ret | M::Jmp);
            if let Some(n) = part.iter().position(|i| {
                i.is_jcc_short_or_near()
                    && i.near_branch_target() > i.next_ip()
                    && (blocked || hits(i.near_branch_target()) > hits(target) / 2)
            }) {
                part.truncate(n + 1);
            }
            if part.len() > room
                || part.iter().any(|i| {
                    i.is_string_instruction()
                        || matches!(i.mnemonic(), M::Popf | M::Popfq | M::Ldmxcsr)
                        || LegacyValue::supports(i)
                        || insns.iter().any(|j| j.ip() == i.ip())
                })
            {
                break;
            }
            insns.extend(part);
            // The outer return can use the last instruction in the allowance.
            if returns.is_empty()
                || returns.len() == 1
                    && insns
                        .last()
                        .is_some_and(|i| i.mnemonic() == M::Ret && i.op_count() == 0)
            {
                complete = insns.len();
            }
        }
        insns.truncate(complete);
        if complete == start {
            return;
        }
        orient_branches(insns);
        for path in paths(&insns[start..]) {
            watch_path(memory, path);
        }
    }

    /// Reconstructs the exact Tier-1 guest instructions currently owned by `rip`.
    fn decode_existing(&self, memory: &mut SparseMemory, rip: u64) -> Option<Vec<Instruction>> {
        let entry = self.entries.get(&rip)?;
        let count = entry.count as usize;
        let mut insns = Vec::with_capacity(count);
        if let Promotion::Stitched(runs) = &entry.promotion
            && !runs.is_empty()
        {
            for &(start, len) in runs.iter() {
                if insns.len() == count {
                    break;
                }
                insns.extend(trace_until(
                    memory,
                    start,
                    len.min(count - insns.len()),
                    u64::MAX,
                ));
            }
            orient_branches(&mut insns);
        } else {
            insns = trace_until(memory, rip, count, u64::MAX);
        }
        if insns.len() != count
            || insns.is_empty()
            || insns
                .iter()
                .any(|i| i.is_string_instruction() || LegacyValue::supports(i))
        {
            return None;
        }
        Some(insns)
    }

    fn sync_compact_domain(&mut self) {
        let Some(cache) = self.cache.as_ref() else {
            return;
        };
        let cur_domain = cache.used().saturating_sub(1) / DOMAIN;
        if cur_domain != self.compact_domain {
            self.compact_domain = cur_domain;
            self.compact_rotations = 0;
            self.compacted_bytes = 0;
            self.compact_epoch = next_compact_epoch(self.compact_epoch);
            self.cold_sample_hits = 0;
            self.hot_sample_hits = 0;
            self.compact_stalled_used = None;
            self.compact_queue.clear();
        }
    }

    /// Returns `true` when `rip` is an eligible Tier-1 entry that has not yet
    /// been compacted in the current epoch and can be placed into the current
    /// domain's `hot_arena` without risking veneer exhaustion.
    fn can_compact_into_hot_arena(&self, rip: u64) -> bool {
        let Some(cache) = self.cache.as_ref() else {
            return false;
        };
        let Some(entry) = self.entries.get(&rip) else {
            return false;
        };
        if entry.compact_epoch == self.compact_epoch
            || entry.compact_epoch == COMPACT_EXCLUDED
            || entry.ahead != 0
            || entry.region.is_some()
            || entry.kernel.is_some()
            || !matches!(entry.promotion, Promotion::None | Promotion::Stitched(_))
        {
            return false;
        }
        let base = cache.base();
        let cur_domain = cache.used().saturating_sub(1) / DOMAIN;
        let entry_off = entry.root - base;
        let (hot_lo, hot_hi) = cache.hot_arena_target_bounds();
        if entry_off / DOMAIN != cur_domain {
            let lo_chunk = hot_lo / CHUNK;
            let hi_chunk = hot_hi.saturating_sub(1) / CHUNK;
            for chunk_idx in lo_chunk..=hi_chunk {
                if let Some(chunk) = self.chunks.get(chunk_idx)
                    && chunk.free_veneers() < VENEER_RESERVE
                {
                    return false;
                }
            }
        }
        // Check every live unveneered caller against the conservative destination
        // interval `[hot_lo, hot_hi]`, including callers in an earlier domain.
        let mut cursor = self.edges.linked.walk(rip);
        while let Some(patch) = self.edges.linked.next(&mut cursor) {
            if !links::live(&self.entries, patch.source) || patch.veneer != 0 {
                continue;
            }
            let caller_off = patch.at - base;
            let max_dist = caller_off.abs_diff(hot_lo).max(caller_off.abs_diff(hot_hi));
            if max_dist < DOMAIN {
                continue;
            }
            let caller_chunk = caller_off / CHUNK;
            if self
                .chunks
                .get(caller_chunk)
                .is_none_or(|c| c.free_veneers() < VENEER_RESERVE)
            {
                return false;
            }
        }
        true
    }

    fn enqueue_compact_seed(&mut self, rip: u64) {
        if self.compact_queue.len() >= MAX_COMPACT_QUEUE {
            return;
        }
        if !self.compact_queue.contains(&rip) {
            self.compact_queue.push_back(rip);
        }
    }

    /// Lightweight working-set heat sampling at `Store::serial` exit boundaries.
    /// Captures hot units even when execution exits frequently on host calls,
    /// syscalls, or indirect dispatch before exhausting a full 64K fuel slice,
    /// and rotates the `hot_arena` epoch on scene transitions.
    fn sample_working_set(
        &mut self,
        memory: &mut SparseMemory,
        entry_rip: u64,
        exit_rip: u64,
        ibt_miss: bool,
    ) {
        if self
            .cache
            .as_ref()
            .is_none_or(|c| c.used() <= 2 * HOT_COLD_ARENA)
        {
            return;
        }
        self.sync_compact_domain();
        let epoch = self.compact_epoch;
        let under_budget = self.compacted_bytes < COMPACT_BUDGET;
        let mut seeds = [0u64; 2];
        let mut seed_len = 0usize;
        let mut observe = |target: u64, weight: u8| {
            let Some(entry) = self.entries.get_mut(&target) else {
                return;
            };
            if entry.compact_epoch == epoch {
                if !under_budget {
                    self.hot_sample_hits = self.hot_sample_hits.saturating_add(1);
                }
                return;
            }
            if entry.compact_epoch == COMPACT_EXCLUDED
                || entry.ahead != 0
                || entry.region.is_some()
                || entry.kernel.is_some()
                || !matches!(entry.promotion, Promotion::None | Promotion::Stitched(_))
            {
                return;
            }
            if !under_budget {
                self.cold_sample_hits = self.cold_sample_hits.saturating_add(1);
            }
            entry.hot_hits = entry.hot_hits.saturating_add(weight);
            if under_budget && entry.hot_hits >= COMPACT_HEAT && seed_len < seeds.len() {
                seeds[seed_len] = target;
                seed_len += 1;
            }
        };
        observe(entry_rip, 1 + u8::from(ibt_miss));
        if exit_rip != entry_rip {
            observe(exit_rip, 1);
        }
        for &seed in &seeds[..seed_len] {
            self.enqueue_compact_seed(seed);
        }
        // Detect a genuine scene transition only from samples observed AFTER
        // the current epoch's 1 MiB hot budget filled: require >2:1 cold-to-hot
        // dominance so minor phase jitter or counter saturation cannot trigger
        // spurious rotations.
        if self.compacted_bytes >= COMPACT_BUDGET {
            if self.cold_sample_hits >= ROTATE_COLD_SAMPLES
                && self.cold_sample_hits > self.hot_sample_hits.saturating_mul(2)
                && self.compact_rotations < MAX_ROTATIONS_PER_DOMAIN
                && self
                    .cache
                    .as_ref()
                    .is_some_and(|c| self.compact_stalled_used != Some(c.used()))
            {
                self.compact_epoch = next_compact_epoch(self.compact_epoch);
                self.compacted_bytes = 0;
                self.compact_rotations += 1;
                self.cold_sample_hits = 0;
                self.hot_sample_hits = 0;
                self.compact_queue.clear();
                if let Some(cache) = self.cache.as_mut() {
                    cache.close_split_arena(ArenaKind::Hot);
                }
                self.enqueue_compact_seed(entry_rip);
                if exit_rip != entry_rip {
                    self.enqueue_compact_seed(exit_rip);
                }
            } else if self.cold_sample_hits.saturating_add(self.hot_sample_hits)
                >= 2 * ROTATE_COLD_SAMPLES
            {
                self.cold_sample_hits >>= 1;
                self.hot_sample_hits >>= 1;
            }
        }
        if !self.compact_queue.is_empty() && self.compacted_bytes < COMPACT_BUDGET {
            self.compact_batch(memory, MAX_COMPACT_BATCH);
        }
    }

    /// Collects up to `MAX_COMPACT_CHILDREN` direct hot successor RIPs of `insns`
    /// prioritized by call -> unconditional jump -> fallthrough -> executed Jcc.
    fn hot_children(&self, rip: u64, insns: &[Instruction]) -> Vec<u64> {
        let mut calls = Vec::new();
        let mut jumps = Vec::new();
        let mut branches = Vec::new();
        let push_unique = |list: &mut Vec<u64>, target: u64| {
            if target != rip && !list.contains(&target) {
                list.push(target);
            }
        };
        for insn in insns {
            if insn.is_call_near() {
                push_unique(&mut calls, insn.near_branch_target());
            } else if insn.is_jmp_short_or_near() {
                push_unique(&mut jumps, insn.near_branch_target());
            } else if insn.is_jcc_short_or_near() {
                let to = insn.near_branch_target();
                if self.entries.get(&to).is_some_and(|e| {
                    e.ahead == 0 && (self.counters[e.counter] > 0 || e.hot_hits > 0)
                }) {
                    push_unique(&mut branches, to);
                }
            }
        }
        if let Some(last) = insns.last()
            && !matches!(last.mnemonic(), M::Jmp | M::Ret)
        {
            push_unique(&mut jumps, last.next_ip());
        }
        let mut out = Vec::with_capacity(MAX_COMPACT_CHILDREN);
        for target in calls.into_iter().chain(jumps).chain(branches) {
            if out.len() >= MAX_COMPACT_CHILDREN {
                break;
            }
            if !out.contains(&target) && self.can_compact_into_hot_arena(target) {
                out.push(target);
            }
        }
        out
    }

    /// Compacts a hot seed and its DFS trace callees immediately in one batch.
    fn compact_from_seed(&mut self, memory: &mut SparseMemory, seed: u64) {
        self.sync_compact_domain();
        if self.compacted_bytes >= COMPACT_BUDGET {
            return;
        }
        self.compact_queue.push_front(seed);
        self.compact_batch(memory, MAX_COMPACT_BATCH);
    }

    /// Compacts up to `max_units` queued hot entries and their direct callees in
    /// DFS trace order into `ArenaKind::Hot`, under a single W^X `write_batch`
    /// and a single `cache.sync()`, with two-phase batch relinking so intra-batch
    /// caller->callee links bind directly inside `hot_arena` with zero veneers.
    fn compact_batch(&mut self, memory: &mut SparseMemory, max_units: usize) {
        if self.compacted_bytes >= COMPACT_BUDGET
            || self.compact_queue.is_empty()
            || self
                .cache
                .as_ref()
                .is_none_or(|c| self.compact_stalled_used == Some(c.used()))
        {
            return;
        }
        self.sync_compact_domain();
        let window = memory.aperture().map(Into::into);
        let features = self.host_features();
        let epoch = self.compact_epoch;
        let mut dfs: Vec<(u64, u8)> = Vec::with_capacity(max_units);
        let mut seen: FxHashSet<u64> = FxHashSet::default();
        let mut placed_batch: Vec<(u64, usize, usize, Vec<tier1::Link>)> =
            Vec::with_capacity(max_units);

        let _batch = crate::cache::write_batch();
        while placed_batch.len() < max_units && self.compacted_bytes < COMPACT_BUDGET {
            let (rip, depth) = if let Some(item) = dfs.pop() {
                item
            } else if let Some(seed) = self.compact_queue.pop_front() {
                (seed, 0)
            } else {
                break;
            };
            if !seen.insert(rip) || !self.can_compact_into_hot_arena(rip) {
                continue;
            }
            let Some(insns) = self.decode_existing(memory, rip) else {
                if let Some(entry) = self.entries.get_mut(&rip) {
                    entry.compact_epoch = COMPACT_EXCLUDED;
                }
                continue;
            };
            let exit_live = flags::exit_liveness(memory, &insns);
            let (counter, guards, count) = {
                let entry = &self.entries[&rip];
                (entry.counter, entry.guards, entry.count)
            };
            let mut unit =
                tier1::compile(&insns, window, features, false, counter, guards, &exit_live);
            let hot_bytes = unit.hot_end * 4;
            if self.compacted_bytes.saturating_add(hot_bytes) > COMPACT_BUDGET {
                if self.compacted_bytes == 0 {
                    if let Some(entry) = self.entries.get_mut(&rip) {
                        entry.compact_epoch = COMPACT_EXCLUDED;
                    }
                    continue;
                }
                self.compacted_bytes = COMPACT_BUDGET;
                self.hot_sample_hits = 0;
                self.cold_sample_hits = 0;
                self.compact_queue.clear();
                break;
            }
            let cache = self.cache.as_mut().unwrap();
            let Ok(placed) = append(
                cache,
                &mut self.chunks,
                &mut self.redirects,
                &mut unit,
                true,
                ArenaKind::Hot,
            ) else {
                // Never trigger cache rollover for opportunistic compaction, and
                // suspend retries until cache capacity or usage changes.
                self.compact_stalled_used = Some(cache.used());
                self.compact_queue.clear();
                break;
            };
            let root = placed.root;
            let body = root + unit.entry;
            let entry = self.entries.get_mut(&rip).unwrap();
            let born = entry.born;
            entry.root = root;
            entry.body = body;
            entry.entry_guarded_regs = unit.entry_guarded_regs;
            entry.compact_epoch = epoch;
            entry.hot_hits = 0;
            self.compacted_bytes += hot_bytes;
            if self.compacted_bytes >= COMPACT_BUDGET {
                self.hot_sample_hits = 0;
                self.cold_sample_hits = 0;
                self.compact_queue.clear();
            }
            let base = self.cache.as_ref().unwrap().base();
            self.chunks[(root - base) / CHUNK].owners.push((rip, born));
            if let Some(cold) = placed.cold {
                crate::jit_map::record64(
                    root,
                    &unit.words[..unit.hot_end],
                    rip,
                    count as u32,
                    "a64-hot",
                );
                crate::jit_map::record64(cold, &unit.words[unit.hot_end..], rip, 0, "a64-hot-cold");
            } else {
                crate::jit_map::record64(root, &unit.words, rip, count as u32, "a64-hot");
            }
            placed_batch.push((rip, root, unit.entry, unit.links));
            if depth < MAX_COMPACT_DEPTH {
                let children = self.hot_children(rip, &insns);
                // Push in reverse so the highest-priority callee is popped and
                // placed immediately adjacent to its caller in `hot_arena`.
                for child in children.into_iter().rev() {
                    if !seen.contains(&child) {
                        dfs.push((child, depth + 1));
                    }
                }
            }
        }
        if placed_batch.is_empty() {
            return;
        }
        for (rip, root, start, links) in placed_batch {
            self.compact_relink(rip, root, start, links);
        }
        if let Some(cache) = self.cache.as_mut() {
            cache.sync();
        }
    }

    /// A chain that runs out of fuel already identifies a busy entry and
    /// supplies its registers. No branch poll or scan of the cache is needed.
    fn grow(&mut self, memory: &mut SparseMemory, state: &Amd64State) {
        let rip = state.rip;
        self.sync_compact_domain();
        let can_compact = self.compacted_bytes < COMPACT_BUDGET
            && self
                .cache
                .as_ref()
                .is_some_and(|c| c.used() > 2 * HOT_COLD_ARENA);
        let compactable = can_compact && self.can_compact_into_hot_arena(rip);
        let Some(entry) = self.entries.get_mut(&rip) else {
            return;
        };
        if (entry.sampled && !compactable)
            || entry.region.is_some()
            || entry.kernel.is_some()
            || !matches!(entry.promotion, Promotion::None | Promotion::Stitched(_))
        {
            return;
        }
        let was_sampled = entry.sampled;
        entry.sampled = true;
        let original = entry.count;
        if was_sampled {
            self.compact_from_seed(memory, rip);
            return;
        }
        let mut path = decode_path(memory, rip, MAX_INSTRUCTIONS, u64::MAX);
        if path.is_empty()
            || path
                .iter()
                .any(|i| i.is_string_instruction() || LegacyValue::supports(i))
        {
            if let Some(entry) = self.entries.get_mut(&rip) {
                entry.compact_epoch = COMPACT_EXCLUDED;
            }
            return;
        }
        self.extend(memory, &mut path, Some(state), MAX_INSTRUCTIONS);
        let same = match &self.entries[&rip].promotion {
            Promotion::Stitched(runs) => paths(&path)
                .map(|part| (part[0].ip(), part.len()))
                .eq(runs.iter().copied()),
            _ => paths(&path).nth(1).is_none() && path.len() as u64 <= original,
        };
        let no_growth = same
            || (path.len() as u64 <= original && !path.iter().any(|i| i.mnemonic() == M::Call));
        if no_growth {
            if compactable {
                self.compact_from_seed(memory, rip);
            }
            return;
        }
        if self.compiler.is_none() {
            self.compiler = Compiler64::new().ok();
        }
        if self
            .compiler
            .as_ref()
            .is_none_or(|c| c.outstanding == crate::policy::amd64::MAX_JOBS)
        {
            if self.compiler.is_some() {
                self.entries.get_mut(&rip).unwrap().sampled = was_sampled;
            }
            return;
        }
        let sweep_targets = if can_compact {
            self.hot_children(rip, &path)
        } else {
            Vec::new()
        };
        for part in paths(&path) {
            watch_path(memory, part);
        }
        let exit_live = flags::exit_liveness(memory, &path);
        let features = self.host_features();
        let entry = self.entries.get_mut(&rip).unwrap();
        let Some(ticket) = self.compiler.as_mut().unwrap().submit(|| Job {
            rip,
            identity: self.identity,
            insns: path.clone(),
            extended: false,
            path: true,
            window: memory.aperture().map(Into::into),
            features,
            counter: entry.counter,
            guards: entry.guards,
            exit_live,
            pointer: state.regs[5].wrapping_sub(state.regs[4]),
        }) else {
            entry.sampled = was_sampled;
            return;
        };
        for base in code_pages(&path) {
            let users = &mut self
                .pages
                .entry(base)
                .or_insert_with(|| (memory.page_version(base).unwrap(), Vec::new()))
                .1;
            let origin = (rip, entry.born);
            if users.last() != Some(&origin) {
                users.push(origin);
            }
        }
        for i in &path {
            if let Some(value) = SimdValue::decode(i) {
                self.values.insert(i.ip(), value);
            }
        }
        let previous = match std::mem::replace(&mut entry.promotion, Promotion::None) {
            Promotion::Stitched(runs) => *runs,
            _ => Box::default(),
        };
        entry.promotion = Promotion::Pending(Box::new((ticket, previous)));
        if !sweep_targets.is_empty() {
            for target in sweep_targets {
                self.enqueue_compact_seed(target);
            }
            self.compact_batch(memory, MAX_COMPACT_BATCH);
        }
    }

    fn stitch(
        &self,
        memory: &mut SparseMemory,
        insns: &mut Vec<Instruction>,
        fuel: u64,
        state: Option<&Amd64State>,
    ) {
        let Some(first) = insns.first() else {
            return;
        };
        if let Some(entry) = self.entries.get(&first.ip()) {
            let runs: Option<&[(u64, usize)]> = match &entry.promotion {
                Promotion::Stitched(runs) => Some(runs),
                Promotion::Pending(b) => Some(&b.1),
                _ => None,
            };
            if let Some(runs) = runs
                && !runs.is_empty()
            {
                let count = entry.count.min(fuel) as usize;
                insns.clear();
                for &(start, len) in runs {
                    if insns.len() == count {
                        break;
                    }
                    insns.extend(trace_until(
                        memory,
                        start,
                        len.min(count - insns.len()),
                        u64::MAX,
                    ));
                }
                orient_branches(insns);
            }
            return;
        }
        let jump = insns.last().unwrap();
        if !(jump.is_call_near()
            || jump.flow_control() == FlowControl::IndirectCall
            || jump.is_jmp_short_or_near())
        {
            return;
        }
        if memory.mono_sha256_entry(insns[0].ip(), jump.next_ip().wrapping_sub(insns[0].ip())) {
            return;
        }
        self.extend(memory, insns, state, TRACE - 1);
    }

    fn place(
        &mut self,
        memory: &mut SparseMemory,
        state: &Amd64State,
        guards: impl Into<tier1::GuardPolicy>,
        fuel: u64,
    ) -> Option<()> {
        let guards = guards.into();
        let rip = state.rip;
        // Only the owner requests a bounded prefix. It can extend beyond
        // the original cold unit once the region has been installed.
        let prefix = fuel != u64::MAX;
        let rebuild = guards.checked || guards.rejected_regs != 0;
        let mut warm = if rebuild || prefix {
            None
        } else {
            self.claim(memory, rip)
        };
        let (mut insns, kernel) = if let Some(ready) = &mut warm {
            (std::mem::take(&mut ready.insns), ready.kernel.take())
        } else if prefix {
            (trace_until(memory, rip, fuel as usize, u64::MAX), None)
        } else if rebuild && let Some(entry) = self.entries.get(&rip).filter(|e| e.region.is_some())
        {
            // A guard failure must rebuild the installed loop, including
            // its latch, so the rebuilt body can earn its own region.
            let insns = trace_until(memory, rip, entry.count as usize, u64::MAX);
            let kernel = Kernel::detect(&insns);
            (insns, kernel)
        } else {
            Kernel::discover(memory, rip)
        };
        if insns.is_empty() {
            return None;
        }
        if warm.is_none() {
            self.stitch(memory, &mut insns, fuel, Some(state));
        }
        if self.cache.is_none() {
            match fault_recovery::install_amd64(fault::redirect)
                .and_then(|()| CodeCache::with_limit(CHUNK, MAX_CACHE_LEN, CHUNK))
            {
                Ok(cache) => self.cache = Some(cache),
                Err(error) => {
                    log::warn!("AMD64 native code cache unavailable, staying on Tier 0: {error}");
                    self.unavailable = true;
                    return None;
                }
            }
        }
        self.sync_compact_domain();
        let reserved = warm.as_ref().map(|ready| ready.counter);
        let existing = self.entries.get(&rip).map(|e| e.counter);
        let keep_hot = !prefix
            && self
                .entries
                .get(&rip)
                .is_some_and(|e| e.is_compacted(self.compact_epoch));
        let counter = reserved.or(existing).unwrap_or_else(|| {
            let free = self.free_counters.last().copied();
            free.unwrap_or(self.counters.len())
        });
        let mut promotion = Promotion::None;
        let effective_guards = if prefix {
            tier1::GuardPolicy::CHECKED
        } else {
            guards
        };
        let features = self.host_features();
        let mut unit = if let Some(ready) = warm {
            ready.unit
        } else {
            let exit_live = if prefix {
                Vec::new()
            } else {
                flags::exit_liveness(memory, &insns)
            };
            tier1::compile(
                &insns,
                memory.aperture().map(Into::into),
                features,
                false,
                counter,
                effective_guards,
                &exit_live,
            )
        };
        let kernel = kernel.map(|mut kernel| {
            kernel.counter = counter;
            let kernel = Box::new(kernel);
            kernel.attach(&mut unit, rip);
            kernel
        });
        let arena = if keep_hot {
            ArenaKind::Hot
        } else {
            ArenaKind::Cold
        };
        let _batch = crate::cache::write_batch();
        let cache = self.cache.as_mut()?;
        let placed = match append(
            cache,
            &mut self.chunks,
            &mut self.redirects,
            &mut unit,
            true,
            arena,
        ) {
            Ok(placed) => placed,
            Err(bytes) => {
                drop(_batch);
                self.free_counters.extend(reserved);
                self.rollover(bytes);
                if prefix && !self.entries.contains_key(&rip) {
                    self.place(memory, state, false, u64::MAX)?;
                }
                return self.place(memory, state, guards, fuel);
            }
        };
        let root = placed.root;
        let body = root + unit.entry;
        let entry_guarded_regs = unit.entry_guarded_regs;
        for i in &insns {
            if let Some(value) = SimdValue::decode(i) {
                self.values.insert(i.ip(), value);
            } else if LegacyValue::supports(i) {
                let value = memory
                    .with_executable_bytes(i.ip(), |bytes| {
                        LegacyValue::decode(i, &bytes[..i.len()])
                    })
                    .ok()??;
                self.legacy.insert(i.ip(), value);
            }
        }
        if prefix {
            self.prefixes.insert((rip, fuel), root);
            cache.sync();
            return Some(());
        }
        let end = insns.last().unwrap();
        let latch = end.ip();
        let last = end.next_ip().wrapping_sub(1);
        let stitched = paths(&insns).nth(1).is_some();
        let can_discover = !stitched
            && !matches!(end.mnemonic(), M::Ret | M::Call)
            && !(end.mnemonic() == M::Jmp && end.op0_kind() != K::NearBranch64);
        if stitched {
            promotion = Promotion::Stitched(Box::new(
                paths(&insns)
                    .map(|part| (part[0].ip(), part.len()))
                    .collect(),
            ));
        }
        let candidate = !stitched && tier2::candidate(&insns);
        if candidate && self.compiler.is_none() {
            self.compiler = Compiler64::new().ok();
        }
        let count = insns.len() as u64;
        if !stitched && memory.mono_sha256_entry(rip, last.wrapping_sub(rip) + 1) {
            promotion = Promotion::MonoSha256;
        }
        let waiting = matches!(promotion, Promotion::MonoSha256);
        if counter == self.counters.len() {
            self.counters.push(0);
        } else if self.free_counters.last() == Some(&counter) {
            self.free_counters.pop();
            self.counters[counter] = 0;
        }
        let mut back = Vec::new();
        let mut born = cache.emitted();
        let mut replacing = false;
        let mut prev_sampled = false;
        let mut prev_compact_epoch = 0u16;
        let mut prev_hot_hits = 0u8;
        if let Some(old) = self.entries.get_mut(&rip) {
            replacing = true;
            born = old.born;
            // Only keep `sampled` when a stitched trace is already installed;
            // if a stitch was merely pending and invalidated by this rebuild,
            // allow the rebuilt entry to grow again.
            prev_sampled = old.sampled && matches!(old.promotion, Promotion::Stitched(_));
            prev_compact_epoch = old.compact_epoch;
            prev_hot_hits = old.hot_hits;
            self.warm.release(old.ahead);
            // External latches still own live patches after a guard rebuild.
            // This head stays a dependent of each of them.
            back = old.take_back();
            back.retain(|patch| patch.latch.is_some());
            if !back.is_empty() && matches!(promotion, Promotion::None) {
                promotion = Promotion::Discover;
            }
        }
        let origin = (rip, born);
        for base in code_pages(&insns) {
            let users = &mut self
                .pages
                .entry(base)
                .or_insert_with(|| (memory.page_version(base).unwrap(), Vec::new()))
                .1;
            if users.last() != Some(&origin) {
                users.push(origin);
            }
        }
        if candidate && self.compiler.is_some() {
            promotion = Promotion::Counting(Box::new((Heat::default(), insns)));
        }
        let chunk = &mut self.chunks[(root - cache.base()) / CHUNK];
        chunk.owners.push(origin);
        let kernel = kernel.map(|kernel| {
            let kernels = &mut chunk.kernels;
            kernels.push(kernel);
            (kernels.len() - 1) as u32
        });
        let back = (!back.is_empty()).then(|| Box::new(back));
        self.entries.insert(
            rip,
            Entry {
                born,
                root,
                counter,
                body,
                back,
                region: None,
                promotion,
                kernel,
                count,
                tail_ip: latch,
                ahead: 0,
                entry_guarded_regs,
                compact_epoch: prev_compact_epoch,
                guards: effective_guards,
                hot_hits: prev_hot_hits,
                can_discover,
                sampled: prev_sampled,
                fast_flag_entry: false,
            },
        );
        if replacing && !waiting {
            // Relink existing live callers to the rebuilt body. A full checked
            // rebuild redirects `fast_flags` shortcuts to their settlement stubs;
            // a partial per-register revocation keeps the same flag-killing
            // prefix and preserves `fast_flag_entry` for any linked shortcut.
            let mut has_fast_flag_caller = false;
            let mut list = self.edges.linked.take(rip);
            while let Some(mut patch) = self.edges.linked.pop(&mut list) {
                if !links::live(&self.entries, patch.source) {
                    continue;
                }
                if patch.fast_flags && (effective_guards.checked || count > TRACE as u64) {
                    let cold = patch.cold;
                    link(cache, &mut self.chunks, &mut patch, cold);
                } else {
                    if patch.fast_flags {
                        has_fast_flag_caller = true;
                    }
                    self.edges.enter(cache, &mut self.chunks, rip, patch, body);
                }
            }
            if has_fast_flag_caller {
                self.entries.get_mut(&rip).unwrap().fast_flag_entry = true;
            }
        }
        if !waiting {
            self.ibt.insert(rip, body);
        }
        if reserved.is_some() {
            self.warm.placed(rip, born);
        }
        self.edges.sweep(&self.entries);
        for l in &unit.links {
            let mut patch = Patch::new(l, root, origin);
            // Leave the cold backedge with the owner until it earns a region.
            if l.target == rip && candidate {
                self.entries.get_mut(&rip).unwrap().push_back(patch);
                continue;
            }
            if !stitched
                && !l.call
                && l.target < rip
                && latch.wrapping_sub(l.target) < 15 * LOOP_LIMIT as u64
            {
                patch.latch = Some(latch);
            }
            self.edges
                .connect(cache, &mut self.chunks, &mut self.entries, patch, l.target);
        }
        if !waiting {
            self.edges
                .arrive(cache, &mut self.chunks, &mut self.entries, rip);
        }
        cache.sync();
        if let Some(cold) = placed.cold {
            crate::jit_map::record64(root, &unit.words[..unit.hot_end], rip, count as u32, "a64");
            crate::jit_map::record64(cold, &unit.words[unit.hot_end..], rip, 0, "a64-cold");
        } else {
            crate::jit_map::record64(root, &unit.words, rip, count as u32, "a64");
        }
        Some(())
    }

    #[cold]
    fn promote(&mut self, memory: &mut SparseMemory, state: &Amd64State) {
        let rip = state.rip;
        let Some(entry) = self.entries.get(&rip) else {
            return;
        };
        if let Promotion::Discover = entry.promotion {
            if !plan::hot(self.counters[entry.counter])
                || self.identity.1 != memory.code_generation()
            {
                return;
            }
            // These edges still return to the owner. Their sources can
            // run entirely inside a chain and need no counters of their own.
            let insns = entry
                .back_slice()
                .iter()
                .filter_map(|patch| patch.latch)
                .find_map(|latch| tier2::recover(memory, rip, latch));
            let entry = self.entries.get_mut(&rip).unwrap();
            if insns.is_some() && self.compiler.is_none() {
                self.compiler = Compiler64::new().ok();
            }
            let Some(insns) = insns.filter(|_| self.compiler.is_some()) else {
                let _batch = crate::cache::write_batch();
                let cache = self.cache.as_mut().unwrap();
                let body = entry.body;
                for patch in entry.take_back() {
                    self.edges.enter(cache, &mut self.chunks, rip, patch, body);
                }
                cache.sync();
                entry.promotion = Promotion::None;
                entry.can_discover = false;
                return;
            };
            // A forward edge can skip bytes that Tier 1 never placed.
            for i in &insns {
                if let Some(value) = SimdValue::decode(i) {
                    self.values.insert(i.ip(), value);
                }
            }
            let last = insns.last().unwrap().next_ip().wrapping_sub(1);
            for page in (rip >> 12) + 1..=(last >> 12) {
                let base = page << 12;
                self.pages
                    .entry(base)
                    .or_insert_with(|| (memory.page_version(base).unwrap(), Vec::new()))
                    .1
                    .push((rip, entry.born));
            }
            entry.promotion = Promotion::Counting(Box::new((Heat(HOT), insns)));
        } else if !matches!(entry.promotion, Promotion::Counting(_)) {
            return;
        }
        let features = self.host_features();
        let entry = self.entries.get_mut(&rip).unwrap();
        if let Promotion::Counting(counting) = &mut entry.promotion
            && counting.0.arrive(HOT)
            && self
                .compiler
                .as_ref()
                .is_some_and(|c| c.outstanding < crate::policy::amd64::MAX_JOBS)
        {
            let insns = &counting.1;
            let exit_live = flags::exit_liveness(memory, insns);
            if let Some(ticket) = self.compiler.as_mut().unwrap().submit(|| Job {
                rip,
                identity: self.identity,
                insns: insns.clone(),
                extended: insns.len() as u64 > entry.count,
                path: false,
                window: memory.aperture().map(Into::into),
                features,
                counter: entry.counter,
                guards: entry.guards,
                exit_live,
                pointer: state.regs[5].wrapping_sub(state.regs[4]),
            }) {
                entry.promotion = Promotion::Pending(Box::new((ticket, Box::default())));
            }
        }
    }

    /// Retire what the guest changed since the last dispatch, and restore
    /// redirected sites whose faulting pages became directly accessible after
    /// a mapping or protection change.
    pub fn sync(&mut self, memory: &SparseMemory) {
        let key = (memory.id(), memory.code_generation());
        if self.identity.0 != key.0 {
            self.clear();
            self.mapping_unlock_generation = memory.mapping_unlock_generation();
        } else {
            if self.identity.1 != key.1 {
                self.invalidate(memory);
            }
            let unlock_gen = memory.mapping_unlock_generation();
            if unlock_gen != self.mapping_unlock_generation {
                let prev = self.mapping_unlock_generation;
                self.mapping_unlock_generation = unlock_gen;
                if !self.redirects.by_granule.is_empty()
                    && let Some(cache) = self.cache.as_mut()
                {
                    let mut ranges = [(0u64, 0u64); SparseMemory::UNLOCK_RING_LEN];
                    let unlocked = memory
                        .unlocked_ranges_since(prev, &mut ranges)
                        .map(|n| &ranges[..n]);
                    self.redirects
                        .restore_on_mapping_change(cache, memory, unlocked);
                }
            }
        }
        self.identity = key;
    }

    pub fn reset_pause_budget(&mut self) {
        self.pause_budget = PAUSE_BURST;
        self.paused = false;
    }

    pub fn run(
        &mut self,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        limit: Option<u64>,
        tier0: &Tier0,
    ) -> Run {
        self.paused = false;
        if self.unavailable {
            return Run::Interpret;
        }
        self.sync(memory);
        self.drain();
        let rip = state.rip;
        let fuel = limit
            .unwrap_or(u64::from(crate::policy::worker::COMPUTATION_SLICE) - self.sample_offset);
        let Some(entry) = self.entries.get_mut(&rip) else {
            // Tier 0 already watches the bytes of known host boundaries.
            if tier0.boundary(rip, memory) {
                return Run::Interpret;
            }
            return self.serial(memory, state, fuel, limit.is_none());
        };
        if entry.ahead != 0 {
            self.warm.release(std::mem::take(&mut entry.ahead));
        }
        if limit.is_none()
            && matches!(entry.promotion, Promotion::MonoSha256)
            && memory
                .mono_sha256_blocks(state)
                .is_some_and(|left| left >= 64)
        {
            // Poll before taking another bounded batch at this entry.
            return Run::Complete;
        }
        let counter = entry.counter;
        // Fast path: 99% of dispatches enter an existing plain Tier-1 unit with
        // sufficient fuel. Avoid a second HashMap lookup in `serial()`.
        if entry.region.is_none()
            && entry.kernel.is_none()
            && fuel >= entry.count
            && !(matches!(entry.promotion, Promotion::Discover)
                && plan::hot(self.counters[counter]))
        {
            let target = Dispatch {
                entry_pc: entry.root,
                body: entry.body,
                counter,
                has_enter: false,
                ordinary: true,
                promotable: matches!(
                    entry.promotion,
                    Promotion::Discover | Promotion::Counting(_)
                ),
                mono_sha256: matches!(entry.promotion, Promotion::MonoSha256),
            };
            return self.serial_run(memory, state, fuel, limit.is_none(), rip, target);
        }
        if let Some(region) = &mut entry.region
            && let Some(plan) = &mut region.plan
            && let count = plan.count
            && let Some(outcome) = plan.run(
                region.root,
                memory,
                state,
                limit.unwrap_or(u64::MAX),
                self.features.unwrap_or(self.cached_features),
                &mut self.pool,
            )
        {
            match outcome {
                Outcome::Complete(n) => {
                    self.offloaded_loop_runs += 1;
                    self.offloaded_iterations += n;
                    self.charged += n * count;
                    self.counters[counter] += n;
                }
                Outcome::Replay(round) => {
                    // A non-AFP value exit is possible only when no input
                    // aliases an output. Finish the entire round before polling
                    // so speculative output cannot be observed by the guest.
                    loop {
                        let fuel = round.fuel(state, rip);
                        if fuel == 0 {
                            break;
                        }
                        assert!(matches!(
                            self.serial(memory, state, fuel, false),
                            Run::Complete
                        ));
                    }
                }
            }
            return Run::Complete;
        }
        if let Some(kernel) = entry.kernel
            && let Some(iterations) = self.chunks
                [(entry.root - self.cache.as_ref().unwrap().base()) / CHUNK]
                .kernels[kernel as usize]
                .run(memory, state, fuel)
        {
            self.counts.kernel_runs += 1;
            self.counts.kernel_iterations += iterations;
            self.counters[counter] += iterations;
            // Compiled code finishes scratch state and flags in this slice.
            let used = iterations * entry.count;
            self.charged += used;
            return self.serial(memory, state, fuel - used, false);
        }
        // Bytes that one lease refused do not go to another one.
        let refused = (entry.region.as_ref())
            .is_some_and(|r| r.plan.as_ref().is_some_and(OffloadPlan::lease_backoff));
        if let Some(region) = &mut entry.region
            && let Some(ssa) = &mut region.ssa
            && !refused
        {
            let recovery = ssa::Recovery {
                base: self.cache.as_ref().unwrap().base(),
                sites: &self.chunks[(region.root - self.cache.as_ref().unwrap().base()) / CHUNK]
                    .extra_sites,
            };
            let attempt = ssa.run(region.root, memory, state, fuel, limit.is_none(), recovery);
            // A caller's partial budget says nothing about the next latch.
            if limit.is_none() && !matches!(region.bridge, Bridge::None) {
                let reusable = matches!(&attempt, ssa::Attempt::Ran(slice) if ssa.can_link(slice));
                let relink = region.bridge.visit(reusable, || {
                    state.rip != rip && self.ibt.lookup(state.rip) != 0
                });
                if let Some(relink) = relink {
                    let _batch = crate::cache::write_batch();
                    let cache = self.cache.as_mut().unwrap();
                    let region_root = region.root;
                    for patch in entry.back.as_deref_mut().into_iter().flatten() {
                        let to = match relink {
                            Relink::Form(offset) if !patch.fast_flags => region_root + offset,
                            _ => patch.cold,
                        };
                        link(cache, &mut self.chunks, patch, to);
                    }
                    cache.sync();
                }
            }
            match attempt {
                ssa::Attempt::Ran(slice) => {
                    self.counts.ssa_runs += 1;
                    self.counts.ssa_iterations += slice.iterations;
                    self.charged += slice.charged;
                    self.counters[counter] += slice.iterations;
                    #[cfg(test)]
                    {
                        self.faults += slice.faults;
                    }
                    let Some(rest) = slice.rest else {
                        return Run::Complete;
                    };
                    // The ordinary code repeats the failed region, whose
                    // instructions the rest covers.
                    self.ssa_recoveries += 1;
                    return self.serial(memory, state, rest, false);
                }
                ssa::Attempt::Refused => {}
                ssa::Attempt::Retired => {
                    region.ssa = None;
                    if entry.kernel.is_none() && region.plan.is_none() {
                        self.join(rip);
                    }
                }
            }
        }
        self.serial(memory, state, fuel, limit.is_none())
    }

    /// The first placement creates what an entry into native code needs.
    fn ready_to_enter(&mut self) {
        if self.fibers.is_empty() {
            self.select(0..u64::MAX);
        }
        self.ibt.ensure();
    }

    fn serial(
        &mut self,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        sample: bool,
    ) -> Run {
        let rip = state.rip;
        let ready = self.entries.get(&rip);
        let mut entry = if let Some(entry) = ready {
            entry
        } else {
            if self.place(memory, state, false, u64::MAX).is_none() {
                return Run::Interpret;
            }
            self.ready_to_enter();
            &self.entries[&rip]
        };
        // A chain can start below a loop and take a backedge before
        // returning to the owner. The head's counter covers that arrival.
        if matches!(entry.promotion, Promotion::Discover) && plan::hot(self.counters[entry.counter])
        {
            self.promote(memory, state);
            entry = &self.entries[&rip];
        }
        let (entry_pc, has_enter) = if fuel < entry.count {
            let root = if let Some(&root) = self.prefixes.get(&(rip, fuel)) {
                root
            } else {
                self.place(memory, state, true, fuel)
                    .expect("existing executable prefix");
                // Placing a prefix can recycle and rebuild its parent.
                entry = &self.entries[&rip];
                self.prefixes[&(rip, fuel)]
            };
            (root, false)
        } else if let Some(region) = &entry.region {
            (region.root, region.has_enter)
        } else {
            (entry.root, false)
        };
        let target = Dispatch {
            entry_pc,
            body: entry.body,
            counter: entry.counter,
            has_enter,
            ordinary: entry.region.is_none()
                || fuel < entry.count
                || matches!(entry.promotion, Promotion::Stitched(_)),
            promotable: matches!(
                entry.promotion,
                Promotion::Discover | Promotion::Counting(_)
            ),
            mono_sha256: matches!(entry.promotion, Promotion::MonoSha256),
        };
        self.serial_run(memory, state, fuel, sample, rip, target)
    }

    fn serial_run(
        &mut self,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        sample: bool,
        rip: u64,
        target: Dispatch,
    ) -> Run {
        let ibt_miss = !target.mono_sha256 && self.ibt.ensure_present(rip, target.body);
        let features = self.host_features();
        let fiber = &mut self.fibers[self.current];
        let mut runtime = fiber.begin(
            state,
            self.ibt.as_ptr(),
            memory.native_tlb(),
            features,
            self.counters.as_mut_ptr(),
        );
        let base = self.cache.as_ref().unwrap().base();
        let root = if target.has_enter {
            target.entry_pc
        } else {
            runtime.entry_body = target.entry_pc;
            self.chunks[(target.entry_pc - base) / CHUNK]
                .stubs
                .expect("Tier 1 chunk stubs")
                .0
        };
        runtime.counts = &mut self.counts;
        runtime.redirects = &mut self.redirects;
        runtime.pauses = if self.pause_budget == 0 {
            PAUSE_BURST
        } else {
            self.pause_budget
        };
        let mut chain = Chain {
            runtime,
            entries: &self.entries,
        };
        let pointer = std::ptr::from_mut(&mut chain).cast();
        let chunk_sites = |index: usize| {
            self.chunks
                .get(index)
                .map(|c| (c.sites.as_slice(), c.extra_sites.as_slice()))
        };
        let active = fault::Active::new(base, fault::Sites::Linked(&chunk_sites), pointer as usize);
        // SAFETY: a synchronized root with the entry ABI emitted by abi::enter.
        // Store, lease, shadow slots and fault sites are pinned until return.
        let result = active.run(|| unsafe {
            memory.enter_native(
                std::mem::transmute::<
                    usize,
                    unsafe extern "C" fn(
                        *mut Amd64State,
                        *mut std::ffi::c_void,
                        usize,
                        u64,
                        *mut SparseMemory,
                    ) -> u64,
                >(root),
                state,
                pointer,
                fuel,
            )
        });
        let runtime = chain.runtime;
        // Patch all recorded sites once the owner has the cache back.
        if active.has_soft_faults() || !self.redirects.ready.is_empty() {
            let _batch = crate::cache::write_batch();
            let cache = self.cache.as_mut().unwrap();
            let mut patched = false;
            for (pc, rip, word) in self.redirects.ready.drain(..) {
                self.redirects.known.remove(&rip);
                self.redirects.fault_counts.remove(&rip);
                *self.redirects.checked_restores.entry(rip).or_default() += 1;
                cache.patch(pc, word);
                patched = true;
            }
            for (site, guest_addr, hits) in active.soft_faults() {
                // Skip redirecting if the faulting address is already directly
                // accessible again (e.g. transient fault or cleared guard page).
                if memory.directly_accessible(guest_addr, site.width as usize, site.write) {
                    continue;
                }
                let rip = site.tlb_rip.unwrap();
                let count = self.redirects.fault_counts.entry(rip).or_default();
                *count = count.saturating_add(hits);
                if *count < super::memory::FAULT_THRESHOLD {
                    continue;
                }
                self.redirects
                    .known
                    .insert(rip, (guest_addr, site.width, site.write));
                self.redirects.redirect(cache, *site, guest_addr);
                patched = true;
            }
            if patched {
                cache.sync();
            }
        }
        #[cfg(test)]
        {
            self.faults += active.faults.get();
            self.rep_blocks = runtime.rep_blocks;
        }
        #[cfg(test)]
        if result & !abi::COUNTED == abi::SIMD_VALUE {
            self.exact_values += 1;
        }
        runtime.fp.fold(state);
        let remaining = runtime.remaining;
        let guard_entry = runtime.guard_entry;
        let paused = runtime.pauses == 0;
        self.pause_budget = runtime.pauses;
        self.paused = paused;
        self.charged += fuel - remaining;
        fiber.finish(runtime);
        // Observe only the dispatched root. An entry guard can give the
        // whole budget back, in which case the checked retry owns the visit.
        if target.ordinary && remaining < fuel && !plan::hot(self.counters[target.counter]) {
            self.counters[target.counter] += 1;
        }
        if result & 0xff == abi::GUARD_MID {
            let reg = ((result >> 8) & 0xf) as u8;
            if let Some(entry) = self.entries.get(&guard_entry)
                && !entry.guards.checked
            {
                let mut next = entry.guards;
                if next.allows_reg(reg) {
                    next.rejected_regs |= 1u16 << reg;
                } else {
                    next = tier1::GuardPolicy::CHECKED;
                }
                let saved_rip = state.rip;
                state.rip = guard_entry;
                self.place(memory, state, next, u64::MAX)
                    .expect("guarded executable entry");
                state.rip = saved_rip;
            }
            return if remaining > 0 {
                self.serial(memory, state, remaining, sample)
            } else {
                Run::Complete
            };
        }
        if result == abi::GUARD {
            let entry = &self.entries[&state.rip];
            let retry = remaining == fuel || entry.fast_flag_entry && remaining >= entry.count;
            if !entry.guards.checked {
                let mut next = entry.guards;
                if !super::fp::exceptions_masked(state.mxcsr) {
                    next = tier1::GuardPolicy::CHECKED;
                } else if let Some(w) = memory.aperture() {
                    let base = w.guest_base().0;
                    let width = w.width() as u64;
                    let guarded = entry.entry_guarded_regs & !next.rejected_regs;
                    for r in 0..16u8 {
                        if r == 4 || guarded & (1u16 << r) == 0 {
                            continue;
                        }
                        if state.regs[usize::from(r)].wrapping_sub(base) >= width {
                            next.rejected_regs |= 1u16 << r;
                        }
                    }
                    if guarded & (1u16 << 4) != 0 {
                        let rsp = state.regs[4];
                        let rsp_off = rsp.wrapping_sub(base);
                        let bad_rsp = rsp_off < 4096
                            || rsp_off >= width.saturating_sub(4096)
                            || (rsp & 7) != 0
                            || (next.rejected_regs == entry.guards.rejected_regs
                                && (rsp & 15) != 0);
                        if bad_rsp {
                            next.rejected_regs |= 1u16 << 4;
                        }
                    }
                    if next.rejected_regs == entry.guards.rejected_regs {
                        next = tier1::GuardPolicy::CHECKED;
                    }
                } else {
                    next = tier1::GuardPolicy::CHECKED;
                }
                self.place(memory, state, next, u64::MAX)
                    .expect("guarded executable entry");
            }
            return if retry {
                self.serial(memory, state, remaining, sample)
            } else {
                Run::Complete
            };
        }
        if result == 0 {
            if remaining < MAX_INSTRUCTIONS as u64
                && sample
                && !paused
                && self.identity.1 == memory.code_generation()
            {
                // The same budget can stop on the same edge indefinitely.
                // Move the next sample before the last completed unit.
                self.sample_offset =
                    (self.sample_offset + remaining + 1) % (MAX_INSTRUCTIONS as u64 + 1);
                self.grow(memory, state);
            }
            if remaining < fuel && self.identity.1 == memory.code_generation() {
                self.heat_ticks = self.heat_ticks.wrapping_add(1);
                if ibt_miss || (self.heat_ticks & (HEAT_SAMPLE_STRIDE - 1)) == 0 {
                    self.sample_working_set(memory, rip, state.rip, ibt_miss);
                }
            }
            if target.promotable && state.rip == rip {
                self.promote(memory, state);
            }
            return Run::Complete;
        }
        if (result & !abi::COUNTED == abi::LEGACY
            && self.legacy[&state.rip].execute(state, memory).is_ok())
            || (result & !abi::COUNTED == abi::SIMD_VALUE
                && self.values[&state.rip].execute(state, memory).is_ok())
        {
            Run::Complete
        } else {
            // Tier 0 charges the retried instruction itself.
            self.charged -= 1;
            if result & abi::COUNTED != 0 {
                Run::Replay
            } else {
                Run::Interpret
            }
        }
    }
}

#[cfg(test)]
mod entry_tests;

// spec: A64-AMD64-1
#[cfg(test)]
#[test]
fn rollover_retires_old_targets_and_runs_the_new_body() {
    use adv_cpu_core::amd64::Prot;
    let mut memory = SparseMemory::new(1);
    memory.map_zeroed(4096, 4096, Prot::RWX.into()).unwrap();
    memory
        .write(4096, &[0x90, 0xcc, 0x48, 0xff, 0xc0, 0xcc])
        .unwrap();
    let mut state = Amd64State::new(4096);
    let mut store = Store::default();
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    let cache = store.cache.as_mut().unwrap();
    cache.select(CHUNK - 4, CHUNK);
    state.rip = 4098;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!((state.rip, state.regs[0]), (4101, 1));
    assert!(!store.ready(&memory, 4096));
    assert_eq!(store.ibt.lookup(4096), 0);
    assert!(store.ready(&memory, 4098));
}

// spec: A64-AMD64-1, A64-CTL-1, A64-MEM-5
#[cfg(test)]
#[test]
fn rollover_keeps_independent_code_and_its_fault_sites() {
    use adv_cpu_core::amd64::{GuestVa, Prot};

    let mut memory = SparseMemory::with_aperture(16, GuestVa(0), 1 << 20).unwrap();
    memory.map_zeroed(0x1000, 0x5000, Prot::RWX.into()).unwrap();
    memory.map_zeroed(0xc000, 0x4000, Prot::RW.into()).unwrap();
    // A pending jump in the victim, and a jump from another chunk into it.
    for (from, to) in [(0x1000u64, 0x5000u64), (0x2000, 0x1000)] {
        memory.write(from, &[0xe9]).unwrap();
        memory
            .write(from + 1, &(to.wrapping_sub(from + 5) as u32).to_le_bytes())
            .unwrap();
    }
    for rip in [0x3000, 0x4000, 0x5000] {
        memory.write(rip, &[0x48, 0x8b, 0x19, 0xcc]).unwrap(); // mov rbx,[rcx]
    }
    fault_recovery::install_amd64(fault::redirect).unwrap();
    let mut store = Store {
        cache: Some(CodeCache::new(2 * CHUNK).unwrap()),
        ..Store::default()
    };
    let mut state = Amd64State::new(0);
    state.regs[1] = 0xc000;
    let mut run = |store: &mut Store, state: &mut Amd64State, rip| {
        state.rip = rip;
        store.run(&mut memory, state, Some(1), &Tier0::default())
    };
    assert!(matches!(run(&mut store, &mut state, 0x1000), Run::Complete));
    store.cache_mut().unwrap().select(CHUNK, 2 * CHUNK);
    assert!(matches!(run(&mut store, &mut state, 0x2000), Run::Complete));
    assert!(matches!(run(&mut store, &mut state, 0x3000), Run::Complete));
    let kept = store.entries[&0x3000].root;
    store.cache_mut().unwrap().select(2 * CHUNK - 4, 2 * CHUNK);
    assert!(matches!(run(&mut store, &mut state, 0x4000), Run::Complete));
    assert_eq!(store.entries.len(), 3);
    assert!(!store.entries.contains_key(&0x1000));
    assert_eq!(store.entries[&0x3000].root, kept);
    let jump = store.edges.pending.of(0x1000)[0];
    let cache = store.cache.as_ref().unwrap();
    assert_eq!(cache.word(jump.at), a::b((jump.cold - jump.at) as i32));
    assert!(store.edges.pending.of(0x5000).is_empty());
    assert!(matches!(run(&mut store, &mut state, 0x5000), Run::Complete));
    assert_eq!(store.counters.len(), 4);
    // The later placement is at a lower host address. Faults in both
    // chunks must still reach their own recovery.
    let before = store.faults;
    state.regs[1] = 0x9000;
    for rip in [0x3000, 0x4000] {
        assert!(matches!(run(&mut store, &mut state, rip), Run::Replay));
        assert_eq!(state.rip, rip);
    }
    assert_eq!(store.faults - before, 2);
}

// spec: A64-AMD64-1
#[cfg(test)]
#[test]
fn patching_a_cross_page_target_keeps_its_callers() {
    use adv_cpu_core::amd64::Prot;
    let mut memory = SparseMemory::new(5);
    memory.map_zeroed(0x1000, 0x5000, Prot::RWX.into()).unwrap();
    for (from, to) in [(0x1000u64, 0x2000u64), (0x2000, 0x3ffe)] {
        memory.write(from, &[0xe9]).unwrap();
        memory
            .write(from + 1, &((to - from - 5) as u32).to_le_bytes())
            .unwrap();
    }
    memory.write(0x3ffe, &[0xb8, 1, 0, 0, 0, 0xcc]).unwrap();
    memory.write(0x5000, &[0x90, 0xcc]).unwrap();
    let mut store = Store::default();
    let mut state = Amd64State::new(0);
    for rip in [0x5000, 0x3ffe, 0x2000, 0x1000] {
        state.rip = rip;
        assert!(matches!(
            store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
            Run::Complete
        ));
    }
    let others = [0x5000, 0x2000, 0x1000];
    let roots = others.map(|rip| store.entries[&rip].root);
    assert_eq!(state.regs[0], 1);
    memory.write(0x4000, &[2]).unwrap();
    state.rip = 0x5000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert!(!store.entries.contains_key(&0x3ffe));
    assert_eq!(others.map(|rip| store.entries[&rip].root), roots);
    state.rip = 0x1000;
    for _ in 0..3 {
        assert!(matches!(
            store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
            Run::Complete
        ));
    }
    assert_eq!((state.rip, state.regs[0]), (0x4003, 513));
}
