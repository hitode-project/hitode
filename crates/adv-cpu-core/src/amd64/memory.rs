//! Sparse AMD64 guest pages with optional contiguous backing for low addresses.
//! The guest page table owns permissions even on hosts with larger pages.
use std::{
    collections::BTreeMap,
    iter::from_fn,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

pub const PAGE_SIZE: usize = 4096;
const PAGE_MASK: u64 = PAGE_SIZE as u64 - 1;
const LOW_END: u64 = (1 << 47) - 1;
const HIGH_START: u64 = !LOW_END;
const FETCH_LEN: usize = 15;
static NEXT_SPACE_ID: AtomicU64 = AtomicU64::new(1);

/// Borrowed read-only and mutually disjoint writable slices returned by
/// [`GuestAddressSpace::window_multi_streams`].
pub type WindowMultiStreams<'a, const R: usize, const W: usize> =
    ([&'a [u8]; R], [&'a mut [u8]; W]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl Permissions {
    fn allows(self, access: Access) -> bool {
        match access {
            Access::Read => self.read,
            Access::Write => self.write,
            Access::Execute => self.execute,
        }
    }

    #[inline]
    fn to_bits(self) -> u8 {
        u8::from(self.read) | (u8::from(self.write) << 1) | (u8::from(self.execute) << 2)
    }

    #[inline]
    fn from_bits(bits: u8) -> Self {
        Self {
            read: bits & 1 != 0,
            write: bits & 2 != 0,
            execute: bits & 4 != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryError {
    InvalidPageRange,
    AddressOverflow,
    NonCanonical(u64),
    PageLimit,
    AlreadyMapped(u64),
    Unmapped(u64),
    PermissionDenied { address: u64, access: Access },
}

const WINDOW_LEN: u64 = 1 << 34;
const CHUNK_PAGES: usize = 256;
const CHUNK_BYTES: usize = CHUNK_PAGES * PAGE_SIZE;
const CHUNK_COUNT: usize = WINDOW_LEN as usize / CHUNK_BYTES;
// Unmapped, both native access bits clear. The old backing may still
// contain data even after MADV_DONTNEED, especially on a shared host page.
const NEEDS_ZERO: u8 = 1 << 7;
// Keep a bounded pool of recently-unmapped host granules RW (still gated by
// `NEEDS_ZERO` in `flags`) so rapid reuse avoids repeated mprotect/madvise
// kernel page faults while capping resident memory.
const WARM_UNMAPPED_BYTES: usize = 128 << 20;

#[inline]
fn word_mask(start: usize, end: usize) -> u64 {
    let count = end - start;
    if count >= 64 {
        u64::MAX
    } else {
        ((1u64 << count) - 1) << start
    }
}

#[inline]
fn native_flag(perms: Permissions, watched: u64) -> u8 {
    u8::from(perms.read) | (u8::from(perms.write && watched == 0) << 1)
}

// Native bits shared with the JIT. Execute permission and watched writes
// always require the page table.
#[derive(Clone, Copy)]
enum WindowAccess {
    Read = 1,
    Write = 2,
    Update = 3,
}

#[inline]
fn pages_allow(pages: &[u8], access: WindowAccess) -> bool {
    let mask = access as u8;
    match pages {
        [page] => return page & mask == mask,
        [first, last] => return first & last & mask == mask,
        _ if pages.len() < 8 => return pages.iter().all(|bits| bits & mask == mask),
        _ => {}
    }
    // A bit survives the AND only if every page grants it. Bound the
    // work on a miss while letting the compiler vectorize each group.
    pages
        .chunks(256)
        .all(|group| group.iter().copied().fold(u8::MAX, |a, b| a & b) & mask == mask)
}

/// Dense metadata for one 1 MiB (256 × 4 KiB) chunk inside `LowWindow`.
struct LowChunk {
    mapped: [u64; 4],
    mapped_count: u16,
    watched_count: u16,
    perms: [u8; CHUNK_PAGES],
    versions: [u64; CHUNK_PAGES],
    watched: [u64; CHUNK_PAGES],
}

impl LowChunk {
    fn new() -> Box<Self> {
        Box::new(Self {
            mapped: [0; 4],
            mapped_count: 0,
            watched_count: 0,
            perms: [0; CHUNK_PAGES],
            versions: [0; CHUNK_PAGES],
            watched: [0; CHUNK_PAGES],
        })
    }

    #[inline]
    fn is_mapped(&self, idx: usize) -> bool {
        (self.mapped[idx / 64] >> (idx % 64)) & 1 != 0
    }

    fn first_mapped_in(&self, start: usize, end: usize) -> Option<usize> {
        let mut w = start / 64;
        let last_w = (end - 1) / 64;
        while w <= last_w {
            let s = if w == start / 64 { start % 64 } else { 0 };
            let e = if w == last_w {
                ((end - 1) % 64) + 1
            } else {
                64
            };
            let bits = self.mapped[w] & word_mask(s, e);
            if bits != 0 {
                return Some(w * 64 + bits.trailing_zeros() as usize);
            }
            w += 1;
        }
        None
    }

    fn first_unmapped_in(&self, start: usize, end: usize) -> Option<usize> {
        let mut w = start / 64;
        let last_w = (end - 1) / 64;
        while w <= last_w {
            let s = if w == start / 64 { start % 64 } else { 0 };
            let e = if w == last_w {
                ((end - 1) % 64) + 1
            } else {
                64
            };
            let bits = (!self.mapped[w]) & word_mask(s, e);
            if bits != 0 {
                return Some(w * 64 + bits.trailing_zeros() as usize);
            }
            w += 1;
        }
        None
    }

    fn map_range(&mut self, start: usize, end: usize, perms: Permissions) -> usize {
        let mut added = 0usize;
        let mut w = start / 64;
        let last_w = (end - 1) / 64;
        while w <= last_w {
            let s = if w == start / 64 { start % 64 } else { 0 };
            let e = if w == last_w {
                ((end - 1) % 64) + 1
            } else {
                64
            };
            let mask = word_mask(s, e);
            let newly = mask & !self.mapped[w];
            self.mapped[w] |= mask;
            added += newly.count_ones() as usize;
            w += 1;
        }
        self.mapped_count += added as u16;
        let pb = perms.to_bits();
        self.perms[start..end].fill(pb);
        self.versions[start..end].fill(1);
        self.watched[start..end].fill(0);
        added
    }

    fn unmap_range(
        &mut self,
        chunk_base: u64,
        start: usize,
        end: usize,
        dirty: &mut Vec<u64>,
    ) -> usize {
        if self.watched_count > 0 {
            for idx in start..end {
                if self.is_mapped(idx) && self.watched[idx] != 0 {
                    self.watched[idx] = 0;
                    self.watched_count -= 1;
                    dirty.push(chunk_base + (idx as u64) * PAGE_SIZE as u64);
                }
            }
        }
        let mut removed = 0usize;
        let mut w = start / 64;
        let last_w = (end - 1) / 64;
        while w <= last_w {
            let s = if w == start / 64 { start % 64 } else { 0 };
            let e = if w == last_w {
                ((end - 1) % 64) + 1
            } else {
                64
            };
            let mask = word_mask(s, e);
            let cleared = self.mapped[w] & mask;
            self.mapped[w] &= !mask;
            removed += cleared.count_ones() as usize;
            w += 1;
        }
        self.mapped_count -= removed as u16;
        removed
    }
}

// The JIT reads one byte per guest page. A host page can contain multiple
// guest pages with independent permissions, mappings and code watches.
struct LowWindow {
    base: usize,
    flags: Box<[u8]>,
    granule: usize,
    committed: Box<[u64]>,
    warm_queued: Box<[u64]>,
    warm: std::collections::VecDeque<(usize, usize)>,
    warm_bytes: usize,
    chunks: Box<[Option<Box<LowChunk>>]>,
    nonempty_chunks: Box<[u64]>,
    mapped_pages: usize,
}

impl LowWindow {
    #[cfg(all(unix, target_pointer_width = "64"))]
    fn reserve() -> Option<Self> {
        // SAFETY: sysconf has no pointer arguments. We require a whole number
        // of guest pages per host page for the range calculations below.
        let granule = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        if !granule.is_power_of_two() || granule < PAGE_SIZE || granule > WINDOW_LEN as usize {
            return None;
        }
        // SAFETY: the OS selects an unused private, non-executable range.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                WINDOW_LEN as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        if ptr.is_null() {
            // SAFETY: discard a successful mapping at address zero.
            unsafe {
                libc::munmap(ptr, WINDOW_LEN as usize);
            }
            return None;
        }
        let granule_count = WINDOW_LEN as usize / granule;
        Some(Self {
            base: ptr as usize,
            flags: vec![0; WINDOW_LEN as usize / PAGE_SIZE].into_boxed_slice(),
            granule,
            committed: vec![0; granule_count.div_ceil(64)].into_boxed_slice(),
            warm_queued: vec![0; granule_count.div_ceil(64)].into_boxed_slice(),
            warm: std::collections::VecDeque::new(),
            warm_bytes: 0,
            chunks: (0..CHUNK_COUNT)
                .map(|_| None)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            nonempty_chunks: vec![0; CHUNK_COUNT / 64].into_boxed_slice(),
            mapped_pages: 0,
        })
    }

    #[cfg(not(all(unix, target_pointer_width = "64")))]
    fn reserve() -> Option<Self> {
        None
    }

    fn is_granule_committed(&self, idx: usize) -> bool {
        (self.committed[idx / 64] >> (idx % 64)) & 1 != 0
    }

    fn set_granule_committed(&mut self, idx: usize, value: bool) {
        let mask = 1u64 << (idx % 64);
        if value {
            self.committed[idx / 64] |= mask;
        } else {
            self.committed[idx / 64] &= !mask;
        }
    }

    fn is_granule_warm(&self, idx: usize) -> bool {
        (self.warm_queued[idx / 64] >> (idx % 64)) & 1 != 0
    }

    fn set_granule_warm(&mut self, idx: usize, value: bool) {
        let mask = 1u64 << (idx % 64);
        if value {
            self.warm_queued[idx / 64] |= mask;
        } else {
            self.warm_queued[idx / 64] &= !mask;
        }
    }

    fn commit(&mut self, address: u64, len: u64) -> bool {
        if address >= WINDOW_LEN {
            return false;
        }
        let start = address as usize & !(self.granule - 1);
        let end =
            (address.saturating_add(len).min(WINDOW_LEN) as usize).next_multiple_of(self.granule);
        let first = start / self.granule;
        let last = end / self.granule;
        if (first..last).all(|idx| self.is_granule_committed(idx)) {
            return true;
        }
        #[cfg(unix)]
        // SAFETY: the aligned range lies wholly within our reservation.
        // Existing neighbors already have RW host backing.
        let ok = unsafe {
            libc::mprotect(
                (self.base + start) as *mut _,
                end - start,
                libc::PROT_READ | libc::PROT_WRITE,
            ) == 0
        };
        #[cfg(not(unix))]
        let ok = false;
        if ok {
            for idx in first..last {
                self.set_granule_committed(idx, true);
            }
        }
        ok
    }

    fn evict_granule_range(&mut self, start: usize, end: usize) {
        let pages_per_granule = self.granule / PAGE_SIZE;
        let mut cursor = start;
        while cursor < end {
            let mut run_start = cursor;
            while run_start < end {
                let idx = run_start / self.granule;
                let p0 = run_start / PAGE_SIZE;
                if self.is_granule_committed(idx)
                    && self.flags[p0..p0 + pages_per_granule]
                        .iter()
                        .all(|&f| f == NEEDS_ZERO)
                {
                    break;
                }
                run_start += self.granule;
            }
            if run_start >= end {
                break;
            }
            let mut run_end = run_start + self.granule;
            while run_end < end {
                let idx = run_end / self.granule;
                let p0 = run_end / PAGE_SIZE;
                if !self.is_granule_committed(idx)
                    || !self.flags[p0..p0 + pages_per_granule]
                        .iter()
                        .all(|&f| f == NEEDS_ZERO)
                {
                    break;
                }
                run_end += self.granule;
            }
            #[cfg(unix)]
            // SAFETY: every guest page in `[run_start..run_end]` is unmapped (`NEEDS_ZERO`).
            unsafe {
                let ptr = (self.base + run_start) as *mut libc::c_void;
                libc::madvise(ptr, run_end - run_start, libc::MADV_DONTNEED);
                libc::mprotect(ptr, run_end - run_start, libc::PROT_NONE);
            }
            for idx in (run_start / self.granule)..(run_end / self.granule) {
                self.set_granule_committed(idx, false);
            }
            cursor = run_end;
        }
    }

    fn release(&mut self, address: u64, len: u64) {
        if address >= WINDOW_LEN {
            return;
        }
        let end = address.saturating_add(len).min(WINDOW_LEN) as usize;
        self.flags[address as usize / PAGE_SIZE..end / PAGE_SIZE].fill(NEEDS_ZERO);
        // Never revoke a sibling's backing on a 16 KiB host.
        let start = (address as usize).next_multiple_of(self.granule);
        let end = end & !(self.granule - 1);
        if start < end {
            let span = end - start;
            if span > WARM_UNMAPPED_BYTES {
                self.evict_granule_range(start, end);
            } else {
                let mut cursor = start;
                while cursor < end {
                    while cursor < end && self.is_granule_warm(cursor / self.granule) {
                        cursor += self.granule;
                    }
                    if cursor >= end {
                        break;
                    }
                    let run_start = cursor;
                    while cursor < end && !self.is_granule_warm(cursor / self.granule) {
                        self.set_granule_warm(cursor / self.granule, true);
                        cursor += self.granule;
                    }
                    let run_end = cursor;
                    self.warm.push_back((run_start, run_end));
                    self.warm_bytes += run_end - run_start;
                }
                while self.warm_bytes > WARM_UNMAPPED_BYTES {
                    let Some((ws, we)) = self.warm.pop_front() else {
                        self.warm_bytes = 0;
                        break;
                    };
                    for idx in (ws / self.granule)..(we / self.granule) {
                        self.set_granule_warm(idx, false);
                    }
                    self.warm_bytes = self.warm_bytes.saturating_sub(we - ws);
                    self.evict_granule_range(ws, we);
                }
            }
        }
    }

    #[inline]
    fn set_chunk_nonempty(&mut self, ci: usize, nonempty: bool) {
        let mask = 1u64 << (ci % 64);
        if nonempty {
            self.nonempty_chunks[ci / 64] |= mask;
        } else {
            self.nonempty_chunks[ci / 64] &= !mask;
        }
    }

    #[inline]
    fn lookup(&self, page_base: u64) -> Option<(&LowChunk, usize)> {
        if page_base >= WINDOW_LEN {
            return None;
        }
        let page = page_base as usize / PAGE_SIZE;
        let ci = page / CHUNK_PAGES;
        let idx = page % CHUNK_PAGES;
        let chunk = self.chunks[ci].as_deref()?;
        chunk.is_mapped(idx).then_some((chunk, idx))
    }

    #[inline]
    fn lookup_mut(&mut self, page_base: u64) -> Option<(&mut LowChunk, usize)> {
        if page_base >= WINDOW_LEN {
            return None;
        }
        let page = page_base as usize / PAGE_SIZE;
        let ci = page / CHUNK_PAGES;
        let idx = page % CHUNK_PAGES;
        let chunk = self.chunks[ci].as_deref_mut()?;
        chunk.is_mapped(idx).then_some((chunk, idx))
    }

    fn first_mapped_in(&self, start_addr: u64, end_addr: u64) -> Option<u64> {
        let end = end_addr.min(WINDOW_LEN);
        if start_addr >= end {
            return None;
        }
        let first_page = start_addr as usize / PAGE_SIZE;
        let end_page = end as usize / PAGE_SIZE;
        let mut ci = first_page / CHUNK_PAGES;
        let last_ci = (end_page - 1) / CHUNK_PAGES;
        while ci <= last_ci {
            let word = self.nonempty_chunks[ci / 64] >> (ci % 64);
            if word == 0 {
                ci = (ci / 64 + 1) * 64;
                continue;
            }
            let skip = word.trailing_zeros() as usize;
            ci += skip;
            if ci > last_ci {
                break;
            }
            if let Some(chunk) = self.chunks[ci].as_deref() {
                let s = if ci == first_page / CHUNK_PAGES {
                    first_page % CHUNK_PAGES
                } else {
                    0
                };
                let e = if ci == last_ci {
                    ((end_page - 1) % CHUNK_PAGES) + 1
                } else {
                    CHUNK_PAGES
                };
                if let Some(idx) = chunk.first_mapped_in(s, e) {
                    return Some((ci * CHUNK_PAGES + idx) as u64 * PAGE_SIZE as u64);
                }
            }
            ci += 1;
        }
        None
    }

    fn next_mapped_page(&self, start_page_addr: u64) -> Option<u64> {
        if start_page_addr >= WINDOW_LEN {
            return None;
        }
        self.first_mapped_in(start_page_addr, WINDOW_LEN)
    }

    fn first_unmapped_in(&self, start_addr: u64, end_addr: u64) -> Option<u64> {
        let end = end_addr.min(WINDOW_LEN);
        if start_addr >= end {
            return None;
        }
        let first_page = start_addr as usize / PAGE_SIZE;
        let end_page = end as usize / PAGE_SIZE;
        let mut ci = first_page / CHUNK_PAGES;
        let last_ci = (end_page - 1) / CHUNK_PAGES;
        while ci <= last_ci {
            let s = if ci == first_page / CHUNK_PAGES {
                first_page % CHUNK_PAGES
            } else {
                0
            };
            let e = if ci == last_ci {
                ((end_page - 1) % CHUNK_PAGES) + 1
            } else {
                CHUNK_PAGES
            };
            match self.chunks[ci].as_deref() {
                None => return Some((ci * CHUNK_PAGES + s) as u64 * PAGE_SIZE as u64),
                Some(chunk) => {
                    if let Some(idx) = chunk.first_unmapped_in(s, e) {
                        return Some((ci * CHUNK_PAGES + idx) as u64 * PAGE_SIZE as u64);
                    }
                }
            }
            ci += 1;
        }
        None
    }

    fn map_range(&mut self, start_addr: u64, end_addr: u64, perms: Permissions) {
        let end = end_addr.min(WINDOW_LEN);
        if start_addr >= end {
            return;
        }
        let first_page = start_addr as usize / PAGE_SIZE;
        let end_page = end as usize / PAGE_SIZE;
        let flag = native_flag(perms, 0);
        self.flags[first_page..end_page].fill(flag);
        let mut ci = first_page / CHUNK_PAGES;
        let last_ci = (end_page - 1) / CHUNK_PAGES;
        while ci <= last_ci {
            let s = if ci == first_page / CHUNK_PAGES {
                first_page % CHUNK_PAGES
            } else {
                0
            };
            let e = if ci == last_ci {
                ((end_page - 1) % CHUNK_PAGES) + 1
            } else {
                CHUNK_PAGES
            };
            let chunk = self.chunks[ci].get_or_insert_with(LowChunk::new);
            let added = chunk.map_range(s, e, perms);
            self.mapped_pages += added;
            if chunk.mapped_count > 0 {
                self.set_chunk_nonempty(ci, true);
            }
            ci += 1;
        }
    }

    fn unmap_range(&mut self, start_addr: u64, end_addr: u64, dirty: &mut Vec<u64>) {
        let end = end_addr.min(WINDOW_LEN);
        if start_addr >= end {
            return;
        }
        let first_page = start_addr as usize / PAGE_SIZE;
        let end_page = end as usize / PAGE_SIZE;
        let mut ci = first_page / CHUNK_PAGES;
        let last_ci = (end_page - 1) / CHUNK_PAGES;
        while ci <= last_ci {
            let s = if ci == first_page / CHUNK_PAGES {
                first_page % CHUNK_PAGES
            } else {
                0
            };
            let e = if ci == last_ci {
                ((end_page - 1) % CHUNK_PAGES) + 1
            } else {
                CHUNK_PAGES
            };
            if let Some(chunk) = self.chunks[ci].as_deref_mut() {
                let chunk_base = (ci * CHUNK_BYTES) as u64;
                let removed = chunk.unmap_range(chunk_base, s, e, dirty);
                self.mapped_pages -= removed;
                if chunk.mapped_count == 0 {
                    self.set_chunk_nonempty(ci, false);
                }
            }
            ci += 1;
        }
    }

    fn protect_range(
        &mut self,
        start_addr: u64,
        end_addr: u64,
        perms: Permissions,
        dirty: &mut Vec<u64>,
    ) {
        let end = end_addr.min(WINDOW_LEN);
        if start_addr >= end {
            return;
        }
        let first_page = start_addr as usize / PAGE_SIZE;
        let end_page = end as usize / PAGE_SIZE;
        let pb = perms.to_bits();
        let mut ci = first_page / CHUNK_PAGES;
        let last_ci = (end_page - 1) / CHUNK_PAGES;
        while ci <= last_ci {
            let s = if ci == first_page / CHUNK_PAGES {
                first_page % CHUNK_PAGES
            } else {
                0
            };
            let e = if ci == last_ci {
                ((end_page - 1) % CHUNK_PAGES) + 1
            } else {
                CHUNK_PAGES
            };
            if let Some(chunk) = self.chunks[ci].as_deref_mut() {
                let chunk_base_page = ci * CHUNK_PAGES;
                for idx in s..e {
                    if chunk.is_mapped(idx) {
                        chunk.perms[idx] = pb;
                        chunk.versions[idx] = chunk.versions[idx].wrapping_add(1);
                        let watched = chunk.watched[idx];
                        self.flags[chunk_base_page + idx] = native_flag(perms, watched);
                        if watched != 0 {
                            dirty.push((chunk_base_page + idx) as u64 * PAGE_SIZE as u64);
                        }
                    }
                }
            }
            ci += 1;
        }
    }

    fn clear_code_watches(&mut self) {
        let mut ci = 0usize;
        while ci < CHUNK_COUNT {
            let word = self.nonempty_chunks[ci / 64] >> (ci % 64);
            if word == 0 {
                ci = (ci / 64 + 1) * 64;
                continue;
            }
            ci += word.trailing_zeros() as usize;
            if let Some(chunk) = self.chunks[ci].as_deref_mut()
                && chunk.watched_count > 0
            {
                let chunk_base_page = ci * CHUNK_PAGES;
                for idx in 0..CHUNK_PAGES {
                    if chunk.watched[idx] != 0 {
                        chunk.watched[idx] = 0;
                        if chunk.is_mapped(idx) {
                            let perms = Permissions::from_bits(chunk.perms[idx]);
                            self.flags[chunk_base_page + idx] = native_flag(perms, 0);
                        }
                    }
                }
                chunk.watched_count = 0;
            }
            ci += 1;
        }
    }
}

impl Drop for LowWindow {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: the address space exclusively owns the entire reservation.
        unsafe {
            libc::munmap(self.base as *mut _, WINDOW_LEN as usize);
        }
    }
}

struct Page {
    permissions: Permissions,
    bytes: Box<[u8; PAGE_SIZE]>,
    version: u64,
    /// 64-byte cache-line bitmap covering this 4 KiB page for translated code.
    watched_lines: u64,
}

fn line_mask(offset: usize, len: usize) -> u64 {
    if len == 0 {
        return 0;
    }
    let start_line = offset / 64;
    let end_line = (offset + len - 1) / 64;
    let count = end_line - start_line + 1;
    if count >= 64 {
        u64::MAX
    } else {
        ((1u64 << count) - 1) << start_line
    }
}

/// A bounded page store over both halves of the 48-bit canonical address space.
pub struct GuestAddressSpace {
    id: u64,
    pages: BTreeMap<u64, Page>,
    window: Option<LowWindow>,
    max_pages: usize,
    mapping_generation: u64,
    code_generation: u64,
    dirty_code_pages: Vec<u64>,
}

impl GuestAddressSpace {
    pub fn new(max_pages: usize) -> Self {
        Self {
            id: NEXT_SPACE_ID.fetch_add(1, Ordering::Relaxed),
            pages: BTreeMap::new(),
            window: None,
            max_pages,
            mapping_generation: 1,
            code_generation: 1,
            dirty_code_pages: Vec::new(),
        }
    }

    /// Prefer a low-address window for native execution. Reservation failure
    /// leaves the sparse address space fully functional.
    pub fn new_windowed(max_pages: usize) -> Self {
        Self {
            window: LowWindow::reserve(),
            ..Self::new(max_pages)
        }
    }

    /// Native ABI: exclusive limit, page permissions (bit 0 read, bit 1
    /// unwatched write), and base. Valid only while this space is borrowed.
    pub fn native_window(&self) -> (u64, usize, usize) {
        self.window.as_ref().map_or((0, 0, 0), |w| {
            (WINDOW_LEN, w.flags.as_ptr() as usize, w.base)
        })
    }

    // Consult the same permission bytes as the JIT. Any sparse page, code
    // watch on a write, or missing permission requires the normal page walk.
    #[inline]
    fn window_range(&self, address: u64, len: usize, access: WindowAccess) -> Option<usize> {
        let window = self.window.as_ref()?;
        let last = address.checked_add(len.checked_sub(1)? as u64)?;
        if last >= WINDOW_LEN {
            return None;
        }
        let pages = &window.flags[address as usize / PAGE_SIZE..=last as usize / PAGE_SIZE];
        pages_allow(pages, access).then(|| window.base + address as usize)
    }

    /// Borrow a contiguous readable span while the address space is immutable.
    /// A miss requires a checked read through the sparse page API.
    pub fn window_bytes(&self, address: u64, len: usize) -> Option<&[u8]> {
        let at = self.window_range(address, len, WindowAccess::Read)?;
        // SAFETY: every page is committed in the same reservation. The borrow
        // prevents mutation, execution and unmapping until the view expires.
        Some(unsafe { std::slice::from_raw_parts(at as *const u8, len) })
    }

    /// Borrow an entire readable and writable span for in-place updates.
    /// Watched code and sparse pages still require checked reads and writes.
    pub fn window_bytes_mut(&mut self, address: u64, len: usize) -> Option<&mut [u8]> {
        let at = self.window_range(address, len, WindowAccess::Update)?;
        // SAFETY: the full span is committed in one reservation and checked
        // for both permissions. The exclusive borrow prevents aliasing,
        // remapping and code watch changes for the lifetime of the slice.
        Some(unsafe { std::slice::from_raw_parts_mut(at as *mut u8, len) })
    }

    /// Borrow independent input and read-modify-write streams for a native loop.
    pub fn window_streams(&mut self, src: u64, dst: u64, len: usize) -> Option<(&[u8], &mut [u8])> {
        self.window_stream_ranges(src, len, dst, len)
    }

    /// Borrow streams with independent extents, including any row padding.
    pub fn window_stream_ranges(
        &mut self,
        src: u64,
        src_len: usize,
        dst: u64,
        dst_len: usize,
    ) -> Option<(&[u8], &mut [u8])> {
        // Only the lower span can reach the start of the other one.
        let lower_len = if src < dst { src_len } else { dst_len };
        if src.abs_diff(dst) < lower_len as u64 {
            return None;
        }
        let from = self.window_range(src, src_len, WindowAccess::Read)?;
        let to = self.window_range(dst, dst_len, WindowAccess::Update)?;
        // SAFETY: the linear window preserves disjointness. Both complete
        // spans are committed and the exclusive borrow pins their mappings.
        unsafe {
            Some((
                std::slice::from_raw_parts(from as *const u8, src_len),
                std::slice::from_raw_parts_mut(to as *mut u8, dst_len),
            ))
        }
    }

    /// Borrow multiple read-only spans and mutually disjoint writable (or
    /// read-modify-write when `update` is true) spans in the linear window.
    /// Every write span is checked to be disjoint from every read span and
    /// every other write span, and every write page is verified unwatched.
    pub fn window_multi_streams<const R: usize, const W: usize>(
        &mut self,
        reads: [(u64, usize); R],
        writes: [(u64, usize); W],
        update: bool,
    ) -> Option<WindowMultiStreams<'_, R, W>> {
        let disjoint = |(a, alen): (u64, usize), (b, blen): (u64, usize)| -> bool {
            let lower_len = if a < b { alen } else { blen };
            a.abs_diff(b) >= lower_len as u64
        };
        for (wi, &w) in writes.iter().enumerate() {
            for &r in &reads {
                if !disjoint(w, r) {
                    return None;
                }
            }
            for &w2 in &writes[wi + 1..] {
                if !disjoint(w, w2) {
                    return None;
                }
            }
        }
        let write_access = if update {
            WindowAccess::Update
        } else {
            WindowAccess::Write
        };
        let mut r_ptrs = [0usize; R];
        for (i, &(addr, len)) in reads.iter().enumerate() {
            r_ptrs[i] = self.window_range(addr, len, WindowAccess::Read)?;
        }
        let mut w_ptrs = [0usize; W];
        for (i, &(addr, len)) in writes.iter().enumerate() {
            w_ptrs[i] = self.window_range(addr, len, write_access)?;
        }
        // SAFETY: the linear window preserves guest-address disjointness. Every
        // span is committed with the required permissions, no write span overlaps
        // any read span or other write span, and `&mut self` pins all mappings.
        unsafe {
            let r_slices = std::array::from_fn(|i| {
                std::slice::from_raw_parts(r_ptrs[i] as *const u8, reads[i].1)
            });
            let w_slices = std::array::from_fn(|i| {
                std::slice::from_raw_parts_mut(w_ptrs[i] as *mut u8, writes[i].1)
            });
            Some((r_slices, w_slices))
        }
    }

    /// Try an overlap-safe move entirely within unwatched writable backing.
    /// On a miss no bytes change and the caller can use ordinary read/write.
    pub fn try_window_copy(&mut self, src: u64, dst: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(from) = self.window_range(src, len, WindowAccess::Read) else {
            return false;
        };
        let Some(to) = self.window_range(dst, len, WindowAccess::Write) else {
            return false;
        };
        // SAFETY: both ranges were checked in full under an exclusive borrow.
        // ptr::copy also handles overlapping surface regions.
        unsafe { std::ptr::copy(from as *const u8, to as *mut u8, len) };
        true
    }

    /// Try a byte fill entirely within unwatched writable backing.
    /// On a miss no bytes change and the caller can fall back to guest code.
    pub fn try_window_fill(&mut self, dst: u64, byte: u8, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(to) = self.window_range(dst, len, WindowAccess::Write) else {
            return false;
        };
        // SAFETY: destination range was checked in full under an exclusive borrow.
        unsafe { std::ptr::write_bytes(to as *mut u8, byte, len) };
        true
    }

    /// Try a strided 2D image copy (`MFCopyImage` layout, supporting positive
    /// and negative strides) entirely within unwatched `LowWindow` backing.
    pub fn try_window_copy_2d(
        &mut self,
        dst: u64,
        dst_stride: i64,
        src: u64,
        src_stride: i64,
        width: usize,
        lines: usize,
    ) -> bool {
        if width == 0 || lines == 0 {
            return true;
        }
        if lines == 1 {
            return self.try_window_copy(src, dst, width);
        }
        if dst_stride > 0 && dst_stride == src_stride && dst_stride as usize == width {
            let Some(total) = width.checked_mul(lines) else {
                return false;
            };
            return self.try_window_copy(src, dst, total);
        }
        let span_bounds = |base: u64, stride: i64| -> Option<(u64, usize)> {
            let last_off = stride.checked_mul(i64::try_from(lines - 1).ok()?)?;
            let last_start = base.checked_add_signed(last_off)?;
            let min = base.min(last_start);
            let max_end = base.max(last_start).checked_add(width as u64)?;
            let total = usize::try_from(max_end.checked_sub(min)?).ok()?;
            Some((min, total))
        };
        let Some((src_min, src_span)) = span_bounds(src, src_stride) else {
            return false;
        };
        let Some((dst_min, dst_span)) = span_bounds(dst, dst_stride) else {
            return false;
        };
        let Some(src_min_host) = self.window_range(src_min, src_span, WindowAccess::Read) else {
            return false;
        };
        let Some(dst_min_host) = self.window_range(dst_min, dst_span, WindowAccess::Write) else {
            return false;
        };
        let src_base_host = src_min_host + (src - src_min) as usize;
        let dst_base_host = dst_min_host + (dst - dst_min) as usize;
        for y in 0..lines {
            let s = (src_base_host as isize + (y as isize) * (src_stride as isize)) as *const u8;
            let d = (dst_base_host as isize + (y as isize) * (dst_stride as isize)) as *mut u8;
            // SAFETY: every row lies within the checked, exclusively borrowed spans.
            unsafe { std::ptr::copy(s, d, width) };
        }
        true
    }

    fn total_mapped_pages(&self) -> usize {
        self.pages.len() + self.window.as_ref().map_or(0, |w| w.mapped_pages)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn mapping_generation(&self) -> u64 {
        self.mapping_generation
    }

    pub fn code_generation(&self) -> u64 {
        self.code_generation
    }

    pub fn page_version(&self, page_base: u64) -> Option<u64> {
        let base = page_base & !PAGE_MASK;
        if let Some(w) = &self.window
            && let Some((chunk, idx)) = w.lookup(base)
        {
            return Some(chunk.versions[idx]);
        }
        self.pages.get(&base).map(|p| p.version)
    }

    /// Record translated code bytes as watched, returning deduplicated
    /// `(page_base, version)` dependencies for cache-key binding.
    pub fn watch_code(&mut self, address: u64, len: usize) -> Vec<(u64, u64)> {
        let mut deps = Vec::new();
        if len == 0 || last_address(address, len as u64).is_err() {
            return deps;
        }
        for (at, part) in spans(address, len) {
            let base = at & !PAGE_MASK;
            let offset = (at & PAGE_MASK) as usize;
            let mask = line_mask(offset, part.len());
            if let Some(w) = &mut self.window
                && base < WINDOW_LEN
            {
                let page_idx = base as usize / PAGE_SIZE;
                let ci = page_idx / CHUNK_PAGES;
                let idx = page_idx % CHUNK_PAGES;
                if let Some(chunk) = w.chunks[ci].as_deref_mut()
                    && chunk.is_mapped(idx)
                {
                    let was_zero = chunk.watched[idx] == 0;
                    chunk.watched[idx] |= mask;
                    if was_zero && chunk.watched[idx] != 0 {
                        chunk.watched_count += 1;
                    }
                    let perms = Permissions::from_bits(chunk.perms[idx]);
                    w.flags[page_idx] = native_flag(perms, chunk.watched[idx]);
                    if deps.last().map(|&(p, _)| p) != Some(base) {
                        deps.push((base, chunk.versions[idx]));
                    }
                    continue;
                }
            }
            if let Some(page) = self.pages.get_mut(&base) {
                page.watched_lines |= mask;
                if deps.last().map(|&(p, _)| p) != Some(base) {
                    deps.push((base, page.version));
                }
            }
        }
        deps
    }

    /// Clear all translated-code line watches (for example, on full cache clear).
    pub fn clear_code_watches(&mut self) {
        if let Some(w) = &mut self.window {
            w.clear_code_watches();
        }
        for page in self.pages.values_mut() {
            page.watched_lines = 0;
        }
        self.dirty_code_pages.clear();
        self.code_generation = self.code_generation.wrapping_add(1);
    }

    /// Drain watched code pages invalidated by writes, protection changes or unmaps.
    pub fn take_dirty_code_pages(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.dirty_code_pages)
    }

    /// Raw host pointer for software-TLB population. Writes to pages containing
    /// watched code always return `None` so stores take the slow path and notify SMC.
    pub fn translate_fast(&self, page_base: u64, write: bool) -> Option<*mut u8> {
        if page_base & PAGE_MASK != 0 || canonical(page_base).is_err() {
            return None;
        }
        if let Some(w) = &self.window
            && let Some((chunk, idx)) = w.lookup(page_base)
        {
            let perms = Permissions::from_bits(chunk.perms[idx]);
            let allowed = if write {
                perms.write && chunk.watched[idx] == 0
            } else {
                perms.read
            };
            return allowed.then_some((w.base + page_base as usize) as *mut u8);
        }
        let page = self.pages.get(&page_base)?;
        let allowed = if write {
            page.permissions.write && page.watched_lines == 0
        } else {
            page.permissions.read
        };
        if allowed {
            Some(page.bytes.as_ptr() as *mut u8)
        } else {
            None
        }
    }

    /// Borrow contiguous executable bytes up to the end of the page containing `address`.
    pub fn fetch_contiguous(&self, address: u64, max_bytes: usize) -> Result<&[u8], MemoryError> {
        canonical(address)?;
        let bytes = self.page_bytes_checked(address, Access::Execute)?;
        let offset = (address & PAGE_MASK) as usize;
        let avail = (PAGE_SIZE - offset).min(max_bytes);
        Ok(&bytes[offset..offset + avail])
    }

    fn record_dirty_code(&mut self, base: u64) {
        self.code_generation = self.code_generation.wrapping_add(1);
        if !self.dirty_code_pages.contains(&base) {
            self.dirty_code_pages.push(base);
        }
    }

    /// Map a nonempty, page-aligned range. Reject overlap before allocating any
    /// page so callers cannot clobber existing data by mapping over it.
    pub fn map_zeroed(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        let pages = page_range(address, len)?;
        let count = usize::try_from(len / PAGE_SIZE as u64).map_err(|_| MemoryError::PageLimit)?;
        if count > self.max_pages - self.total_mapped_pages() {
            return Err(MemoryError::PageLimit);
        }
        let end = address.saturating_add(len);
        let sparse_hit = self.pages.range(address..end).next().map(|(&b, _)| b);
        let low_hit = self
            .window
            .as_ref()
            .and_then(|w| w.first_mapped_in(address, end));
        if let Some(base) = match (low_hit, sparse_hit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        } {
            return Err(MemoryError::AlreadyMapped(base));
        }
        let win_committed = self.window.as_mut().is_some_and(|w| w.commit(address, len));
        if win_committed {
            let w = self.window.as_mut().unwrap();
            let win_end = end.min(WINDOW_LEN) as usize;
            let mut cur = address as usize;
            while cur < win_end {
                if w.flags[cur / PAGE_SIZE] != NEEDS_ZERO {
                    cur += PAGE_SIZE;
                    continue;
                }
                let run_start = cur;
                cur += PAGE_SIZE;
                while cur < win_end && w.flags[cur / PAGE_SIZE] == NEEDS_ZERO {
                    cur += PAGE_SIZE;
                }
                // SAFETY: committed above. Overlap was rejected before
                // touching these pages, including host-page siblings.
                unsafe {
                    std::ptr::write_bytes((w.base + run_start) as *mut u8, 0, cur - run_start);
                }
            }
            w.map_range(address, end, permissions);
            if end > WINDOW_LEN {
                let sparse_start = address.max(WINDOW_LEN);
                for base in (sparse_start..end).step_by(PAGE_SIZE) {
                    self.pages.insert(
                        base,
                        Page {
                            permissions,
                            bytes: Box::new([0; PAGE_SIZE]),
                            version: 1,
                            watched_lines: 0,
                        },
                    );
                }
            }
        } else {
            for base in pages {
                self.pages.insert(
                    base,
                    Page {
                        permissions,
                        bytes: Box::new([0; PAGE_SIZE]),
                        version: 1,
                        watched_lines: 0,
                    },
                );
            }
        }
        self.mapping_generation = self.mapping_generation.wrapping_add(1);
        Ok(())
    }

    pub fn protect(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        self.ensure_all_mapped(address, len)?;
        let end = address.saturating_add(len);
        let mut dirty = Vec::new();
        if let Some(w) = &mut self.window {
            w.protect_range(address, end, permissions, &mut dirty);
        }
        let sparse_keys: Vec<u64> = self.pages.range(address..end).map(|(&b, _)| b).collect();
        for base in sparse_keys {
            let page = self.pages.get_mut(&base).unwrap();
            page.permissions = permissions;
            page.version = page.version.wrapping_add(1);
            if page.watched_lines != 0 {
                dirty.push(base);
            }
        }
        self.mapping_generation = self.mapping_generation.wrapping_add(1);
        for base in dirty {
            self.record_dirty_code(base);
        }
        Ok(())
    }

    pub fn unmap(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        self.ensure_all_mapped(address, len)?;
        let end = address.saturating_add(len);
        let mut dirty = Vec::new();
        if let Some(w) = &mut self.window {
            w.unmap_range(address, end, &mut dirty);
        }
        let sparse_keys: Vec<u64> = self.pages.range(address..end).map(|(&b, _)| b).collect();
        for base in sparse_keys {
            if let Some(removed) = self.pages.remove(&base)
                && removed.watched_lines != 0
            {
                dirty.push(base);
            }
        }
        if let Some(window) = &mut self.window {
            window.release(address, len);
        }
        self.mapping_generation = self.mapping_generation.wrapping_add(1);
        for base in dirty {
            self.record_dirty_code(base);
        }
        Ok(())
    }

    /// Permissions of the page that contains `address`, if that page is mapped.
    pub fn page_permissions(&self, address: u64) -> Option<Permissions> {
        let base = address & !PAGE_MASK;
        if let Some(w) = &self.window
            && let Some((chunk, idx)) = w.lookup(base)
        {
            return Some(Permissions::from_bits(chunk.perms[idx]));
        }
        self.pages.get(&base).map(|page| page.permissions)
    }

    /// Lowest mapped page at or above `address`.
    pub fn next_mapped_page(&self, address: u64) -> Option<u64> {
        let page = address & !PAGE_MASK;
        let low = self.window.as_ref().and_then(|w| w.next_mapped_page(page));
        let sparse = self.pages.range(page..).next().map(|(&base, _)| base);
        match (low, sparse) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// On error, the caller's output is not changed.
    pub fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        if let Some(src) = self.window_bytes(address, out.len()) {
            out.copy_from_slice(src);
            return Ok(());
        }
        self.preflight(address, out.len(), Access::Read)?;
        for (at, bytes) in spans(address, out.len()) {
            let offset = (at & PAGE_MASK) as usize;
            let page_bytes = self.page_bytes_checked(at, Access::Read)?;
            let len = bytes.len();
            out[bytes].copy_from_slice(&page_bytes[offset..offset + len]);
        }
        Ok(())
    }

    /// Reject a range that is unmapped or lacks `access` permission.
    pub fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        let required = match access {
            Access::Read => WindowAccess::Read,
            Access::Write => WindowAccess::Write,
            Access::Execute => return self.preflight(address, len, access),
        };
        if self.window_range(address, len, required).is_some() {
            return Ok(());
        }
        self.preflight(address, len, access)
    }

    /// Check every destination page before writing any guest bytes.
    pub fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if let Some(at) = self.window_range(address, bytes.len(), WindowAccess::Write) {
            // SAFETY: the exclusive borrow covers all destination pages, and
            // their native write bits rule out code watches and sparse pages.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
            return Ok(());
        }
        self.preflight(address, bytes.len(), Access::Write)?;
        let mut dirty = Vec::new();
        for (at, part) in spans(address, bytes.len()) {
            let base = at & !PAGE_MASK;
            let offset = (at & PAGE_MASK) as usize;
            let len = part.len();
            if let Some(w) = &mut self.window {
                let w_base = w.base;
                if let Some((chunk, idx)) = w.lookup_mut(base) {
                    let dst_ptr = (w_base + at as usize) as *mut u8;
                    // SAFETY: `preflight` verified the page is mapped and writable
                    // in `LowWindow`, and `self` is exclusively borrowed.
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes[part].as_ptr(), dst_ptr, len);
                    }
                    if chunk.watched[idx] & line_mask(offset, len) != 0 {
                        chunk.versions[idx] = chunk.versions[idx].wrapping_add(1);
                        dirty.push(base);
                    }
                    continue;
                }
            }
            let page = self.pages.get_mut(&base).unwrap();
            page.bytes[offset..offset + len].copy_from_slice(&bytes[part]);
            if page.watched_lines & line_mask(offset, len) != 0 {
                page.version = page.version.wrapping_add(1);
                dirty.push(base);
            }
        }
        for base in dirty {
            self.record_dirty_code(base);
        }
        Ok(())
    }

    fn ensure_all_mapped(&self, address: u64, len: u64) -> Result<(), MemoryError> {
        let pages = page_range(address, len)?;
        let end = address.saturating_add(len);
        // Fast path: range wholly inside `LowWindow` with no sparse entries in range.
        if let Some(w) = &self.window
            && end <= WINDOW_LEN
            && self.pages.range(address..end).next().is_none()
        {
            if let Some(missing) = w.first_unmapped_in(address, end) {
                return Err(MemoryError::Unmapped(missing));
            }
            return Ok(());
        }
        for base in pages {
            let in_low = self
                .window
                .as_ref()
                .is_some_and(|w| w.lookup(base).is_some());
            if !in_low && !self.pages.contains_key(&base) {
                return Err(MemoryError::Unmapped(base));
            }
        }
        Ok(())
    }

    fn page_bytes_checked(
        &self,
        address: u64,
        access: Access,
    ) -> Result<&[u8; PAGE_SIZE], MemoryError> {
        let base = address & !PAGE_MASK;
        if let Some(w) = &self.window
            && let Some((chunk, idx)) = w.lookup(base)
        {
            let perms = Permissions::from_bits(chunk.perms[idx]);
            if !perms.allows(access) {
                return Err(MemoryError::PermissionDenied { address, access });
            }
            // SAFETY: page is mapped in `LowWindow` and exclusively owned by `self`.
            return Ok(unsafe { &*((w.base + base as usize) as *const [u8; PAGE_SIZE]) });
        }
        let page = self
            .pages
            .get(&base)
            .ok_or(MemoryError::Unmapped(address))?;
        if !page.permissions.allows(access) {
            return Err(MemoryError::PermissionDenied { address, access });
        }
        Ok(&page.bytes)
    }

    fn preflight(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        if len != 0 {
            last_address(address, len as u64)?;
            for (at, _) in spans(address, len) {
                self.page_bytes_checked(at, access)?;
            }
        }
        Ok(())
    }

    /// Give a bounded instruction view using the existing checked execute fetch.
    pub fn with_executable_bytes<T>(
        &self,
        address: u64,
        use_bytes: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, MemoryError> {
        let fetch = self.fetch(address);
        if fetch.bytes().is_empty()
            && let Some(error) = fetch.stopped
        {
            return Err(error);
        }
        Ok(use_bytes(fetch.bytes()))
    }

    /// Read at most one instruction's executable bytes, recording the first
    /// inaccessible address without turning a complete shorter instruction
    /// into a fetch fault.
    pub(super) fn fetch(&self, address: u64) -> Fetch {
        let mut buf = [0; FETCH_LEN];
        let mut len = 0;
        let mut copy = || {
            while len < FETCH_LEN {
                let at = address
                    .checked_add(len as u64)
                    .ok_or(MemoryError::AddressOverflow)?;
                canonical(at)?;
                let page_bytes = self.page_bytes_checked(at, Access::Execute)?;
                let offset = (at & PAGE_MASK) as usize;
                let take = (PAGE_SIZE - offset).min(FETCH_LEN - len);
                buf[len..len + take].copy_from_slice(&page_bytes[offset..offset + take]);
                len += take;
            }
            Ok(())
        };
        let stopped = copy().err();
        Fetch { buf, len, stopped }
    }
}

pub(super) struct Fetch {
    buf: [u8; FETCH_LEN],
    len: usize,
    pub(super) stopped: Option<MemoryError>,
}

impl Fetch {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

pub(super) fn canonical(address: u64) -> Result<(), MemoryError> {
    if address <= LOW_END || address >= HIGH_START {
        Ok(())
    } else {
        Err(MemoryError::NonCanonical(address))
    }
}

// Nonempty ranges only. The full span must stay in one canonical half.
fn last_address(address: u64, len: u64) -> Result<u64, MemoryError> {
    canonical(address)?;
    let last = address
        .checked_add(len - 1)
        .ok_or(MemoryError::AddressOverflow)?;
    if address <= LOW_END && last > LOW_END {
        return Err(MemoryError::NonCanonical(LOW_END + 1));
    }
    Ok(last)
}

fn page_range(address: u64, len: u64) -> Result<impl Iterator<Item = u64> + Clone, MemoryError> {
    if len == 0 || (address | len) & PAGE_MASK != 0 {
        return Err(MemoryError::InvalidPageRange);
    }
    let last = last_address(address, len)?;
    Ok((address..=last & !PAGE_MASK).step_by(PAGE_SIZE))
}

// The caller validates the nonempty range first.
fn spans(address: u64, len: usize) -> impl Iterator<Item = (u64, Range<usize>)> {
    let mut done = 0;
    from_fn(move || {
        if done == len {
            return None;
        }
        let at = address + done as u64;
        let offset = (at & PAGE_MASK) as usize;
        let start = done;
        done += (PAGE_SIZE - offset).min(len - done);
        Some((at, start..done))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_2345_6000;
    const PAGE: u64 = PAGE_SIZE as u64;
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

    // spec: EXEC-AMD64-3
    #[test]
    fn window_permission_groups_require_every_requested_bit_on_every_page() {
        for len in [1, 2, 3, 7, 8, 15, 16, 63, 255, 256, 257, 513] {
            let mut flags = vec![3; len];
            assert!(pages_allow(&flags, WindowAccess::Update));
            for i in 0..len {
                for bits in [0, 1, 2, NEEDS_ZERO] {
                    flags[i] = bits;
                    assert_eq!(pages_allow(&flags, WindowAccess::Read), bits == 1);
                    assert_eq!(pages_allow(&flags, WindowAccess::Write), bits == 2);
                    assert!(!pages_allow(&flags, WindowAccess::Update));
                }
                flags[i] = 3;
            }
        }
    }

    // spec: EXEC-AMD64-3
    #[test]
    fn bulk_window_checks_the_whole_span_and_preserves_code_watches() {
        let mut m = GuestAddressSpace::new_windowed(8);
        if m.window.is_none() {
            return;
        }
        m.map_zeroed(BASE, 3 * PAGE, RW).unwrap();
        let at = BASE + PAGE - 3;
        m.window_bytes_mut(at, 6)
            .unwrap()
            .copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert!(m.window_streams(at, at + 1, 5).is_none());
        assert!(m.window_streams(at + 1, at, 5).is_none());
        assert!(m.window_streams(BASE, at, 6).is_some());
        for (src, dst, a, b) in [(BASE, BASE + 8, 8, 24), (BASE + 8, BASE, 24, 8)] {
            let (input, output) = m.window_stream_ranges(src, a, dst, b).unwrap();
            assert_eq!((input.len(), output.len()), (a, b));
            assert!(m.window_stream_ranges(src, a + 1, dst, b + 1).is_none());
        }
        assert!(m.window_stream_ranges(BASE, 8, BASE, 1).is_none());
        assert!(m.window_stream_ranges(BASE, 8, u64::MAX, 2).is_none());
        assert!(m.try_window_copy(at, at + 1, 5));
        assert_eq!(m.window_bytes(at, 6).unwrap(), [1, 1, 2, 3, 4, 5]);
        // Strided 2D copy with negative destination stride flips row order.
        m.write(BASE, &[10, 11, 12, 13, 0, 0, 0, 0, 20, 21, 22, 23])
            .unwrap();
        assert!(m.try_window_copy_2d(BASE + 0x120, -16, BASE, 8, 4, 2));
        assert_eq!(m.window_bytes(BASE + 0x120, 4).unwrap(), [10, 11, 12, 13]);
        assert_eq!(m.window_bytes(BASE + 0x110, 4).unwrap(), [20, 21, 22, 23]);
        m.protect(BASE + PAGE, PAGE, RO).unwrap();
        assert!(m.window_bytes_mut(at, 6).is_none());
        assert!(m.window_streams(BASE, at, 6).is_none());
        assert!(!m.try_window_copy(BASE, at, 6));
        assert!(m.write(at, &[0; 6]).is_err());
        assert_eq!(m.window_bytes(at, 6).unwrap(), [1, 1, 2, 3, 4, 5]);
        m.protect(BASE + PAGE, PAGE, Permissions { read: false, ..RW })
            .unwrap();
        assert!(m.window_bytes_mut(at, 6).is_none());
        m.protect(BASE + PAGE, PAGE, RW).unwrap();
        m.watch_code(BASE + PAGE, 4);
        let generation = m.code_generation();
        assert!(m.window_bytes_mut(at, 6).is_none());
        assert!(m.window_streams(BASE, at, 6).is_none());
        assert!(!m.try_window_copy(BASE, at, 6));
        m.write(at, &[0; 6]).unwrap();
        assert_ne!(m.code_generation(), generation);
        m.unmap(BASE + PAGE, PAGE).unwrap();
        assert!(m.window_bytes(at, 6).is_none());
        assert!(m.window_bytes(u64::MAX, 2).is_none());
        assert!(!m.try_window_copy(at, BASE, 6));
        let mut out = [42; 6];
        assert!(m.read(at, &mut out).is_err());
        assert_eq!(out, [42; 6]);
    }

    #[test]
    fn low_window_respects_subpages_watches_and_remaps() {
        let mut m = GuestAddressSpace::new_windowed(8);
        if m.window.is_none() {
            return;
        }
        m.map_zeroed(BASE, 4 * PAGE, RW).unwrap();
        m.write(BASE, &[31]).unwrap();
        m.write(BASE + PAGE, &[42]).unwrap();
        let flags = |m: &GuestAddressSpace, at: u64| {
            m.window.as_ref().unwrap().flags[at as usize / PAGE_SIZE]
        };
        assert_eq!(flags(&m, BASE), 3);
        m.protect(BASE, PAGE, RO).unwrap();
        assert_eq!(flags(&m, BASE), 1);
        m.watch_code(BASE + PAGE, 1);
        assert_eq!(flags(&m, BASE + PAGE), 1);
        m.clear_code_watches();
        assert_eq!(flags(&m, BASE + PAGE), 3);
        m.unmap(BASE + PAGE, PAGE).unwrap();
        assert_eq!(flags(&m, BASE + PAGE), NEEDS_ZERO);
        m.map_zeroed(BASE + PAGE, PAGE, RW).unwrap();
        let mut data = [0; 1];
        m.read(BASE, &mut data).unwrap();
        assert_eq!(data, [31]);
        m.read(BASE + PAGE, &mut data).unwrap();
        assert_eq!(data, [0]);
        m.unmap(BASE, 4 * PAGE).unwrap();
        m.map_zeroed(BASE, 4 * PAGE, RW).unwrap();
        m.read(BASE, &mut data).unwrap();
        assert_eq!(data, [0]);
        m.map_zeroed(WINDOW_LEN - PAGE, 2 * PAGE, RW).unwrap();
        m.write(WINDOW_LEN - 1, &[10, 20]).unwrap();
        let mut cross = [0; 2];
        m.read(WINDOW_LEN - 1, &mut cross).unwrap();
        assert_eq!(cross, [10, 20]);
    }

    // spec: EXEC-AMD64-3
    #[test]
    fn mappings_are_checked_before_they_change_any_page() {
        let mut m = GuestAddressSpace::new(4);
        m.map_zeroed(BASE + PAGE, PAGE, RW).unwrap();
        assert_eq!(
            m.map_zeroed(BASE, 2 * PAGE, RW),
            Err(MemoryError::AlreadyMapped(BASE + PAGE))
        );
        assert_eq!(m.write(BASE, &[1]), Err(MemoryError::Unmapped(BASE)));
        assert_eq!(
            m.protect(BASE + PAGE, 2 * PAGE, RO),
            Err(MemoryError::Unmapped(BASE + 2 * PAGE))
        );
        assert_eq!(
            m.unmap(BASE + PAGE, 2 * PAGE),
            Err(MemoryError::Unmapped(BASE + 2 * PAGE))
        );
        m.write(BASE + PAGE, &[1]).unwrap();
        assert_eq!(
            m.map_zeroed(BASE + 2 * PAGE, 4 * PAGE, RO),
            Err(MemoryError::PageLimit)
        );
        assert_eq!(
            m.read(BASE + 2 * PAGE, &mut [0]),
            Err(MemoryError::Unmapped(BASE + 2 * PAGE))
        );
        m.unmap(BASE + PAGE, PAGE).unwrap();
        m.map_zeroed(BASE + PAGE, PAGE, RW).unwrap();
        let mut zero = [1];
        m.read(BASE + PAGE, &mut zero).unwrap();
        assert_eq!(zero, [0]);
    }

    // spec: EXEC-AMD64-3
    #[test]
    fn canonical_mapping_and_address_overflow_are_distinct() {
        let mut m = GuestAddressSpace::new(2);
        assert_eq!(
            m.map_zeroed(LOW_END & !PAGE_MASK, 2 * PAGE, RW),
            Err(MemoryError::NonCanonical(LOW_END + 1))
        );
        let last_page = !PAGE_MASK;
        assert_eq!(
            m.map_zeroed(last_page, 2 * PAGE, RW),
            Err(MemoryError::AddressOverflow)
        );
        m.map_zeroed(last_page, PAGE, RW).unwrap();
        m.write(u64::MAX, &[7]).unwrap();
        assert_eq!(
            m.write(u64::MAX, &[0, 0]),
            Err(MemoryError::AddressOverflow)
        );
        let mut value = [0];
        m.read(u64::MAX, &mut value).unwrap();
        assert_eq!(value, [7]);
    }

    // spec: EXEC-AMD64-3
    #[test]
    fn crossing_denied_pages_keeps_memory_and_read_output_intact() {
        let mut m = GuestAddressSpace::new(2);
        m.map_zeroed(BASE, 2 * PAGE, RW).unwrap();
        let edge = BASE + PAGE - 1;
        m.write(edge, &[7, 9]).unwrap();
        m.protect(BASE + PAGE, PAGE, RO).unwrap();
        assert_eq!(
            m.write(edge, &[4, 5]),
            Err(MemoryError::PermissionDenied {
                address: BASE + PAGE,
                access: Access::Write,
            })
        );
        let mut output = [0, 0];
        m.read(edge, &mut output).unwrap();
        assert_eq!(output, [7, 9]);
        m.protect(BASE + PAGE, PAGE, Permissions::default())
            .unwrap();
        assert_eq!(
            m.read(edge, &mut output),
            Err(MemoryError::PermissionDenied {
                address: BASE + PAGE,
                access: Access::Read,
            })
        );
        assert_eq!(output, [7, 9]);
    }

    #[test]
    fn code_watch_and_fast_translation_enforce_smc_invalidation() {
        let mut m1 = GuestAddressSpace::new(4);
        let mut m2 = GuestAddressSpace::new(4);
        assert_ne!(m1.id(), m2.id());
        let g0 = m1.mapping_generation();
        let rx = Permissions {
            read: true,
            write: true,
            execute: true,
        };
        m1.map_zeroed(BASE, 2 * PAGE, rx).unwrap();
        assert!(m1.mapping_generation() > g0);
        m1.write(BASE, &[0x90; 8]).unwrap();
        assert!(m1.translate_fast(BASE, false).is_some());
        assert!(m1.translate_fast(BASE, true).is_some());
        assert!(m1.translate_fast(BASE + 1, false).is_none());

        let deps = m1.watch_code(BASE, 8);
        assert_eq!(deps, vec![(BASE, 1)]);
        // Read stays fast; write MUST drop to slow path once any line is watched.
        assert!(m1.translate_fast(BASE, false).is_some());
        assert!(m1.translate_fast(BASE, true).is_none());
        assert!(m1.translate_fast(BASE + PAGE, true).is_some());

        // Writing a disjoint 64-byte line on the same page keeps the code version.
        let cg0 = m1.code_generation();
        m1.write(BASE + 128, &[0xaa]).unwrap();
        assert_eq!(m1.code_generation(), cg0);
        assert!(m1.take_dirty_code_pages().is_empty());

        // Writing a watched line bumps page version and records dirty code page.
        m1.write(BASE + 4, &[0xc3]).unwrap();
        assert!(m1.code_generation() > cg0);
        assert_eq!(m1.page_version(BASE), Some(2));
        assert_eq!(m1.take_dirty_code_pages(), vec![BASE]);
        assert!(m1.take_dirty_code_pages().is_empty());

        // Protecting or unmapping a watched page reports it dirty too.
        m1.protect(BASE, PAGE, RO).unwrap();
        assert_eq!(m1.page_version(BASE), Some(3));
        assert_eq!(m1.take_dirty_code_pages(), vec![BASE]);
        assert!(m1.translate_fast(BASE, false).is_some());
        assert!(m1.translate_fast(BASE, true).is_none());
        assert!(m1.fetch_contiguous(BASE, 64).is_err());

        m1.unmap(BASE, PAGE).unwrap();
        assert_eq!(m1.take_dirty_code_pages(), vec![BASE]);
        assert!(m1.translate_fast(BASE, false).is_none());
        m2.clear_code_watches();
    }

    // spec: EXEC-AMD64-3
    #[test]
    fn low_window_warm_pool_reuses_zeroed_pages_and_evicts_past_cap() {
        let mut m = GuestAddressSpace::new_windowed(64 * 1024);
        let Some(granule) = m.window.as_ref().map(|w| w.granule) else {
            return;
        };
        let chunk = (8usize << 20).next_multiple_of(granule) as u64;
        let hot_base = 0x3_04f0_0000u64 & !(granule as u64 - 1);

        // Repeatedly map, dirty, and unmap the exact same 8 MiB range more than
        // enough times to overflow WARM_UNMAPPED_BYTES if duplicates were queued.
        for iter in 0..20u8 {
            m.map_zeroed(hot_base, chunk, RW).unwrap();
            assert_eq!(m.next_mapped_page(hot_base - PAGE), Some(hot_base));
            let mut probe = [0xaa; 64];
            m.read(hot_base, &mut probe).unwrap();
            assert_eq!(probe, [0; 64], "remap {iter} must observe zeroes");
            m.read(hot_base + chunk - 64, &mut probe).unwrap();
            assert_eq!(probe, [0; 64], "tail of remap {iter} must observe zeroes");

            assert!(m.try_window_fill(hot_base, iter + 1, 64));
            assert!(m.try_window_copy(hot_base, hot_base + chunk - 64, 64));
            m.read(hot_base + chunk - 64, &mut probe).unwrap();
            assert_eq!(probe, [iter + 1; 64]);

            m.unmap(hot_base, chunk).unwrap();
            assert_eq!(m.next_mapped_page(hot_base), None);
            assert_eq!(
                m.read(hot_base, &mut probe),
                Err(MemoryError::Unmapped(hot_base))
            );
            let w = m.window.as_ref().unwrap();
            assert_eq!(w.flags[hot_base as usize / PAGE_SIZE], NEEDS_ZERO);
            assert!(
                w.is_granule_committed(hot_base as usize / granule),
                "hot range must stay warm across repeated reuse without self-eviction"
            );
            assert_eq!(w.warm_bytes, chunk as usize);
        }

        // Now allocate and release > WARM_UNMAPPED_BYTES of distinct ranges so the
        // older hot range gets evicted back to PROT_NONE.
        let mut cursor = hot_base + chunk;
        let mut released = chunk as usize;
        while released <= WARM_UNMAPPED_BYTES {
            m.map_zeroed(cursor, chunk, RW).unwrap();
            m.unmap(cursor, chunk).unwrap();
            cursor += chunk;
            released += chunk as usize;
        }
        let w = m.window.as_ref().unwrap();
        assert!(w.warm_bytes <= WARM_UNMAPPED_BYTES);
        assert!(
            !w.is_granule_committed(hot_base as usize / granule),
            "oldest warm range must be evicted once cap is exceeded"
        );
        // Remapping after eviction re-commits cleanly and stays zeroed.
        m.map_zeroed(hot_base, chunk, RW).unwrap();
        let mut probe = [0xff; 16];
        m.read(hot_base, &mut probe).unwrap();
        assert_eq!(probe, [0; 16]);
    }
}
