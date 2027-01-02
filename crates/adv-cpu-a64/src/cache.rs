//! Executable storage for translated code (A64-CTL-1, A64-CTL-2).
//!
//! Each owner leases a contiguous range from the host process code pool,
//! split by the store into local branch domains. Code is
//! never writable and executable through the same mapping at once:
//!
//! - Linux and Android map one memfd twice, a read-write view the
//!   translator writes and a read-execute view the CPU runs.
//! - macOS uses one `MAP_JIT` range and flips the calling thread between
//!   writing and executing with `pthread_jit_write_protect_np`.
//!
//! The owner retires a full chunk before rewinding its allocation cursor.
//!
//! Writes only record what changed; `sync` makes it visible to instruction
//! fetch, once per batch, before the owner runs translated code again. An
//! `ic ivau` sequence costs about the same for one line as for a unit, so
//! one sync per batch instead of one per unit or patch.

use adv_cpu_core::code_pool::{CodeLease, CodePool};
mod backend;
pub(crate) mod links;
use std::collections::VecDeque;
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Process-wide monotonic counter bumped whenever any `CodeCache` synchronizes
/// dirty ranges (A64-CTL-3), so shared worker threads only run `isb` once per
/// published code update across all caches.
static SYNC_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_sync_generation() -> u64 {
    SYNC_GENERATION.fetch_add(1, Ordering::Release) + 1
}

pub const MAX_LEN: usize = 512 << 20;
pub(crate) const DOMAIN: usize = 128 << 20;
pub(crate) const CHUNK: usize = 8 << 20;

/// Default paired hot/cold sub-arena size (512 KiB).
///
/// Within each sub-arena, hot code grows upward from the start and cold code
/// grows downward from the end, so every hot↔cold distance is strictly less
/// than `HOT_COLD_ARENA` (< 512 KiB) — safely within AArch64's ±1 MiB reach
/// for `b.cond`, `cbz`, `cbnz`, `adr`, and `ldr` (literal).
#[cfg_attr(not(test), allow(dead_code))]
pub const HOT_COLD_ARENA: usize = 512 << 10;

/// 16 KiB page alignment for newly opened `Hot` sub-arenas so a 1 MiB hot
/// working set packs into at most 64 Apple Silicon iTLB pages without straddling.
const HOT_PAGE_ALIGN: usize = 16 << 10;

/// Maximum sub-arena span that also keeps AArch64 `tbz`/`tbnz` (±32 KiB) in
/// range without branch widening.
#[cfg_attr(not(test), allow(dead_code))]
pub const HOT_COLD_ARENA_TBZ: usize = 32 << 10;

/// Executable addresses returned by `CodeCache`'s paired hot/cold allocation
/// methods.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitPlacement {
    /// Executable address of the hot section (grows upward in the sub-arena).
    pub hot: usize,
    /// Executable address of the cold section (grows downward in the sub-arena,
    /// or `hot + hot_bytes` when `cold` is empty or placed contiguously).
    pub cold: usize,
}

/// Selects which bounded split sub-arena receives a placement.
///
/// `Cold` holds initial Tier-1 translations (including boot-only code);
/// `Hot` holds promoted/compacted steady-state units in a separate dense
/// sub-arena so hot code stays packed in minimal L1i / iTLB pages.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArenaKind {
    Cold,
    Hot,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
struct SubArena {
    start: usize,
    end: usize,
    hot: usize,
    cold: usize,
}

/// Keeps the calling thread's JIT mapping writable across a batch of writes.
pub(crate) use backend::write_batch;

/// A fresh resident worker enters the shared code in execute mode.
#[cfg(native)]
pub(crate) fn execution_thread() {
    backend::writable(false);
}

pub struct CodeCache {
    /// Where the translator writes.
    write: NonNull<u8>,
    /// Where the CPU executes; equal to `write` on macOS.
    exec: NonNull<u8>,
    len: usize,
    max_len: usize,
    used: usize,
    /// End of the current allocation area, below reserved veneers.
    limit: usize,
    /// Earlier chunks may remain live above the allocation cursor.
    high: usize,
    /// Bytes of new code issued over all cursor moves and generations.
    emitted: usize,
    /// Oldest first. Materialized only when the lease fills.
    order: VecDeque<usize>,
    storage: Storage,
    /// Writes not yet synchronized, as offset and length.
    dirty: Vec<(usize, usize)>,
    /// Monotonic generation updated after every icache synchronization (A64-CTL-3).
    sync_generation: u64,
    /// Active bounded sub-arena for cold Tier-1 placements where hot code grows
    /// upward and cold code grows downward (`arena.end <= self.used <= self.limit`).
    arena: Option<SubArena>,
    /// Dedicated bounded sub-arena for hot promoted/compacted placements, kept
    /// physically disjoint from cold Tier-1 allocations.
    hot_arena: Option<SubArena>,
}

/// Sort and coalesce overlapping or nearby dirty ranges (within one 128-byte
/// cache line) so macOS/iOS issue far fewer `sys_icache_invalidate` FFI +
/// barrier calls. Every merged span stays strictly within `0..self.len`.
fn coalesce_dirty(dirty: &mut Vec<(usize, usize)>) {
    if dirty.len() <= 1 {
        return;
    }
    const MERGE_GAP: usize = 128;
    dirty.sort_unstable_by_key(|&(start, _)| start);
    let mut out = 0usize;
    for i in 1..dirty.len() {
        let (next_start, next_len) = dirty[i];
        let (cur_start, cur_len) = &mut dirty[out];
        let cur_end = *cur_start + *cur_len;
        let next_end = next_start + next_len;
        if next_start <= cur_end.saturating_add(MERGE_GAP) {
            if next_end > cur_end {
                *cur_len = next_end - *cur_start;
            }
        } else {
            out += 1;
            dirty[out] = (next_start, next_len);
        }
    }
    dirty.truncate(out + 1);
}

impl CodeCache {
    #[cfg(test)]
    pub fn new(len: usize) -> Result<Self, String> {
        Self::with_limit(len, len, len)
    }

    /// Leases an initial `initial` bytes from the prepared pool that may grow
    /// up to `max_len` bytes in place or on safe-point relocation. Non-strict
    /// hosts that overflow the pool map `fallback_len` bytes directly.
    pub fn with_limit(initial: usize, max_len: usize, fallback_len: usize) -> Result<Self, String> {
        let page = page_size()?;
        if initial == 0
            || initial > max_len
            || max_len > MAX_LEN
            || fallback_len == 0
            || fallback_len > MAX_LEN
            || !initial.is_multiple_of(page)
            || !max_len.is_multiple_of(page)
            || !fallback_len.is_multiple_of(page)
        {
            return Err(format!(
                "bad code cache length initial={initial:#x} max={max_len:#x} fallback={fallback_len:#x}"
            ));
        }
        let pool = prepared_pool()?;
        let allocation = lease(&pool.ranges, initial, max_len, strict_pool());
        let (write, exec, storage, max_len) = match allocation {
            Some(lease) => {
                let offset = lease.range().start;
                // SAFETY: this disjoint lease stays inside the process-lifetime pool.
                unsafe {
                    (
                        NonNull::new_unchecked(pool.mapping.write.as_ptr().add(offset)),
                        NonNull::new_unchecked(pool.mapping.exec.as_ptr().add(offset)),
                        Storage::Lease(lease),
                        max_len,
                    )
                }
            }
            None if !strict_pool() => {
                let mapping =
                    backend::Mapping::new(fallback_len).map_err(backend::MapError::into_string)?;
                (
                    mapping.write,
                    mapping.exec,
                    Storage::Own(mapping),
                    fallback_len,
                )
            }
            None => return Err("prepared A64 code pool exhausted".into()),
        };
        let len = match &storage {
            Storage::Lease(lease) => lease.range().len(),
            Storage::Own(_) => fallback_len,
        };
        Ok(Self {
            write,
            exec,
            len,
            max_len,
            used: 0,
            high: 0,
            emitted: 0,
            order: VecDeque::new(),
            limit: max_len,
            storage,
            dirty: Vec::new(),
            sync_generation: next_sync_generation(),
            arena: None,
            hot_arena: None,
        })
    }

    /// Executable address of the next appended word.
    pub fn next(&self) -> usize {
        self.exec.as_ptr() as usize + self.used
    }

    pub fn used(&self) -> usize {
        self.used
    }

    pub fn emitted(&self) -> usize {
        self.emitted
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Monotonic generation of the last completed instruction-cache sync.
    pub fn sync_generation(&self) -> u64 {
        self.sync_generation
    }

    /// Ensures at least `bytes` remain free, extending the pool lease in place
    /// when adjacent free space is available.
    pub fn ensure(&mut self, bytes: usize) -> bool {
        if self.used + bytes > self.limit {
            return false;
        }
        let free = self.len - self.used;
        if bytes <= free {
            return true;
        }
        self.grow(bytes - free)
    }

    /// Ensure a unit and its local veneers fit in one branch domain.
    pub fn ensure_in_domain(&mut self, bytes: usize, domain: usize) -> bool {
        let tail = domain - self.used % domain;
        let skip = if tail < bytes { tail } else { 0 };
        if !self.ensure(skip + bytes) {
            return false;
        }
        if skip != 0 {
            self.arena = None;
        }
        // Skipping unused space must not cap growth at the current lease.
        self.used += skip;
        true
    }

    pub fn base(&self) -> usize {
        self.exec.as_ptr() as usize
    }

    pub fn end(&self) -> usize {
        self.base() + self.high
    }

    pub fn extend_to(&mut self, end: usize) -> bool {
        end <= self.len || self.grow(end - self.len)
    }

    pub fn chunk_range(&self, index: usize) -> Range<usize> {
        let start = index * CHUNK;
        start..(start + CHUNK).min(self.len)
    }

    /// A neighbor can exit while we are recycling. Resume appending above
    /// the last live chunk before considering a move to another lease.
    pub fn resume_growth(&mut self, bytes: usize) -> bool {
        let tail = CHUNK - self.high % CHUNK;
        let next = self.high + if tail < bytes { tail } else { 0 };
        if self.order.is_empty() || !self.extend_to(next + bytes) {
            return false;
        }
        self.used = next;
        self.limit = self.max_len;
        self.arena = None;
        self.hot_arena = None;
        true
    }

    /// New chunks are appended in address order, even after a previous
    /// rollover. The owner unlinks the victim before selecting it for reuse.
    pub fn reclaim_index(&mut self, count: usize) -> usize {
        self.order.extend(self.order.len()..count);
        let index = self.order.pop_front().unwrap();
        self.order.push_back(index);
        index
    }

    /// The store has retired this range or just leased it.
    pub fn select(&mut self, start: usize, end: usize) {
        assert!(start < end && end <= self.len);
        self.used = start;
        self.limit = end;
        self.arena = None;
        self.hot_arena = None;
    }

    /// Each patchable cross-domain edge can claim its own tail slot.
    pub fn reserve_tail(&mut self, bytes: usize, tail: usize) -> bool {
        if !self.ensure(bytes + tail) {
            return false;
        }
        self.limit -= tail;
        true
    }

    pub fn emit_at(&mut self, offset: usize, words: &[u32]) {
        let bytes = words.len() * 4;
        assert!(offset + bytes <= self.len);
        self.store(offset, words);
        self.mark(offset, bytes);
        self.high = self.high.max(offset + bytes);
        self.emitted += bytes;
    }

    fn grow(&mut self, min_extra: usize) -> bool {
        let Storage::Lease(lease) = &mut self.storage else {
            return false;
        };
        let headroom = self.max_len.saturating_sub(self.len);
        if headroom < min_extra {
            return false;
        }
        let want_extra = self.len.max(min_extra).min(headroom);
        let granted = lease.extend(want_extra, min_extra);
        if granted == 0 {
            return false;
        }
        self.len += granted;
        true
    }

    /// Atomically relocates a cleared pool lease to a strictly larger range (up
    /// to `want_len`, capped at `max_len`) in the same prepared pool, returning
    /// the new executable base address. Leaves the cache unchanged if no larger
    /// range is available.
    pub fn relocate(&mut self, want_len: usize) -> Option<usize> {
        let Storage::Lease(lease) = &mut self.storage else {
            return None;
        };
        let target = want_len.min(self.max_len);
        if target <= self.len {
            return None;
        }
        let pool = prepared_pool().ok()?;
        if !lease.relocate(target) {
            return None;
        }
        let offset = lease.range().start;
        // SAFETY: the relocated lease stays inside the process-lifetime pool
        // and is disjoint from every other live lease.
        unsafe {
            self.write = NonNull::new_unchecked(pool.mapping.write.as_ptr().add(offset));
            self.exec = NonNull::new_unchecked(pool.mapping.exec.as_ptr().add(offset));
        }
        self.len = lease.range().len();
        self.used = 0;
        self.high = 0;
        self.order.clear();
        self.limit = self.max_len;
        self.dirty.clear();
        self.arena = None;
        self.hot_arena = None;
        Some(self.exec.as_ptr() as usize)
    }

    /// Appends `words` and returns their executable address, or `None` when
    /// they do not fit.
    pub fn append(&mut self, words: &[u32]) -> Option<usize> {
        let bytes = words.len() * 4;
        if !self.ensure(bytes) {
            return None;
        }
        if let Some(arena) = self.arena
            && self.used + bytes > (arena.start / CHUNK + 1) * CHUNK
        {
            self.arena = None;
        }
        let address = self.next();
        self.emit_at(self.used, words);
        self.used += bytes;
        Some(address)
    }

    fn arena_slot(&self, kind: ArenaKind) -> Option<SubArena> {
        match kind {
            ArenaKind::Cold => self.arena,
            ArenaKind::Hot => self.hot_arena,
        }
    }

    fn arena_slot_mut(&mut self, kind: ArenaKind) -> &mut Option<SubArena> {
        match kind {
            ArenaKind::Cold => &mut self.arena,
            ArenaKind::Hot => &mut self.hot_arena,
        }
    }

    /// Free bytes remaining inside the currently open cold hot/cold sub-arena,
    /// if any.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn split_arena_remaining(&self) -> usize {
        self.split_arena_remaining_for(ArenaKind::Cold)
    }

    fn hot_arena_in_branch_domain(&self, arena: SubArena) -> bool {
        let cur_domain = self.used.saturating_sub(1) / DOMAIN;
        arena.start / DOMAIN == cur_domain
    }

    /// Free bytes remaining inside the currently open `kind` sub-arena, if any
    /// and still valid within the active limit/domain.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn split_arena_remaining_for(&self, kind: ArenaKind) -> usize {
        let Some(arena) = self.arena_slot(kind) else {
            return 0;
        };
        if arena.end > self.limit {
            return 0;
        }
        match kind {
            ArenaKind::Cold if self.used > (arena.start / CHUNK + 1) * CHUNK => return 0,
            ArenaKind::Hot if !self.hot_arena_in_branch_domain(arena) => return 0,
            _ => {}
        }
        arena.cold.saturating_sub(arena.hot)
    }

    /// Domain/chunk index owning the active `kind` sub-arena, if any.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn split_arena_chunk(&self, kind: ArenaKind, domain: usize) -> Option<usize> {
        let arena = self.arena_slot(kind)?;
        if arena.end > self.limit {
            return None;
        }
        match kind {
            ArenaKind::Cold if self.used > (arena.start / domain + 1) * domain => return None,
            ArenaKind::Hot if !self.hot_arena_in_branch_domain(arena) => return None,
            _ => {}
        }
        Some(arena.start / domain)
    }

    /// Conservative byte-offset bounds `[lo, hi]` where the next
    /// `ArenaKind::Hot` placement in the current branch domain may land.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn hot_arena_target_bounds(&self) -> (usize, usize) {
        if let Some(arena) = self.hot_arena
            && arena.end <= self.limit
            && self.hot_arena_in_branch_domain(arena)
        {
            return (arena.hot, arena.end);
        }
        let lo = self.used;
        let hi = ((self.used / CHUNK) + 2).saturating_mul(CHUNK);
        (lo, hi)
    }

    /// Closes the active `kind` sub-arena so the next split allocation opens a
    /// fresh sub-arena at the current cursor.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn close_split_arena(&mut self, kind: ArenaKind) {
        *self.arena_slot_mut(kind) = None;
    }

    /// Executable byte range currently occupied by the active `kind` sub-arena,
    /// for diagnostics and tests.
    #[cfg(test)]
    pub fn split_arena_range(&self, kind: ArenaKind) -> Option<Range<usize>> {
        let arena = self.arena_slot(kind)?;
        let base = self.base();
        Some(base + arena.start..base + arena.end)
    }

    /// Reserves paired hot and cold ranges inside the current chunk/limit
    /// (`[used, limit)`), keeping hot↔cold distance strictly `< max_span` when
    /// `hot_bytes + cold_bytes <= max_span`. Oversized units fall back cleanly
    /// to contiguous placement.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserve_split(
        &mut self,
        hot_bytes: usize,
        cold_bytes: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        self.reserve_split_core(
            ArenaKind::Cold,
            hot_bytes,
            cold_bytes,
            CHUNK,
            max_span,
            false,
            0,
        )
    }

    /// Reserves paired hot and cold ranges within one `domain`-byte chunk
    /// (typically `CHUNK = 8 MiB`), advancing to the next `domain` and growing
    /// the lease in place when needed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserve_split_in_domain(
        &mut self,
        hot_bytes: usize,
        cold_bytes: usize,
        domain: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        self.reserve_split_in_arena(ArenaKind::Cold, hot_bytes, cold_bytes, domain, max_span)
    }

    /// Reserves paired hot and cold ranges in the selected `kind` sub-arena
    /// within one `domain`-byte chunk, advancing to the next `domain` and
    /// growing the lease in place when needed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserve_split_in_arena(
        &mut self,
        kind: ArenaKind,
        hot_bytes: usize,
        cold_bytes: usize,
        domain: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        self.reserve_split_core(kind, hot_bytes, cold_bytes, domain, max_span, true, 0)
    }

    /// Atomically reserves paired hot/cold ranges and `tail` bytes from
    /// `self.limit` (for downward veneer slots in the current chunk).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserve_split_with_tail(
        &mut self,
        hot_bytes: usize,
        cold_bytes: usize,
        tail: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        self.reserve_split_in_arena_with_tail(
            ArenaKind::Cold,
            hot_bytes,
            cold_bytes,
            tail,
            max_span,
        )
    }

    /// Atomically reserves paired hot/cold ranges in the selected `kind`
    /// sub-arena and `tail` bytes from `self.limit`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserve_split_in_arena_with_tail(
        &mut self,
        kind: ArenaKind,
        hot_bytes: usize,
        cold_bytes: usize,
        tail: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        self.reserve_split_core(kind, hot_bytes, cold_bytes, CHUNK, max_span, false, tail)
    }

    /// Ensures the dedicated `Hot` sub-arena in the current chunk has at least
    /// `max_bytes` of contiguous free space and reserves `tail` bytes from
    /// `self.limit` (for downward veneers), returning the executable start
    /// address without advancing the hot cursor yet.
    ///
    /// Pair with [`CodeCache::commit_hot`] using the exact emitted words
    /// (`words.len() * 4 <= max_bytes`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn prepare_hot_with_tail(
        &mut self,
        max_bytes: usize,
        tail: usize,
        max_span: usize,
    ) -> Option<usize> {
        assert!(max_bytes.is_multiple_of(4));
        assert!(max_span >= 4 && max_span.is_multiple_of(4));
        if max_bytes == 0 || max_bytes > max_span {
            return None;
        }
        if let Some(arena) = self.hot_arena {
            let arena_domain_end = (arena.start / CHUNK + 1) * CHUNK;
            let free = arena.cold - arena.hot;
            if self.used <= arena_domain_end && arena.end <= self.limit && free >= max_bytes {
                if tail != 0 {
                    if !self.ensure(tail) {
                        return None;
                    }
                    self.limit -= tail;
                }
                return Some(self.base() + arena.hot);
            }
        }
        let domain_end = (self.used / CHUNK + 1) * CHUNK;
        let cur_cap = domain_end.min(self.limit);
        let cur_avail = cur_cap.saturating_sub(self.used.saturating_add(tail));
        if cur_avail < max_bytes {
            return None;
        }
        let align_pad = if max_span >= HOT_PAGE_ALIGN {
            let pad = (HOT_PAGE_ALIGN - (self.used % HOT_PAGE_ALIGN)) % HOT_PAGE_ALIGN;
            if cur_avail >= pad.saturating_add(max_bytes) {
                pad
            } else {
                0
            }
        } else {
            0
        };
        let max_arena = (cur_avail - align_pad).min(max_span) & !3;
        let mut arena_size = max_arena;
        if !self.ensure(align_pad.checked_add(arena_size)?.checked_add(tail)?) {
            if !self.ensure(align_pad.checked_add(max_bytes)?.checked_add(tail)?) {
                return None;
            }
            let avail_in_lease = self.len.saturating_sub(self.used + align_pad + tail);
            arena_size = avail_in_lease.min(arena_size) & !3;
            debug_assert!(arena_size >= max_bytes);
        }
        self.limit -= tail;
        let start = self.used + align_pad;
        let end = start + arena_size;
        self.used = end;
        self.hot_arena = Some(SubArena {
            start,
            end,
            hot: start,
            cold: end,
        });
        Some(self.base() + start)
    }

    /// Writes `words` at the address returned by [`CodeCache::prepare_hot_with_tail`]
    /// and advances the dedicated `Hot` sub-arena cursor by the exact written
    /// byte length.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn commit_hot(&mut self, address: usize, words: &[u32]) {
        let bytes = words.len() * 4;
        let offset = address
            .checked_sub(self.base())
            .expect("hot commit address inside the cache");
        let arena = self.hot_arena.as_mut().expect("active hot sub-arena");
        assert_eq!(offset, arena.hot, "hot commit matches active hot cursor");
        assert!(
            arena.hot + bytes <= arena.cold,
            "hot commit fits within hot sub-arena"
        );
        arena.hot += bytes;
        if !words.is_empty() {
            self.emit_at(offset, words);
        }
    }

    /// Writes `hot` and `cold` words into a previously reserved
    /// [`SplitPlacement`], updating `high`, `emitted`, and dirty ranges under a
    /// single W^X write batch.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write_split(&mut self, placement: SplitPlacement, hot: &[u32], cold: &[u32]) {
        let base = self.base();
        let _batch = write_batch();
        if !hot.is_empty() {
            let offset = placement
                .hot
                .checked_sub(base)
                .expect("split hot address inside the cache");
            self.emit_at(offset, hot);
        }
        if !cold.is_empty() {
            let offset = placement
                .cold
                .checked_sub(base)
                .expect("split cold address inside the cache");
            self.emit_at(offset, cold);
        }
    }

    /// Reserves and writes paired `hot` and `cold` words using the default
    /// `HOT_COLD_ARENA` (512 KiB) sub-arena span within the current chunk/limit.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn append_split(&mut self, hot: &[u32], cold: &[u32]) -> Option<SplitPlacement> {
        let placement = self.reserve_split(hot.len() * 4, cold.len() * 4, HOT_COLD_ARENA)?;
        self.write_split(placement, hot, cold);
        Some(placement)
    }

    /// Reserves and writes paired `hot` and `cold` words within a `domain`-byte
    /// chunk, advancing across `domain` boundaries and growing the lease in
    /// place when needed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn append_split_in_domain(
        &mut self,
        hot: &[u32],
        cold: &[u32],
        domain: usize,
        max_span: usize,
    ) -> Option<SplitPlacement> {
        let placement =
            self.reserve_split_in_domain(hot.len() * 4, cold.len() * 4, domain, max_span)?;
        self.write_split(placement, hot, cold);
        Some(placement)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    fn reserve_split_core(
        &mut self,
        kind: ArenaKind,
        hot_bytes: usize,
        cold_bytes: usize,
        domain: usize,
        max_span: usize,
        advance_domain: bool,
        tail: usize,
    ) -> Option<SplitPlacement> {
        assert!(hot_bytes.is_multiple_of(4) && cold_bytes.is_multiple_of(4));
        assert!(max_span >= 4 && max_span.is_multiple_of(4));
        assert!(domain >= 4 && domain.is_multiple_of(4));
        let total = hot_bytes.checked_add(cold_bytes)?;
        if total == 0 {
            if tail != 0 {
                if !self.ensure(tail) {
                    return None;
                }
                self.limit -= tail;
            }
            let addr = self.next();
            return Some(SplitPlacement {
                hot: addr,
                cold: addr,
            });
        }

        let alloc_from_arena = |arena: &mut SubArena, base: usize| -> SplitPlacement {
            let hot_off = arena.hot;
            arena.hot += hot_bytes;
            let cold_off = if cold_bytes == 0 {
                hot_off + hot_bytes
            } else {
                arena.cold -= cold_bytes;
                arena.cold
            };
            SplitPlacement {
                hot: base + hot_off,
                cold: base + cold_off,
            }
        };

        // Fast path: reuse the active `kind` sub-arena when it fits `total` and
        // keeps hot↔cold within `max_span`. `Hot` sub-arenas survive `self.used`
        // advancing into later cold chunks (when `tail == 0`) so promoted and
        // compacted units stay densely packed in minimal iTLB/L1i pages.
        if total <= max_span
            && let Some(arena) = self.arena_slot(kind)
        {
            let arena_domain_end = (arena.start / domain + 1) * domain;
            let domain_ok = match kind {
                ArenaKind::Cold => self.used <= arena_domain_end,
                ArenaKind::Hot => {
                    self.hot_arena_in_branch_domain(arena)
                        && (tail == 0 || self.used <= arena_domain_end)
                }
            };
            let free = arena.cold - arena.hot;
            let span_ok = cold_bytes == 0 || free <= max_span;
            if domain_ok && arena.end <= self.limit && free >= total && span_ok {
                if tail != 0 {
                    if !self.ensure(tail) {
                        return None;
                    }
                    self.limit -= tail;
                }
                let base = self.base();
                let placement = alloc_from_arena(self.arena_slot_mut(kind).as_mut().unwrap(), base);
                return Some(placement);
            }
        }

        // Oversized unit: cannot fit inside a `max_span` sub-arena; place
        // contiguously without disturbing any still-valid active sub-arena.
        if total > max_span {
            let need = total.checked_add(tail)?;
            if advance_domain {
                let rem = domain - self.used % domain;
                let skip = if rem < need { rem } else { 0 };
                if !self.ensure(skip.checked_add(need)?) {
                    return None;
                }
                if skip != 0
                    || self
                        .arena
                        .is_some_and(|a| self.used + total > (a.start / domain + 1) * domain)
                {
                    self.arena = None;
                }
                self.used += skip;
            } else {
                let rem = domain - self.used % domain;
                if rem < total || !self.ensure(need) {
                    return None;
                }
            }
            self.limit -= tail;
            let hot_off = self.used;
            self.used += total;
            let base = self.base();
            return Some(SplitPlacement {
                hot: base + hot_off,
                cold: base + hot_off + hot_bytes,
            });
        }

        // Open a new bounded sub-arena inside a single `domain`.
        let domain_end = (self.used / domain + 1) * domain;
        let cur_cap = domain_end.min(self.limit);
        let cur_avail = cur_cap.saturating_sub(self.used.saturating_add(tail));
        let (skip, max_arena) = if cur_avail >= total {
            let align_pad = if kind == ArenaKind::Hot && max_span >= HOT_PAGE_ALIGN {
                let pad = (HOT_PAGE_ALIGN - (self.used % HOT_PAGE_ALIGN)) % HOT_PAGE_ALIGN;
                if cur_avail >= pad.saturating_add(total) {
                    pad
                } else {
                    0
                }
            } else {
                0
            };
            (align_pad, (cur_avail - align_pad).min(max_span) & !3)
        } else if advance_domain {
            let skip = domain_end - self.used;
            let next_end = domain_end.saturating_add(domain).min(self.limit);
            let next_avail = next_end.saturating_sub(domain_end.saturating_add(tail));
            if next_avail < total {
                return None;
            }
            (skip, next_avail.min(max_span) & !3)
        } else {
            return None;
        };

        let mut arena_size = max_arena;
        if !self.ensure(skip.checked_add(arena_size)?.checked_add(tail)?) {
            if !self.ensure(skip.checked_add(total)?.checked_add(tail)?) {
                return None;
            }
            let avail_in_lease = self.len.saturating_sub(self.used + skip + tail);
            arena_size = avail_in_lease.min(arena_size) & !3;
            debug_assert!(arena_size >= total);
        }

        self.limit -= tail;
        if skip != 0 && self.used + skip >= domain_end {
            self.arena = None;
        }
        self.used += skip;
        let start = self.used;
        let end = start + arena_size;
        self.used = end;
        let mut arena = SubArena {
            start,
            end,
            hot: start,
            cold: end,
        };
        let base = self.base();
        let placement = alloc_from_arena(&mut arena, base);
        *self.arena_slot_mut(kind) = Some(arena);
        Some(placement)
    }

    /// Rewrites one word that is already in the cache.
    pub fn patch(&mut self, address: usize, word: u32) {
        let offset = address
            .checked_sub(self.exec.as_ptr() as usize)
            .filter(|&offset| offset + 4 <= self.high && offset.is_multiple_of(4))
            .expect("patch inside the cache");
        self.store(offset, &[word]);
        self.mark(offset, 4);
    }

    fn mark(&mut self, offset: usize, len: usize) {
        match self.dirty.last_mut() {
            Some((start, dirty)) if *start + *dirty == offset => *dirty += len,
            _ => self.dirty.push((offset, len)),
        }
    }

    /// The word at `address`, which must be inside the cache.
    pub fn word(&self, address: usize) -> u32 {
        let offset = address
            .checked_sub(self.exec.as_ptr() as usize)
            .filter(|&offset| offset + 4 <= self.high && offset.is_multiple_of(4))
            .expect("word inside the cache");
        // SAFETY: inside the live, readable write view.
        unsafe { self.write.as_ptr().add(offset).cast::<u32>().read() }
    }

    /// Makes every write since the last sync visible to instruction fetch.
    pub fn sync(&mut self) {
        if self.dirty.is_empty() {
            return;
        }
        coalesce_dirty(&mut self.dirty);
        // SAFETY: every range is inside the live mapping.
        unsafe { backend::synchronize(self.write.as_ptr(), self.exec.as_ptr(), &self.dirty) };
        self.dirty.clear();
        self.sync_generation = next_sync_generation();
    }

    /// Forgets everything after the first `keep` bytes.
    pub fn truncate(&mut self, keep: usize) {
        assert!(keep <= self.used);
        self.used = keep;
        self.high = keep;
        self.order.clear();
        self.limit = self.max_len;
        self.arena = None;
        self.hot_arena = None;
        // Later appends reuse the space and are synchronized themselves.
        self.dirty.retain(|&(start, _)| start < keep);
    }

    fn store(&mut self, offset: usize, words: &[u32]) {
        let len = words.len() * 4;
        backend::writable(true);
        // SAFETY: `offset + len` is inside the mapping, which this cache owns,
        // and the write view is writable while `writable(true)` holds.
        unsafe {
            std::ptr::copy_nonoverlapping(
                words.as_ptr().cast::<u8>(),
                self.write.as_ptr().add(offset),
                len,
            );
        }
        backend::writable(false);
    }
}

#[cfg_attr(not(test), allow(dead_code))]
const fn sign_extend(value: u32, bits: u32) -> i32 {
    let shift = 32 - bits;
    ((value << shift) as i32) >> shift
}

#[cfg_attr(not(test), allow(dead_code))]
const fn in_signed_bits(value: isize, bits: u32) -> bool {
    let limit = 1isize << (bits - 1);
    value >= -limit && value < limit
}

/// Relocates a single AArch64 PC-relative instruction when a contiguous
/// `[hot..., cold...]` unit of `total_bytes` (split at `hot_bytes`) has its
/// cold section shifted by `cold_delta` bytes (`placement.cold - (placement.hot + hot_bytes)`).
///
/// - Branches/references staying inside `hot` or inside `cold`, and hot-to-external
///   branches, are returned unchanged.
/// - Hot-to-cold references shift by `+cold_delta`.
/// - Cold-to-hot and cold-to-external references shift by `-cold_delta`.
/// - Returns `None` if the relocated displacement would overflow the instruction's
///   immediate field (e.g. a cross-split `tbz`/`tbnz` beyond ±32 KiB).
#[cfg_attr(not(test), allow(dead_code))]
pub fn relocate_split_word(
    word: u32,
    offset_bytes: usize,
    hot_bytes: usize,
    total_bytes: usize,
    cold_delta: isize,
) -> Option<u32> {
    if cold_delta == 0 {
        return Some(word);
    }
    enum Kind {
        Imm26,
        Imm19,
        Imm14,
        Adr,
    }
    let (kind, disp_bytes) =
        if (word & 0xfc00_0000) == 0x1400_0000 || (word & 0xfc00_0000) == 0x9400_0000 {
            (
                Kind::Imm26,
                sign_extend(word & 0x03ff_ffff, 26) as isize * 4,
            )
        } else if (word & 0xff00_0010) == 0x5400_0000
            || (word & 0x7e00_0000) == 0x3400_0000
            || ((word & 0x3b00_0000) == 0x1800_0000 && (word & 0xc400_0000) != 0xc400_0000)
        {
            (
                Kind::Imm19,
                sign_extend((word >> 5) & 0x7_ffff, 19) as isize * 4,
            )
        } else if (word & 0x7e00_0000) == 0x3600_0000 {
            (
                Kind::Imm14,
                sign_extend((word >> 5) & 0x3fff, 14) as isize * 4,
            )
        } else if (word & 0x9f00_0000) == 0x1000_0000 {
            let imm21 = ((word >> 29) & 3) | (((word >> 5) & 0x7_ffff) << 2);
            (Kind::Adr, sign_extend(imm21, 21) as isize)
        } else {
            return Some(word);
        };

    let in_cold = offset_bytes >= hot_bytes;
    let target = offset_bytes as isize + disp_bytes;
    let target_in_cold = target >= hot_bytes as isize && target <= total_bytes as isize;
    let new_disp = match (in_cold, target_in_cold) {
        (false, true) => disp_bytes + cold_delta,
        (true, false) => disp_bytes - cold_delta,
        _ => return Some(word),
    };

    match kind {
        Kind::Imm26 => {
            if new_disp % 4 != 0 || !in_signed_bits(new_disp / 4, 26) {
                return None;
            }
            Some((word & 0xfc00_0000) | ((new_disp / 4) as u32 & 0x03ff_ffff))
        }
        Kind::Imm19 => {
            if new_disp % 4 != 0 || !in_signed_bits(new_disp / 4, 19) {
                return None;
            }
            Some((word & 0xff00_001f) | (((new_disp / 4) as u32 & 0x7_ffff) << 5))
        }
        Kind::Imm14 => {
            if new_disp % 4 != 0 || !in_signed_bits(new_disp / 4, 14) {
                return None;
            }
            Some((word & 0xfff8_001f) | (((new_disp / 4) as u32 & 0x3fff) << 5))
        }
        Kind::Adr => {
            if !in_signed_bits(new_disp, 21) {
                return None;
            }
            let imm = new_disp as u32;
            Some((word & 0x9f00_001f) | ((imm & 3) << 29) | (((imm >> 2) & 0x7_ffff) << 5))
        }
    }
}

/// Returns `true` if any `tbz`/`tbnz` instruction crosses between `hot` and
/// `cold` (in either direction), limiting split separation to `±32 KiB`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn has_cross_split_tbz(hot: &[u32], cold: &[u32]) -> bool {
    if cold.is_empty() {
        return false;
    }
    let hot_bytes = hot.len() * 4;
    let total_bytes = hot_bytes + cold.len() * 4;
    for (i, &word) in hot.iter().enumerate() {
        if (word & 0x7e00_0000) == 0x3600_0000 {
            let disp_bytes = sign_extend((word >> 5) & 0x3fff, 14) as isize * 4;
            let target = (i * 4) as isize + disp_bytes;
            if target >= hot_bytes as isize && target <= total_bytes as isize {
                return true;
            }
        }
    }
    for (i, &word) in cold.iter().enumerate() {
        if (word & 0x7e00_0000) == 0x3600_0000 {
            let disp_bytes = sign_extend((word >> 5) & 0x3fff, 14) as isize * 4;
            let target = (hot_bytes + i * 4) as isize + disp_bytes;
            if target >= 0 && target < hot_bytes as isize {
                return true;
            }
        }
    }
    false
}

/// Relocates PC-relative instructions across `hot` and `cold` when `cold` is
/// shifted by `cold_delta` bytes relative to contiguous placement.
///
/// `cold_data_ranges` lists byte ranges relative to the start of `cold`
/// containing non-instruction literals (such as 64-bit address pools or switch
/// tables) that must not be decoded or rewritten. Returns `false` without
/// mutating `hot` or `cold` if any instruction would overflow its reach.
#[cfg_attr(not(test), allow(dead_code))]
pub fn relocate_split_code(
    hot: &mut [u32],
    cold: &mut [u32],
    cold_delta: isize,
    cold_data_ranges: &[Range<usize>],
) -> bool {
    if cold_delta == 0 || cold.is_empty() {
        return true;
    }
    let hot_bytes = hot.len() * 4;
    let total_bytes = hot_bytes + cold.len() * 4;
    let is_data = |cold_off: usize| cold_data_ranges.iter().any(|r| r.contains(&cold_off));

    // Validate all instructions before mutating so failure leaves buffers intact.
    for (i, &word) in hot.iter().enumerate() {
        if relocate_split_word(word, i * 4, hot_bytes, total_bytes, cold_delta).is_none() {
            return false;
        }
    }
    for (i, &word) in cold.iter().enumerate() {
        let cold_off = i * 4;
        if !is_data(cold_off)
            && relocate_split_word(
                word,
                hot_bytes + cold_off,
                hot_bytes,
                total_bytes,
                cold_delta,
            )
            .is_none()
        {
            return false;
        }
    }

    for (i, word) in hot.iter_mut().enumerate() {
        *word = relocate_split_word(*word, i * 4, hot_bytes, total_bytes, cold_delta).unwrap();
    }
    for (i, word) in cold.iter_mut().enumerate() {
        let cold_off = i * 4;
        if !is_data(cold_off) {
            *word = relocate_split_word(
                *word,
                hot_bytes + cold_off,
                hot_bytes,
                total_bytes,
                cold_delta,
            )
            .unwrap();
        }
    }
    true
}

/// Owned by one cache; an own mapping unmaps when the cache drops.
enum Storage {
    Lease(#[allow(dead_code)] CodeLease),
    Own(#[allow(dead_code)] backend::Mapping),
}

/// Strict hosts halve the request down to `MIN_LEASE` before giving up:
/// a smaller cache only resets more often, while Tier 0 is far slower.
/// When a strict pool itself is tiny (`<= 16 MiB`), cap the initial lease at
/// `MIN_LEASE` so a second concurrent guest process (e.g. launcher + game)
/// still gets JIT instead of falling back to Tier 0; a lone guest can still
/// extend in place into the rest of the pool.
const MIN_LEASE: usize = 4 << 20;
fn lease(pool: &CodePool, len: usize, max_len: usize, strict: bool) -> Option<CodeLease> {
    let mut want = if strict && pool.capacity() <= 2 * CHUNK {
        len.min(MIN_LEASE)
    } else {
        len
    };
    loop {
        if let Some(lease) = pool.lease_growing(want, max_len.min(DOMAIN)) {
            return Some(lease);
        }
        if !strict || want <= MIN_LEASE || !(want / 2).is_multiple_of(pool.alignment()) {
            return None;
        }
        want /= 2;
    }
}

/// Only iOS cannot map executable memory after preparation. Other hosts map
/// an exhausted pool's overflow separately, as before the pool existed.
fn strict_pool() -> bool {
    cfg!(target_os = "ios") || cfg!(test) && std::env::var_os("ADV_POOL_EXHAUSTION_CHILD").is_some()
}

/// Call before creating guest machines; on iOS, while the JIT debugger is
/// attached, which this preparation then detaches.
/// The pool is fixed after this first preparation; mapping failure is retained.
pub fn prepare_code_pool() -> Result<(), String> {
    prepared_pool().map(|_| ())
}

/// iOS: prepares the pool at once when a JIT debugger is already attached,
/// as one that launched the app is. `None` leaves the pool untouched for a
/// debugger that attaches later.
#[cfg(target_os = "ios")]
pub fn prepare_code_pool_if_debugged() -> Option<Result<(), String>> {
    backend::debugged().then(prepare_code_pool)
}

/// iOS: waits up to `timeout` for the JIT debugger (StikDebug) to attach,
/// then prepares the pool and lets it detach (IOS-JIT-1). Until one comes,
/// guests run Tier 0 and a later request may wait again.
#[cfg(target_os = "ios")]
pub fn prepare_code_pool_after_attach(timeout: std::time::Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    while !backend::debugged() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    prepare_code_pool()
}

/// iOS: the pool's outcome once prepared; `None` while it waits for JIT.
#[cfg(target_os = "ios")]
pub fn code_pool_state() -> Option<Result<(), String>> {
    POOL.get()
        .map(|pool| pool.as_ref().map(|_| ()).map_err(Clone::clone))
}

struct PreparedPool {
    ranges: CodePool,
    mapping: backend::Mapping,
}

// SAFETY: the mapping lives for the host process. Leases exclude overlapping
// writes; MAP_JIT permission toggles affect only the writing thread.
unsafe impl Send for PreparedPool {}
unsafe impl Sync for PreparedPool {}

static POOL: OnceLock<Result<PreparedPool, String>> = OnceLock::new();

#[cfg(any(test, target_os = "ios"))]
use crate::CodePoolSnapshot;

#[cfg(target_os = "ios")]
static POOL_SNAPSHOT: OnceLock<CodePoolSnapshot> = OnceLock::new();

/// Read the allocator's sample only once the pool outcome is published.
#[cfg(target_os = "ios")]
pub fn code_pool_snapshot() -> Option<CodePoolSnapshot> {
    POOL.get()?;
    POOL_SNAPSHOT.get().cloned()
}

/// Adaptive iOS code-pool tiers in MiB, all exact multiples of `CHUNK` (8 MiB),
/// tried from largest to smallest within observed VA and TXM memory headroom.
#[cfg(any(test, target_os = "ios"))]
const IOS_POOL_TIERS_MIB: [usize; 10] = [512, 384, 256, 128, 96, 64, 48, 32, 16, 8];

/// Conservative ceiling used when VA bounds or TXM process memory headroom
/// cannot be observed (for example, `os_proc_available_memory()` returning 0
/// in a non-app extension process).
#[cfg(any(test, target_os = "ios"))]
const UNKNOWN_HEADROOM_CAP: u64 = 32 << 20;

#[cfg(any(test, target_os = "ios"))]
impl CodePoolSnapshot {
    #[cfg(test)]
    fn new(jumbo_va: bool, txm_mode: bool, available_va: u64, memory: u64) -> Self {
        Self::from_probe(
            jumbo_va,
            txm_mode,
            Some((available_va, available_va / 2)),
            (memory != 0).then_some(memory),
        )
    }

    pub(crate) fn from_probe(
        jumbo_va: bool,
        txm_mode: bool,
        va: Option<(u64, u64)>,
        memory: Option<u64>,
    ) -> Self {
        // Both aliases consume VA. Limited maps cap at 128 MiB while leaving
        // at least 128 MiB (or half of free VA when below 256 MiB) for the
        // rest of the process. Jumbo maps scale above 128 MiB only while
        // leaving 4 GiB VA free for later views, and never drop below the
        // limited-map budget for the same free VA.
        let va_cap = match va {
            Some((available_va, dual_view_va)) => {
                let limited_va_cap = (available_va.saturating_sub(128 << 20) / 2)
                    .max(available_va / 4)
                    .min(128 << 20);
                let cap = if jumbo_va {
                    (available_va.saturating_sub(4 << 30) / 2).max(limited_va_cap)
                } else {
                    limited_va_cap
                };
                cap.min(dual_view_va)
            }
            None => UNKNOWN_HEADROOM_CAP,
        };
        // TXM touches every page immediately. Spend at most a quarter of
        // remaining memory and leave at least 128 MiB for the player; when
        // available memory cannot be queried (e.g. an app extension process),
        // fall back to a conservative cap instead of rejecting all tiers.
        let txm_cap = txm_mode.then(|| match memory {
            Some(memory) => (memory / 4).min(memory.saturating_sub(128 << 20)),
            None => UNKNOWN_HEADROOM_CAP,
        });
        Self {
            prepared_bytes: None,
            requested_mib: None,
            va_cap_bytes: va_cap as usize,
            txm_cap_bytes: txm_cap.map(|cap| cap as usize),
            available_memory_bytes: memory,
            jumbo_va,
            txm_mode,
            error: None,
        }
    }

    fn prepare<T>(
        &mut self,
        requested: Result<Option<usize>, String>,
        mut allocate: impl FnMut(usize) -> Result<T, backend::MapError>,
    ) -> Result<T, String> {
        let result = requested.and_then(|requested| {
            self.requested_mib = requested;
            // Compare in MiB before converting even an oversized override to bytes.
            let limit = self
                .va_cap_bytes
                .min(self.txm_cap_bytes.unwrap_or(usize::MAX))
                >> 20;
            if let Some(mib) = requested {
                if mib == 0 || mib > limit {
                    return Err("insufficient headroom for the iOS code pool".into());
                }
                let len = mib << 20;
                let pool = allocate(len).map_err(backend::MapError::into_string)?;
                self.prepared_bytes = Some(len);
                return Ok(pool);
            }
            let mut first_error: Option<String> = None;
            for mib in IOS_POOL_TIERS_MIB.into_iter().filter(|&mib| mib <= limit) {
                let len = mib << 20;
                match allocate(len) {
                    Ok(pool) => {
                        self.prepared_bytes = Some(len);
                        return Ok(pool);
                    }
                    Err(backend::MapError::Fatal(error)) => {
                        return Err(error);
                    }
                    Err(backend::MapError::Retryable(error)) => {
                        log::warn!(
                            "iOS code pool {mib} MiB allocation failed ({error}), stepping down"
                        );
                        first_error.get_or_insert(error);
                    }
                }
            }
            Err(first_error.unwrap_or_else(|| "insufficient headroom for the iOS code pool".into()))
        });
        self.error = result.as_ref().err().cloned();
        result
    }
}

fn requested_pool_mib() -> Result<Option<usize>, String> {
    match std::env::var("ADV_A64_CODE_POOL_MIB") {
        Ok(value) => value
            .parse()
            .map(Some)
            .map_err(|_| "invalid ADV_A64_CODE_POOL_MIB".into()),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err("invalid ADV_A64_CODE_POOL_MIB".into()),
    }
}

fn create_pool(len: usize) -> Result<PreparedPool, backend::MapError> {
    let page = page_size().map_err(backend::MapError::Fatal)?;
    let ranges = CodePool::new(len, page).map_err(backend::MapError::Fatal)?;
    let mapping = backend::Mapping::new(len)?;
    Ok(PreparedPool { ranges, mapping })
}

fn prepared_pool() -> Result<&'static PreparedPool, String> {
    // iOS: JIT may still be granted later, so its absence is not kept.
    #[cfg(target_os = "ios")]
    if POOL.get().is_none() && !backend::debugged() {
        return Err("JIT unavailable: no debugger is attached (launch through StikDebug)".into());
    }
    POOL.get_or_init(|| {
        let requested = requested_pool_mib();
        #[cfg(target_os = "ios")]
        {
            let mut snapshot = backend::pool_snapshot();
            let pool = snapshot.prepare(requested, create_pool);
            // Even a rejected override ends the universal script's session.
            backend::finish_preparation();
            POOL_SNAPSHOT.set(snapshot).unwrap();
            pool
        }
        #[cfg(not(target_os = "ios"))]
        {
            let len = requested?
                .unwrap_or(512)
                .checked_mul(1 << 20)
                .ok_or("A64 code pool size overflow")?;
            create_pool(len).map_err(backend::MapError::into_string)
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn page_size() -> Result<usize, String> {
    // SAFETY: sysconf only queries the host.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size)
        .ok()
        .filter(|&size| size != 0)
        .ok_or_else(|| "cannot determine host page size".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::encode::Size::W;
    use crate::encode::*;

    fn call(address: usize) -> u32 {
        // SAFETY: the code at `address` is a complete leaf function.
        let function: extern "C" fn() -> u32 = unsafe { std::mem::transmute(address) };
        function()
    }

    fn ios_pool_mib(
        jumbo: bool,
        txm: bool,
        va: u64,
        memory: u64,
        requested: Option<usize>,
    ) -> Option<usize> {
        CodePoolSnapshot::new(jumbo, txm, va, memory)
            .prepare(Ok(requested), Ok)
            .ok()
            .map(|len| len >> 20)
    }

    // spec: IOS-JIT-1, A64-CTL-13
    #[test]
    fn ios_pool_snapshot_records_the_allocator_inputs_and_outcome() {
        let mut snapshot = CodePoolSnapshot::new(true, true, (4096 + 768) << 20, 1024 << 20);
        let allocated = snapshot.prepare(Ok(None), Ok).unwrap();
        assert_eq!(allocated, 256 << 20);
        assert_eq!(
            snapshot,
            CodePoolSnapshot {
                prepared_bytes: Some(allocated),
                requested_mib: None,
                va_cap_bytes: 384 << 20,
                txm_cap_bytes: Some(256 << 20),
                available_memory_bytes: Some(1024 << 20),
                jumbo_va: true,
                txm_mode: true,
                error: None,
            }
        );

        let mut limited = CodePoolSnapshot::new(false, false, 512 << 20, 768 << 20);
        let error = limited
            .prepare(Ok(Some(64)), |len| {
                assert_eq!(len, 64 << 20);
                Err::<(), _>(backend::MapError::Retryable("mapping failed".into()))
            })
            .unwrap_err();
        assert_eq!(limited.va_cap_bytes, 128 << 20);
        assert_eq!(limited.txm_cap_bytes, None);
        assert_eq!(limited.requested_mib, Some(64));
        assert_eq!(limited.prepared_bytes, None);
        assert_eq!(limited.error, Some(error));
    }

    // spec: IOS-JIT-1, A64-CTL-13
    #[test]
    fn ios_pool_respects_address_space_and_txm_commit_cost() {
        let unlimited = u64::MAX;
        for txm in [false, true] {
            assert_eq!(
                ios_pool_mib(false, txm, unlimited, unlimited, None),
                Some(128)
            );
        }
        assert_eq!(ios_pool_mib(true, false, unlimited, 0, None), Some(512));
        for (tier, below) in [(512, 384), (384, 256), (256, 128)] {
            let va = (4096 + 2 * tier as u64) << 20;
            let memory = (4 * tier as u64) << 20;
            assert_eq!(ios_pool_mib(true, true, va, memory, None), Some(tier));
            assert_eq!(
                ios_pool_mib(true, true, va - 1, unlimited, None),
                Some(below)
            );
            assert_eq!(ios_pool_mib(true, false, va - 1, 0, None), Some(below));
            assert_eq!(
                ios_pool_mib(true, true, unlimited, memory - 1, None),
                Some(below)
            );
        }
        // Jumbo maps below the 4 GiB extra reserve still keep the limited-map VA budget.
        assert_eq!(ios_pool_mib(true, false, 2048 << 20, 0, None), Some(128));
        assert_eq!(ios_pool_mib(true, false, 256 << 20, 0, None), Some(64));

        // Low-memory TXM devices step down smoothly across smaller tiers while
        // preserving at least 128 MiB of available process memory.
        for (memory_mib, expected) in [
            (600, Some(128)),
            (512, Some(128)),
            (400, Some(96)),
            (320, Some(64)),
            (256, Some(64)),
            (200, Some(48)),
            (160, Some(32)),
            (144, Some(16)),
            (136, Some(8)),
            (135, None),
            (128, None),
        ] {
            assert_eq!(
                ios_pool_mib(true, true, unlimited, memory_mib << 20, None),
                expected,
                "txm memory={memory_mib} MiB"
            );
        }

        // Unknown TXM memory (os_proc_available_memory() == 0, e.g. extension process)
        // or failed task_info VA query falls back to the conservative 32 MiB cap.
        let mut unknown_mem =
            CodePoolSnapshot::from_probe(true, true, Some((unlimited, unlimited / 2)), None);
        assert_eq!(unknown_mem.available_memory_bytes, None);
        assert_eq!(unknown_mem.txm_cap_bytes, Some(32 << 20));
        assert_eq!(unknown_mem.prepare(Ok(None), Ok).unwrap(), 32 << 20);

        let mut unknown_va = CodePoolSnapshot::from_probe(false, false, None, Some(1024 << 20));
        assert_eq!(unknown_va.va_cap_bytes, 32 << 20);
        assert_eq!(unknown_va.prepare(Ok(None), Ok).unwrap(), 32 << 20);
    }

    // spec: IOS-JIT-1, A64-CTL-13
    #[test]
    fn ios_pool_limits_apply_to_configured_sizes_and_limited_maps() {
        let limited = |va, memory, requested| ios_pool_mib(false, true, va, memory, requested);
        for requested in [None, Some(128)] {
            assert_eq!(limited(384 << 20, 512 << 20, requested), Some(128));
        }
        // Just below 384 MiB free VA or 512 MiB memory steps down cleanly in adaptive mode,
        // while an explicit 128 MiB override is still rejected.
        assert_eq!(limited((384 << 20) - 1, u64::MAX, None), Some(96));
        assert_eq!(limited((384 << 20) - 1, u64::MAX, Some(128)), None);
        assert_eq!(limited(u64::MAX, (512 << 20) - 1, None), Some(96));
        assert_eq!(limited(u64::MAX, (512 << 20) - 1, Some(128)), None);

        // Limited maps keep full 128 MiB at >= 384 MiB free VA and step down cleanly to 8 MiB.
        for (va_mib, expected) in [
            (512, Some(128)),
            (384, Some(128)),
            (320, Some(96)),
            (256, Some(64)),
            (192, Some(48)),
            (128, Some(32)),
            (64, Some(16)),
            (32, Some(8)),
            (31, None),
        ] {
            assert_eq!(
                ios_pool_mib(false, false, va_mib << 20, 0, None),
                expected,
                "limited va={va_mib} MiB"
            );
        }

        for txm in [false, true] {
            for mib in [0, 129, usize::MAX] {
                assert_eq!(
                    ios_pool_mib(false, txm, u64::MAX, u64::MAX, Some(mib)),
                    None
                );
            }
            assert_eq!(
                ios_pool_mib(true, txm, (4096 + 384) << 20, u64::MAX, Some(193)),
                None
            );
        }
        assert_eq!(limited(256 << 20, 256 << 20, Some(64)), Some(64));
        assert_eq!(
            ios_pool_mib(true, true, u64::MAX, 768 << 20, Some(192)),
            Some(192)
        );
        assert_eq!(
            ios_pool_mib(true, true, u64::MAX, (768 << 20) - 1, Some(192)),
            None
        );
        assert_eq!(ios_pool_mib(true, false, u64::MAX, 0, Some(192)), Some(192));
    }

    // spec: IOS-JIT-1, A64-CTL-13
    #[test]
    fn ios_pool_respects_dual_view_contiguity_and_steps_down_on_mapping_failure() {
        // Fragmented VA: 1 GiB free total, but largest dual-view fit is 40 MiB -> picks 32 MiB.
        let mut fragmented = CodePoolSnapshot::from_probe(
            false,
            false,
            Some((1024 << 20, 40 << 20)),
            Some(1024 << 20),
        );
        assert_eq!(fragmented.va_cap_bytes, 40 << 20);
        assert_eq!(fragmented.prepare(Ok(None), Ok).unwrap(), 32 << 20);
        assert_eq!(fragmented.prepared_bytes, Some(32 << 20));
        assert_eq!(fragmented.error, None);

        // Adaptive allocation steps down if larger tiers fail to map or alias.
        let mut stepped = CodePoolSnapshot::new(false, false, 1024 << 20, 1024 << 20);
        let mut tried = Vec::new();
        let allocated = stepped
            .prepare(Ok(None), |len| {
                tried.push(len >> 20);
                if len > 64 << 20 {
                    Err(backend::MapError::Retryable(
                        "alias code region: kern_return 3".into(),
                    ))
                } else {
                    Ok(len)
                }
            })
            .unwrap();
        assert_eq!(tried, vec![128, 96, 64]);
        assert_eq!(allocated, 64 << 20);
        assert_eq!(stepped.prepared_bytes, Some(64 << 20));
        assert_eq!(stepped.error, None);

        // If every retryable tier fails, preserve the first (highest-tier) error.
        let mut exhausted = CodePoolSnapshot::new(false, false, 128 << 20, 1024 << 20);
        let mut exhausted_tries = Vec::new();
        let err = exhausted
            .prepare(Ok(None), |len| {
                let mib = len >> 20;
                exhausted_tries.push(mib);
                Err::<usize, _>(backend::MapError::Retryable(format!(
                    "JIT allocation failed for {mib} MiB"
                )))
            })
            .unwrap_err();
        assert_eq!(exhausted_tries, vec![32, 16, 8]);
        assert_eq!(err, "JIT allocation failed for 32 MiB");
        assert_eq!(
            exhausted.error.as_deref(),
            Some("JIT allocation failed for 32 MiB")
        );

        // Fatal debugger failures stop immediately without stepping down.
        let mut detached = CodePoolSnapshot::new(true, true, u64::MAX, 2048 << 20);
        let mut detached_tries = Vec::new();
        let error = detached
            .prepare(Ok(None), |len| {
                detached_tries.push(len >> 20);
                Err::<usize, _>(backend::MapError::Fatal(
                    "the debugger did not prepare an executable region".into(),
                ))
            })
            .unwrap_err();
        assert_eq!(detached_tries, vec![512]);
        assert_eq!(detached.prepared_bytes, None);
        assert_eq!(detached.error, Some(error));
    }

    // spec: A64-CTL-2
    #[test]
    fn appended_code_runs_and_patches_take_effect() {
        let mut cache = CodeCache::new(page_size().unwrap()).unwrap();
        let first = cache
            .append(&[movz(W, Reg::new(0), 42, 0), ret(Reg::LR)])
            .unwrap();
        cache.sync();
        assert_eq!(call(first), 42);
        cache.patch(first, movz(W, Reg::new(0), 7, 0));
        assert_eq!(cache.word(first), movz(W, Reg::new(0), 7, 0));
        cache.sync();
        assert_eq!(call(first), 7);
        let second = cache
            .append(&[movz(W, Reg::new(0), 9, 0), ret(Reg::LR)])
            .unwrap();
        assert_eq!(second, first + 8);
        cache.truncate(8);
        assert_eq!(cache.next(), second);
    }

    // spec: A64-CTL-13
    #[test]
    fn strict_pools_shrink_leases_before_giving_up() {
        let pool = CodePool::new(64 << 20, page_size().unwrap()).unwrap();
        assert_eq!(pool.capacity(), 64 << 20);
        let _held = pool.lease(58 << 20).unwrap();
        assert!(lease(&pool, 8 << 20, MAX_LEN, false).is_none());
        let small = lease(&pool, 8 << 20, MAX_LEN, true).unwrap();
        assert_eq!(small.range().len(), MIN_LEASE);
        assert!(lease(&pool, 8 << 20, MAX_LEN, true).is_none());

        // An 8 MiB strict pool caps initial leases to 4 MiB so two concurrent
        // guests both run JIT, while a lone guest can still extend to 8 MiB.
        let tiny = CodePool::new(8 << 20, page_size().unwrap()).unwrap();
        let mut first = lease(&tiny, CHUNK, MAX_LEN, true).unwrap();
        assert_eq!(first.range().len(), MIN_LEASE);
        let second = lease(&tiny, CHUNK, MAX_LEN, true).unwrap();
        assert_eq!(second.range().len(), MIN_LEASE);
        assert!(lease(&tiny, CHUNK, MAX_LEN, true).is_none());
        drop(second);
        assert_eq!(first.extend(MIN_LEASE, MIN_LEASE), MIN_LEASE);
        assert_eq!(first.range().len(), 8 << 20);
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn interleaved_processes_grow_without_moving_live_code() {
        let pool = CodePool::new(MAX_LEN, page_size().unwrap()).unwrap();
        let mut main = lease(&pool, CHUNK, MAX_LEN, true).unwrap();
        let base = main.range().start;
        assert_eq!(main.extend(3 * CHUNK, CHUNK), 3 * CHUNK);
        let mut child = lease(&pool, CHUNK, MAX_LEN, true).unwrap();
        let child_base = child.range().start;
        for extra in [4, 8, 16] {
            assert_eq!(main.extend(extra * CHUNK, CHUNK), extra * CHUNK);
            assert_eq!(child.extend(CHUNK, CHUNK), CHUNK);
        }
        assert_eq!(main.range().start, base);
        assert_eq!(child.range().start, child_base);
        let spare = pool.lease(DOMAIN).unwrap();
        drop((child, spare));
        assert_eq!(main.extend(MAX_LEN, CHUNK), MAX_LEN / 2);
    }

    // Tests requiring a particular neighbor or a fully exhausted pool must
    // not share the process-wide mapping with concurrent native tests.
    pub(crate) fn isolated_pool(test: &str) -> bool {
        if std::env::var_os("ADV_POOL_EXHAUSTION_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            let mut command =
                match std::env::var_os("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER") {
                    Some(runner) => {
                        let mut c = std::process::Command::new(runner);
                        c.arg(exe);
                        c
                    }
                    None => std::process::Command::new(exe),
                };
            let output = command
                .args(["--exact", test])
                .env("ADV_POOL_EXHAUSTION_CHILD", "1")
                .env("ADV_A64_CODE_POOL_MIB", "64")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return false;
        }
        true
    }

    // spec: A64-CTL-1, A64-CTL-13, A64-ISA-3
    #[test]
    fn pool_exhaustion_runs_tier_zero_without_new_mappings() {
        if !isolated_pool("cache::tests::pool_exhaustion_runs_tier_zero_without_new_mappings") {
            return;
        }
        let pool = prepared_pool().unwrap();
        let mut leases = Vec::new();
        while let Some(lease) = pool.ranges.lease(64 << 20) {
            leases.push(lease);
        }
        let mut executor = crate::Executor::new(0x10000, 0x10000).unwrap();
        assert!(executor.diagnostics().contains("code pool exhausted"));
        executor.protect(0x10000, 0x10000, 7).unwrap();
        // Authored integer instruction, not sample code.
        executor.write(0x10000, &[0x40]).unwrap();
        executor.state.eip = 0x10000;
        assert_eq!(
            executor.run(0x10001, 8).unwrap(),
            adv_cpu_core::RunOutcome::ReachedStop
        );
        assert_eq!(executor.state.regs[0], 1);
        assert_eq!(executor.stats.native_entries, 0);
        assert!(executor.stats.interpreter_instructions > 0);
        drop(executor);
        drop(leases);
        assert!(CodeCache::new(64 << 20).is_ok());
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn a_full_cache_refuses_more_code() {
        let page = page_size().unwrap();
        let mut cache = CodeCache::new(page).unwrap();
        assert!(cache.append(&vec![NOP; page / 4]).is_some());
        assert!(cache.append(&[NOP]).is_none());
        assert!(CodeCache::new(MAX_LEN + page).is_err());
        let start = cache.next() - page;
        cache.truncate(0);
        assert_eq!(cache.append(&[NOP]), Some(start));
        cache.sync();
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn growable_cache_extends_or_relocates_within_prepared_pool() {
        let page = page_size().unwrap();
        let mut cache = CodeCache::with_limit(page, 4 * page, page).unwrap();
        let first = cache.append(&vec![NOP; page / 4]).unwrap();
        assert_eq!(cache.len(), page);
        let code = [movz(W, Reg::new(0), 19, 0), ret(Reg::LR)];
        let entry = match cache.append(&code) {
            Some(second) => {
                assert_eq!(second, first + page);
                second
            }
            None => {
                assert!(cache.relocate(2 * page).is_some());
                cache.append(&code).unwrap()
            }
        };
        assert!(cache.len() >= 2 * page);
        cache.sync();
        assert_eq!(call(entry), 19);
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn skipping_a_domain_tail_preserves_lease_growth() {
        // Sublease a private range so parallel tests cannot occupy the next
        // page. The backing cache retains its storage for this test.
        let page = page_size().unwrap();
        let backing = CodeCache::new(4 * page).unwrap();
        let pool = CodePool::new(backing.len(), page).unwrap();
        let mut cache = CodeCache {
            storage: Storage::Lease(pool.lease(2 * page).unwrap()),
            len: 2 * page,
            used: page - 4,
            ..backing
        };
        assert!(cache.ensure_in_domain(8, page));
        assert_eq!(cache.append(&[NOP; 2]), Some(cache.base() + page));
        assert!(cache.ensure_in_domain(page, page));
        assert_eq!(cache.used(), 2 * page);
        assert!(cache.len() >= 3 * page);
        assert!(cache.append(&[NOP]).is_some());
    }

    // spec: A64-CTL-1, A64-CTL-13
    #[test]
    fn a_recycled_lease_can_grow_again_after_its_neighbor_exits() {
        let backing = CodeCache::new(3 * CHUNK).unwrap();
        let pool = CodePool::new(backing.len(), page_size().unwrap()).unwrap();
        let mut cache = CodeCache {
            storage: Storage::Lease(pool.lease(2 * CHUNK).unwrap()),
            len: 2 * CHUNK,
            ..backing
        };
        let neighbor = pool.lease(CHUNK).unwrap();
        let base = cache.base();
        cache.select(2 * CHUNK - 4, 2 * CHUNK);
        cache.append(&[NOP]).unwrap();
        assert_eq!(cache.reclaim_index(2), 0);
        cache.select(0, CHUNK);
        assert!(!cache.resume_growth(4));
        drop(neighbor);
        assert!(cache.resume_growth(4));
        assert_eq!(cache.append(&[NOP]), Some(base + 2 * CHUNK));
        assert_eq!(cache.reclaim_index(3), 1);
        assert_eq!(cache.reclaim_index(3), 0);
        assert_eq!(cache.reclaim_index(3), 2);
    }

    // spec: A64-CTL-2
    #[test]
    fn dirty_ranges_coalesce_and_nested_write_batch_restores_execute_mode() {
        let mut ranges = vec![
            (612, 8),
            (16, 4),
            (20, 4),   // adjacent to (16, 4)
            (100, 12), // within 128B gap of 24
            (104, 4),  // contained inside (100, 12)
            (240, 8),  // gap == 128 from 112 -> merges
            (377, 4),  // gap == 129 from 248 -> stays separate
            (600, 16), // gap == 219 from 381 -> separate, overlaps (612, 8)
        ];
        coalesce_dirty(&mut ranges);
        assert_eq!(ranges, vec![(16, 232), (377, 4), (600, 20)]);

        let mut cache = CodeCache::new(page_size().unwrap()).unwrap();
        let (first, second) = {
            let _outer = write_batch();
            let first = cache
                .append(&[movz(W, Reg::new(0), 1, 0), ret(Reg::LR)])
                .unwrap();
            let _pad = cache.append(&[NOP; 64]).unwrap();
            let second = cache
                .append(&[movz(W, Reg::new(0), 2, 0), ret(Reg::LR)])
                .unwrap();
            {
                let _inner = write_batch();
                cache.patch(first, movz(W, Reg::new(0), 11, 0));
            }
            // Still writable in outer batch after inner drops.
            cache.patch(second, movz(W, Reg::new(0), 22, 0));
            (first, second)
        };
        // Outer WriteBatch dropped: execute mode must be restored on macOS.
        cache.sync();
        assert_eq!(call(first), 11);
        assert_eq!(call(second), 22);
    }

    // spec: A64-CTL-1, A64-CTL-2
    #[test]
    fn split_sub_arena_packs_hot_up_cold_down_within_branch_reach_and_executes() {
        let mut cache = CodeCache::new(2 * HOT_COLD_ARENA).unwrap();
        let base = cache.base();

        // Build two functions whose hot paths branch via b.cond/cbz/adr/ldr_literal
        // into their cold sections, and whose cold sections branch back to hot.
        let mut placements = Vec::new();
        for value in [42u16, 99u16] {
            let mut asm = crate::asm::Asm::new();
            let cold_label = asm.label();
            let done_label = asm.label();
            let lit_label = asm.label();
            // Hot:
            asm.emit(movz(W, Reg::new(1), 1, 0));
            asm.cbz(W, true, Reg::new(1), cold_label);
            asm.emit(movz(W, Reg::new(0), 0, 0));
            asm.bind(done_label);
            asm.emit(ret(Reg::LR));
            let hot_words = asm.words().len();
            // Cold:
            asm.bind(cold_label);
            asm.ldr_literal(Reg::new(0), lit_label);
            asm.b(done_label);
            asm.bind(lit_label);
            asm.emit_all(&[u32::from(value), 0]);
            let mut words = asm.finish();
            let (hot, cold) = words.split_at_mut(hot_words);
            let lit_cold_off = (cold.len() - 2) * 4;

            let place = cache
                .reserve_split(hot.len() * 4, cold.len() * 4, HOT_COLD_ARENA)
                .unwrap();
            let delta = place.cold as isize - (place.hot + hot.len() * 4) as isize;
            assert!(delta > 0, "cold should live near top of 512 KiB sub-arena");
            assert!(
                (place.cold + cold.len() * 4) - place.hot <= HOT_COLD_ARENA,
                "hot↔cold span must stay strictly inside HOT_COLD_ARENA (512 KiB)"
            );
            assert!(relocate_split_code(
                hot,
                cold,
                delta,
                std::slice::from_ref(&(lit_cold_off..lit_cold_off + 8)),
            ));
            cache.write_split(place, hot, cold);
            placements.push((place, hot.len() * 4, cold.len() * 4, u32::from(value)));
        }

        // Hot sections of unit 0 and unit 1 are strictly contiguous at arena start.
        assert_eq!(placements[0].0.hot, base);
        assert_eq!(placements[1].0.hot, placements[0].0.hot + placements[0].1);
        // Cold sections are strictly contiguous growing downward from arena end.
        assert_eq!(
            placements[0].0.cold + placements[0].2,
            base + HOT_COLD_ARENA
        );
        assert_eq!(placements[1].0.cold + placements[1].2, placements[0].0.cold);

        cache.sync();
        for &(place, _, _, expected) in &placements {
            assert_eq!(call(place.hot), expected);
        }
        // Patching inside cold works and takes effect after sync.
        let cold0_lit = placements[0].0.cold + placements[0].2 - 8;
        cache.patch(cold0_lit, 777);
        cache.sync();
        assert_eq!(call(placements[0].0.hot), 777);
    }

    // spec: A64-CTL-1
    #[test]
    fn split_sub_arena_rolls_over_mixes_append_and_handles_oversized_and_tail() {
        let mut cache = CodeCache::new(2 * CHUNK).unwrap();
        let base = cache.base();

        // Fill sub-arena 0 almost completely, then trigger rollover into sub-arena 1.
        let p0 = cache.append_split(&[NOP; 1024], &[NOP; 1024]).unwrap();
        assert_eq!(p0.hot, base);
        assert_eq!(p0.cold, base + HOT_COLD_ARENA - 4096);
        assert_eq!(cache.split_arena_remaining(), HOT_COLD_ARENA - 8192);

        // Interleaved plain `append` allocates past arena 0 without disturbing it.
        let plain = cache.append(&[NOP; 16]).unwrap();
        assert_eq!(plain, base + HOT_COLD_ARENA);
        let p1 = cache.append_split(&[NOP; 4], &[NOP; 4]).unwrap();
        assert_eq!(p1.hot, p0.hot + 4096);
        assert_eq!(p1.cold, p0.cold - 16);

        // Empty-cold unit packs right into the hot stream.
        let hot_only = cache.append_split(&[NOP; 8], &[]).unwrap();
        assert_eq!(hot_only.hot, p1.hot + 16);
        assert_eq!(hot_only.cold, hot_only.hot + 32);

        // Oversized unit (> max_span) falls back to contiguous placement without
        // clobbering the active sub-arena.
        let big = cache
            .reserve_split(HOT_COLD_ARENA / 2 + 4, HOT_COLD_ARENA / 2, HOT_COLD_ARENA)
            .unwrap();
        assert_eq!(big.cold, big.hot + HOT_COLD_ARENA / 2 + 4);
        let p2 = cache.append_split(&[NOP; 4], &[NOP; 4]).unwrap();
        assert_eq!(p2.hot, hot_only.hot + 32);

        // Requesting more than arena 0's remaining free space opens sub-arena 1.
        let rem = cache.split_arena_remaining();
        let p3 = cache
            .reserve_split(rem / 2 + 4, rem / 2, HOT_COLD_ARENA)
            .unwrap();
        assert!(p3.hot >= big.cold);
        assert!(p3.cold + rem / 2 - p3.hot <= HOT_COLD_ARENA);

        // `select` resets active sub-arena; `reserve_split_with_tail` protects veneers.
        cache.select(CHUNK, 2 * CHUNK);
        assert_eq!(cache.split_arena_remaining(), 0);
        let tailed = cache
            .reserve_split_with_tail(64, 64, 24, HOT_COLD_ARENA)
            .unwrap();
        assert_eq!(tailed.hot, base + CHUNK);
        assert_eq!(tailed.cold, base + CHUNK + HOT_COLD_ARENA - 64);
        assert_eq!(cache.limit, 2 * CHUNK - 24);
    }

    // spec: A64-CTL-1
    #[test]
    fn split_in_domain_advances_across_chunks_and_relocator_rejects_out_of_range_tbz() {
        let mut cache = CodeCache::new(2 * CHUNK).unwrap();
        let base = cache.base();
        // Leave only 32 bytes at the end of chunk 0.
        assert!(cache.ensure(CHUNK - 32));
        cache.used = CHUNK - 32;
        let p = cache
            .append_split_in_domain(&[NOP; 16], &[NOP; 16], CHUNK, HOT_COLD_ARENA)
            .unwrap();
        assert_eq!(p.hot, base + CHUNK);
        assert_eq!(p.cold, base + CHUNK + HOT_COLD_ARENA - 64);
        assert_eq!((p.hot - base) / CHUNK, (p.cold - base) / CHUNK);

        // A cross-split `tbz` beyond ±32 KiB must cleanly fail relocation without
        // mutating the buffers.
        let mut hot = [tbz(true, Reg::new(0), 0, 8), ret(Reg::LR)];
        let mut cold = [ret(Reg::LR)];
        let orig_hot = hot;
        let orig_cold = cold;
        assert!(!relocate_split_code(&mut hot, &mut cold, 64 << 10, &[]));
        assert_eq!(hot, orig_hot);
        assert_eq!(cold, orig_cold);
        // Within ±32 KiB (`HOT_COLD_ARENA_TBZ`), both sub-arena span and
        // `tbz` relocation succeed cleanly.
        let mut small_cache = CodeCache::new(HOT_COLD_ARENA).unwrap();
        let tbz_place = small_cache
            .reserve_split(hot.len() * 4, cold.len() * 4, HOT_COLD_ARENA_TBZ)
            .unwrap();
        let tbz_delta = tbz_place.cold as isize - (tbz_place.hot + hot.len() * 4) as isize;
        assert!(tbz_delta > 0 && tbz_delta < HOT_COLD_ARENA_TBZ as isize);
        assert!(relocate_split_code(&mut hot, &mut cold, tbz_delta, &[]));
        assert_eq!(hot[0], tbz(true, Reg::new(0), 0, 8 + tbz_delta as i32));
    }

    // spec: A64-CTL-1, A64-CTL-2
    #[test]
    fn cold_and_hot_split_sub_arenas_stay_disjoint_and_reset_on_lifecycle_ops() {
        let mut cache = CodeCache::with_limit(2 * CHUNK, 4 * CHUNK, 2 * CHUNK).unwrap();
        let base = cache.base();

        // Interleave Cold and Hot split allocations in chunk 0.
        let c0 = cache
            .reserve_split_in_arena(ArenaKind::Cold, 64, 64, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        let h0 = cache
            .reserve_split_in_arena(ArenaKind::Hot, 32, 32, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        let c1 = cache
            .reserve_split_in_arena(ArenaKind::Cold, 64, 64, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        let h1 = cache
            .reserve_split_in_arena(ArenaKind::Hot, 32, 32, CHUNK, HOT_COLD_ARENA)
            .unwrap();

        let cold_range = cache.split_arena_range(ArenaKind::Cold).unwrap();
        let hot_range = cache.split_arena_range(ArenaKind::Hot).unwrap();
        assert!(
            cold_range.end <= hot_range.start || hot_range.end <= cold_range.start,
            "cold {cold_range:#x?} and hot {hot_range:#x?} sub-arenas must be disjoint"
        );
        assert_eq!(c1.hot, c0.hot + 64);
        assert_eq!(c1.cold + 64, c0.cold);
        assert_eq!(h1.hot, h0.hot + 32);
        assert_eq!(h1.cold + 32, h0.cold);
        assert_eq!(cache.split_arena_chunk(ArenaKind::Cold, CHUNK), Some(0));
        assert_eq!(cache.split_arena_chunk(ArenaKind::Hot, CHUNK), Some(0));

        // Advance Cold into chunk 1 via `ensure_in_domain`: Hot sub-arena in
        // chunk 0 must remain live so subsequent Hot units still pack densely
        // with h0/h1.
        assert!(cache.ensure(CHUNK - 16 - cache.used()));
        cache.used = CHUNK - 16;
        assert!(cache.ensure_in_domain(64, CHUNK));
        let c2 = cache
            .reserve_split_in_arena(ArenaKind::Cold, 64, 64, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        assert_eq!((c2.hot - base) / CHUNK, 1);
        assert_eq!(cache.split_arena_chunk(ArenaKind::Cold, CHUNK), Some(1));
        assert_eq!(cache.split_arena_chunk(ArenaKind::Hot, CHUNK), Some(0));
        let h2 = cache
            .reserve_split_in_arena(ArenaKind::Hot, 32, 0, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        assert_eq!(h2.hot, h1.hot + 32);
        assert_eq!(h2.cold, h2.hot + 32);
        assert!(hot_range.contains(&h2.hot));

        // Crossing a 128 MiB branch DOMAIN boundary must NOT reuse a Hot
        // sub-arena pinned in the previous domain (avoiding cross-domain veneers).
        let saved_used = cache.used;
        cache.used = DOMAIN + 64;
        assert_eq!(cache.split_arena_chunk(ArenaKind::Hot, CHUNK), None);
        assert_eq!(cache.split_arena_remaining_for(ArenaKind::Hot), 0);
        cache.used = saved_used;

        // `select` resets both Cold and Hot sub-arenas; `prepare_hot_with_tail` +
        // `commit_hot` writes executable code at the hot cursor and reserves tail.
        cache.select(CHUNK, 2 * CHUNK);
        assert_eq!(cache.split_arena_remaining_for(ArenaKind::Cold), 0);
        assert_eq!(cache.split_arena_remaining_for(ArenaKind::Hot), 0);
        assert!(cache.split_arena_range(ArenaKind::Hot).is_none());
        let fn_addr = cache.prepare_hot_with_tail(64, 24, HOT_COLD_ARENA).unwrap();
        assert_eq!(cache.limit, 2 * CHUNK - 24);
        let code = [movz(W, Reg::new(0), 123, 0), ret(Reg::LR)];
        cache.commit_hot(fn_addr, &code);
        let next_fn = cache.prepare_hot_with_tail(64, 12, HOT_COLD_ARENA).unwrap();
        assert_eq!(next_fn, fn_addr + 8);
        cache.commit_hot(next_fn, &[movz(W, Reg::new(0), 456, 0), ret(Reg::LR)]);
        cache.sync();
        assert_eq!(call(fn_addr), 123);
        assert_eq!(call(next_fn), 456);

        // `truncate` clears both arenas.
        cache.truncate(0);
        assert_eq!(cache.split_arena_remaining_for(ArenaKind::Cold), 0);
        assert_eq!(cache.split_arena_remaining_for(ArenaKind::Hot), 0);
        assert!(cache.split_arena_range(ArenaKind::Hot).is_none());

        // `relocate` (when a larger lease is available) also clears both arenas.
        let _ = cache
            .reserve_split_in_arena(ArenaKind::Hot, 32, 32, CHUNK, HOT_COLD_ARENA)
            .unwrap();
        assert!(cache.split_arena_range(ArenaKind::Hot).is_some());
        if cache.relocate(3 * CHUNK).is_some() {
            assert_eq!(cache.split_arena_remaining_for(ArenaKind::Cold), 0);
            assert_eq!(cache.split_arena_remaining_for(ArenaKind::Hot), 0);
            assert!(cache.split_arena_range(ArenaKind::Hot).is_none());
        }
    }
}
