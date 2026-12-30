//! Records `ntdll` shares with a 64-bit process, as x64 Windows lays them out.
//! Padding is a field here, so each record is plain bytes and copies whole.
use super::{GuestPtr64, Handle64, Usize64};

macro_rules! records {
    ($($(#[$doc:meta])* $name:ident { $($(#[$note:meta])* $field:ident: $type:ty,)+ })+) => {$(
        $(#[$doc])*
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
        pub struct $name { $($(#[$note])* pub $field: $type,)+ }
    )+};
}

records! {
    /// `RTL_CRITICAL_SECTION`.
    CriticalSection64 {
        debug_info: GuestPtr64<u8>,
        lock_count: i32,
        recursion_count: i32,
        /// The owner's thread id, widened to a handle.
        owning_thread: Handle64,
        lock_semaphore: Handle64,
        spin_count: Usize64,
    }
    /// `RTL_SRWLOCK`: one pointer, and aligned like one. Wine uses its low half.
    #[repr(align(8))]
    SrwLock64 {
        state: SrwState,
        unused: u32,
    }
    /// What Wine 11 keeps in a slim lock.
    SrwState {
        /// Bit 0 says the lock is held exclusively. The rest counts threads
        /// waiting for that.
        exclusive: u16,
        /// Threads that hold the lock, in either way.
        owners: u16,
    }
    /// `UNICODE_STRING`. Lengths are in bytes and leave out the terminator.
    UnicodeString64 {
        length: u16,
        maximum_length: u16,
        padding: u32,
        buffer: GuestPtr64<u16>,
    }
    /// `OBJECT_ATTRIBUTES`.
    ObjectAttributes64 {
        length: u32,
        padding: u32,
        root_directory: Handle64,
        object_name: GuestPtr64<UnicodeString64>,
        attributes: u32,
        padding_after_attributes: u32,
        security_descriptor: GuestPtr64<u8>,
        security_quality_of_service: GuestPtr64<u8>,
    }
    /// `IO_STATUS_BLOCK`. The status shares its place with a pointer, so it
    /// takes eight bytes. `ntdll` writes only the low four.
    IoStatusBlock64 {
        status: u32,
        status_high: u32,
        information: Usize64,
    }
}

#[cfg(test)]
mod tests {
    use core::mem::{align_of, offset_of, size_of};

    use super::*;

    /// Offsets of the named fields, then the size and alignment.
    macro_rules! layout {
        ($record:ty: $($field:ident)+) => {(
            [$(offset_of!($record, $field)),+],
            size_of::<$record>(),
            align_of::<$record>(),
        )};
    }

    #[test]
    fn records_have_their_x64_layout() {
        assert_eq!(
            layout!(CriticalSection64: debug_info lock_count recursion_count owning_thread
                lock_semaphore spin_count),
            ([0, 8, 0xc, 0x10, 0x18, 0x20], 0x28, 8)
        );
        assert_eq!(layout!(SrwState: exclusive owners), ([0, 2], 4, 2));
        assert_eq!(layout!(SrwLock64: state unused), ([0, 4], 8, 8));
        // So a record that embeds one leaves the gap a compiler does.
        #[repr(C)]
        struct Guarded {
            count: u32,
            lock: SrwLock64,
        }
        assert_eq!(layout!(Guarded: count lock), ([0, 8], 0x10, 8));
        assert_eq!(
            layout!(UnicodeString64: length maximum_length buffer),
            ([0, 2, 8], 0x10, 8)
        );
        assert_eq!(
            layout!(ObjectAttributes64: length root_directory object_name attributes
                security_descriptor security_quality_of_service),
            ([0, 8, 0x10, 0x18, 0x20, 0x28], 0x30, 8)
        );
        assert_eq!(
            layout!(IoStatusBlock64: status information),
            ([0, 8], 0x10, 8)
        );
    }

    #[test]
    fn records_read_every_field_from_guest_bytes() {
        let bytes: [u8; 0x30] = core::array::from_fn(|i| i as u8);
        let attributes: ObjectAttributes64 = bytemuck::pod_read_unaligned(&bytes);
        assert_eq!(attributes.length, 0x0302_0100);
        assert_eq!(attributes.root_directory, Handle64(0x0f0e_0d0c_0b0a_0908));
        assert_eq!(attributes.object_name.addr(), 0x1716_1514_1312_1110);
        assert_eq!(attributes.attributes, 0x1b1a_1918);
        assert_eq!(
            attributes.security_quality_of_service.addr(),
            0x2f2e_2d2c_2b2a_2928
        );
        let name: UnicodeString64 = bytemuck::pod_read_unaligned(&bytes[..0x10]);
        assert_eq!((name.length, name.maximum_length), (0x0100, 0x0302));
        assert_eq!(name.buffer.addr(), 0x0f0e_0d0c_0b0a_0908);
        // A lock held exclusively while one more thread waits for that.
        let lock: SrwLock64 = bytemuck::cast(0x1_0003u64);
        let (exclusive, owners) = (lock.state.exclusive, lock.state.owners);
        assert_eq!((exclusive, owners, lock.unused), (3, 1, 0));
    }
}
