//! AMD64 guest-memory adapter for the shared surface store.
//!
//! Software drawing, mixing and decoding stay in `adv-device`. This adapter
//! names AMD64 guest bytes, including addresses above 4 GiB. The freestanding
//! console installs no GDI or DirectX fronts. The Wine64 session uses this
//! adapter so those fronts share the same store.

use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_device::surface::{GuestAddr, MemoryOperations, MemoryView};
use std::borrow::Cow;

/// Borrow AMD64 guest memory for one surface-store operation.
pub(super) fn guest_memory(memory: &mut GuestAddressSpace) -> MemoryView<'_, GuestAddressSpace> {
    MemoryView::new(
        memory,
        MemoryOperations {
            read: |memory, addr, len| {
                if let Some(bytes) = memory.window_bytes(addr, len) {
                    return Ok(Cow::Borrowed(bytes));
                }
                let mut bytes = vec![0; len];
                memory
                    .read(addr, &mut bytes)
                    .map_err(|error| error_text(addr, error))?;
                Ok(Cow::Owned(bytes))
            },
            write: |memory, addr, bytes| {
                memory
                    .write(addr, bytes)
                    .map_err(|error| error_text(addr, error))
            },
            writable: |memory, addr, len| {
                memory
                    .check(addr, len, Access::Write)
                    .map_err(|error| error_text(addr, error))
            },
            copy: |memory, src, dst, len| {
                if memory.try_window_copy(src, dst, len) {
                    return Ok(());
                }
                let mut bytes = vec![0; len];
                memory
                    .read(src, &mut bytes)
                    .map_err(|error| error_text(src, error))?;
                memory
                    .write(dst, &bytes)
                    .map_err(|error| error_text(dst, error))
            },
        },
    )
}

fn error_text(addr: GuestAddr, error: adv_cpu::amd64::MemoryError) -> String {
    format!("AMD64 surface memory at {addr:#x}: {error:?}")
}

#[cfg(test)]
mod tests {
    use super::guest_memory;
    use adv_cpu::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};
    use adv_device::surface::{PixelFormat, Snapshot, SurfaceMemory, SurfaceStore, address32};

    const HIGH: u64 = 0x1_0000_0000;

    fn space() -> GuestAddressSpace {
        let mut memory = GuestAddressSpace::new(32);
        memory
            .map_zeroed(
                HIGH,
                PAGE_SIZE as u64 * 16,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        memory
    }

    // spec: DEV-FRAME-14
    #[test]
    fn shared_store_draws_into_amd64_pixels_above_the_32_bit_window() {
        let mut space = space();
        let mut store =
            SurfaceStore::new(2, 2, HIGH, PAGE_SIZE as u32 * 16, Snapshot::default()).unwrap();
        let id = store
            .create(
                2,
                2,
                false,
                PixelFormat::Bgra32,
                &mut guest_memory(&mut space),
            )
            .unwrap();
        let pixels = store[id].pixels;
        assert!(pixels >= HIGH);
        assert!(address32(pixels).is_err());
        guest_memory(&mut space)
            .write(pixels, &[1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap();
        assert_eq!(
            guest_memory(&mut space).read(pixels, 8).unwrap().as_ref(),
            &[1, 2, 3, 4, 5, 6, 7, 8]
        );
        store
            .present(id, &guest_memory(&mut space), store[id].rect())
            .unwrap();
    }

    // spec: DEV-FRAME-14
    #[test]
    fn thirty_two_bit_fronts_reject_store_addresses_above_four_gibibytes() {
        assert_eq!(address32(0xffff_ffff).unwrap(), 0xffff_ffff);
        let error = address32(HIGH).unwrap_err();
        assert!(error.contains("32-bit guest window"));
    }
}
