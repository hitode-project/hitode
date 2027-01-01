//! The i386 window's checked accesses during a polling proof (PROC-CLOCK-6).
use super::{Memory, PAGE_SIZE};
use crate::poll_witness::{Witness, reads_clock};

impl Memory {
    pub fn watch_state(&mut self) {
        self.witness = Some(Witness::new(self.map_generation));
    }

    pub fn finish_watch(&mut self) -> bool {
        self.witness.take().is_some_and(|witness| {
            witness.returned(self.map_generation, |at| self.word_at(at)) == Some(true)
        })
    }

    #[inline]
    pub(super) fn witness_read(&self, address: u32, len: usize) {
        if self.witness.is_some() {
            self.witness_access(address, len, false);
        }
    }

    #[inline]
    pub(super) fn witness_write(&self, address: u32, len: usize) {
        if self.witness.is_some() {
            self.witness_access(address, len, true);
        }
    }

    #[cold]
    pub(super) fn witness_access(&self, address: u32, len: usize, write: bool) {
        let Some(witness) = &self.witness else { return };
        if len == 0 {
            return;
        }
        let Ok(range) = self.committed(address, len) else {
            return witness.lose();
        };
        if reads_clock(address.into(), len)
            || !(range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE)
                .all(|page| self.linear(page))
        {
            return witness.lose();
        }
        if write {
            witness.store(address.into(), len, |at| self.word_at(at));
        }
    }

    fn word_at(&self, at: u64) -> Option<u64> {
        Some(u64::from_le_bytes(
            self.read_linear(at.try_into().ok()?, 8)
                .ok()?
                .try_into()
                .ok()?,
        ))
    }
}
