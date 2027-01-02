//! Direct branches between entries, and which entries outlive their target.
//!
//! A branch only enters its target. When the target retires, the branch gets
//! its exit to the owner back and waits for the next placement, while its
//! source stays. A loop head holding a backedge retires with its source.
use super::{Chunk, Entry, Origin, Promotion, tier1};
use crate::{
    cache::{CHUNK, CodeCache, DOMAIN, links::Links},
    encode::{self as a, Reg, Size::X},
    translate::front::amd64::TRACE,
};
use rustc_hash::FxHashMap;

type Entries = FxHashMap<u64, Entry>;

#[derive(Clone, Copy)]
pub(super) struct Patch {
    pub at: usize,
    pub cold: usize,
    /// Lazily allocated veneer PC when a link target exceeds ±128 MiB reach;
    /// zero until needed.
    pub veneer: usize,
    pub call: bool,
    pub fast_flags: bool,
    /// The entry that holds the branch in one of its bodies.
    pub source: Origin,
    /// The RIP of the last branch in a source that can close a loop of
    /// several blocks with this one.
    pub latch: Option<u64>,
}

impl Patch {
    pub fn new(link: &tier1::Link, root: usize, source: Origin) -> Self {
        Self {
            at: root + link.offset,
            cold: root + link.cold,
            veneer: 0,
            call: link.call,
            fast_flags: link.fast_flags,
            source,
            latch: None,
        }
    }
}

/// Whether an entry still is the translation that an older record names.
pub(super) fn live(entries: &Entries, (rip, born): Origin) -> bool {
    entries.get(&rip).is_some_and(|entry| entry.born == born)
}

pub(super) fn link(cache: &mut CodeCache, chunks: &mut [Chunk], patch: &mut Patch, target: usize) {
    let delta = target as isize - patch.at as isize;
    let destination = if (-(DOMAIN as isize)..(DOMAIN as isize)).contains(&delta) {
        target
    } else {
        let veneer = if patch.veneer != 0 {
            patch.veneer
        } else {
            let chunk = (patch.at - cache.base()) / CHUNK;
            let Some(at) = chunks.get_mut(chunk).and_then(Chunk::alloc_veneer) else {
                // Keep the local cold exit if this chunk's veneer slab is full.
                let branch = if patch.call { a::bl } else { a::b };
                cache.patch(
                    patch.at,
                    branch((patch.cold as isize - patch.at as isize) as i32),
                );
                return;
            };
            patch.veneer = at;
            at
        };
        let pages = ((target >> 12) as isize - (veneer >> 12) as isize) as u32 & 0x1f_ffff;
        let ip = Reg::new(6);
        cache.emit_at(
            veneer - cache.base(),
            &[
                0x9000_0006 | (pages & 3) << 29 | (pages >> 2) << 5,
                a::add_imm(X, ip, ip, (target & 4095) as u32, false),
                a::br(ip),
            ],
        );
        veneer
    };
    let branch = if patch.call { a::bl } else { a::b };
    cache.patch(
        patch.at,
        branch((destination as isize - patch.at as isize) as i32),
    );
}

/// Every patchable branch is in one of these tables, or in `Entry::back` of
/// its target.
#[derive(Default)]
pub(super) struct Edges {
    /// Cold branches. Their target is missing or must return to the owner.
    pub pending: Links<u64, Patch>,
    /// Branches into some body of their target, perhaps not the latest.
    pub linked: Links<u64, Patch>,
    dependents: Links<u64, Origin>,
}

impl Edges {
    /// Link an exit now, or as soon as its target is placed.
    pub fn connect(
        &mut self,
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        entries: &mut Entries,
        patch: Patch,
        target: u64,
    ) {
        let Some(entry) = entries
            .get_mut(&target)
            .filter(|entry| !matches!(entry.promotion, Promotion::MonoSha256))
        else {
            self.pending.push(target, patch);
            return;
        };
        if patch.fast_flags && (entry.count > TRACE as u64 || entry.region.is_some()) {
            self.pending.push(target, patch);
            return;
        }
        if patch.fast_flags {
            entry.fast_flag_entry = true;
        }
        if patch.latch.is_some()
            && entry.count <= TRACE as u64
            && entry.can_discover
            && entry.region.is_none()
            && matches!(
                entry.promotion,
                Promotion::None | Promotion::Discover | Promotion::Compacting(..)
            )
        {
            // The head retains a patch into the source until installation.
            // Retiring that source must retire the head as well.
            self.dependents.push(patch.source.0, (target, entry.born));
            entry.back.push(patch);
            if !matches!(entry.promotion, Promotion::Compacting(..)) {
                entry.promotion = Promotion::Discover;
            }
        } else {
            self.enter(cache, chunks, target, patch, entry.body);
        }
    }

    /// Link an exit to a body of its target.
    pub fn enter(
        &mut self,
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        target: u64,
        mut patch: Patch,
        body: usize,
    ) {
        link(cache, chunks, &mut patch, body);
        self.linked.push(target, patch);
    }

    /// Link the exits that waited for a target. A code write may have retired
    /// a source in the meantime.
    pub fn arrive(
        &mut self,
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        entries: &mut Entries,
        target: u64,
    ) {
        let mut list = self.pending.take(target);
        let mut waiting: Vec<_> = std::iter::from_fn(|| self.pending.pop(&mut list)).collect();
        waiting.retain(|patch| live(entries, patch.source));
        // The head tries its backedges in the order of their placement.
        for &patch in waiting.iter().rev() {
            self.connect(cache, chunks, entries, patch, target);
        }
    }

    /// Add the entries that must follow one which just retired.
    pub fn dependents(&mut self, entries: &Entries, retired: Origin, stale: &mut Vec<Origin>) {
        let mut all = self.dependents.take(retired.0);
        while let Some(head) = self.dependents.pop(&mut all) {
            if entries.get(&head.0).is_some_and(|e| {
                e.born == head.1 && e.back.iter().any(|patch| patch.source == retired)
            }) {
                stale.push(head);
            }
        }
    }

    /// Cut the live branches into retired entries, including the backedges
    /// those entries held. The caller synchronizes the code.
    pub fn release(
        &mut self,
        cache: &mut CodeCache,
        chunks: &mut [Chunk],
        entries: &Entries,
        retired: Vec<(u64, Vec<Patch>)>,
    ) {
        let _batch = crate::cache::write_batch();
        for (target, back) in retired {
            let mut linked = self.linked.take(target);
            let linked = std::iter::from_fn(|| self.linked.pop(&mut linked));
            for mut patch in linked.chain(back) {
                if live(entries, patch.source) {
                    let cold = patch.cold;
                    link(cache, chunks, &mut patch, cold);
                    self.pending.push(target, patch);
                }
            }
        }
    }

    pub fn forget_dead(&mut self, entries: &Entries) {
        self.pending.retain(|patch| live(entries, patch.source));
        self.linked.retain(|patch| live(entries, patch.source));
        self.dependents.retain(|d| depends(entries, d));
    }

    /// Bound the tables while sources come and go.
    pub fn sweep(&mut self, entries: &Entries) {
        self.pending.sweep(|patch| live(entries, patch.source));
        self.linked.sweep(|patch| live(entries, patch.source));
        self.dependents.sweep(|d| depends(entries, d));
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.linked.clear();
        self.dependents.clear();
    }
}

fn depends(entries: &Entries, &(rip, born): &Origin) -> bool {
    entries
        .get(&rip)
        .is_some_and(|e| e.born == born && !e.back.is_empty())
}

#[cfg(test)]
mod tests;
