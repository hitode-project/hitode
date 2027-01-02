//! Sparse AMD64 guest pages with an optional bounded native aperture.
//! The guest page table owns permissions even on hosts with larger pages.
use crate::shared_memory::SharedAllocation;
#[cfg(unix)]
use crate::virtual_memory::WINDOW_GUARD;
use adv_sync::shared::SharedReadView;
use rustc_hash::FxHashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::{
    collections::BTreeMap,
    iter::from_fn,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

#[path = "mono.rs"]
mod mono;
#[path = "witness.rs"]
mod witness;

pub const PAGE_SIZE: usize = 4096;
const UNLOCK_RING_LEN: usize = 16;
const PAGE_MASK: u64 = PAGE_SIZE as u64 - 1;
const LOW_END: u64 = (1 << 47) - 1;
const HIGH_START: u64 = !LOW_END;
const FETCH_LEN: usize = 15;
static NEXT_SPACE_ID: AtomicU64 = AtomicU64::new(1);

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
    HostMapping,
    AlreadyMapped(u64),
    Unmapped(u64),
    PermissionDenied { address: u64, access: Access },
}

const CHUNK: usize = 1 << 20;
const PAGES: usize = CHUNK / PAGE_SIZE;
const CHUNK_MASK: u64 = CHUNK as u64 - 1;

#[cfg(unix)]
use crate::{
    GuestVa,
    virtual_memory::{GuestPageProtection, Reservation},
};
#[cfg(unix)]
use std::ptr::NonNull;

#[cfg(unix)]
impl Permissions {
    fn native(self, watched: bool) -> GuestPageProtection {
        let bits = u8::from(self.read) | u8::from(self.write) << 1 | u8::from(self.execute) << 2;
        GuestPageProtection::new(bits, watched).unwrap()
    }

    /// Matches [`NativeProtection::for_guest`]: reads require `READ`; direct
    /// writes require `READ | WRITE` on an unwatched page.
    fn native_readable(self) -> bool {
        self.read
    }

    fn native_writable(self, watched: bool) -> bool {
        self.read && self.write && !watched
    }
}

#[cfg(unix)]
struct NativeChunk {
    view: Reservation,
    mapped: usize,
    /// Committed 4 KiB pages in this chunk whose native protection permits reads.
    readable: usize,
    /// Committed 4 KiB pages in this chunk whose native protection permits writes.
    writable: usize,
}

#[cfg(unix)]
impl NativeChunk {
    /// True when every 4 KiB page in the chunk is committed with native access,
    /// so every host granule in the chunk allows `access` without scanning.
    fn allows_all(&self, access: crate::GuestAccess, chunk_pages: usize) -> bool {
        match access {
            crate::GuestAccess::Read => self.readable == chunk_pages,
            crate::GuestAccess::Write => self.writable == chunk_pages,
            crate::GuestAccess::Execute => false,
        }
    }
}

/// The exact grants checked by `direct_lease` remain usable in this view
/// until a mapping, host protection or code watch changes. No host pointer
/// survives the lease.
#[cfg(unix)]
#[derive(Clone, Copy)]
pub struct DirectLease {
    space: u64,
    generation: u64,
}

/// `[guest, guest + width)` translates to the direct view by subtraction.
/// The inaccessible guard after the view is never part of a chunk.
/// Each committed chunk owns a separate checked RW alias.
#[cfg(unix)]
pub struct NativeAperture {
    guest: GuestVa,
    width: usize,
    host: NonNull<u8>,
    host_page: usize,
    chunks: BTreeMap<usize, NativeChunk>,
    generation: u64,
    #[cfg(test)]
    commits: usize,
}

#[cfg(unix)]
impl NativeAperture {
    fn reserve(guest: GuestVa, width: usize) -> Result<Self, MemoryError> {
        let host_page =
            crate::virtual_memory::host_page_size().map_err(|_| MemoryError::HostMapping)?;
        if !width.is_power_of_two()
            || width < host_page
            || !guest.0.is_multiple_of(host_page as u64)
        {
            return Err(MemoryError::InvalidPageRange);
        }
        last_address(guest.0, width as u64)?;
        let len = width
            .checked_add(WINDOW_GUARD)
            .filter(|size| *size <= isize::MAX as usize)
            .ok_or(MemoryError::AddressOverflow)?;
        // SAFETY: a fresh, inaccessible reservation. Only chunk ranges are replaced.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(MemoryError::HostMapping);
        }
        let Some(host) = NonNull::new(ptr.cast()) else {
            // SAFETY: return the unusable address-zero reservation.
            unsafe { libc::munmap(ptr, len) };
            return Err(MemoryError::HostMapping);
        };
        Ok(Self {
            guest,
            width,
            host,
            host_page,
            chunks: BTreeMap::new(),
            generation: 0,
            #[cfg(test)]
            commits: 0,
        })
    }

    pub fn guest_base(&self) -> GuestVa {
        self.guest
    }
    pub fn width(&self) -> usize {
        self.width
    }
    /// Byte offsets available for bounded overrun into the inaccessible guard.
    pub fn guard_offsets(&self) -> Range<usize> {
        self.width..self.width + WINDOW_GUARD
    }

    fn host_base(&self) -> usize {
        self.host.as_ptr() as usize
    }

    /// Validate the entire operand before narrowing to a host offset.
    pub fn offset(&self, address: GuestVa, len: usize) -> Option<usize> {
        let offset = usize::try_from(address.0.checked_sub(self.guest.0)?).ok()?;
        (offset < self.width && len <= self.width - offset).then_some(offset)
    }

    fn chunk_pages(&self) -> usize {
        CHUNK.min(self.width) / PAGE_SIZE
    }

    fn commit(
        &mut self,
        offset: usize,
        len: usize,
        permissions: Permissions,
    ) -> Result<NonNull<u8>, MemoryError> {
        // Even a neighboring page can change access to a host granule.
        // Revoke before the first fallible change to the view.
        self.generation += 1;
        let start = offset & !(CHUNK - 1);
        if let std::collections::btree_map::Entry::Vacant(entry) = self.chunks.entry(start) {
            let len = CHUNK.min(self.width);
            // SAFETY: width and CHUNK are powers of two. The aligned
            // chunk fits in the reserved view and excludes its guard.
            let view = unsafe { Reservation::new_direct_chunk(len, self.host.add(start)) }
                .map_err(|_| MemoryError::HostMapping)?;
            entry.insert(NativeChunk {
                view,
                mapped: 0,
                readable: 0,
                writable: 0,
            });
        }
        let chunk_pages = self.chunk_pages();
        let chunk = self.chunks.get_mut(&start).unwrap();
        chunk
            .view
            .commit_direct(offset - start, len, permissions.native(false))
            .map_err(|_| MemoryError::HostMapping)?;
        #[cfg(test)]
        {
            self.commits += 1;
        }
        let count = len / PAGE_SIZE;
        chunk.mapped += count;
        if permissions.native_readable() {
            chunk.readable += count;
        }
        if permissions.native_writable(false) {
            chunk.writable += count;
        }
        debug_assert!(
            chunk.writable <= chunk.readable
                && chunk.readable <= chunk.mapped
                && chunk.mapped <= chunk_pages
        );
        // SAFETY: the whole run is now live in the checked alias.
        Ok(unsafe { chunk.view.alias().unwrap().add(offset - start) })
    }

    fn decommit(
        &mut self,
        base: u64,
        pages: usize,
        readable: usize,
        writable: usize,
    ) -> Result<(), MemoryError> {
        self.generation += 1;
        let bytes = pages * PAGE_SIZE;
        if let Some(offset) = self.offset(GuestVa(base), bytes) {
            let key = offset & !(CHUNK - 1);
            let chunk = self.chunks.get_mut(&key).unwrap();
            if chunk.mapped == pages {
                debug_assert_eq!(chunk.readable, readable);
                debug_assert_eq!(chunk.writable, writable);
                // Dropping a placed chunk restores the PROT_NONE reservation.
                self.chunks.remove(&key);
            } else {
                chunk
                    .view
                    .decommit_direct(offset % CHUNK, bytes)
                    .map_err(|_| MemoryError::HostMapping)?;
                chunk.mapped -= pages;
                chunk.readable -= readable;
                chunk.writable -= writable;
                debug_assert!(chunk.writable <= chunk.readable && chunk.readable <= chunk.mapped);
            }
        }
        Ok(())
    }

    fn protect(
        &mut self,
        base: u64,
        old_permissions: Permissions,
        old_watched: bool,
        permissions: Permissions,
        watched: bool,
    ) -> Result<(), MemoryError> {
        self.generation += 1;
        if let Some(offset) = self.offset(GuestVa(base), PAGE_SIZE) {
            let chunk_pages = self.chunk_pages();
            let chunk = self.chunks.get_mut(&(offset & !(CHUNK - 1))).unwrap();
            chunk
                .view
                .protect_direct(offset % CHUNK, PAGE_SIZE, permissions.native(watched))
                .map_err(|_| MemoryError::HostMapping)?;
            chunk.readable = chunk.readable + usize::from(permissions.native_readable())
                - usize::from(old_permissions.native_readable());
            chunk.writable = chunk.writable + usize::from(permissions.native_writable(watched))
                - usize::from(old_permissions.native_writable(old_watched));
            debug_assert!(
                chunk.writable <= chunk.readable
                    && chunk.readable <= chunk.mapped
                    && chunk.mapped <= chunk_pages
            );
        }
        Ok(())
    }

    /// Guest permissions were checked separately. Check the intersection
    /// of permissions across each host granule touched by the grant.
    fn host_allows(&self, range: &Range<u64>, access: Access) -> bool {
        let access = match access {
            Access::Read => crate::GuestAccess::Read,
            Access::Write => crate::GuestAccess::Write,
            Access::Execute => return false,
        };
        let start = range.start.saturating_sub(self.guest.0);
        let end = range
            .end
            .saturating_sub(self.guest.0)
            .min(self.width as u64);
        let chunk_pages = self.chunk_pages();
        let mut at = start & !(self.host_page as u64 - 1);
        while at < end {
            let key = at as usize & !(CHUNK - 1);
            // Private pages need no chunk: a detached copy-on-write page or a
            // page beside the view has none.
            let Some(chunk) = self.chunks.get(&key) else {
                return false;
            };
            let stop = end.min((key + CHUNK) as u64);
            if chunk.allows_all(access, chunk_pages) {
                at = stop;
                continue;
            }
            let view = chunk.view.direct_fault_view().unwrap();
            while at < stop {
                if !view.host_allows(at as usize - key, access) {
                    return false;
                }
                at += self.host_page as u64;
            }
        }
        true
    }

    pub fn classify(
        &self,
        host_address: usize,
        access: crate::GuestAccess,
    ) -> crate::FaultClassification {
        use crate::FaultClassification;
        let offset = host_address.wrapping_sub(self.host_base());
        if offset >= self.width {
            return FaultClassification::OutsideGuest;
        }
        let Some(chunk) = self.chunks.get(&(offset & !(CHUNK - 1))) else {
            return FaultClassification::AccessViolation;
        };
        chunk
            .view
            .direct_fault_view()
            .unwrap()
            .classify(host_address, access)
    }
}

#[cfg(unix)]
impl Drop for NativeAperture {
    fn drop(&mut self) {
        self.chunks.clear();
        // SAFETY: all placed views have returned their ranges.
        unsafe {
            libc::munmap(self.host.as_ptr().cast(), self.guard_offsets().end);
        }
    }
}

struct DeviceMapping {
    pointer: std::ptr::NonNull<u8>,
    _owner: Box<dyn Send + Sync>,
}

enum Bytes {
    Private(Box<[u8; PAGE_SIZE]>),
    Shared(Arc<SharedAllocation>, usize),
    Device(Rc<DeviceMapping>, usize),
    /// Reads follow the shared storage until the first guest write gives
    /// the page private contents. Never enters the write TLB.
    Copy(Arc<SharedAllocation>, usize),
    #[cfg(unix)]
    Alias(NonNull<u8>),
}

impl Bytes {
    fn read(&self, offset: usize, out: &mut [u8]) {
        let bytes = match self {
            Self::Device(mapping, base) => {
                // SAFETY: map_device retains the page and requires word alignment.
                return unsafe {
                    crate::shared_memory::atomic_copy(
                        mapping.pointer.as_ptr().add(base + offset),
                        out,
                    )
                };
            }
            Self::Shared(storage, base) | Self::Copy(storage, base) => {
                return storage.copy_into(base + offset, out);
            }
            Self::Private(page) => page.as_ref(),
            #[cfg(unix)]
            // SAFETY: a committed private page owns this alias until unmap.
            Self::Alias(ptr) => unsafe { ptr.cast().as_ref() },
        };
        out.copy_from_slice(&bytes[offset..offset + out.len()]);
    }

    /// The caller revokes the cached read pointer of a copy-on-write page.
    fn write(&mut self, offset: usize, data: &[u8]) {
        if let Self::Copy(..) = self {
            self.detach();
        }
        let bytes = match self {
            Self::Device(mapping, base) => {
                // SAFETY: the retained page is writable for the entire mapping.
                return unsafe {
                    crate::shared_memory::atomic_store(
                        mapping.pointer.as_ptr().add(*base + offset),
                        data,
                    )
                };
            }
            Self::Shared(storage, base) => return storage.store_bytes(*base + offset, data),
            Self::Copy(..) => unreachable!(),
            Self::Private(page) => page.as_mut(),
            #[cfg(unix)]
            // SAFETY: only the exclusive guest owner accesses this private page.
            Self::Alias(ptr) => unsafe { ptr.cast().as_mut() },
        };
        bytes[offset..offset + data.len()].copy_from_slice(data);
    }

    /// Replace a shared page by a private copy of its current contents.
    fn detach(&mut self) {
        if let Self::Shared(storage, base) | Self::Copy(storage, base) = self {
            let mut page = Box::new([0; PAGE_SIZE]);
            storage.copy_into(*base, page.as_mut_slice());
            *self = Self::Private(page);
        }
    }

    #[cfg(unix)]
    fn direct(&self) -> bool {
        matches!(self, Self::Alias(_))
    }

    /// Whether an owner other than this address space can change the bytes.
    fn external(&self) -> bool {
        matches!(self, Self::Shared(..) | Self::Copy(..) | Self::Device(..))
    }
}

/// Guest pages of one file-backed mapping. An executable alias of the same
/// file pages must see the code writes made through the others.
struct FileRun {
    address: u64,
    len: u64,
    storage: Arc<SharedAllocation>,
}

struct Page {
    permissions: Permissions,
    bytes: Bytes,
    version: u64,
    code_lines: u64,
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

/// The byte range of each line in a mask.
fn lines(mut mask: u64) -> impl Iterator<Item = Range<usize>> {
    from_fn(move || {
        let line = mask.trailing_zeros() as usize;
        mask &= mask.wrapping_sub(1);
        (line < 64).then(|| line * 64..(line + 1) * 64)
    })
}

/// The full 52-bit VPN leaves an impossible tag for an empty slot.
/// The second word is the backing pointer minus its guest address.
pub const TLB_BITS: u32 = 10;
/// High tag bit set on `NativeTlb::write` entries backed by externally shared
/// storage (`Bytes::Shared` or `Bytes::Device`). Valid 52-bit VPNs have bits
/// 52..=63 zero; `INVALID` has all bits set.
pub const TLB_EXTERNAL_TAG: u64 = 1 << 62;
const TLB_LEN: usize = 1 << TLB_BITS;
const INVALID: [u64; 2] = [u64::MAX, 0];

#[repr(C)]
pub struct NativeTlb {
    pub read: [[[u64; 2]; 2]; TLB_LEN],
    pub write: [[[u64; 2]; 2]; TLB_LEN],
}

impl NativeTlb {
    // Most recently filled way first. Native hits never write the table,
    // so parallel leases can share the same frozen sets.
    fn fill(set: &mut [[u64; 2]; 2], slot: [u64; 2]) {
        if (set[0][0] & !TLB_EXTERNAL_TAG) == (slot[0] & !TLB_EXTERNAL_TAG) {
            set[0] = slot;
        } else {
            set[1] = set[0];
            set[0] = slot;
        }
    }

    fn invalidate(&mut self, vpn: u64) {
        let key = vpn & !TLB_EXTERNAL_TAG;
        let n = key as usize & (TLB_LEN - 1);
        for set in [&mut self.read[n], &mut self.write[n]] {
            if (set[0][0] & !TLB_EXTERNAL_TAG) == key {
                set[0] = set[1];
                set[1] = INVALID;
            } else if (set[1][0] & !TLB_EXTERNAL_TAG) == key {
                set[1] = INVALID;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Zero,
    Shared(&'a Arc<SharedAllocation>),
    Copy(&'a Arc<SharedAllocation>),
    Device(&'a Rc<DeviceMapping>),
}

/// A sparse two-level page table. A 1 MiB leaf is allocated only when
/// mapped, independently of address width and of the native aperture.
pub struct GuestAddressSpace {
    id: u64,
    leaves: BTreeMap<u64, Box<[Option<Page>; PAGES]>>,
    #[cfg(unix)]
    aperture: Option<NativeAperture>,
    max_pages: usize,
    mapped: usize,
    external_mapped: usize,
    write_only_pages: usize,
    mapping_generation: u64,
    mapping_unlock_generation: u64,
    unlock_ring: [(u64, u64); UNLOCK_RING_LEN],
    code_generation: u64,
    version: u64,
    dirty_code_pages: FxHashSet<u64>,
    last_code_page: Option<u64>,
    call_sites: BTreeMap<u64, [u8; 5]>,
    probes: FxHashSet<u64>,
    mono_bcl: bool,
    mono_verified: Option<(u64, u64)>,
    tlb: Box<NativeTlb>,
    files: Vec<FileRun>,
    /// What the watched lines of pages with other writers held when code was
    /// last read from them. Those writers change no version here.
    shared_code: BTreeMap<u64, Box<[u8; PAGE_SIZE]>>,
    witness: Option<Box<witness::Witness>>,
    #[cfg(feature = "testing")]
    pub lease_page_checks: usize,
}

/// A reservation costs address space in each guest process. Try up to
/// 128 GiB on mobile and 1 TiB elsewhere. The kernel decides which
/// contiguous anonymous view fits, including on extended-address iOS.
#[cfg(unix)]
const APERTURE_BITS: std::ops::RangeInclusive<u32> =
    28..=if cfg!(any(target_os = "ios", target_os = "android")) {
        37
    } else {
        40
    };

fn slot(address: u64) -> usize {
    (address & CHUNK_MASK) as usize / PAGE_SIZE
}

impl GuestAddressSpace {
    /// Fixed ring buffer size for tracking recent mapping/protection unlock ranges.
    pub const UNLOCK_RING_LEN: usize = UNLOCK_RING_LEN;

    pub fn new(max_pages: usize) -> Self {
        Self {
            id: NEXT_SPACE_ID.fetch_add(1, Ordering::Relaxed),
            leaves: BTreeMap::new(),
            #[cfg(unix)]
            aperture: None,
            max_pages,
            mapped: 0,
            external_mapped: 0,
            write_only_pages: 0,
            mapping_generation: 0,
            mapping_unlock_generation: 0,
            unlock_ring: [(0, 0); UNLOCK_RING_LEN],
            code_generation: 0,
            version: 0,
            dirty_code_pages: FxHashSet::default(),
            last_code_page: None,
            call_sites: BTreeMap::new(),
            probes: FxHashSet::default(),
            mono_bcl: false,
            mono_verified: None,
            files: Vec::new(),
            shared_code: BTreeMap::new(),
            witness: None,
            #[cfg(feature = "testing")]
            lease_page_checks: 0,
            tlb: Box::new(NativeTlb {
                read: [[INVALID; 2]; TLB_LEN],
                write: [[INVALID; 2]; TLB_LEN],
            }),
        }
    }

    #[cfg(unix)]
    pub fn with_aperture(
        max_pages: usize,
        guest: GuestVa,
        width: usize,
    ) -> Result<Self, MemoryError> {
        Ok(Self {
            aperture: Some(NativeAperture::reserve(guest, width)?),
            ..Self::new(max_pages)
        })
    }

    /// Prefer a zero-based direct view large enough for Win64 images.
    /// Only committed pages count toward the backing budget.
    #[cfg(unix)]
    pub fn with_adaptive_aperture(max_pages: usize) -> Result<Self, MemoryError> {
        APERTURE_BITS
            .rev()
            .filter_map(|bits| 1usize.checked_shl(bits))
            .find_map(|width| Self::with_aperture(max_pages, GuestVa(0), width).ok())
            .ok_or(MemoryError::HostMapping)
    }

    #[cfg(unix)]
    pub fn aperture(&self) -> Option<&NativeAperture> {
        self.aperture.as_ref()
    }

    /// Permission-specific single-page accesses only. Each mapped page
    /// retains its backing until both tables have revoked the pointer.
    pub fn native_tlb(&self) -> *const NativeTlb {
        &*self.tlb
    }

    pub fn fill_tlb(&mut self, address: u64) {
        let vpn = address >> 12;
        let n = vpn as usize & (TLB_LEN - 1);
        let page = self.page_mut(address);
        let ptr = match &mut page.bytes {
            Bytes::Private(data) => data.as_mut_ptr(),
            Bytes::Device(mapping, base) => mapping.pointer.as_ptr().wrapping_add(*base),
            Bytes::Shared(storage, offset) | Bytes::Copy(storage, offset) => {
                storage.native_ptr().wrapping_add(*offset)
            }
            #[cfg(unix)]
            Bytes::Alias(ptr) => ptr.as_ptr(),
        };
        let base = (ptr as u64).wrapping_sub(address & !PAGE_MASK);
        let read = page.permissions.read;
        let write = page.permissions.write
            && page.code_lines == 0
            && !matches!(page.bytes, Bytes::Copy(..));
        let external = page.bytes.external();
        if read {
            NativeTlb::fill(&mut self.tlb.read[n], [vpn, base]);
        }
        if write {
            let tag = if external {
                vpn | TLB_EXTERNAL_TAG
            } else {
                vpn
            };
            NativeTlb::fill(&mut self.tlb.write[n], [tag, base]);
        }
    }

    /// Lend the direct view and frozen sparse TLB to a private native loop.
    /// A lease has no fault recovery, so every host granule must be open.
    ///
    /// # Safety
    /// All accesses must stay within the supplied grants. Workers must use
    /// single-page operands and disjoint writes, and finish before `run`
    /// returns (including on unwind). Neither pointer may escape the lease.
    #[cfg(unix)]
    pub unsafe fn with_native_lease<T>(
        &mut self,
        grants: &[(Range<u64>, Access)],
        run: impl FnOnce(usize, *const NativeTlb) -> T,
    ) -> Option<T> {
        self.lose_state();
        let mut slots = None;
        self.check_grants(grants, |vpn, bytes| match bytes {
            Bytes::Shared(..) | Bytes::Copy(..) | Bytes::Device(..) => None,
            Bytes::Alias(_) => Some(()),
            Bytes::Private(_) => {
                let sets = slots.get_or_insert([[u64::MAX; 2]; TLB_LEN]);
                let set = &mut sets[vpn as usize & (TLB_LEN - 1)];
                if !set.contains(&vpn) {
                    *set.iter_mut().find(|v| **v == u64::MAX)? = vpn;
                }
                Some(())
            }
        })?;
        let mut base = 0;
        if let Some(window) = &self.aperture {
            if !grants
                .iter()
                .all(|(span, access)| window.host_allows(span, *access))
            {
                return None;
            }
            base = window.host_base();
        }
        // A refused lease must leave the serial path's hot TLB entries intact.
        if let Some(slots) = slots {
            for vpn in slots.into_iter().flatten().filter(|&vpn| vpn != u64::MAX) {
                self.fill_tlb(vpn << 12);
            }
        }
        Some(run(base, self.native_tlb()))
    }

    /// Lend the direct view alone to a private native loop, which reaches
    /// every granted byte by adding `run`'s argument to its guest address.
    /// This refuses a grant that leaves the aperture or names a page without
    /// private storage in it. Like [`Self::with_native_lease`], it has no
    /// fault recovery.
    ///
    /// # Safety
    /// All accesses must stay within the supplied grants and finish before
    /// `run` returns (including on unwind). No pointer may escape the lease.
    #[cfg(unix)]
    pub unsafe fn with_direct_lease<T>(
        &mut self,
        grants: &[(Range<u64>, Access)],
        run: impl FnOnce(usize) -> T,
    ) -> Option<T> {
        let lease = self.direct_lease(grants)?;
        Some(run(self.direct_base(lease)?))
    }

    /// Validate the backing and permissions of all grants at once. The caller
    /// keeps the association between the proof and the ranges it checked.
    #[cfg(unix)]
    pub fn direct_lease(&mut self, grants: &[(Range<u64>, Access)]) -> Option<DirectLease> {
        // Under `testing`, walk the 4 KiB page table too so tests that measure
        // `lease_page_checks` observe the exact per-page check count.
        #[cfg(feature = "testing")]
        self.check_grants(grants, |_, bytes| bytes.direct().then_some(()))?;
        self.direct_lease_window(grants)
    }

    /// Validate direct-aperture grants solely through the native aperture's
    /// host-granule protection state. Every host granule that allows `access`
    /// is the intersection of committed `Bytes::Alias` 4 KiB subpages, which is
    /// strictly stronger than checking each 4 KiB page for `Bytes::Alias`,
    /// guest permission, and `!code_lines`.
    #[cfg(unix)]
    fn direct_lease_window(&self, grants: &[(Range<u64>, Access)]) -> Option<DirectLease> {
        let window = self.aperture.as_ref()?;
        for (span, access) in grants {
            let len = usize::try_from(span.end.checked_sub(span.start)?).ok()?;
            if len == 0 || *access == Access::Execute {
                return None;
            }
            window.offset(GuestVa(span.start), len)?;
            if !window.host_allows(span, *access) {
                return None;
            }
        }
        Some(DirectLease {
            space: self.id,
            generation: window.generation,
        })
    }

    /// Renew only the original grants. The base is usable for those accesses
    /// until the next change to the view, under exclusive ownership.
    #[cfg(unix)]
    pub fn direct_base(&self, lease: DirectLease) -> Option<usize> {
        self.lose_state();
        let window = self.aperture.as_ref()?;
        (lease.space == self.id && lease.generation == window.generation)
            .then(|| window.host_base().wrapping_sub(window.guest.0 as usize))
    }

    /// Whether every page of the grants has the permission, no watched code
    /// under a write, and storage that `backing` accepts.
    #[cfg(unix)]
    fn check_grants(
        &mut self,
        grants: &[(Range<u64>, Access)],
        mut backing: impl FnMut(u64, &Bytes) -> Option<()>,
    ) -> Option<()> {
        for (range, access) in grants {
            let len = range.end.checked_sub(range.start)?;
            if len == 0 || *access == Access::Execute {
                return None;
            }
            let last = last_address(range.start, len).ok()?;
            // Long streams visit consecutive slots. Look up each leaf once
            // while checking the individual 4 KiB grants.
            let first = range.start >> 12;
            let mut leaf = self.leaves.get(&(range.start & !CHUNK_MASK))?;
            for vpn in first..=(last >> 12) {
                #[cfg(feature = "testing")]
                {
                    self.lease_page_checks += 1;
                }
                let address = vpn << 12;
                let index = slot(address);
                if index == 0 && vpn != first {
                    leaf = self.leaves.get(&address)?;
                }
                let page = leaf[index].as_ref()?;
                if !page.permissions.allows(*access)
                    || *access == Access::Write && page.code_lines != 0
                {
                    return None;
                }
                backing(vpn, &page.bytes)?;
            }
        }
        Some(())
    }

    /// Enter translated code with the protected view. A soft page can
    /// use its checked alias through a validated TLB entry.
    ///
    /// # Safety
    /// The entry must obey the native AMD64 execution ABI. Direct accesses
    /// require a guarded aperture address or a matching, permission-specific
    /// single-page TLB entry. No pointer may escape this invocation.
    #[cfg(unix)]
    pub unsafe fn enter_native(
        &mut self,
        entry: unsafe extern "C" fn(
            *mut super::Amd64State,
            *mut std::ffi::c_void,
            usize,
            u64,
            *mut Self,
        ) -> u64,
        state: &mut super::Amd64State,
        runtime: *mut std::ffi::c_void,
        fuel: u64,
    ) -> u64 {
        self.lose_state();
        let base = self.aperture.as_ref().map_or(0, NativeAperture::host_base);
        // SAFETY: the owner holds exclusive access for this invocation.
        let result = unsafe { entry(state, runtime, base, fuel, self) };
        // Publish native shared stores before the owner signals device readers.
        std::sync::atomic::fence(Ordering::Release);
        result
    }

    fn page(&self, address: u64) -> Option<&Page> {
        self.leaves.get(&(address & !CHUNK_MASK))?[slot(address)].as_ref()
    }

    fn page_mut(&mut self, address: u64) -> &mut Page {
        self.leaves.get_mut(&(address & !CHUNK_MASK)).unwrap()[slot(address)]
            .as_mut()
            .unwrap()
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn mapping_generation(&self) -> u64 {
        self.mapping_generation
    }

    pub fn mapping_unlock_generation(&self) -> u64 {
        self.mapping_unlock_generation
    }

    /// Collect granule-aligned inclusive byte ranges `(start, last)` whose
    /// direct accessibility may have increased since `since_gen`.
    /// Returns `Some(count)` filling `out[..count]` when all updates fit in
    /// the ring buffer (`0` if none), or `None` when more than
    /// `UNLOCK_RING_LEN` unlocks occurred and a full scan is required.
    pub fn unlocked_ranges_since(
        &self,
        since_gen: u64,
        out: &mut [(u64, u64); UNLOCK_RING_LEN],
    ) -> Option<usize> {
        let delta = self.mapping_unlock_generation.wrapping_sub(since_gen);
        if delta == 0 {
            return Some(0);
        }
        if delta > UNLOCK_RING_LEN as u64 {
            return None;
        }
        let count = delta as usize;
        for (i, dst) in out[..count].iter_mut().enumerate() {
            let g = since_gen.wrapping_add(i as u64);
            *dst = self.unlock_ring[(g as usize) & (UNLOCK_RING_LEN - 1)];
        }
        Some(count)
    }

    #[cfg(unix)]
    fn record_unlock(&mut self, address: u64, len: u64) {
        if len == 0 {
            return;
        }
        let granule = self
            .aperture
            .as_ref()
            .map_or(PAGE_SIZE, |window| window.host_page)
            .max(16 * 1024) as u64;
        let mask = granule - 1;
        let start = address & !mask;
        let last = address.saturating_add(len - 1) | mask;
        let slot = (self.mapping_unlock_generation as usize) & (UNLOCK_RING_LEN - 1);
        self.unlock_ring[slot] = (start, last);
        self.mapping_unlock_generation = self.mapping_unlock_generation.wrapping_add(1);
    }

    pub fn code_generation(&self) -> u64 {
        self.code_generation
    }

    pub fn page_version(&self, address: u64) -> Option<u64> {
        self.page(address).map(|page| page.version)
    }

    /// A cached decode still depends on each page from which it was fetched.
    pub(super) fn witness_fetch(&self, pages: &[(u64, u64)]) {
        if let Some(witness) = &self.witness
            && pages
                .iter()
                .any(|&(at, _)| self.page(at).is_none_or(|page| page.bytes.external()))
        {
            witness.lose();
        }
    }

    pub fn code_lines(&self, address: u64) -> Option<u64> {
        self.page(address).map(|page| page.code_lines)
    }

    /// A native store with further architectural effects must leave the
    /// current generation before committing a write to a watched line.
    pub fn overlaps_code(&self, address: u64, len: usize) -> bool {
        len != 0
            && last_address(address, len as u64).is_ok()
            && spans(address, len).any(|(at, part)| {
                self.code_lines(at).is_some_and(|mask| {
                    mask & line_mask((at & PAGE_MASK) as usize, part.len()) != 0
                })
            })
    }

    pub fn page_permissions(&self, address: u64) -> Option<Permissions> {
        self.page(address).map(|page| page.permissions)
    }

    pub fn watch_code(&mut self, address: u64, len: usize) -> Vec<(u64, u64)> {
        // A bound CALL fetches as a one-byte INT3, but its displacement
        // still determines the binding and may occupy the next code line.
        let len = if len == 1 && self.call_sites.contains_key(&address) {
            5
        } else {
            len
        };
        let mut deps = Vec::new();
        if len == 0 || last_address(address, len as u64).is_err() {
            return deps;
        }
        for (at, part) in spans(address, len) {
            let base = at & !PAGE_MASK;
            let Some(page) = self.page(base) else {
                continue;
            };
            deps.push((base, page.version));
            #[cfg(unix)]
            if page.code_lines == 0 && page.bytes.direct() {
                let permissions = page.permissions;
                if let Some(window) = &mut self.aperture {
                    window
                        .protect(base, permissions, false, permissions, true)
                        .expect("write-protect watched code");
                }
            }
            let mask = line_mask((at & PAGE_MASK) as usize, part.len());
            self.watch_lines(base, mask);
            for alias in self.aliases(base) {
                self.watch_lines(alias, mask);
            }
        }
        deps
    }

    fn watch_lines(&mut self, base: u64, mask: u64) {
        self.tlb.invalidate(base >> 12);
        let page = self.page_mut(base);
        let new = mask & !page.code_lines;
        page.code_lines |= mask;
        if new == 0 || !page.bytes.external() {
            return;
        }
        let mut now = [0; PAGE_SIZE];
        page.bytes.read(0, &mut now);
        let kept = self
            .shared_code
            .entry(base)
            .or_insert_with(|| Box::new([0; PAGE_SIZE]));
        for line in lines(new) {
            kept[line.clone()].copy_from_slice(&now[line]);
        }
    }

    /// Retire code whose bytes another owner has replaced in shared storage,
    /// such as a process that stores to its own view of the same file. Call
    /// this before running guest code after such an owner may have run.
    pub fn refresh_shared_code(&mut self) {
        if self.shared_code.is_empty() {
            return;
        }
        let mut stale = Vec::new();
        let mut now = [0; PAGE_SIZE];
        for (&base, kept) in &self.shared_code {
            let page = self.page(base).unwrap();
            page.bytes.read(0, &mut now);
            if lines(page.code_lines).any(|line| now[line.clone()] != kept[line]) {
                stale.push(base);
            }
        }
        for base in stale {
            self.changed(base);
        }
        // A detached page has no other writer left.
        let leaves = &self.leaves;
        self.shared_code.retain(|&base, _| {
            leaves[&(base & !CHUNK_MASK)][slot(base)]
                .as_ref()
                .is_some_and(|page| page.bytes.external())
        });
    }

    pub fn clear_code_watches(&mut self) {
        // A decoded entry must not outlive the watch that tracked its writes.
        self.version += 1;
        #[cfg(unix)]
        let mut unlocked = false;
        for (&start, leaf) in &mut self.leaves {
            for (i, slot) in leaf.iter_mut().enumerate() {
                if let Some(page) = slot
                    && page.code_lines != 0
                {
                    #[cfg(unix)]
                    if page.bytes.direct()
                        && let Some(window) = &mut self.aperture
                    {
                        window
                            .protect(
                                start + (i * PAGE_SIZE) as u64,
                                page.permissions,
                                true,
                                page.permissions,
                                false,
                            )
                            .expect("restore unwatched permissions");
                        if page.permissions.native_writable(false) {
                            unlocked = true;
                        }
                    }
                    self.tlb.invalidate((start >> 12) + i as u64);
                    page.code_lines = 0;
                    page.version = self.version;
                }
            }
        }
        #[cfg(unix)]
        if unlocked {
            // Force a full restorable-site scan on the next sync.
            self.mapping_unlock_generation = self
                .mapping_unlock_generation
                .wrapping_add(UNLOCK_RING_LEN as u64 + 1);
        }
        self.shared_code.clear();
        self.dirty_code_pages.clear();
        self.last_code_page = None;
        self.code_generation += 1;
    }

    /// One write can be handled directly even after Tier 0 consumed its
    /// dirty set. Larger gaps require checking each watched page version.
    pub fn single_code_change(&self, since: u64) -> Option<u64> {
        if self.code_generation == since.wrapping_add(1) {
            self.last_code_page
        } else {
            None
        }
    }

    pub fn take_dirty_code_pages(&mut self) -> Vec<u64> {
        self.dirty_code_pages.drain().collect()
    }

    pub(super) fn discard_dirty_code_pages(&mut self) {
        self.dirty_code_pages.clear();
    }

    fn changed(&mut self, base: u64) {
        self.version += 1;
        self.retire(base);
        for alias in self.aliases(base) {
            self.retire(alias);
        }
    }

    fn retire(&mut self, base: u64) {
        self.page_mut(base).version = self.version;
        if let Some(mut kept) = self.shared_code.remove(&base) {
            self.page(base).unwrap().bytes.read(0, &mut kept[..]);
            self.shared_code.insert(base, kept);
        }
        self.record_dirty_code(base);
    }

    /// The other mapped pages which share this page's file bytes.
    fn aliases(&self, base: u64) -> Vec<u64> {
        if self.files.is_empty() {
            return Vec::new();
        }
        let identity = |at| match &self.page(at)?.bytes {
            Bytes::Shared(storage, offset) | Bytes::Copy(storage, offset) => {
                storage.file_page(*offset)
            }
            _ => None,
        };
        let Some((file, offset)) = identity(base) else {
            return Vec::new();
        };
        self.files
            .iter()
            .filter_map(|run| {
                let (other, start) = run.storage.file_page(0)?;
                let delta = offset.checked_sub(start).filter(|n| *n < run.len)?;
                let at = run.address + delta;
                (other == file && at != base && identity(at) == Some((file, offset))).then_some(at)
            })
            .collect()
    }

    /// Another owner replaced bytes of a mapped file. Shared pages already
    /// read them; code translated from those pages must not outlive them.
    pub fn file_changed(&mut self, file: (u64, u64), offset: u64, len: u64) {
        let end = offset.saturating_add(len);
        let mut dirty = Vec::new();
        for run in &self.files {
            let Some(((device, inode), start)) = run.storage.file_page(0) else {
                continue;
            };
            // Apple's device numbers are 32 bits wide.
            #[allow(clippy::unnecessary_cast)]
            let device = device as u64;
            if (device, inode) != file {
                continue;
            }
            let first = offset.max(start) & !PAGE_MASK;
            for at in (first..end.min(start + run.len)).step_by(PAGE_SIZE) {
                let at = run.address + (at - start);
                if self
                    .page(at)
                    .is_some_and(|p| p.code_lines != 0 && !matches!(p.bytes, Bytes::Private(_)))
                {
                    dirty.push(at);
                }
            }
        }
        for base in dirty {
            self.changed(base);
        }
    }

    fn fetch_contiguous(&self, address: u64, out: &mut [u8]) -> Result<usize, MemoryError> {
        canonical(address)?;
        let bytes = self.page_bytes_checked(address, Access::Execute)?;
        let offset = (address & PAGE_MASK) as usize;
        let avail = (PAGE_SIZE - offset).min(out.len());
        bytes.read(offset, &mut out[..avail]);
        Ok(avail)
    }

    fn record_dirty_code(&mut self, base: u64) {
        self.code_generation = self.code_generation.wrapping_add(1);
        self.last_code_page = Some(base);
        self.dirty_code_pages.insert(base);
    }

    /// Map a nonempty, page-aligned range. Reject overlap before allocating any
    /// page so callers cannot clobber existing data by mapping over it.
    pub fn map_zeroed(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        self.map_pages(address, len, permissions, Source::Zero)
    }

    /// Shared guest pages stay outside the direct view. The independent
    /// read view retains its backing after guest unmap.
    pub fn map_shared(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<Arc<dyn SharedReadView>, MemoryError> {
        Ok(self.map_shared_allocation(address, len, permissions)?)
    }

    /// Map host-writable shared pages with the requested guest permissions.
    /// Guest accesses obey `permissions`; the host updates through the returned allocation.
    pub fn map_shared_allocation(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<Arc<SharedAllocation>, MemoryError> {
        self.check_vacant(address, len)?;
        let storage =
            SharedAllocation::new(usize::try_from(len).map_err(|_| MemoryError::PageLimit)?)
                .map_err(|_| MemoryError::HostMapping)?;
        self.map_pages(address, len, permissions, Source::Shared(&storage))?;
        Ok(storage)
    }

    /// Map a device allocation into sparse pages, retaining it through guest unmap.
    ///
    /// # Safety
    /// The word-aligned mapping must remain readable and writable until the
    /// owner is dropped. Its storage must permit atomic word access, with no
    /// overlapping Rust references. The device API orders CPU and device access.
    pub unsafe fn map_device(
        &mut self,
        address: u64,
        permissions: Permissions,
        mapping: std::ptr::NonNull<[u8]>,
        owner: Box<dyn Send + Sync>,
    ) -> Result<(), MemoryError> {
        let device = Rc::new(DeviceMapping {
            pointer: mapping.cast(),
            _owner: owner,
        });
        self.map_pages(
            address,
            mapping.len() as u64,
            permissions,
            Source::Device(&device),
        )
    }

    /// Map storage that other owners may already use, such as a file view.
    /// Guest accesses obey `permissions`; writable pages need writable storage.
    pub fn map_existing_shared(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        storage: Arc<SharedAllocation>,
    ) -> Result<(), MemoryError> {
        if permissions.write && !storage.writable() {
            return Err(MemoryError::PermissionDenied {
                address,
                access: Access::Write,
            });
        }
        self.map_storage(address, len, permissions, Source::Shared(&storage))
    }

    /// Map storage whose pages each become private on their first guest write.
    /// Until then a page reads what the storage's other owners write.
    pub fn map_copy_on_write(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        storage: Arc<SharedAllocation>,
    ) -> Result<(), MemoryError> {
        self.map_storage(address, len, permissions, Source::Copy(&storage))
    }

    fn map_storage(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        source: Source<'_>,
    ) -> Result<(), MemoryError> {
        let (Source::Shared(storage) | Source::Copy(storage)) = source else {
            unreachable!()
        };
        if (storage.len() as u64) < len {
            return Err(MemoryError::InvalidPageRange);
        }
        self.map_pages(address, len, permissions, source)?;
        if storage.file_page(0).is_some() {
            self.files.push(FileRun {
                address,
                len,
                storage: storage.clone(),
            });
            // Code already translated from these file pages.
            for base in page_range(address, len)? {
                let lines = self
                    .aliases(base)
                    .into_iter()
                    .fold(0, |lines, at| lines | self.code_lines(at).unwrap_or(0));
                if lines != 0 {
                    self.watch_lines(base, lines);
                }
            }
        }
        Ok(())
    }

    /// Give the shared pages of a mapped range private copies of their bytes.
    pub fn detach_shared(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        self.lose_state();
        for base in self.mapped_range(address, len)? {
            self.tlb.invalidate(base >> 12);
            let bytes = &mut self.page_mut(base).bytes;
            let was_external = bytes.external();
            bytes.detach();
            if was_external && !bytes.external() {
                self.external_mapped -= 1;
            }
        }
        Ok(())
    }

    /// Whether writes to the still shared pages of a mapped range detach them
    /// or reach their storage. Detached pages keep their private contents.
    /// A page that permits writes cannot reach read-only storage: withdraw
    /// that permission first. A refusal changes no page.
    pub fn set_copy_on_write(
        &mut self,
        address: u64,
        len: u64,
        copy: bool,
    ) -> Result<(), MemoryError> {
        self.lose_state();
        let pages = self.mapped_range(address, len)?;
        let refused = pages.clone().find(|&base| {
            let page = self.page(base).unwrap();
            !copy
                && page.permissions.write
                && matches!(&page.bytes, Bytes::Copy(storage, _) if !storage.writable())
        });
        if let Some(address) = refused {
            return Err(MemoryError::PermissionDenied {
                address,
                access: Access::Write,
            });
        }
        for base in pages {
            let page = self.page_mut(base);
            let bytes = match &page.bytes {
                Bytes::Shared(storage, at) if copy => Bytes::Copy(storage.clone(), *at),
                Bytes::Copy(storage, at) if !copy => Bytes::Shared(storage.clone(), *at),
                _ => continue,
            };
            page.bytes = bytes;
            self.tlb.invalidate(base >> 12);
        }
        Ok(())
    }

    fn check_vacant(&self, address: u64, len: u64) -> Result<usize, MemoryError> {
        let mut pages = page_range(address, len)?;
        let count = usize::try_from(len / PAGE_SIZE as u64).map_err(|_| MemoryError::PageLimit)?;
        if count > self.max_pages - self.mapped {
            return Err(MemoryError::PageLimit);
        }
        match pages.find(|&base| self.page(base).is_some()) {
            Some(hit) => Err(MemoryError::AlreadyMapped(hit)),
            None => Ok(count),
        }
    }

    fn map_pages(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        source: Source<'_>,
    ) -> Result<(), MemoryError> {
        let count = self.check_vacant(address, len)?;
        self.version += 1;
        #[cfg(unix)]
        let mut unlocked = false;
        let mut done = 0;
        while done < count {
            let base = address + done as u64 * PAGE_SIZE as u64;
            #[cfg(unix)]
            let (alias, run) = if matches!(source, Source::Zero)
                && let Some(window) = &mut self.aperture
                && let Some(offset) = window.offset(GuestVa(base), PAGE_SIZE)
            {
                let available = (CHUNK - offset % CHUNK).min(window.width - offset);
                let run = (count - done).min(available / PAGE_SIZE);
                match window.commit(offset, run * PAGE_SIZE, permissions) {
                    Ok(ptr) => {
                        if permissions.native_readable() {
                            unlocked = true;
                        }
                        (Some(ptr), run)
                    }
                    Err(error) => {
                        if base != address {
                            self.unmap(address, base - address)?;
                        }
                        return Err(error);
                    }
                }
            } else {
                (None, 1)
            };
            #[cfg(not(unix))]
            let run = 1;
            for i in 0..run {
                let base = base + (i * PAGE_SIZE) as u64;
                #[cfg(unix)]
                let alias = alias.map(|ptr| {
                    // SAFETY: the entire run was committed in this chunk.
                    Bytes::Alias(unsafe { ptr.add(i * PAGE_SIZE) })
                });
                #[cfg(not(unix))]
                let alias: Option<Bytes> = None;
                let sparse = alias.is_none();
                let offset = (base - address) as usize;
                let bytes = match source {
                    Source::Shared(storage) => Bytes::Shared(storage.clone(), offset),
                    Source::Copy(storage) => Bytes::Copy(storage.clone(), offset),
                    Source::Device(mapping) => Bytes::Device(mapping.clone(), offset),
                    Source::Zero => {
                        alias.unwrap_or_else(|| Bytes::Private(Box::new([0; PAGE_SIZE])))
                    }
                };
                let external = bytes.external();
                let leaf = self
                    .leaves
                    .entry(base & !CHUNK_MASK)
                    .or_insert_with(|| Box::new(std::array::from_fn(|_| None)));
                leaf[slot(base)] = Some(Page {
                    bytes,
                    permissions,
                    version: self.version,
                    code_lines: 0,
                });
                self.mapped += 1;
                if external {
                    self.external_mapped += 1;
                }
                if !permissions.read && permissions.write {
                    self.write_only_pages += 1;
                }
                // Direct pages only need a slot after an actual soft fault.
                if sparse {
                    self.fill_tlb(base);
                }
            }
            done += run;
        }
        #[cfg(unix)]
        if unlocked {
            self.record_unlock(address, len);
        }
        self.mapping_generation += 1;
        Ok(())
    }

    fn mapped_range(
        &self,
        address: u64,
        len: u64,
    ) -> Result<impl Iterator<Item = u64> + Clone + use<>, MemoryError> {
        let pages = page_range(address, len)?;
        if let Some(missing) = pages.clone().find(|&base| self.page(base).is_none()) {
            return Err(MemoryError::Unmapped(missing));
        }
        Ok(pages)
    }

    pub fn protect(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        let pages = self.mapped_range(address, len)?;
        // A native store through a writable entry would fault the host view.
        if permissions.write
            && let Some(address) = pages.clone().find(|&base| {
                matches!(&self.page(base).unwrap().bytes,
                    Bytes::Shared(storage, _) if !storage.writable())
            })
        {
            return Err(MemoryError::PermissionDenied {
                address,
                access: Access::Write,
            });
        }
        #[cfg(unix)]
        let mut unlocked = false;
        for base in pages {
            self.tlb.invalidate(base >> 12);
            let old = self.page(base).unwrap().permissions;
            let watched = self.page(base).unwrap().code_lines != 0;
            #[cfg(unix)]
            if self.page(base).unwrap().bytes.direct()
                && let Some(window) = &mut self.aperture
            {
                window.protect(base, old, watched, permissions, watched)?;
                if (!old.native_readable() && permissions.native_readable())
                    || (!old.native_writable(watched) && permissions.native_writable(watched))
                {
                    unlocked = true;
                }
            }
            let bound = self.call_sites.len();
            if permissions.write {
                self.call_sites.retain(|&at, _| at & !PAGE_MASK != base);
            }
            // A dropped call binding changes what the same bytes decode to.
            if watched && (!permissions.execute || self.call_sites.len() != bound) {
                self.changed(base);
            }
            if !old.read && old.write {
                self.write_only_pages -= 1;
            }
            if !permissions.read && permissions.write {
                self.write_only_pages += 1;
            }
            self.page_mut(base).permissions = permissions;
        }
        #[cfg(unix)]
        if unlocked {
            self.record_unlock(address, len);
        }
        self.mapping_generation += 1;
        Ok(())
    }

    pub fn unmap(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        for base in self.mapped_range(address, len)? {
            self.tlb.invalidate(base >> 12);
        }
        self.call_sites
            .retain(|&at, _| at.wrapping_sub(address) >= len);
        let mut left = (len / PAGE_SIZE as u64) as usize;
        let mut base = address;
        while left != 0 {
            let key = base & !CHUNK_MASK;
            let leaf = self.leaves.get_mut(&key).unwrap();
            let first = slot(base);
            let count = left.min(PAGES - first);
            // Retire one backing run at a time. Aperture chunks need not
            // start at a leaf boundary and a leaf may include sparse pages.
            #[cfg(unix)]
            let count = if let Some(window) = &mut self.aperture {
                let direct = leaf[first].as_ref().unwrap().bytes.direct();
                let limit = if direct {
                    let offset = (base - window.guest.0) as usize % CHUNK;
                    count.min((CHUNK - offset) / PAGE_SIZE)
                } else {
                    count
                };
                let run = leaf[first..first + limit]
                    .iter()
                    .take_while(|page| page.as_ref().unwrap().bytes.direct() == direct)
                    .count();
                if direct {
                    let (mut readable, mut writable) = (0, 0);
                    for page in &leaf[first..first + run] {
                        let page = page.as_ref().unwrap();
                        if page.permissions.native_readable() {
                            readable += 1;
                        }
                        if page.permissions.native_writable(page.code_lines != 0) {
                            writable += 1;
                        }
                    }
                    window.decommit(base, run, readable, writable)?;
                }
                run
            } else {
                count
            };
            let pages = &mut leaf[first..first + count];
            let mut watched = Vec::new();
            for (i, page) in pages.iter_mut().enumerate() {
                let page = page.take().unwrap();
                if page.bytes.external() {
                    self.external_mapped -= 1;
                }
                if !page.permissions.read && page.permissions.write {
                    self.write_only_pages -= 1;
                }
                if page.code_lines != 0 {
                    watched.push(base + (i * PAGE_SIZE) as u64);
                }
            }
            if count == PAGES || leaf.iter().all(Option::is_none) {
                self.leaves.remove(&key);
            }
            for at in watched {
                self.record_dirty_code(at);
            }
            self.mapped -= count;
            left -= count;
            base = base.wrapping_add((count * PAGE_SIZE) as u64);
        }
        let last = address + (len - 1);
        self.files
            .retain(|run| run.address < address || run.address + (run.len - 1) > last);
        self.shared_code
            .retain(|&base, _| !(address..=last).contains(&base));
        self.mapping_generation += 1;
        Ok(())
    }

    // Mixed host pages, watched writes and sparse mappings require the
    // checked page path. Validate every chunk before returning a pointer.
    #[cfg(unix)]
    fn direct_operand(&self, at: u64, len: usize, access: crate::GuestAccess) -> Option<*mut u8> {
        let window = self.aperture.as_ref()?;
        let start = window.offset(GuestVa(at), len)?;
        let chunk_pages = window.chunk_pages();
        let mut pos = start;
        while pos < start + len {
            let key = pos & !(CHUNK - 1);
            let end = (start + len).min(key + CHUNK);
            let chunk = window.chunks.get(&key)?;
            if !chunk.allows_all(access, chunk_pages) {
                let view = chunk.view.direct_fault_view()?;
                if !view.window_allows(pos - key, end - pos, access) {
                    return None;
                }
            }
            pos = end;
        }
        Some(window.host.as_ptr().wrapping_add(start))
    }

    /// Can a faulting native access use the aperture again for these bytes?
    #[cfg(unix)]
    pub fn directly_accessible(&self, at: u64, len: usize, write: bool) -> bool {
        let access = if write {
            crate::GuestAccess::Write
        } else {
            crate::GuestAccess::Read
        };
        self.direct_operand(at, len, access).is_some()
    }

    /// Fill an open portion of the native view in one operation.
    #[cfg(unix)]
    pub fn try_fill_direct(&mut self, target: u64, value: u8, len: usize) -> bool {
        let Some(dst) = self.direct_operand(target, len, crate::GuestAccess::Write) else {
            return false;
        };
        self.witness_write(target, len);
        // SAFETY: the exclusive borrow keeps the whole checked span writable.
        unsafe { std::ptr::write_bytes(dst, value, len) };
        true
    }

    /// Copy between open portions of the native view.
    #[cfg(unix)]
    pub fn try_copy_direct(&mut self, target: u64, source: u64, len: usize) -> bool {
        let (Some(src), Some(dst)) = (
            self.direct_operand(source, len, crate::GuestAccess::Read),
            self.direct_operand(target, len, crate::GuestAccess::Write),
        ) else {
            return false;
        };
        self.witness_write(target, len);
        // SAFETY: the exclusive address-space borrow keeps both operands
        // accessible for this call. ptr::copy permits overlap in either direction.
        unsafe { std::ptr::copy(src, dst, len) };
        true
    }

    pub fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        if out.is_empty() {
            return Ok(());
        }
        let offset = (address & PAGE_MASK) as usize;
        if out.len() <= PAGE_SIZE - offset {
            if self.witness.is_none() {
                let vpn = address >> 12;
                let n = (vpn as usize) & (TLB_LEN - 1);
                let fast_base = if self.write_only_pages == 0 {
                    let set = &self.tlb.write[n];
                    if set[0][0] == vpn {
                        Some(set[0][1])
                    } else if set[1][0] == vpn {
                        Some(set[1][1])
                    } else {
                        None
                    }
                } else {
                    None
                }
                .or_else(|| {
                    if self.external_mapped == 0 {
                        let set = &self.tlb.read[n];
                        if set[0][0] == vpn {
                            Some(set[0][1])
                        } else if set[1][0] == vpn {
                            Some(set[1][1])
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                });
                if let Some(base) = fast_base {
                    // SAFETY: an untagged `tlb.write` entry when `write_only_pages == 0`,
                    // or a `tlb.read` entry when `external_mapped == 0`, guarantees a
                    // canonical, mapped, readable, non-external (`Private` or `Alias`)
                    // page owned by `&self` and disjoint from `out`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            base.wrapping_add(address) as *const u8,
                            out.as_mut_ptr(),
                            out.len(),
                        );
                    }
                    return Ok(());
                }
            }
            canonical(address)?;
            let page = self.page(address).ok_or(MemoryError::Unmapped(address))?;
            if !page.permissions.read {
                return Err(MemoryError::PermissionDenied {
                    address,
                    access: Access::Read,
                });
            }
            if page.bytes.external() {
                self.witness_read(address, out.len());
            }
            page.bytes.read(offset, out);
            return Ok(());
        }
        #[cfg(unix)]
        if let Some(src) = self.direct_operand(address, out.len(), crate::GuestAccess::Read) {
            // SAFETY: every byte in `[address, address + out.len())` is a live,
            // readable direct-view page owned by `&self` and disjoint from `out`.
            unsafe {
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), out.len());
            }
            return Ok(());
        }
        self.check(address, out.len(), Access::Read)?;
        let last = address + (out.len() as u64 - 1);
        let mut at = address;
        let mut pos = 0;
        while pos < out.len() {
            let chunk = at & !CHUNK_MASK;
            let leaf = self.leaves.get(&chunk).unwrap();
            let chunk_last = (chunk | CHUNK_MASK).min(last);
            loop {
                let idx = slot(at);
                let offset = (at & PAGE_MASK) as usize;
                let n = ((chunk_last - at) as usize + 1).min(PAGE_SIZE - offset);
                let page = leaf[idx].as_ref().unwrap();
                #[cfg(unix)]
                if let Bytes::Alias(ptr) = page.bytes {
                    let start = unsafe { ptr.as_ptr().add(offset) };
                    let ap_rem = self.aperture.as_ref().map_or(n, |w| {
                        let ap_off = (at - w.guest.0) as usize % CHUNK;
                        CHUNK - ap_off
                    });
                    let max_run = ((chunk_last - at) as usize + 1).min(ap_rem);
                    let mut run = n;
                    let mut next_idx = idx + 1;
                    let mut rem = max_run - n;
                    while rem > 0 {
                        let next_n = rem.min(PAGE_SIZE);
                        if let Some(next_page) = leaf[next_idx].as_ref()
                            && let Bytes::Alias(next_ptr) = next_page.bytes
                            && next_ptr.as_ptr() as usize == start as usize + run
                        {
                            run += next_n;
                            rem -= next_n;
                            next_idx += 1;
                        } else {
                            break;
                        }
                    }
                    // SAFETY: every page in the coalesced run stays within one
                    // aperture-relative `CHUNK`, so it belongs to a single live
                    // contiguous `NativeChunk` allocation.
                    unsafe {
                        std::ptr::copy_nonoverlapping(start, out.as_mut_ptr().add(pos), run);
                    }
                    pos += run;
                    if pos >= out.len() || run > (chunk_last - at) as usize {
                        at = at.wrapping_add(run as u64);
                        break;
                    }
                    at += run as u64;
                    continue;
                }
                if page.bytes.external() {
                    self.witness_read(at, n);
                }
                page.bytes.read(offset, &mut out[pos..pos + n]);
                pos += n;
                if pos >= out.len() || n > (chunk_last - at) as usize {
                    at = at.wrapping_add(n as u64);
                    break;
                }
                at += n as u64;
            }
        }
        Ok(())
    }

    /// The guest owner is the only writer. Publish an indivisible word
    /// update to concurrent readers, retaining neighboring shared bytes.
    pub fn write_locked(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.witness_write(address, bytes.len());
        if !bytes.is_empty()
            && bytes.len() <= 4 - (address as usize & 3)
            && let Bytes::Shared(storage, base) = self.page_bytes_checked(address, Access::Write)?
        {
            let mut word = [0; 4];
            word[..bytes.len()].copy_from_slice(bytes);
            storage.update_word(*base + (address & PAGE_MASK) as usize, bytes.len(), |_| {
                u32::from_le_bytes(word)
            });
            self.invalidate_code_range(address, bytes.len());
            Ok(())
        } else {
            self.write(address, bytes)
        }
    }

    pub fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if bytes.is_empty() {
            return Ok(());
        }
        // A private, unwatched store that fits its page needs only a TLB probe
        // or one lookup. The general path validates the entire span before writing.
        let offset = (address & PAGE_MASK) as usize;
        if bytes.len() <= PAGE_SIZE - offset && self.witness.is_none() {
            let vpn = address >> 12;
            let n = (vpn as usize) & (TLB_LEN - 1);
            let set = &self.tlb.write[n];
            let fast_base = if set[0][0] == vpn {
                Some(set[0][1])
            } else if set[1][0] == vpn {
                Some(set[1][1])
            } else {
                None
            };
            if let Some(base) = fast_base {
                // SAFETY: an untagged `tlb.write` entry guarantees a canonical,
                // mapped, writable, unwatched, non-external (`Private` or
                // `Alias`) page exclusively owned by `&mut self` and disjoint
                // from `bytes`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        base.wrapping_add(address) as *mut u8,
                        bytes.len(),
                    );
                }
                return Ok(());
            }
            if let Some(page) = self
                .leaves
                .get_mut(&(address & !CHUNK_MASK))
                .and_then(|leaf| leaf[slot(address)].as_mut())
                && page.permissions.write
                && page.code_lines == 0
                && !page.bytes.external()
            {
                let ptr = match &mut page.bytes {
                    Bytes::Private(data) => data.as_mut_ptr(),
                    #[cfg(unix)]
                    Bytes::Alias(ptr) => ptr.as_ptr(),
                    Bytes::Shared(..) | Bytes::Copy(..) | Bytes::Device(..) => unreachable!(),
                };
                // SAFETY: exclusive `&mut self` owns this unwatched writable
                // private/alias page, disjoint from `bytes`.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(offset), bytes.len());
                }
                let base = (ptr as u64).wrapping_sub(address & !PAGE_MASK);
                NativeTlb::fill(&mut self.tlb.write[n], [vpn, base]);
                return Ok(());
            }
        }
        #[cfg(unix)]
        if let Some(dst) = self.direct_operand(address, bytes.len(), crate::GuestAccess::Write) {
            self.witness_write(address, bytes.len());
            // SAFETY: exclusive `&mut self` owns every unwatched writable
            // direct-view page in `[address, address + bytes.len())`, disjoint
            // from `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            }
            return Ok(());
        }
        self.check(address, bytes.len(), Access::Write)?;
        self.witness_write(address, bytes.len());
        let last = address + (bytes.len() as u64 - 1);
        let mut dirty_code = Vec::new();
        let mut at = address;
        let mut pos = 0;
        while pos < bytes.len() {
            let chunk = at & !CHUNK_MASK;
            let leaf = self.leaves.get_mut(&chunk).unwrap();
            let chunk_last = (chunk | CHUNK_MASK).min(last);
            loop {
                let idx = slot(at);
                let offset = (at & PAGE_MASK) as usize;
                let n = ((chunk_last - at) as usize + 1).min(PAGE_SIZE - offset);
                let page = leaf[idx].as_mut().unwrap();
                #[cfg(unix)]
                if page.code_lines == 0
                    && let Bytes::Alias(ptr) = page.bytes
                {
                    let start = unsafe { ptr.as_ptr().add(offset) };
                    let ap_rem = self.aperture.as_ref().map_or(n, |w| {
                        let ap_off = (at - w.guest.0) as usize % CHUNK;
                        CHUNK - ap_off
                    });
                    let max_run = ((chunk_last - at) as usize + 1).min(ap_rem);
                    let mut run = n;
                    let mut next_idx = idx + 1;
                    let mut rem = max_run - n;
                    while rem > 0 {
                        let next_n = rem.min(PAGE_SIZE);
                        if let Some(next_page) = leaf[next_idx].as_ref()
                            && next_page.code_lines == 0
                            && let Bytes::Alias(next_ptr) = next_page.bytes
                            && next_ptr.as_ptr() as usize == start as usize + run
                        {
                            run += next_n;
                            rem -= next_n;
                            next_idx += 1;
                        } else {
                            break;
                        }
                    }
                    // SAFETY: every page in the coalesced run stays within one
                    // aperture-relative `CHUNK`, so it belongs to a single live
                    // contiguous `NativeChunk` allocation, exclusively owned here.
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr().add(pos), start, run);
                    }
                    pos += run;
                    if pos >= bytes.len() || run > (chunk_last - at) as usize {
                        at = at.wrapping_add(run as u64);
                        break;
                    }
                    at += run as u64;
                    continue;
                }
                if matches!(page.bytes, Bytes::Copy(..)) {
                    self.tlb.invalidate(at >> 12);
                    self.external_mapped -= 1;
                }
                page.bytes.write(offset, &bytes[pos..pos + n]);
                if page.code_lines != 0 && page.code_lines & line_mask(offset, n) != 0 {
                    dirty_code.push(at & !PAGE_MASK);
                }
                pos += n;
                if pos >= bytes.len() || n > (chunk_last - at) as usize {
                    at = at.wrapping_add(n as u64);
                    break;
                }
                at += n as u64;
            }
        }
        for base in dirty_code {
            self.changed(base);
        }
        Ok(())
    }

    /// Commit a checked write to a single page before cached code can run.
    fn invalidate_code_range(&mut self, address: u64, len: usize) {
        let offset = (address & PAGE_MASK) as usize;
        if self.page(address).unwrap().code_lines & line_mask(offset, len) != 0 {
            self.changed(address & !PAGE_MASK);
        }
    }

    /// Whether a store to `target` may change bytes of `source` through storage
    /// that both map. Distinct addresses do not rule it out.
    pub(crate) fn may_alias(&self, source: u64, target: u64, len: usize) -> bool {
        let any = |address, test: fn(&Bytes) -> bool| {
            spans(address, len).any(|(at, _)| self.page(at).is_some_and(|page| test(&page.bytes)))
        };
        // The first store to a copy-on-write page leaves its storage alone.
        any(target, |bytes| {
            bytes.external() && !matches!(bytes, Bytes::Copy(..))
        }) && any(source, Bytes::external)
    }

    fn page_bytes_checked(&self, address: u64, access: Access) -> Result<&Bytes, MemoryError> {
        let page = self.page(address).ok_or(MemoryError::Unmapped(address))?;
        if !page.permissions.allows(access) {
            return Err(MemoryError::PermissionDenied { address, access });
        }
        Ok(&page.bytes)
    }

    pub fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        if len == 0 {
            return Ok(());
        }
        #[cfg(unix)]
        if len > PAGE_SIZE {
            let guest_access = match access {
                Access::Read => Some(crate::GuestAccess::Read),
                Access::Write => Some(crate::GuestAccess::Write),
                Access::Execute => None,
            };
            if let Some(guest_access) = guest_access
                && self.direct_operand(address, len, guest_access).is_some()
            {
                return Ok(());
            }
        }
        let last = last_address(address, len as u64)?;
        let mut at = address;
        loop {
            let chunk = at & !CHUNK_MASK;
            let leaf = self.leaves.get(&chunk).ok_or(MemoryError::Unmapped(at))?;
            let chunk_last = (chunk | CHUNK_MASK).min(last);
            loop {
                let page = leaf[slot(at)].as_ref().ok_or(MemoryError::Unmapped(at))?;
                if !page.permissions.allows(access) {
                    return Err(MemoryError::PermissionDenied {
                        address: at,
                        access,
                    });
                }
                let page_last = at | PAGE_MASK;
                if page_last >= chunk_last {
                    if chunk_last >= last {
                        return Ok(());
                    }
                    at = chunk_last + 1;
                    break;
                }
                at = page_last + 1;
            }
        }
    }

    /// A probe is an execution boundary, never a patch to guest bytes.
    /// Retire copies, links and prepared regions through the code watches.
    pub fn set_instruction_probes(&mut self, sites: impl IntoIterator<Item = u64>) {
        let next = sites.into_iter().collect();
        let old = std::mem::replace(&mut self.probes, next);
        let pages: FxHashSet<_> = old
            .symmetric_difference(&self.probes)
            .map(|at| at & !PAGE_MASK)
            .collect();
        for page in pages {
            if self.page(page).is_some() {
                self.changed(page);
            }
        }
    }

    pub fn has_instruction_probe(&self, rip: u64) -> bool {
        !self.probes.is_empty() && self.probes.contains(&rip)
    }

    /// The complete instruction seen by the executor, including redirects.
    pub fn probe_instruction(&self, rip: u64) -> Option<Vec<u8>> {
        let fetch = self.fetch(rip);
        let insn = super::decode(rip, fetch.bytes()).ok()?.insn;
        Some(fetch.bytes()[..insn.len()].to_vec())
    }

    /// Replace a verified direct call only on instruction fetch. The VM
    /// owns its handler for the lifetime of the read-only executable page.
    pub fn bind_call(&mut self, address: u64, call: [u8; 5]) {
        self.call_sites.insert(address, call);
        self.invalidate_code_range(address, call.len());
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
                len += self.fetch_contiguous(at, &mut buf[len..])?;
            }
            Ok(())
        };
        let stopped = copy().err();
        if len >= 5
            && buf[0] == 0xe8
            && self
                .call_sites
                .get(&address)
                .is_some_and(|expected| *expected == buf[..5])
        {
            buf[0] = 0xcc;
        }
        Fetch { buf, len, stopped }
    }

    /// Whether `[address, address + len)` is mapped and satisfies every requested
    /// permission bit in `prot`.
    pub fn accessible(&self, address: u64, len: usize, prot: crate::backend::Prot) -> bool {
        if len == 0 {
            return canonical(address).is_ok();
        }
        let Ok(last) = last_address(address, len as u64) else {
            return false;
        };
        let need_r = prot.contains(crate::backend::Prot::READ);
        let need_w = prot.contains(crate::backend::Prot::WRITE);
        let need_x = prot.contains(crate::backend::Prot::EXEC);
        let mut at = address;
        loop {
            let chunk = at & !CHUNK_MASK;
            let Some(leaf) = self.leaves.get(&chunk) else {
                return false;
            };
            let chunk_last = (chunk | CHUNK_MASK).min(last);
            loop {
                let Some(page) = leaf[slot(at)].as_ref() else {
                    return false;
                };
                if (need_r && !page.permissions.read)
                    || (need_w && !page.permissions.write)
                    || (need_x && !page.permissions.execute)
                {
                    return false;
                }
                let page_last = at | PAGE_MASK;
                if page_last >= chunk_last {
                    if chunk_last >= last {
                        return true;
                    }
                    at = chunk_last + 1;
                    break;
                }
                at = page_last + 1;
            }
        }
    }

    /// Zero-copy read borrow of contiguous ordinary guest bytes. Returns `None`
    /// for shared pages, unreadable pages, or spans crossing non-contiguous
    /// backing allocations (such as a 1 MiB aperture chunk boundary).
    pub fn shared_bytes(&self, address: u64, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return canonical(address).ok().map(|()| &[][..]);
        }
        let last = last_address(address, len as u64).ok()?;
        let chunk = address & !CHUNK_MASK;
        if (last & !CHUNK_MASK) != chunk {
            return None;
        }
        let leaf = self.leaves.get(&chunk)?;
        let first_idx = slot(address);
        let last_idx = slot(last);
        let offset = (address & PAGE_MASK) as usize;
        let first_page = leaf[first_idx].as_ref()?;
        if !first_page.permissions.read {
            return None;
        }
        if first_idx == last_idx {
            return match &first_page.bytes {
                Bytes::Private(page) => Some(&page[offset..offset + len]),
                Bytes::Shared(..) | Bytes::Copy(..) | Bytes::Device(..) => None,
                #[cfg(unix)]
                // SAFETY: committed Alias page is live for `&self` and non-shared.
                Bytes::Alias(ptr) => {
                    Some(unsafe { std::slice::from_raw_parts(ptr.as_ptr().add(offset), len) })
                }
            };
        }
        #[cfg(unix)]
        if let Bytes::Alias(first_ptr) = first_page.bytes {
            let same_ap_chunk = self.aperture.as_ref().is_some_and(|w| {
                address >= w.guest.0
                    && (address - w.guest.0) / CHUNK as u64 == (last - w.guest.0) / CHUNK as u64
            });
            if !same_ap_chunk {
                return None;
            }
            let base_ptr = first_ptr.as_ptr() as usize;
            for idx in (first_idx + 1)..=last_idx {
                let page = leaf[idx].as_ref()?;
                if !page.permissions.read {
                    return None;
                }
                let Bytes::Alias(ptr) = page.bytes else {
                    return None;
                };
                if ptr.as_ptr() as usize != base_ptr + (idx - first_idx) * PAGE_SIZE {
                    return None;
                }
            }
            // SAFETY: every page in `first_idx..=last_idx` lies within a single
            // aperture-relative `CHUNK`, so it is one live contiguous `NativeChunk`
            // allocation.
            return Some(unsafe {
                std::slice::from_raw_parts(first_ptr.as_ptr().add(offset), len)
            });
        }
        None
    }

    /// Zero-copy mutable borrow of contiguous ordinary, writable, non-code-watched
    /// guest bytes. Callers fall back to [`Self::write`] when this returns `None`.
    pub fn writable_bytes(&mut self, address: u64, len: usize) -> Option<&mut [u8]> {
        if len == 0 {
            return canonical(address).ok().map(|()| &mut [][..]);
        }
        let last = last_address(address, len as u64).ok()?;
        let chunk = address & !CHUNK_MASK;
        if (last & !CHUNK_MASK) != chunk {
            return None;
        }
        // Keeping more than is then lent is harmless.
        self.witness_write(address, len);
        let leaf = self.leaves.get_mut(&chunk)?;
        let first_idx = slot(address);
        let last_idx = slot(last);
        let offset = (address & PAGE_MASK) as usize;
        if first_idx == last_idx {
            let first_page = leaf[first_idx].as_mut()?;
            if !first_page.permissions.write || first_page.code_lines != 0 {
                return None;
            }
            return match &mut first_page.bytes {
                Bytes::Private(page) => Some(&mut page[offset..offset + len]),
                Bytes::Shared(..) | Bytes::Copy(..) | Bytes::Device(..) => None,
                #[cfg(unix)]
                // SAFETY: exclusive `&mut self` owns this unwatched writable Alias page.
                Bytes::Alias(ptr) => {
                    Some(unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr().add(offset), len) })
                }
            };
        }
        #[cfg(unix)]
        {
            let first_page = leaf[first_idx].as_ref()?;
            if !first_page.permissions.write || first_page.code_lines != 0 {
                return None;
            }
            if let Bytes::Alias(first_ptr) = first_page.bytes {
                let same_ap_chunk = self.aperture.as_ref().is_some_and(|w| {
                    address >= w.guest.0
                        && (address - w.guest.0) / CHUNK as u64 == (last - w.guest.0) / CHUNK as u64
                });
                if !same_ap_chunk {
                    return None;
                }
                let base_ptr = first_ptr.as_ptr() as usize;
                for idx in (first_idx + 1)..=last_idx {
                    let page = leaf[idx].as_ref()?;
                    if !page.permissions.write || page.code_lines != 0 {
                        return None;
                    }
                    let Bytes::Alias(ptr) = page.bytes else {
                        return None;
                    };
                    if ptr.as_ptr() as usize != base_ptr + (idx - first_idx) * PAGE_SIZE {
                        return None;
                    }
                }
                // SAFETY: exclusive `&mut self` owns every page in `first_idx..=last_idx`,
                // all are unwatched writable Alias pages within one aperture-relative
                // `CHUNK`, hence one contiguous `NativeChunk` allocation.
                return Some(unsafe {
                    std::slice::from_raw_parts_mut(first_ptr.as_ptr().add(offset), len)
                });
            }
        }
        None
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

    // spec: A64-AMD64-2
    #[test]
    fn congruent_sparse_pages_keep_both_ways_until_revoked() {
        let mut memory = GuestAddressSpace::new(2);
        let other = BASE + PAGE * TLB_LEN as u64;
        for address in [BASE, other] {
            memory.map_zeroed(address, PAGE, RW).unwrap();
        }
        let n = (BASE >> 12) as usize & (TLB_LEN - 1);
        let tags = |set: [[u64; 2]; 2]| set.map(|slot| slot[0]);
        for address in [other, BASE, other] {
            memory.fill_tlb(address);
        }
        assert_eq!(tags(memory.tlb.read[n]), [other >> 12, BASE >> 12]);
        assert_eq!(tags(memory.tlb.write[n]), [other >> 12, BASE >> 12]);
        memory.watch_code(BASE, 1);
        assert_eq!(tags(memory.tlb.write[n]), [other >> 12, u64::MAX]);
        memory.fill_tlb(BASE);
        assert_eq!(tags(memory.tlb.read[n]), [BASE >> 12, other >> 12]);
        memory.protect(other, PAGE, RO).unwrap();
        assert_eq!(memory.tlb.write[n], [INVALID; 2]);
        memory.unmap(BASE, PAGE).unwrap();
        assert_eq!(memory.tlb.read[n], [INVALID; 2]);
    }

    // spec: A64-AMD64-2, A64-AMD64-5
    #[cfg(unix)]
    #[test]
    fn shared_slots_revoke_both_ways_and_never_grant_a_lease() {
        assert_eq!(std::mem::size_of::<NativeTlb>(), 64 << 10);
        let mut memory = GuestAddressSpace::new(3);
        let other = BASE + (4 << 20);
        let third = other + (4 << 20);
        let n = (BASE >> 12) as usize & 1023;
        let tags = |set: [[u64; 2]; 2]| set.map(|slot| slot[0]);
        for at in [BASE, other, third] {
            memory.map_shared(at, PAGE, RW).unwrap();
        }
        assert_eq!(
            tags(memory.tlb.write[n]),
            [
                (third >> 12) | TLB_EXTERNAL_TAG,
                (other >> 12) | TLB_EXTERNAL_TAG
            ]
        );
        for access in [Access::Read, Access::Write] {
            // SAFETY: the closure does not access any memory.
            assert!(
                unsafe { memory.with_native_lease(&[(other..other + 1, access)], |_, _| ()) }
                    .is_none()
            );
        }
        memory.watch_code(other, 1);
        assert_eq!(tags(memory.tlb.read[n]), [third >> 12, u64::MAX]);
        memory.fill_tlb(other);
        assert_eq!(tags(memory.tlb.read[n]), [other >> 12, third >> 12]);
        assert_eq!(
            tags(memory.tlb.write[n]),
            [(third >> 12) | TLB_EXTERNAL_TAG, u64::MAX]
        );
        memory.clear_code_watches();
        assert_eq!(tags(memory.tlb.read[n]), [third >> 12, u64::MAX]);
        memory.fill_tlb(other);
        memory.protect(third, PAGE, RO).unwrap();
        assert_eq!(
            tags(memory.tlb.write[n]),
            [(other >> 12) | TLB_EXTERNAL_TAG, u64::MAX]
        );
        memory.unmap(other, PAGE).unwrap();
        assert_eq!(memory.tlb.read[n], [INVALID; 2]);
        assert_eq!(memory.tlb.write[n], [INVALID; 2]);
    }

    #[cfg(unix)]
    fn file_storage(name: &str, writable: bool) -> (std::fs::File, Arc<SharedAllocation>) {
        use std::os::{fd::AsFd, unix::fs::FileExt};
        let path = std::env::temp_dir().join(format!("adv-cow-{name}-{}", std::process::id()));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file.write_all_at(&[1; 2 * PAGE_SIZE], 0).unwrap();
        let storage = SharedAllocation::map_file(file.as_fd(), 0, 2 * PAGE_SIZE, writable).unwrap();
        (file, storage)
    }

    // spec: A64-AMD64-2, WINE-SYS-3
    #[cfg(unix)]
    #[test]
    fn existing_storage_maps_shared_and_refuses_unbacked_write_access() {
        let (_, read_only) = file_storage("ro", false);
        let (_, shared) = file_storage("rw", true);
        let other = BASE + 2 * PAGE;
        let mut memory = GuestAddressSpace::new(8);
        assert!(matches!(
            memory.map_existing_shared(BASE, 2 * PAGE, RW, read_only.clone()),
            Err(MemoryError::PermissionDenied { .. })
        ));
        assert_eq!(memory.page_permissions(BASE), None);
        memory
            .map_existing_shared(BASE, 2 * PAGE, RO, read_only)
            .unwrap();
        assert!(memory.protect(BASE, 2 * PAGE, RW).is_err());
        assert_eq!(memory.page_permissions(BASE), Some(RO));
        for at in [other, other + 2 * PAGE] {
            memory
                .map_existing_shared(at, 2 * PAGE, RW, shared.clone())
                .unwrap();
        }
        memory.write(other + PAGE - 1, &[5, 6]).unwrap();
        let mut seen = [0; 2];
        memory.read(other + 3 * PAGE - 1, &mut seen).unwrap();
        assert_eq!(seen, [5, 6]);
        memory.detach_shared(other, PAGE).unwrap();
        shared.store_u8(PAGE_SIZE - 1, 9);
        memory.read(other + PAGE - 1, &mut seen).unwrap();
        assert_eq!(seen, [5, 6]);
    }

    // spec: A64-AMD64-2, WINE-SYS-3
    #[cfg(unix)]
    #[test]
    fn first_write_detaches_only_its_copy_on_write_page() {
        use std::os::unix::fs::FileExt;
        let (file, storage) = file_storage("detach", false);
        let mut memory = GuestAddressSpace::new(2);
        memory
            .map_copy_on_write(BASE, 2 * PAGE, RW, storage)
            .unwrap();
        let byte = |memory: &GuestAddressSpace, at| {
            let mut byte = [0];
            memory.read(at, &mut byte).unwrap();
            byte[0]
        };
        file.write_all_at(&[2; 2 * PAGE_SIZE], 0).unwrap();
        assert_eq!(byte(&memory, BASE), 2);
        let n = (BASE >> 12) as usize & (TLB_LEN - 1);
        memory.fill_tlb(BASE);
        assert_eq!(memory.tlb.read[n][0][0], BASE >> 12);
        assert_eq!(memory.tlb.write[n], [INVALID; 2]);
        memory.write(BASE + 1, &[3]).unwrap();
        // The read pointer to the file must not survive the private copy.
        assert_eq!(memory.tlb.read[n], [INVALID; 2]);
        memory.fill_tlb(BASE);
        assert_eq!(memory.tlb.write[n][0][0], BASE >> 12);
        file.write_all_at(&[4; 2 * PAGE_SIZE], 0).unwrap();
        assert_eq!(
            [BASE, BASE + 1, BASE + PAGE].map(|at| byte(&memory, at)),
            [2, 3, 4]
        );
    }

    // spec: EXEC-CORE-6, A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn a_bound_call_watches_the_displacement_across_code_lines() {
        let (_, storage) = file_storage("call", true);
        let mut memory = GuestAddressSpace::new(4);
        let code = BASE + 2 * PAGE;
        let rx = Permissions {
            execute: true,
            ..RO
        };
        memory
            .map_existing_shared(code, 2 * PAGE, rx, storage.clone())
            .unwrap();
        memory
            .map_existing_shared(BASE, 2 * PAGE, RW, storage)
            .unwrap();
        let call = [0xe8, 1, 0, 0, 0];
        memory.write(BASE + 63, &call).unwrap();
        memory.bind_call(code + 63, call);
        let mut tier0 = crate::amd64::Tier0::default();
        assert!(tier0.warm(code + 63, &mut memory));
        assert!(tier0.boundary(code + 63, &memory));
        memory.write(BASE + 64, &[2]).unwrap();
        assert!(!tier0.boundary(code + 63, &memory));
    }

    // spec: A64-AMD64-2, WINE-SYS-3
    #[cfg(unix)]
    #[test]
    fn writes_through_one_file_alias_retire_code_in_the_other() {
        let (_, storage) = file_storage("code", true);
        let rx = Permissions {
            execute: true,
            ..RO
        };
        let mut memory = GuestAddressSpace::new(4);
        let code = BASE + 2 * PAGE;
        memory
            .map_existing_shared(code, 2 * PAGE, rx, storage.clone())
            .unwrap();
        let deps = memory.watch_code(code + PAGE, 4);
        // An alias mapped after the translation is watched as well.
        memory
            .map_existing_shared(BASE, 2 * PAGE, RW, storage)
            .unwrap();
        assert!(memory.overlaps_code(BASE + PAGE, 1));
        assert!(!memory.overlaps_code(BASE + PAGE + 64, 1));
        memory.write(BASE + PAGE, &[0xc3]).unwrap();
        assert_ne!(memory.page_version(code + PAGE), Some(deps[0].1));
        assert!(memory.take_dirty_code_pages().contains(&(code + PAGE)));
        let version = memory.page_version(code + PAGE);
        let (device, inode) = memory.files[0].storage.file_page(0).unwrap().0;
        memory.file_changed((device as u64, inode), PAGE + 1, 1);
        assert_ne!(memory.page_version(code + PAGE), version);
        memory.unmap(code, 2 * PAGE).unwrap();
        assert_eq!(memory.files.len(), 1);
    }

    // spec: A64-AMD64-2, A64-CTL-10, WINE-SYS-20
    #[cfg(unix)]
    #[test]
    fn stores_of_another_space_retire_code_of_the_same_file() {
        use std::os::{fd::AsFd, unix::fs::FileExt};
        let rx = Permissions {
            execute: true,
            ..RO
        };
        for copy in [false, true] {
            let (file, storage) = file_storage("spaces", true);
            let view = || SharedAllocation::map_file(file.as_fd(), 0, 2 * PAGE_SIZE, true).unwrap();
            let mut writer = GuestAddressSpace::new(2);
            writer
                .map_existing_shared(BASE, 2 * PAGE, RW, storage)
                .unwrap();
            let mut runner = GuestAddressSpace::new(4);
            if copy {
                runner.map_copy_on_write(BASE, 2 * PAGE, rx, view())
            } else {
                runner.map_existing_shared(BASE, 2 * PAGE, rx, view())
            }
            .unwrap();
            let version = |m: &GuestAddressSpace| m.page_version(BASE).unwrap();
            runner.watch_code(BASE + 60, 8);
            let (first, generation) = (version(&runner), runner.code_generation());
            // Nothing changed, or only bytes that are not code.
            runner.refresh_shared_code();
            writer.write(BASE + 128, &[9]).unwrap();
            writer.write(BASE + PAGE, &[9]).unwrap();
            runner.refresh_shared_code();
            assert_eq!(
                (version(&runner), runner.code_generation()),
                (first, generation)
            );
            writer.write(BASE + 64, &[0xc3]).unwrap();
            runner.refresh_shared_code();
            let second = version(&runner);
            assert_ne!(second, first);
            assert!(runner.take_dirty_code_pages().contains(&BASE));
            runner.refresh_shared_code();
            assert_eq!(version(&runner), second);

            // A line watched later keeps what it held then, and so does a
            // view mapped behind the translation.
            runner.watch_code(BASE + 128, 1);
            runner
                .map_existing_shared(BASE + 2 * PAGE, 2 * PAGE, rx, view())
                .unwrap();
            let alias = runner.page_version(BASE + 2 * PAGE);
            runner.refresh_shared_code();
            assert_eq!(version(&runner), second);
            file.write_all_at(&[7], 128).unwrap();
            runner.refresh_shared_code();
            assert_ne!(version(&runner), second);
            assert_ne!(runner.page_version(BASE + 2 * PAGE), alias);
            runner.unmap(BASE, 4 * PAGE).unwrap();
            assert!(runner.shared_code.is_empty());
        }

        // A detached page ends with what it copied.
        let (file, storage) = file_storage("detached-code", true);
        let mut memory = GuestAddressSpace::new(2);
        let rwx = Permissions {
            execute: true,
            ..RW
        };
        memory
            .map_copy_on_write(BASE, 2 * PAGE, rwx, storage)
            .unwrap();
        memory.watch_code(BASE, 4);
        let version = memory.page_version(BASE);
        file.write_all_at(&[7], 0).unwrap();
        memory.write(BASE + 512, &[1]).unwrap();
        assert_eq!(memory.page_version(BASE), version);
        memory.refresh_shared_code();
        assert_ne!(memory.page_version(BASE), version);
        assert!(memory.shared_code.is_empty());
    }

    // spec: A64-AMD64-2, WINE-SYS-3
    #[cfg(unix)]
    #[test]
    fn writable_pages_never_lose_copy_on_write_to_read_only_storage() {
        let (_, read_only) = file_storage("cow-ro", false);
        let (_, writable) = file_storage("cow-rw", true);
        let mut memory = GuestAddressSpace::new(4);
        memory
            .map_copy_on_write(BASE, 2 * PAGE, RW, read_only)
            .unwrap();
        memory.protect(BASE, PAGE, RO).unwrap();
        // The second page refuses, so the first one stays as it was.
        assert_eq!(
            memory.set_copy_on_write(BASE, 2 * PAGE, false),
            Err(MemoryError::PermissionDenied {
                address: BASE + PAGE,
                access: Access::Write,
            })
        );
        for page in [BASE, BASE + PAGE] {
            assert!(matches!(memory.page_mut(page).bytes, Bytes::Copy(..)));
        }
        memory.write(BASE + PAGE, &[5]).unwrap();
        assert!(matches!(
            memory.page_mut(BASE + PAGE).bytes,
            Bytes::Private(_)
        ));
        // Only a page that permits no write goes back, and then stays so.
        memory.set_copy_on_write(BASE, 2 * PAGE, false).unwrap();
        assert!(matches!(memory.page_mut(BASE).bytes, Bytes::Shared(..)));
        assert!(memory.protect(BASE, PAGE, RW).is_err());

        let other = BASE + 2 * PAGE;
        memory
            .map_copy_on_write(other, 2 * PAGE, RW, writable.clone())
            .unwrap();
        memory.set_copy_on_write(other, 2 * PAGE, false).unwrap();
        memory.write(other, &[6]).unwrap();
        assert_eq!(writable.load_u8(0), 6);
    }

    // spec: A64-AMD64-2, A64-AMD64-5
    #[cfg(unix)]
    #[test]
    fn leases_refuse_detached_pages_in_a_chunk_without_direct_pages() {
        let (_, storage) = file_storage("lease", false);
        let at = CHUNK as u64;
        let width = 4 * CHUNK;
        let mut memory = GuestAddressSpace::with_aperture(8, GuestVa(0), width).unwrap();
        memory.map_copy_on_write(at, 2 * PAGE, RW, storage).unwrap();
        memory.write(at, &[3; 2 * PAGE_SIZE]).unwrap();
        assert!(matches!(memory.page_mut(at).bytes, Bytes::Private(_)));
        assert!(memory.aperture().unwrap().chunks.is_empty());
        for access in [Access::Read, Access::Write] {
            let grant = [(at..at + 2 * PAGE, access)];
            // SAFETY: the closures do not access any memory.
            unsafe {
                assert_eq!(memory.with_native_lease(&grant, |_, _| ()), None);
                assert_eq!(memory.with_direct_lease(&grant, |_| ()), None);
            }
        }
        // The same with a direct page elsewhere in the chunk.
        memory.map_zeroed(at + (64 << 10), PAGE, RW).unwrap();
        let grant = [(at..at + PAGE, Access::Read)];
        // SAFETY: the closure does not access any memory.
        assert_eq!(unsafe { memory.with_native_lease(&grant, |_, _| ()) }, None);
    }

    // spec: A64-MEM-11, A64-CTL-10
    #[cfg(unix)]
    #[test]
    fn shared_reads_survive_protection_and_unmap() {
        let mut memory = GuestAddressSpace::with_aperture(2, GuestVa(0), CHUNK).unwrap();
        let view = memory
            .map_shared(
                PAGE,
                PAGE * 2,
                Permissions {
                    execute: true,
                    ..RW
                },
            )
            .unwrap();
        memory.watch_code(PAGE * 2, 1);
        let generation = memory.code_generation();
        memory.write(PAGE * 2 - 1, &[7, 8]).unwrap();
        assert_ne!(memory.code_generation(), generation);
        assert_eq!(view.load_u8(PAGE_SIZE - 1), 7);
        memory
            .with_executable_bytes(PAGE * 2, |bytes| assert_eq!(bytes[0], 8))
            .unwrap();
        memory.protect(PAGE * 2, PAGE, RO).unwrap();
        assert!(memory.write(PAGE * 2, &[9]).is_err());
        memory.unmap(PAGE, PAGE * 2).unwrap();
        memory.map_zeroed(PAGE * 2, PAGE, RW).unwrap();
        memory.write(PAGE * 2, &[10]).unwrap();
        assert_eq!(view.load_u8(PAGE_SIZE), 8);
    }

    // spec: A64-AMD64-2, A64-AMD64-3
    #[cfg(unix)]
    #[test]
    fn direct_proofs_follow_the_view_including_neighboring_pages() {
        let host = crate::virtual_memory::host_page_size().unwrap() as u64;
        let mut memory = GuestAddressSpace::with_aperture(32, GuestVa(0), CHUNK).unwrap();
        memory.map_zeroed(0, host, RW).unwrap();
        let grants = [(0..PAGE, Access::Write)];
        let lease = memory.direct_lease(&grants).unwrap();
        memory.write(0, &[1]).unwrap();
        assert!(memory.direct_base(lease).is_some());
        memory.protect(host - PAGE, PAGE, RO).unwrap();
        assert!(memory.direct_base(lease).is_none());
        memory.protect(host - PAGE, PAGE, RW).unwrap();
        let lease = memory.direct_lease(&grants).unwrap();
        memory.unmap(0, host).unwrap();
        memory.map_zeroed(0, host, RW).unwrap();
        assert!(memory.direct_base(lease).is_none());
    }

    // spec: A64-AMD64-2, A64-AMD64-5
    #[cfg(unix)]
    #[test]
    fn leases_require_open_host_granules_across_the_whole_span() {
        let host = crate::virtual_memory::host_page_size().unwrap() as u64;
        let mut memory = GuestAddressSpace::with_aperture(32, GuestVa(0), CHUNK).unwrap();
        memory.map_zeroed(0, 2 * host, RW).unwrap();
        let start = host - 1;
        let end = host + 1;
        let base = memory.aperture().unwrap().host_base();
        let lease = |memory: &mut GuestAddressSpace, access| {
            // SAFETY: only compare the base, without dereferencing or retaining it.
            unsafe {
                memory.with_native_lease(&[(start..end, access)], |ptr, _| assert_eq!(ptr, base))
            }
        };
        assert_eq!(lease(&mut memory, Access::Write), Some(()));
        let last = 2 * host - PAGE;
        memory.protect(last, PAGE, RO).unwrap();
        assert_eq!(lease(&mut memory, Access::Read), Some(()));
        assert_eq!(lease(&mut memory, Access::Write), None);
        memory.unmap(last, PAGE).unwrap();
        assert_eq!(lease(&mut memory, Access::Read), None);
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn direct_runs_stop_at_chunk_and_window_boundaries() {
        let mut m = GuestAddressSpace::with_aperture(PAGES + 3, GuestVa(0), 2 * CHUNK).unwrap();
        let start = CHUNK as u64 - 2 * PAGE;
        let len = CHUNK as u64 + 3 * PAGE;
        m.map_zeroed(start, len, RW).unwrap();
        let aperture = m.aperture().unwrap();
        assert_eq!(aperture.commits, 2);
        let chunks = &aperture.chunks;
        assert_eq!(chunks[&0].mapped, 2);
        assert_eq!(chunks[&CHUNK].mapped, PAGES);
        for boundary in [CHUNK as u64, 2 * CHUNK as u64] {
            m.write(boundary - 1, &[1, 2]).unwrap();
            let mut bytes = [0; 2];
            m.read(boundary - 1, &mut bytes).unwrap();
            assert_eq!(bytes, [1, 2]);
        }
        m.unmap(start, len).unwrap();
        assert!(m.aperture().unwrap().chunks.is_empty());
    }

    // spec: A64-AMD64-2, A64-AMD64-3
    #[cfg(unix)]
    #[test]
    fn direct_leases_admit_only_private_pages_of_the_aperture() {
        // Whole host granules, so no neighbour restricts another page.
        let host = crate::virtual_memory::host_page_size().unwrap() as u64;
        let guest = 0x3_0000_0000;
        let end = guest + 4 * CHUNK as u64;
        let mut memory = GuestAddressSpace::with_aperture(64, GuestVa(guest), 4 * CHUNK).unwrap();
        let direct = |memory: &mut GuestAddressSpace, span: Range<u64>, access| {
            let start = span.start;
            // SAFETY: the closure reads one granted byte.
            unsafe {
                memory.with_direct_lease(&[(span, access)], |base| {
                    *(base.wrapping_add(start as usize) as *const u8)
                })
            }
        };
        memory.map_zeroed(guest, 2 * host, RW).unwrap();
        memory.write(guest + host - 1, &[7]).unwrap();
        let span = guest + host - 1..guest + host + 1;
        for access in [Access::Read, Access::Write] {
            assert_eq!(direct(&mut memory, span.clone(), access), Some(7));
        }
        assert_eq!(direct(&mut memory, span.clone(), Access::Execute), None);
        assert_eq!(direct(&mut memory, guest..guest, Access::Read), None);
        memory.watch_code(guest + host, 1);
        assert_eq!(direct(&mut memory, span.clone(), Access::Read), Some(7));
        assert_eq!(direct(&mut memory, span.clone(), Access::Write), None);
        memory.clear_code_watches();
        assert_eq!(direct(&mut memory, span.clone(), Access::Write), Some(7));
        memory.protect(guest + host, host, RO).unwrap();
        assert_eq!(direct(&mut memory, span.clone(), Access::Read), Some(7));
        assert_eq!(direct(&mut memory, span.clone(), Access::Write), None);
        memory.unmap(guest + host, host).unwrap();
        assert_eq!(direct(&mut memory, span, Access::Read), None);

        // Pages past the view have private storage that only the TLB reaches.
        memory.map_zeroed(end - host, 2 * host, RW).unwrap();
        let outside = end..end + 1;
        assert!(matches!(
            memory.page_mut(outside.start).bytes,
            Bytes::Private(_)
        ));
        assert_eq!(direct(&mut memory, end - 1..end, Access::Read), Some(0));
        assert_eq!(direct(&mut memory, end - 1..end + 1, Access::Read), None);
        assert_eq!(direct(&mut memory, outside.clone(), Access::Read), None);
        // SAFETY: the closure does not access any memory.
        let sparse = unsafe { memory.with_native_lease(&[(outside, Access::Read)], |_, _| ()) };
        assert_eq!(sparse, Some(()));

        // Storage with other owners is refused inside the view as well, here
        // in a chunk that has no direct page.
        let at = |n: u64| guest + CHUNK as u64 + n * host;
        let (_, storage) = file_storage("direct", true);
        memory.map_shared(at(0), host, RW).unwrap();
        memory.map_copy_on_write(at(1), PAGE, RW, storage).unwrap();
        let mut device = vec![0u64; PAGE_SIZE / 8].into_boxed_slice();
        let bytes = NonNull::slice_from_raw_parts(
            NonNull::new(device.as_mut_ptr()).unwrap().cast::<u8>(),
            PAGE_SIZE,
        );
        // SAFETY: the device's memory outlives the space and is not borrowed.
        unsafe { memory.map_device(at(2), RW, bytes, Box::new(())) }.unwrap();
        assert!(matches!(memory.page_mut(at(0)).bytes, Bytes::Shared(..)));
        assert!(matches!(memory.page_mut(at(1)).bytes, Bytes::Copy(..)));
        assert!(matches!(memory.page_mut(at(2)).bytes, Bytes::Device(..)));
        for n in 0..3 {
            for access in [Access::Read, Access::Write] {
                assert_eq!(direct(&mut memory, at(n)..at(n) + 1, access), None);
            }
        }
        drop(memory);
        drop(device);

        let mut sparse = GuestAddressSpace::new(1);
        sparse.map_zeroed(BASE, PAGE, RW).unwrap();
        assert_eq!(direct(&mut sparse, BASE..BASE + 1, Access::Read), None);
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn bulk_copy_and_release_cross_unaligned_aperture_chunks() {
        let offset = crate::virtual_memory::host_page_size().unwrap() as u64;
        let mut m =
            GuestAddressSpace::with_aperture(2 * PAGES, GuestVa(offset), 2 * CHUNK).unwrap();
        let len = 2 * CHUNK as u64;
        m.map_zeroed(offset, len, RW).unwrap();
        let middle = offset + CHUNK as u64;
        // Zero-copy borrows must never span two distinct aperture-relative
        // `NativeChunk` allocations, even when both sit in the same guest leaf.
        assert!(m.shared_bytes(middle - 2, 4).is_none());
        assert!(m.writable_bytes(middle - 2, 4).is_none());
        assert!(m.shared_bytes(middle - PAGE, PAGE_SIZE).is_some());
        assert!(m.writable_bytes(middle, PAGE_SIZE).is_some());
        // Multi-page bulk write & read crossing the aperture chunk boundary
        // split cleanly across the two allocations.
        let cross_in = vec![0x5au8; PAGE_SIZE + 16];
        m.write(middle - 8, &cross_in).unwrap();
        let mut cross_out = vec![0u8; PAGE_SIZE + 16];
        m.read(middle - 8, &mut cross_out).unwrap();
        assert_eq!(cross_out, cross_in);
        m.write(middle - 2, &[1, 2, 3, 4]).unwrap();
        assert!(m.try_copy_direct(middle - 1, middle - 2, PAGE_SIZE));
        let mut result = [0; 4];
        m.read(middle - 1, &mut result).unwrap();
        assert_eq!(result, [1, 2, 3, 4]);
        assert!(m.try_fill_direct(middle - 1, 7, PAGE_SIZE));
        m.read(middle - 1, &mut result).unwrap();
        assert_eq!(result, [7; 4]);
        m.protect(middle, PAGE, Permissions::default()).unwrap();
        assert!(!m.try_fill_direct(middle - 1, 0, PAGE_SIZE));
        m.read(middle - 1, &mut result[..1]).unwrap();
        assert_eq!(result[0], 7);
        assert!(!m.try_copy_direct(middle - 1, offset, PAGE_SIZE));
        m.unmap(offset + PAGE, len - 2 * PAGE).unwrap();
        m.map_zeroed(offset + PAGE, len - 2 * PAGE, RW).unwrap();
        m.read(middle - 1, &mut result).unwrap();
        assert_eq!(result, [0; 4]);
        m.unmap(offset, len).unwrap();
        assert!(m.aperture().unwrap().chunks.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn guard_metadata_and_instruction_fetch_keep_the_write_alias_private() {
        let width = CHUNK;
        let mut memory = GuestAddressSpace::with_aperture(1, GuestVa(0), width).unwrap();
        memory
            .map_zeroed(
                0,
                PAGE,
                Permissions {
                    execute: true,
                    ..RW
                },
            )
            .unwrap();
        memory.write(0, &[0x90]).unwrap();
        let aperture = memory.aperture().unwrap();
        let alias = aperture.chunks[&0].view.alias().unwrap().as_ptr() as usize;
        let guard = aperture.guard_offsets();
        assert_eq!(guard.start, width);
        assert!(alias + CHUNK <= aperture.host_base() || alias >= aperture.host_base() + guard.end);
        memory
            .with_executable_bytes(0, |bytes| {
                assert_eq!(bytes[0], 0x90);
                assert_ne!(bytes.as_ptr() as usize, alias);
            })
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bounded_aperture_uses_sparse_metadata_and_separate_guarded_views() {
        use crate::{FaultClassification as Fault, GuestAccess};
        let host = crate::virtual_memory::host_page_size().unwrap();
        let width = 4 * CHUNK;
        assert!(GuestAddressSpace::with_aperture(4, GuestVa(1), width).is_err());
        assert!(GuestAddressSpace::with_aperture(4, GuestVa(0), 3 * host).is_err());
        for g in [0, 0x1_0000_0000 + host as u64] {
            let mut m = GuestAddressSpace::with_aperture(64, GuestVa(g), width).unwrap();
            let end = g + width as u64;
            let window = m.aperture().unwrap();
            assert_eq!(window.offset(GuestVa(g), 1), Some(0));
            assert_eq!(window.offset(GuestVa(g.wrapping_sub(1)), 1), None);
            assert_eq!(window.offset(GuestVa(end - 1), 1), Some(width - 1));
            assert_eq!(window.offset(GuestVa(end - 1), 2), None);
            assert_eq!(window.offset(GuestVa(end), 1), None);
            assert!(window.chunks.is_empty());
            let base = window.host_base();
            let guard = window.guard_offsets();
            assert_eq!(guard, width..width + WINDOW_GUARD);
            m.map_zeroed(g, host as u64, RW).unwrap();
            m.map_zeroed(end - PAGE, 2 * PAGE, RW).unwrap();
            m.map_zeroed(!PAGE_MASK, PAGE, RW).unwrap();
            m.write(end - 1, &[7, 8]).unwrap();
            let mut pair = [0; 2];
            m.read(end - 1, &mut pair).unwrap();
            assert_eq!(pair, [7, 8]);
            m.write(g, &[42]).unwrap();
            let view = m.aperture().unwrap();
            assert_eq!(view.chunks.len(), 2);
            assert!(m.leaves.len() <= 4);
            assert_eq!(view.classify(base, GuestAccess::Write), Fault::Accessible);
            // SAFETY: the entire first host page was committed RW.
            assert_eq!(unsafe { (base as *const u8).read() }, 42);
            assert_eq!(
                view.classify(base + guard.start, GuestAccess::Read),
                Fault::OutsideGuest
            );
            let deps = m.watch_code(g + 63, 2);
            assert_eq!(m.code_lines(g), Some(3));
            assert_eq!(
                m.aperture().unwrap().classify(base, GuestAccess::Write),
                Fault::CodeWriteProtection
            );
            m.write(g + 64, &[9]).unwrap();
            assert_ne!(m.page_version(g), Some(deps[0].1));
            assert_eq!(m.take_dirty_code_pages(), vec![g]);
            m.clear_code_watches();
            m.protect(g, PAGE, RO).unwrap();
            assert_eq!(
                m.aperture().unwrap().classify(base, GuestAccess::Write),
                Fault::AccessViolation
            );
            m.unmap(g, PAGE).unwrap();
            m.map_zeroed(g, PAGE, RW).unwrap();
            m.read(g, &mut pair).unwrap();
            assert_eq!(pair, [0, 0]);
            m.unmap(end - PAGE, 2 * PAGE).unwrap();
            m.unmap(g, host as u64).unwrap();
            let view = m.aperture().unwrap();
            assert!(view.chunks.is_empty());
            assert_eq!(view.guard_offsets(), guard);
            assert_eq!(
                view.classify(base, GuestAccess::Read),
                Fault::AccessViolation
            );
        }
    }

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

    // spec: A64-AMD64-1
    #[test]
    fn code_line_watches_invalidate_only_overlapping_writes() {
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

        let deps = m1.watch_code(BASE, 8);
        assert_eq!(deps, vec![(BASE, 1)]);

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

        assert_eq!(m1.single_code_change(cg0), Some(BASE));

        // Protecting or unmapping a watched page reports it dirty too.
        m1.protect(BASE, PAGE, RO).unwrap();
        assert_eq!(m1.single_code_change(cg0), None);
        assert_eq!(m1.page_version(BASE), Some(3));
        assert_eq!(m1.take_dirty_code_pages(), vec![BASE]);
        assert!(m1.fetch_contiguous(BASE, &mut [0; 64]).is_err());

        m1.unmap(BASE, PAGE).unwrap();
        assert_eq!(m1.take_dirty_code_pages(), vec![BASE]);
        let before = m2.code_generation();
        m2.clear_code_watches();
        assert_eq!(m2.single_code_change(before), None);
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn adaptive_aperture_maps_its_high_end_on_demand() {
        let host = crate::virtual_memory::host_page_size().unwrap();
        let mut space = GuestAddressSpace::with_adaptive_aperture(host / PAGE_SIZE).unwrap();
        let aperture = space.aperture().unwrap();
        assert_eq!(aperture.guest_base(), GuestVa(0));
        assert!(aperture.width().is_power_of_two());
        assert!(APERTURE_BITS.contains(&aperture.width().trailing_zeros()));
        assert!(aperture.chunks.is_empty());
        let end = aperture.width() as u64;
        space
            .map_zeroed(end - host as u64, host as u64, RW)
            .unwrap();
        let grant = [(end - 1..end, Access::Write)];
        assert!(space.direct_lease(&grant).is_some());
        assert_eq!(space.map_zeroed(0, PAGE, RW), Err(MemoryError::PageLimit));
        assert_eq!(space.aperture().unwrap().chunks.len(), 1);
    }

    // spec: A64-AMD64-2, A64-AMD64-3
    #[cfg(unix)]
    #[test]
    fn chunk_summary_counters_and_direct_lease_window_match_every_state_transition() {
        let host = crate::virtual_memory::host_page_size().unwrap();
        let wo = Permissions {
            read: false,
            write: true,
            execute: false,
        };
        let rwx = Permissions {
            execute: true,
            ..RW
        };
        // Exercise both a sub-CHUNK aperture and a multi-CHUNK aperture.
        for width in [(4 * host).min(CHUNK), 2 * CHUNK] {
            let chunk_pages = CHUNK.min(width) / PAGE_SIZE;
            let total_pages = width / PAGE_SIZE;
            let mut m =
                GuestAddressSpace::with_aperture(total_pages + 4, GuestVa(0), width).unwrap();
            m.map_zeroed(0, width as u64, RW).unwrap();
            let chunk = &m.aperture().unwrap().chunks[&0];
            assert_eq!(
                (chunk.mapped, chunk.readable, chunk.writable),
                (chunk_pages, chunk_pages, chunk_pages)
            );
            assert!(
                m.direct_lease_window(&[(0..width as u64, Access::Read)])
                    .is_some()
            );
            assert!(
                m.direct_lease_window(&[(0..width as u64, Access::Write)])
                    .is_some()
            );
            // Invalid / disallowed grants are refused consistently.
            #[allow(clippy::reversed_empty_ranges)]
            let inverted = PAGE..0;
            for grant in [
                (0..0, Access::Read),
                (inverted, Access::Read),
                (0..PAGE, Access::Execute),
                (0..width as u64 + 1, Access::Read),
            ] {
                assert!(
                    m.direct_lease_window(std::slice::from_ref(&grant))
                        .is_none()
                );
                assert!(m.direct_lease(std::slice::from_ref(&grant)).is_none());
            }

            // RO drops only writable; write-only drops both readable and writable.
            m.protect(0, PAGE, RO).unwrap();
            let chunk = &m.aperture().unwrap().chunks[&0];
            assert_eq!(
                (chunk.mapped, chunk.readable, chunk.writable),
                (chunk_pages, chunk_pages, chunk_pages - 1)
            );
            assert!(
                m.direct_lease_window(&[(0..width as u64, Access::Read)])
                    .is_some()
            );
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Write)]).is_none());
            assert!(
                m.direct_lease_window(&[(host as u64..width as u64, Access::Write)])
                    .is_some()
            );

            m.protect(0, PAGE, wo).unwrap();
            let chunk = &m.aperture().unwrap().chunks[&0];
            assert_eq!(
                (chunk.mapped, chunk.readable, chunk.writable),
                (chunk_pages, chunk_pages - 1, chunk_pages - 1)
            );
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Read)]).is_none());
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Write)]).is_none());

            // Restore RW, then watch twice on the same page, protect while watched,
            // and clear watches.
            m.protect(0, PAGE, rwx).unwrap();
            assert_eq!(
                (
                    m.aperture().unwrap().chunks[&0].readable,
                    m.aperture().unwrap().chunks[&0].writable
                ),
                (chunk_pages, chunk_pages)
            );
            m.watch_code(0, 4);
            m.watch_code(64, 4);
            assert_eq!(
                (
                    m.aperture().unwrap().chunks[&0].readable,
                    m.aperture().unwrap().chunks[&0].writable
                ),
                (chunk_pages, chunk_pages - 1)
            );
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Write)]).is_none());
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Read)]).is_some());
            m.protect(0, PAGE, RO).unwrap();
            m.protect(0, PAGE, rwx).unwrap();
            assert_eq!(m.aperture().unwrap().chunks[&0].writable, chunk_pages - 1);
            m.clear_code_watches();
            assert_eq!(m.aperture().unwrap().chunks[&0].writable, chunk_pages);
            assert!(
                m.direct_lease_window(&[(0..width as u64, Access::Write)])
                    .is_some()
            );

            // Unmapping a watched page keeps counters exact, and replacing it with
            // non-direct storage keeps direct_lease_window returning None.
            m.watch_code(0, 4);
            m.unmap(0, PAGE).unwrap();
            let chunk = &m.aperture().unwrap().chunks[&0];
            assert_eq!(
                (chunk.mapped, chunk.readable, chunk.writable),
                (chunk_pages - 1, chunk_pages - 1, chunk_pages - 1)
            );
            let (_, storage) = file_storage("lease-window", true);
            m.map_copy_on_write(0, PAGE, RW, storage).unwrap();
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Read)]).is_none());
            assert!(m.direct_lease_window(&[(0..PAGE, Access::Write)]).is_none());
            m.unmap(0, width as u64).unwrap();
            assert!(m.aperture().unwrap().chunks.is_empty());
        }
    }

    // spec: A64-AMD64-2, PROC-CLOCK-6
    #[cfg(unix)]
    #[test]
    fn multi_page_read_write_and_check_fast_paths_preserve_boundaries_watches_and_witness() {
        let width = 2 * CHUNK;
        let mut m = GuestAddressSpace::with_aperture(2 * PAGES, GuestVa(0), width).unwrap();
        let rwx = Permissions {
            execute: true,
            ..RW
        };
        m.map_zeroed(0, width as u64, rwx).unwrap();

        // Cross a 1 MiB chunk boundary with unaligned start and end.
        let start = CHUNK as u64 - PAGE - 17;
        let len = 3 * PAGE_SIZE + 53;
        let pattern: Vec<u8> = (0..len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        m.check(start, len, Access::Write).unwrap();
        m.check(start, len, Access::Read).unwrap();
        m.watch_state();
        m.write(start, &pattern).unwrap();
        assert_eq!(m.state_returned(), Some(false));
        let mut read_back = vec![0u8; len];
        m.read(start, &mut read_back).unwrap();
        assert_eq!(read_back, pattern);
        // Undoing the multi-page write restores the witness.
        m.write(start, &vec![0u8; len]).unwrap();
        assert_eq!(m.state_returned(), Some(true));
        m.forget_state();

        // A watched page inside the span must still retire code on multi-page write.
        let watched_page = CHUNK as u64;
        m.watch_code(watched_page + 16, 4);
        let before = m.code_generation();
        m.write(start, &pattern).unwrap();
        assert!(m.code_generation() > before);
        assert!(m.take_dirty_code_pages().contains(&watched_page));
        m.clear_code_watches();

        // An RO page inside the span must reject multi-page write atomically.
        m.protect(watched_page, PAGE, RO).unwrap();
        let zeros = vec![0u8; len];
        assert_eq!(
            m.write(start, &zeros),
            Err(MemoryError::PermissionDenied {
                address: watched_page,
                access: Access::Write,
            })
        );
        m.read(start, &mut read_back).unwrap();
        assert_eq!(read_back, pattern);

        // An inaccessible page inside the span must reject multi-page read atomically.
        m.protect(watched_page, PAGE, Permissions::default())
            .unwrap();
        let mut untouched = vec![0xee; len];
        assert_eq!(
            m.read(start, &mut untouched),
            Err(MemoryError::PermissionDenied {
                address: watched_page,
                access: Access::Read,
            })
        );
        assert!(untouched.iter().all(|&b| b == 0xee));
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn host_granule_upgrades_immediately_when_guard_or_neighbor_becomes_accessible() {
        let host = crate::virtual_memory::host_page_size().unwrap() as u64;
        let mut m = GuestAddressSpace::with_aperture(32, GuestVa(0), CHUNK).unwrap();
        m.map_zeroed(0, host, RW).unwrap();
        assert!(m.directly_accessible(0, PAGE_SIZE, true));

        // Guarding one 4 KiB subpage restricts the containing host granule;
        // restoring RW upgrades the entire granule back to directly writable.
        let guard = host - PAGE;
        m.protect(guard, PAGE, Permissions::default()).unwrap();
        assert!(!m.directly_accessible(guard, PAGE_SIZE, false));
        if host > PAGE {
            assert!(!m.directly_accessible(0, PAGE_SIZE, true));
        }
        m.protect(guard, PAGE, RW).unwrap();
        assert!(m.directly_accessible(0, PAGE_SIZE, true));
        assert!(m.directly_accessible(guard, PAGE_SIZE, true));

        // Unmapping and recommitting a neighbor subpage also restores direct access.
        m.unmap(guard, PAGE).unwrap();
        if host > PAGE {
            assert!(!m.directly_accessible(0, PAGE_SIZE, true));
        }
        m.map_zeroed(guard, PAGE, RW).unwrap();
        assert!(m.directly_accessible(0, host as usize, true));
    }

    // spec: A64-AMD64-2
    #[test]
    fn tlb_external_tag_deduplicates_invalidates_and_guards_read_write_fast_paths() {
        let wo = Permissions {
            read: false,
            write: true,
            execute: false,
        };
        let rwx = Permissions {
            execute: true,
            ..RW
        };
        let mut m = GuestAddressSpace::new(8);
        let p0 = BASE;
        let p1 = BASE + PAGE * TLB_LEN as u64; // congruent with p0 in the 2-way set
        let high = !PAGE_MASK;
        let n = (p0 >> 12) as usize & (TLB_LEN - 1);

        // Private RW pages enter both TLB tables untagged and serve O(1) read/write.
        m.map_zeroed(p0, PAGE, rwx).unwrap();
        m.map_zeroed(p1, PAGE, RW).unwrap();
        m.map_zeroed(high, PAGE, RW).unwrap();
        assert_eq!(m.external_mapped, 0);
        assert_eq!(m.write_only_pages, 0);
        assert_eq!(m.tlb.write[n][0][0], p1 >> 12);
        assert_eq!(m.tlb.write[n][1][0], p0 >> 12);

        // Writes and reads hit both way 0 (p1) and way 1 (p0), plus high-half u64::MAX.
        m.write(p0 + 16, &[1, 2, 3, 4]).unwrap();
        m.write(p1 + 32, &[5, 6, 7, 8]).unwrap();
        m.write(u64::MAX, &[0xab]).unwrap();
        let mut buf = [0u8; 4];
        m.read(p0 + 16, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
        m.read(p1 + 32, &mut buf).unwrap();
        assert_eq!(buf, [5, 6, 7, 8]);
        let mut hi_byte = [0u8; 1];
        m.read(u64::MAX, &mut hi_byte).unwrap();
        assert_eq!(hi_byte, [0xab]);

        // Non-canonical and unmapped addresses never false-hit the TLB fast path.
        assert_eq!(
            m.read(LOW_END + 1, &mut hi_byte),
            Err(MemoryError::NonCanonical(LOW_END + 1))
        );
        assert_eq!(
            m.write(LOW_END + 1, &[1]),
            Err(MemoryError::NonCanonical(LOW_END + 1))
        );
        assert_eq!(
            m.read(BASE + PAGE, &mut hi_byte),
            Err(MemoryError::Unmapped(BASE + PAGE))
        );
        assert_eq!(
            m.write(BASE + PAGE, &[1]),
            Err(MemoryError::Unmapped(BASE + PAGE))
        );

        // Direct NativeTlb::fill deduplicates tagged vs untagged slots and invalidates cleanly.
        NativeTlb::fill(&mut m.tlb.write[n], [(p1 >> 12) | TLB_EXTERNAL_TAG, 0x100]);
        assert_eq!(m.tlb.write[n][0][0], (p1 >> 12) | TLB_EXTERNAL_TAG);
        assert_eq!(m.tlb.write[n][1][0], p0 >> 12);
        NativeTlb::fill(&mut m.tlb.write[n], [p1 >> 12, 0x200]);
        assert_eq!(m.tlb.write[n][0][0], p1 >> 12);
        assert_eq!(m.tlb.write[n][1][0], p0 >> 12);
        NativeTlb::fill(&mut m.tlb.write[n], [(p1 >> 12) | TLB_EXTERNAL_TAG, 0x300]);
        m.tlb.invalidate(p1 >> 12);
        assert_eq!(m.tlb.write[n][0][0], p0 >> 12);
        assert_eq!(m.tlb.write[n][1], INVALID);
        m.fill_tlb(p1);

        // Write-only page updates write_only_pages: write succeeds via TLB, read fails.
        m.protect(p0, PAGE, wo).unwrap();
        assert_eq!(m.write_only_pages, 1);
        m.fill_tlb(p0);
        assert_eq!(m.tlb.write[n][0][0], p0 >> 12);
        assert_ne!(m.tlb.read[n][0][0], p0 >> 12);
        m.write(p0 + 16, &[9, 10, 11, 12]).unwrap();
        assert_eq!(
            m.read(p0 + 16, &mut buf),
            Err(MemoryError::PermissionDenied {
                address: p0 + 16,
                access: Access::Read,
            })
        );
        // Restoring RO clears write_only_pages; read hits tlb.read, write fails.
        m.protect(p0, PAGE, RO).unwrap();
        assert_eq!(m.write_only_pages, 0);
        m.fill_tlb(p0);
        assert_eq!(m.tlb.read[n][0][0], p0 >> 12);
        m.read(p0 + 16, &mut buf).unwrap();
        assert_eq!(buf, [9, 10, 11, 12]);
        assert_eq!(
            m.write(p0 + 16, &[0]),
            Err(MemoryError::PermissionDenied {
                address: p0 + 16,
                access: Access::Write,
            })
        );

        // Watched code page is excluded from tlb.write so writes retire code.
        m.protect(p0, PAGE, rwx).unwrap();
        m.fill_tlb(p0);
        assert_eq!(m.tlb.write[n][0][0], p0 >> 12);
        m.watch_code(p0, 8);
        assert_ne!(m.tlb.write[n][0][0], p0 >> 12);
        assert_ne!(m.tlb.write[n][1][0], p0 >> 12);
        let cg = m.code_generation();
        m.write(p0, &[0xcc]).unwrap();
        assert!(m.code_generation() > cg);
        assert!(m.take_dirty_code_pages().contains(&p0));
        m.clear_code_watches();

        // Witness active bypasses TLB fast path so stores are tracked.
        m.fill_tlb(p1);
        m.watch_state();
        m.write(p1 + 32, &[0x55]).unwrap();
        assert_eq!(m.state_returned(), Some(false));
        m.write(p1 + 32, &[5]).unwrap();
        assert_eq!(m.state_returned(), Some(true));
        m.forget_state();

        m.protect(p1, PAGE, wo).unwrap();
        assert_eq!(m.write_only_pages, 1);
        m.unmap(p1, PAGE).unwrap();
        assert_eq!(m.write_only_pages, 0);
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn external_pages_tag_write_tlb_and_alias_write_warms_fast_path() {
        let host = crate::virtual_memory::host_page_size().unwrap() as u64;
        let mut m = GuestAddressSpace::with_aperture(32, GuestVa(0), CHUNK).unwrap();
        let alias = 0u64;
        let shared = host;
        let cow = 2 * host;
        let dev = 3 * host;

        // Direct Alias page starts outside TLB; first write populates untagged tlb.write.
        m.map_zeroed(alias, host, RW).unwrap();
        let alias_n = (alias >> 12) as usize & (TLB_LEN - 1);
        assert_eq!(m.tlb.write[alias_n], [INVALID; 2]);
        m.write(alias + 8, &[1, 2, 3, 4]).unwrap();
        assert_eq!(m.tlb.write[alias_n][0][0], alias >> 12);
        let mut out = [0u8; 4];
        m.read(alias + 8, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4]);

        // Shared page gets TLB_EXTERNAL_TAG in tlb.write, untagged in tlb.read.
        let shared_alloc = m.map_shared_allocation(shared, PAGE, RW).unwrap();
        assert_eq!(m.external_mapped, 1);
        let shared_n = (shared >> 12) as usize & (TLB_LEN - 1);
        assert_eq!(m.tlb.read[shared_n][0][0], shared >> 12);
        assert_eq!(
            m.tlb.write[shared_n][0][0],
            (shared >> 12) | TLB_EXTERNAL_TAG
        );
        m.write(shared + 4, &[0xaa, 0xbb]).unwrap();
        assert_eq!(shared_alloc.load_u8(4), 0xaa);
        assert_eq!(shared_alloc.load_u8(5), 0xbb);
        shared_alloc.store_u8(4, 0x42);
        let mut two = [0u8; 2];
        m.read(shared + 4, &mut two).unwrap();
        assert_eq!(two, [0x42, 0xbb]);

        // Copy-on-write page stays out of tlb.write; write detaches and decrements external_mapped.
        let (_, cow_storage) = file_storage("tlb-cow", true);
        m.map_copy_on_write(cow, PAGE, RW, cow_storage).unwrap();
        assert_eq!(m.external_mapped, 2);
        let cow_n = (cow >> 12) as usize & (TLB_LEN - 1);
        assert_eq!(m.tlb.read[cow_n][0][0], cow >> 12);
        assert_eq!(m.tlb.write[cow_n], [INVALID; 2]);
        m.write(cow, &[0x77]).unwrap();
        assert_eq!(m.external_mapped, 1);
        m.write(cow + 1, &[0x88]).unwrap();
        assert_eq!(m.tlb.write[cow_n][0][0], cow >> 12);
        m.read(cow, &mut two).unwrap();
        assert_eq!(two, [0x77, 0x88]);

        // Device page gets TLB_EXTERNAL_TAG in tlb.write and survives detach_shared.
        let mut backing = vec![0u64; PAGE_SIZE / 8].into_boxed_slice();
        let slice = NonNull::slice_from_raw_parts(
            NonNull::new(backing.as_mut_ptr()).unwrap().cast::<u8>(),
            PAGE_SIZE,
        );
        // SAFETY: backing outlives `m` and is not accessed concurrently.
        unsafe { m.map_device(dev, RW, slice, Box::new(())) }.unwrap();
        assert_eq!(m.external_mapped, 2);
        let dev_n = (dev >> 12) as usize & (TLB_LEN - 1);
        assert_eq!(m.tlb.read[dev_n][0][0], dev >> 12);
        assert_eq!(m.tlb.write[dev_n][0][0], (dev >> 12) | TLB_EXTERNAL_TAG);
        m.write(dev, &[0x11, 0x22]).unwrap();
        m.read(dev, &mut two).unwrap();
        assert_eq!(two, [0x11, 0x22]);

        // detach_shared decrements external_mapped for Shared, not for Device.
        m.detach_shared(shared, PAGE).unwrap();
        assert_eq!(m.external_mapped, 1);
        m.detach_shared(dev, PAGE).unwrap();
        assert_eq!(m.external_mapped, 1);

        // Unmapping device clears tagged TLB slot and drops external_mapped to 0.
        m.unmap(dev, PAGE).unwrap();
        assert_eq!(m.external_mapped, 0);
        assert_eq!(m.tlb.write[dev_n], [INVALID; 2]);
        drop(m);
        drop(backing);
    }

    // spec: A64-AMD64-2
    #[cfg(unix)]
    #[test]
    fn unlock_ring_tracks_only_granule_upgrades_and_reports_overflow() {
        let mut m = GuestAddressSpace::with_aperture(64, GuestVa(0), CHUNK).unwrap();
        let mut buf = [(0u64, 0u64); UNLOCK_RING_LEN];
        let g0 = m.mapping_unlock_generation();
        assert_eq!(m.unlocked_ranges_since(g0, &mut buf), Some(0));

        // Mapping NONE does not unlock any granule.
        m.map_zeroed(0x1000, PAGE, Permissions::default()).unwrap();
        assert_eq!(m.mapping_unlock_generation(), g0);

        // Upgrading NONE -> RW unlocks the enclosing 16 KiB (or host) granule.
        m.protect(0x1000, PAGE, RW).unwrap();
        let g1 = m.mapping_unlock_generation();
        assert_eq!(g1, g0 + 1);
        assert_eq!(m.unlocked_ranges_since(g0, &mut buf), Some(1));
        assert_eq!(buf[0].0, 0);
        assert!(buf[0].1 >= 0x3fff);

        // Downgrading RW -> RO -> NONE and unmapping never advance unlock generation.
        m.protect(0x1000, PAGE, RO).unwrap();
        m.protect(0x1000, PAGE, Permissions::default()).unwrap();
        m.unmap(0x1000, PAGE).unwrap();
        assert_eq!(m.mapping_unlock_generation(), g1);

        // Mapping RW directly unlocks and aligns to at least 16 KiB.
        m.map_zeroed(0x5000, PAGE, RW).unwrap();
        let g2 = m.mapping_unlock_generation();
        assert_eq!(g2, g1 + 1);
        assert_eq!(m.unlocked_ranges_since(g1, &mut buf), Some(1));
        assert!(buf[0].0 <= 0x4000 && buf[0].1 >= 0x7fff);

        // Overflowing the 16-entry ring returns None so callers perform a full scan.
        for _ in 0..(UNLOCK_RING_LEN + 1) {
            m.protect(0x5000, PAGE, Permissions::default()).unwrap();
            m.protect(0x5000, PAGE, RW).unwrap();
        }
        assert_eq!(m.unlocked_ranges_since(g2, &mut buf), None);
    }
}
