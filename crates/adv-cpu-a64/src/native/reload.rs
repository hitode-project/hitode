//! Some libraries load for one operation, then unload. Keep a bounded
//! record of single-version Tier-1 placements for entries seen to unmap. The store
//! still unlinks them on every invalidation. Its code, helpers and fault
//! records live until the next cache clear, including while unlinked.
//!
//! CLOCK gives new entries, successful saves and validated reloads a
//! second chance. A batch of unmaps can sweep the ring at most once so
//! a large library cannot evict its own entries in the same pass.

use super::{
    Bridge, Checks, FxHashMap, Memory, Native, Unit, WRITE, accessible,
    store::{Tier1Chain, Tier1Unit},
};
use crate::translate::front::decode::{Fetcher, Op};

pub(super) const LIMIT: usize = 1024;

#[derive(Default)]
pub(super) struct Reloads {
    slots: FxHashMap<u32, Slot>,
    ring: Vec<u32>,
    hand: usize,
    remaining: usize,
}

struct Slot {
    recent: bool,
    saved: Option<Placement>,
}

struct Placement {
    entry: Tier1Unit,
    detached: bool,
    chain: Option<Tier1Chain>,
    spans: Box<[(u32, u32)]>,
    bytes: Box<[u8]>,
    instructions: Box<[(u32, bool)]>,
}

impl Reloads {
    pub(super) fn clear(&mut self) {
        self.slots.clear();
        self.ring.clear();
        self.hand = 0;
        self.remaining = 0;
    }

    pub(super) fn begin_batch(&mut self) {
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

    pub(super) fn unmapped(&mut self, eip: u32, entry: Tier1Unit, chain: Option<Tier1Chain>) {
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

fn source(memory: &Memory, start: u32, len: u32) -> Option<&[u8]> {
    let end = start.checked_add(len.checked_sub(1)?)?;
    for page in (start & !4095..=end).step_by(4096) {
        if !Fetcher::fetchable(memory, page) || accessible(memory, page, 1, WRITE) {
            return None;
        }
    }
    memory.read_linear(start, len as usize).ok()
}

impl Native {
    pub(super) fn remember_unit(
        &mut self,
        memory: &Memory,
        eip: u32,
        unit: &Unit,
        entry: Tier1Unit,
        work: &super::compile::Workspace,
    ) {
        let Some(slot) = self.code.reload.slots.get_mut(&eip) else {
            return;
        };
        // stop_counting patches the source of a backedge, which can be
        // a different unit from its target. Rebuild those counters on load.
        if !work.internal_links().is_empty() || work.links().iter().any(|link| link.back) {
            return;
        }
        let trace = &unit.trace;
        if self.checks != Checks::Adaptive
            || self.plans.baseline_only
            || trace.failure != 0
            || trace.probe.is_some()
            || !trace.bodies.is_empty()
            || !unit.tables.is_empty()
            || unit.table_target
            || unit.has_regions()
            || trace.insts.is_empty()
            || trace
                .insts
                .iter()
                .any(|i| i.pc == i.next_pc || matches!(i.op, Op::Syscall))
        {
            return;
        }
        let mut bytes = Vec::new();
        for &(addr, len) in unit.code() {
            let Some(slice) = source(memory, addr, len) else {
                return;
            };
            bytes.extend_from_slice(slice);
        }
        slot.recent = true;
        slot.saved = Some(Placement {
            entry,
            detached: false,
            chain: None,
            spans: unit.code().into(),
            bytes: bytes.into_boxed_slice(),
            instructions: trace
                .insts
                .iter()
                .map(|inst| (inst.pc, self.plans.checked(inst.pc)))
                .collect(),
        });
    }

    pub(super) fn reload_unit(&mut self, memory: &mut Memory, eip: u32) -> Option<Tier1Unit> {
        let mut saved = self.code.reload.slots.get_mut(&eip)?.saved.take()?;
        if !saved.detached
            || self.checks != Checks::Adaptive
            || self.plans.baseline_only
            || saved
                .instructions
                .iter()
                .any(|&(pc, checked)| self.plans.checked(pc) != checked)
        {
            return None;
        }
        let mut bytes = &saved.bytes[..];
        for &(addr, len) in &saved.spans {
            bytes = bytes.strip_prefix(source(memory, addr, len)?)?;
        }
        if !self.bridge.is_null() {
            // SAFETY: the execution owner keeps its bridge alive through translation.
            let bridge = unsafe { &*self.bridge.cast::<Bridge<'_>>() };
            if let Some(handler) = bridge.handler.as_ref()
                && saved
                    .instructions
                    .iter()
                    .any(|&(pc, _)| handler.redirect(pc).is_some())
            {
                return None;
            }
        }
        let entry = saved.entry;
        // Outgoing links stay registered with their targets. A dropped
        // target has already restored its dispatch stub, even while this
        // source was detached. Never register a patched point twice.
        self.code
            .watch_pages(memory, eip, &saved.spans, &mut self.decodes);
        saved.detached = false;
        self.code.set_tier1(eip, entry, false, saved.chain.take());
        self.code.repoint_resident_fallback(eip, entry.unit);
        let slot = self.code.reload.slots.get_mut(&eip).unwrap();
        slot.recent = true;
        slot.saved = Some(saved);
        if self.code.uses_permissions {
            self.classify(memory);
        }
        Some(entry)
    }
}
