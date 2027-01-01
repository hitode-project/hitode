//! CLOCK gives new entries, successful saves and validated reloads a
//! second chance. A batch of unmaps can sweep the ring at most once so
//! a large library cannot evict its own entries in the same pass.

use super::{Tier1Chain, Tier1Unit};
use rustc_hash::FxHashMap;

pub(in crate::native) const LIMIT: usize = 1024;

#[derive(Default)]
pub(in crate::native) struct Reloads {
    slots: FxHashMap<u32, Slot>,
    ring: Vec<u32>,
    hand: usize,
    remaining: usize,
}

pub(in crate::native) struct Slot {
    recent: bool,
    saved: Option<Placement>,
}

impl Slot {
    pub(in crate::native) fn save(&mut self, placement: Placement) {
        self.recent = true;
        self.saved = Some(placement);
    }

    pub(in crate::native) fn take(&mut self) -> Option<Placement> {
        self.saved.take()
    }
}

pub(in crate::native) struct Placement {
    pub(in crate::native) entry: Tier1Unit,
    pub(in crate::native) detached: bool,
    pub(in crate::native) chain: Option<Tier1Chain>,
    pub(in crate::native) spans: Box<[(u32, u32)]>,
    pub(in crate::native) bytes: Box<[u8]>,
    pub(in crate::native) instructions: Box<[(u32, bool)]>,
}

impl Reloads {
    pub(in crate::native) fn slot(&mut self, eip: u32) -> Option<&mut Slot> {
        self.slots.get_mut(&eip)
    }

    pub(in crate::native) fn clear(&mut self) {
        self.slots.clear();
        self.ring.clear();
        self.hand = 0;
        self.remaining = 0;
    }

    pub(in crate::native) fn begin_batch(&mut self) {
        self.remaining = LIMIT;
    }

    fn cold_slot(&mut self) -> Option<usize> {
        // Bound work for a single miss even if every entry is hot.
        for _ in 0..self.remaining.min(8) {
            self.remaining -= 1;
            let index = self.hand;
            self.hand = (index + 1) % LIMIT;
            let slot = self.slots.get_mut(&self.ring[index]).unwrap();
            if !std::mem::take(&mut slot.recent) {
                return Some(index);
            }
        }
        None
    }

    fn admit(&mut self, eip: u32) {
        if self.ring.len() < LIMIT {
            self.ring.push(eip);
        } else if let Some(index) = self.cold_slot() {
            self.slots.remove(&self.ring[index]);
            self.ring[index] = eip;
        } else {
            return;
        }
        self.slots.insert(
            eip,
            Slot {
                recent: true,
                saved: None,
            },
        );
    }

    pub(in crate::native) fn unmapped(
        &mut self,
        eip: u32,
        entry: Tier1Unit,
        chain: Option<Tier1Chain>,
    ) {
        let Some(slot) = self.slots.get_mut(&eip) else {
            return self.admit(eip);
        };
        if let Some(saved) = &mut slot.saved {
            // Never revive a replaced head or a patched version chain.
            if entry.unit != saved.entry.unit
                || chain.as_ref().is_some_and(|c| c.versions.len() != 1)
            {
                slot.saved = None;
                return;
            }
            saved.detached = true;
            saved.chain = chain;
        }
    }
}
