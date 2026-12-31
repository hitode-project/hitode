//! Device storage has two independent OS views. Host accesses use aligned word atomics
//! through the writable view; callbacks can only load the read-only alias.
//! Read-only file storage also supplies retained input to serial host libraries.
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

// SAFETY contract for both helpers: the touched words lie in live OS mappings,
// rounded to host pages, including padding around the logical range. All Rust
// accessors use aligned AtomicU32, even single-byte callbacks and edge stores:
// overlapping mixed-width atomic reads/writes would be undefined behavior.
// Edges extract bytes or update masked lanes with a word RMW, preserving their
// neighbours. Release stores publish prior writes to an acquiring reader. No
// Rust reference to shared bytes is formed. Guest machine code and external
// mappings follow the OS shared-memory contract, outside Rust's access model.
#[inline]
pub(crate) unsafe fn atomic_copy(mut source: *const u8, mut out: &mut [u8]) {
    let edge = source as usize % 4;
    if edge != 0 && !out.is_empty() {
        let count = (4 - edge).min(out.len());
        // SAFETY: caller supplies the live, padded mapping described above.
        let value = unsafe { (&*source.sub(edge).cast::<AtomicU32>()).load(Ordering::Acquire) };
        copy_edge(value, edge, &mut out[..count]);
        source = unsafe { source.add(count) };
        out = &mut out[count..];
    }
    while out.len() >= 4 {
        // SAFETY: aligned shared word; caller output is ordinary, disjoint memory.
        unsafe {
            let value = (&*source.cast::<AtomicU32>()).load(Ordering::Acquire);
            out.as_mut_ptr().cast::<u32>().write_unaligned(value);
            source = source.add(4);
        }
        out = &mut out[4..];
    }
    if !out.is_empty() {
        // SAFETY: the final aligned word lies in the mapping's host-page padding.
        let value = unsafe { (&*source.cast::<AtomicU32>()).load(Ordering::Acquire) };
        copy_edge(value, 0, out);
    }
}

#[inline]
pub(crate) unsafe fn atomic_equals(mut source: *const u8, mut expected: &[u8]) -> bool {
    let edge = source as usize % 4;
    if edge != 0 && !expected.is_empty() {
        let count = (4 - edge).min(expected.len());
        // SAFETY: caller supplies the live, padded mapping described above.
        let value = unsafe { (&*source.sub(edge).cast::<AtomicU32>()).load(Ordering::Relaxed) };
        let bytes = value.to_ne_bytes();
        if bytes[edge..edge + count] != expected[..count] {
            return false;
        }
        source = unsafe { source.add(count) };
        expected = &expected[count..];
    }
    while expected.len() >= 4 {
        // SAFETY: aligned shared word; caller slice is ordinary, disjoint memory.
        let value = unsafe { (&*source.cast::<AtomicU32>()).load(Ordering::Relaxed) };
        let want = u32::from_ne_bytes(expected[..4].try_into().unwrap());
        if value != want {
            return false;
        }
        source = unsafe { source.add(4) };
        expected = &expected[4..];
    }
    if !expected.is_empty() {
        // SAFETY: the final aligned word lies in the mapping's host-page padding.
        let value = unsafe { (&*source.cast::<AtomicU32>()).load(Ordering::Relaxed) };
        let bytes = value.to_ne_bytes();
        if bytes[..expected.len()] != *expected {
            return false;
        }
    }
    true
}

#[inline]
fn copy_edge(value: u32, edge: usize, out: &mut [u8]) {
    let bytes = value.to_ne_bytes();
    out[0] = bytes[edge];
    if out.len() > 1 {
        out[1] = bytes[edge + 1];
    }
    if out.len() > 2 {
        out[2] = bytes[edge + 2];
    }
}

pub(crate) unsafe fn atomic_store(mut destination: *mut u8, mut input: &[u8]) {
    while !input.is_empty() {
        let edge = destination as usize % 4;
        let count = (4 - edge).min(input.len());
        // SAFETY: caller supplies the writable, padded mapping described above.
        let atom = unsafe { &*destination.sub(edge).cast::<AtomicU32>() };
        if count == 4 {
            atom.store(
                u32::from_ne_bytes(input[..4].try_into().unwrap()),
                Ordering::Release,
            );
        } else {
            let _ = atom.try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                let mut bytes = old.to_ne_bytes();
                bytes[edge..edge + count].copy_from_slice(&input[..count]);
                Some(u32::from_ne_bytes(bytes))
            });
        }
        destination = unsafe { destination.add(count) };
        input = &input[count..];
    }
}

/// Update an operand contained in one aligned shared word.
pub(crate) unsafe fn atomic_update(
    destination: *mut u8,
    width: usize,
    mut update: impl FnMut(u32) -> u32,
) {
    let edge = destination as usize % 4;
    let shift = edge * 8;
    let mask = u32::MAX >> (32 - width * 8);
    // SAFETY: as for atomic_store; the operand is within this word.
    let atom = unsafe { &*destination.sub(edge).cast::<AtomicU32>() };
    let _ = atom.try_update(Ordering::SeqCst, Ordering::Relaxed, |word| {
        let value = update((word >> shift) & mask) & mask;
        Some((word & !(mask << shift)) | (value << shift))
    });
}

pub type FileIdentity = (libc::dev_t, libc::ino_t);
pub(crate) type FilePageIdentity = (FileIdentity, u64);

#[cfg(unix)]
pub fn file_identity(fd: std::os::fd::BorrowedFd<'_>) -> Result<FileIdentity, String> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat initializes stat on success and does not retain its pointer.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: fstat succeeded above.
    let stat = unsafe { stat.assume_init() };
    Ok((stat.st_dev, stat.st_ino))
}

pub struct SharedAllocation {
    mapping: os::Mapping,
    len: usize,
    /// Host stores are allowed; a read-only file view refuses them.
    writable: bool,
    file: Option<(FileIdentity, u64)>,
}

/// A retained read-only file range for serial host libraries. Its mapping
/// survives guest decommit, unmap and protection changes.
pub struct ReadOnlyFileView {
    storage: Arc<SharedAllocation>,
    offset: usize,
}

impl ReadOnlyFileView {
    pub(crate) fn same_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.storage, &other.storage) && self.offset == other.offset
    }

    /// Raw input for a host library; no Rust slice aliases shared file bytes.
    pub fn as_ptr(&self) -> *const u8 {
        // SAFETY: construction checked the range and retains its allocation.
        unsafe { self.storage.mapping.read.as_ptr().add(self.offset) }
    }
}

impl crate::backend::CounterStorage for Arc<SharedAllocation> {
    fn load(&self, offset: usize) -> u32 {
        let mut bytes = [0; 4];
        crate::backend::SharedReadView::copy_into(self.as_ref(), offset, &mut bytes);
        u32::from_le_bytes(bytes)
    }
    fn store(&self, offset: usize, value: u32) {
        self.store_bytes(offset, &value.to_le_bytes());
    }
}

// SAFETY: mapping ownership and addresses are immutable. Writable storage
// exposes only aligned word atomics; retained raw host input requires read-only storage.
// No ordinary shared Rust slice is produced.
unsafe impl Send for SharedAllocation {}
unsafe impl Sync for SharedAllocation {}

impl SharedAllocation {
    pub fn new(len: usize) -> Result<Arc<Self>, String> {
        if len == 0 {
            return Err("shared PCM length must be nonzero".into());
        }
        Ok(Arc::new(Self {
            mapping: os::Mapping::new(len)?,
            len,
            writable: true,
            file: None,
        }))
    }

    /// `len` bytes of the file `fd` from `offset`, shared with every other
    /// mapping of the file, such as another process's or the in-process
    /// Wine server's.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    pub fn map_file(
        fd: std::os::fd::BorrowedFd<'_>,
        offset: u64,
        len: usize,
        writable: bool,
    ) -> Result<Arc<Self>, String> {
        if len == 0 {
            return Err("shared file view length must be nonzero".into());
        }
        Ok(Arc::new(Self {
            mapping: os::Mapping::file(fd, offset, len, writable)?,
            len,
            writable,
            file: Some((file_identity(fd)?, offset)),
        }))
    }

    pub(crate) fn file_page(&self, offset: usize) -> Option<FilePageIdentity> {
        self.file.map(|(file, base)| (file, base + offset as u64))
    }

    pub(crate) fn read_only_view(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
    ) -> Option<ReadOnlyFileView> {
        if self.writable || offset.checked_add(len)? > self.len {
            return None;
        }
        Some(ReadOnlyFileView {
            storage: self.clone(),
            offset,
        })
    }

    /// Whether host stores may reach the storage.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// Guest machine code accesses this OS mapping without forming Rust
    /// references. Mapped pages retain the allocation throughout execution.
    pub(crate) fn native_ptr(&self) -> *mut u8 {
        self.mapping.write.as_ptr()
    }

    pub(crate) fn update_word(&self, offset: usize, width: usize, update: impl FnMut(u32) -> u32) {
        // SAFETY: Memory supplies a checked, writable span in one shared word.
        unsafe { atomic_update(self.mapping.write.as_ptr().add(offset), width, update) };
    }

    /// The host pages of the storage's own writable (or, for a read-only
    /// view, readable) mapping that hold `len` bytes from `offset`, when
    /// they start a host page `page` bytes long: mapping them elsewhere
    /// shares the bytes.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    pub(crate) fn host_pages(&self, offset: usize, len: usize, page: usize) -> Option<NonNull<u8>> {
        if offset.checked_add(len)? > self.len.next_multiple_of(page) {
            return None;
        }
        self.mapping.write.host_pages(offset, len, page)
    }

    pub fn load_u8(&self, index: usize) -> u8 {
        if index >= self.len {
            return 0;
        }
        let mut byte = [0];
        // SAFETY: index is in the live, host-page-rounded allocation.
        unsafe { atomic_copy(self.mapping.read.as_ptr().add(index), &mut byte) };
        byte[0]
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn store_u8(&self, index: usize, value: u8) {
        self.store_bytes(index, &[value]);
    }

    pub fn store_bytes(&self, offset: usize, input: &[u8]) {
        assert!(self.writable, "store to a read-only shared view");
        assert!(
            offset
                .checked_add(input.len())
                .is_some_and(|end| end <= self.len)
        );
        // SAFETY: checked logical range in the writable, padded OS view.
        unsafe { atomic_store(self.mapping.write.as_ptr().add(offset), input) };
    }

    /// Compare `expected` against the live read-only view without copying.
    pub fn equals_bytes(&self, offset: usize, expected: &[u8]) -> bool {
        if !offset
            .checked_add(expected.len())
            .is_some_and(|end| end <= self.len)
        {
            return false;
        }
        if expected.is_empty() {
            return true;
        }
        // SAFETY: checked logical range in the live, padded read-only OS view.
        let equal = unsafe { atomic_equals(self.mapping.read.as_ptr().add(offset), expected) };
        std::sync::atomic::fence(Ordering::Acquire);
        equal
    }
}

impl crate::backend::SharedReadView for SharedAllocation {
    fn len(&self) -> usize {
        self.len
    }
    fn load_u8(&self, index: usize) -> u8 {
        self.load_u8(index)
    }
    fn copy_into(&self, offset: usize, destination: &mut [u8]) {
        let count = self.len.saturating_sub(offset).min(destination.len());
        if count != 0 {
            // SAFETY: checked range in the live, padded read-only OS view.
            unsafe {
                atomic_copy(
                    self.mapping.read.as_ptr().add(offset),
                    &mut destination[..count],
                )
            };
        }
        destination[count..].fill(0);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use crate::dual_view::create_backing;

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
mod os {
    use super::*;
    use crate::dual_view::Backing;
    #[cfg(test)]
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub(super) struct Mapping {
        pub read: View,
        pub write: View,
    }

    pub(super) struct View {
        ptr: NonNull<u8>,
        len: usize,
        /// Where the logical bytes start in the host-page-aligned mapping.
        skip: usize,
    }

    fn host_page() -> Result<usize, String> {
        // SAFETY: sysconf only queries the running host.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(page)
            .ok()
            .filter(|&page| page != 0)
            .ok_or_else(|| format!("query host page size: {page}"))
    }

    /// Each view owns an independent mapping of the same backing object. The
    /// descriptor is closed after construction; the mappings retain the object.
    impl Mapping {
        pub fn new(len: usize) -> Result<Self, String> {
            // Hosts may have 16 KiB pages; guest pages remain 4 KiB.
            let len = mapping_len(len, host_page()?)?;
            let backing = Backing::new(c"adv-pcm", len)?;
            let write = View::new(&backing, len, libc::PROT_READ | libc::PROT_WRITE)?;
            let read = View::new(&backing, len, libc::PROT_READ)?;
            // OwnedFd closes here. On errors it also closes, and View drops any
            // completed mapping if creating the second view failed.
            Ok(Self { read, write })
        }

        /// Two views of `len` bytes of `fd` from `offset`; the write view
        /// is read-only unless `writable`. The views start at the host page
        /// that holds `offset`.
        pub fn file(
            fd: std::os::fd::BorrowedFd<'_>,
            offset: u64,
            len: usize,
            writable: bool,
        ) -> Result<Self, String> {
            use std::os::fd::AsRawFd;
            let page = host_page()?;
            let skip = (offset % page as u64) as usize;
            let span = mapping_len(
                len.checked_add(skip).ok_or("shared file view overflow")?,
                page,
            )?;
            let start = libc::off_t::try_from(offset - skip as u64)
                .map_err(|_| "shared file view offset overflow")?;
            let view = |protection| {
                // SAFETY: a fresh shared mapping at an address the host picks,
                // owned by the View until its Drop.
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        span,
                        protection,
                        libc::MAP_SHARED,
                        fd.as_raw_fd(),
                        start,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    return Err(format!(
                        "map shared file view: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                Ok(View {
                    ptr: NonNull::new(ptr.cast()).ok_or("map shared file view: null")?,
                    len: span,
                    skip,
                })
            };
            let write = view(if writable {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                libc::PROT_READ
            })?;
            let read = view(libc::PROT_READ)?;
            Ok(Self { read, write })
        }
    }

    fn mapping_len(len: usize, page: usize) -> Result<usize, String> {
        if len == 0 || page == 0 {
            return Err("shared PCM length and host page size must be nonzero".into());
        }
        let len = len
            .checked_add(page - 1)
            .ok_or("shared PCM host page rounding overflow")?
            / page
            * page;
        if len > isize::MAX as usize {
            return Err("shared PCM mapping exceeds pointer offset limits".into());
        }
        Ok(len)
    }

    impl View {
        fn new(backing: &Backing, len: usize, protection: i32) -> Result<Self, String> {
            // SAFETY: independent view, owned by this View until its Drop.
            let ptr = unsafe { backing.map(None, protection)? };
            Ok(Self { ptr, len, skip: 0 })
        }

        pub(super) fn as_ptr(&self) -> *mut u8 {
            // SAFETY: skip lies inside the mapping.
            unsafe { self.ptr.as_ptr().add(self.skip) }
        }

        /// Where `len` bytes from logical `offset` lie in this view, when
        /// they start a host page `page` bytes long and stay inside it.
        pub(super) fn host_pages(
            &self,
            offset: usize,
            len: usize,
            page: usize,
        ) -> Option<NonNull<u8>> {
            let at = self.skip.checked_add(offset)?;
            (at.is_multiple_of(page) && at.checked_add(len)? <= self.len)
                // SAFETY: checked to lie inside the mapping.
                .then(|| unsafe { self.ptr.add(at) })
        }
    }

    impl Drop for View {
        fn drop(&mut self) {
            // SAFETY: this view uniquely owns its whole host-page-rounded range.
            // Arc retains both aliases until every guest/callback owner is gone.
            unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn host_page_rounding_handles_small_allocations_and_rejects_overflow() {
            for page in [4096, 16384] {
                assert_eq!(mapping_len(1, page).unwrap(), page);
                assert_eq!(mapping_len(4096, page).unwrap(), page);
                assert_eq!(mapping_len(page, page).unwrap(), page);
                assert_eq!(mapping_len(page + 1, page).unwrap(), page * 2);
            }
            assert!(mapping_len(0, 4096).is_err());
            assert!(mapping_len(4096, 0).is_err());
            assert!(mapping_len(usize::MAX, 4096).is_err());
            assert!(mapping_len(isize::MAX as usize, 4096).is_err());
            assert!(SharedAllocation::new(0).is_err());
        }

        // spec: A64-MEM-12
        #[test]
        fn callback_alias_is_os_read_only_and_reads_the_same_physical_bytes() {
            let storage = SharedAllocation::new(8192).unwrap();
            assert_ne!(
                storage.mapping.read.as_ptr(),
                storage.mapping.write.as_ptr()
            );
            storage.store_u8(0, 0x91);
            storage.store_u8(8191, 0x37);
            assert_eq!(storage.load_u8(0), 0x91);
            assert_eq!(storage.load_u8(8191), 0x37);
            assert_eq!(storage.load_u8(8192), 0);

            let mut pipe = [-1; 2];
            // SAFETY: output storage contains room for both returned descriptors.
            assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
            // SAFETY: successful pipe returned fresh, independently owned fds.
            let input = unsafe { OwnedFd::from_raw_fd(pipe[0]) };
            let output = unsafe { OwnedFd::from_raw_fd(pipe[1]) };
            let byte = [0xa5u8];
            // SAFETY: the source is a live byte. This does not touch shared data.
            assert_eq!(
                unsafe { libc::write(output.as_raw_fd(), byte.as_ptr().cast(), byte.len()) },
                1
            );
            // A kernel copy validates the destination mapping and returns EFAULT
            // for the RO alias. No illegal user-space store or signal handler is
            // involved, and the test runner process cannot be faulted by the probe.
            // SAFETY: both fd and mapping are live; the OS rejects the RO write.
            assert_eq!(
                unsafe { libc::read(input.as_raw_fd(), storage.mapping.read.as_ptr().cast(), 1) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EFAULT)
            );
            assert_eq!(storage.load_u8(0), 0x91);
        }

        #[test]
        fn rounded_backing_is_zeroed_and_keeps_the_logical_read_bounds() {
            // SAFETY: query only; Mapping::new validates the same runtime value.
            let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
            assert_ne!(page, 0);
            for len in [1, 4096, page, page + 1] {
                let storage = SharedAllocation::new(len).unwrap();
                let rounded = mapping_len(len, page).unwrap();
                assert_eq!(storage.mapping.read.len, rounded);
                assert_eq!(storage.mapping.write.len, rounded);
                assert_eq!(storage.mapping.read.as_ptr() as usize % page, 0);
                assert_eq!(storage.mapping.write.as_ptr() as usize % page, 0);
                let mut initial = vec![0xa5; len];
                crate::backend::SharedReadView::copy_into(&*storage, 0, &mut initial);
                assert_eq!(initial, vec![0; len]);
                storage.store_u8(len - 1, 0x37);
                assert_eq!(storage.load_u8(len - 1), 0x37);
                if len < rounded {
                    // SAFETY: padding is backed by both live OS mappings.
                    unsafe {
                        atomic_store(storage.mapping.write.as_ptr().add(len), &[0xa5]);
                        let mut padding = [0];
                        atomic_copy(storage.mapping.read.as_ptr().add(len), &mut padding);
                        assert_eq!(padding, [0xa5]);
                    }
                }
                assert_eq!(storage.load_u8(len), 0);
                let mut tail = [0xa5; 4];
                crate::backend::SharedReadView::copy_into(&*storage, len - 1, &mut tail);
                assert_eq!(tail, [0x37, 0, 0, 0]);
                crate::backend::SharedReadView::copy_into(&*storage, usize::MAX, &mut tail);
                assert_eq!(tail, [0; 4]);
            }
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
mod os {
    use super::*;
    pub(super) struct Mapping {
        pub read: NonNull<u8>,
        pub write: NonNull<u8>,
    }
    impl Mapping {
        pub fn new(_: usize) -> Result<Self, String> {
            Err("shared PCM OS aliases are unsupported on this platform".into())
        }
    }
}
