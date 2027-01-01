//! Architecture-neutral guest memory access over 64-bit guest addresses.
//!
//! Host services and drivers access both x86-32 ([`Guest32`]) and AMD64
//! ([`crate::amd64::SparseMemory`]) guest address spaces through [`GuestMem`]
//! without widening the x86-32 [`Guest`] execution backend trait.

use crate::amd64::{Access, GuestAddressSpace, MemoryError};
use crate::backend::{Guest, MemFault, Prot};
use thiserror::Error;

/// A guest memory access fault with a full 64-bit guest address and length.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("guest memory fault at {addr:#018x} (+{len})")]
pub struct MemFault64 {
    pub addr: u64,
    pub len: u64,
}

impl MemFault64 {
    /// Convert an AMD64 [`MemoryError`] into a [`MemFault64`], preserving the
    /// exact faulting address when the error reports one.
    pub fn from_memory_error(addr: u64, len: u64, error: MemoryError) -> Self {
        let fault_addr = match error {
            MemoryError::Unmapped(at)
            | MemoryError::AlreadyMapped(at)
            | MemoryError::NonCanonical(at)
            | MemoryError::PermissionDenied { address: at, .. } => at,
            MemoryError::InvalidPageRange
            | MemoryError::AddressOverflow
            | MemoryError::PageLimit
            | MemoryError::HostMapping => addr,
        };
        Self {
            addr: fault_addr,
            len,
        }
    }
}

impl From<MemFault> for MemFault64 {
    fn from(fault: MemFault) -> Self {
        Self {
            addr: u64::from(fault.addr),
            len: u64::from(fault.len),
        }
    }
}

/// Architecture-neutral guest memory interface implemented for both x86-32
/// ([`Guest32`]) and AMD64 ([`GuestAddressSpace`]).
pub trait GuestMem {
    /// Guest pointer width in bytes: `4` for x86-32, `8` for AMD64.
    fn ptr_width(&self) -> u8;

    /// Read `out.len()` bytes starting at `addr`.
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemFault64>;

    /// Write `data` starting at `addr`.
    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault64>;

    /// Whether the entire range `[addr, addr + len)` is mapped and satisfies `prot`.
    fn accessible(&self, addr: u64, len: usize, prot: Prot) -> bool;

    /// Overlap-safe copy of `len` bytes from `src` to `dst`.
    fn copy(&mut self, src: u64, dst: u64, len: usize) -> Result<(), MemFault64>;

    /// Fill `len` bytes starting at `addr` with `byte`, leaving memory
    /// unchanged if any byte in the range is not writable.
    fn fill(&mut self, addr: u64, byte: u8, len: usize) -> Result<(), MemFault64>;

    /// Optional zero-copy read borrow of contiguous ordinary guest bytes.
    fn shared_bytes(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let _ = (addr, len);
        None
    }

    /// Optional zero-copy mutable borrow of contiguous ordinary, writable,
    /// non-code-watched guest bytes.
    fn writable_bytes(&mut self, addr: u64, len: usize) -> Option<&mut [u8]> {
        let _ = (addr, len);
        None
    }
}

/// Convenience typed accessors over [`GuestMem`].
pub trait GuestMemExt: GuestMem {
    fn read_u8(&self, addr: u64) -> Result<u8, MemFault64> {
        let mut buf = [0; 1];
        self.read(addr, &mut buf)?;
        Ok(buf[0])
    }

    fn read_u16(&self, addr: u64) -> Result<u16, MemFault64> {
        let mut buf = [0; 2];
        self.read(addr, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    fn read_u32(&self, addr: u64) -> Result<u32, MemFault64> {
        let mut buf = [0; 4];
        self.read(addr, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    fn read_u64(&self, addr: u64) -> Result<u64, MemFault64> {
        let mut buf = [0; 8];
        self.read(addr, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn read_ptr(&self, addr: u64) -> Result<u64, MemFault64> {
        if self.ptr_width() == 8 {
            self.read_u64(addr)
        } else {
            self.read_u32(addr).map(u64::from)
        }
    }

    fn write_u8(&mut self, addr: u64, value: u8) -> Result<(), MemFault64> {
        self.write(addr, &[value])
    }

    fn write_u16(&mut self, addr: u64, value: u16) -> Result<(), MemFault64> {
        self.write(addr, &value.to_le_bytes())
    }

    fn write_u32(&mut self, addr: u64, value: u32) -> Result<(), MemFault64> {
        self.write(addr, &value.to_le_bytes())
    }

    fn write_u64(&mut self, addr: u64, value: u64) -> Result<(), MemFault64> {
        self.write(addr, &value.to_le_bytes())
    }

    fn write_ptr(&mut self, addr: u64, value: u64) -> Result<(), MemFault64> {
        if self.ptr_width() == 8 {
            self.write_u64(addr, value)
        } else {
            let narrow = u32::try_from(value).map_err(|_| MemFault64 { addr, len: 4 })?;
            self.write_u32(addr, narrow)
        }
    }

    /// Read a NUL-terminated byte string of at most `max` bytes without
    /// crossing a page boundary into an unmapped page.
    fn read_cstr(&self, addr: u64, max: usize) -> Result<Vec<u8>, MemFault64> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 64];
        while out.len() < max {
            let at = addr
                .checked_add(out.len() as u64)
                .ok_or(MemFault64 { addr, len: 1 })?;
            let n = chunk
                .len()
                .min(0x1000 - (at as usize & 0xfff))
                .min(max - out.len());
            self.read(at, &mut chunk[..n])?;
            if let Some(end) = chunk[..n].iter().position(|&b| b == 0) {
                out.extend_from_slice(&chunk[..end]);
                return Ok(out);
            }
            out.extend_from_slice(&chunk[..n]);
        }
        Ok(out)
    }
}

impl<M: GuestMem + ?Sized> GuestMemExt for M {}

fn narrow_range(addr: u64, len: usize) -> Result<u32, MemFault64> {
    let fault = MemFault64 {
        addr,
        len: len as u64,
    };
    let len64 = u64::try_from(len).map_err(|_| fault)?;
    let end = addr.checked_add(len64).ok_or(fault)?;
    if end > (1u64 << 32) {
        return Err(fault);
    }
    u32::try_from(addr).map_err(|_| fault)
}

/// Zero-cost [`GuestMem`] adapter over an x86-32 [`Guest`] backend.
pub struct Guest32<'a>(pub &'a mut (dyn Guest + 'a));

impl<'a> Guest32<'a> {
    pub fn new(guest: &'a mut (dyn Guest + 'a)) -> Self {
        Self(guest)
    }
}

impl GuestMem for Guest32<'_> {
    fn ptr_width(&self) -> u8 {
        4
    }

    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemFault64> {
        let addr32 = narrow_range(addr, out.len())?;
        self.0.read(addr32, out).map_err(Into::into)
    }

    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault64> {
        let addr32 = narrow_range(addr, data.len())?;
        self.0.write(addr32, data).map_err(Into::into)
    }

    fn accessible(&self, addr: u64, len: usize, prot: Prot) -> bool {
        let Ok(addr32) = narrow_range(addr, len) else {
            return false;
        };
        let Ok(len32) = u32::try_from(len) else {
            return false;
        };
        self.0.accessible(addr32, len32, prot)
    }

    fn copy(&mut self, src: u64, dst: u64, len: usize) -> Result<(), MemFault64> {
        let src32 = narrow_range(src, len)?;
        let dst32 = narrow_range(dst, len)?;
        self.0.copy_memory(src32, dst32, len).map_err(Into::into)
    }

    fn fill(&mut self, addr: u64, byte: u8, len: usize) -> Result<(), MemFault64> {
        let addr32 = narrow_range(addr, len)?;
        self.0.fill_memory(addr32, byte, len).map_err(Into::into)
    }

    fn shared_bytes(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let addr32 = narrow_range(addr, len).ok()?;
        self.0.shared_bytes(addr32, len)
    }

    fn writable_bytes(&mut self, addr: u64, len: usize) -> Option<&mut [u8]> {
        let addr32 = narrow_range(addr, len).ok()?;
        self.0.writable_bytes(addr32, len)
    }
}

impl GuestMem for GuestAddressSpace {
    fn ptr_width(&self) -> u8 {
        8
    }

    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemFault64> {
        GuestAddressSpace::read(self, addr, out)
            .map_err(|e| MemFault64::from_memory_error(addr, out.len() as u64, e))
    }

    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault64> {
        GuestAddressSpace::write(self, addr, data)
            .map_err(|e| MemFault64::from_memory_error(addr, data.len() as u64, e))
    }

    fn accessible(&self, addr: u64, len: usize, prot: Prot) -> bool {
        GuestAddressSpace::accessible(self, addr, len, prot)
    }

    fn copy(&mut self, src: u64, dst: u64, len: usize) -> Result<(), MemFault64> {
        if len == 0 {
            return Ok(());
        }
        let len64 = len as u64;
        self.check(src, len, Access::Read)
            .map_err(|e| MemFault64::from_memory_error(src, len64, e))?;
        self.check(dst, len, Access::Write)
            .map_err(|e| MemFault64::from_memory_error(dst, len64, e))?;
        if src == dst {
            return Ok(());
        }
        let src_end = src.checked_add(len64);
        let dst_end = dst.checked_add(len64);
        let disjoint = src_end.is_some_and(|e| e <= dst) || dst_end.is_some_and(|e| e <= src);
        // Two views of one file can share bytes at disjoint addresses. Those
        // are read in full before the first store.
        if disjoint && len > 65_536 && !self.may_alias(src, dst, len) {
            let mut chunk = [0u8; 65_536];
            let mut offset = 0usize;
            while offset < len {
                let count = (len - offset).min(chunk.len());
                self.read(src + offset as u64, &mut chunk[..count])
                    .map_err(|e| {
                        MemFault64::from_memory_error(src + offset as u64, count as u64, e)
                    })?;
                self.write(dst + offset as u64, &chunk[..count])
                    .map_err(|e| {
                        MemFault64::from_memory_error(dst + offset as u64, count as u64, e)
                    })?;
                offset += count;
            }
            return Ok(());
        }
        let mut bytes = vec![0u8; len];
        self.read(src, &mut bytes)
            .map_err(|e| MemFault64::from_memory_error(src, len64, e))?;
        self.write(dst, &bytes)
            .map_err(|e| MemFault64::from_memory_error(dst, len64, e))
    }

    fn fill(&mut self, addr: u64, byte: u8, len: usize) -> Result<(), MemFault64> {
        if len == 0 {
            return Ok(());
        }
        let len64 = len as u64;
        self.check(addr, len, Access::Write)
            .map_err(|e| MemFault64::from_memory_error(addr, len64, e))?;
        if let Some(slice) = GuestAddressSpace::writable_bytes(self, addr, len) {
            slice.fill(byte);
            return Ok(());
        }
        let chunk = [byte; 4096];
        let mut offset = 0usize;
        while offset < len {
            let count = (len - offset).min(chunk.len());
            self.write(addr + offset as u64, &chunk[..count])
                .map_err(|e| {
                    MemFault64::from_memory_error(addr + offset as u64, count as u64, e)
                })?;
            offset += count;
        }
        Ok(())
    }

    fn shared_bytes(&self, addr: u64, len: usize) -> Option<&[u8]> {
        GuestAddressSpace::shared_bytes(self, addr, len)
    }

    fn writable_bytes(&mut self, addr: u64, len: usize) -> Option<&mut [u8]> {
        GuestAddressSpace::writable_bytes(self, addr, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GuestVa;
    use crate::amd64::{PAGE_SIZE, Permissions, SparseMemory};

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

    #[test]
    fn sparse_memory_guest_mem_supports_high_addresses_and_zero_copy_slices() {
        let mut mem = SparseMemory::new(16);
        let base = 0x1_0000_2000u64;
        mem.map_zeroed(base, 2 * PAGE_SIZE as u64, RW).unwrap();

        assert_eq!(GuestMem::ptr_width(&mem), 8);
        assert!(GuestMem::accessible(&mem, base, 2 * PAGE_SIZE, Prot::RW));
        assert!(!GuestMem::accessible(&mem, base, 2 * PAGE_SIZE, Prot::EXEC));
        assert!(GuestMem::accessible(&mem, base, 2 * PAGE_SIZE, Prot(0)));
        assert!(!GuestMem::accessible(
            &mem,
            base + 2 * PAGE_SIZE as u64,
            1,
            Prot(0)
        ));

        // Single-page private slice is directly borrowable and writable.
        let slice = GuestMem::writable_bytes(&mut mem, base + 16, 8).unwrap();
        slice.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            GuestMem::shared_bytes(&mem, base + 16, 8),
            Some(&[1, 2, 3, 4, 5, 6, 7, 8][..])
        );

        // Cross-page private pages are not contiguous, so slice returns None
        // while read/write/copy/fill still succeed across pages.
        assert!(GuestMem::shared_bytes(&mem, base + PAGE_SIZE as u64 - 2, 4).is_none());
        assert!(GuestMem::writable_bytes(&mut mem, base + PAGE_SIZE as u64 - 2, 4).is_none());

        GuestMem::fill(&mut mem, base + PAGE_SIZE as u64 - 4, 0xaa, 8).unwrap();
        let mut got = [0u8; 8];
        GuestMem::read(&mem, base + PAGE_SIZE as u64 - 4, &mut got).unwrap();
        assert_eq!(got, [0xaa; 8]);

        // Overlapping copy preserves source bytes.
        GuestMem::write(&mut mem, base, b"abcdefgh").unwrap();
        GuestMem::copy(&mut mem, base, base + 2, 6).unwrap();
        let mut moved = [0u8; 8];
        GuestMem::read(&mem, base, &mut moved).unwrap();
        assert_eq!(&moved, b"ababcdef");

        // Code-watched page rejects writable_bytes but allows shared_bytes.
        mem.watch_code(base, 4);
        assert!(GuestMem::writable_bytes(&mut mem, base, 4).is_none());
        assert!(GuestMem::shared_bytes(&mem, base, 4).is_some());

        // Read-only page rejects writable_bytes and fill atomically.
        mem.protect(base + PAGE_SIZE as u64, PAGE_SIZE as u64, RO)
            .unwrap();
        assert!(GuestMem::writable_bytes(&mut mem, base + PAGE_SIZE as u64, 4).is_none());
        assert!(GuestMem::fill(&mut mem, base + PAGE_SIZE as u64 - 2, 0x55, 4).is_err());
        assert_eq!(mem.read_u8(base + PAGE_SIZE as u64 - 2).unwrap(), 0xaa);
    }

    // spec: A64-AMD64-2, WINE-SYS-3
    #[cfg(unix)]
    #[test]
    fn large_copies_between_views_of_one_file_read_their_source_first() {
        use crate::shared_memory::SharedAllocation;
        const VIEW: usize = 192 << 10;
        const SHIFT: usize = 64 << 10;
        const LEN: usize = 128 << 10;
        let pattern: Vec<u8> = (0..VIEW).map(|n| (n / 251 + n) as u8).collect();
        let (one, two, private) = (0x1_0000_0000u64, 0x2_0000_0000u64, 0x3_0000_0000u64);
        for copied in [false, true] {
            let storage = SharedAllocation::new(VIEW).unwrap();
            storage.store_bytes(0, &pattern);
            let mut mem = SparseMemory::new(3 * VIEW / PAGE_SIZE);
            if copied {
                mem.map_copy_on_write(one, VIEW as u64, RW, storage.clone())
            } else {
                mem.map_existing_shared(one, VIEW as u64, RW, storage.clone())
            }
            .unwrap();
            mem.map_existing_shared(two, VIEW as u64, RW, storage)
                .unwrap();
            mem.map_zeroed(private, VIEW as u64, RW).unwrap();
            assert!(mem.may_alias(one, two, LEN));
            assert!(!mem.may_alias(one, private, LEN));
            assert!(!mem.may_alias(private, two, LEN));
            GuestMem::copy(&mut mem, one, two + SHIFT as u64, LEN).unwrap();
            let mut got = vec![0; VIEW];
            mem.read(two, &mut got).unwrap();
            assert!(got[..SHIFT] == pattern[..SHIFT]);
            assert!(got[SHIFT..] == pattern[..LEN]);
            // Without shared bytes the copy still streams.
            GuestMem::copy(&mut mem, two, private, VIEW).unwrap();
            let mut streamed = vec![0; VIEW];
            mem.read(private, &mut streamed).unwrap();
            assert!(streamed == got);
        }
    }

    #[cfg(unix)]
    #[test]
    fn sparse_memory_aperture_coalesces_multi_page_slices_within_chunk() {
        let mut mem = SparseMemory::with_aperture(32, GuestVa(0), 2 << 20).unwrap();
        let base = 0x10_0000u64 - PAGE_SIZE as u64;
        // Two pages inside chunk 0, and two pages straddling chunk 0 -> chunk 1.
        mem.map_zeroed(base - PAGE_SIZE as u64, 3 * PAGE_SIZE as u64, RW)
            .unwrap();

        // Within chunk 0 across two contiguous Alias pages: zero-copy!
        let within = base - PAGE_SIZE as u64 + 100;
        let len = PAGE_SIZE + 200;
        GuestMem::writable_bytes(&mut mem, within, len)
            .unwrap()
            .fill(0x3c);
        let read_back = GuestMem::shared_bytes(&mem, within, len).unwrap();
        assert!(read_back.iter().all(|&b| b == 0x3c));

        // Across the 1 MiB chunk boundary: separate NativeChunks, so None.
        assert!(GuestMem::shared_bytes(&mem, base + PAGE_SIZE as u64 - 4, 8).is_none());
        assert!(GuestMem::writable_bytes(&mut mem, base + PAGE_SIZE as u64 - 4, 8).is_none());

        // Shared pages never expose Rust slices.
        mem.map_shared(0x2000, PAGE_SIZE as u64, RW).unwrap();
        assert!(GuestMem::shared_bytes(&mem, 0x2000, 16).is_none());
        assert!(GuestMem::writable_bytes(&mut mem, 0x2000, 16).is_none());
    }
}
