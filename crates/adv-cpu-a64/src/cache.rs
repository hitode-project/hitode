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
        Some(self.exec.as_ptr() as usize)
    }

    /// Appends `words` and returns their executable address, or `None` when
    /// they do not fit.
    pub fn append(&mut self, words: &[u32]) -> Option<usize> {
        let bytes = words.len() * 4;
        if !self.ensure(bytes) {
            return None;
        }
        let address = self.next();
        self.emit_at(self.used, words);
        self.used += bytes;
        Some(address)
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
}
