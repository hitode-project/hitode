//! Executable units, link records, fault recovery and page watches.
//!
//! One chain holds the checked resident prefix and Tier-1 suffix for each
//! guest entry. The store publishes their code, links and watches together.
//! Detached worker placements retain their own fault sites.

pub(super) mod reload;

use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::cache::{
    ArenaKind, CodeCache, HOT_COLD_ARENA, HOT_COLD_ARENA_TBZ, has_cross_split_tbz, links::Links,
    relocate_split_code,
};
use crate::encode::{NOP, Reg, Size, add_imm, b, bl, br};
use crate::facts::Key;
use adv_cpu_core::{CpuState, Memory};

pub(super) use crate::translate::lower::resident::OfferEntry;

use crate::runtime::{self, Enter, ShadowStack};
use crate::translate::front::{Decodes, Unit, decode::Helper, trace::Trace};
use crate::translate::lower::{
    Link, Site, Stubs, VersionLayout,
    flags::{Operand, Sense},
    resident::{self as ingress, Counter, Slot},
};

#[derive(Clone, Copy)]
pub(super) struct Tier1Unit {
    pub(super) unit: usize,
    pub(super) body: usize,
    pub(super) miss: Option<usize>,
    pub(super) retired: u32,
}

use crate::policy::tier1::CHAIN_LEN;
pub(super) const EMPTY: [u64; 2] = [u64::MAX, 0];

pub(super) struct Chain<R> {
    pub(super) resident: Option<Box<ResidentSite<R>>>,
    offer: Option<(usize, usize)>,
}

impl<R> Default for Chain<R> {
    fn default() -> Self {
        Self {
            resident: None,
            offer: None,
        }
    }
}

pub(super) struct Tier1Chain {
    pub(super) unit: Arc<Unit>,
    pub(super) mask: u64,
    pub(super) helpers: u32,
    pub(super) versions: Vec<Version>,
}

pub(super) struct Tier1Placement {
    entry: Tier1Unit,
    table_target: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Version {
    pub(super) key: Key,
    pub(super) entry: Tier1Unit,
}

#[derive(Debug, Default)]
pub(super) struct VersionStats {
    pub(super) built: u64,
    pub(super) misses: u64,
    pub(super) joins: u64,
    pub(super) resident_misses: [Cell<u64>; 2],
    pub(super) arrivals: [Cell<u64>; CHAIN_LEN],
    pub(super) spans: [Cell<u64>; crate::translate::lower::resident::COUNTERS],
}

#[derive(Clone, Copy)]
pub(super) struct Linked {
    pub(super) point: usize,
    pub(super) original: u32,
    pub(super) back: bool,
    pub(super) direct: Option<usize>,
}

impl Linked {
    pub(super) fn branch(&self, target: usize) -> u32 {
        if self.original & 0xFC00_0000 == 0x9400_0000 {
            bl(displacement(self.point, target))
        } else {
            branch(self.point, target)
        }
    }
}

pub(super) struct InternalEdge {
    pub(super) point: usize,
    pub(super) target: usize,
    pub(super) transition: usize,
    pub(super) link: usize,
    pub(super) source: u32,
    pub(super) unit: usize,
    pub(super) source_pc: u32,
    pub(super) back: bool,
    pub(super) sensor: Option<(usize, [u32; runtime::SENSOR_BYTES / 4])>,
}

#[derive(Default)]
pub(super) struct SlowPaths {
    pub(super) interpreter: BTreeMap<(u32, InterpreterCause), u64>,
    pub(super) values: BTreeMap<u32, u64>,
    pub(super) accesses: BTreeMap<u32, u64>,
    pub(super) checked_faults: BTreeMap<u32, u64>,
    pub(super) helper_exits: BTreeMap<u32, u64>,
    pub(super) resident_cold_exits: BTreeMap<u32, u64>,
}

pub(super) struct ResidentSite<R> {
    pub unit: Option<Arc<Unit>>,
    pub sample: Box<Cell<u32>>,
    cold_completions: Box<Cell<u32>>,
    pub versions: Vec<ResidentVersion<R>>,
    pub fallback: usize,
    pub suspended: bool,
    pub(super) row_entry: Option<RowEntry>,
    pub row_feedback: Option<Box<ingress::RowFeedback>>,
    pub row_router_words: u32,
    row_retry: Option<(usize, [usize; 2])>,
}

pub(super) struct RowEntry {
    pub(super) slot: (u8, u32),
    address: usize,
    fallback: Option<[usize; 2]>,
}

impl<R> ResidentSite<R> {
    pub fn entry(&self) -> Option<usize> {
        self.entry_address(|version| version.probe)
    }

    /// A root resume has no incoming link to sample or specialize.
    pub fn checkpoint_entry(&self) -> Option<usize> {
        self.entry_address(|version| version.entry)
    }

    fn entry_address(&self, address: impl FnOnce(&ResidentVersion<R>) -> usize) -> Option<usize> {
        if self.suspended {
            return None;
        }
        self.row_entry.as_ref().map(|row| row.address).or_else(|| {
            self.versions
                .iter()
                .find(|v| v.enabled && v.row_target.is_none())
                .map(address)
        })
    }
}

pub(super) fn place_stubs(
    initial: usize,
    max_len: usize,
    fallback_len: usize,
    words: &[u32],
) -> Result<(CodeCache, usize), String> {
    let mut cache = CodeCache::with_limit(initial, max_len, fallback_len)?;
    let base = cache.append(words).ok_or("stubs do not fit")?;
    Ok((cache, base))
}

pub(super) fn branch(from: usize, to: usize) -> u32 {
    b(displacement(from, to))
}

fn displacement(from: usize, to: usize) -> i32 {
    i32::try_from(to as i128 - from as i128).expect("branch within one domain")
}

pub(super) use crate::cache::{CHUNK, DOMAIN};
const VENEER: usize = 12;

/// Only canonical inter-unit edges use veneers. IP1 (x17) is dead at these
/// edges. The original B/BL stays at the caller and BR preserves LR and RAS.
/// ADRP always addresses 4 KiB architectural pages in the executable view.
fn veneer(at: usize, target: usize) -> [u32; 3] {
    let ip = Reg::new(17);
    let pages = displacement(at >> 12, target >> 12);
    assert!((-(1 << 20)..1 << 20).contains(&pages));
    let imm = pages as u32 & 0x1f_ffff;
    [
        0x9000_0011 | (imm & 3) << 29 | (imm >> 2) << 5,
        add_imm(Size::X, ip, ip, (target & 4095) as u32, false),
        br(ip),
    ]
}

#[derive(Default)]
pub(super) struct Chunk {
    pub(super) owners: FxHashSet<u32>,
    /// Tier-1 hot/contiguous host starts and guest entries, sorted by start.
    placed: Vec<(usize, u32)>,
    /// Split Tier-1 cold ranges `(cold_start, cold_end, hot_unit, eip)`, sorted by `cold_start`.
    cold_placed: Vec<(usize, usize, usize, u32)>,
    helper_base: u32,
    pub(super) helpers: Vec<Helper>,
    /// Veneers are allocated downwards, only when a link crosses a domain.
    tail: usize,
    reserved: usize,
    slots: FxHashMap<usize, usize>,
}

impl Chunk {
    fn record_placed(&mut self, unit: usize, eip: u32) {
        if self.placed.last().is_none_or(|&(start, _)| start <= unit) {
            self.placed.push((unit, eip));
        } else {
            let at = self.placed.partition_point(|&(start, _)| start <= unit);
            self.placed.insert(at, (unit, eip));
        }
    }

    fn record_cold_placed(&mut self, cold_start: usize, cold_end: usize, unit: usize, eip: u32) {
        let entry = (cold_start, cold_end, unit, eip);
        if self
            .cold_placed
            .last()
            .is_none_or(|&(start, ..)| start < cold_start)
        {
            self.cold_placed.push(entry);
        } else {
            let at = self
                .cold_placed
                .partition_point(|&(start, ..)| start < cold_start);
            self.cold_placed.insert(at, entry);
        }
    }
    fn reserve(&mut self, cache: &mut CodeCache, bytes: usize, count: usize) -> bool {
        if !cache.reserve_tail(bytes, count * VENEER) {
            return false;
        }
        self.reserved += count;
        true
    }

    fn allocate(&mut self) -> usize {
        assert!(self.reserved != 0);
        self.reserved -= 1;
        self.tail -= VENEER;
        self.tail
    }

    /// Emission-time targets shared by several local instructions. Repointing
    /// one such instruction later uses its own slot.
    fn local(&mut self, cache: &mut CodeCache, target: usize) -> usize {
        self.local_at(cache, cache.next(), target)
    }

    fn local_at(&mut self, cache: &mut CodeCache, from: usize, target: usize) -> usize {
        let base = cache.base();
        if (from - base) / DOMAIN == (target - base) / DOMAIN {
            return target;
        }
        let offset = self.allocate();
        cache.emit_at(offset, &veneer(base + offset, target));
        base + offset
    }
}

fn local_target(cache: &mut CodeCache, chunks: &mut [Chunk], from: usize, to: usize) -> usize {
    let base = cache.base();
    let offset = from - base;
    if offset / DOMAIN == (to - base) / DOMAIN {
        return to;
    }
    let chunk = &mut chunks[offset / CHUNK];
    if let Some(&slot) = chunk.slots.get(&from) {
        let address = base + slot;
        for (i, word) in veneer(address, to).into_iter().enumerate() {
            cache.patch(address + 4 * i, word);
        }
        return address;
    }
    let slot = chunk.allocate();
    chunk.slots.insert(from, slot);
    cache.emit_at(slot, &veneer(base + slot, to));
    base + slot
}

fn patch_branch(cache: &mut CodeCache, chunks: &mut [Chunk], from: usize, to: usize) {
    let local = local_target(cache, chunks, from, to);
    cache.patch(from, branch(from, local));
}

pub(super) struct ResidentVersion<R> {
    pub entry: usize,
    pub proved: Option<usize>,
    proved_cold: Option<usize>,
    pub probe: usize,
    probe_word: Option<u32>,
    pub next: usize,
    pub miss: usize,
    miss_counter: Option<ingress::MissCounter>,
    pub cold: usize,
    pub retry: usize,
    pub environment: Vec<usize>,
    pub domain_fallback: Option<usize>,
    pub domain_guards: Vec<u32>,
    pub domain_guard_words: Vec<u32>,
    pub domain_saved_per_iter: Vec<u32>,
    pub at: CpuState,
    pub key: Key,
    pub plain_sites: Vec<u32>,
    pub unit: Arc<Unit>,
    pub row_price: Option<crate::policy::proved::RowPrice>,
    pub row_target: Option<crate::translate::lower::resident::RowTarget>,
    row_sample: Option<(usize, u32, u32)>,
    pub row_measuring: bool,
    pub enabled: bool,
    row_failures: Option<Box<[Cell<u64>; 6]>>,
    pub recovery: R,
    pub slot: Box<Slot>,
    pub probation: bool,
    pub probation_sensors: Vec<(usize, u32)>,
    probation_counter: usize,
    pub iteration_retired: u64,
    pub accounting: Vec<(usize, u32)>,
    split: Option<PlacedSplit>,
    offloaded: Cell<Offloaded>,
}

#[derive(Clone, Copy, Default)]
struct Offloaded {
    entries: u64,
    rows: u64,
    work: u64,
    retired: u64,
}

struct PlacedSplit {
    sensor: usize,
    active: u32,
    threshold: usize,
    published: Option<u64>,
}

impl<R> ResidentVersion<R> {
    pub fn iterations(&self, retired: u64) -> u64 {
        if self.row_price.is_some() {
            0
        } else {
            retired.checked_div(self.iteration_retired).unwrap_or(0)
        }
    }

    pub fn account_rows(&self, rows: u32, work: u32, retired: u64) {
        if rows != 0 {
            let mut total = self.offloaded.get();
            total.entries += 1;
            total.rows += u64::from(rows);
            total.work += u64::from(rows) * u64::from(work);
            total.retired += retired;
            self.offloaded.set(total);
        }
    }

    pub fn row_counts(&self) -> (u64, u64, u64) {
        let offloaded = self.offloaded.get();
        (
            self.slot.entries.get() + offloaded.entries,
            self.slot.rows.get() + offloaded.rows,
            self.slot.row_work.get() + offloaded.work,
        )
    }

    pub fn row_failures(&self) -> [u64; 6] {
        self.row_failures
            .as_ref()
            .map_or([0; 6], |counts| counts.each_ref().map(Cell::get))
    }

    pub fn account(&mut self, cache: &mut crate::cache::CodeCache, enabled: bool) {
        if let Some((point, settled, active)) = self.row_sample {
            cache.patch(point, if enabled { active } else { settled });
            self.row_measuring = enabled;
        }
        for &(point, call) in &self.accounting {
            cache.patch(point, if enabled { call } else { NOP });
        }
        if !self.probation {
            let skip = if enabled {
                runtime::SENSOR_BYTES
            } else {
                runtime::SENSOR_BYTES + 4
            };
            for &(point, _) in &self.probation_sensors {
                cache.patch(point, b(skip as i32));
            }
        }
    }
}

/// Bitmask of the 64-byte lines within `page` covered by `start..start+len`.
pub(super) fn page_line_mask(page: u32, start: u32, len: u64) -> u64 {
    let page_start = u64::from(page);
    let from = u64::from(start).max(page_start) - page_start;
    let to = (u64::from(start) + len - 1).min(page_start + 4095) - page_start;
    let first = (from >> 6) as u32;
    let last = (to >> 6) as u32;
    let count = last - first + 1;
    if count == 64 {
        u64::MAX
    } else {
        ((1u64 << count) - 1) << first
    }
}

pub(super) struct CodeStore<R> {
    pub(super) reload: reload::Reloads,
    pub(super) resident_exit: usize,
    /// Switch-table slots by guest target: source entry, host slot and
    /// original shared stub. Dispatch looks targets up on every miss.
    pub(super) rows: FxHashMap<u32, Vec<(u32, usize, usize)>>,
    /// Target EIPs indexed by the source unit owning each switch table.
    pub(super) table_sources: FxHashMap<u32, Vec<u32>>,
    pub(super) cache: CodeCache,
    pub(super) enter: Enter,
    pub(super) opt_enter: Enter,
    pub(super) stubs: Stubs,
    /// Cache bytes the stubs occupy; clearing keeps them.
    pub(super) stub_len: usize,
    /// Checked Tier-1 entries are the common dispatch index.
    pub(super) tier1: FxHashMap<u32, Tier1Placement>,
    /// Only keyed entries own a trace and a version list.
    pub(super) tier1_chains: FxHashMap<u32, Tier1Chain>,
    pub(super) chains: FxHashMap<u32, Chain<R>>,
    pub(super) version_stats: Option<FxHashMap<u32, Box<VersionStats>>>,
    pub(super) slow_paths: Option<SlowPaths>,
    #[cfg(test)]
    pub(super) value_counts: FxHashMap<u32, u64>,
    /// Unit entries and their watched 64-byte line masks by guest page.
    pub(super) pages: FxHashMap<u32, Vec<(u32, u64)>>,
    pub(super) pages_by_unit: FxHashMap<u32, Vec<u32>>,
    /// Patched link points, with the words they held, by the unit they
    /// branch to.
    pub(super) links: Links<u32, Linked>,
    /// Link points of the units the current translation placed.
    pub(super) points: Vec<(usize, u32, bool)>,
    /// Original first sensor instruction, retained across target retirement.
    pub(super) back_points: FxHashMap<usize, u32>,
    pub(super) direct_points: FxHashMap<usize, usize>,
    pub(super) point_facts: FxHashMap<usize, Key>,
    pub(super) internal_edges: FxHashMap<u32, Vec<InternalEdge>>,
    /// Emitted instruction lengths by entry and guest EIP for probation.
    pub(super) tier1_words: FxHashMap<u32, FxHashMap<u32, u32>>,
    pub(super) uses_permissions: bool,
    /// When true, `sync` defers icache invalidation to the enclosing batch.
    pub(super) defer_sync: bool,
    pub(super) chunks: Vec<Chunk>,
    pub(super) current: usize,
    /// Advances on any reuse, invalidating deferred link observations.
    pub(super) generation: u64,
    /// The indirect table the runtime points at.
    pub(super) table: Box<[[u64; 2]]>,
    pub(super) shadow: Arc<ShadowStack>,
    pub(super) faults: Faults,
}

impl<R> CodeStore<R> {
    /// Keep the original consecutive helper immediates during initial
    /// emission. Reused chunks get disjoint ranges above the high bit.
    pub(super) fn next_helper(&self) -> u32 {
        let chunk = &self.chunks[self.current];
        chunk.helper_base + chunk.helpers.len() as u32
    }

    pub(super) fn helper(&self, index: u32) -> &Helper {
        let chunk = if index >> 31 != 0 {
            &self.chunks[((index >> 25) & 63) as usize]
        } else {
            self.chunks
                .iter()
                .rev()
                .find(|chunk| chunk.helper_base <= index)
                .unwrap()
        };
        &chunk.helpers[(index - chunk.helper_base) as usize]
    }

    pub(super) fn select_chunk(&mut self, index: usize) {
        let std::ops::Range { start, end } = self.cache.chunk_range(index);
        let first = start.is_multiple_of(DOMAIN);
        let new = index == self.chunks.len();
        let helper_base = if index == 0 && new {
            0
        } else if new && self.chunks[self.current].helper_base >> 31 == 0 {
            self.next_helper()
        } else {
            0x8000_0000 | (index as u32) << 25
        };
        if new {
            self.chunks.push(Chunk::default());
        }
        self.current = index;
        self.chunks[index] = Chunk {
            tail: end,
            helper_base,
            ..Chunk::default()
        };
        // Pin a complete stub image at each domain base. These calls may
        // carry live scratch registers, so only ordinary links use IP1.
        self.cache
            .select(start + if first { self.stub_len } else { 0 }, end);
        if first && new && index != 0 {
            let words: Vec<_> = (0..self.stub_len)
                .step_by(4)
                .map(|offset| self.cache.word(self.cache.base() + offset))
                .collect();
            self.cache.emit_at(start, &words);
        }
    }

    pub(super) fn domain_offset(&self) -> usize {
        self.current * CHUNK / DOMAIN * DOMAIN
    }

    pub(super) fn local_stubs(&self) -> Stubs {
        let offset = self.domain_offset();
        let s = self.stubs;
        if offset == 0 {
            return s;
        }
        Stubs {
            exit: s.exit + offset,
            dispatch: s.dispatch + offset,
            lookup: s.lookup + offset,
            lookup_slow: s.lookup_slow + offset,
            ret_miss: s.ret_miss + offset,
            access: s.access + offset,
            call: s.call + offset,
            fault: s.fault + offset,
            opt_exit: s.opt_exit + offset,
            x87: s.x87.map(|stubs| stubs.at(offset)),
        }
    }

    pub(super) fn record_owner(&mut self, eip: u32) {
        self.chunks[self.current].owners.insert(eip);
    }

    pub(super) fn placement(&self, pc: usize) -> Option<(usize, u32)> {
        let index = pc.checked_sub(self.cache.base())? / CHUNK;
        let chunk = self.chunks.get(index)?;
        let cold = &chunk.cold_placed;
        let at = cold.partition_point(|&(start, ..)| start <= pc);
        if let Some(&(start, end, unit, eip)) = at.checked_sub(1).map(|i| &cold[i])
            && (start..end).contains(&pc)
        {
            return Some((unit, eip));
        }
        let placed = &chunk.placed;
        let end = placed.partition_point(|&(start, _)| start <= pc);
        end.checked_sub(1).map(|i| placed[i])
    }

    pub(super) fn next(&self) -> usize {
        self.cache.next()
    }

    pub(super) fn sync_generation(&self) -> u64 {
        self.cache.sync_generation()
    }

    pub(super) fn install_tier1_version(
        &mut self,
        eip: u32,
        mut chain: Tier1Chain,
        position: usize,
        version: Version,
    ) {
        let previous = chain.versions[position - 1].entry.miss.unwrap();
        self.repoint(previous, version.entry.unit);
        chain.versions.truncate(position);
        chain.versions.push(version);
        self.tier1_chains.insert(eip, chain);
    }

    pub(super) fn tier1(&self, eip: u32) -> Option<Tier1Unit> {
        Some(self.tier1.get(&eip)?.entry)
    }

    pub(super) fn tier1_chain(&self, eip: u32) -> Option<&Tier1Chain> {
        self.tier1_chains.get(&eip)
    }

    pub(super) fn set_tier1(
        &mut self,
        eip: u32,
        entry: Tier1Unit,
        table_target: bool,
        chain: Option<Tier1Chain>,
    ) {
        let previous = self.tier1.insert(
            eip,
            Tier1Placement {
                entry,
                table_target,
            },
        );
        if let Some(chain) = chain {
            self.tier1_chains.insert(eip, chain);
        } else if previous.is_some() {
            self.tier1_chains.remove(&eip);
        }
    }

    pub(super) fn take_tier1_chain(&mut self, eip: u32) -> Option<Tier1Chain> {
        self.tier1_chains.remove(&eip)
    }

    pub(super) fn table_target(&self, eip: u32) -> bool {
        self.tier1.get(&eip).is_some_and(|unit| unit.table_target)
    }

    pub(super) fn resident(&self, eip: u32) -> Option<&ResidentSite<R>> {
        self.chains.get(&eip)?.resident.as_deref()
    }

    pub(super) fn resident_mut(&mut self, eip: u32) -> Option<&mut ResidentSite<R>> {
        self.chains.get_mut(&eip)?.resident.as_deref_mut()
    }

    pub(super) fn prepare_resident(&mut self, eip: u32, unit: Arc<Unit>, sample: u32) {
        self.chains.entry(eip).or_default().resident = Some(Box::new(ResidentSite {
            unit: Some(unit),
            sample: Box::new(sample.into()),
            cold_completions: Box::default(),
            versions: Vec::new(),
            fallback: 0,
            suspended: false,
            row_entry: None,
            row_feedback: None,
            row_router_words: 0,
            row_retry: None,
        }));
    }

    pub(super) fn publish_split(&mut self, eip: u32, index: u8, threshold: Option<u64>) {
        let Some(split) = self
            .chains
            .get_mut(&eip)
            .and_then(|chain| chain.resident.as_mut())
            .and_then(|site| site.versions.get_mut(usize::from(index)))
            .and_then(|version| version.split.as_mut())
        else {
            return;
        };
        if split.published == threshold {
            return;
        }
        split.published = threshold;
        let sensor = if let Some(threshold) = threshold {
            self.cache.patch(split.threshold, threshold as u32);
            self.cache
                .patch(split.threshold + 4, (threshold >> 32) as u32);
            split.active
        } else {
            b(ingress::SPLIT_WORDS as i32 * 4)
        };
        self.cache.patch(split.sensor, sensor);
    }

    pub(super) fn offers_split(&self, eip: u32, version: usize) -> bool {
        self.resident(eip)
            .filter(|site| !site.suspended)
            .and_then(|site| site.versions.get(version))
            .and_then(|version| version.split.as_ref())
            .is_some_and(|split| split.published.is_some())
    }

    pub(super) fn resident_fallback(&self, eip: u32) -> Option<usize> {
        self.tier1(eip).map(|entry| entry.unit).or_else(|| {
            self.resident(eip)
                .map(|site| site.fallback)
                .filter(|&at| at != 0)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn place_resident(
        &mut self,
        eip: u32,
        index: usize,
        at: CpuState,
        key: Key,
        plain_sites: Vec<u32>,
        domain_guards: Vec<u32>,
        domain_saved_per_iter: Vec<u32>,
        recovery: R,
        iteration_retired: u32,
        gate: Option<OfferEntry>,
        probation: Option<u32>,
        misses: u32,
        layout: ingress::Layout<'_>,
        unit: Arc<Unit>,
        row_target: Option<crate::translate::lower::resident::RowTarget>,
    ) -> bool {
        let Some(fallback) = self.ensure_resident_fallback(eip) else {
            return false;
        };
        if layout.row_price.is_some() {
            self.resident_mut(eip)
                .unwrap()
                .row_feedback
                .get_or_insert_with(Box::default);
        }
        let site = self.chains[&eip].resident.as_ref().unwrap();
        let slot = Box::<Slot>::default();
        slot.probation.set(probation.unwrap_or_default());
        for counter in &slot.env {
            counter.set(misses);
        }
        for counter in &slot.domain_sensor {
            counter.set(crate::policy::resident::DOMAIN_MISS_SAMPLE);
        }
        // One initial fallback, next, miss, cold, proved and domain
        // fallback, plus each link and its possible transition.
        let reserve_bytes = (layout.words.len() + layout.row_failures.len() * 32 + 512) * 4;
        let tail_slots = 6 + layout.links.len() * 2;
        let (base, use_hot) = if reserve_bytes <= HOT_COLD_ARENA {
            let Some(base) = self.cache.prepare_hot_with_tail(
                reserve_bytes,
                tail_slots * VENEER,
                HOT_COLD_ARENA,
            ) else {
                return false;
            };
            self.chunks[self.current].reserved += tail_slots;
            (base, true)
        } else {
            if !self.chunks[self.current].reserve(&mut self.cache, reserve_bytes, tail_slots) {
                return false;
            }
            (self.cache.next(), false)
        };
        let fallback = self.chunks[self.current].local_at(&mut self.cache, base, fallback);
        let mut entry = ingress::emit(
            (eip, index),
            &site.sample,
            &slot,
            gate,
            layout.spill_cells,
            self.version_stats.is_some(),
            ingress::Targets {
                at: base,
                proved_body: (row_target.is_none() && !key.uses_resident_context())
                    .then_some(layout.body),
                tier1: fallback,
                exit: self.local_stubs().exit,
                resident_exit: self.resident_exit + self.domain_offset(),
                split: layout.split.is_some(),
                domain: layout.domain_miss.is_some(),
            },
        );
        let probe_word = (index == 0).then(|| entry.words[(entry.probe - base) / 4]);
        let words = layout.words;
        let row_sample = layout.row_sample.map(|(word, target)| {
            let point = entry.form + word * 4;
            let active = branch(point, entry.form + target * 4);
            (point, std::mem::replace(&mut words[word], active), active)
        });
        let literal = |words: &mut [u32], at: usize, pointer: u64| {
            words[at] = pointer as u32;
            words[at + 1] = (pointer >> 32) as u32;
        };
        if !layout.counters.is_empty() {
            let stats = self.version_stats.get_or_insert_with(FxHashMap::default);
            for &(head, kind, offset) in layout.counters {
                let stats = stats.entry(head).or_default();
                literal(words, offset, stats.spans[kind.index()].as_ptr() as u64);
            }
        }
        literal(words, layout.probation_slot, slot.countdown.as_ptr() as u64);
        let (sensors, counter, leave) = layout.probation_sensor;
        literal(words, *counter, slot.probation.as_ptr() as u64);
        words[*leave] = branch(entry.form + leave * 4, entry.probation);
        for (ordinal, &(_, offset)) in layout.environment.iter().enumerate() {
            literal(words, offset, slot.env[ordinal].as_ptr() as u64);
        }
        for &(ordinal, _, offset) in layout.domain_sensors {
            literal(
                words,
                offset,
                slot.domain_sensor[usize::from(ordinal)].as_ptr() as u64,
            );
        }
        if let Some(offset) = layout.domain_misses_slot {
            literal(words, offset, slot.domain_misses.as_ptr() as u64);
        }
        for (offset, target) in [
            (layout.exit, entry.tail),
            (layout.miss, entry.retry),
            (layout.env_miss, entry.environment),
            (layout.cold, fallback),
        ] {
            words[offset] = branch(entry.form + offset * 4, target);
        }
        if let (Some(offset), Some(target)) = (layout.domain_miss, entry.domain) {
            words[offset] = branch(entry.form + offset * 4, target);
        }
        if let Some(offset) = layout.domain_fallback {
            words[offset] = branch(entry.form + offset * 4, fallback);
        }
        let split = layout.split.zip(entry.split).map(|(split, target)| {
            let leave = entry.form + split.leave * 4;
            words[split.leave] = branch(leave, target);
            let active = words[split.sensor];
            words[split.sensor] = b(ingress::SPLIT_WORDS as i32 * 4);
            PlacedSplit {
                sensor: entry.form + split.sensor * 4,
                active,
                threshold: entry.form + split.threshold * 4,
                published: None,
            }
        });
        for &(offset, _) in layout.links {
            let word = offset / 4 + 3;
            words[word] = branch(entry.form + word * 4, self.local_stubs().dispatch);
        }
        let mut feedback_words = Vec::new();
        let row_failures = layout.row_price.map(|_| Box::<[Cell<u64>; 6]>::default());
        if let Some(failures) = &row_failures {
            let next = &site.row_feedback.as_ref().unwrap().next;
            let cold = entry.form + layout.cold * 4;
            for &(reason, offset) in layout.row_failures {
                let at = entry.form + (words.len() + feedback_words.len()) * 4;
                let from = entry.form + offset * 4;
                words[offset] = branch(from, at);
                feedback_words.extend(ingress::row_failure(
                    eip,
                    (at, cold, self.local_stubs().exit),
                    (&failures[reason as usize], next),
                    reason,
                ));
            }
        }
        entry.words.extend_from_slice(words);
        entry.words.extend(feedback_words);
        let placed = &mut entry.words[(entry.form - base) / 4..];
        let accounting = layout
            .accounting
            .iter()
            .map(|&word| {
                let call = placed[word];
                if probation.is_none() {
                    placed[word] = NOP;
                }
                (entry.form + word * 4, call)
            })
            .collect();
        let probation_sensors = sensors
            .iter()
            .map(|&word| {
                let active = placed[word];
                if probation.is_none() {
                    placed[word] = b((runtime::SENSOR_BYTES + 4) as i32);
                }
                (entry.form + word * 4, active)
            })
            .collect();
        if use_hot {
            self.cache.commit_hot(base, &entry.words);
        } else if self.cache.append(&entry.words).is_none() {
            return false;
        }
        self.chunks[self.current].owners.insert(eip);
        self.direct_points.extend(
            layout
                .transitions
                .iter()
                .map(|&(point, transition)| (entry.form + point, entry.form + transition)),
        );
        self.faults.append(entry.form, layout.sites);
        crate::jit_map::optimized(eip, format_args!("installed\t-\t-"));
        crate::jit_map::record(
            entry.form,
            words,
            eip,
            site.unit.as_ref().unwrap().trace.prepaid(0),
            layout.marks,
            "a64-resident",
        );
        let version = ResidentVersion {
            entry: entry.entry,
            proved: entry.proved,
            proved_cold: entry.proved_cold,
            probe: entry.probe,
            probe_word,
            next: entry.next,
            miss: entry.form + layout.miss * 4,
            miss_counter: entry.miss_counter,
            cold: entry.form + layout.cold * 4,
            retry: entry.retry,
            environment: layout
                .environment
                .iter()
                .map(|&(sensor, _)| entry.form + sensor)
                .collect(),
            domain_fallback: layout.domain_fallback.map(|offset| entry.form + offset * 4),
            domain_guards,
            domain_guard_words: layout.domain_guard_words.to_vec(),
            domain_saved_per_iter,
            at,
            key,
            plain_sites,
            unit,
            row_target,
            row_price: layout.row_price,
            row_sample,
            row_measuring: row_sample.is_some(),
            row_failures,
            enabled: true,
            recovery,
            slot,
            probation: probation.is_some(),
            probation_sensors,
            probation_counter: entry.form + *counter * 4,
            accounting,
            iteration_retired: u64::from(iteration_retired),
            split,
            offloaded: Cell::default(),
        };
        let versions = &mut self.resident_mut(eip).unwrap().versions;
        if index == versions.len() {
            versions.push(version);
        } else {
            versions[index] = version;
        }
        self.uses_permissions = true;
        self.faults.end.set(self.cache.end());
        true
    }

    fn ensure_resident_fallback(&mut self, eip: u32) -> Option<usize> {
        if let Some(tier1) = self.resident_fallback(eip) {
            return Some(tier1);
        }
        if !self.cache.ensure(64) {
            return None;
        }
        let at = self.cache.next();
        let words = ingress::version_miss(eip, at, self.local_stubs().dispatch);
        self.cache.append(&words)?;
        self.record_owner(eip);
        self.resident_mut(eip).unwrap().fallback = at;
        Some(at)
    }

    pub(super) fn publish_row_targets(
        &mut self,
        eip: u32,
        slot: (u8, u32),
        observed: &[u32],
    ) -> bool {
        let Some(tier1) = self.ensure_resident_fallback(eip) else {
            return false;
        };
        self.resident_mut(eip)
            .unwrap()
            .row_feedback
            .get_or_insert_with(Box::default);
        let counters = self.version_stats.as_ref().and_then(|stats| {
            stats.get(&eip).map(|stats| {
                [Counter::RowArrival, Counter::RowShort]
                    .map(|kind| stats.spans[kind.index()].as_ptr() as u64)
            })
        });
        let site = self.chains[&eip].resident.as_ref().unwrap();
        let mut cases: Vec<_> = site
            .versions
            .iter()
            .map(|v| {
                let target = v.row_target.expect("each case has the same slot");
                debug_assert_eq!(slot, (target.base, target.offset));
                (target.value, v.enabled.then_some(v.entry))
            })
            .collect();
        for &target in observed {
            if cases.iter().all(|&(installed, _)| installed != target) {
                cases.push((target, None));
            }
        }
        let first = site.versions.first();
        let row_counter = first
            .and_then(|version| version.row_price?.count_register)
            .filter(|&reg| {
                site.versions.iter().all(|version| {
                    version.row_price.and_then(|price| price.count_register) == Some(reg)
                })
            });
        if !self.chunks[self.current].reserve(
            &mut self.cache,
            (cases.len() * 16 + 128) * 4,
            cases.len() + 3,
        ) {
            return false;
        }
        let fallback = first.map_or(tier1, |version| version.cold);
        let chunk = &mut self.chunks[self.current];
        let fallback = chunk.local(&mut self.cache, fallback);
        for (_, target) in &mut cases {
            *target = target.map(|to| chunk.local(&mut self.cache, to));
        }
        let at = self.cache.next();
        let (words, points) = ingress::row_entry(
            eip,
            slot,
            &cases,
            (at, fallback, self.local_stubs().exit),
            site.row_feedback.as_deref().unwrap(),
            row_counter,
            counters,
        );
        let Some(address) = self.cache.append(&words) else {
            return false;
        };
        let fallback = first.is_none().then_some(points);
        self.record_owner(eip);
        let site = self.resident_mut(eip).unwrap();
        site.row_router_words = words.len() as u32;
        site.row_entry = Some(RowEntry {
            slot,
            address,
            fallback,
        });
        true
    }

    pub(super) fn install_row_retry(&mut self, eip: u32) -> bool {
        let site = self.resident(eip).unwrap();
        if site.row_retry.is_some()
            || site.entry().is_none()
            || !self.chunks[self.current].reserve(&mut self.cache, 64, 3)
        {
            return false;
        }
        let at = self.cache.next();
        let fallback = self.resident_fallback(eip).unwrap();
        let fallback = self.chunks[self.current].local_at(&mut self.cache, at, fallback);
        let (words, points) = ingress::row_retry(eip, at, fallback);
        let Some(entry) = self.cache.append(&words) else {
            return false;
        };
        self.record_owner(eip);
        self.resident_mut(eip).unwrap().row_retry = Some((entry, points));
        true
    }

    pub(super) fn start_link_sampling(&mut self, eip: u32, period: u32) {
        let site = self.chains[&eip].resident.as_ref().unwrap();
        site.sample.set(period);
        let first = &site.versions[0];
        self.cache.patch(first.probe, first.probe_word.unwrap());
    }

    pub(super) fn publish_resident(&mut self, eip: u32, period: Option<u32>) {
        let _w = crate::cache::write_batch();
        let fallback = self.resident_fallback(eip).unwrap();
        let site = self
            .chains
            .get_mut(&eip)
            .unwrap()
            .resident
            .as_mut()
            .unwrap();
        let counters = self.version_stats.as_mut().map(|stats| {
            stats
                .entry(eip)
                .or_default()
                .resident_misses
                .each_ref()
                .map(|c| c.as_ptr() as u64)
        });
        for (index, version) in site.versions.iter().enumerate() {
            let next = site.versions[index + 1..]
                .iter()
                .find(|candidate| candidate.enabled && version.row_target.is_none());
            let tail = next.is_none();
            let next = next.map_or(fallback, |candidate| candidate.entry);
            patch_branch(&mut self.cache, &mut self.chunks, version.next, next);
            patch_branch(&mut self.cache, &mut self.chunks, version.cold, fallback);
            if let Some(point) = version.domain_fallback {
                let general = site.versions.iter().enumerate().find_map(|(j, candidate)| {
                    (j != index
                        && candidate.enabled
                        && candidate.domain_guards.is_empty()
                        && candidate.row_target.is_none())
                    .then_some(candidate.entry)
                });
                patch_branch(
                    &mut self.cache,
                    &mut self.chunks,
                    point,
                    general.unwrap_or(fallback),
                );
            }
            let target =
                if let Some(period) = period.filter(|_| tail && version.row_target.is_none()) {
                    version.slot.retry.set(period);
                    version.retry
                } else {
                    next
                };
            if let Some(counter) = &version.miss_counter {
                let address = counters.unwrap()[usize::from(tail)];
                self.cache.patch(counter.literal, address as u32);
                self.cache
                    .patch(counter.literal + 4, (address >> 32) as u32);
                patch_branch(&mut self.cache, &mut self.chunks, counter.next, target);
                patch_branch(
                    &mut self.cache,
                    &mut self.chunks,
                    version.miss,
                    counter.entry,
                );
            } else {
                patch_branch(&mut self.cache, &mut self.chunks, version.miss, target);
            }
        }
    }

    pub(super) fn repoint_resident_fallback(&mut self, eip: u32, target: usize) {
        let _w = crate::cache::write_batch();
        if let Some((_, fallback)) = self.offer(eip) {
            self.repoint(fallback, target);
        }
        let Some(site) = self
            .chains
            .get(&eip)
            .and_then(|chain| chain.resident.as_ref())
        else {
            return;
        };
        if let Some(points) = site.row_entry.as_ref().and_then(|row| row.fallback) {
            for point in points {
                patch_branch(&mut self.cache, &mut self.chunks, point, target);
            }
        }
        if let Some((_, [_, point])) = site.row_retry {
            patch_branch(&mut self.cache, &mut self.chunks, point, target);
        }
        for (index, version) in site.versions.iter().enumerate() {
            patch_branch(&mut self.cache, &mut self.chunks, version.cold, target);
            if let Some(point) = version.domain_fallback {
                let has_general = site.versions.iter().enumerate().any(|(j, candidate)| {
                    j != index
                        && candidate.enabled
                        && candidate.domain_guards.is_empty()
                        && candidate.row_target.is_none()
                });
                if !has_general {
                    patch_branch(&mut self.cache, &mut self.chunks, point, target);
                }
            }
            if let Some(point) = version.proved_cold {
                patch_branch(&mut self.cache, &mut self.chunks, point, target);
            }
        }
        if let Some(tail) = site.versions.iter().rfind(|v| v.enabled) {
            patch_branch(&mut self.cache, &mut self.chunks, tail.next, target);
            let point = tail
                .miss_counter
                .as_ref()
                .map_or(tail.miss, |counter| counter.next);
            if self.cache.word(point) != branch(point, tail.retry) {
                patch_branch(&mut self.cache, &mut self.chunks, point, target);
            }
        }
    }

    pub(super) fn offer(&self, eip: u32) -> Option<(usize, usize)> {
        self.chains.get(&eip)?.offer
    }

    pub(super) fn install_offer(&mut self, eip: u32, gate: OfferEntry) {
        if !self.chunks[self.current].reserve(&mut self.cache, 128, 2) {
            return;
        }
        let at = self.cache.next();
        let unit = self
            .tier1(eip)
            .map(|entry| self.chunks[self.current].local(&mut self.cache, entry.unit));
        let (words, fallback) = ingress::offer_link(eip, at, self.local_stubs().exit, unit, gate);
        if self.cache.append(&words).is_some() {
            self.record_owner(eip);
            self.chains.entry(eip).or_default().offer = Some((at, fallback));
        }
    }

    pub(super) fn accounted(&self, eip: u32) -> (u64, u64) {
        self.resident(eip).unwrap().versions.iter().fold(
            (0, 0),
            |(entries, iterations), version| {
                let (arrivals, rows, _) = version.row_counts();
                (
                    entries + arrivals,
                    iterations + version.iterations(version.slot.countdown[1].get()) + rows,
                )
            },
        )
    }

    pub(super) fn contains_unit(&self, entry: u32, address: usize) -> bool {
        self.tier1(entry).is_some_and(|unit| unit.unit == address)
            || self.tier1_chain(entry).is_some_and(|chain| {
                chain.versions[1..]
                    .iter()
                    .any(|version| version.entry.unit == address)
            })
    }

    fn proved_resident(site: &ResidentSite<R>, proof: Option<&Key>) -> Option<usize> {
        let proof = proof?;
        site.versions
            .iter()
            .find_map(|v| v.proved.filter(|_| v.enabled && proof.proves(v.key)))
    }

    fn resident_target(
        &self,
        eip: u32,
        point: usize,
        back: bool,
        checked: Option<usize>,
    ) -> Option<usize> {
        checked.map(|entry| {
            let site = self.resident(eip).unwrap();
            Self::resident_link_target(site, self.point_facts.get(&point), back, entry)
        })
    }

    fn resident_link_target(
        site: &ResidentSite<R>,
        proof: Option<&Key>,
        back: bool,
        entry: usize,
    ) -> usize {
        if back && let Some((retry, _)) = site.row_retry {
            return retry;
        }
        Self::proved_resident(site, proof).unwrap_or(entry)
    }

    pub(super) fn patch_link(
        &mut self,
        eip: u32,
        point: usize,
        checked: usize,
        counting: bool,
        offer: bool,
    ) {
        let link = self.link(point, eip);
        let target = self.linked_target(point, eip, checked);
        if link.back {
            let fallback = point + runtime::BACK_UNIT;
            self.repoint(fallback, target);
            let sensor = point + runtime::BACK_COUNT;
            if counting {
                // The source may survive stop_counting and target retirement.
                let original = self.back_points[&point];
                if self.cache.word(sensor) != original {
                    self.cache.patch(sensor, original);
                }
            } else {
                self.repoint(sensor, fallback);
            }
        }
        let checked = self.resident(eip).and_then(ResidentSite::entry);
        let resident = self.resident_target(eip, point, link.back, checked);
        let gate = self.offer(eip).filter(|_| offer).map(|(entry, _)| entry);
        Self::route_link(
            &mut self.cache,
            &mut self.chunks,
            &link,
            resident,
            counting,
            gate,
            target,
        );
    }

    fn route_link(
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        link: &Linked,
        resident: Option<usize>,
        counting: bool,
        offer: Option<usize>,
        tier1: usize,
    ) {
        let point = link.point;
        let target = match (resident, link.back, link.direct, offer, counting) {
            (Some(entry), true, _, _, _) => entry,
            (Some(entry), false, Some(transition), _, _) => {
                patch_branch(cache, chunks, transition + 4, entry);
                transition
            }
            (_, _, _, Some(gate), _) => gate,
            (_, true, _, _, true) => point + runtime::BACK_COUNT,
            _ => tier1,
        };
        let target = local_target(cache, chunks, point, target);
        cache.patch(point, link.branch(target));
    }

    pub(super) fn repoint_tier1(&mut self, eip: u32, checked: usize, counting: bool, offer: bool) {
        let _w = crate::cache::write_batch();
        let base = runtime::table_slot(eip);
        let key = u64::from(eip);
        for way in 0..runtime::TABLE_WAYS {
            if self.table[base + way][0] == key {
                self.table[base + way][1] = checked as u64;
            }
        }
        self.repoint_resident_fallback(eip, checked);
        let resident = self.resident(eip).and_then(ResidentSite::entry);
        let gate = self.offer(eip).filter(|_| offer).map(|(entry, _)| entry);
        let mut next = self.links.walk(eip);
        while let Some(link) = self.links.next(&mut next) {
            let target = self.linked_target(link.point, eip, checked);
            if link.back {
                self.repoint(link.point + runtime::BACK_UNIT, target);
            }
            if resident.is_some() && (link.back || link.direct.is_some()) {
                continue;
            }
            Self::route_link(
                &mut self.cache,
                &mut self.chunks,
                &link,
                resident,
                counting,
                gate,
                target,
            );
        }
    }

    pub(super) fn repoint_resident_edges(
        &mut self,
        eip: u32,
        resident: Option<usize>,
        counting: bool,
        offer: bool,
    ) {
        let _w = crate::cache::write_batch();
        if let Some((_, [point, _])) = self.resident(eip).and_then(|site| site.row_retry)
            && let Some(target) = resident
        {
            self.repoint(point, target);
        }
        let gate = self.offer(eip);
        let offer = gate.filter(|_| offer).map(|(entry, _)| entry);
        self.repoint_internal_edges(eip, resident, offer);
        let mut next = self.links.walk(eip);
        let Some(tier1) = self
            .resident_fallback(eip)
            .or_else(|| gate.map(|(_, fallback)| fallback))
        else {
            return;
        };
        while let Some(edge) = self.links.next(&mut next) {
            if edge.back || edge.direct.is_some() || gate.is_some() {
                let target = self.linked_target(edge.point, eip, tier1);
                let resident = self.resident_target(eip, edge.point, edge.back, resident);
                Self::route_link(
                    &mut self.cache,
                    &mut self.chunks,
                    &edge,
                    resident,
                    counting,
                    offer,
                    target,
                );
            }
        }
    }

    fn repoint_internal_edges(&mut self, eip: u32, resident: Option<usize>, offer: Option<usize>) {
        let site = self
            .chains
            .get(&eip)
            .and_then(|chain| chain.resident.as_deref());
        for edge in self.internal_edges.get_mut(&eip).into_iter().flatten() {
            Self::route_internal(
                &mut self.cache,
                &mut self.chunks,
                edge,
                site.zip(resident),
                self.point_facts.get(&edge.point),
                offer,
            );
        }
    }

    fn route_internal(
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        edge: &InternalEdge,
        resident: Option<(&ResidentSite<R>, usize)>,
        facts: Option<&Key>,
        offer: Option<usize>,
    ) {
        let target = if let Some((site, entry)) = resident.filter(|(site, _)| {
            edge.back
                || !site
                    .unit
                    .as_ref()
                    .unwrap()
                    .trace
                    .insts
                    .iter()
                    .any(|inst| inst.pc == edge.source_pc)
        }) {
            let entry = Self::resident_link_target(site, facts, edge.back, entry);
            patch_branch(cache, chunks, edge.link, entry);
            edge.transition
        } else if let Some(((sensor, _), offer)) = edge.sensor.zip(offer) {
            let words = ingress::internal_offer(sensor, edge.transition, edge.target);
            for (i, word) in words.into_iter().enumerate() {
                cache.patch(sensor + i * 4, word);
            }
            patch_branch(cache, chunks, edge.link, offer);
            sensor
        } else {
            edge.target
        };
        patch_branch(cache, chunks, edge.point, target);
    }

    pub(super) fn publish_switch(&mut self, eip: u32, target: usize) {
        let _w = crate::cache::write_batch();
        for &(_, point, _) in self.rows.get(&eip).into_iter().flatten() {
            self.cache.patch(point, target as u32);
            self.cache.patch(point + 4, ((target as u64) >> 32) as u32);
        }
    }

    /// Publishes `eip -> target` into the 2-way indirect table, promoting it to
    /// MRU way 0 and demoting the previous way 0 into way 1 so colliding EIPs
    /// remain resident without thrashing.
    pub(super) fn publish_indirect(&mut self, eip: u32, target: usize) {
        let base = runtime::table_slot(eip);
        let key = u64::from(eip);
        let entry = [key, target as u64];
        if self.table[base][0] == key {
            self.table[base] = entry;
        } else {
            // Promote a way-1 hit or insert a new entry into MRU way 0,
            // demoting the previous way 0 into way 1.
            self.table[base + 1] = self.table[base];
            self.table[base] = entry;
        }
    }

    /// Eagerly populates the 2-way indirect table on unit placement without
    /// demoting an already-resident MRU way-0 target in the same set.
    pub(super) fn publish_indirect_eager(&mut self, eip: u32, target: usize) {
        let base = runtime::table_slot(eip);
        let key = u64::from(eip);
        if self.table[base][0] == key {
            self.table[base][1] = target as u64;
        } else if self.table[base + 1][0] == key {
            self.table[base + 1][1] = target as u64;
        } else if self.table[base] == EMPTY {
            self.table[base] = [key, target as u64];
        } else {
            self.table[base + 1] = [key, target as u64];
        }
    }

    #[cfg(test)]
    pub(super) fn lookup_indirect(&self, eip: u32) -> Option<usize> {
        let base = runtime::table_slot(eip);
        let key = u64::from(eip);
        (0..runtime::TABLE_WAYS)
            .find(|&way| self.table[base + way][0] == key)
            .map(|way| self.table[base + way][1] as usize)
    }

    pub(super) fn sync(&mut self) {
        if self.defer_sync {
            return;
        }
        self.cache.sync();
        self.faults.end.set(self.cache.end());
    }

    pub(super) fn bind_counter(&mut self, point: usize, address: u64) {
        self.cache.patch(point, address as u32);
        self.cache.patch(point + 4, (address >> 32) as u32);
    }

    pub(super) fn stop_counting(&mut self, eip: u32) {
        let _w = crate::cache::write_batch();
        let mut next = self.links.walk(eip);
        while let Some(link) = self.links.next(&mut next) {
            if link.back {
                self.repoint(
                    link.point + runtime::BACK_COUNT,
                    link.point + runtime::BACK_UNIT,
                );
            }
        }
        for edge in self.internal_edges.get(&eip).into_iter().flatten() {
            if let Some((sensor, _)) = edge.sensor {
                patch_branch(&mut self.cache, &mut self.chunks, sensor, edge.target);
            }
        }
    }

    pub(super) fn restore_internal_counting(&mut self, eip: u32) {
        let _w = crate::cache::write_batch();
        for edge in self.internal_edges.get(&eip).into_iter().flatten() {
            if let Some((sensor, words)) = edge.sensor
                && self.contains_unit(edge.source, edge.unit)
            {
                for (i, word) in words.into_iter().enumerate() {
                    self.cache.patch(sensor + i * 4, word);
                }
                patch_branch(&mut self.cache, &mut self.chunks, edge.point, sensor);
            }
        }
    }

    pub(super) fn settle_sample(&mut self, eip: u32) {
        let version = &self.chains[&eip].resident.as_ref().unwrap().versions[0];
        patch_branch(
            &mut self.cache,
            &mut self.chunks,
            version.probe,
            version.entry,
        );
    }

    pub(super) fn specialize_link(&mut self, eip: u32, point: usize, version: usize) {
        let patch = if let Some(edge) = self
            .internal_edges
            .get(&eip)
            .and_then(|edges| edges.iter().find(|edge| edge.point == point))
        {
            edge.link
        } else {
            let mut next = self.links.walk(eip);
            std::iter::from_fn(|| self.links.next(&mut next))
                .find(|link| link.point == point)
                .expect("sampled link")
                .direct
                .map_or(point, |transition| transition + 4)
        };
        let entry = self.resident(eip).unwrap().versions[version].entry;
        self.repoint(patch, entry);
    }

    pub(super) fn environment_failed(&mut self, eip: u32, version: usize, fact: usize) -> u32 {
        let version = &self.chains[&eip].resident.as_ref().unwrap().versions[version];
        self.cache
            .patch(version.environment[fact], b(runtime::SENSOR_BYTES as i32));
        version.plain_sites[fact]
    }

    pub(super) fn domain_guard_totals(
        &self,
        eip: u32,
        version: usize,
        ordinal: usize,
        history: &[(u64, u64)],
    ) -> Option<(u32, u64, u64, u64, u32, u32)> {
        let site = self.chains.get(&eip)?.resident.as_ref()?;
        let current = site.versions.get(version)?;
        let &guard_id = current.domain_guards.get(ordinal)?;
        let mut total_entries = 0u64;
        let mut total_iters = 0u64;
        let mut total_misses = 0u64;
        for (j, v) in site.versions.iter().enumerate() {
            let Some(pos) = v.domain_guards.iter().position(|&id| id == guard_id) else {
                continue;
            };
            let (hist_entries, hist_iters) = history.get(j).copied().unwrap_or((0, 0));
            total_entries = total_entries.saturating_add(hist_entries.max(v.slot.entries.get()));
            total_iters =
                total_iters.saturating_add(hist_iters.max(v.iterations(v.slot.countdown[1].get())));
            if let Some(misses) = v.slot.domain_misses.get(pos) {
                total_misses = total_misses.saturating_add(misses.get());
            }
        }
        Some((
            guard_id,
            total_entries,
            total_iters,
            total_misses,
            current
                .domain_guard_words
                .get(ordinal)
                .copied()
                .unwrap_or(0),
            current
                .domain_saved_per_iter
                .get(ordinal)
                .copied()
                .unwrap_or(0),
        ))
    }

    pub(super) fn reset_domain_sensor(
        &self,
        eip: u32,
        version: usize,
        ordinal: usize,
        period: u32,
    ) {
        if let Some(version) = self
            .chains
            .get(&eip)
            .and_then(|chain| chain.resident.as_ref())
            .and_then(|site| site.versions.get(version))
            && let Some(cell) = version.slot.domain_sensor.get(ordinal)
        {
            cell.set(period);
        }
    }

    pub(super) fn measure_cold(&mut self, eip: u32, period: Option<u32>) {
        {
            let _w = crate::cache::write_batch();
            let site = self
                .chains
                .get_mut(&eip)
                .unwrap()
                .resident
                .as_mut()
                .unwrap();
            if let Some(period) = period {
                site.cold_completions.set(period);
            }
            let enabled = period.is_some();
            let counter = site.cold_completions.as_ptr() as u64;
            for version in &mut site.versions {
                if !version.probation {
                    if enabled && version.row_price.is_none() {
                        version.slot.entries.set(0);
                        version.slot.countdown[1].set(0);
                    }
                    version.account(&mut self.cache, enabled);
                    if enabled {
                        self.cache.patch(version.probation_counter, counter as u32);
                        self.cache
                            .patch(version.probation_counter + 4, (counter >> 32) as u32);
                        for &(point, active) in &version.probation_sensors {
                            self.cache.patch(point, active);
                        }
                    }
                }
            }
        }
        self.sync();
    }

    pub(super) fn measure_rows(&mut self, eip: u32, index: usize, enabled: bool) {
        let site = self
            .chains
            .get_mut(&eip)
            .unwrap()
            .resident
            .as_mut()
            .unwrap();
        site.versions[index].account(&mut self.cache, enabled);
    }

    pub(super) fn finish_probation(&mut self, eip: u32, index: usize) -> (u64, u64) {
        let version = &mut self
            .chains
            .get_mut(&eip)
            .unwrap()
            .resident
            .as_mut()
            .unwrap()
            .versions[index];
        version.probation = false;
        version.account(&mut self.cache, false);
        // Scoped jobs bypass both the resident entry and exit counters. Their
        // actual retirement includes variable-length inner loops and tails.
        let offloaded = version.offloaded.get();
        (
            version.slot.entries.get() + offloaded.entries,
            version.slot.countdown[1].get() + offloaded.retired,
        )
    }

    pub(super) fn forget_dynamic(&mut self) -> u64 {
        self.table.fill(EMPTY);
        self.shadow.top()
    }

    pub(super) fn reset_shadow(&self) -> u64 {
        self.shadow.top()
    }

    pub(super) fn grow_chunk(&mut self) -> bool {
        let index = self.chunks.len();
        if !self.cache.extend_to((index + 1) * CHUNK) {
            return false;
        }
        self.select_chunk(index);
        true
    }

    /// Incoming edges were restored by invalidate_unit. Discard outgoing
    /// patch points too, including unlinked and superseded placements.
    pub(super) fn retire_chunk(&mut self, index: usize) {
        let base = self.cache.base();
        let start = base + index * CHUNK;
        let victim = start..start + CHUNK;
        self.reload.clear();
        self.points.clear();
        if let Some(sites) = self.faults.sites.get_mut(index) {
            sites.clear();
        }
        if let Some(extra) = self.faults.extra_sites.get_mut(index) {
            extra.clear();
        }
        self.back_points.retain(|pc, _| !victim.contains(pc));
        self.direct_points.retain(|pc, _| !victim.contains(pc));
        self.point_facts.retain(|pc, _| !victim.contains(pc));
        self.internal_edges.retain(|_, edges| {
            edges.retain(|edge| !victim.contains(&edge.point));
            !edges.is_empty()
        });
        self.links.retain(|link| !victim.contains(&link.point));
        self.generation += 1;
        self.select_chunk(index);
    }

    pub(super) fn clear(&mut self) {
        self.cache.truncate(self.stub_len);
        self.reload.clear();
        self.tier1.clear();
        self.tier1_chains.clear();
        self.chains.clear();
        self.pages_by_unit.clear();
        self.pages.clear();
        self.rows.clear();
        self.table_sources.clear();
        self.uses_permissions = false;
        self.links.clear();
        self.back_points.clear();
        self.direct_points.clear();
        self.point_facts.clear();
        self.internal_edges.clear();
        self.tier1_words.clear();
        self.generation += 1;
        self.chunks.clear();
        self.select_chunk(0);
        self.faults.sites.clear();
        self.faults.extra_sites.clear();
        self.faults.end.set(self.cache.end());
    }

    pub(super) fn link(&mut self, point: usize, eip: u32) -> Linked {
        let link = Linked {
            point,
            original: self.cache.word(point),
            back: self.back_points.contains_key(&point),
            direct: self.direct_points.get(&point).copied(),
        };
        self.links.push(eip, link);
        link
    }

    pub(super) fn repoint(&mut self, point: usize, target: usize) {
        patch_branch(&mut self.cache, &mut self.chunks, point, target);
    }

    pub(super) fn linked_target(&self, point: usize, eip: u32, checked: usize) -> usize {
        let Some(proved) = self.point_facts.get(&point) else {
            return checked;
        };
        if self.tier1(eip).is_some_and(|entry| entry.unit == checked)
            && let Some(chain) = self.tier1_chain(eip)
            && let Some(version) = chain
                .versions
                .iter()
                .find(|version| proved.proves(version.key))
        {
            return version.entry.body;
        }
        checked
    }

    pub(super) fn counter(&mut self, eip: u32, position: usize) -> usize {
        self.version_stats.as_mut().map_or(0, |stats| {
            stats.entry(eip).or_default().arrivals[position].as_ptr() as usize
        })
    }

    pub(super) fn unmap_tier1(&mut self, eip: u32) {
        if let Some(entry) = self.tier1(eip) {
            let chain = self.take_tier1_chain(eip);
            self.reload.unmapped(eip, entry, chain);
        }
    }

    pub(super) fn invalidate_unit(&mut self, eip: u32) -> bool {
        let _w = crate::cache::write_batch();
        if let Some(pages) = self.pages_by_unit.remove(&eip) {
            for page in pages {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.pages.entry(page)
                {
                    let units = entry.get_mut();
                    if let Some(index) = units.iter().position(|&(unit, _)| unit == eip) {
                        units.swap_remove(index);
                    }
                    if units.is_empty() {
                        entry.remove();
                    }
                }
            }
        }
        self.repoint_internal_edges(eip, None, None);
        let dropped = self.tier1.remove(&eip).is_some() | self.chains.remove(&eip).is_some();
        self.tier1_chains.remove(&eip);
        let base = runtime::table_slot(eip);
        let key = u64::from(eip);
        if self.table[base + 1][0] == key {
            self.table[base + 1] = EMPTY;
        }
        if self.table[base][0] == key {
            self.table[base] = self.table[base + 1];
            self.table[base + 1] = EMPTY;
        }
        if let Some(targets) = self.table_sources.remove(&eip) {
            for target in targets {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.rows.entry(target)
                {
                    let slots = entry.get_mut();
                    slots.retain(|&(source, _, _)| source != eip);
                    if slots.is_empty() {
                        entry.remove();
                    }
                }
            }
        }
        for &(_, point, stub) in self.rows.get(&eip).into_iter().flatten() {
            self.cache.patch(point, stub as u32);
            self.cache.patch(point + 4, ((stub as u64) >> 32) as u32);
        }
        let mut links = self.links.take(eip);
        while let Some(link) = self.links.pop(&mut links) {
            self.cache.patch(link.point, link.original);
        }
        self.tier1_words.remove(&eip);
        dropped
    }

    pub(super) fn watch_pages(
        &mut self,
        memory: &mut Memory,
        eip: u32,
        spans: &[(u32, u32)],
        decodes: &mut Decodes,
    ) {
        // The front end returns sorted dependency spans, including failed
        // fetches and the bytes used to admit a redirect.
        let mut merged: Option<(u32, u64)> = None;
        for (start, len) in decodes.watch_spans(spans) {
            let stop = u64::from(start) + u64::from(len);
            match &mut merged {
                Some((_, end)) if u64::from(start) <= *end => *end = (*end).max(stop),
                _ => {
                    if let Some((from, to)) = merged.replace((start, stop)) {
                        memory.watch_code(from, (to - u64::from(from)) as usize);
                    }
                }
            }
        }
        if let Some((from, to)) = merged {
            memory.watch_code(from, (to - u64::from(from)) as usize);
        }
        let pages = self.pages_by_unit.entry(eip).or_default();
        for &(start, len) in spans.iter().filter(|&&(_, len)| len != 0) {
            let end = (u64::from(start) + u64::from(len) - 1).min(u64::from(u32::MAX));
            let mut page = start & !0xfff;
            let last_page = end as u32 & !0xfff;
            loop {
                let mask = page_line_mask(page, start, u64::from(len));
                let units = self.pages.entry(page).or_default();
                match pages.binary_search(&page) {
                    Ok(_) => {
                        if let Some(entry) = units.iter_mut().find(|(unit, _)| *unit == eip) {
                            entry.1 |= mask;
                        } else {
                            units.push((eip, mask));
                        }
                    }
                    Err(index) => {
                        pages.insert(index, page);
                        units.push((eip, mask));
                    }
                }
                if page == last_page {
                    break;
                }
                page = page.wrapping_add(4096);
            }
        }
    }

    /// Appends a pre-lowered computation unit, patching its far branches to
    /// `stubs.exit` and `stubs.fault` at placement time.
    pub(super) fn place_worker_relocatable(
        &mut self,
        words: &mut [u32],
        far: &[(usize, bool)],
        sites: &[(usize, Site)],
    ) -> Option<WorkerCode> {
        if !self.cache.ensure(words.len() * 4) {
            return None;
        }
        let at = self.cache.next();
        for &(index, is_fault) in far {
            let to = if is_fault {
                self.local_stubs().fault
            } else {
                self.local_stubs().exit
            };
            let offset = to as i128 - (at + 4 * index) as i128;
            let offset = i32::try_from(offset)
                .ok()
                .filter(|offset| (-(1 << 27)..(1 << 27)).contains(offset))?;
            words[index] = b(offset);
        }
        self.place_worker(words, sites)
    }

    /// Appends a unit for `eip` whose `sites` are at byte offsets.
    pub(super) fn place_worker_form(
        &mut self,
        words: &mut [u32],
        exit: usize,
        sites: &[(usize, Site)],
    ) -> Option<WorkerCode> {
        if !self.cache.ensure(words.len() * 4) {
            return None;
        }
        words[exit] = branch(self.cache.next() + exit * 4, self.local_stubs().opt_exit);
        self.place_worker(words, sites)
    }

    pub(super) fn place_worker(
        &mut self,
        words: &[u32],
        sites: &[(usize, Site)],
    ) -> Option<WorkerCode> {
        let entry = self.cache.append(words)?;
        let mut sites: Vec<_> = sites
            .iter()
            .map(|&(offset, site)| (entry + offset, site))
            .collect();
        sites.sort_unstable_by_key(|&(pc, _)| pc);
        Some(WorkerCode {
            entry,
            end: entry + words.len() * 4,
            sites: sites.into(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn place_tier1(
        &mut self,
        eip: u32,
        work: &mut crate::translate::lower::Tier1Placement<'_>,
        unit: &Unit,
        key: Key,
        record_cost: bool,
        arena: ArenaKind,
        mut counter: impl FnMut(u32) -> (u64, u32),
    ) -> Option<Tier1Unit> {
        let _w = crate::cache::write_batch();
        let slots = work
            .links
            .iter()
            .map(|link| 1 + usize::from(link.back) + usize::from(link.direct.is_some()))
            .sum::<usize>()
            + work.internal_links.len()
            + usize::from(work.version.miss.is_some());
        let total_bytes = work.words.len() * 4;
        let hot_bytes = work.hot_end * 4;
        let cold_bytes = total_bytes.saturating_sub(hot_bytes);
        let split_hot = arena == ArenaKind::Hot
            && !work.far_overflow
            && unit.tables.is_empty()
            && hot_bytes > 0
            && cold_bytes > 0
            && total_bytes <= HOT_COLD_ARENA
            && !has_cross_split_tbz(&work.words[..work.hot_end], &work.words[work.hot_end..]);
        let split_cold = arena == ArenaKind::Cold
            && !work.far_overflow
            && unit.tables.is_empty()
            && hot_bytes > 0
            && cold_bytes > 0
            && total_bytes <= HOT_COLD_ARENA_TBZ;
        let contig_hot = arena == ArenaKind::Hot
            && !split_hot
            && !work.far_overflow
            && unit.tables.is_empty()
            && total_bytes > 0
            && total_bytes <= HOT_COLD_ARENA;

        let (entry, hot_base, cold_base) = if split_hot || split_cold {
            let max_span = if split_hot {
                HOT_COLD_ARENA
            } else {
                HOT_COLD_ARENA_TBZ
            };
            let placement = self.cache.reserve_split_in_arena_with_tail(
                arena,
                hot_bytes,
                cold_bytes,
                slots * VENEER,
                max_span,
            )?;
            self.chunks[self.current].reserved += slots;
            let cold_delta = placement.cold as isize - (placement.hot + hot_bytes) as isize;
            for &(index, _) in work.far {
                let is_bl = (work.words[index] & 0xfc00_0000) == 0x9400_0000;
                work.words[index] = if is_bl { bl(0) } else { b(0) };
            }
            let (hot_words, cold_words) = work.words.split_at_mut(work.hot_end);
            let relocated = relocate_split_code(hot_words, cold_words, cold_delta, &[]);
            assert!(relocated, "i386 Tier-1 split relocation exceeded reach");
            for &(index, to) in work.far {
                let pc = if index < work.hot_end {
                    placement.hot + index * 4
                } else {
                    placement.cold + (index - work.hot_end) * 4
                };
                let offset = i32::try_from(to as i64 - pc as i64)
                    .ok()
                    .filter(|offset| (-(1 << 27)..(1 << 27)).contains(offset))
                    .expect("split far branch inside one domain");
                work.words[index] = if work.words[index] == bl(0) {
                    bl(offset)
                } else {
                    b(offset)
                };
            }
            self.cache.write_split(
                placement,
                &work.words[..work.hot_end],
                &work.words[work.hot_end..],
            );
            self.faults
                .append_split(placement.hot, placement.cold, hot_bytes, work.sites);
            crate::jit_map::record_split(
                placement.hot,
                &work.words[..work.hot_end],
                placement.cold,
                &work.words[work.hot_end..],
                eip,
                work.retired,
                work.marks,
                if split_hot { "a64-hot" } else { "a64" },
            );
            self.chunks[self.current].record_placed(placement.hot, eip);
            self.chunks[self.current].record_cold_placed(
                placement.cold,
                placement.cold + cold_bytes,
                placement.hot,
                eip,
            );
            self.record_owner(eip);
            let map = |offset: usize| {
                if offset < hot_bytes {
                    placement.hot + offset
                } else {
                    placement.cold + (offset - hot_bytes)
                }
            };
            let entry = Tier1Unit {
                unit: placement.hot,
                body: map(work.version.body),
                miss: work.version.miss.map(map),
                retired: work.retired,
            };
            (entry, placement.hot, placement.cold)
        } else if contig_hot {
            let base =
                self.cache
                    .prepare_hot_with_tail(total_bytes, slots * VENEER, HOT_COLD_ARENA)?;
            self.chunks[self.current].reserved += slots;
            for &(index, to) in work.far {
                let pc = base + index * 4;
                let offset = i32::try_from(to as i64 - pc as i64)
                    .ok()
                    .filter(|offset| (-(1 << 27)..(1 << 27)).contains(offset))
                    .expect("hot far branch inside one domain");
                let is_bl = (work.words[index] & 0xfc00_0000) == 0x9400_0000;
                work.words[index] = if is_bl { bl(offset) } else { b(offset) };
            }
            self.cache.commit_hot(base, work.words);
            self.faults.append(base, work.sites);
            let entry = Tier1Unit {
                unit: base,
                body: base + work.version.body,
                miss: work.version.miss.map(|offset| base + offset),
                retired: work.retired,
            };
            crate::jit_map::record(base, work.words, eip, work.retired, work.marks, "a64-hot");
            self.chunks[self.current].record_placed(base, eip);
            self.record_owner(eip);
            (entry, base, base + hot_bytes)
        } else {
            if work.far_overflow
                || !self.chunks[self.current].reserve(&mut self.cache, total_bytes, slots)
            {
                return None;
            }
            let entry = self.install_unit(
                eip,
                work.words,
                work.sites,
                work.retired,
                work.marks,
                work.version,
            )?;
            (entry, entry.unit, entry.unit + hot_bytes)
        };
        let map_addr = |offset: usize| {
            if offset < hot_bytes {
                hot_base + offset
            } else {
                cold_base + (offset - hot_bytes)
            }
        };
        let at = entry.unit;
        if !unit.tables.is_empty() {
            let source_targets = self.table_sources.entry(eip).or_default();
            for (table, &(offset, stub)) in unit.tables.iter().zip(work.table_positions) {
                for (index, &target) in table.targets.iter().enumerate() {
                    let slot = (eip, at + offset + index * 8, at + stub);
                    self.rows.entry(target).or_default().push(slot);
                    source_targets.push(target);
                }
            }
            source_targets.sort_unstable();
            source_targets.dedup();
        }
        let proofs = if key.mask() == 0 {
            key
        } else {
            key.project(unit.preserved_facts())
        };
        let mut has_backedge = false;
        for link in work.links {
            let point = map_addr(link.offset);
            if proofs.mask() != 0 {
                self.point_facts.insert(point, proofs);
            }
            self.points.push((point, link.eip, link.main));
            if let Some(transition) = link.direct {
                self.direct_points.insert(point, map_addr(transition));
            }
            if link.back {
                has_backedge = true;
                self.back_points
                    .insert(point, work.words[(link.offset + runtime::BACK_COUNT) / 4]);
                let (address, count) = counter(link.eip);
                self.bind_counter(point + runtime::BACK_COUNTER, address);
                if count == u32::MAX {
                    self.cache
                        .patch(point + runtime::BACK_COUNT, b(runtime::SENSOR_BYTES as i32));
                }
            }
        }
        for link in work.internal_links {
            let edge = InternalEdge {
                point: map_addr(link.point),
                target: map_addr(link.target),
                transition: map_addr(link.transition),
                link: map_addr(link.link),
                source: eip,
                unit: at,
                source_pc: link.source_pc,
                back: link.counter.is_some(),
                sensor: link.sensor.map(|offset| {
                    let words = &work.words[offset / 4..];
                    (map_addr(offset), std::array::from_fn(|i| words[i]))
                }),
            };
            if proofs.mask() != 0 {
                self.point_facts.insert(edge.point, proofs);
            }
            let value = if let Some(address_slot) = link.counter {
                has_backedge = true;
                let (address, value) = counter(link.eip);
                self.bind_counter(map_addr(address_slot), address);
                value
            } else {
                u32::MAX
            };
            if value == u32::MAX
                && let Some((sensor, _)) = edge.sensor
            {
                patch_branch(&mut self.cache, &mut self.chunks, sensor, edge.target);
            }
            let chain = self.chains.get(&link.eip);
            let resident = chain.and_then(|chain| chain.resident.as_deref());
            if resident.is_some() || value == u32::MAX {
                let offer = chain
                    .filter(|chain| {
                        chain
                            .resident
                            .as_ref()
                            .is_some_and(|site| site.versions.is_empty())
                    })
                    .and_then(|chain| chain.offer)
                    .map(|(entry, _)| entry);
                Self::route_internal(
                    &mut self.cache,
                    &mut self.chunks,
                    &edge,
                    resident.and_then(|site| Some((site, site.entry()?))),
                    self.point_facts.get(&edge.point),
                    offer,
                );
            }
            self.internal_edges.entry(link.eip).or_default().push(edge);
        }
        if record_cost {
            if has_backedge {
                self.tier1_words.insert(
                    eip,
                    tier1_words(work.marks, work.links, work.words.len(), &unit.trace),
                );
            } else {
                self.tier1_words.remove(&eip);
            }
        }
        self.uses_permissions |= work.uses_permissions;
        Some(entry)
    }

    pub(super) fn install_unit(
        &mut self,
        eip: u32,
        words: &[u32],
        sites: &[(usize, Site)],
        retired: u32,
        marks: &[crate::jit_map::Mark],
        layout: VersionLayout,
    ) -> Option<Tier1Unit> {
        let unit = self.cache.append(words)?;
        self.faults.append(unit, sites);
        let entry = Tier1Unit {
            unit,
            body: unit + layout.body,
            miss: layout.miss.map(|offset| unit + offset),
            retired,
        };
        crate::jit_map::record(unit, words, eip, retired, marks, "a64");
        self.chunks[self.current].record_placed(unit, eip);
        self.record_owner(eip);
        Some(entry)
    }
}

/// Counts the Tier-1 body words for each guest instruction. A taken
/// back edge adds its canonical publication and patch word, excluding
/// the unlinked dispatch and discovery counter.
pub(super) fn tier1_words(
    marks: &[crate::jit_map::Mark],
    links: &[Link],
    code_words: usize,
    trace: &Trace,
) -> FxHashMap<u32, u32> {
    use crate::jit_map::Part;

    let mut words: FxHashMap<_, _> = trace.insts.iter().map(|inst| (inst.pc, 0)).collect();
    let cold = marks
        .iter()
        .position(|mark| mark.part == Part::Cold)
        .unwrap_or(marks.len());
    for (i, mark) in marks[..cold].iter().enumerate() {
        let end = marks
            .get(i + 1)
            .map_or(code_words * 4, |mark| mark.offset as usize);
        *words.entry(mark.eip).or_default() += ((end - mark.offset as usize) / 4) as u32;
    }
    for link in links.iter().filter(|link| link.back) {
        let at = marks.partition_point(|mark| mark.offset as usize <= link.offset);
        if at > cold {
            let start = marks[..at]
                .iter()
                .rfind(|mark| mark.part == Part::Cold)
                .unwrap();
            *words.entry(start.eip).or_default() +=
                ((link.offset + 4 - start.offset as usize) / 4) as u32;
        } else if let Some(mark) = marks.get(at - 1) {
            *words.entry(mark.eip).or_default() -= (runtime::BACK_END / 4) as u32;
        }
    }
    words
}

// Workers share immutable code and fault sites while a job is active.
#[derive(Clone)]
pub(super) struct WorkerCode {
    pub entry: usize,
    pub end: usize,
    pub sites: Arc<[(usize, Site)]>,
}

pub(super) fn prepare_execution_thread() {
    crate::cache::execution_thread();
}

/// Observed results of the existing interpreter event path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum InterpreterCause {
    HostFault,
    DebugFlags,
    System,
    Fetch,
    InvalidEncoding,
    OperandFault,
    Trap(u8),
}

/// What the signal handler may read while translated code runs.
pub(super) struct Faults {
    /// Executable range of translated code.
    pub(super) start: usize,
    pub(super) end: Cell<usize>,
    /// Monotonically ascending cache-relative offsets within each independently recycled chunk.
    pub(super) sites: Vec<Vec<(u32, Site)>>,
    /// Cold and rare out-of-order cache-relative sites within each chunk, kept sorted.
    pub(super) extra_sites: Vec<Vec<(u32, Site)>>,
    pub(super) stub: usize,
    pub(super) capture: FaultCapture,
    /// The shadow stack's guard pages.
    pub(super) guard: (usize, usize),
    /// Where an overflow resumes, and the runtime field it reads the
    /// faulting PC from.
    pub(super) reset: usize,
    pub(super) resume: *mut u64,
}

#[derive(Default)]
pub(super) struct FaultCapture {
    /// The site that faulted, written in signal context.
    pub(super) pc: Cell<usize>,
    /// The host address that faulted, written in signal context.
    pub(super) address: Cell<usize>,
    /// Whether the fault landed on the second access of a paired `LDP`/`STP`.
    pub(super) second_lane: Cell<bool>,
    /// v8-v23 captured before the fault stub restores host SIMD.
    pub(super) registers: Cell<runtime::FaultRegisters>,
}

pub(super) fn site_at(sites: &[(usize, Site)], pc: usize) -> Option<Site> {
    let index = sites.binary_search_by_key(&pc, |&(at, _)| at).ok()?;
    Some(sites[index].1)
}

impl Faults {
    fn append(&mut self, base: usize, sites: &[(usize, Site)]) {
        if sites.is_empty() {
            return;
        }
        let base = base - self.start;
        let index = base / CHUNK;
        if index >= self.sites.len() {
            self.sites.resize_with(index + 1, Vec::new);
        }
        let min_key = sites
            .iter()
            .map(|&(offset, _)| (base + offset) as u32)
            .min()
            .unwrap();
        let prev_max = self.sites[index].last().map(|&(at, _)| at);
        if prev_max.is_some_and(|max| min_key <= max) {
            if index >= self.extra_sites.len() {
                self.extra_sites.resize_with(index + 1, Vec::new);
            }
            let extra = &mut self.extra_sites[index];
            for &(offset, site) in sites {
                let key = (base + offset) as u32;
                if extra.last().is_none_or(|&(last, _)| key > last) {
                    extra.push((key, site));
                } else {
                    let at = extra.partition_point(|&(existing, _)| existing < key);
                    extra.insert(at, (key, site));
                }
            }
            return;
        }
        let chunk = &mut self.sites[index];
        let prev_len = chunk.len();
        // Doubling would leave up to half of a table of several megabytes
        // unused. A quarter still copies each site a bounded number of times.
        if chunk.capacity() - prev_len < sites.len() {
            chunk.reserve_exact(sites.len().max(prev_len / 4));
        }
        chunk.extend(
            sites
                .iter()
                .map(|&(offset, site)| ((base + offset) as u32, site)),
        );
        let suffix = &mut chunk[prev_len..];
        if !suffix.is_sorted_by_key(|&(at, _)| at) {
            suffix.sort_unstable_by_key(|&(at, _)| at);
        }
    }

    fn append_split(&mut self, hot: usize, cold: usize, hot_bytes: usize, sites: &[(usize, Site)]) {
        if sites.is_empty() {
            return;
        }
        let hot_off = hot - self.start;
        let cold_off = cold - self.start;
        let index = hot_off / CHUNK;
        debug_assert_eq!(cold_off / CHUNK, index);
        if index >= self.sites.len() {
            self.sites.resize_with(index + 1, Vec::new);
        }
        if index >= self.extra_sites.len() {
            self.extra_sites.resize_with(index + 1, Vec::new);
        }
        let hot_chunk = &mut self.sites[index];
        let extra_chunk = &mut self.extra_sites[index];
        for &(orig, mut site) in sites {
            let in_cold = orig >= hot_bytes;
            let pc_off = if in_cold {
                cold_off + (orig - hot_bytes)
            } else {
                hot_off + orig
            };
            if site.resume != 0 {
                let target = (orig as isize + site.resume as isize) as usize;
                let target_off = if target < hot_bytes {
                    hot_off + target
                } else {
                    cold_off + (target - hot_bytes)
                };
                site.resume = (target_off as isize - pc_off as isize) as i32;
            }
            let key = pc_off as u32;
            if !in_cold && hot_chunk.last().is_none_or(|&(last, _)| key > last) {
                if hot_chunk.capacity() == hot_chunk.len() {
                    hot_chunk.reserve_exact(1.max(hot_chunk.len() / 4));
                }
                hot_chunk.push((key, site));
            } else if extra_chunk.last().is_none_or(|&(last, _)| key > last) {
                extra_chunk.push((key, site));
            } else {
                let at = extra_chunk.partition_point(|&(existing, _)| existing < key);
                extra_chunk.insert(at, (key, site));
            }
        }
    }

    pub(super) fn site(&self, pc: usize) -> Option<Site> {
        let offset = pc.checked_sub(self.start)?;
        let index = offset / CHUNK;
        let key = offset as u32;
        if let Some(chunk) = self.sites.get(index)
            && let Ok(i) = chunk.binary_search_by_key(&key, |&(at, _)| at)
        {
            return Some(chunk[i].1);
        }
        let extra = self.extra_sites.get(index)?;
        let i = extra.binary_search_by_key(&key, |&(at, _)| at).ok()?;
        Some(extra[i].1)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Active {
    None,
    Owner(*const Faults),
    Worker(*const WorkerFaults<'static>),
}

thread_local! {
    /// The `Faults` of the code this thread is running, or null.
    pub(super) static ACTIVE: Cell<Active> = const { Cell::new(Active::None) };
}

impl FaultCapture {
    pub(super) fn record(
        &self,
        site: Site,
        pc: usize,
        address: usize,
        stub: usize,
        snapshot: &adv_cpu_core::execution_abi::HostContextSnapshot,
    ) -> usize {
        self.registers.set(runtime::FaultRegisters {
            simd: std::array::from_fn(|n| snapshot.simd[8 + n]),
            temps: [snapshot.gpr[7], snapshot.gpr[8]],
        });
        self.pc.set(pc);
        self.address.set(address);
        let second = site.pair_second.is_some_and(|(_, split)| {
            (address as u64) >= snapshot.gpr[17].wrapping_add_signed(i64::from(split))
        });
        self.second_lane.set(second);
        if site.resume != 0 {
            // The unit publishes its cached x87 state, then faults.
            pc.wrapping_add_signed(site.resume as isize)
        } else {
            stub
        }
    }

    pub(super) fn recover(&self, cpu: &mut CpuState, site: Site) {
        let registers = self.registers.get();
        recover(cpu, site, registers.temps);
        cpu.commit_pairs();
        for (n, bytes) in registers.simd.into_iter().enumerate() {
            if site.simd_dirty & (1 << n) == 0 {
                continue;
            }
            if n < 8 {
                let value = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                cpu.mmx[n] = value;
                cpu.x87.regs[n] = adv_cpu_core::X87Register::from_parts(value, 0xffff);
            } else {
                cpu.xmm[n - 8] = bytes;
            }
        }
    }
}

/// Runs in signal context: no allocation, no locks.
pub(super) unsafe fn on_fault(
    pc: usize,
    address: usize,
    snapshot: &adv_cpu_core::execution_abi::HostContextSnapshot,
) -> usize {
    ACTIVE
        .try_with(|slot| {
            let faults = match slot.get() {
                Active::None => return 0,
                Active::Worker(faults) => {
                    // SAFETY: the worker keeps its private capture and unit
                    // side table alive while its entry is active on this thread.
                    let faults = unsafe { &*faults };
                    return faults.record(pc, address, snapshot);
                }
                Active::Owner(faults) => faults,
            };
            // SAFETY: `run` keeps the pointee alive and unmodified, apart
            // from the fault capture cells, until it clears the slot.
            let faults = unsafe { &*faults };
            if !(faults.start..faults.end.get()).contains(&pc) {
                return 0;
            }
            if (faults.guard.0..faults.guard.1).contains(&address) {
                // A shadow push overflowed: empty the stack and retry it.
                // SAFETY: the runtime outlives the run, and translated code
                // is stopped here.
                unsafe { faults.resume.write(pc as u64) };
                return faults.reset;
            }
            let Some(site) = faults.site(pc) else {
                return 0;
            };
            faults
                .capture
                .record(site, pc, address, faults.stub, snapshot)
        })
        .unwrap_or(0)
}

pub(super) struct WorkerFaults<'a> {
    pub(super) code: &'a WorkerCode,
    pub(super) stub: usize,
    pub(super) capture: &'a FaultCapture,
}

impl WorkerFaults<'_> {
    pub(super) fn record(
        &self,
        pc: usize,
        address: usize,
        snapshot: &adv_cpu_core::execution_abi::HostContextSnapshot,
    ) -> usize {
        if !(self.code.entry..self.code.end).contains(&pc) {
            return 0;
        }
        site_at(&self.code.sites, pc).map_or(0, |site| {
            self.capture.record(site, pc, address, self.stub, snapshot)
        })
    }
}

/// Rebuilds the x86 flags at a fault site, where the exit stub assumed
/// subtraction sense and canonical PF/AF sources.
pub(super) fn recover(cpu: &mut CpuState, site: Site, temps: [u64; 2]) {
    cpu.eip = site.eip;
    let regs = cpu.regs;
    let value = |operand| match operand {
        Operand::Guest(index) => regs[usize::from(index)],
        Operand::Temp(index) => temps[usize::from(index)] as u32,
        Operand::Imm(value) => value,
    };
    if let Some(result) = site.nz {
        let result = value(result);
        cpu.eflags = cpu.eflags & !0xc0 | u32::from(result == 0) << 6 | (result >> 24 & 0x80);
    }
    if let Some(overflow) = site.overflow.evaluate(value) {
        cpu.eflags = cpu.eflags & !0x800 | u32::from(overflow) << 11;
    }
    match site.carry.evaluate(value) {
        Some(cf) => cpu.eflags = cpu.eflags & !1 | u32::from(cf),
        None if site.sense == Sense::Addition => cpu.eflags ^= 1,
        None => {}
    }
    if let Some((parity, adjust)) = site.recipe.evaluate(value) {
        let pf = u32::from((parity as u8).count_ones().is_multiple_of(2));
        cpu.eflags = cpu.eflags & !0x04 | pf << 2;
        if let Some(adjust) = adjust {
            cpu.eflags = cpu.eflags & !0x10 | adjust & 0x10;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_site(eip: u32) -> Site {
        Site {
            eip,
            refund: 0,
            sense: Sense::Subtraction,
            carry: crate::translate::Carry::Host,
            recipe: crate::translate::Recipe::Canonical,
            nz: None,
            overflow: crate::translate::lower::flags::Overflow::Host,
            checked: false,
            simd_dirty: 0,
            resume: 0,
            opt_record: None,
            pair_second: None,
        }
    }

    fn place_test_unit<R>(code: &mut CodeStore<R>, eip: u32) -> usize {
        let entry = code
            .install_unit(
                eip,
                &[b(4); 2],
                &[(0, dummy_site(eip))],
                1,
                &[],
                Default::default(),
            )
            .unwrap();
        code.set_tier1(eip, entry, false, None);
        entry.unit
    }

    // spec: A64-CTL-4, A64-CTL-6
    #[test]
    fn relinking_a_surviving_backedge_rearms_its_sensor() {
        let mut native = crate::native::Native::with_lease(0, 2 * CHUNK, 2 * CHUNK).unwrap();
        let code = &mut native.code;
        let head = 0x1000;
        let target = place_test_unit(code, head);
        assert!(code.grow_chunk());
        let mut words = [b(4); runtime::BACK_END / 4];
        let load = crate::encode::ldr_literal(
            Reg::new(3),
            (runtime::BACK_COUNTER - runtime::BACK_COUNT) as i32,
        );
        words[runtime::BACK_COUNT / 4] = load;
        let point = code.cache.append(&words).unwrap();
        code.back_points.insert(point, load);
        code.patch_link(head, point, target, true, false);
        code.stop_counting(head);
        code.repoint_resident_edges(head, None, false, false);
        assert_eq!(code.cache.word(point), branch(point, target));
        assert_eq!(
            code.cache.word(point + runtime::BACK_COUNT),
            b(runtime::SENSOR_BYTES as i32)
        );
        native.reclaim_chunk();
        let code = &mut native.code;
        let target = place_test_unit(code, head);
        code.patch_link(head, point, target, true, false);
        assert_eq!(code.cache.word(point), b(runtime::BACK_COUNT as i32));
        assert_eq!(code.cache.word(point + runtime::BACK_COUNT), load);
    }

    // spec: A64-CTL-4, A64-CTL-9
    #[test]
    fn a_point_linked_twice_gets_its_first_word_back_after_a_recycled_chunk() {
        let mut native = crate::native::Native::with_lease(0, 2 * CHUNK, 2 * CHUNK).unwrap();
        let code = &mut native.code;
        place_test_unit(code, 1);
        assert!(code.grow_chunk());
        let target = place_test_unit(code, 2);
        let point = place_test_unit(code, 3);
        let original = code.cache.word(point);
        code.patch_link(2, point, target, false, false);
        code.patch_link(2, point, target, false, false);
        native.reclaim_chunk();
        let code = &mut native.code;
        assert_eq!(code.cache.word(point), branch(point, target));
        assert!(code.invalidate_unit(2));
        assert_eq!(code.cache.word(point), original);
        assert!(code.links.is_empty());
    }

    // spec: A64-CTL-4, A64-MEM-10
    #[test]
    fn recycling_a_lower_chunk_leaves_higher_indexes_in_place() {
        let mut native = crate::native::Native::with_lease(0, 2 * CHUNK, 2 * CHUNK).unwrap();
        let code = &mut native.code;
        let first = place_test_unit(code, 1);
        assert!(code.grow_chunk());
        let second = place_test_unit(code, 2);
        let sites = code.faults.sites[1].as_ptr();
        let placed = code.chunks[1].placed.as_ptr();
        native.reclaim_chunk();
        let code = &mut native.code;
        assert!(code.placement(first).is_none());
        assert!(code.faults.site(first).is_none());
        for eip in 3..100 {
            let pc = place_test_unit(code, eip);
            assert_eq!(code.placement(pc + 4), Some((pc, eip)));
            assert_eq!(code.faults.site(pc).unwrap().eip, eip);
        }
        assert_eq!(code.faults.sites[1].as_ptr(), sites);
        assert_eq!(code.chunks[1].placed.as_ptr(), placed);
        assert_eq!(code.placement(second), Some((second, 2)));
        assert_eq!(code.faults.site(second).unwrap().eip, 2);
    }

    // spec: A64-CTL-4
    #[test]
    fn emitted_bytes_exclude_chunk_gaps_and_count_reused_space() {
        let mut native = crate::native::Native::with_lease(0, 2 * CHUNK, 2 * CHUNK).unwrap();
        let code = &mut native.code;
        let first = place_test_unit(code, 1);
        let before = code.cache.emitted();
        assert!(code.grow_chunk());
        place_test_unit(code, 2);
        assert_eq!(code.cache.emitted() - before, 8);
        let before = code.cache.emitted();
        native.reclaim_chunk();
        let code = &mut native.code;
        assert_eq!(place_test_unit(code, 3), first);
        code.cache.patch(first, b(8));
        assert_eq!(code.cache.emitted() - before, 8);
    }

    // spec: A64-CTL-1, A64-CTL-4, A64-CTL-6, A64-MEM-10
    #[test]
    fn cross_domain_call_returns_and_reclamation_unlinks_both_directions() {
        use crate::encode::{
            Size::{W, X},
            mov, movz, ret,
        };
        use crate::native::Native;
        let len = DOMAIN + CHUNK;
        let mut native = Native::with_lease(0, len, len).unwrap();
        let code = &mut native.code;
        let callee = 0x1000;
        let caller = 0x2000;
        let target = code
            .install_unit(
                callee,
                &[movz(W, Reg::new(0), 42, 0), ret(Reg::LR), b(4)],
                &[(0, dummy_site(callee))],
                1,
                &[],
                Default::default(),
            )
            .unwrap();
        code.set_tier1(callee, target, false, None);
        code.pages_by_unit.insert(callee, vec![callee]);
        code.pages.insert(callee, vec![(callee, 1)]);
        code.publish_indirect(callee, target.unit);
        assert!(code.chunks[0].reserve(&mut code.cache, 0, 1));
        for _ in 0..DOMAIN / CHUNK {
            assert!(code.grow_chunk());
        }
        assert_eq!(code.local_stubs().exit, code.stubs.exit + DOMAIN);
        let saved = Reg::new(8);
        let body = [mov(X, saved, Reg::LR), bl(4), ret(saved)];
        assert!(code.chunks[code.current].reserve(&mut code.cache, 12, 1));
        let source = code
            .install_unit(
                caller,
                &body,
                &[(0, dummy_site(caller))],
                1,
                &[],
                Default::default(),
            )
            .unwrap();
        code.set_tier1(caller, source, false, None);
        let point = source.unit + 4;
        code.patch_link(callee, point, target.unit, false, false);
        code.patch_link(caller, target.unit + 8, source.unit, false, false);
        code.sync();
        let slot = code.chunks[code.current].slots[&point] + code.cache.base();
        assert_eq!(code.cache.word(point), bl(displacement(point, slot)));
        // SAFETY: the synthetic leaf and its caller obey AAPCS64 and are synchronized.
        let call: extern "C" fn() -> u32 = unsafe { std::mem::transmute(source.unit) };
        assert_eq!(call(), 42);
        let generation = code.generation;
        let shadow = native.shadow_generation.clone();
        native.reclaim_chunk();
        let code = &mut native.code;
        assert_eq!(code.generation, generation + 1);
        assert!(!Arc::ptr_eq(&shadow, &native.shadow_generation));
        assert!(code.tier1(callee).is_none());
        assert!(code.tier1(caller).is_some());
        assert!(code.pages.is_empty() && code.pages_by_unit.is_empty());
        assert!(code.faults.site(target.unit).is_none());
        assert_eq!(code.faults.site(source.unit).unwrap().eip, caller);
        assert_eq!(code.cache.word(point), bl(4));
        assert!(code.links.is_empty());
        assert_eq!(code.table[runtime::table_slot(callee)], EMPTY);
        let new = code
            .cache
            .append(&[movz(W, Reg::new(0), 7, 0), ret(Reg::LR)])
            .unwrap();
        assert_eq!(new, target.unit);
        let before = code.cache.emitted();
        code.patch_link(callee, point, new, false, false);
        assert_eq!(code.cache.emitted(), before);
        code.sync();
        assert_eq!(call(), 7);
    }

    // spec: A64-CTL-1
    #[test]
    fn branch_offsets_cross_the_signed_low_word_boundary() {
        assert_eq!(branch(0x0001_7fff_fffc, 0x0001_8000_0004), b(8));
        assert_eq!(branch(0x0001_8000_0004, 0x0001_7fff_fffc), b(-8));
        // Architectural ADRP pages are 4 KiB even on 16 KiB hosts.
        let words = veneer(0x0001_7fff_fffc, 0x0001_8000_1120);
        assert_eq!(words[0], 0xd000_0011);
        assert_eq!(
            words[1],
            add_imm(Size::X, Reg::new(17), Reg::new(17), 0x120, false)
        );
        assert_eq!(words[2], br(Reg::new(17)));
    }

    // spec: A64-MEM-10
    #[test]
    fn faults_append_keeps_sorted_order_on_out_of_order_suffix() {
        let mut faults = Faults {
            start: 0x10000,
            end: Cell::new(0x20000),
            sites: Vec::new(),
            extra_sites: Vec::new(),
            stub: 0,
            capture: FaultCapture::default(),
            guard: (0, 0),
            reset: 0,
            resume: std::ptr::null_mut(),
        };
        faults.append(0x10000, &[]);
        assert!(faults.sites.is_empty());

        // Ascending prefix.
        faults.append(0x10000, &[(0, dummy_site(0x1)), (16, dummy_site(0x2))]);
        // Out-of-order suffix strictly beyond prev_max (uses suffix-only sort).
        faults.append(
            0x10100,
            &[
                (24, dummy_site(0x3)),
                (4, dummy_site(0x4)),
                (12, dummy_site(0x5)),
            ],
        );
        assert!(faults.sites[0].is_sorted_by_key(|&(at, _)| at));
        assert_eq!(faults.site(0x10104).unwrap().eip, 0x4);
        assert_eq!(faults.site(0x1010c).unwrap().eip, 0x5);
        assert_eq!(faults.site(0x10118).unwrap().eip, 0x3);

        // Interleaving suffix whose minimum precedes prev_max (triggers full sort).
        faults.append(0x10000, &[(8, dummy_site(0x6)), (4, dummy_site(0x7))]);
        assert!(faults.sites[0].is_sorted_by_key(|&(at, _)| at));
        for (pc, expected) in [
            (0x10000, 0x1),
            (0x10004, 0x7),
            (0x10008, 0x6),
            (0x10010, 0x2),
            (0x10104, 0x4),
            (0x1010c, 0x5),
            (0x10118, 0x3),
        ] {
            assert_eq!(faults.site(pc).unwrap().eip, expected);
        }
    }

    // spec: A64-CTL-1, A64-CTL-4, A64-MEM-10
    #[test]
    fn tier1_split_sub_arena_relocates_cross_split_code_sites_and_reclaims_cleanly() {
        use crate::asm::Asm;
        use crate::encode::{Size::W, movz, ret};
        use crate::jit_map::{Mark, Part};
        use crate::native::Native;

        let mut native = Native::with_lease(0, 2 * CHUNK, 2 * CHUNK).unwrap();
        let code = &mut native.code;
        let stubs_exit = code.local_stubs().exit;
        let empty_unit = Unit::default();

        let build = |hot_ret: u16, cold_ret: u16, eip: u32| {
            let mut asm = Asm::new();
            let hot_site = asm.label();
            let hot_exit = asm.label();
            let cold_entry = asm.label();
            let cold_fault = asm.label();
            asm.bind(hot_site);
            asm.tbz(true, Reg::new(0), 0, cold_entry);
            asm.emit(movz(W, Reg::new(0), hot_ret, 0));
            asm.bind(hot_exit);
            asm.emit(ret(Reg::LR));
            let hot_end = asm.words().len();
            let hot_bytes = hot_end * 4;

            asm.bind(cold_entry);
            asm.adr(Reg::new(1), hot_site);
            asm.emit(movz(W, Reg::new(0), cold_ret, 0));
            asm.b(hot_exit);
            asm.bind(cold_fault);
            let far_idx = asm.words().len();
            asm.emit(b(0));
            let cold_fault_off = asm.position(cold_fault);
            let cold_entry_off = asm.position(cold_entry);
            let words = asm.finish();

            let mut hot_s = dummy_site(eip);
            hot_s.resume = cold_fault_off as i32;
            let cold_s = dummy_site(eip + 1);
            let sites = vec![(0usize, hot_s), (cold_entry_off, cold_s)];
            let marks = vec![
                Mark {
                    offset: 0,
                    eip,
                    part: Part::Body,
                },
                Mark {
                    offset: hot_bytes as u32,
                    eip,
                    part: Part::Cold,
                },
            ];
            (words, hot_end, vec![(far_idx, stubs_exit)], sites, marks)
        };

        let (mut w1, hot1, far1, sites1, marks1) = build(11, 22, 0x401000);
        let (mut w2, hot2, far2, sites2, marks2) = build(33, 44, 0x402000);
        let mut p1 = crate::translate::lower::Tier1Placement {
            words: &mut w1,
            hot_end: hot1,
            far: &far1,
            sites: &sites1,
            marks: &marks1,
            retired: 2,
            version: VersionLayout {
                body: 0,
                miss: Some(hot1 * 4),
            },
            links: &[],
            internal_links: &[],
            table_positions: &[],
            uses_permissions: false,
            far_overflow: false,
        };
        let e1 = code
            .place_tier1(
                0x401000,
                &mut p1,
                &empty_unit,
                Key::default(),
                false,
                ArenaKind::Cold,
                |_| (0, 0),
            )
            .expect("first split unit");
        code.set_tier1(0x401000, e1, false, None);

        let mut p2 = crate::translate::lower::Tier1Placement {
            words: &mut w2,
            hot_end: hot2,
            far: &far2,
            sites: &sites2,
            marks: &marks2,
            retired: 2,
            version: VersionLayout {
                body: 0,
                miss: Some(hot2 * 4),
            },
            links: &[],
            internal_links: &[],
            table_positions: &[],
            uses_permissions: false,
            far_overflow: false,
        };
        let e2 = code
            .place_tier1(
                0x402000,
                &mut p2,
                &empty_unit,
                Key::default(),
                false,
                ArenaKind::Cold,
                |_| (0, 0),
            )
            .expect("second split unit");
        code.set_tier1(0x402000, e2, false, None);
        code.sync();

        // Hot bodies pack contiguously upward; cold pads pack downward in the sub-arena.
        assert_eq!(e2.unit, e1.unit + hot1 * 4);
        let c1 = e1.miss.expect("cold miss address for unit 1");
        let c2 = e2.miss.expect("cold miss address for unit 2");
        assert!(c1 > e2.unit + hot2 * 4);
        assert!(c2 < c1);
        assert!(c1 + (w1.len() - hot1) * 4 - e1.unit <= HOT_COLD_ARENA_TBZ);

        // Execute both hot and cold paths natively to verify cross-split tbz/adr/b.
        // SAFETY: synthetic units obey AAPCS64 and are icache-synced.
        let f1: extern "C" fn(u64) -> u32 = unsafe { std::mem::transmute(e1.unit) };
        let f2: extern "C" fn(u64) -> u32 = unsafe { std::mem::transmute(e2.unit) };
        assert_eq!(f1(0), 11);
        assert_eq!(f1(1), 22);
        assert_eq!(f2(0), 33);
        assert_eq!(f2(1), 44);

        // Verify far branch in cold was re-patched to `stubs_exit`.
        let far_pc = c1 + (far1[0].0 - hot1) * 4;
        assert_eq!(code.cache.word(far_pc), branch(far_pc, stubs_exit));

        // Verify fault sites (monotonic hot + cold in extra_sites) and adjusted resume.
        assert!(code.faults.sites[0].is_sorted_by_key(|&(at, _)| at));
        let s1_hot = code.faults.site(e1.unit).expect("hot site 1");
        assert_eq!(s1_hot.eip, 0x401000);
        assert_eq!(
            e1.unit.wrapping_add_signed(s1_hot.resume as isize),
            far_pc,
            "cross-split x87 fault resume offset must target cold handler"
        );
        assert_eq!(code.faults.site(c1).expect("cold site 1").eip, 0x401001);
        assert_eq!(code.faults.site(c2).expect("cold site 2").eip, 0x402001);

        // Verify placement() resolves both hot and cold PCs to each unit's hot start.
        assert_eq!(code.placement(e1.unit), Some((e1.unit, 0x401000)));
        assert_eq!(code.placement(c1), Some((e1.unit, 0x401000)));
        assert_eq!(code.placement(e2.unit), Some((e2.unit, 0x402000)));
        assert_eq!(code.placement(c2), Some((e2.unit, 0x402000)));

        // Grow and reclaim chunk 0: all split sites and placements clear cleanly.
        assert!(code.grow_chunk());
        native.reclaim_chunk();
        let code = &mut native.code;
        assert!(code.faults.site(e1.unit).is_none());
        assert!(code.faults.site(c1).is_none());
        assert!(code.placement(e1.unit).is_none());
        assert!(code.placement(c1).is_none());
    }
}
