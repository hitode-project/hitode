use crate::backend::{HostAccess, Pinned};
use crate::shared_memory::{FileIdentity, FilePageIdentity, SharedAllocation};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod fast;
mod locks;
mod page_map;
mod read_watch;
mod spans;

pub use fast::FastPermissions;
pub use read_watch::ReadObservation;
pub use spans::WINDOW_SPAN_WORDS;

pub const PAGE_SIZE: usize = 4096;

/// Why [`Memory::peek`] stopped before the bytes it was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unready {
    /// Unmapped, outside the window, or not readable by the guest.
    Unreadable,
    /// A file page whose bytes have not been read yet.
    NotRead,
}

/// Each window counts epochs in a private range, so a version stamped in one
/// window never matches another, even one at a reused host address.
fn epoch_origin() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed) << EPOCH_BITS
}
const EPOCH_BITS: u32 = 40;
/// Changed byte ranges kept between refreshes; more compare whole code.
pub const DIRTY_RANGES: usize = 64;

/// Split a window range into (page, in-page byte range) pieces.
fn page_spans(
    range: std::ops::Range<usize>,
) -> impl Iterator<Item = (usize, std::ops::Range<usize>)> {
    let mut at = range.start;
    std::iter::from_fn(move || {
        (at < range.end).then(|| {
            let page = at / PAGE_SIZE;
            let stop = range.end.min((page + 1) * PAGE_SIZE);
            let span = (page, at % PAGE_SIZE..stop - page * PAGE_SIZE);
            at = stop;
            span
        })
    })
}

/// The (word, mask) pairs covering a byte range of a page's code bitmap.
fn bit_words(bytes: std::ops::Range<usize>) -> impl Iterator<Item = (usize, u64)> {
    (bytes.start / 64..bytes.end.div_ceil(64)).map(move |word| {
        let low = bytes.start.max(word * 64) - word * 64;
        let high = bytes.end.min((word + 1) * 64) - word * 64;
        (word, (u64::MAX >> (64 - (high - low))) << low)
    })
}
pub const READ: u8 = 1;
pub const WRITE: u8 = 2;
pub const EXEC: u8 = 4;
/// Internal execution barrier; never exposed as a guest protection flag.
pub const SHARED: u8 = 8;
/// A shared PCM page has a stable alias at base + guest offset. Access must
/// still use aligned word atomics, including masked updates at byte edges.
pub const AUDIO: u8 = 16;
/// A SHARED storage page the guest window shows (unix): translated code
/// accesses it as ordinary memory, and the rest of `Memory` through its
/// storage, which holds the same bytes.
pub const LINEAR: u8 = 128;
/// Derived grants in immutable native metadata, never guest protection flags.
pub const FAST_READ: u8 = READ << 5;
pub const FAST_WRITE: u8 = WRITE << 5;

enum SharedPage {
    /// Host shared memory: PCM buffers, counters or a shared file view.
    Storage {
        storage: Arc<SharedAllocation>,
        offset: usize,
    },
    File {
        page: std::rc::Rc<crate::backend::FilePage>,
        copy_on_write: bool,
    },
}

impl SharedPage {
    fn read_into(&self, offset: usize, out: &mut [u8]) -> Result<(), String> {
        match self {
            Self::Storage {
                storage,
                offset: base,
            } => {
                crate::backend::SharedReadView::copy_into(storage.as_ref(), base + offset, out);
            }
            Self::File { page, .. } => return page.read_into(offset, out),
        }
        Ok(())
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), String> {
        match self {
            Self::Storage {
                storage,
                offset: base,
            } => {
                if !storage.writable() {
                    return Err("write to a read-only shared file view".into());
                }
                storage.store_bytes(*base + offset, bytes);
            }
            Self::File {
                page,
                copy_on_write,
            } => {
                debug_assert!(
                    !*copy_on_write,
                    "COW pages must be prepared before committing a write"
                );
                page.write(offset, bytes)?;
            }
        }
        Ok(())
    }

    fn file_page(&self) -> bool {
        match self {
            Self::Storage { .. } => false,
            Self::File { .. } => true,
        }
    }

    fn identity(&self) -> (u8, usize, usize) {
        match self {
            Self::Storage { storage, offset } => (0, Arc::as_ptr(storage) as usize, *offset),
            Self::File { page, .. } => (1, std::rc::Rc::as_ptr(page) as usize, 0),
        }
    }
}

/// A watch on guest bytes until a committed write meets them.
struct WriteWatch {
    watch: u64,
    /// Bytes from the window's base.
    range: std::ops::Range<usize>,
    learning: Option<LearningWatch>,
}

struct LearningWatch {
    generation: u64,
    exempt: Vec<WriteExemption>,
    stop_on_commit: bool,
}

/// A proved irrelevant store of a learning window at one code version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteExemption {
    pub writer: u32,
    pub address: u32,
    pub len: u32,
    pub caller: Option<WriteCaller>,
}

/// The caller's return address at a known stack slot of the writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteCaller {
    pub stack_offset: i32,
    pub return_address: u32,
}

/// Committed work on learning windows, independent of ordinary watches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LearningWrites {
    pub opened: u64,
    pub consumed: u64,
    pub exempt: u64,
    pub protection_switches: u64,
}

/// A bounded, immutable copy of code at a committed writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriterCode {
    pub base: u32,
    pub writer: u32,
    pub bytes: Vec<u8>,
}

impl WriteWatch {
    fn pages(&self) -> std::ops::Range<usize> {
        self.range.start / PAGE_SIZE..(self.range.end - 1) / PAGE_SIZE + 1
    }
}

/// How a write watch ended (EXEC-WATCH-1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteEvent {
    /// A committed write met the watch: the guest bytes it wrote there,
    /// and the address of the guest instruction that wrote them, `None`
    /// for a host write.
    Wrote {
        watch: u64,
        address: u32,
        len: u32,
        writer: Option<u32>,
    },
    /// The watched bytes were unmapped first.
    Ended { watch: u64 },
}

/// A guest store that consumed a watch before the next instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteStop {
    pub watch: u64,
    pub address: u32,
    pub len: u32,
    pub writer: u32,
}

#[derive(Clone, Copy)]
struct HostRange {
    first: u32,
    last: u32,
    generation: u64,
    committed: bool,
    protection: u8,
    flags: u8,
    watched: bool,
    resident: bool,
    // The first page retains the storage; its lookup is O(1) on a cache hit.
    storage_offset: usize,
}

impl HostRange {
    const EMPTY: Self = Self {
        first: u32::MAX,
        last: u32::MAX,
        generation: 0,
        committed: true,
        protection: u8::MAX,
        flags: 0,
        watched: false,
        resident: false,
        storage_offset: usize::MAX,
    };
}

/// A fixed, page-aligned guest window. Both executors borrow this same allocation.
pub struct Memory {
    pub base: u32,
    pub len: usize,
    pub ptr: NonNull<u8>,
    pub perms: Arc<Vec<u8>>,
    pub fast: FastPermissions,
    pub epoch: u64,
    map_generation: u64,
    host_range: [Cell<HostRange>; 8],
    host_access: Cell<HostAccess>,
    host_diagnostics: bool,
    /// Owner-specific validation stamp for Tier 0 page dependencies.
    pub(crate) code_generation: u64,
    /// Allocation identity survives moves and cannot alias a reused host address.
    pub versions: Vec<u64>,
    /// Store barriers owned by the controller, not guest protection: pages
    /// that hold code observations or write watches.
    watched: Vec<bool>,
    /// Bytes of each watched page that were fetched or captured as code.
    code: BTreeMap<usize, Box<[u64; PAGE_SIZE / 64]>>,
    /// The 64-byte lines of each page that hold such bytes or that a write
    /// watch covers, bit `i` for line `i`, so translated stores can tell
    /// ordinary data on a watched page.
    code_lines: Vec<u64>,
    /// Live write watches (EXEC-WATCH-1), few at a time.
    write_watches: Vec<WriteWatch>,
    read_watches: Vec<read_watch::Watch>,
    learning_writes: LearningWrites,
    /// Caller matches for the instruction being replayed on the owner.
    write_callers: Vec<(u64, usize)>,
    write_stops: Vec<WriteStop>,
    learning_sites: Vec<(u64, u32, u64)>,
    /// What ended write watches, oldest first, until the owner takes them.
    write_events: Vec<WriteEvent>,
    plain_pages: Vec<Cell<u64>>,
    window_spans: Option<spans::WindowSpans>,
    pub mapped: Arc<Vec<bool>>,
    /// Pages changed since the controller last looked, each with its version
    /// before the first change, and the changed bytes while they stay few.
    pub dirty_pages: BTreeMap<u32, u64>,
    /// 64-byte line bitmask of writes per dirty watched page; never overflows.
    pub dirty_lines: BTreeMap<u32, u64>,
    pub dirty_ranges: Option<Vec<(u32, usize)>>,
    reservation: Option<crate::virtual_memory::Reservation>,
    shared_pages: page_map::PageMap<SharedPage>,
    coherent: BTreeSet<usize>,
    aliases: BTreeMap<FilePageIdentity, BTreeSet<usize>>,
    /// Owned snapshots have no external alias. SHARED is only their first-store
    /// barrier, retired by the same transactional store preparation as COPY.
    private_copy_pages: Vec<Option<bool>>,
    /// Advances whenever an owned snapshot page takes its first write or is
    /// unmapped, so callers can tell that every unwritten page stayed so.
    private_copy_epoch: u64,
    /// File pages whose bytes live in this window's committed pages.
    resident: BTreeMap<usize, std::rc::Rc<crate::backend::FilePage>>,
    resident_pages: Vec<bool>,

    /// The window `reservation` is placed in; declared after it so the
    /// reservation hands its range back first.
    #[cfg(unix)]
    window: Option<Arc<crate::virtual_memory::GuestWindow>>,
    /// This memory's identity among those sharing a compact window.
    #[cfg(unix)]
    tenant: usize,
}

impl Memory {
    pub fn map_generation(&self) -> u64 {
        self.map_generation
    }

    /// Enable memory-work accounting with the execution owner's diagnostics.
    pub fn count_host_access(&mut self, enabled: bool) {
        self.host_diagnostics = enabled;
    }

    pub fn host_access(&self) -> HostAccess {
        self.host_access.get()
    }

    #[inline]
    fn count_read(&self, len: usize) {
        if self.host_diagnostics {
            let mut counts = self.host_access.get();
            counts.reads += 1;
            counts.read_bytes += len as u64;
            self.host_access.set(counts);
        }
    }

    #[inline]
    fn count_write(&self, len: usize) {
        if self.host_diagnostics {
            let mut counts = self.host_access.get();
            counts.writes += 1;
            counts.written_bytes += len as u64;
            self.host_access.set(counts);
        }
    }

    #[inline]
    fn host_range(&self, range: &std::ops::Range<usize>) -> HostRange {
        if range.is_empty() {
            return HostRange::EMPTY;
        }
        let first = (range.start / PAGE_SIZE) as u32;
        let last = ((range.end - 1) / PAGE_SIZE) as u32;
        let cached = self.host_range[first as usize & 7].get();
        if (cached.first, cached.last, cached.generation) == (first, last, self.map_generation) {
            return cached;
        }
        self.walk_host_range(first, last)
    }

    #[inline]
    fn include_host_page(&self, info: &mut HostRange, page: usize) {
        info.committed &= self.mapped[page];
        info.protection &= self.perms[page];
        info.flags |= self.perms[page];
        info.watched |= self.watched[page];
        info.resident |= self.resident_pages[page];
    }

    fn walk_host_range(&self, first: u32, last: u32) -> HostRange {
        let mut info = HostRange {
            first,
            last,
            generation: self.map_generation,
            ..HostRange::EMPTY
        };
        if self.host_diagnostics {
            let mut counts = self.host_access.get();
            counts.tlb_misses += 1;
            self.host_access.set(counts);
        }
        for page in first as usize..=last as usize {
            self.include_host_page(&mut info, page);
        }
        if info.protection & SHARED != 0
            && let Some(SharedPage::Storage { storage, offset }) =
                self.shared_pages.get(&(first as usize))
        {
            info.storage_offset = *offset;
            for page in first as usize + 1..=last as usize {
                if !matches!(self.shared_pages.get(&page),
                    Some(SharedPage::Storage { storage: next, offset: at })
                        if Arc::ptr_eq(storage, next) && *at == offset + (page - first as usize) * PAGE_SIZE)
                {
                    info.storage_offset = usize::MAX;
                    break;
                }
            }
        }
        self.host_range[first as usize & 7].set(info);
        info
    }

    #[inline]
    fn storage_run(
        &self,
        range: &std::ops::Range<usize>,
        info: HostRange,
    ) -> Option<(&Arc<SharedAllocation>, usize)> {
        if info.storage_offset == usize::MAX {
            return None;
        }
        let offset = info.storage_offset + range.start % PAGE_SIZE;
        let SharedPage::Storage { storage, .. } = self.shared_pages.get(&(info.first as usize))?
        else {
            return None;
        };
        Some((storage, offset))
    }

    pub fn pinned(&self, addr: u32, len: usize) -> Option<Pinned> {
        let range = self.committed(addr, len).ok()?;
        if self.host_range(&range).flags & WRITE != 0 {
            return None;
        }
        Some(Pinned {
            addr,
            len,
            generation: Cell::new(self.map_generation),
            view: self.read_only_file_view(addr, len)?,
        })
    }

    pub fn still_pinned(&self, pinned: &Pinned) -> bool {
        if pinned.generation.get() == self.map_generation {
            return true;
        }
        let Some(current) = self.pinned(pinned.addr, pinned.len) else {
            return false;
        };
        if !pinned.view.same_storage(&current.view) {
            return false;
        }
        pinned.generation.set(self.map_generation);
        true
    }

    /// Only software-checked memory distinguishes RWX data from code.
    /// Native host protection retains the full EXEC barrier.
    fn selective_code_writes(&self) -> bool {
        true
    }

    pub fn native_permissions(&mut self) -> Arc<Vec<u8>> {
        let watched = self
            .selective_code_writes()
            .then_some(self.watched.as_slice());
        let watches = &self.read_watches;
        let read_barred = |page| watches.iter().any(|watch| watch.pages().contains(&page));
        let reads = (!watches.is_empty()).then_some(&read_barred as &dyn Fn(usize) -> bool);
        // Where a host page holds several guest pages, the window protects
        // each with the intersection of their permissions (A64-MEM-4).
        #[cfg(unix)]
        if self.window.is_some() {
            let slack = self.window_slack();
            let view = self.reservation.as_ref().unwrap().direct_fault_view();
            if let Some(view) = view.filter(|view| view.host_page_size() > PAGE_SIZE) {
                use crate::virtual_memory::GuestAccess;
                let allows = |page: usize| {
                    let offset = slack + page * PAGE_SIZE;
                    (u8::from(view.host_allows(offset, GuestAccess::Read)) * READ)
                        | (u8::from(view.host_allows(offset, GuestAccess::Write)) * WRITE)
                };
                let span = view.host_page_size() / PAGE_SIZE;
                return self.fast.snapshot(
                    &self.perms,
                    watched,
                    &self.private_copy_pages,
                    Some((span, &allows)),
                    reads,
                );
            }
        }
        self.fast
            .snapshot(&self.perms, watched, &self.private_copy_pages, None, reads)
    }

    /// Register sampled code bytes before reading or reusing them. This is
    /// monotonic, including negative tail dependencies and remappings. A
    /// page's first observation makes it a store barrier: the epoch revokes
    /// grants at a paused trap without changing byte stamps.
    pub fn watch_code(&mut self, address: u32, len: usize) {
        let begin = u64::from(address).max(u64::from(self.base));
        let end = (u64::from(address).saturating_add(len as u64))
            .min(u64::from(self.base) + self.len as u64);
        if begin >= end {
            return;
        }
        let (begin, end) = (
            (begin - u64::from(self.base)) as usize,
            (end - u64::from(self.base)) as usize,
        );
        self.map_generation += 1;
        let mut fresh = None;
        for (page, bytes) in page_spans(begin..end) {
            let bits = self
                .code
                .entry(page)
                .or_insert_with(|| Box::new([0; PAGE_SIZE / 64]));
            for (word, mask) in bit_words(bytes) {
                bits[word] |= mask;
                self.code_lines[page] |= 1 << word;
            }
            if !self.watched[page] {
                self.watched[page] = true;
                #[cfg(unix)]
                if self.coherent.contains(&page)
                    && let Some(key) = self.file_page_key(page)
                    && let Some(aliases) = self.aliases.get(&key)
                {
                    let aliases = aliases.iter().copied().collect::<Vec<_>>();
                    for alias in aliases {
                        self.unlinearize(alias..alias + 1)
                            .expect("remove linear aliases of observed code");
                    }
                }
                fresh = Some(fresh.map_or(page..page + 1, |old: std::ops::Range<usize>| {
                    old.start..page + 1
                }));
            }
            self.update_plain_pages(page..page + 1);
        }
        if let Some(pages) = fresh {
            // Translated code must not store to observed code directly.
            self.sync_window(pages.clone())
                .expect("write-protect observed code in the guest window");
            if self.selective_code_writes() {
                self.fast.invalidate(pages);
                self.epoch += 1;
            }
        }
    }

    /// The code line masks, one per page from `base`. Code lines only gain
    /// bits; a write watch's lines lose theirs when it ends.
    pub fn code_lines(&self) -> *const u64 {
        self.code_lines.as_ptr()
    }

    /// Watch `len` bytes at `address` for the next committed write that
    /// meets them (EXEC-WATCH-1). The write still happens; its commit ends
    /// the watch and leaves a [`WriteEvent::Wrote`]. So does unmapping its
    /// bytes, with [`WriteEvent::Ended`]. False, watching nothing, for bytes
    /// that are not all mapped, private and ordinary, or for a name in use.
    pub fn watch_writes(&mut self, watch: u64, address: u32, len: usize) -> bool {
        self.watch(watch, address, len, None)
    }

    /// Watch a missing source while proved irrelevant writes pass through.
    pub fn watch_learning_writes(
        &mut self,
        watch: u64,
        address: u32,
        len: usize,
        exempt: Vec<WriteExemption>,
    ) -> bool {
        self.watch_learning(watch, address, len, exempt, false)
    }

    pub fn watch_write_context(&mut self, watch: u64, address: u32, len: usize) -> bool {
        self.watch_learning(watch, address, len, Vec::new(), true)
    }

    fn watch_learning(
        &mut self,
        watch: u64,
        address: u32,
        len: usize,
        exempt: Vec<WriteExemption>,
        stop_on_commit: bool,
    ) -> bool {
        let learning = LearningWatch {
            generation: self.code_generation,
            exempt,
            stop_on_commit,
        };
        let before = self.epoch;
        let opened = self.watch(watch, address, len, Some(learning));
        self.learning_writes.opened += u64::from(opened);
        self.learning_writes.protection_switches += self.epoch - before;
        opened
    }

    pub fn learning_writes(&self) -> LearningWrites {
        self.learning_writes
    }

    pub fn learning_writer(&mut self, watch: u64) -> Option<u32> {
        let at = self
            .learning_sites
            .iter()
            .position(|&(id, _, _)| id == watch)?;
        let (_, writer, generation) = self.learning_sites.remove(at);
        (self.code_generation == generation).then_some(writer)
    }

    /// Sample code beginning at the named instruction, without paging it in.
    pub fn sample_writer(&self, writer: u32, limit: usize) -> WriterCode {
        let mut bytes = [0; 15];
        let (len, _) = self.peek(writer, &mut bytes[..limit.min(15)]);
        WriterCode {
            base: writer,
            writer,
            bytes: bytes[..len].to_vec(),
        }
    }

    /// A bulk stack store needs instruction replay to name its writer.
    pub fn learning_write_meets(&self, address: u32, len: usize) -> bool {
        self.range(address, len).is_ok_and(|range| {
            self.write_watches.iter().any(|watch| {
                watch.learning.is_some()
                    && watch.range.start < range.end
                    && range.start < watch.range.end
            })
        })
    }

    pub fn has_write_context(&self) -> bool {
        self.write_watches.iter().any(|watch| {
            watch.learning.as_ref().is_some_and(|learning| {
                learning.stop_on_commit
                    || learning.exempt.iter().any(|known| known.caller.is_some())
            })
        })
    }

    /// A precise stop or caller exemption needs the paused instruction's state.
    pub fn write_requires_frame(&self, address: u32, len: usize) -> bool {
        self.has_write_context() && self.learning_write_meets(address, len)
    }

    pub fn sample_write_callers(&mut self, pc: u32, stack: u32) {
        let mut matches = std::mem::take(&mut self.write_callers);
        matches.clear();
        for watch in &self.write_watches {
            let Some(learning) = &watch.learning else {
                continue;
            };
            if learning.generation != self.code_generation {
                continue;
            }
            for (index, known) in learning.exempt.iter().enumerate() {
                if known.writer != pc {
                    continue;
                }
                let Some(caller) = &known.caller else {
                    continue;
                };
                let mut bytes = [0; 4];
                let slot = stack.wrapping_add_signed(caller.stack_offset);
                if self.peek(slot, &mut bytes).0 == 4
                    && u32::from_le_bytes(bytes) == caller.return_address
                {
                    matches.push((watch.watch, index));
                }
            }
        }
        self.write_callers = matches;
    }

    pub fn clear_write_callers(&mut self) {
        self.write_callers.clear();
    }

    pub fn take_write_stops(&mut self) -> Vec<WriteStop> {
        std::mem::take(&mut self.write_stops)
    }

    fn watch(
        &mut self,
        watch: u64,
        address: u32,
        len: usize,
        learning: Option<LearningWatch>,
    ) -> bool {
        let Ok(range) = self.committed(address, len) else {
            return false;
        };
        if range.is_empty() {
            return false;
        }
        let pages = range.start / PAGE_SIZE..(range.end - 1) / PAGE_SIZE + 1;
        let ordinary = |page: usize| {
            self.perms[page] & SHARED == 0 && !self.resident_pages[page] && self.mapped[page]
        };
        if !pages.clone().all(ordinary) || self.write_watches.iter().any(|old| old.watch == watch) {
            return false;
        }
        self.write_watches.push(WriteWatch {
            watch,
            range,
            learning,
        });
        self.rewatch(pages);
        true
    }

    /// Whether a previously armed write witness still protects its bytes.
    pub fn write_watch_active(&self, watch: u64) -> bool {
        self.write_watches.iter().any(|entry| entry.watch == watch)
    }

    /// The writer of a watch's latest queued end event.
    pub fn ended_watch_writer(&self, witness: u64) -> Option<u32> {
        self.write_events
            .iter()
            .rev()
            .find_map(|event| match *event {
                WriteEvent::Wrote { watch, writer, .. } if watch == witness => Some(writer),
                WriteEvent::Ended { watch } if watch == witness => Some(None),
                _ => None,
            })
            .flatten()
    }

    /// Stop watching for `watch`, which leaves no event.
    pub fn unwatch_writes(&mut self, watch: u64) {
        if let Some(at) = self.write_watches.iter().position(|old| old.watch == watch) {
            let gone = self.write_watches.swap_remove(at);
            let before = self.epoch;
            self.rewatch(gone.pages());
            if gone.learning.is_some() {
                self.learning_writes.protection_switches += self.epoch - before;
            }
        }
    }

    /// Take what ended write watches since the last take, in commit order.
    pub fn take_write_events(&mut self) -> Vec<WriteEvent> {
        std::mem::take(&mut self.write_events)
    }

    /// Whether write events wait to be taken.
    #[inline]
    pub fn has_write_events(&self) -> bool {
        !self.write_events.is_empty()
    }

    /// How many write events wait, so an engine can later name the writer
    /// of only those its own instruction added.
    #[inline]
    pub fn write_event_mark(&self) -> usize {
        self.write_events.len()
    }

    /// Name the guest instruction at `pc` as the writer of each write event
    /// added since `since` that has none: an engine calls this once the
    /// instruction whose store ended them commits. Earlier events keep
    /// their writer, or none.
    #[inline]
    pub fn stamp_write_events(&mut self, since: usize, pc: u32) {
        for event in &mut self.write_events[since..] {
            if let WriteEvent::Wrote {
                writer: writer @ None,
                ..
            } = event
            {
                *writer = Some(pc);
            }
        }
    }

    /// Whether a store to `range` meets a write watch.
    fn watches_writes(&self, range: &std::ops::Range<usize>) -> bool {
        self.write_watches
            .iter()
            .any(|watch| watch.range.start < range.end && range.start < watch.range.end)
    }

    /// End each write watch that a committed store to `range` met.
    fn wrote(&mut self, range: std::ops::Range<usize>, writer: impl FnOnce() -> Option<u32>) {
        self.end_watches(&range, writer, |watch, met, writer| WriteEvent::Wrote {
            watch,
            address: met.start as u32,
            len: met.len() as u32,
            writer,
        });
    }

    fn end_watches(
        &mut self,
        range: &std::ops::Range<usize>,
        writer: impl FnOnce() -> Option<u32>,
        event: impl Fn(u64, std::ops::Range<usize>, Option<u32>) -> WriteEvent,
    ) {
        let mut pages: Option<std::ops::Range<usize>> = None;
        let base = self.base as usize;
        let events = &mut self.write_events;
        let counts = &mut self.learning_writes;
        let sites = &mut self.learning_sites;
        let stops = &mut self.write_stops;
        let generation = self.code_generation;
        let callers = &self.write_callers;
        let mut resolve = Some(writer);
        let mut pc = None;
        let mut learned = false;
        self.write_watches.retain(|watch| {
            let met = watch.range.start.max(range.start)..watch.range.end.min(range.end);
            if met.is_empty() {
                return true;
            }
            if let Some(resolve) = resolve.take() {
                pc = resolve();
            }
            if let Some(learning) = &watch.learning {
                if learning.generation == generation
                    && learning.exempt.iter().enumerate().any(|(index, known)| {
                        pc == Some(known.writer)
                            && range.start + base >= known.address as usize
                            && (range.end + base) as u64
                                <= u64::from(known.address) + u64::from(known.len)
                            && (known.caller.is_none() || callers.contains(&(watch.watch, index)))
                    })
                {
                    counts.exempt += 1;
                    return true;
                }
                counts.consumed += 1;
                if let Some(pc) = pc {
                    if learning.stop_on_commit {
                        stops.push(WriteStop {
                            watch: watch.watch,
                            address: (met.start + base) as u32,
                            len: met.len() as u32,
                            writer: pc,
                        });
                    } else {
                        sites.push((watch.watch, pc, generation));
                    }
                }
                learned = true;
            }
            events.push(event(watch.watch, met.start + base..met.end + base, pc));
            let own = watch.pages();
            pages = Some(pages.as_ref().map_or(own.clone(), |old| {
                old.start.min(own.start)..old.end.max(own.end)
            }));
            false
        });
        if let Some(pages) = pages {
            let before = self.epoch;
            self.rewatch(pages);
            if learned {
                self.learning_writes.protection_switches += self.epoch - before;
            }
        }
    }

    /// Bring the store barrier of `pages` in line with their code and write
    /// watches. A page that gains one stops direct stores, as its first code
    /// observation does; one that loses its last watch and holds no code
    /// takes them again.
    fn rewatch(&mut self, pages: std::ops::Range<usize>) {
        let (mut barred, mut opened) = (
            None::<std::ops::Range<usize>>,
            None::<std::ops::Range<usize>>,
        );
        let widen = |span: &mut Option<std::ops::Range<usize>>, page: usize| {
            *span = Some(
                span.as_ref()
                    .map_or(page..page + 1, |old| old.start..page + 1),
            );
        };
        for page in pages.clone() {
            let code = self.code.get(&page);
            let code_lines = code.map_or(0, |bits| {
                bits.iter().enumerate().fold(0, |lines, (line, &word)| {
                    lines | (u64::from(word != 0) << line)
                })
            });
            let write_lines = self.watch_lines(page);
            self.code_lines[page] = code_lines | write_lines;
            let watched = code.is_some() || write_lines != 0;
            if watched != self.watched[page] {
                self.watched[page] = watched;
                widen(if watched { &mut barred } else { &mut opened }, page);
            }
        }
        self.map_generation += 1;
        for changed in [barred, opened].into_iter().flatten() {
            self.sync_window(changed.clone())
                .expect("follow write watches in the guest window");
            self.fast.invalidate(changed);
            self.epoch += 1;
        }
        self.update_plain_pages(pages);
    }

    /// The 64-byte lines of `page` that write watches cover.
    fn watch_lines(&self, page: usize) -> u64 {
        let page_range = page * PAGE_SIZE..(page + 1) * PAGE_SIZE;
        self.write_watches.iter().fold(0, |lines, watch| {
            let start = watch.range.start.max(page_range.start);
            let end = watch.range.end.min(page_range.end);
            if start >= end {
                return lines;
            }
            let (first, last) = ((start % PAGE_SIZE) / 64, ((end - 1) % PAGE_SIZE) / 64);
            let count = last - first + 1;
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << first
            };
            lines | mask
        })
    }

    /// Stable bitmap of computation grants, indexed from `base`.
    /// Each group of 64 pages has a read word, a write word before
    /// byte-level code checks, and an observed-code word, in that order.
    /// The owner updates these words between generated accesses.
    pub fn plain_pages(&self) -> *const u64 {
        self.plain_pages.as_ptr().cast()
    }

    fn blocks_executable_writes(&self, flags: u8) -> bool {
        !self.selective_code_writes() && flags & EXEC != 0
    }

    /// Stable absolute-page denial bitmaps for the ordinary guest window.
    pub fn window_spans(&self) -> [*const u64; 2] {
        self.window_spans
            .as_ref()
            .map_or_else(spans::denied, spans::WindowSpans::pointers)
    }

    fn observed_code(&self, page: usize, bytes: std::ops::Range<usize>) -> bool {
        self.watched[page]
            && self
                .code
                .get(&page)
                .is_some_and(|bits| bit_words(bytes).any(|(word, mask)| bits[word] & mask != 0))
    }

    /// Software-checked memory changes code only when a store reaches bytes
    /// observed as code; other data on a code page is ordinary data.
    fn writes_code(&self, range: &std::ops::Range<usize>) -> bool {
        page_spans(range.clone()).any(|(page, bytes)| {
            self.blocks_executable_writes(self.perms[page]) || self.observed_code(page, bytes)
        })
    }

    /// Whether a store of `len` bytes at `addr` would change observed code.
    pub fn stores_code(&self, addr: u32, len: usize) -> bool {
        self.range(addr, len).is_ok_and(|range| {
            self.writes_code(&range)
                || page_spans(range)
                    .any(|(page, bytes)| self.observed_aliases(page, bytes).next().is_some())
        })
    }

    /// Search the existing page table in one bounded metadata slice pass. This
    /// does not issue a guest access/protection query for every empty page.
    pub fn next_mapped_page(&self, addr: u32, limit: u64) -> Option<u32> {
        self.next_page(addr, limit, |page| self.mapped[page])
    }

    pub fn next_private_page(&self, addr: u32, limit: u64) -> Option<u32> {
        self.next_page(addr, limit, |page| {
            self.mapped[page] && self.perms[page] & (READ | SHARED) == READ
        })
    }

    fn next_page(&self, addr: u32, limit: u64, ready: impl Fn(usize) -> bool) -> Option<u32> {
        let begin = u64::from(addr).max(u64::from(self.base));
        let end = limit.min(u64::from(self.base) + self.len as u64);
        if begin >= end {
            return None;
        }
        let first = ((begin - u64::from(self.base)) / PAGE_SIZE as u64) as usize;
        let last = ((end - u64::from(self.base)) / PAGE_SIZE as u64) as usize;
        (first..last)
            .find(|&page| ready(page))
            .map(|page| self.base + (page * PAGE_SIZE) as u32)
    }

    pub fn new(base: u32, len: usize) -> Result<Self, String> {
        if !(base as usize).is_multiple_of(PAGE_SIZE)
            || len == 0
            || !len.is_multiple_of(PAGE_SIZE)
            || u64::from(base) + len as u64 > 1 << 32
        {
            return Err("memory window must be page aligned and fit in x86-32".into());
        }
        let layout = Layout::from_size_align(len, PAGE_SIZE).map_err(|e| e.to_string())?;
        // SAFETY: nonzero, valid layout; Memory exclusively owns this allocation.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or("guest allocation failed")?;
        let origin = epoch_origin();
        Ok(Self {
            base,
            len,
            ptr,
            perms: Arc::new(vec![0; len / PAGE_SIZE]),
            fast: FastPermissions::new(len / PAGE_SIZE),
            epoch: origin,
            map_generation: origin,
            host_range: [const { Cell::new(HostRange::EMPTY) }; 8],
            host_access: Cell::new(HostAccess::default()),
            host_diagnostics: false,
            code_generation: origin,
            versions: vec![origin; len / PAGE_SIZE],
            watched: vec![false; len / PAGE_SIZE],
            code_lines: vec![0; len / PAGE_SIZE],
            write_watches: Vec::new(),
            read_watches: Vec::new(),
            learning_writes: Default::default(),
            write_callers: Vec::new(),
            write_stops: Vec::new(),
            learning_sites: Vec::new(),
            write_events: Vec::new(),
            plain_pages: vec![Cell::new(0); 3 * (len / PAGE_SIZE).div_ceil(64)],
            window_spans: None,
            code: BTreeMap::new(),
            mapped: Arc::new(vec![true; len / PAGE_SIZE]),
            dirty_pages: BTreeMap::new(),
            dirty_lines: BTreeMap::new(),
            dirty_ranges: Some(Vec::new()),
            reservation: None,
            shared_pages: Default::default(),
            coherent: Default::default(),
            aliases: Default::default(),
            private_copy_pages: vec![None; len / PAGE_SIZE],
            private_copy_epoch: 0,
            resident: BTreeMap::new(),
            resident_pages: vec![false; len / PAGE_SIZE],

            #[cfg(unix)]
            window: None,
            #[cfg(unix)]
            tenant: 0,
        })
    }

    pub fn reserve(base: u32, len: usize) -> Result<Self, String> {
        Self::reserve_with_plain_pages(base, len, len / PAGE_SIZE)
    }

    fn reserve_with_plain_pages(base: u32, len: usize, plain_pages: usize) -> Result<Self, String> {
        if !base.is_multiple_of(4096)
            || len == 0
            || !len.is_multiple_of(4096)
            || u64::from(base) + len as u64 > 1 << 32
        {
            return Err("invalid reservation".into());
        }

        let reserved_len = len;
        let reservation = crate::virtual_memory::Reservation::new(reserved_len)?;
        let origin = epoch_origin();
        Ok(Self {
            base,
            len,
            ptr: reservation.ptr,
            perms: Arc::new(vec![0; len / PAGE_SIZE]),
            fast: FastPermissions::new(len / PAGE_SIZE),
            epoch: origin,
            map_generation: origin,
            host_range: [const { Cell::new(HostRange::EMPTY) }; 8],
            host_access: Cell::new(HostAccess::default()),
            host_diagnostics: false,
            code_generation: origin,
            versions: vec![origin; len / PAGE_SIZE],
            watched: vec![false; len / PAGE_SIZE],
            code_lines: vec![0; len / PAGE_SIZE],
            write_watches: Vec::new(),
            read_watches: Vec::new(),
            learning_writes: Default::default(),
            write_callers: Vec::new(),
            write_stops: Vec::new(),
            learning_sites: Vec::new(),
            write_events: Vec::new(),
            plain_pages: vec![Cell::new(0); 3 * plain_pages.div_ceil(64)],
            window_spans: None,
            code: BTreeMap::new(),
            mapped: Arc::new(vec![false; len / PAGE_SIZE]),
            dirty_pages: BTreeMap::new(),
            dirty_lines: BTreeMap::new(),
            dirty_ranges: Some(Vec::new()),
            reservation: Some(reservation),
            shared_pages: Default::default(),
            coherent: Default::default(),
            aliases: Default::default(),
            private_copy_pages: vec![None; len / PAGE_SIZE],
            private_copy_epoch: 0,
            resident: BTreeMap::new(),
            resident_pages: vec![false; len / PAGE_SIZE],

            #[cfg(unix)]
            window: None,
            #[cfg(unix)]
            tenant: 0,
        })
    }

    /// Guest memory placed in a 4 GiB-aligned `GuestWindow` at its guest
    /// addresses (A64-MEM-2). `ptr` is the always accessible alias, so
    /// every Rust and interpreter access is unchanged; the window view's host
    /// protection follows the guest's for translated code. Pages the host
    /// cannot protect exactly stay inaccessible there as soft pages.
    #[cfg(unix)]
    pub fn window(base: u32, len: usize) -> Result<Self, String> {
        Self::window_at_host_size(base, len, crate::virtual_memory::host_page_size()?)
    }

    #[cfg(unix)]
    pub fn window_at_host_size(base: u32, len: usize, host_size: usize) -> Result<Self, String> {
        if !len.is_multiple_of(PAGE_SIZE) || len == 0 || u64::from(base) + len as u64 > 1 << 32 {
            return Err("invalid guest window".into());
        }
        Self::window_in(
            crate::virtual_memory::GuestWindow::shared()?,
            base,
            len,
            host_size,
        )
    }

    #[cfg(unix)]
    fn window_in(
        window: Arc<crate::virtual_memory::GuestWindow>,
        base: u32,
        len: usize,
        host_size: usize,
    ) -> Result<Self, String> {
        let mut memory = Self::reserve_with_plain_pages(base, PAGE_SIZE, len / PAGE_SIZE)?;
        memory.tenant = crate::virtual_memory::GuestWindow::tenant();
        // SAFETY: the family selects this memory's process to build it, so
        // no other process uses the window now; it maps its views back
        // before it next touches its memory.
        unsafe { window.claim(memory.tenant) };
        // The placement starts on a host page; `slack` guest pages below
        // `base` belong to it but never to the guest.
        let slack = base as usize % host_size;
        let reservation = crate::virtual_memory::Reservation::new_direct_in_at_host_size(
            &window,
            base as usize - slack,
            slack + len,
            host_size,
        )?;
        let origin = epoch_origin();
        memory.len = len;
        let alias = reservation
            .alias()
            .ok_or("direct reservation without alias")?;
        // SAFETY: the alias spans `slack + len` bytes.
        memory.ptr = unsafe { alias.add(slack) };
        memory.perms = Arc::new(vec![0; len / PAGE_SIZE]);
        memory.private_copy_pages = vec![None; len / PAGE_SIZE];
        memory.fast = FastPermissions::new(len / PAGE_SIZE);
        memory.versions = vec![origin; len / PAGE_SIZE];
        memory.watched = vec![false; len / PAGE_SIZE];
        memory.code_lines = vec![0; len / PAGE_SIZE];
        memory.resident_pages = vec![false; len / PAGE_SIZE];
        memory.mapped = Arc::new(vec![false; len / PAGE_SIZE]);
        memory.reservation = Some(reservation);
        // All pages start unmapped, so attaching the window leaves every bit clear.
        memory.window_spans = Some(spans::WindowSpans::new());
        memory.window = Some(window);
        Ok(memory)
    }

    /// Maps this memory's views into a compact window that another memory
    /// holds (IOS-MEM-2). Rust accesses through `range` and native or
    /// interpreted execution call it first; others run only inside those.
    #[inline]
    pub fn attach(&self) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(window) = &self.window
            && !window.holds(self.tenant)
        {
            return self.reattach(window);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[cold]
    fn reattach(&self, window: &crate::virtual_memory::GuestWindow) -> Result<(), String> {
        // SAFETY: the family runs one process at a time; the holder's
        // execution has returned and its pointers are not used across turns.
        unsafe { window.claim(self.tenant) };
        let result = self.reservation.as_ref().unwrap().reattach();
        if result.is_err() {
            // SAFETY: nothing uses a partly mapped window.
            unsafe { window.claim(0) };
        }
        result
    }

    /// Host address of guest address 0 for memory made by `window`.
    #[cfg(unix)]
    pub fn window_base(&self) -> Option<usize> {
        self.window.as_ref().map(|window| window.base())
    }

    /// Reservation offset of guest offset 0: nonzero only for a window whose
    /// base is not host page aligned.
    #[cfg(unix)]
    fn window_slack(&self) -> usize {
        let reservation = self.reservation.as_ref().unwrap();
        self.window_base().unwrap() + self.base as usize - reservation.ptr.as_ptr() as usize
    }

    fn commit_pages(&self, offset: usize, len: usize) -> Result<(), String> {
        let reservation = self
            .reservation
            .as_ref()
            .ok_or("mapping requires reserved address space")?;
        #[cfg(unix)]
        if self.window.is_some() {
            self.attach()?;
            return reservation.commit_direct(
                self.window_slack() + offset,
                len,
                crate::virtual_memory::GuestPageProtection::NONE,
            );
        }
        reservation.commit(offset, len)
    }

    fn decommit_pages(&self, offset: usize, len: usize) -> Result<(), String> {
        let reservation = self
            .reservation
            .as_ref()
            .ok_or("unmapping requires reserved address space")?;
        #[cfg(unix)]
        if self.window.is_some() {
            self.attach()?;
            return reservation.decommit_direct(self.window_slack() + offset, len);
        }
        reservation.decommit(offset, len)
    }

    /// Makes the window view's protection of `pages` follow the guest's.
    /// Only committed pages count: overlays (shared and file pages) live
    /// outside the reservation and stay inaccessible in the window.
    fn sync_window(&self, pages: std::ops::Range<usize>) -> Result<(), String> {
        #[cfg(unix)]
        if self.window.is_some() {
            use crate::virtual_memory::GuestPageProtection;
            self.attach()?;
            let reservation = self.reservation.as_ref().unwrap();
            let committed = |page: usize| {
                self.mapped[page]
                    && (self.perms[page] & LINEAR != 0 || !self.shared_pages.contains_key(&page))
            };
            // Owned private copies read linearly, as the native permission
            // snapshot says; stores still trap so the first one retires COPY.
            let protection = |page: usize| {
                let mut perms = self.perms[page];
                if self
                    .read_watches
                    .iter()
                    .any(|watch| watch.pages().contains(&page))
                {
                    perms &= !READ;
                }
                if perms & (SHARED | LINEAR) != SHARED {
                    GuestPageProtection::new(perms & 7, self.watched[page])
                } else if self.private_copy_pages.get(page) == Some(&Some(true)) {
                    GuestPageProtection::new(perms & (READ | EXEC), self.watched[page])
                } else {
                    Ok(GuestPageProtection::NONE)
                }
                .expect("guest permissions")
            };
            let mut page = pages.start;
            while page < pages.end {
                if !committed(page) {
                    page += 1;
                    continue;
                }
                let wanted = protection(page);
                let start = page;
                while page < pages.end && committed(page) && protection(page) == wanted {
                    page += 1;
                }
                reservation
                    .protect_direct(
                        self.window_slack() + start * PAGE_SIZE,
                        (page - start) * PAGE_SIZE,
                        wanted,
                    )
                    .inspect_err(|_| self.update_window_spans(pages.clone()))?;
            }
            self.update_window_spans(pages);
        }

        Ok(())
    }

    pub fn pages(&self, addr: u32, len: usize) -> Result<std::ops::Range<usize>, String> {
        if !addr.is_multiple_of(4096) || len == 0 || !len.is_multiple_of(4096) {
            return Err("unaligned page range".into());
        }
        let r = self.range(addr, len)?;
        Ok(r.start / PAGE_SIZE..r.end / PAGE_SIZE)
    }

    #[inline]
    pub fn committed(&self, addr: u32, len: usize) -> Result<std::ops::Range<usize>, String> {
        let r = self.range(addr, len)?;
        if !self.host_range(&r).committed {
            return Err(format!("unmapped guest memory at {addr:#x}"));
        }
        Ok(r)
    }

    pub fn accessible(&self, addr: u32, len: usize, protection: u8) -> bool {
        self.range(addr, len).is_ok_and(|range| {
            let info = self.host_range(&range);
            info.committed && info.protection & protection == protection
        })
    }

    /// An ordinary span of the private reservation's alias. Guest permissions
    /// apply even when the protected host page mixes several guest pages.
    #[cfg(unix)]
    pub fn computation_range(&self, addr: u32, len: usize, write: bool) -> bool {
        let Ok(range) = self.range(addr, len) else {
            return false;
        };
        let permission = if write { WRITE } else { READ };
        !range.is_empty()
            && self.computation_permissions(self.host_range(&range)) & permission != 0
            && (!write || !(self.writes_code(&range) || self.watches_writes(&range)))
            && (write || !self.read_watches.iter().any(|watch| watch.meets(&range)))
    }

    #[cfg(unix)]
    fn computation_permissions(&self, info: HostRange) -> u8 {
        if !info.committed
            || info.flags & (SHARED | LINEAR | AUDIO) != 0
            || info.resident
            || self.window.is_none()
        {
            return 0;
        }
        let eligible = if self.blocks_executable_writes(info.flags) {
            READ
        } else {
            READ | WRITE
        };
        info.protection & eligible
    }

    fn update_plain_pages(&self, pages: std::ops::Range<usize>) {
        #[cfg(unix)]
        if self.window.is_some() {
            for page in pages.clone() {
                let mut info = HostRange::EMPTY;
                self.include_host_page(&mut info, page);
                let permissions = self.computation_permissions(info);
                let grants = [
                    permissions & READ != 0,
                    permissions & WRITE != 0,
                    self.observed_code(page, 0..PAGE_SIZE) || self.watch_lines(page) != 0,
                ];
                let mask = 1 << (page % 64);
                for (offset, allowed) in grants.into_iter().enumerate() {
                    let word = &self.plain_pages[3 * (page / 64) + offset];
                    let bit = if allowed { mask } else { 0 };
                    word.set((word.get() & !mask) | bit);
                }
            }
            self.update_window_spans(pages);
        }
        #[cfg(not(unix))]
        let _ = pages;
    }

    #[cfg(unix)]
    fn update_window_spans(&self, pages: std::ops::Range<usize>) {
        use crate::virtual_memory::GuestAccess;
        let spans = self.window_spans.as_ref().unwrap();
        let view = self
            .reservation
            .as_ref()
            .unwrap()
            .direct_fault_view()
            .unwrap();
        let slack = self.window_slack();
        let host = view.host_page_size();
        let first = (slack + pages.start * PAGE_SIZE) / host * host;
        let end = ((slack + pages.end * PAGE_SIZE).div_ceil(host) * host).min(slack + self.len);
        let first = (first.saturating_sub(slack)) / PAGE_SIZE;
        let end = (end - slack) / PAGE_SIZE;
        let base = self.base as usize / PAGE_SIZE;
        for page in first..end {
            let group = page / 64 * 3;
            let bit = 1 << (page % 64);
            let offset = slack + page * PAGE_SIZE;
            let unwatched = self.plain_pages[group + 2].get() & bit == 0;
            let read = unwatched
                && self.plain_pages[group].get() & bit != 0
                && view.host_allows(offset, GuestAccess::Read);
            let write = unwatched
                && self.plain_pages[group + 1].get() & bit != 0
                && view.host_allows(offset, GuestAccess::Write);
            spans.update(base + page, read, write);
        }
    }

    pub fn map(&mut self, addr: u32, len: usize, perms: u8) -> Result<(), String> {
        let pages = self.pages(addr, len)?;
        if perms & !7 != 0 || self.mapped[pages.clone()].iter().any(|&v| v) {
            return Err("invalid or overlapping mapping".into());
        }
        self.commit_pages(pages.start * PAGE_SIZE, len)?;
        self.map_generation += 1;
        Arc::make_mut(&mut self.mapped)[pages.clone()].fill(true);
        if let Err(error) = self.protect(addr, len, perms) {
            self.decommit_pages(pages.start * PAGE_SIZE, len)?;
            self.map_generation += 1;
            Arc::make_mut(&mut self.mapped)[pages.clone()].fill(false);
            self.update_plain_pages(pages);
            return Err(error);
        }
        Ok(())
    }

    pub fn unmap(&mut self, addr: u32, len: usize) -> Result<(), String> {
        let pages = self.pages(addr, len)?;
        self.committed(addr, len)?;
        if self.reservation.is_none() {
            return Err("unmapping requires reserved address space".into());
        }
        self.map_generation += 1;
        let resident: Vec<_> = self
            .resident
            .range(pages.clone())
            .map(|(&page, _)| page)
            .collect();
        for page in resident {
            self.resident.remove(&page).unwrap().evict();
            self.resident_pages[page] = false;
            self.update_plain_pages(page..page + 1);
        }
        #[cfg(unix)]
        self.unlinearize(pages.clone())?;
        // File overlays are not linear. PCM pages have their own section views
        // in the reservation, whose removal cannot invalidate a callback alias.
        let mut start = pages.start;
        while start < pages.end {
            if self
                .shared_pages
                .get(&start)
                .is_some_and(SharedPage::file_page)
            {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < pages.end
                && !self
                    .shared_pages
                    .get(&end)
                    .is_some_and(SharedPage::file_page)
            {
                end += 1;
            }
            self.decommit_pages(start * PAGE_SIZE, (end - start) * PAGE_SIZE)?;
            start = end;
        }
        for page in pages.clone() {
            self.remove_shared_page(page);
            if self.private_copy_pages[page].take().is_some() {
                self.private_copy_epoch += 1;
            }
        }
        Arc::make_mut(&mut self.mapped)[pages.clone()].fill(false);
        self.fast.invalidate(pages.clone());
        Arc::make_mut(&mut self.perms)[pages.clone()].fill(0);
        self.update_plain_pages(pages.clone());
        let bytes = pages.start * PAGE_SIZE..pages.end * PAGE_SIZE;
        self.end_watches(&bytes, || None, |watch, _, _| WriteEvent::Ended { watch });
        self.unwatch_unmapped_reads(&bytes);
        self.touch(addr, len);
        Ok(())
    }

    /// Distinguishes live windows; epoch overflow only reads as a new one.
    pub fn identity(&self) -> u64 {
        self.epoch >> EPOCH_BITS
    }

    /// Epochs this window has counted, comparable across windows.
    #[cfg(any(test, feature = "testing"))]
    pub fn epochs(&self) -> u64 {
        self.epoch & ((1 << EPOCH_BITS) - 1)
    }

    pub fn touch(&mut self, addr: u32, len: usize) {
        if len == 0 {
            return;
        }
        let start = (addr - self.base) as usize / PAGE_SIZE;
        let last = ((addr - self.base) as usize + len - 1) / PAGE_SIZE;
        // Only watched pages hold translated code, so only their changes
        // invalidate units; mapping a large file view stays per-page cheap.
        let mut any_watched = false;
        let end = (u64::from(addr) + len as u64 - 1).min(u64::from(u32::MAX)) as u32;
        for (&page, _) in self.code.range(start..=last) {
            any_watched = true;
            let page_addr = self.base + page as u32 * PAGE_SIZE as u32;
            self.dirty_pages
                .entry(page_addr)
                .or_insert(self.versions[page]);
            let from = addr.max(page_addr) - page_addr;
            let to = end.min(page_addr + (PAGE_SIZE as u32 - 1)) - page_addr;
            let first = from >> 6;
            let count = (to >> 6) - first + 1;
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << first
            };
            *self.dirty_lines.entry(page_addr).or_default() |= mask;
        }
        if any_watched {
            match &mut self.dirty_ranges {
                Some(ranges) if ranges.len() < DIRTY_RANGES => ranges.push((addr, len)),
                ranges => *ranges = None,
            }
        }
        self.epoch += 1;
        self.code_generation += 1;
        for version in &mut self.versions[start..=last] {
            *version = self.epoch;
        }
    }

    pub fn range(&self, addr: u32, len: usize) -> Result<std::ops::Range<usize>, String> {
        self.attach()?;
        let start = addr
            .checked_sub(self.base)
            .ok_or("address below memory window")? as usize;
        let end = start
            .checked_add(len)
            .filter(|&end| end <= self.len)
            .ok_or("address outside memory window")?;
        Ok(start..end)
    }

    /// Borrow ordinary exclusively owned storage. Shared device pages require
    /// read_into/read_data so no ordinary reference escapes over atomic bytes.
    pub fn read(&self, addr: u32, len: usize) -> Result<&[u8], String> {
        let range = self.committed(addr, len)?;
        if self.overlays(&range) {
            return Err("shared bytes require an atomic copy".into());
        }

        self.count_read(len);
        // SAFETY: committed ordinary storage remains immutable for this borrow.
        Ok(unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().add(range.start), range.len()) })
    }

    /// Borrow writable ordinary storage while the execution owner is paused.
    /// A watched page always retains the normal store/invalidation path.
    pub fn writable_bytes(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        let range = self.committed(addr, len).ok()?;
        let info = self.host_range(&range);
        if info.protection & WRITE == 0 || info.flags & SHARED != 0 || info.watched || info.resident
        {
            return None;
        }
        self.count_write(len);
        // SAFETY: the entire range is committed, writable, exclusively owned
        // ordinary storage, with no code observations to invalidate.
        Some(unsafe {
            std::slice::from_raw_parts_mut(self.ptr.as_ptr().add(range.start), range.len())
        })
    }

    /// Retain a contiguous read-only file allocation independently of guest
    /// unmapping or protection changes. No file bytes are touched here.
    pub fn read_only_file_view(
        &self,
        addr: u32,
        len: usize,
    ) -> Option<crate::shared_memory::ReadOnlyFileView> {
        let range = self.committed(addr, len).ok()?;
        if range.is_empty() {
            return None;
        }
        if self.host_range(&range).protection & READ == 0 {
            return None;
        }
        let (storage, offset) = self.storage_run(&range, self.host_range(&range))?;
        storage.read_only_view(offset, len)
    }

    pub fn read_data(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String> {
        let range = self.committed(addr, len)?;
        if self.overlays(&range) {
            let mut bytes = vec![0; len];
            self.read_into(addr, &mut bytes)?;
            return Ok(Cow::Owned(bytes));
        }
        self.count_read(len);
        // SAFETY: bounds checked, allocation alive, shared borrow prevents executor writes.
        Ok(Cow::Borrowed(unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr().add(range.start), range.len())
        }))
    }

    /// Whether committed guest bytes at `addr` equal `expected`. Ordinary
    /// storage is compared in place; overlays go through a stack buffer, so
    /// code validation never allocates.
    pub fn matches(&self, addr: u32, expected: &[u8]) -> bool {
        let Ok(range) = self.committed(addr, expected.len()) else {
            return false;
        };
        if !self.overlays(&range) {
            // SAFETY: bounds checked, allocation alive, shared borrow prevents executor writes.
            let bytes = unsafe {
                std::slice::from_raw_parts(self.ptr.as_ptr().add(range.start), range.len())
            };
            return bytes == expected;
        }
        let mut buffer = [0; 64];
        let mut at = addr;
        expected.chunks(64).all(|chunk| {
            let bytes = &mut buffer[..chunk.len()];
            let same = self.read_into(at, bytes).is_ok() && bytes == chunk;
            at = at.wrapping_add(chunk.len() as u32);
            same
        })
    }

    #[inline]
    pub fn read_into(&self, addr: u32, destination: &mut [u8]) -> Result<(), String> {
        let range = self.range(addr, destination.len())?;
        let info = self.host_range(&range);
        if !info.committed {
            return Err(format!("unmapped guest memory at {addr:#x}"));
        }
        self.count_read(destination.len());
        if info.flags & SHARED == 0 {
            // SAFETY: committed ordinary storage and non-aliasing caller output.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.ptr.as_ptr().add(range.start),
                    destination.as_mut_ptr(),
                    range.len(),
                )
            };
            return Ok(());
        }
        self.read_overlay(range, info, destination)
    }

    /// Copy the guest bytes at `addr` into `out` while they are readable
    /// and ready, without faulting, counting a guest read or reading a file
    /// page for the first time. Returns the bytes copied and, when fewer
    /// than asked, why the next one was not.
    pub fn peek(&self, addr: u32, out: &mut [u8]) -> (usize, Option<Unready>) {
        let mut done = 0;
        while done < out.len() {
            let Some(at) = u32::try_from(done)
                .ok()
                .and_then(|done| addr.checked_add(done))
            else {
                return (done, Some(Unready::Unreadable));
            };
            let len = (PAGE_SIZE - at as usize % PAGE_SIZE).min(out.len() - done);
            let Ok(range) = self.range(at, len) else {
                return (done, Some(Unready::Unreadable));
            };
            let info = self.host_range(&range);
            if !info.committed || info.protection & READ == 0 {
                return (done, Some(Unready::Unreadable));
            }
            let page = range.start / PAGE_SIZE;
            if let Some(SharedPage::File { page: file, .. }) = self.shared_pages.get(&page)
                && !file.initialized()
            {
                return (done, Some(Unready::NotRead));
            }
            let output = &mut out[done..done + len];
            if info.flags & SHARED == 0 {
                // SAFETY: committed ordinary storage and non-aliasing output.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.ptr.as_ptr().add(range.start),
                        output.as_mut_ptr(),
                        len,
                    )
                };
            } else if self.read_overlay(range, info, output).is_err() {
                return (done, Some(Unready::Unreadable));
            }
            done += len;
        }
        (done, None)
    }

    fn read_overlay(
        &self,
        range: std::ops::Range<usize>,
        info: HostRange,
        destination: &mut [u8],
    ) -> Result<(), String> {
        if let Some((storage, offset)) = self.storage_run(&range, info) {
            if self.host_diagnostics {
                let mut counts = self.host_access.get();
                counts.shared_copies += 1;
                self.host_access.set(counts);
            }
            crate::backend::SharedReadView::copy_into(storage.as_ref(), offset, destination);
            return Ok(());
        }
        let mut at = range.start;
        while at < range.end {
            if self.host_diagnostics {
                let mut counts = self.host_access.get();
                counts.fallbacks += 1;
                self.host_access.set(counts);
            }
            let page = at / PAGE_SIZE;
            let len = (PAGE_SIZE - at % PAGE_SIZE).min(range.end - at);
            let output = &mut destination[at - range.start..at - range.start + len];
            if self.perms[page] & AUDIO != 0 {
                // SAFETY: committed, page-padded PCM alias; all Rust accessors
                // use the word atomic contract in shared_memory.
                unsafe { crate::shared_memory::atomic_copy(self.ptr.as_ptr().add(at), output) };
                if self.host_diagnostics {
                    let mut counts = self.host_access.get();
                    counts.shared_copies += 1;
                    self.host_access.set(counts);
                }
            } else if let Some(storage) = self.shared_pages.get(&page) {
                storage.read_into(at % PAGE_SIZE, output)?;
                if matches!(storage, SharedPage::Storage { .. }) && self.host_diagnostics {
                    let mut counts = self.host_access.get();
                    counts.shared_copies += 1;
                    self.host_access.set(counts);
                }
            } else {
                // SAFETY: committed ordinary page, valid non-aliasing output.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.ptr.as_ptr().add(at),
                        output.as_mut_ptr(),
                        len,
                    )
                };
            }
            at += len;
        }
        Ok(())
    }

    /// Whether an access to `range` must first stage file bytes or, for a
    /// store, retire a private copy. Shared storage pages need neither.
    fn stages(&self, range: &std::ops::Range<usize>, write: bool) -> bool {
        let pages = range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE;
        (write
            && pages
                .clone()
                .any(|page| self.private_copy_pages.get(page) == Some(&Some(true))))
            || self
                .shared_pages
                .range(pages)
                .any(|(_, page)| page.file_page())
    }

    /// Whether `page` holds its bytes in the linear storage: it is not
    /// shared, or it is an owned private copy, whose SHARED bit is only a
    /// store barrier (as `native_permissions` treats it).
    fn linear(&self, page: usize) -> bool {
        self.perms[page] & SHARED == 0 || self.private_copy_pages.get(page) == Some(&Some(true))
    }

    /// Like `read`, but owned private copies are read too.
    pub fn read_linear(&self, addr: u32, len: usize) -> Result<&[u8], String> {
        let range = self.committed(addr, len)?;
        if !range.is_empty()
            && !(range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE)
                .all(|page| self.linear(page))
        {
            return Err("shared bytes require an atomic copy".into());
        }

        // SAFETY: committed linear storage remains immutable for this borrow.
        Ok(unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().add(range.start), range.len()) })
    }

    /// Like `direct` for a read, but owned private copies are read too.
    #[inline]
    pub fn direct_read(&self, addr: u32, len: usize) -> Option<*const u8> {
        if let Some(p) = self.direct(addr, len, false) {
            return Some(p);
        }
        let offset = addr.wrapping_sub(self.base) as usize;
        let page = offset / PAGE_SIZE;
        let last = offset.checked_add(len.checked_sub(1)?)?;
        let readable = last < self.len
            && page == last / PAGE_SIZE
            && self.mapped[page]
            && self.perms[page] & READ != 0
            && self.linear(page);
        // SAFETY: offset + len lies inside the owned allocation.
        readable.then(|| unsafe { self.ptr.as_ptr().add(offset).cast_const() })
    }

    /// Host address of `len` bytes within one ordinary page that guest code
    /// may access directly: mapped, permitted, not shared, and for writes not
    /// observed dependency bytes, so no overlay or invalidation is involved.
    /// Native host protection also excludes executable pages through `writes_code`.
    /// Use the pointer before any mapping, protection or code observation changes.
    #[inline]
    pub fn direct(&self, addr: u32, len: usize, write: bool) -> Option<*mut u8> {
        let offset = addr.wrapping_sub(self.base) as usize;
        let last = offset.checked_add(len.checked_sub(1)?)?;
        if last >= self.len || offset / PAGE_SIZE != last / PAGE_SIZE {
            return None;
        }
        let page = offset / PAGE_SIZE;
        let perms = self.perms[page];
        let allowed = if write {
            perms & WRITE != 0
                && perms & SHARED == 0
                && !self.writes_code(&(offset..last + 1))
                && !self.watches_writes(&(offset..last + 1))
        } else {
            perms & READ != 0 && perms & SHARED == 0
        };
        // SAFETY: offset + len lies inside the owned allocation.
        (allowed && self.mapped[page]).then(|| unsafe { self.ptr.as_ptr().add(offset) })
    }

    #[inline]
    fn overlays(&self, range: &std::ops::Range<usize>) -> bool {
        self.host_range(range).flags & SHARED != 0
    }

    pub fn shared_range(&self, address: u32, len: usize) -> bool {
        self.range(address, len)
            .is_ok_and(|range| self.overlays(&range))
    }

    /// One writable PCM page, with no code or fallible file storage involved.
    pub(crate) fn writable_audio(&self, address: u32, len: usize) -> bool {
        let Ok(range) = self.range(address, len) else {
            return false;
        };
        if range.is_empty() || range.start / PAGE_SIZE != (range.end - 1) / PAGE_SIZE {
            return false;
        }
        let page = range.start / PAGE_SIZE;
        self.perms[page] & (WRITE | EXEC) == WRITE
            && matches!(
                self.shared_pages.get(&page),
                Some(SharedPage::Storage { .. })
            )
    }

    /// Distinct guest views can overlap physically. REP must retain its element
    /// order (including propagation) instead of snapshotting such bytes.
    pub fn rep_alias_hazard(&self, source: u32, destination: u32, len: usize) -> bool {
        let (Ok(src), Ok(dst)) = (self.range(source, len), self.range(destination, len)) else {
            return true;
        };
        let aliased = |range: &std::ops::Range<usize>| {
            self.overlays(range)
                || (!range.is_empty()
                    && self
                        .resident
                        .range(range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE)
                        .next()
                        .is_some())
        };
        if !aliased(&src) || !aliased(&dst) {
            return false;
        }
        if len == 0 {
            return false;
        }
        let mut source_spans = std::collections::HashMap::<(u8, usize), Vec<(usize, usize)>>::new();
        for (page, (kind, id, base)) in self.identities(&src) {
            let begin = src.start.max(page * PAGE_SIZE) - page * PAGE_SIZE + base;
            let end = src.end.min((page + 1) * PAGE_SIZE) - page * PAGE_SIZE + base;
            source_spans
                .entry((kind, id))
                .or_default()
                .push((begin, end));
        }
        for (page, (kind, id, base)) in self.identities(&dst) {
            let begin = dst.start.max(page * PAGE_SIZE) - page * PAGE_SIZE + base;
            let end = dst.end.min((page + 1) * PAGE_SIZE) - page * PAGE_SIZE + base;
            if source_spans
                .get(&(kind, id))
                .is_some_and(|spans| spans.iter().any(|&(a, b)| begin < b && a < end))
            {
                return true;
            }
        }
        false
    }

    /// The storage behind each overlay or resident file page of `range`.
    fn identities(
        &self,
        range: &std::ops::Range<usize>,
    ) -> impl Iterator<Item = (usize, (u8, usize, usize))> + '_ {
        let pages = range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE;
        let shared = self
            .shared_pages
            .range(pages.clone())
            .map(|(page, storage)| (page, storage.identity()));
        let resident = self
            .resident
            .range(pages)
            .map(|(&page, file)| (page, (1, std::rc::Rc::as_ptr(file) as usize, 0)));
        shared.chain(resident)
    }

    pub fn map_shared_audio(
        &mut self,
        addr: u32,
        len: usize,
    ) -> Result<Arc<SharedAllocation>, String> {
        if self.reservation.is_none() {
            return Err("shared audio requires reserved guest memory".into());
        }
        let pages = self.pages(addr, len)?;
        if self.mapped[pages.clone()].iter().any(|&mapped| mapped) {
            return Err("overlapping shared audio mapping".into());
        }

        let storage = SharedAllocation::new(len)?;

        for (index, page) in pages.clone().enumerate() {
            self.shared_pages.insert(
                page,
                SharedPage::Storage {
                    storage: storage.clone(),
                    offset: index * PAGE_SIZE,
                },
            );
        }
        self.map_generation += 1;
        Arc::make_mut(&mut self.mapped)[pages.clone()].fill(true);
        self.fast.invalidate(pages.clone());
        Arc::make_mut(&mut self.perms)[pages.clone()].fill(READ | WRITE | SHARED);
        self.update_plain_pages(pages.clone());
        #[cfg(unix)]
        self.linearize(pages);
        self.touch(addr, len);
        Ok(storage)
    }

    /// Maps shared file `storage` with guest `perms`. `coherent` promises
    /// every writer of the backing file goes through this memory. Every
    /// guest access sees the file's other mappings at once.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    pub fn map_shared_file(
        &mut self,
        addr: u32,
        len: usize,
        storage: Arc<SharedAllocation>,
        perms: u8,
        coherent: bool,
    ) -> Result<(), String> {
        let pages = self.pages(addr, len)?;
        if self.reservation.is_none()
            || perms & !(READ | WRITE | EXEC) != 0
            || perms & READ == 0
            || self.mapped[pages.clone()].iter().any(|&mapped| mapped)
        {
            return Err("invalid or overlapping shared file mapping".into());
        }
        for (index, page) in pages.clone().enumerate() {
            if coherent && let Some(key) = storage.file_page(index * PAGE_SIZE) {
                self.aliases.entry(key).or_default().insert(page);
                self.coherent.insert(page);
            }
            self.shared_pages.insert(
                page,
                SharedPage::Storage {
                    storage: storage.clone(),
                    offset: index * PAGE_SIZE,
                },
            );
        }
        self.map_generation += 1;
        Arc::make_mut(&mut self.mapped)[pages.clone()].fill(true);
        self.fast.invalidate(pages.clone());
        Arc::make_mut(&mut self.perms)[pages.clone()].fill(perms | SHARED);
        self.update_plain_pages(pages.clone());
        for page in pages.clone() {
            if self.coherent.contains(&page)
                && self.code.contains_key(&page)
                && let Some(aliases) = self
                    .file_page_key(page)
                    .and_then(|key| self.aliases.get(&key))
            {
                let aliases: Vec<_> = aliases.iter().copied().collect();
                for alias in aliases {
                    self.unlinearize(alias..alias + 1)?;
                }
            }
        }
        self.linearize(pages);
        self.touch(addr, len);
        Ok(())
    }

    /// Code whose writers are all tracked by this memory owner.
    pub fn code_tracked(&self, address: u32) -> bool {
        self.range(address, 1).is_ok_and(|range| {
            let page = range.start / PAGE_SIZE;
            self.linear(page) || self.coherent.contains(&page)
        })
    }

    fn file_page_key(&self, page: usize) -> Option<FilePageIdentity> {
        match self.shared_pages.get(&page)? {
            SharedPage::Storage { storage, offset } => storage.file_page(*offset),
            _ => None,
        }
    }

    fn remove_shared_page(&mut self, page: usize) {
        self.coherent.remove(&page);
        if let Some(key) = self.file_page_key(page)
            && let Some(aliases) = self.aliases.get_mut(&key)
        {
            aliases.remove(&page);
            if aliases.is_empty() {
                self.aliases.remove(&key);
            }
        }
        self.shared_pages.remove(&page);
    }

    /// External writers permanently revoke tracking for all views of this file.
    pub fn revoke_shared_file_coherence(&mut self, file: FileIdentity) {
        let keys: Vec<_> = self
            .aliases
            .range((file, 0)..=(file, u64::MAX))
            .map(|(&key, _)| key)
            .collect();
        for key in keys {
            for page in self.aliases.remove(&key).into_iter().flatten() {
                self.coherent.remove(&page);
                if self.code.contains_key(&page) {
                    self.touch(self.base + (page * PAGE_SIZE) as u32, PAGE_SIZE);
                }
            }
        }
    }

    fn alias_watched(&self, page: usize) -> bool {
        self.file_page_key(page)
            .and_then(|key| self.aliases.get(&key))
            .is_some_and(|aliases| {
                aliases
                    .iter()
                    .any(|&alias| self.coherent.contains(&alias) && self.code.contains_key(&alias))
            })
    }

    fn observed_aliases(
        &self,
        page: usize,
        bytes: std::ops::Range<usize>,
    ) -> impl Iterator<Item = usize> + '_ {
        self.file_page_key(page)
            .and_then(|key| self.aliases.get(&key))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&alias| {
                alias != page
                    && self.coherent.contains(&alias)
                    && self.writes_code(
                        &(alias * PAGE_SIZE + bytes.start..alias * PAGE_SIZE + bytes.end),
                    )
            })
    }

    fn touch_aliases(&mut self, range: std::ops::Range<usize>) {
        for (page, bytes) in page_spans(range) {
            let aliases: Vec<_> = self.observed_aliases(page, bytes.clone()).collect();
            for alias in aliases {
                self.touch(
                    self.base + (alias * PAGE_SIZE + bytes.start) as u32,
                    bytes.len(),
                );
            }
        }
    }

    /// Shows the host pages of the window that storage pages `pages`, just
    /// mapped with one protection, wholly cover. A view the window cannot
    /// show (no window, or not host page aligned) keeps reaching its storage
    /// through `Memory`.
    #[cfg(unix)]
    fn linearize(&mut self, pages: std::ops::Range<usize>) {
        if self.window.is_none() || pages.is_empty() || self.attach().is_err() {
            return;
        }
        let slack = self.window_slack();
        let reservation = self.reservation.as_ref().unwrap();
        let Some(host) = reservation
            .direct_fault_view()
            .map(|view| view.host_page_size())
        else {
            return;
        };
        let first = (slack + pages.start * PAGE_SIZE).next_multiple_of(host);
        let end = (slack + pages.end * PAGE_SIZE) / host * host;
        if first >= end {
            return;
        }
        let linear = (first - slack) / PAGE_SIZE..(end - slack) / PAGE_SIZE;
        let Some(SharedPage::Storage { storage, offset }) = self.shared_pages.get(&linear.start)
        else {
            return;
        };
        let perms = self.perms[linear.start];
        if perms & EXEC != 0 || linear.clone().any(|page| self.alias_watched(page)) {
            return;
        }
        let Some(source) = storage.host_pages(*offset, end - first, host) else {
            return;
        };
        let protection =
            crate::virtual_memory::GuestPageProtection::new(perms & (READ | WRITE), false)
                .expect("guest permissions");
        // SAFETY: the storage stays mapped while the pages hold it, and
        // `unmap` and `protect` remove the overlay before they drop it.
        if let Err(error) =
            unsafe { reservation.overlay_direct(first, end - first, source, protection) }
        {
            log::warn!(
                "cannot show shared storage at guest page {:#x}: {error}",
                linear.start
            );
            return;
        }
        self.map_generation += 1;
        for page in &mut Arc::make_mut(&mut self.perms)[linear.clone()] {
            *page |= LINEAR;
        }
        self.update_plain_pages(linear.clone());
        self.fast.invalidate(linear);
    }

    /// Ends the window's view of every linear storage overlay that meets
    /// `pages`; translated code then reaches them through `Memory` again.
    #[cfg(unix)]
    fn unlinearize(&mut self, pages: std::ops::Range<usize>) -> Result<(), String> {
        if !self.perms[pages.clone()].iter().any(|&p| p & LINEAR != 0) {
            return Ok(());
        }
        self.attach()?;
        let slack = self.window_slack();
        self.map_generation += 1;
        let removed = self
            .reservation
            .as_ref()
            .unwrap()
            .remove_overlays(slack + pages.start * PAGE_SIZE, pages.len() * PAGE_SIZE)?;
        for range in removed {
            let pages = (range.start - slack) / PAGE_SIZE..(range.end - slack) / PAGE_SIZE;
            for page in &mut Arc::make_mut(&mut self.perms)[pages.clone()] {
                *page &= !LINEAR;
            }
            self.update_plain_pages(pages.clone());
            self.fast.invalidate(pages);
        }
        Ok(())
    }

    /// Prepared private bytes may execute without externally mutable code.
    pub fn map_private_copy_pages(
        &mut self,
        addr: u32,
        bytes: &[u8],
        perms: u8,
    ) -> Result<(), String> {
        let pages = self.pages(addr, bytes.len())?;
        if perms & !7 != 0 {
            return Err("invalid private snapshot protection".into());
        }
        self.map(addr, bytes.len(), READ | WRITE)?;
        if let Err(error) = self.write(addr, bytes) {
            let _ = self.unmap(addr, bytes.len());
            return Err(error);
        }
        self.map_generation += 1;
        for page in pages.clone() {
            self.private_copy_pages[page] = Some(true);

            Arc::make_mut(&mut self.perms)[page] |= SHARED;
        }
        self.update_plain_pages(pages.clone());
        self.fast.invalidate(pages);
        if let Err(error) = self.protect(addr, bytes.len(), perms) {
            let _ = self.unmap(addr, bytes.len());
            return Err(error);
        }
        Ok(())
    }

    pub fn privatize_copy_pages(&mut self, addr: u32, len: usize) -> Result<(), String> {
        let pages = self.pages(addr, len)?;
        let range = self.committed(addr, len)?;
        if pages
            .clone()
            .any(|page| self.private_copy_pages[page].is_none())
        {
            return Err("only owned private snapshots can be privatized".into());
        }
        self.prepare_private_copy_range(&range)?;
        Ok(())
    }
    fn prepare_private_copy_range(&mut self, range: &std::ops::Range<usize>) -> Result<(), String> {
        if range.is_empty() {
            return Ok(());
        }
        let begin = range.start / PAGE_SIZE;
        let end = (range.end - 1) / PAGE_SIZE + 1;
        let changed: Vec<_> = self.private_copy_pages[begin..end]
            .iter()
            .enumerate()
            .filter_map(|(offset, copy)| (*copy == Some(true)).then_some(begin + offset))
            .collect();

        if !changed.is_empty() {
            self.map_generation += 1;
        }
        self.private_copy_epoch += changed.len() as u64;
        for &page in &changed {
            self.private_copy_pages[page] = Some(false);
            Arc::make_mut(&mut self.perms)[page] &= !SHARED;

            self.update_plain_pages(page..page + 1);
            self.fast.invalidate(page..page + 1);
        }
        if !changed.is_empty() {
            self.epoch += 1;
            self.code_generation += 1;
        }
        for &page in &changed {
            self.sync_window(page..page + 1)?;
        }
        Ok(())
    }

    pub fn map_file_pages(
        &mut self,
        addr: u32,
        backing: &[std::rc::Rc<crate::backend::FilePage>],
        perms: u8,
        copy_on_write: bool,
    ) -> Result<(), String> {
        let len = backing
            .len()
            .checked_mul(PAGE_SIZE)
            .ok_or("file view length overflow")?;
        let pages = self.pages(addr, len)?;
        if self.reservation.is_none()
            || perms & !(READ | WRITE) != 0
            || self.mapped[pages.clone()].iter().any(|&mapped| mapped)
        {
            return Err("invalid or overlapping data mapping".into());
        }
        for (page, storage) in pages.clone().zip(backing) {
            self.shared_pages.insert(
                page,
                SharedPage::File {
                    page: storage.clone(),
                    copy_on_write,
                },
            );
        }
        self.map_generation += 1;
        Arc::make_mut(&mut self.mapped)[pages.clone()].fill(true);
        self.fast.invalidate(pages.clone());
        Arc::make_mut(&mut self.perms)[pages.clone()].fill(perms | SHARED);
        self.update_plain_pages(pages);
        self.touch(addr, len);
        Ok(())
    }

    /// Moves a prepared, non-copy-on-write file page into this window while
    /// no other view holds it there. Native code then accesses it as ordinary
    /// memory, and every other accessor reaches the same bytes through the
    /// page. Dropping SHARED never invalidates a native assumption: code
    /// still holding the old permission takes the helper path to these bytes.
    fn make_resident(&mut self, page: usize) {
        if self.reservation.is_none() {
            return;
        }
        let Some(SharedPage::File {
            page: storage,
            copy_on_write: false,
        }) = self.shared_pages.get(&page)
        else {
            return;
        };
        if storage.resident() || self.commit_pages(page * PAGE_SIZE, PAGE_SIZE).is_err() {
            return;
        }
        let storage = storage.clone();
        // SAFETY: the committed window page stays valid until unmap or drop
        // evicts it, and FilePage access is confined to this worker.
        if unsafe { storage.make_resident(self.ptr.as_ptr().add(page * PAGE_SIZE)) }.is_err() {
            let _ = self.decommit_pages(page * PAGE_SIZE, PAGE_SIZE);
            return;
        }
        self.map_generation += 1;
        self.remove_shared_page(page);
        self.resident.insert(page, storage);
        self.resident_pages[page] = true;
        Arc::make_mut(&mut self.perms)[page] &= !SHARED;
        self.update_plain_pages(page..page + 1);
        if self.sync_window(page..page + 1).is_err() {
            // Translated code then reaches the page as a soft page.
            log::warn!("cannot open resident file page {page:#x} in the guest window");
        }
        self.fast.invalidate(page..page + 1);
        self.touch(self.base + (page * PAGE_SIZE) as u32, PAGE_SIZE);
    }
    pub fn private_copy_epoch(&self) -> u64 {
        self.private_copy_epoch
    }
    pub fn file_page_copy_on_write(&self, addr: u32) -> Option<bool> {
        let page = addr.checked_sub(self.base)? as usize / PAGE_SIZE;
        if let Some(copy) = self.private_copy_pages.get(page).and_then(Option::as_ref) {
            return Some(*copy);
        }
        if self.resident.contains_key(&page) {
            return Some(false);
        }
        match self.shared_pages.get(&page)? {
            SharedPage::File { copy_on_write, .. } => Some(*copy_on_write),
            _ => None,
        }
    }

    /// Prepare a native guest memory operand before changing its registers or
    /// flags. Validate the full range first, then resolve lazy file reads and
    /// stage every COW snapshot before installing any private page. Prepared
    /// file reads/stores cannot encounter a later first-touch IO failure while
    /// the same execution owner retains this memory borrow.
    ///
    /// This does not expose an ordinary shared Rust slice. PCM still requires
    /// aligned word atomics; executable-page stores stay in the cold lane.
    pub fn prepare_native_access(
        &mut self,
        addr: u32,
        len: usize,
        write: bool,
    ) -> Result<(), String> {
        let range = self.committed(addr, len)?;
        if !range.is_empty() {
            let required = if write { WRITE } else { READ };
            let permissions = &self.perms[range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE];
            if permissions.iter().any(|p| p & required == 0) {
                return Err("native guest access permission fault".into());
            }
            // The same rule as the native permission snapshot: only observed
            // code pages keep the store barrier in selective mode. Rejecting
            // every EXEC page here turned unobserved RWX shared-page stores,
            // which the snapshot admits, into guest write faults.
            if write && self.writes_code(&range) {
                return Err("native executable-page stores require the cold lane".into());
            }
        }
        self.prepare_file_range(&range, write)
    }

    fn prepare_file_range(
        &mut self,
        range: &std::ops::Range<usize>,
        write: bool,
    ) -> Result<(), String> {
        if range.is_empty() || !self.stages(range, write) {
            return Ok(());
        }
        let mut private = Vec::new();
        for (index, storage) in self
            .shared_pages
            .range(range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE)
        {
            if let SharedPage::File {
                page,
                copy_on_write,
            } = storage
            {
                if write && *copy_on_write {
                    private.push((index, crate::backend::FilePage::new(page.snapshot()?)));
                } else {
                    page.prepare()?;
                }
            }
        }
        if write {
            self.prepare_private_copy_range(range)?;
        }
        if !private.is_empty() {
            self.map_generation += 1;
        }
        for (index, prepared) in private {
            let Some(SharedPage::File {
                page,
                copy_on_write,
            }) = self.shared_pages.get_mut(&index)
            else {
                unreachable!()
            };
            *page = prepared;
            *copy_on_write = false;
        }
        // Snapshot mappings already own their initialized linear bytes. The
        // barrier guarantees that no inline store can bypass this first write.
        // All permissions and fallible file snapshots were checked above.
        for page in range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE {
            self.make_resident(page);
        }
        Ok(())
    }

    pub fn copy(&mut self, source: u32, destination: u32, len: usize) -> Result<(), String> {
        let src = self.committed(source, len)?;
        let dst = self.committed(destination, len)?;
        if self.overlays(&src) || self.overlays(&dst) {
            let mut scratch = [0; PAGE_SIZE];
            let backwards =
                destination > source && u64::from(destination) < u64::from(source) + len as u64;
            let mut left = len;
            let mut at = 0;
            while left != 0 {
                let count = left.min(PAGE_SIZE);
                let offset = if backwards { left - count } else { at };
                self.read_into(source + offset as u32, &mut scratch[..count])?;
                self.write(destination + offset as u32, &scratch[..count])?;
                left -= count;
                at += count;
            }
            return Ok(());
        }
        if self.writes_code(&dst) {
            self.touch(destination, len);
        }

        self.count_read(len);
        self.count_write(len);
        // SAFETY: committed ordinary ranges, exclusively borrowed memory, and
        // ptr::copy preserves memmove overlap semantics.
        unsafe {
            std::ptr::copy(
                self.ptr.as_ptr().add(src.start),
                self.ptr.as_ptr().add(dst.start),
                len,
            )
        };
        self.wrote(dst, || None);
        Ok(())
    }

    pub fn fill(&mut self, address: u32, pattern: &[u8], len: usize) -> Result<(), String> {
        let range = self.committed(address, len)?;
        if pattern.is_empty() {
            return Err("empty fill pattern".into());
        }
        if let [byte] = *pattern
            && !self.overlays(&range)
        {
            if self.writes_code(&range) {
                self.touch(address, len);
            }

            self.count_write(len);
            // SAFETY: a committed ordinary range of exclusively borrowed memory.
            unsafe { std::ptr::write_bytes(self.ptr.as_ptr().add(range.start), byte, len) };
            self.wrote(range, || None);
            return Ok(());
        }
        let mut scratch = [0; PAGE_SIZE];
        let mut at = 0;
        while at < len {
            let count = (len - at).min(PAGE_SIZE);
            for (index, byte) in scratch[..count].iter_mut().enumerate() {
                *byte = pattern[(at + index) % pattern.len()];
            }
            self.write(address + at as u32, &scratch[..count])?;
            at += count;
        }
        Ok(())
    }

    /// Locked scalar access. Device and coherent storage use their existing
    /// aligned word atomics. Wider accesses keep the guest's single-owner
    /// semantics and the ordinary shared-copy sequence.
    pub(crate) fn update_locked(
        &mut self,
        addr: u32,
        width: usize,
        pc: u32,
        mut update: impl FnMut(u64) -> u64,
    ) -> Result<(), String> {
        let range = self.committed(addr, width)?;
        let info = self.host_range(&range);
        if info.protection & (READ | WRITE) != READ | WRITE
            || self.stores_code(addr, width)
            || self.read_watch_meets(addr, width)
            || self.write_requires_frame(addr, width)
        {
            return Err("locked guest access requires owner replay".into());
        }
        if info.flags & SHARED != 0 && range.start % 4 + width <= 4 {
            if let Some((storage, offset)) = self.storage_run(&range, info) {
                if !storage.writable() {
                    return Err("locked write to a read-only shared view".into());
                }
                storage.update_word(offset, width, |old| update(u64::from(old)) as u32);
                self.count_read(width);
                self.count_write(width);
                return Ok(());
            }
            if info.flags & AUDIO != 0 {
                // SAFETY: this checked PCM span lies inside one word of the live alias.
                unsafe {
                    crate::shared_memory::atomic_update(
                        self.ptr.as_ptr().add(range.start),
                        width,
                        |old| update(u64::from(old)) as u32,
                    );
                }
                self.count_read(width);
                self.count_write(width);
                return Ok(());
            }
        }
        let mut bytes = [0; 8];
        self.read_into(addr, &mut bytes[..width])?;
        let value = update(u64::from_le_bytes(bytes)).to_le_bytes();
        self.write_by(addr, &value[..width], || Some(pc))
    }

    /// Host-side initialization or patch write. Bypasses guest permissions but
    /// validates mappings and updates executable-page versions. Guest stores
    /// must validate WRITE permission before using this operation.
    pub fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), String> {
        self.write_by(addr, bytes, || None)
    }

    /// Publish a committed store using its own writer on an exact intersection.
    pub fn write_by(
        &mut self,
        addr: u32,
        bytes: &[u8],
        writer: impl FnOnce() -> Option<u32>,
    ) -> Result<(), String> {
        self.write_bytes(addr, bytes)?;
        if !self.write_watches.is_empty() {
            let start = (addr - self.base) as usize;
            self.wrote(start..start + bytes.len(), writer);
        }
        Ok(())
    }

    fn write_bytes(&mut self, addr: u32, bytes: &[u8]) -> Result<(), String> {
        let range = self.committed(addr, bytes.len())?;
        let info = self.host_range(&range);
        let overlays = info.flags & SHARED != 0;
        // Keep ordinary stores allocation-free. Overlay stores resolve every
        // fallible page read and private COW snapshot before committing bytes,
        // so a later I/O failure cannot leave a restarted scalar store half done.
        if overlays && info.storage_offset == usize::MAX {
            self.prepare_file_range(&range, true)?;
        }
        if info.watched && self.writes_code(&range) {
            self.touch(addr, bytes.len());
        }

        if overlays {
            if !self.coherent.is_empty() {
                self.touch_aliases(range.clone());
            }
            if let Some((storage, offset)) = self.storage_run(&range, info) {
                if !storage.writable() {
                    return Err("write to a read-only shared file view".into());
                }
                storage.store_bytes(offset, bytes);
                self.count_write(bytes.len());
                if self.host_diagnostics {
                    let mut counts = self.host_access.get();
                    counts.shared_copies += 1;
                    self.host_access.set(counts);
                }
                return Ok(());
            }
            let mut at = range.start;
            while at < range.end {
                let page = at / PAGE_SIZE;
                let len = (PAGE_SIZE - at % PAGE_SIZE).min(range.end - at);
                let input = &bytes[at - range.start..at - range.start + len];
                if self.perms[page] & AUDIO != 0 {
                    // SAFETY: live writable PCM alias, using matching word atomics.
                    unsafe { crate::shared_memory::atomic_store(self.ptr.as_ptr().add(at), input) };
                } else if let Some(storage) = self.shared_pages.get_mut(&page) {
                    storage.write(at % PAGE_SIZE, input)?;
                } else {
                    // SAFETY: committed ordinary subrange and exclusive borrow.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            input.as_ptr(),
                            self.ptr.as_ptr().add(at),
                            len,
                        )
                    };
                }
                if self.host_diagnostics {
                    let mut counts = self.host_access.get();
                    counts.writes += u64::from(at == range.start);
                    counts.written_bytes += len as u64;
                    counts.fallbacks += 1;
                    counts.shared_copies += u64::from(matches!(
                        self.shared_pages.get(&page),
                        Some(SharedPage::Storage { .. })
                    ));
                    self.host_access.set(counts);
                }
                at += len;
            }
            return Ok(());
        }
        self.count_write(bytes.len());
        // SAFETY: checked range and exclusive borrow; source cannot alias this allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.ptr.as_ptr().add(range.start),
                bytes.len(),
            )
        };
        Ok(())
    }

    /// Set guest permissions and invalidate dependent decoded/compiled code.
    pub fn protect(&mut self, addr: u32, len: usize, perms: u8) -> Result<(), String> {
        if !(addr as usize).is_multiple_of(PAGE_SIZE)
            || len == 0
            || !len.is_multiple_of(PAGE_SIZE)
            || perms & !7 != 0
        {
            return Err("invalid page permissions or alignment".into());
        }
        let range = self.committed(addr, len)?;
        if perms & EXEC != 0
            && (self
                .shared_pages
                .range(range.start / PAGE_SIZE..range.end / PAGE_SIZE)
                .any(|(_, page)| page.file_page())
                || self
                    .resident
                    .range(range.start / PAGE_SIZE..range.end / PAGE_SIZE)
                    .next()
                    .is_some())
        {
            return Err("executable file views are not supported".into());
        }
        let pages = range.start / PAGE_SIZE..range.end / PAGE_SIZE;
        self.map_generation += 1;
        self.fast.invalidate(pages.clone());
        for page in &mut Arc::make_mut(&mut self.perms)[pages.clone()] {
            *page = perms | (*page & (SHARED | AUDIO | LINEAR));
        }
        self.update_plain_pages(pages.clone());
        #[cfg(unix)]
        self.keep_overlays_exact(pages.clone())?;
        // Revoke validation even if synchronizing host protection fails.
        self.touch(addr, len);
        self.sync_window(pages)?;
        Ok(())
    }

    /// Ends the overlays of host pages among `pages` whose guest pages no
    /// longer share one protection the storage takes, without EXEC: the
    /// window would then fault on accesses the guest may make.
    #[cfg(unix)]
    fn keep_overlays_exact(&mut self, pages: std::ops::Range<usize>) -> Result<(), String> {
        if !self.perms[pages.clone()].iter().any(|&p| p & LINEAR != 0) {
            return Ok(());
        }
        let slack = self.window_slack();
        let host = self
            .reservation
            .as_ref()
            .unwrap()
            .direct_fault_view()
            .map_or(PAGE_SIZE, |view| view.host_page_size());
        let span = host / PAGE_SIZE;
        let mut first = (slack + pages.start * PAGE_SIZE) / host * host;
        while first < slack + pages.end * PAGE_SIZE {
            let chunk = (first - slack) / PAGE_SIZE..(first - slack) / PAGE_SIZE + span;
            first += host;
            let perms = &self.perms[chunk.clone()];
            if perms[0] & LINEAR == 0 {
                continue;
            }
            let writable = matches!(
                self.shared_pages.get(&chunk.start),
                Some(SharedPage::Storage { storage, .. }) if storage.writable()
            );
            let exact = perms.iter().all(|&p| p & 7 == perms[0] & 7)
                && perms[0] & EXEC == 0
                && (writable || perms[0] & WRITE == 0);
            if !exact {
                self.unlinearize(chunk)?;
            }
        }
        Ok(())
    }

    pub fn executable(&self, addr: u32, len: usize) -> bool {
        let Ok(r) = self.range(addr, len) else {
            return false;
        };
        !r.is_empty()
            && self.perms[r.start / PAGE_SIZE..=(r.end - 1) / PAGE_SIZE]
                .iter()
                .all(|p| p & EXEC != 0)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // The reservation hands its range back to the window, which must
        // then hold its views rather than another memory's.
        let _ = self.attach();
        // Sections outlive their views; give them their bytes back.
        for file in std::mem::take(&mut self.resident).into_values() {
            file.evict();
        }
        if self.reservation.is_some() {
            return;
        }
        // SAFETY: same layout as allocation; executors are dropped before Memory.
        unsafe {
            dealloc(
                self.ptr.as_ptr(),
                Layout::from_size_align(self.len, PAGE_SIZE).unwrap(),
            )
        };
    }
}

/// Whether every page of the committed span permits the operation.
pub fn accessible(memory: &Memory, address: u32, width: u8, permission: u8) -> bool {
    memory
        .committed(address, width as usize)
        .is_ok_and(|range| {
            memory.perms[range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE]
                .iter()
                .all(|p| p & permission != 0)
        })
}

#[cfg(test)]
mod file_page_tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    // spec: EXEC-PROBE-1
    #[test]
    fn peek_copies_only_readable_ready_bytes() {
        let mut memory = Memory::reserve(0x10000, 4 * PAGE_SIZE).unwrap();
        memory.map(0x10000, 2 * PAGE_SIZE, READ | WRITE).unwrap();
        memory.write(0x10ffe, &[1, 2, 3, 4]).unwrap();
        memory.protect(0x11000, PAGE_SIZE, 0).unwrap();
        let mut out = [0; 8];
        assert_eq!(
            memory.peek(0x10ffc, &mut out),
            (4, Some(Unready::Unreadable))
        );
        assert_eq!(out[..4], [0, 0, 1, 2]);
        memory.protect(0x11000, PAGE_SIZE, READ).unwrap();
        assert_eq!(memory.peek(0x10ffc, &mut out), (8, None));
        assert_eq!(
            memory.peek(0x11ffc, &mut out),
            (4, Some(Unready::Unreadable))
        );
        let loads = Rc::new(Cell::new(0));
        let counted = loads.clone();
        let lazy = crate::backend::FilePage::lazy(move || {
            counted.set(counted.get() + 1);
            Ok([7; PAGE_SIZE])
        });
        memory
            .map_file_pages(0x12000, std::slice::from_ref(&lazy), READ, false)
            .unwrap();
        assert_eq!(memory.peek(0x12000, &mut out), (0, Some(Unready::NotRead)));
        assert_eq!(loads.get(), 0, "a peek reads no file");
        lazy.prepare().unwrap();
        assert_eq!(memory.peek(0x12000, &mut out), (8, None));
        assert_eq!(out, [7; 8]);
        assert_eq!(
            memory.peek(u32::MAX, &mut out),
            (0, Some(Unready::Unreadable))
        );
    }

    // spec: EXEC-CORE-7, A64-MEM-13
    #[test]
    fn writable_bytes_require_ordinary_unwatched_writable_pages() {
        let mut memory = Memory::reserve(0x10000, 5 * PAGE_SIZE).unwrap();
        memory.map(0x10000, 3 * PAGE_SIZE, READ | WRITE).unwrap();
        memory
            .writable_bytes(0x10ffe, 4)
            .unwrap()
            .copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(memory.read(0x10ffe, 4).unwrap(), &[1, 2, 3, 4]);
        assert!(memory.writable_bytes(0x12fff, 2).is_none(), "unmapped tail");
        assert!(memory.writable_bytes(0xffff, 2).is_none());
        memory.protect(0x11000, PAGE_SIZE, READ).unwrap();
        assert!(
            memory.writable_bytes(0x10ffe, 4).is_none(),
            "read-only tail"
        );
        memory.watch_code(0x10010, 1);
        assert!(
            memory.writable_bytes(0x10020, 1).is_none(),
            "whole watched page"
        );
        memory
            .protect(0x12000, PAGE_SIZE, READ | WRITE | EXEC)
            .unwrap();
        memory.watch_code(0x12000, 1);
        assert!(memory.writable_bytes(0x12000, 1).is_none(), "code");
        memory
            .map_file_pages(
                0x13000,
                &[crate::backend::FilePage::new([0; PAGE_SIZE])],
                READ | WRITE,
                false,
            )
            .unwrap();
        assert!(memory.writable_bytes(0x13000, 1).is_none(), "file page");
        memory.prepare_native_access(0x13000, 1, false).unwrap();
        assert!(
            memory.writable_bytes(0x13000, 1).is_none(),
            "resident file page"
        );
        memory.map_shared_audio(0x14000, PAGE_SIZE).unwrap();
        assert!(
            memory.writable_bytes(0x14000, 1).is_none(),
            "shared storage"
        );
    }

    // spec: EXEC-WATCH-1
    #[test]
    fn a_write_watch_ends_at_the_first_committed_store_that_meets_it() {
        let mut memory = Memory::reserve(0x10000, 4 * PAGE_SIZE).unwrap();
        memory.map(0x10000, 3 * PAGE_SIZE, READ | WRITE).unwrap();
        let lines = |memory: &Memory, page: usize| unsafe { memory.code_lines().add(page).read() };
        assert!(memory.watch_writes(7, 0x10100, 0x20));
        assert!(!memory.watch_writes(7, 0x10200, 1), "name in use");
        assert!(!memory.watch_writes(8, 0x12f00, 0x200), "unmapped");
        assert_eq!(lines(&memory, 0), 1 << 4);
        assert_ne!(memory.native_permissions()[0] & EXEC, 0, "store barrier");
        // A store beside the bytes, even on their line, passes unseen.
        memory.write(0x10120, &[1]).unwrap();
        assert!(!memory.has_write_events());
        // The bytes take no direct store; the rest of the page does, and
        // the page no host borrow.
        assert!(memory.direct(0x10110, 4, true).is_none());
        assert!(memory.direct(0x10400, 4, true).is_some());
        assert!(memory.writable_bytes(0x10400, 4).is_none());
        memory.write(0x1011c, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(
            memory.take_write_events(),
            [WriteEvent::Wrote {
                watch: 7,
                address: 0x1011c,
                len: 4,
                writer: None,
            }]
        );
        assert_eq!(memory.read(0x1011c, 6).unwrap(), [1, 2, 3, 4, 5, 6]);
        // The watch is gone with its barrier.
        memory.write(0x10100, &[9]).unwrap();
        assert!(!memory.has_write_events());
        assert!(memory.direct(0x10110, 4, true).is_some());
        assert!(memory.writable_bytes(0x10400, 4).is_some());
        assert_eq!(lines(&memory, 0), 0);
        assert_eq!(memory.native_permissions()[0] & EXEC, 0);
        // Copies and fills end watches too; code keeps its page barred.
        memory.watch_code(0x11000, 1);
        assert!(memory.watch_writes(1, 0x11800, 8));
        assert!(memory.watch_writes(2, 0x12000, 8));
        assert_eq!(lines(&memory, 1), 1 | 1 << 32);
        memory.copy(0x10000, 0x11804, 8).unwrap();
        memory.fill(0x12006, &[5], 4).unwrap();
        assert_eq!(
            memory.take_write_events(),
            [
                WriteEvent::Wrote {
                    watch: 1,
                    address: 0x11804,
                    len: 4,
                    writer: None,
                },
                WriteEvent::Wrote {
                    watch: 2,
                    address: 0x12006,
                    len: 2,
                    writer: None,
                }
            ]
        );
        assert_eq!(lines(&memory, 1), 1);
        assert!(memory.writable_bytes(0x11400, 1).is_none(), "code");
        assert!(memory.writable_bytes(0x12000, 1).is_some());
        // Unmapping ends a watch; one taken back leaves nothing.
        assert!(memory.watch_writes(3, 0x12000, 4));
        assert!(memory.watch_writes(4, 0x10000, 4));
        memory.unmap(0x12000, PAGE_SIZE).unwrap();
        memory.unwatch_writes(4);
        memory.write(0x10000, &[0]).unwrap();
        assert_eq!(memory.take_write_events(), [WriteEvent::Ended { watch: 3 }]);
        assert!(memory.writable_bytes(0x10000, 1).is_some());
        // Shared storage is not watched.
        memory.map_shared_audio(0x13000, PAGE_SIZE).unwrap();
        assert!(!memory.watch_writes(5, 0x13000, 4));
    }

    // spec: EXEC-CORE-7
    #[test]
    fn direct_data_stores_follow_byte_dependencies_on_writable_executable_pages() {
        for permissions in [READ | WRITE, READ | WRITE | EXEC] {
            let mut memory = Memory::reserve(0x10000, PAGE_SIZE).unwrap();
            memory.map(0x10000, PAGE_SIZE, permissions).unwrap();
            native_store(&memory, 0x10040, &[1; 8]);
            assert_eq!(memory.read(0x10040, 8).unwrap(), [1; 8]);
            let epoch = memory.epoch;
            memory.watch_code(0x10040, 4);
            assert!(memory.epoch > epoch);
            assert!(memory.direct(0x10040, 4, true).is_none());
            assert!(memory.direct(0x1003f, 2, true).is_none());
            let version = memory.versions[0];
            native_store(&memory, 0x10044, &[2; 4]);
            assert_eq!(memory.versions[0], version);
            memory.write(0x10040, &[3; 4]).unwrap();
            assert!(memory.versions[0] > version);
            assert_eq!(memory.read(0x10040, 8).unwrap(), [3, 3, 3, 3, 2, 2, 2, 2]);
        }
    }

    #[test]
    fn private_copy_pages_keep_execution_cache_and_retire_barriers_per_write() {
        let mut memory = Memory::reserve(0x10000, 2 * PAGE_SIZE).unwrap();
        memory
            .map_private_copy_pages(0x10000, &[0x37; 2 * PAGE_SIZE], READ | EXEC)
            .unwrap();
        assert!(memory.executable(0x10000, 2 * PAGE_SIZE));
        assert_eq!(memory.read_data(0x10000, 4).unwrap().as_ref(), [0x37; 4]);
        memory.protect(0x10000, PAGE_SIZE, READ | WRITE).unwrap();
        assert!(memory.prepare_native_access(0x10ffe, 4, true).is_err());
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(true));
        memory.prepare_native_access(0x10000, 4, false).unwrap();
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        memory.write(0x10000, &[1, 2, 3, 4]).unwrap();
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(false));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(true));
        assert_eq!(memory.perms[0], READ | WRITE);
        assert!(memory.direct(0x10000, 4, true).is_some());
        memory
            .protect(0x11000, PAGE_SIZE, READ | WRITE | EXEC)
            .unwrap();
        memory.watch_code(0x11000, 4);
        let version = memory.versions[1];
        memory.copy(0x10000, 0x11000, 4).unwrap();
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(false));
        assert_eq!(memory.read(0x11000, 4).unwrap(), [1, 2, 3, 4]);
        assert!(memory.versions[1] > version);
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        assert_eq!(memory.file_page_copy_on_write(0x10000), None);
        memory.map(0x10000, PAGE_SIZE, READ | WRITE).unwrap();
        assert_eq!(memory.file_page_copy_on_write(0x10000), None);
        memory.fill(0x10000, &[0x63], PAGE_SIZE).unwrap();
        assert_eq!(memory.read(0x10000, 4).unwrap(), [0x63; 4]);
    }

    #[test]
    fn owned_private_copies_read_linearly_unlike_shared_pages() {
        let mut memory = Memory::reserve(0x10000, 2 * PAGE_SIZE).unwrap();
        memory
            .map_private_copy_pages(0x10000, &[0x37; PAGE_SIZE], READ | EXEC)
            .unwrap();
        assert!(memory.read(0x10ff0, 4).is_err());
        assert_eq!(memory.read_linear(0x10ff0, 4).unwrap(), [0x37; 4]);
        assert!(memory.direct_read(0x10ff0, 4).is_some());
        assert!(memory.direct_read(0x10ffe, 4).is_none(), "crosses a page");
        memory.map_shared_audio(0x11000, PAGE_SIZE).unwrap();
        assert!(memory.read_linear(0x10ffe, 4).is_err());
        assert!(memory.read_linear(0x11000, 4).is_err());
        assert!(memory.direct_read(0x11000, 4).is_none());
        // A privatized copy is an ordinary page.
        memory.protect(0x10000, PAGE_SIZE, READ | WRITE).unwrap();
        memory.write(0x10000, &[1]).unwrap();
        assert!(memory.read(0x10ff0, 4).is_ok());
    }

    #[test]
    fn code_bytes_match_across_ordinary_and_copy_pages() {
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        memory.map(0x10000, PAGE_SIZE, READ | EXEC).unwrap();
        memory
            .map_private_copy_pages(0x11000, &[0x29; PAGE_SIZE], READ | EXEC)
            .unwrap();
        memory.write(0x10ffe, &[0x17; 2]).unwrap();
        assert!(memory.matches(0x10ffe, &[0x17, 0x17, 0x29, 0x29]));
        assert!(memory.matches(0x11000, &[0x29; PAGE_SIZE]));
        assert!(!memory.matches(0x10ffe, &[0x17, 0x17, 0x29, 0x2a]));
        assert!(!memory.matches(0x11ffe, &[0x29; 4]));
    }

    #[test]
    fn native_preparation_checks_all_permissions_before_io_or_cow_detach() {
        let calls = Rc::new(Cell::new(0));
        let reads = calls.clone();
        let first = crate::backend::FilePage::lazy(move || {
            reads.set(reads.get() + 1);
            Ok([0x17; PAGE_SIZE])
        });
        let second = crate::backend::FilePage::new([0x29; PAGE_SIZE]);
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        memory
            .map_file_pages(
                0x10000,
                &[first.clone(), second.clone()],
                READ | WRITE,
                true,
            )
            .unwrap();
        memory.protect(0x11000, PAGE_SIZE, READ).unwrap();
        assert!(memory.prepare_native_access(0x10ffe, 4, true).is_err());
        assert_eq!(calls.get(), 0);
        assert!(!first.initialized());
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(true));
        assert!(!first.dirty());
        assert!(!second.dirty());
        // A read must not detach a COPY page or mark either original page dirty.
        memory.prepare_native_access(0x10ffe, 4, false).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(true));
        assert!(!first.dirty());
        assert!(!second.dirty());
    }

    #[test]
    fn native_preparation_io_failure_preserves_all_cow_views_and_prepared_stores_do_no_io() {
        let fail = Rc::new(Cell::new(true));
        let injected = fail.clone();
        let calls = Rc::new(Cell::new(0));
        let reads = calls.clone();
        let first = crate::backend::FilePage::new([0x17; PAGE_SIZE]);
        let second = crate::backend::FilePage::lazy(move || {
            reads.set(reads.get() + 1);
            if injected.get() {
                Err("injected native prepare IO failure".into())
            } else {
                Ok([0x29; PAGE_SIZE])
            }
        });
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        memory
            .map_file_pages(
                0x10000,
                &[first.clone(), second.clone()],
                READ | WRITE,
                true,
            )
            .unwrap();
        memory
            .map_file_pages(0x20000, &[first.clone(), second.clone()], READ, false)
            .unwrap();
        assert!(memory.prepare_native_access(0x10ffe, 4, true).is_err());
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(true));
        assert_eq!(&first.snapshot().unwrap()[PAGE_SIZE - 2..], &[0x17; 2]);
        assert!(!first.dirty());
        assert!(!second.initialized());
        fail.set(false);
        memory.prepare_native_access(0x10ffe, 4, true).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(false));
        assert_eq!(memory.file_page_copy_on_write(0x11000), Some(false));
        assert!(!first.dirty());
        assert!(!second.dirty());
        fail.set(true); // A prepared store cannot call the fallible initializer.
        memory.write(0x10ffe, &[1, 2, 3, 4]).unwrap();
        assert_eq!(calls.get(), 2);
        let mut changed = [0; 4];
        let mut original = [0; 4];
        memory.read_into(0x10ffe, &mut changed).unwrap();
        memory.read_into(0x20ffe, &mut original).unwrap();
        assert_eq!(changed, [1, 2, 3, 4]);
        assert_eq!(original, [0x17, 0x17, 0x29, 0x29]);
        assert!(!first.dirty());
        assert!(!second.dirty());
    }

    #[test]
    fn file_aliases_are_lazy_cow_is_per_page_and_bulk_helpers_stay_coherent() {
        let calls = Rc::new(Cell::new(0));
        let pages: Vec<_> = (0..2)
            .map(|index| {
                let calls = calls.clone();
                crate::backend::FilePage::lazy(move || {
                    calls.set(calls.get() + 1);
                    Ok([index as u8 + 1; 4096])
                })
            })
            .collect();
        let mut memory = Memory::reserve(0, 0x50000).unwrap();
        memory
            .map_file_pages(0x10000, &pages, READ | WRITE, false)
            .unwrap();
        memory
            .map_file_pages(0x20000, &pages, READ | WRITE, true)
            .unwrap();
        memory.map_file_pages(0x30000, &pages, READ, false).unwrap();
        assert_eq!(calls.get(), 0);
        assert!(pages.iter().all(|page| !page.initialized()));
        let mut output = [0; 1];
        memory.read_into(0x30000, &mut output).unwrap();
        assert_eq!(output, [1]);
        assert_eq!(calls.get(), 1);
        memory.write(0x10000, &[7]).unwrap();
        memory.read_into(0x20000, &mut output).unwrap();
        assert_eq!(output, [7]);
        memory.write(0x20000, &[9]).unwrap();
        memory.write(0x10000, &[8]).unwrap();
        memory.read_into(0x20000, &mut output).unwrap();
        assert_eq!(output, [9]);
        assert_eq!(calls.get(), 1);
        assert!(!pages[1].initialized());
        memory.write(0x21000, &[0xab; 16]).unwrap();
        assert_eq!(calls.get(), 2);
        let mut original = [0; 16];
        memory.read_into(0x11000, &mut original).unwrap();
        assert_eq!(original, [2; 16]);
        assert!(!memory.rep_alias_hazard(0x10000, 0x20001, 32)); // private COPY page
        assert!(memory.rep_alias_hazard(0x10000, 0x30001, 32));
        assert!(!memory.rep_alias_hazard(0x10000, 0x30040, 32));
        assert!(memory.protect(0x10000, 4096, READ | EXEC).is_err());
        memory.map(0x40000, 8192, READ | WRITE).unwrap();
        memory.copy(0x10000, 0x40000, 8192).unwrap();
        let mut copied = [0; 8192];
        memory.read_into(0x40000, &mut copied).unwrap();
        assert_eq!(copied[0], 8);
        assert_eq!(copied[4096], 2);
        memory.fill(0x10000, &[0x55, 0xaa], 8192).unwrap();
        let mut shared = [0; 4];
        memory.read_into(0x31000, &mut shared).unwrap();
        assert_eq!(shared, [0x55, 0xaa, 0x55, 0xaa]);
        memory.unmap(0x10000, 8192).unwrap();
        memory.unmap(0x20000, 8192).unwrap();
        memory.read_into(0x31000, &mut shared).unwrap();
        assert_eq!(shared, [0x55, 0xaa, 0x55, 0xaa]);
    }

    #[test]
    fn failed_first_touch_is_a_memory_error_without_mutating_output() {
        let mut memory = Memory::reserve(0, 0x20000).unwrap();
        let page = crate::backend::FilePage::lazy(|| Err("disk read failure".into()));
        memory
            .map_file_pages(0x10000, &[page], READ | WRITE, false)
            .unwrap();
        let mut output = [0x55; 4];
        assert!(memory.read_into(0x10000, &mut output).is_err());
        assert_eq!(output, [0x55; 4]);
        assert!(memory.write(0x10000, &[0; 4]).is_err());
    }

    #[test]
    fn cross_page_store_prepares_all_io_and_cow_before_committing() {
        for copy in [false, true] {
            let fail = Rc::new(Cell::new(true));
            let injected = fail.clone();
            let first = crate::backend::FilePage::new([0x11; 4096]);
            let second = crate::backend::FilePage::lazy(move || {
                if injected.get() {
                    Err("transient second-page read failure".into())
                } else {
                    Ok([0x22; 4096])
                }
            });
            let mut memory = Memory::reserve(0, 0x30000).unwrap();
            memory
                .map_file_pages(
                    0x10000,
                    &[first.clone(), second.clone()],
                    READ | WRITE,
                    copy,
                )
                .unwrap();
            assert!(memory.write(0x10ffe, &[1, 2, 3, 4]).is_err());
            let mut prefix = [0; 2];
            memory.read_into(0x10ffe, &mut prefix).unwrap();
            assert_eq!(prefix, [0x11; 2]);
            assert_eq!(memory.file_page_copy_on_write(0x10000), Some(copy));
            assert_eq!(memory.file_page_copy_on_write(0x11000), Some(copy));
            assert!(!first.dirty());
            assert!(!second.dirty());
            fail.set(false);
            memory.write(0x10ffe, &[1, 2, 3, 4]).unwrap();
            let mut output = [0; 4];
            memory.read_into(0x10ffe, &mut output).unwrap();
            assert_eq!(output, [1, 2, 3, 4]);
            assert_eq!(memory.file_page_copy_on_write(0x10000), Some(false));
            assert_eq!(memory.file_page_copy_on_write(0x11000), Some(false));
            assert_eq!(
                &first.snapshot().unwrap()[4094..],
                if copy { &[0x11, 0x11] } else { &[1, 2] }
            );
        }
    }

    #[test]
    fn faulting_scalar_store_preserves_eip_and_retries_without_prefix_writes() {
        use crate::interpreter::{Interpreter, Step};
        let fail = Rc::new(Cell::new(true));
        let injected = fail.clone();
        let first = crate::backend::FilePage::new([0x55; 4096]);
        let second = crate::backend::FilePage::lazy(move || {
            if injected.get() {
                Err("transient read failure".into())
            } else {
                Ok([0x66; 4096])
            }
        });
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        memory.map(0x1000, 4096, READ | EXEC).unwrap();
        memory.write(0x1000, &[0xa3, 0xfe, 0x0f, 0x01, 0]).unwrap(); // mov [0x10ffe], eax
        memory
            .map_file_pages(0x10000, &[first, second], READ | WRITE, true)
            .unwrap();
        let mut state = crate::CpuState {
            eip: 0x1000,
            ..Default::default()
        };
        state.regs[0] = 0x04030201;
        let before = state.clone();
        let mut interpreter = Interpreter::new();
        assert_eq!(
            interpreter.step(&mut state, &mut memory),
            Step::WriteFault {
                pc: 0x1000,
                address: 0x10ffe
            }
        );
        assert_eq!(state, before);
        let mut prefix = [0; 2];
        memory.read_into(0x10ffe, &mut prefix).unwrap();
        assert_eq!(prefix, [0x55; 2]);
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(true));
        fail.set(false);
        assert_eq!(interpreter.step(&mut state, &mut memory), Step::Executed);
        assert_eq!(state.eip, 0x1005);
        let mut bytes = [0; 4];
        memory.read_into(0x10ffe, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4]);
    }

    /// Stores a value through the native path, as compiled guest code does.
    fn native_store(memory: &Memory, address: u32, bytes: &[u8]) {
        let pointer = memory.direct(address, bytes.len(), true).unwrap();
        // SAFETY: `direct` checked the range lies in one ordinary page.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len()) };
    }

    // spec: A64-MEM-3
    #[test]
    fn first_native_access_makes_a_shared_view_resident_and_coherent() {
        let page = crate::backend::FilePage::lazy(|| Ok([0; PAGE_SIZE]));
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        for at in [0x10000, 0x20000] {
            memory
                .map_file_pages(at, std::slice::from_ref(&page), READ | WRITE, false)
                .unwrap();
        }
        assert!(memory.shared_range(0x10000, 4));
        assert!(!page.initialized());

        memory.prepare_native_access(0x10000, 4, true).unwrap();
        assert!(!memory.shared_range(0x10000, PAGE_SIZE));
        assert!(memory.shared_range(0x20000, 4));
        assert_eq!(memory.file_page_copy_on_write(0x10000), Some(false));
        assert!(!page.dirty());
        // The other view reaches the bytes stored natively, and back.
        native_store(&memory, 0x10000, &[1, 2, 3, 4]);
        assert!(page.dirty());
        let mut bytes = [0; 5];
        memory.read_into(0x20000, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4, 0]);
        memory.write(0x20004, &[5]).unwrap();
        memory.read_into(0x10000, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4, 5]);
        assert!(memory.rep_alias_hazard(0x10000, 0x20002, 4));
        assert!(!memory.rep_alias_hazard(0x10000, 0x20010, 4));
        page.clear_dirty();
        assert!(!page.dirty());
        native_store(&memory, 0x10006, &[6]);
        assert!(page.dirty());

        // Unmapping the resident view hands the bytes to the other one.
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        assert_eq!(&page.snapshot().unwrap()[..7], &[1, 2, 3, 4, 5, 0, 6]);
        memory.prepare_native_access(0x20000, 4, false).unwrap();
        assert!(!memory.shared_range(0x20000, PAGE_SIZE));
        native_store(&memory, 0x20007, &[7]);
        drop(memory);
        assert_eq!(&page.snapshot().unwrap()[..8], &[1, 2, 3, 4, 5, 0, 6, 7]);
        assert!(page.dirty());
    }

    #[test]
    fn copy_on_write_views_stay_overlays_and_unchanged_resident_pages_stay_clean() {
        let page = crate::backend::FilePage::new([0x17; PAGE_SIZE]);
        let mut memory = Memory::reserve(0, 0x30000).unwrap();
        memory
            .map_file_pages(0x10000, std::slice::from_ref(&page), READ | WRITE, true)
            .unwrap();
        memory
            .map_file_pages(0x20000, std::slice::from_ref(&page), READ, false)
            .unwrap();
        memory.prepare_native_access(0x10000, 4, false).unwrap();
        assert!(memory.shared_range(0x10000, 4));
        memory.prepare_native_access(0x20000, 4, false).unwrap();
        assert!(!memory.shared_range(0x20000, 4));
        assert!(memory.direct(0x20000, 4, true).is_none());
        // A COPY store detaches a private page, which then is resident too.
        memory.prepare_native_access(0x10000, 4, true).unwrap();
        assert!(!memory.shared_range(0x10000, 4));
        native_store(&memory, 0x10000, &[1]);
        let mut byte = [0];
        memory.read_into(0x20000, &mut byte).unwrap();
        assert_eq!(byte, [0x17]);
        drop(memory);
        assert!(!page.dirty());
        assert_eq!(page.snapshot().unwrap(), [0x17; PAGE_SIZE]);
    }
}

#[cfg(all(test, unix))]
mod window_tests {
    use super::*;
    use crate::virtual_memory::GuestAccess::{Read, Write};

    // spec: A64-MEM-14
    #[test]
    fn plain_page_bits_follow_computation_ranges() {
        let base = 0x11000;
        let len = 137 * PAGE_SIZE;
        let bit = |bitmap: *const u64, page: usize, offset: usize| {
            let word = 3 * (page / 64) + offset;
            // SAFETY: callers use a live bitmap and an in-bounds page and word offset.
            unsafe { bitmap.add(word).read() & (1u64 << (page % 64)) != 0 }
        };
        let check = |memory: &Memory, bitmap: *const u64, step| {
            assert_eq!(memory.plain_pages(), bitmap);
            for page in 0..len / PAGE_SIZE {
                let start = page * PAGE_SIZE;
                let address = base + start as u32;
                let observed = bit(bitmap, page, 2);
                assert_eq!(
                    bit(bitmap, page, 0),
                    memory.computation_range(address, PAGE_SIZE, false),
                    "step {step}, page {page}, read"
                );
                assert_eq!(
                    bit(bitmap, page, 1) && !observed,
                    memory.computation_range(address, PAGE_SIZE, true),
                    "step {step}, page {page}, write"
                );
                assert_eq!(
                    observed,
                    memory.window_base().is_some()
                        && memory.writes_code(&(start..start + PAGE_SIZE)),
                    "step {step}, page {page}, observed code"
                );
                if observed {
                    // SAFETY: the code line table holds one word per page.
                    let lines = unsafe { memory.code_lines().add(page).read() };
                    for line in 0..PAGE_SIZE / 64 {
                        if lines & (1 << line) == 0 {
                            let start = start + line * 64;
                            assert!(!memory.writes_code(&(start..start + 64)));
                        }
                    }
                }
            }
        };

        let mut reserved = Memory::reserve(base, len).unwrap();
        let bitmap = reserved.plain_pages();
        reserved.map(base, len, READ | WRITE).unwrap();
        reserved.watch_code(base, 1);
        check(&reserved, bitmap, 0);

        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            let mut memory = Memory::window_at_host_size(base, len, host).unwrap();
            let bitmap = memory.plain_pages();
            let first = (base as usize).next_multiple_of(host);
            let blocks = (base as usize + len - first) / host;
            let bytes = vec![0; host];
            let mut random = 0x713e_4a95_u64;
            check(&memory, bitmap, 0);
            for step in 1..=768 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let block = first + ((random >> 8) as usize % blocks) * host;
                let offset = ((random >> 16) as usize % (host / PAGE_SIZE)) * PAGE_SIZE;
                let address = (block + offset) as u32;
                let block = block as u32;
                let perms = (random >> 24) as u8 & 7;
                if memory.mapped[(block - base) as usize / PAGE_SIZE] {
                    match random % 8 {
                        0..=2 => memory.unmap(block, host).unwrap(),
                        3..=4 => {
                            let perms = if memory.file_page_copy_on_write(address).is_some() {
                                perms & !EXEC
                            } else {
                                perms
                            };
                            memory.protect(address, PAGE_SIZE, perms).unwrap();
                        }
                        5 => memory.watch_code(address + PAGE_SIZE as u32 - 3, 7),
                        _ => {
                            let write = random & 1 != 0;
                            let permission = if write { WRITE } else { READ };
                            if memory.accessible(address, 1, permission)
                                && (!write || !memory.stores_code(address, 1))
                            {
                                memory.prepare_native_access(address, 1, write).unwrap();
                            }
                        }
                    }
                } else {
                    match random % 8 {
                        4 => {
                            memory.map_shared_audio(block, host).unwrap();
                        }
                        #[cfg(any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos",
                            target_os = "ios"
                        ))]
                        5 => memory
                            .map_shared_file(
                                block,
                                host,
                                SharedAllocation::new(host).unwrap(),
                                READ | WRITE,
                                false,
                            )
                            .unwrap(),
                        6 => {
                            let pages: Vec<_> = (0..host / PAGE_SIZE)
                                .map(|_| crate::backend::FilePage::new([0; PAGE_SIZE]))
                                .collect();
                            memory
                                .map_file_pages(block, &pages, READ | WRITE, perms & WRITE != 0)
                                .unwrap();
                        }
                        7 => memory.map_private_copy_pages(block, &bytes, perms).unwrap(),
                        _ => memory.map(block, host, perms).unwrap(),
                    }
                }
                check(&memory, bitmap, step);

                let start = address + ((random >> 32) as u32 % PAGE_SIZE as u32);
                let width = 1 + (random >> 48) as usize % (2 * PAGE_SIZE);
                for width in [1, width.min(len - (start - base) as usize)] {
                    let range = memory.range(start, width).unwrap();
                    let writable = page_spans(range.clone()).all(|(page, _)| bit(bitmap, page, 1));
                    assert_eq!(
                        memory.computation_range(start, width, true),
                        writable && !memory.writes_code(&range),
                        "step {step}, write of {width} bytes at {start:#x}"
                    );
                }
            }
        }
    }

    // spec: IOS-MEM-2
    #[test]
    fn memories_sharing_a_compact_window_take_turns_with_their_protection() {
        let window = Arc::new(crate::virtual_memory::GuestWindow::with_layout(true).unwrap());
        let host = crate::virtual_memory::host_page_size().unwrap();
        let base = window.base();
        let view = |address: usize| {
            // SAFETY: tests read pages the current tenant left readable.
            unsafe { std::slice::from_raw_parts((base + address) as *const u8, 5) }
        };
        let mut first = Memory::window_in(window.clone(), 0, 1 << 20, host).unwrap();
        first.map(0x10000, 2 * host, 0).unwrap();
        first.write(0x10000, b"first").unwrap();
        first.protect(0x10000, host, 1).unwrap();
        let mut second = Memory::window_in(window.clone(), 0, 1 << 20, host).unwrap();
        second.map(0x10000, 2 * host, 3).unwrap();
        second.write(0x10000 + host as u32, b"other").unwrap();
        second.protect(0x10000, host, 0).unwrap();
        for _ in 0..2 {
            // Each access maps its own memory back, with the window view
            // protected as that memory's guest pages are.
            assert_eq!(first.read(0x10000, 5).unwrap(), b"first");
            assert_eq!(view(0x10000), b"first");
            assert_eq!(second.read(0x10000 + host as u32, 5).unwrap(), b"other");
            assert_eq!(view(0x10000 + host), b"other");
            let reservation = second.reservation.as_ref().unwrap();
            let fault = reservation.direct_fault_view().unwrap();
            assert!(!fault.window_allows(0x10000, 1, Read));
        }
        // A memory dropped while another holds the window leaves that one's
        // views alone once the holder maps them back.
        drop(first);
        assert_eq!(second.read(0x10000 + host as u32, 5).unwrap(), b"other");
        assert_eq!(view(0x10000 + host), b"other");
        let third = Memory::window_in(window, 0, 1 << 20, host).unwrap();
        drop(third);
        assert_eq!(second.read(0x10000 + host as u32, 5).unwrap(), b"other");
        assert!(
            second
                .reservation
                .as_ref()
                .unwrap()
                .direct_fault_view()
                .is_some()
        );
    }

    // spec: A64-MEM-2, A64-MEM-4
    #[test]
    fn the_guest_window_view_follows_guest_permissions_on_4k_and_16k_hosts() {
        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            // [0x3000, 0x10000): on 16K hosts the first host page also holds
            // three slack pages below the guest base.
            let mut memory = Memory::window_at_host_size(0x3000, 0xd000, host).unwrap();
            memory.map(0x3000, 0xd000, 0).unwrap();
            memory.write(0x8000, b"window").unwrap();
            memory.protect(0x3000, 0x1000, 3).unwrap();
            memory.protect(0x4000, 0x4000, 3).unwrap();
            memory.protect(0x8000, 0x4000, 1).unwrap();
            memory.protect(0xc000, 0x4000, READ | WRITE | EXEC).unwrap();
            memory.watch_code(0xc000, 1);
            assert!(memory.direct(0xc000, 1, true).is_none());
            let alias = memory.direct(0xc004, 4, true).unwrap();
            // SAFETY: the alias is writable outside the watched byte, even
            // though the corresponding host window page is write-protected.
            unsafe { std::ptr::copy_nonoverlapping(b"data".as_ptr(), alias, 4) };
            assert_eq!(memory.read(0xc004, 4).unwrap(), b"data");
            let window = memory.window_base().unwrap();
            let reservation = memory.reservation.as_ref().unwrap();
            let start = reservation.ptr.as_ptr() as usize - window;
            let view = reservation.direct_fault_view().unwrap();
            let allows = |addr: usize, access| view.window_allows(addr - start, 0x1000, access);
            assert_eq!(
                allows(0x3000, Write),
                host == 4096,
                "{host}: a mixed host page is soft"
            );
            assert!(allows(0x4000, Write) && allows(0x7000, Write), "{host}");
            assert!(allows(0x8000, Read) && !allows(0x8000, Write), "{host}");
            assert!(
                allows(0xc000, Read) && !allows(0xc000, Write),
                "{host}: watched code"
            );
            // SAFETY: the page is readable in the window view.
            let bytes = unsafe { std::slice::from_raw_parts((window + 0x8000) as *const u8, 6) };
            assert_eq!(bytes, b"window");
            drop(view);
            memory.protect(0x4000, 0x4000, 0).unwrap();
            memory.unmap(0x8000, 0x4000).unwrap();
            let reservation = memory.reservation.as_ref().unwrap();
            let view = reservation.direct_fault_view().unwrap();
            assert!(!view.window_allows(0x4000 - start, 0x1000, Read), "{host}");
            assert!(!view.window_allows(0x8000 - start, 0x1000, Read), "{host}");
            drop(view);
            memory.map(0x8000, 0x4000, 1).unwrap();
            assert_eq!(
                memory.read(0x8000, 6).unwrap(),
                [0; 6],
                "{host}: fresh pages are zero"
            );
        }
    }

    /// Translated code reaches the host pages of shared storage that the
    /// window shows as ordinary memory holding the storage's bytes, until a
    /// protection the window cannot keep exact or the unmap ends the view.
    // spec: A64-MEM-11, A64-MEM-13, A64-TR-9
    #[test]
    fn the_guest_window_shows_whole_host_pages_of_shared_storage() {
        use crate::virtual_memory::GuestAccess::{Read, Write};
        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            let mut memory = Memory::window_at_host_size(0x10000, 0x40000, host).unwrap();
            // A guest page past two host pages: on 16K hosts its host page
            // holds unmapped pages too, so it stays with `Memory`.
            let len = 2 * host + PAGE_SIZE;
            let storage = memory.map_shared_audio(0x20000, len).unwrap();
            let page = |addr: usize| (addr - 0x10000) / PAGE_SIZE;
            let linear = |memory: &Memory, addr: usize| memory.perms[page(addr)] & LINEAR != 0;
            let tail = 0x20000 + 2 * host;
            assert!(
                linear(&memory, 0x20000) && linear(&memory, tail - PAGE_SIZE),
                "{host}"
            );
            assert_eq!(linear(&memory, tail), host == 4096, "{host}");
            assert!(!memory.computation_range(0x20000, 4, false));
            assert!(!memory.computation_range(0x20000, 4, true));
            let snapshot = memory.native_permissions();
            assert_eq!(
                snapshot[page(0x20000)] & (SHARED | READ | WRITE),
                READ | WRITE
            );
            assert_eq!(snapshot[page(tail)] & SHARED != 0, host != 4096, "{host}");

            let window = memory.window_base().unwrap();
            storage.store_bytes(8, b"device");
            // SAFETY: the window shows the storage read-write there.
            let shown = unsafe { std::slice::from_raw_parts((window + 0x20008) as *const u8, 6) };
            assert_eq!(shown, b"device");
            unsafe {
                std::ptr::copy_nonoverlapping(b"guest".as_ptr(), (window + 0x20100) as *mut u8, 5)
            };
            let mut bytes = [0; 6];
            memory.read_into(0x20100, &mut bytes[..5]).unwrap();
            assert_eq!(&bytes[..5], b"guest");
            memory.write(0x20200, b"host").unwrap();
            let shown = unsafe { std::slice::from_raw_parts((window + 0x20200) as *const u8, 4) };
            assert_eq!(shown, b"host");

            // Read-only for one guest page: exact on 4K hosts, mixed on 16K.
            memory.protect(0x20000, PAGE_SIZE, READ).unwrap();
            assert_eq!(linear(&memory, 0x20000), host == 4096, "{host}");
            assert_eq!(linear(&memory, 0x20000 + host), host == 4096, "{host}");
            let reservation = memory.reservation.as_ref().unwrap();
            let start = reservation.ptr.as_ptr() as usize - window;
            let view = reservation.direct_fault_view().unwrap();
            let allows = |addr: usize, access| view.window_allows(addr - start, PAGE_SIZE, access);
            assert_eq!(allows(0x20000, Read), host == 4096, "{host}");
            assert!(!allows(0x20000, Write), "{host}");
            assert_eq!(allows(0x20000 + host, Write), host == 4096, "{host}");
            drop(view);
            memory.read_into(0x20008, &mut bytes).unwrap();
            assert_eq!(&bytes, b"device");

            memory.unmap(0x20000, len).unwrap();
            assert!(!linear(&memory, 0x20000 + host), "{host}");
            let reservation = memory.reservation.as_ref().unwrap();
            let view = reservation.direct_fault_view().unwrap();
            assert!(
                !view.window_allows(0x20000 + host - start, PAGE_SIZE, Read),
                "{host}"
            );
            drop(view);
            assert_eq!(storage.load_u8(0x100), b'g');
            memory.map(0x20000, len, READ).unwrap();
            assert_eq!(memory.read(0x20100, 5).unwrap(), [0; 5], "{host}");
        }
    }

    // spec: A64-OPT-10
    #[test]
    fn window_spans_revoke_at_the_edges_and_inside_a_run() {
        let start = 0x40000;
        let pages = 512;
        let mut memory = Memory::window(start, pages * PAGE_SIZE).unwrap();
        memory.map(start, pages * PAGE_SIZE, READ | WRITE).unwrap();
        let tables = memory.window_spans();
        let denied = |level: usize, index: usize, write: bool| {
            let word = WINDOW_SPAN_WORDS[..level].iter().sum::<usize>() + index / 64;
            // SAFETY: the boxed table stays at this address for the lifetime of Memory.
            unsafe { tables[usize::from(write)].add(word).read() & (1 << (index % 64)) != 0 }
        };
        let first = start as usize / PAGE_SIZE;
        for offset in [0, 63, 64, 233, pages - 1] {
            let page = first + offset;
            let address = (page * PAGE_SIZE) as u32;
            assert!(!denied(0, page, true));
            assert!(!denied(1, page / 64, true));
            memory.protect(address, PAGE_SIZE, READ).unwrap();
            assert!(denied(0, page, true));
            assert!(denied(1, page / 64, true));
            let host = crate::virtual_memory::host_page_size().unwrap() / PAGE_SIZE;
            if host > 1 {
                assert!(denied(0, page ^ 1, true));
            }
            memory.protect(address, PAGE_SIZE, READ | WRITE).unwrap();
            assert!(!denied(1, page / 64, true));
            assert!(!denied(0, page, true));
        }
        let page = first + 127;
        memory.watch_code((page * PAGE_SIZE) as u32, 1);
        assert!(denied(0, page, false));
        assert!(denied(0, page, true));
        assert!(denied(1, page / 64, false));
        assert!(!denied(1, page / 64 + 1, false));
        assert_eq!(memory.window_spans(), tables);
    }

    /// Native code takes a page directly only where its host page lets it:
    /// on 16K hosts a mixed or code-watched host page sends the accesses its
    /// window refuses through `Memory` instead of faulting on each one.
    // spec: A64-MEM-3, A64-MEM-8, A64-TR-9
    #[test]
    fn native_permissions_follow_the_window_host_page() {
        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            let mut memory = Memory::window_at_host_size(0x10000, 0x8000, host).unwrap();
            memory.map(0x10000, 0x8000, READ | WRITE).unwrap();
            // [0x10000, 0x14000): one guest page is read-only, one is inaccessible.
            memory.protect(0x10000, PAGE_SIZE, READ).unwrap();
            memory.protect(0x13000, PAGE_SIZE, 0).unwrap();
            // [0x14000, 0x18000): code is observed on one page.
            memory.watch_code(0x14000, 1);
            let classes = memory.native_permissions();
            assert_eq!(
                classes[4] & 7,
                READ | WRITE | EXEC,
                "{host}: watched data page"
            );
            let mixed = host == 16384;
            assert!(memory.computation_range(0x11000, 4, false));
            assert!(memory.computation_range(0x11000, 4, true));
            assert!(!memory.computation_range(0x13000, 4, false));
            assert!(memory.computation_range(0x14000, 4, false));
            assert!(!memory.computation_range(0x14000, 4, true));
            assert!(memory.computation_range(0x14004, 4, true));
            assert_eq!(
                classes[1] & 7,
                READ | WRITE | if mixed { EXEC } else { 0 },
                "{host}"
            );
            assert_eq!(
                classes[1] & SHARED != 0,
                mixed,
                "{host}: unreadable host page"
            );
            assert_eq!(
                classes[5] & 7,
                READ | WRITE | if mixed { EXEC } else { 0 },
                "{host}"
            );
            assert_eq!(classes[5] & SHARED, 0, "{host}");
            // Restoring the neighbour refreshes every guest page of its host page.
            memory.protect(0x13000, PAGE_SIZE, READ | WRITE).unwrap();
            assert!(memory.computation_range(0x11000, 4, false));
            let classes = memory.native_permissions();
            assert_eq!(classes[1] & SHARED, 0, "{host}");
            assert_eq!(
                classes[2] & 7,
                READ | WRITE | if mixed { EXEC } else { 0 },
                "{host}"
            );
        }
    }

    /// The native permission snapshot lets translated code read owned
    /// private copies directly, so the window must too; stores still trap
    /// until the copy is privatized.
    #[test]
    fn the_window_reads_owned_private_copies_and_traps_their_stores() {
        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            // One host page of copies, so only their own state sets its protection.
            let mut memory = Memory::window_at_host_size(0x10000, 0x4000, host).unwrap();
            memory
                .map_private_copy_pages(0x10000, &vec![0x37; host], READ | WRITE)
                .unwrap();
            let window = memory.window_base().unwrap();
            let reservation = memory.reservation.as_ref().unwrap();
            let start = reservation.ptr.as_ptr() as usize - window;
            let allows = |memory: &Memory, addr: usize, access| {
                let reservation = memory.reservation.as_ref().unwrap();
                let view = reservation.direct_fault_view().unwrap();
                view.window_allows(addr - start, PAGE_SIZE, access)
            };
            assert!(
                allows(&memory, 0x10000, Read) && !allows(&memory, 0x10000, Write),
                "{host}"
            );
            memory.privatize_copy_pages(0x10000, PAGE_SIZE).unwrap();
            // A host page with a copy left still traps every store.
            assert_eq!(allows(&memory, 0x10000, Write), host == 4096, "{host}");
            // A 4 KiB host page holds no neighbouring copy.
            if host > PAGE_SIZE {
                assert!(
                    allows(&memory, 0x11000, Read) && !allows(&memory, 0x11000, Write),
                    "{host}"
                );
            }
            memory.privatize_copy_pages(0x10000, host).unwrap();
            assert!(allows(&memory, 0x10000, Write), "{host}");
        }
    }

    // spec: A64-CTL-6, A64-CTL-10, A64-VER-2
    #[cfg(unix)]
    #[test]
    fn readonly_switch_table_watches_survive_writable_protection_on_both_host_sizes() {
        let native = crate::virtual_memory::host_page_size().unwrap();
        for host in [4096, 16384].into_iter().filter(|host| host % native == 0) {
            let mut memory = Memory::window_at_host_size(0x10000, 0x10000, host).unwrap();
            memory.map(0x10000, 0x10000, READ | WRITE).unwrap();
            let table = 0x13ff0;
            memory.write(table, &[0; 4096]).unwrap();
            memory.protect(0x10000, 0x10000, READ).unwrap();
            memory.watch_code(table, 4096);
            memory.dirty_pages.clear();
            memory.protect(0x13000, 8192, READ | WRITE).unwrap();
            assert!(memory.dirty_pages.contains_key(&0x13000));
            assert!(memory.dirty_pages.contains_key(&0x14000));
            memory.dirty_pages.clear();
            memory.write(table, &[1; 4]).unwrap();
            memory.write(table + 4092, &[2; 4]).unwrap();
            assert!(memory.dirty_pages.contains_key(&0x13000));
            assert!(memory.dirty_pages.contains_key(&0x14000));
            memory.dirty_pages.clear();
            memory.write(0x13000, &[3; 4]).unwrap();
            assert!(
                memory.dirty_pages.is_empty(),
                "unwatched data stays ordinary"
            );
            memory.protect(0x18000, 8192, READ | WRITE).unwrap();
            memory.unmap(0x18000, 8192).unwrap();
            assert!(
                memory.dirty_pages.is_empty(),
                "remapping unwatched pages invalidates nothing"
            );
        }
    }

    // spec: A64-CTL-10
    #[test]
    fn dirty_lines_never_overflow_past_dirty_ranges_limit() {
        let mut memory = Memory::new(0x10000, 0x4000).unwrap();
        memory.protect(0x10000, 0x4000, READ | WRITE).unwrap();
        memory.watch_code(0x10000, 64);
        memory.dirty_pages.clear();
        memory.dirty_lines.clear();
        memory.dirty_ranges = Some(Vec::new());
        for i in 0..(DIRTY_RANGES + 32) {
            memory.write(0x10000 + (i % 64) as u32, &[i as u8]).unwrap();
        }
        assert!(memory.dirty_ranges.is_none());
        assert_eq!(memory.dirty_lines.get(&0x10000), Some(&1u64));
    }
}
