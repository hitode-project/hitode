//! LLP64 guest values. Pointers, handles and `SIZE_T`-like integers are 64 bits
//! wide; `int`, `long`, `DWORD`, `BOOL` and `HRESULT` stay `u32` or `i32`.
use core::marker::PhantomData;

use adv_cpu::amd64::{GuestAddressSpace, MemoryError};

use super::{GuestPtr, Handle};

/// A 32-bit guest pointer, named for code that handles both widths.
pub type GuestPtr32<T> = GuestPtr<T>;

/// A 64-bit guest pointer.
#[repr(transparent)]
pub struct GuestPtr64<T> {
    address: u64,
    marker: PhantomData<fn() -> T>,
}

impl<T> Copy for GuestPtr64<T> {}
impl<T> Clone for GuestPtr64<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> core::fmt::Debug for GuestPtr64<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "GuestPtr64({:#018x})", self.address)
    }
}
impl<T> PartialEq for GuestPtr64<T> {
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
    }
}
impl<T> Eq for GuestPtr64<T> {}
impl<T> Default for GuestPtr64<T> {
    fn default() -> Self {
        Self::new(0)
    }
}

// SAFETY: a transparent `u64` with a zero-sized marker; zero is the null pointer.
unsafe impl<T> bytemuck::Zeroable for GuestPtr64<T> {}
// SAFETY: as above, every bit pattern is an address and there is no padding.
unsafe impl<T: 'static> bytemuck::Pod for GuestPtr64<T> {}

impl<T> GuestPtr64<T> {
    pub const fn new(address: u64) -> Self {
        Self {
            address,
            marker: PhantomData,
        }
    }
    pub const fn addr(self) -> u64 {
        self.address
    }
    pub const fn is_null(self) -> bool {
        self.address == 0
    }
    pub const fn cast<U>(self) -> GuestPtr64<U> {
        GuestPtr64::new(self.address)
    }
    /// The element `count` places on, unless its address wraps.
    pub fn offset(self, count: u64) -> Option<Self> {
        let length = count.checked_mul(core::mem::size_of::<T>() as u64)?;
        self.address.checked_add(length).map(Self::new)
    }
    /// The same address as a 32-bit pointer, when it lies below 4 GiB.
    pub fn narrow(self) -> Option<GuestPtr32<T>> {
        u32::try_from(self.address).ok().map(GuestPtr::new)
    }
}

impl<T: bytemuck::Pod> GuestPtr64<T> {
    /// Null is never readable, even where a guest has mapped page 0.
    pub fn read(self, space: &GuestAddressSpace) -> Result<T, MemoryError> {
        self.reject_null()?;
        let mut value = T::zeroed();
        space.read(self.address, bytemuck::bytes_of_mut(&mut value))?;
        Ok(value)
    }
    /// A fault writes nothing, even when only part of the value is out of
    /// reach. Null is never writable, even where a guest has mapped page 0.
    pub fn write(self, space: &mut GuestAddressSpace, value: T) -> Result<(), MemoryError> {
        self.reject_null()?;
        space.write(self.address, bytemuck::bytes_of(&value))
    }
    /// An empty access touches no memory, so any address will do.
    fn reject_null(self) -> Result<(), MemoryError> {
        if self.is_null() && core::mem::size_of::<T>() != 0 {
            return Err(MemoryError::Unmapped(0));
        }
        Ok(())
    }
}

impl<T> From<GuestPtr32<T>> for GuestPtr64<T> {
    fn from(pointer: GuestPtr32<T>) -> Self {
        Self::new(u64::from(pointer.addr()))
    }
}

/// A Windows handle value in a 64-bit process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(transparent)]
pub struct Handle64(pub u64);

/// Only 32 bits of a handle are significant and widening sign-extends them, so
/// pseudo-handles such as `INVALID_HANDLE_VALUE` keep their value.
impl From<Handle> for Handle64 {
    fn from(handle: Handle) -> Self {
        Self(i64::from(handle.0 as i32) as u64)
    }
}

impl Handle64 {
    /// The 32-bit handle this one widens from, if any.
    pub fn narrow(self) -> Option<Handle> {
        let handle = Handle(self.0 as u32);
        (Self::from(handle) == self).then_some(handle)
    }
}

/// `SIZE_T`, `ULONG_PTR`, `WPARAM` and other pointer-sized integers.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, bytemuck::Pod, bytemuck::Zeroable,
)]
#[repr(transparent)]
pub struct Usize64(pub u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_widen_by_zero_extension_and_narrow_only_below_4_gib() {
        let high = GuestPtr32::<u32>::new(0xffff_fff0);
        let wide = GuestPtr64::from(high);
        assert_eq!(wide.addr(), 0xffff_fff0);
        assert_eq!(wide.narrow(), Some(high));
        // Elements past 4 GiB stay addressable, without wrapping into low memory.
        assert_eq!(wide.offset(4), Some(GuestPtr64::new(0x1_0000_0000)));
        assert_eq!(wide.offset(4).unwrap().narrow(), None);
        assert_eq!(wide.offset(u64::MAX / 4), None);
        assert_eq!(wide.offset(u64::MAX), None);
        assert_eq!(wide.cast::<u8>().offset(1).unwrap().addr(), 0xffff_fff1);
        assert!(GuestPtr64::<u32>::default().is_null() && !wide.is_null());
    }

    #[test]
    fn null_is_out_of_reach_even_where_page_0_is_mapped() {
        let mut space = GuestAddressSpace::new(1);
        let access = adv_cpu::amd64::Permissions {
            read: true,
            write: true,
            execute: false,
        };
        space.map_zeroed(0, 0x1000, access).unwrap();
        space.write(0, &[0xa5; 16]).unwrap();

        let null = GuestPtr64::<u64>::default();
        assert_eq!(null.read(&space), Err(MemoryError::Unmapped(0)));
        assert_eq!(null.write(&mut space, 7), Err(MemoryError::Unmapped(0)));
        let mut bytes = [0; 16];
        space.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0xa5; 16]);

        // Only null itself is refused, and only for an access with a size.
        let next = null.offset(1).unwrap();
        next.write(&mut space, 7).unwrap();
        assert_eq!(next.read(&space), Ok(7));
        assert_eq!(null.cast::<()>().read(&space), Ok(()));
        assert_eq!(null.cast::<()>().write(&mut space, ()), Ok(()));
    }

    #[test]
    fn handles_widen_by_sign_extension_and_reject_other_high_bits() {
        for (narrow, wide) in [
            (0x104, 0x104),
            (u32::MAX, u64::MAX),
            (0xffff_fffe, 0xffff_ffff_ffff_fffe),
        ] {
            assert_eq!(Handle64::from(Handle(narrow)), Handle64(wide));
            assert_eq!(Handle64(wide).narrow(), Some(Handle(narrow)));
        }
        assert_eq!(Handle64(0xffff_ffff).narrow(), None);
        assert_eq!(Handle64(0x1_0000_0104).narrow(), None);
    }

    #[test]
    fn llp64_fields_are_plain_eight_byte_values_beside_32_bit_longs() {
        #[repr(C)]
        #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
        struct Record {
            buffer: GuestPtr64<u16>,
            handle: Handle64,
            size: Usize64,
            flags: u32,
            result: i32,
        }
        let mut bytes = [0u8; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let record: Record = bytemuck::pod_read_unaligned(&bytes);
        assert_eq!(record.buffer.addr(), 0x0706_0504_0302_0100);
        assert_eq!(record.handle, Handle64(0x0f0e_0d0c_0b0a_0908));
        assert_eq!(record.size, Usize64(0x1716_1514_1312_1110));
        assert_eq!((record.flags, record.result), (0x1b1a_1918, 0x1f1e_1d1c));
        assert_eq!(bytemuck::bytes_of(&record), bytes);
    }
}
