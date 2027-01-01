//! Publish complete units at a quiescent owner boundary. Code writes retire
//! changed pages and every direct path into them before the next dispatch.
use super::{
    abi,
    compile::{Compiler64, Job},
    fault::{self, Site},
    kernels::Kernel,
    offload::{OffloadPlan, Outcome, Pool},
    shadow::{Fiber, SLOTS, Target, slot},
    ssa,
    strip::{Refusal, Strip},
    tier1, tier2,
};
use crate::{
    cache::{CHUNK, CodeCache, DOMAIN},
    encode::{self as a, Reg, Size::X},
    policy::tier1::{LOOP_LIMIT, MAX_CACHE_LEN},
    translate::front::amd64::{FlowControl, Instruction, TRACE, trace_until},
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, LegacyValue, SimdValue, SparseMemory, Tier0},
    fault_recovery,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ops::Range;

mod warm;

/// One independently reusable range. An older body can still be linked
/// after a checked rebuild, so record every placement, not just the last.
#[derive(Default)]
pub(super) struct Chunk {
    /// Tier 1 entry and exit addresses shared only within this chunk.
    stubs: Option<(usize, usize)>,
    owners: Vec<(u64, usize)>,
    pub(super) sites: Vec<Site>,
    // Emitted code names each kernel by address.
    #[allow(clippy::vec_box)]
    kernels: Vec<Box<Kernel>>,
}

enum Promotion {
    MonoSha256,
    None,
    Discover,
    Counting { hits: u8, insns: Vec<Instruction> },
    Pending(u64),
    AwaitCall { leaf: u64, continuation: u64 },
}

struct Region {
    root: usize,
    strip: Option<Strip>,
    plan: Option<OffloadPlan>,
    ssa: Option<ssa::Installed>,
    bridge: Bridge,
    /// What joins this region to its neighbors once the owner need not see
    /// every arrival: its linked entry and its exits.
    links: Option<(usize, Vec<tier1::Link>)>,
}

enum Bridge {
    None,
    Pending(usize),
    Linked(usize),
    /// After withdrawal, require a stable run before patching a second time.
    Probing {
        offset: usize,
        hits: u8,
    },
}

pub(super) struct Entry {
    /// The emission position of this entry's first placement. A checked
    /// rebuild keeps it, but a new translation after a code write does not.
    born: usize,
    root: usize,
    counter: usize,
    body: usize,
    /// Backedges which wait for the region.
    back: Vec<Patch>,
    region: Option<Box<Region>>,
    promotion: Promotion,
    /// Index into the kernels of the chunk containing the Tier 1 body.
    kernel: Option<usize>,
    count: u64,
    checked: bool,
}
#[derive(Clone, Copy)]
struct Patch {
    at: usize,
    cold: usize,
    veneer: usize,
    call: bool,
    /// Tier-1 source entry and branch RIP for a possible multi-block loop.
    backedge: Option<(u64, u64, usize)>,
}

impl tier1::Link {
    fn patch(&self, root: usize) -> Patch {
        Patch {
            at: root + self.offset,
            cold: root + self.cold,
            veneer: root + self.veneer,
            call: self.call,
            backedge: None,
        }
    }
}

fn redirect_soft(cache: &mut CodeCache, site: Site) {
    cache.patch(
        cache.base() + site.offset,
        a::b((site.resume - site.offset) as i32),
    );
}

fn append(
    cache: &mut CodeCache,
    chunks: &mut Vec<Chunk>,
    soft: &FxHashSet<u64>,
    unit: &mut tier1::Unit,
) -> Result<usize, usize> {
    let bytes = unit.words.len() * 4;
    if !cache.ensure_in_domain(bytes, CHUNK) {
        return Err(bytes);
    }
    let mut index = cache.used() / CHUNK;
    let mut stubs = chunks.get(index).and_then(|chunk| chunk.stubs);
    if let Some(bind) = &unit.stubs {
        let (enter, leave) = if let Some(pair) = stubs {
            pair
        } else {
            // A promoted region can precede the first Tier 1 root. Reserve
            // both pieces together even if that moves us to the next chunk.
            let (words, exit) = abi::stubs(bind.guest);
            let total = bytes + words.len() * 4;
            if !cache.ensure_in_domain(total, CHUNK) {
                return Err(total);
            }
            index = cache.used() / CHUNK;
            let enter = cache.append(&words).expect("reserved Tier 1 stubs");
            stubs = Some((enter, enter + exit));
            (enter, enter + exit)
        };
        let root = cache.next();
        let call = unit.entry - 4;
        unit.words[call / 4] = a::bl((enter as isize - (root + call) as isize) as i32);
        unit.words[bind.exit / 4] = a::b((leave as isize - (root + bind.exit) as isize) as i32);
    }
    let start = cache.used();
    let root = cache.append(&unit.words).expect("reserved AMD64 body");
    if index >= chunks.len() {
        chunks.resize_with(index + 1, Chunk::default);
    }
    let chunk = &mut chunks[index];
    chunk.stubs = stubs;
    chunk.sites.extend(unit.sites.iter().copied().map(|mut s| {
        s.offset += start;
        s.resume += start;
        if s.tlb_rip.is_some_and(|rip| soft.contains(&rip)) {
            redirect_soft(cache, s);
        }
        s
    }));
    Ok(root)
}

fn link(cache: &mut CodeCache, patch: Patch, target: usize) {
    let domain = |pc: usize| (pc - cache.base()) / DOMAIN;
    let destination = if domain(patch.at) == domain(target) {
        target
    } else {
        let pages = ((target >> 12) as isize - (patch.veneer >> 12) as isize) as u32 & 0x1f_ffff;
        let ip = Reg::new(6);
        cache.emit_at(
            patch.veneer - cache.base(),
            &[
                0x9000_0006 | (pages & 3) << 29 | (pages >> 2) << 5,
                a::add_imm(X, ip, ip, (target & 4095) as u32, false),
                a::br(ip),
            ],
        );
        patch.veneer
    };
    let branch = if patch.call { a::bl } else { a::b };
    cache.patch(
        patch.at,
        branch((destination as isize - patch.at as isize) as i32),
    );
}

impl Entry {
    fn arrive(
        &mut self,
        cache: &mut CodeCache,
        callers: &mut FxHashMap<u64, Vec<u64>>,
        rip: u64,
        patch: Patch,
    ) {
        if let Some((source, _, _)) = patch.backedge
            && self.count == TRACE as u64
            && self.region.is_none()
            && !matches!(
                self.promotion,
                Promotion::AwaitCall { .. } | Promotion::MonoSha256
            )
        {
            // The head retains a patch into the source until installation.
            // Retiring that source must retire the head as well.
            callers.entry(source).or_default().push(rip);
            self.back.push(patch);
            if matches!(self.promotion, Promotion::None) {
                self.promotion = Promotion::Discover;
            }
        } else {
            link(cache, patch, self.body);
        }
    }
}

/// Link an exit now, or as soon as its target is placed.
fn connect(
    cache: &mut CodeCache,
    entries: &mut FxHashMap<u64, Entry>,
    callers: &mut FxHashMap<u64, Vec<u64>>,
    incoming: &mut FxHashMap<u64, Vec<Patch>>,
    patch: Patch,
    target: u64,
) {
    // Keep the backedge with the owner until the call has its
    // counters. The retry links both old and new arrivals.
    match entries.get_mut(&target) {
        Some(Entry {
            promotion: Promotion::MonoSha256,
            ..
        }) => {}
        None
        | Some(Entry {
            promotion: Promotion::AwaitCall { .. },
            ..
        }) => incoming.entry(target).or_default().push(patch),
        Some(entry) => entry.arrive(cache, callers, target, patch),
    }
}

pub(super) enum Run {
    Complete,
    Interpret,
    Replay,
}

/// Linked calls update these only when a loop runs. Ordinary dispatch
/// lends one pointer instead of clearing and folding counters per slice.
#[derive(Default)]
pub(super) struct LoopCounts {
    pub kernel_runs: u64,
    pub kernel_iterations: u64,
    pub ssa_runs: u64,
    pub ssa_iterations: u64,
}

#[derive(Default)]
pub(super) struct Store {
    cache: Option<CodeCache>,
    compiler: Option<Compiler64>,
    pub async_tier2_compilations: u64,
    pool: Option<Pool>,
    pub offloaded_loop_runs: u64,
    pub offloaded_iterations: u64,
    /// Guest instructions charged, summed from the fuel each slice spent.
    pub charged: u64,
    pub counts: LoopCounts,
    pub ssa_recoveries: u64,
    pub features: Option<HostFeatures>,
    values: FxHashMap<u64, SimdValue>,
    legacy: FxHashMap<u64, LegacyValue>,
    unavailable: bool,
    identity: (u64, u64),
    entries: FxHashMap<u64, Entry>,
    chunks: Vec<Chunk>,
    pages: FxHashMap<u64, (u64, Vec<u64>)>,
    callers: FxHashMap<u64, Vec<u64>>,
    prefixes: FxHashMap<(u64, u64), usize>,
    incoming: FxHashMap<u64, Vec<Patch>>,
    soft: FxHashSet<u64>,
    counters: Vec<u64>,
    free_counters: Vec<usize>,
    ibt: Vec<Target>,
    fibers: Vec<Fiber>,
    current: usize,
    warm: warm::Warm,
    pub completed: bool,
    #[cfg(test)]
    pub exact_values: usize,
    #[cfg(test)]
    pub faults: usize,
    #[cfg(test)]
    pub rep_blocks: u64,
}

/// The table is frozen while a serial chain runs. Resolve the current
/// installation, never an address captured before a checked rebuild.
unsafe extern "C" fn cached_loop(
    state: *mut Amd64State,
    runtime: *mut super::shadow::Runtime,
    fuel: u64,
    rip: u64,
) -> u64 {
    // SAFETY: Store::serial lends the state and runtime to this invocation.
    // No region or counter can be replaced before the chain returns.
    let (state, run) = unsafe { (&mut *state, &mut *runtime) };
    state.rip = rip;
    let entries = unsafe { &*run.entries };
    let Some(entry) = entries.get(&rip) else {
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

    fn clear(&mut self) {
        self.entries.clear();
        self.pages.clear();
        self.callers.clear();
        self.counters.clear();
        self.free_counters.clear();
        self.values.clear();
        self.legacy.clear();
        self.incoming.clear();
        self.chunks.clear();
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
        let range = cache.base() + start..cache.base() + end;
        self.incoming.retain(|_, pending| {
            pending.retain(|patch| !range.contains(&patch.at));
            !pending.is_empty()
        });
        let owners = std::mem::take(&mut self.chunks[index].owners);
        let stale = owners
            .into_iter()
            .filter_map(|(rip, born)| (self.entries.get(&rip)?.born == born).then_some(rip))
            .collect();
        self.retire(stale);
        self.pages.retain(|_, (_, users)| {
            users.retain(|rip| self.entries.contains_key(rip));
            !users.is_empty()
        });
        self.callers.retain(|_, users| {
            users.retain(|rip| self.entries.contains_key(rip));
            !users.is_empty()
        });
        self.values
            .retain(|ip, _| self.pages.contains_key(&(ip & !4095)));
        self.legacy
            .retain(|ip, _| self.pages.contains_key(&(ip & !4095)));
        self.chunks[index].stubs = None;
        self.chunks[index].sites.clear();
        self.chunks[index].kernels.clear();
        self.cache.as_mut().unwrap().select(start, end);
    }

    // Mono emits and patches new code while its native runtime stays hot.
    // A changed page retires its traces, then all traces which could reach
    // them without returning to the dispatcher. The cache owns the retired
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
        self.retire(stale);
    }

    fn retire(&mut self, mut stale: Vec<u64>) {
        while let Some(rip) = stale.pop() {
            let Some(entry) = self.entries.remove(&rip) else {
                continue;
            };
            self.free_counters.push(entry.counter);
            if let Some(callers) = self.callers.remove(&rip) {
                stale.extend(callers);
            }
        }
        self.reset_links();
    }

    fn reset_links(&mut self) {
        self.ibt.fill(Target::default());
        self.prefixes.clear();
        self.soft.clear();
        for f in &mut self.fibers {
            *f = Fiber::new(f.bounds.clone())
        }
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
        while let Some(mut result) = self.compiler.as_mut().and_then(Compiler64::poll) {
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
            if !matches!(entry.promotion, Promotion::Pending(ticket) if ticket == result.ticket) {
                continue;
            }
            let bridge = (result.ssa.as_ref().is_some_and(|s| s.linkable)
                && !entry.back.is_empty()
                && entry.kernel.is_none()
                && result.kernel.is_none()
                && result.plan.is_none()
                && result.unit.strip.is_none())
            .then(|| {
                let offset = result.unit.words.len() * 4;
                result.unit.words.extend(abi::cached_loop(
                    result.rip,
                    cached_loop as *const () as usize,
                ));
                offset
            });
            // Both bodies live in the same chunk, including their recovery sites.
            let private = result.ssa.as_ref().map_or(0, |ssa| ssa.words.len());
            let bytes = (result.unit.words.len() + private) * 4;
            while !self.cache.as_mut().unwrap().ensure_in_domain(bytes, CHUNK) {
                self.rollover(bytes);
                if !self.entries.contains_key(&result.rip) {
                    break;
                }
            }
            let Some(entry) = self.entries.get_mut(&result.rip) else {
                continue;
            };
            let cache = self.cache.as_mut().unwrap();
            let root = append(cache, &mut self.chunks, &self.soft, &mut result.unit)
                .expect("reserved optimized body");
            self.chunks[(root - cache.base()) / CHUNK]
                .owners
                .push((result.rip, entry.born));
            let ssa = result.ssa.and_then(|ssa| {
                let offset = cache.used();
                let start = cache.append(&ssa.words)?;
                self.chunks[offset / CHUNK]
                    .sites
                    .extend(ssa.sites.iter().map(|site| Site {
                        offset: site.offset + offset,
                        resume: site.resume + offset,
                        ..*site
                    }));
                let count = result.count as u32;
                crate::jit_map::record64(start, &ssa.words, result.rip, count, "a64-ssa");
                Some(ssa.install(start - root))
            });
            if let Some(kernel) = result.kernel {
                let kernels = &mut self.chunks[(entry.root - cache.base()) / CHUNK].kernels;
                entry.kernel = Some(kernels.len());
                kernels.push(Box::new(kernel));
            }
            let owned = entry.kernel.is_some()
                || result.plan.is_some()
                || result.unit.strip.is_some()
                || ssa.is_some();
            crate::jit_map::record64(
                root,
                &result.unit.words,
                result.rip,
                result.count as u32,
                "a64-opt",
            );
            entry.promotion = Promotion::None;
            entry.count = result.count;
            entry.region = Some(Box::new(Region {
                root,
                strip: result.unit.strip,
                plan: result.plan,
                ssa,
                bridge: bridge.map_or(Bridge::None, Bridge::Pending),
                links: Some((result.unit.entry, result.unit.links)),
            }));
            cache.sync();
            if !owned {
                self.join(result.rip);
            }
            self.async_tier2_compilations += 1;
        }
    }

    /// Runs a region between its neighbors without the owner. The owner
    /// tries a kernel, a split, a strip or a private body at every arrival,
    /// so a region with one of these stays apart.
    fn join(&mut self, rip: u64) {
        let entry = self.entries.get_mut(&rip).unwrap();
        let region = entry.region.as_mut().unwrap();
        let Some((start, links)) = region.links.take() else {
            return;
        };
        let root = region.root;
        let cache = self.cache.as_mut().unwrap();
        entry.body = root + start;
        for patch in std::mem::take(&mut entry.back) {
            link(cache, patch, entry.body);
        }
        for l in &links {
            self.callers.entry(l.target).or_default().push(rip);
            connect(
                cache,
                &mut self.entries,
                &mut self.callers,
                &mut self.incoming,
                l.patch(root),
                l.target,
            );
        }
        cache.sync();
    }

    /// Leave the region alone, to compare it with its kernel.
    #[cfg(test)]
    pub fn detach_kernel(&mut self, rip: u64) {
        let entry = self.entries.get_mut(&rip).unwrap();
        assert!(entry.kernel.take().is_some());
    }

    /// Whether the region runs between its neighbors without the owner.
    #[cfg(test)]
    pub fn joined(&self, rip: u64) -> bool {
        let region = self.entries[&rip].region.as_ref();
        region.is_some_and(|region| region.links.is_none())
    }

    #[cfg(test)]
    pub fn linked_form(&self, rip: u64) -> bool {
        matches!(
            self.entries[&rip].region.as_ref().unwrap().bridge,
            Bridge::Linked(_)
        )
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
        let targets = self.ibt.iter().map(|target| target.body);
        entries.chain(targets).collect()
    }

    #[cfg(test)]
    pub fn finish_compilation(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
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

    /// Follow one local jump into a short, unplaced tail. Nothing can leave
    /// before the jump, so the tail can share the head's fuel reservation.
    fn stitch(&self, memory: &mut SparseMemory, insns: &mut Vec<Instruction>, fuel: u64) {
        let Some((jump, body)) = insns.split_last() else {
            return;
        };
        if !jump.is_jmp_short_or_near() || insns.len() as u64 >= fuel {
            return;
        }
        let target = jump.near_branch_target();
        if let Some(entry) = self.entries.get(&insns[0].ip()) {
            // A prefix or checked rebuild follows the original path even
            // if another caller has since placed the tail separately.
            let count = entry.count.min(fuel) as usize;
            if count > insns.len() {
                insns.extend(trace_until(memory, target, count - insns.len(), u64::MAX));
            }
            return;
        }
        const SHORT: usize = 4;
        if insns.len() > SHORT
            || target.saturating_sub(jump.ip()) < jump.len() as u64
            || target >> 12 != insns[0].ip() >> 12
            || self.entries.contains_key(&target)
            || body
                .iter()
                .any(|i| i.flow_control() != FlowControl::Next || super::flags::may_stop(i))
        {
            return;
        }
        // Leave loop heads, indirect call candidates and REP to their own entries.
        let tail = trace_until(memory, target, SHORT + 1, u64::MAX);
        if tail.len() <= SHORT
            && tail.iter().all(|i| match i.flow_control() {
                FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch => {
                    i.near_branch_target() > i.ip()
                }
                FlowControl::IndirectCall => false,
                _ => !i.is_string_instruction(),
            })
        {
            insns.extend(tail);
        }
    }

    fn place(
        &mut self,
        memory: &mut SparseMemory,
        state: &Amd64State,
        checked: bool,
        fuel: u64,
    ) -> Option<()> {
        let rip = state.rip;
        // Only the owner requests a bounded prefix. It can extend beyond
        // the original cold unit once the region has been installed.
        let prefix = fuel != u64::MAX;
        let mut warm = if checked || prefix {
            None
        } else {
            self.claim(memory, rip)
        };
        let (mut insns, kernel) = if let Some(ready) = &mut warm {
            (std::mem::take(&mut ready.insns), ready.kernel.take())
        } else if prefix {
            (trace_until(memory, rip, fuel as usize, u64::MAX), None)
        } else if checked && let Some(entry) = self.entries.get(&rip).filter(|e| e.region.is_some())
        {
            // A guard failure must rebuild the installed loop, including
            // its latch, so the checked body can earn its own region.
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
            self.stitch(memory, &mut insns, fuel);
        }
        if self.cache.is_none() {
            self.cache = fault_recovery::install_amd64(fault::redirect)
                .and_then(|()| CodeCache::with_limit(CHUNK, MAX_CACHE_LEN, CHUNK))
                .ok();
            self.unavailable = self.cache.is_none();
            self.cache.as_ref()?;
        }
        let reserved = warm.as_ref().map(|ready| ready.counter);
        let existing = self.entries.get(&rip).map(|e| e.counter);
        let counter = reserved.or(existing).unwrap_or_else(|| {
            let free = self.free_counters.last().copied();
            free.unwrap_or(self.counters.len())
        });
        let mut promotion = Promotion::None;
        let calls = if !checked && !prefix && insns.len() == 1 {
            super::shadow::CallLoop::discover(memory, state, &insns[0], |leaf, continuation| {
                if let (Some(callee), Some(tail)) =
                    (self.entries.get(&leaf), self.entries.get(&continuation))
                {
                    self.callers.entry(leaf).or_default().push(rip);
                    self.callers.entry(continuation).or_default().push(rip);
                    Some([counter, callee.counter, tail.counter])
                } else {
                    // Only the first placement can defer. A changed target on
                    // the retry settles on an ordinary indirect call.
                    if !self.entries.contains_key(&rip) {
                        promotion = Promotion::AwaitCall { leaf, continuation };
                    }
                    None
                }
            })
        } else {
            None
        };
        let mut unit = if let Some(ready) = warm {
            ready.unit
        } else {
            tier1::compile_site(
                &insns,
                memory.aperture().map(Into::into),
                self.features.unwrap_or_else(HostFeatures::get),
                false,
                counter,
                checked || prefix,
                calls,
            )
        };
        let kernel = kernel.map(|mut kernel| {
            kernel.counter = counter;
            let kernel = Box::new(kernel);
            kernel.attach(&mut unit, rip);
            kernel
        });
        let cache = self.cache.as_mut()?;
        let root = match append(cache, &mut self.chunks, &self.soft, &mut unit) {
            Ok(root) => root,
            Err(bytes) => {
                self.free_counters.extend(reserved);
                self.rollover(bytes);
                if prefix && !self.entries.contains_key(&rip) {
                    self.place(memory, state, false, u64::MAX)?;
                }
                return self.place(memory, state, checked, fuel);
            }
        };
        let body = root + unit.entry;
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
        for page in (rip >> 12)..=(last >> 12) {
            let base = page << 12;
            self.pages
                .entry(base)
                .or_insert_with(|| (memory.page_version(base).unwrap(), Vec::new()))
                .1
                .push(rip);
        }
        let candidate = tier2::candidate(&insns);
        if candidate && self.compiler.is_none() {
            self.compiler = Compiler64::new().ok();
        }
        let count = insns.len() as u64;
        if candidate && self.compiler.is_some() {
            promotion = Promotion::Counting { hits: 0, insns };
        }
        if memory.mono_sha256_entry(rip, last.wrapping_sub(rip) + 1) {
            promotion = Promotion::MonoSha256;
        }
        let waiting = matches!(
            promotion,
            Promotion::AwaitCall { .. } | Promotion::MonoSha256
        );
        if counter == self.counters.len() {
            self.counters.push(0);
        } else if self.free_counters.last() == Some(&counter) {
            self.free_counters.pop();
            self.counters[counter] = 0;
        }
        let mut back = Vec::new();
        let mut born = cache.emitted();
        if let Some(old) = self.entries.get_mut(&rip) {
            born = old.born;
            // External latches still own live patches after a checked rebuild.
            // Their reverse dependencies retire this head with the source.
            back = std::mem::take(&mut old.back);
            back.retain(|patch| patch.backedge.is_some());
            if !back.is_empty() && matches!(promotion, Promotion::None) {
                promotion = Promotion::Discover;
            }
        }
        let chunk = &mut self.chunks[(root - cache.base()) / CHUNK];
        chunk.owners.push((rip, born));
        let kernel = kernel.map(|kernel| {
            let kernels = &mut chunk.kernels;
            kernels.push(kernel);
            kernels.len() - 1
        });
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
                checked,
            },
        );
        if reserved.is_some() {
            self.warm.placed(rip, born);
        }
        for l in &unit.links {
            // Leave the cold backedge with the owner until it earns a region.
            if l.target == rip && candidate {
                let entry = self.entries.get_mut(&rip).unwrap();
                entry.back.push(l.patch(root));
                continue;
            }
            self.callers.entry(l.target).or_default().push(rip);
            let mut patch = l.patch(root);
            if !l.call && l.target < rip && latch.wrapping_sub(l.target) < 15 * LOOP_LIMIT as u64 {
                patch.backedge = Some((rip, latch, born));
            }
            connect(
                cache,
                &mut self.entries,
                &mut self.callers,
                &mut self.incoming,
                patch,
                l.target,
            );
        }
        if !waiting && let Some(mut incoming) = self.incoming.remove(&rip) {
            // A code write may retire the source before the head arrives.
            // Never give the new head a backedge into that old placement.
            incoming.retain(|patch| {
                patch.backedge.is_none_or(|(source, _, born)| {
                    self.entries.get(&source).is_some_and(|e| e.born == born)
                })
            });
            let entry = self.entries.get_mut(&rip).unwrap();
            for patch in incoming {
                entry.arrive(cache, &mut self.callers, rip, patch);
            }
        }
        cache.sync();
        crate::jit_map::record64(root, &unit.words, rip, count as u32, "a64");
        Some(())
    }

    #[cold]
    fn promote(&mut self, memory: &mut SparseMemory, state: &Amd64State) {
        let rip = state.rip;
        let Some(entry) = self.entries.get(&rip) else {
            return;
        };
        if let Promotion::Discover = entry.promotion {
            let hot = u64::from(tier2::HOT);
            if self.counters[entry.counter] < hot || self.identity.1 != memory.code_generation() {
                return;
            }
            // A cold incoming edge must not hide an earlier hot latch.
            let mut latches = entry
                .back
                .iter()
                .filter_map(|patch| {
                    let (source, latch, _) = patch.backedge?;
                    (self.counters[self.entries.get(&source)?.counter] >= hot).then_some(latch)
                })
                .peekable();
            if latches.peek().is_none() {
                return;
            }
            let insns = latches.find_map(|latch| tier2::recover(memory, rip, latch));
            let rejected = insns.is_none();
            let entry = self.entries.get_mut(&rip).unwrap();
            if insns.is_some() && self.compiler.is_none() {
                self.compiler = Compiler64::new().ok();
            }
            let Some(insns) = insns.filter(|_| self.compiler.is_some()) else {
                let cache = self.cache.as_mut().unwrap();
                let body = entry.body;
                let mut back = std::mem::take(&mut entry.back);
                // Only hot edges were tried. A cold one may later reveal
                // a different loop at the same head.
                for patch in back.extract_if(.., |patch| {
                    !rejected
                        || patch.backedge.is_none_or(|(source, _, _)| {
                            self.counters[self.entries[&source].counter] >= hot
                        })
                }) {
                    link(cache, patch, body);
                }
                cache.sync();
                let entry = self.entries.get_mut(&rip).unwrap();
                if back.is_empty() {
                    entry.promotion = Promotion::None;
                } else {
                    entry.back = back;
                }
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
                    .push(rip);
            }
            entry.promotion = Promotion::Counting {
                hits: tier2::HOT,
                insns,
            };
        } else if !matches!(entry.promotion, Promotion::Counting { .. }) {
            return;
        }
        let entry = self.entries.get_mut(&rip).unwrap();
        if let Promotion::Counting { hits, insns } = &mut entry.promotion {
            *hits = (*hits + 1).min(tier2::HOT);
            if *hits == tier2::HOT
                && let Some(ticket) = self.compiler.as_mut().unwrap().submit(|| Job {
                    rip,
                    identity: self.identity,
                    insns: insns.clone(),
                    extended: insns.len() as u64 > entry.count,
                    window: memory.aperture().map(Into::into),
                    features: self.features.unwrap_or_else(HostFeatures::get),
                    counter: entry.counter,
                    checked: entry.checked,
                    pointer: state.regs[5].wrapping_sub(state.regs[4]),
                })
            {
                entry.promotion = Promotion::Pending(ticket);
            }
        }
    }

    /// Retire what the guest changed since the last dispatch.
    pub fn sync(&mut self, memory: &SparseMemory) {
        let key = (memory.id(), memory.code_generation());
        if self.identity.0 != key.0 {
            self.clear();
        } else if self.identity.1 != key.1 {
            self.invalidate(memory);
        }
        self.identity = key;
    }

    pub fn run(
        &mut self,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        limit: Option<u64>,
        tier0: &Tier0,
    ) -> Run {
        if self.unavailable {
            return Run::Interpret;
        }
        self.sync(memory);
        self.drain();
        let rip = state.rip;
        let fuel = limit.unwrap_or(u64::from(crate::policy::worker::COMPUTATION_SLICE));
        let Some(entry) = self.entries.get_mut(&rip) else {
            // Tier 0 already watches the bytes of known host boundaries.
            if tier0.boundary(rip, memory) {
                return Run::Interpret;
            }
            return self.serial(memory, state, fuel);
        };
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
        if let Some(region) = &mut entry.region
            && let Some(plan) = &mut region.plan
            && let count = plan.count
            && let Some(outcome) = plan.run(
                (region.root, region.strip.as_ref().map(|s| s.offset)),
                memory,
                state,
                limit.unwrap_or(u64::MAX),
                self.features.unwrap_or_else(HostFeatures::get),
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
                        assert!(matches!(self.serial(memory, state, fuel), Run::Complete));
                    }
                }
            }
            return Run::Complete;
        }
        if let Some(kernel) = entry.kernel
            && let Some(iterations) = self.chunks
                [(entry.root - self.cache.as_ref().unwrap().base()) / CHUNK]
                .kernels[kernel]
                .run(memory, state, fuel)
        {
            self.counts.kernel_runs += 1;
            self.counts.kernel_iterations += iterations;
            self.counters[counter] += iterations;
            // Compiled code finishes scratch state and flags in this slice.
            let used = iterations * entry.count;
            self.charged += used;
            return self.serial(memory, state, fuel - used);
        }
        // Bytes that one lease refused do not go to another one.
        let mut refused = (entry.region.as_ref())
            .is_some_and(|r| r.plan.as_ref().is_some_and(OffloadPlan::lease_backoff));
        if let Some(region) = &entry.region
            && let Some(strip) = &region.strip
            && !refused
        {
            match strip.run(region.root, memory, state, fuel) {
                Ok(iterations) => {
                    self.charged += iterations * strip.count;
                    self.counters[counter] += iterations;
                    return Run::Complete;
                }
                Err(refusal) => refused = refusal == Refusal::Lease,
            }
        }
        if let Some(region) = &mut entry.region
            && let Some(ssa) = &mut region.ssa
            && !refused
        {
            let recovery = ssa::Recovery {
                base: self.cache.as_ref().unwrap().base(),
                sites: &self.chunks[(region.root - self.cache.as_ref().unwrap().base()) / CHUNK]
                    .sites,
            };
            let attempt = ssa.run(region.root, memory, state, fuel, limit.is_none(), recovery);
            // A caller's partial budget says nothing about the next latch.
            if limit.is_none() && !matches!(region.bridge, Bridge::None) {
                let reusable = matches!(&attempt, ssa::Attempt::Ran(slice) if ssa.can_link(slice));
                match &mut region.bridge {
                    Bridge::Linked(offset) if !reusable => {
                        let cache = self.cache.as_mut().unwrap();
                        for &patch in &entry.back {
                            link(cache, patch, patch.cold);
                        }
                        cache.sync();
                        region.bridge = Bridge::Probing {
                            offset: *offset,
                            hits: 0,
                        };
                    }
                    Bridge::Probing { offset, hits } => {
                        *hits = if reusable { *hits + 1 } else { 0 };
                        if *hits == tier2::HOT {
                            region.bridge = Bridge::Pending(*offset);
                        }
                    }
                    _ => {}
                }
                // Require an exit that can actually continue in native code.
                if reusable && let Bridge::Pending(offset) = region.bridge {
                    let exit = self.ibt[slot(state.rip)];
                    if state.rip != rip && exit.rip == state.rip && exit.body != 0 {
                        let cache = self.cache.as_mut().unwrap();
                        region.bridge = Bridge::Linked(offset);
                        for &patch in &entry.back {
                            link(cache, patch, region.root + offset);
                        }
                        cache.sync();
                    } else {
                        // The exit can be cold or displaced by another RIP.
                        region.bridge = Bridge::Probing { offset, hits: 0 };
                    }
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
                    return self.serial(memory, state, rest);
                }
                ssa::Attempt::Refused => {}
                ssa::Attempt::Retired => {
                    region.ssa = None;
                    if entry.kernel.is_none() && region.plan.is_none() && region.strip.is_none() {
                        self.join(rip);
                    }
                }
            }
        }
        self.serial(memory, state, fuel)
    }

    /// The first placement creates what an entry into native code needs.
    fn ready_to_enter(&mut self) {
        if self.fibers.is_empty() {
            self.select(0..u64::MAX);
        }
        self.ibt.resize(SLOTS, Target::default());
    }

    fn serial(&mut self, memory: &mut SparseMemory, state: &mut Amd64State, fuel: u64) -> Run {
        let rip = state.rip;
        let ready = self.entries.get(&rip).filter(|entry| {
            !matches!(entry.promotion, Promotion::AwaitCall { leaf, continuation }
                if self.entries.contains_key(&leaf) && self.entries.contains_key(&continuation))
        });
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
        if matches!(entry.promotion, Promotion::Discover)
            && self.counters[entry.counter] >= u64::from(tier2::HOT)
        {
            self.promote(memory, state);
            entry = &self.entries[&rip];
        }
        let root = if fuel < entry.count {
            if let Some(&root) = self.prefixes.get(&(rip, fuel)) {
                root
            } else {
                self.place(memory, state, true, fuel)
                    .expect("existing executable prefix");
                // Placing a prefix can recycle and rebuild its parent.
                entry = &self.entries[&rip];
                self.prefixes[&(rip, fuel)]
            }
        } else {
            entry.region.as_ref().map_or(entry.root, |r| r.root)
        };
        if !matches!(entry.promotion, Promotion::MonoSha256) {
            self.ibt[slot(rip)] = Target {
                rip,
                body: entry.body,
            };
        }
        let fiber = &mut self.fibers[self.current];
        let mut runtime = fiber.begin(
            state,
            self.ibt.as_ptr(),
            memory.native_tlb(),
            self.features.unwrap_or_else(HostFeatures::get),
            self.counters.as_mut_ptr(),
        );
        runtime.entries = &self.entries;
        runtime.counts = &mut self.counts;
        let pointer = std::ptr::from_mut(&mut runtime).cast();
        let active = fault::Active {
            base: self.cache.as_ref().unwrap().base(),
            runtime: pointer as usize,
            sites: fault::Sites::Linked(&self.chunks),
            soft: Default::default(),
            #[cfg(test)]
            faults: Default::default(),
        };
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
        // Patch all recorded sites once the owner has the cache back.
        if active.soft[0].get().is_some() {
            let cache = self.cache.as_mut().unwrap();
            for &site in active.soft.iter().map_while(|slot| slot.get()) {
                self.soft.insert(site.tlb_rip.unwrap());
                redirect_soft(cache, site);
            }
            cache.sync();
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
        self.charged += fuel - remaining;
        fiber.finish(runtime);
        if result == abi::GUARD {
            if !self.entries[&state.rip].checked {
                self.place(memory, state, true, u64::MAX)
                    .expect("guarded executable entry");
            }
            return if remaining == fuel {
                self.serial(memory, state, fuel)
            } else {
                Run::Complete
            };
        }
        if result == 0 {
            if state.rip == rip
                && matches!(
                    entry.promotion,
                    Promotion::Discover | Promotion::Counting { .. }
                )
            {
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
        } else if result & abi::COUNTED != 0 {
            Run::Replay
        } else {
            Run::Interpret
        }
    }
}

#[cfg(test)]
mod entry_tests;

// spec: A64-CTL-1, A64-CTL-4
#[cfg(test)]
#[test]
fn cross_domain_bl_preserves_the_return_pc() {
    let mut cache = CodeCache::new(DOMAIN + (64 << 10)).unwrap();
    let saved = Reg::new(15);
    let root = cache
        .append(&[
            a::mov(X, saved, Reg::LR),
            a::NOP,
            a::ret(saved),
            a::NOP,
            a::NOP,
            a::NOP,
        ])
        .unwrap();
    cache.select(DOMAIN, cache.len());
    let target = cache
        .append(&[a::movz(X, Reg::new(0), 42, 0), a::ret(Reg::LR)])
        .unwrap();
    link(
        &mut cache,
        Patch {
            at: root + 4,
            cold: root + 8,
            veneer: root + 12,
            call: true,
            backedge: None,
        },
        target,
    );
    cache.sync();
    assert_eq!(cache.word(root + 4), a::bl(8));
    assert_eq!(cache.word(root + 20), a::br(Reg::new(6)));
    // SAFETY: both sequences are synchronized AAPCS64 leaves in this lease.
    let run = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(root) };
    assert_eq!(unsafe { run() }, 42);
}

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
    assert_eq!(store.ibt[slot(4096)].body, 0);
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
    // A pending jump in the victim, and a linked jump back into the victim.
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
    assert_eq!(store.entries.len(), 2);
    assert_eq!(store.entries[&0x3000].root, kept);
    assert!(!store.incoming.contains_key(&0x5000));
    assert!(matches!(run(&mut store, &mut state, 0x5000), Run::Complete));
    assert_eq!(store.counters.len(), 3);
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

// spec: A64-AMD64-1, A64-CTL-1
#[cfg(test)]
#[test]
fn a_rewritten_latch_leaves_no_backedge_in_the_new_head() {
    use adv_cpu_core::amd64::Prot;

    let mut memory = SparseMemory::new(4);
    memory.map_zeroed(0x1000, 0x3000, Prot::RWX.into()).unwrap();
    memory.write(0x1000, &[0x90; TRACE]).unwrap();
    memory.write(0x1000 + TRACE as u64, &[0xcc]).unwrap();
    memory
        .write(0x2000, &[0xe9, 0xfb, 0xef, 0xff, 0xff])
        .unwrap(); // jmp 0x1000
    memory.write(0x3000, &[0x90, 0xcc]).unwrap();
    fault_recovery::install_amd64(fault::redirect).unwrap();
    let mut store = Store {
        cache: Some(CodeCache::new(2 * CHUNK).unwrap()),
        ..Store::default()
    };
    let mut state = Amd64State::new(0x2000);
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert!(store.incoming[&0x1000][0].backedge.is_some());
    memory.write(0x2000, &[0x90, 0xcc]).unwrap();
    store.cache_mut().unwrap().select(CHUNK, 2 * CHUNK);
    state.rip = 0x2000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    let replacement = store.entries[&0x2000].root;
    state.rip = 0x1000;
    assert!(matches!(
        store.run(
            &mut memory,
            &mut state,
            Some(TRACE as u64),
            &Tier0::default()
        ),
        Run::Complete
    ));
    assert!(store.entries[&0x1000].back.is_empty());
    store.cache_mut().unwrap().select(2 * CHUNK - 4, 2 * CHUNK);
    state.rip = 0x3000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!(store.entries[&0x2000].root, replacement);
    for _ in 0..tier2::HOT {
        state.rip = 0x1000;
        assert!(matches!(
            store.run(
                &mut memory,
                &mut state,
                Some(TRACE as u64),
                &Tier0::default()
            ),
            Run::Complete
        ));
    }
    state.rip = 0x3000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!(state.rip, 0x3001);
}

// spec: A64-AMD64-1
#[cfg(test)]
#[test]
fn patching_a_cross_page_target_retires_its_callers_only() {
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
    let root = store.entries[&0x5000].root;
    assert_eq!(state.regs[0], 1);
    memory.write(0x4000, &[2]).unwrap();
    state.rip = 0x5000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!(store.entries[&0x5000].root, root);
    assert_eq!(store.entries.len(), 1);
    state.rip = 0x1000;
    for _ in 0..3 {
        assert!(matches!(
            store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
            Run::Complete
        ));
    }
    assert_eq!((state.rip, state.regs[0]), (0x4003, 513));
}
