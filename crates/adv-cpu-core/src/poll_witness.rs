//! Evidence for an event-only wait (PROC-CLOCK-6). Tier 0 and host services
//! pass through checked memory accesses for a bounded polling round. Remember
//! the first value of each word stored to, including partial and repeated
//! stores. Each address space decides which storage it exclusively owns.
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell};

pub(crate) const WORDS: usize = 4096;
pub(crate) const SHARED_DATA: u64 = 0x7ffe_0000;

/// The tick count, the interrupt and system times with the time zone bias,
/// and the wide tick count. The system call selector on this page is fixed.
pub(crate) fn reads_clock(address: u64, len: usize) -> bool {
    let end = address.saturating_add(len as u64);
    (address < SHARED_DATA + 0x2c && end > SHARED_DATA)
        || (address < SHARED_DATA + 0x330 && end > SHARED_DATA + 0x320)
}

pub(crate) struct Witness {
    words: RefCell<FxHashMap<u64, u64>>,
    mappings: u64,
    lost: Cell<bool>,
}

impl Witness {
    pub(crate) fn new(mappings: u64) -> Box<Self> {
        Box::new(Self {
            words: RefCell::default(),
            mappings,
            lost: Cell::new(false),
        })
    }

    pub(crate) fn lose(&self) {
        self.lost.set(true);
    }

    pub(crate) fn returned(
        &self,
        mappings: u64,
        word: impl Fn(u64) -> Option<u64>,
    ) -> Option<bool> {
        if self.lost.get() || self.mappings != mappings {
            return None;
        }
        Some(
            self.words
                .borrow()
                .iter()
                .all(|(&at, &old)| word(at) == Some(old)),
        )
    }

    pub(crate) fn store(&self, address: u64, len: usize, word: impl Fn(u64) -> Option<u64>) {
        if self.lost.get() || len == 0 {
            return;
        }
        let mut words = self.words.borrow_mut();
        let last = address.saturating_add(len as u64 - 1) & !7;
        let mut at = address & !7;
        loop {
            let full = words.len() == WORDS;
            if let std::collections::hash_map::Entry::Vacant(entry) = words.entry(at) {
                if full {
                    return self.lose();
                }
                let Some(old) = word(at) else {
                    return self.lose();
                };
                entry.insert(old);
            }
            if at == last {
                break;
            }
            at += 8;
        }
    }
}
