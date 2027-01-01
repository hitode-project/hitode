//! Evidence that execution returned an address space to an earlier state
//! (PROC-CLOCK-6). While a witness is present, every access through the
//! checked paths of [`GuestAddressSpace`] leaves its mark: a store keeps what
//! each word held before, and an access to storage with another owner ends the
//! proof, because that owner can change it without telling this one.
//!
//! Translated code stores to the aperture directly, so a caller runs Tier 0
//! for as long as it wants the evidence. Without a witness the only cost is
//! one test on the checked paths.
use super::{Bytes, GuestAddressSpace, PAGE_MASK, PAGE_SIZE};
pub(super) use crate::poll_witness::Witness;
use crate::poll_witness::{SHARED_DATA, reads_clock};

impl GuestAddressSpace {
    /// Begin to witness: the state to return to is the one of this moment.
    pub fn watch_state(&mut self) {
        self.witness = Some(Witness::new(self.mapping_generation));
    }

    pub fn forget_state(&mut self) {
        self.witness = None;
    }

    /// Whether every byte holds what it held at [`Self::watch_state`]. None
    /// when the evidence cannot tell, and it will not be able to later.
    pub fn state_returned(&self) -> Option<bool> {
        self.witness
            .as_ref()?
            .returned(self.mapping_generation, |at| self.word_at(at))
    }

    /// Something other than the checked paths may use the address space.
    pub(super) fn lose_state(&self) {
        if let Some(witness) = &self.witness {
            witness.lose();
        }
    }

    /// Guest or host code read `len` bytes of one page with another owner.
    pub(super) fn witness_read(&self, address: u64, len: usize) {
        if let Some(witness) = &self.witness
            && (address & !PAGE_MASK != SHARED_DATA || reads_clock(address, len))
        {
            witness.lose();
        }
    }

    /// Keep what the mapped words of a range hold before a store to it.
    pub(super) fn witness_write(&mut self, address: u64, len: usize) {
        if let Some(witness) = &self.witness {
            witness.store(address, len, |at| self.word_at(at));
        }
    }

    fn word_at(&self, at: u64) -> Option<u64> {
        const { assert!(PAGE_SIZE.is_multiple_of(8)) };
        let bytes: &Bytes = &self.page(at)?.bytes;
        if bytes.external() {
            return None;
        }
        let mut word = [0; 8];
        bytes.read((at & PAGE_MASK) as usize, &mut word);
        Some(u64::from_le_bytes(word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::{Access, Permissions};
    use crate::poll_witness::WORDS;

    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    const AT: u64 = 0x10_0000;
    /// A store here crosses a page.
    const EDGE: u64 = AT + PAGE_SIZE as u64 - 3;

    fn space() -> GuestAddressSpace {
        let mut space =
            GuestAddressSpace::with_aperture(16, crate::GuestVa(0), 1 << 31).expect("aperture");
        // A whole host page, so the direct view is open.
        space.map_zeroed(AT, 4 * PAGE_SIZE as u64, RW).unwrap();
        space
    }

    // spec: PROC-CLOCK-6
    #[test]
    fn a_state_returns_only_when_every_store_is_undone() {
        let mut space = space();
        assert_eq!(space.state_returned(), None);
        space.watch_state();
        assert_eq!(space.state_returned(), Some(true));
        // The same value, and a counter that comes back, across a page.
        space.write(AT, &[0; 16]).unwrap();
        space.write(EDGE, &[7; 6]).unwrap();
        assert_eq!(space.state_returned(), Some(false));
        space.write(EDGE, &[9; 6]).unwrap();
        space.write(EDGE, &[0; 6]).unwrap();
        assert_eq!(space.state_returned(), Some(true));
        // Each way the host stores counts like the guest's.
        let stores: [fn(&mut GuestAddressSpace); 4] = [
            |s| s.writable_bytes(AT + 9, 1).unwrap()[0] = 1,
            |s| assert!(s.try_fill_direct(AT + 9, 1, 1)),
            |s| assert!(s.try_copy_direct(AT + 9, EDGE, 1)),
            |s| s.write_locked(AT + 9, &[1]).unwrap(),
        ];
        space.write(EDGE, &[1]).unwrap();
        for store in stores {
            space.write(AT + 9, &[0]).unwrap();
            space.watch_state();
            store(&mut space);
            assert_eq!(space.state_returned(), Some(false));
        }
        // A store that faults changes nothing.
        space.watch_state();
        assert!(space.write(AT + 4 * PAGE_SIZE as u64, &[1]).is_err());
        assert_eq!(space.state_returned(), Some(true));
        space.forget_state();
        assert_eq!(space.state_returned(), None);
    }

    // spec: PROC-CLOCK-6
    #[test]
    fn storage_with_another_owner_and_lost_sight_end_the_evidence() {
        let shared = AT + 0x10_0000;
        let uses: [fn(&mut GuestAddressSpace, u64); 6] = [
            |s, at| s.read(at, &mut [0; 4]).unwrap(),
            |s, at| s.write(at, &[0; 4]).unwrap(),
            |s, at| s.write_locked(at, &[0; 4]).unwrap(),
            // A read that only ends in the shared page.
            |s, at| {
                s.map_zeroed(at - PAGE_SIZE as u64, PAGE_SIZE as u64, RW)
                    .unwrap();
                s.watch_state();
                s.read(at - 2, &mut [0; 4]).unwrap();
            },
            |s, at| s.protect(at, PAGE_SIZE as u64, RW).unwrap(),
            |s, _| {
                let grant = [(AT..AT + 8, Access::Write)];
                // SAFETY: the lease is not used.
                unsafe { s.with_direct_lease(&grant, |_| ()) }.unwrap();
            },
        ];
        for act in uses {
            let mut space = space();
            space.map_shared(shared, PAGE_SIZE as u64, RW).unwrap();
            space.watch_state();
            space.read(AT, &mut [0; 8]).unwrap();
            assert_eq!(space.state_returned(), Some(true));
            act(&mut space, shared);
            assert_eq!(space.state_returned(), None);
        }
        let mut space = space();
        let more = AT + 0x1_0000;
        let len = (WORDS as u64 + 1) * 8;
        space
            .map_zeroed(more, len.next_multiple_of(PAGE_SIZE as u64), RW)
            .unwrap();
        space.watch_state();
        for _ in 0..2 {
            space.write(more, &vec![0; WORDS * 8]).unwrap();
            assert_eq!(space.state_returned(), Some(true));
        }
        space.write(more + len - 8, &[0]).unwrap();
        assert_eq!(space.state_returned(), None, "more than a lap of polling");
    }

    // spec: PROC-CLOCK-6
    #[test]
    fn only_the_clock_fields_of_the_shared_data_page_change() {
        let mut space = space();
        space
            .map_shared_allocation(
                SHARED_DATA,
                PAGE_SIZE as u64,
                Permissions { write: false, ..RW },
            )
            .unwrap();
        for (offset, len, returned) in [
            (0, 4, None),
            (0x14, 8, None),
            (0x28, 4, None),
            (0x2c, 4, Some(true)),
            (0x308, 1, Some(true)),
            (0x31c, 4, Some(true)),
            (0x31c, 8, None),
            (0x320, 4, None),
            (0x32f, 1, None),
            (0x330, 8, Some(true)),
        ] {
            space.watch_state();
            space.read(SHARED_DATA + offset, &mut vec![0; len]).unwrap();
            assert_eq!(space.state_returned(), returned, "{offset:#x}+{len}");
        }
    }
}
