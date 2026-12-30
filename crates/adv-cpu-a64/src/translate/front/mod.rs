//! The translation front end samples guest code and plans decoded units.
//!
//! Cold and loop layouts share instruction snapshots until their code is
//! invalidated. Resident preparation derives access summaries from those
//! snapshots. Tier-1 lowering takes its checked sites and helper indices
//! separately, so a rebuild can reuse the layout and its watches.

#[cfg(native)]
pub(crate) mod amd64;
pub(crate) mod decode;
pub(crate) mod flags;
mod foresee;
pub(crate) mod forms;
pub(super) mod plans;
mod quick_form;
pub(crate) mod summary;
pub(crate) mod tables;
pub(crate) mod trace;

pub(crate) mod tags {
    pub use iced_x86::{Code, ConditionCode, Mnemonic, OpAccess, Register, RflagsBits};
}

use std::sync::{Arc, OnceLock};

use adv_cpu_core::{Memory, native_region::NativeRegion};
pub(crate) use decode::{DecodeCounts, Decodes};
use decode::{Helper, SummarySlot};
pub(crate) use summary::SummaryFactory;
use trace::{Boundaries, Redirect, Trace};

/// The inputs lowerings share for one trace shape (A64A-ROLE-2).
#[derive(Clone, Default)]
pub struct Unit {
    /// The executable images, whose read-only tables may be indexed.
    pub(crate) images: Vec<(u32, u32)>,
    pub(crate) tables: Vec<tables::Table>,
    pub(crate) trace: Trace,
    pub(super) regions: Vec<(usize, NativeRegion)>,
    resident_links: OnceLock<Option<Trace>>,
    pending_summaries: Vec<Option<Arc<SummarySlot>>>,
    pub(crate) table_target: bool,
}

impl Unit {
    #[cfg(native)]
    pub(crate) fn has_regions(&self) -> bool {
        !self.regions.is_empty()
    }

    /// Traces the unit at `eip`, ending before any of `stops`.
    /// The code store registers the resulting dependencies before placement.
    pub fn build<'r>(
        &mut self,
        memory: &mut adv_cpu_core::memory::Memory,
        eip: u32,
        stops: &[u32],
        host: &dyn Fn(u32, u32) -> Option<u32>,
        redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
        loops: bool,
    ) {
        let mut decodes = Decodes::default();
        self.build_cached(
            memory,
            eip,
            Boundaries { stops, probes: &[] },
            host,
            redirect,
            &|_| false,
            (loops, None),
            &mut decodes,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_cached<'r>(
        &mut self,
        memory: &mut Memory,
        eip: u32,
        stops: Boundaries<'_>,
        host: &dyn Fn(u32, u32) -> Option<u32>,
        redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
        existing: &dyn Fn(u32) -> bool,
        layout: (bool, Option<&[u32; 8]>),
        decodes: &mut Decodes,
    ) {
        self.regions.clear();
        self.resident_links.take();
        self.pending_summaries.clear();
        self.trace.build_cached(
            memory, eip, stops, host, redirect, existing, layout, decodes,
        );
        tables::prepare(self, memory);
        self.table_target = tables::image(&self.images, eip, 1)
            && memory.committed(eip, 15).is_ok()
            && !memory.shared_range(eip, 15)
            && decodes.table_target(eip);
    }

    #[cfg(test)]
    pub(crate) fn summarize(&mut self, decodes: &mut Decodes) {
        self.trace.x86 = decodes.summaries(&self.trace);
    }

    /// Captures immutable decoded instruction snapshots so access summaries
    /// can be materialized on the background compile worker off the execution thread.
    pub(crate) fn capture_summaries(&mut self, decodes: &mut Decodes) {
        self.pending_summaries = decodes.summary_slots(&self.trace);
    }

    /// Materializes `trace.x86` from captured snapshots if not already populated.
    #[cfg(native)]
    pub(crate) fn materialize_summaries(&mut self, factory: &mut SummaryFactory) {
        if !self.trace.x86.is_empty() || self.pending_summaries.is_empty() {
            return;
        }
        self.trace.x86 = self
            .pending_summaries
            .iter()
            .map(|slot| slot.as_ref().map(|slot| slot.resolve(factory)))
            .collect();
    }

    /// Returns whether this unit still needs `materialize_summaries`.
    #[cfg(native)]
    pub(crate) fn needs_summaries(&self) -> bool {
        self.trace.x86.is_empty() && !self.pending_summaries.is_empty()
    }

    /// Returns the addressing stream of instruction `index`, reading from
    /// materialized summaries or lazily resolving its captured snapshot.
    #[cfg(native)]
    pub(crate) fn summary_stream(
        &self,
        index: usize,
        factory: &mut Option<SummaryFactory>,
    ) -> Option<summary::Stream> {
        if let Some(summary) = self.trace.x86.get(index) {
            return summary.as_ref()?.stream;
        }
        let slot = self.pending_summaries.get(index)?.as_ref()?;
        if let Some(summary) = slot.get_cached() {
            return summary.stream;
        }
        let factory = factory.get_or_insert_with(SummaryFactory::new);
        slot.resolve(factory).stream
    }

    pub(super) fn jit_trace(&self, resident_links: bool) -> &Trace {
        if resident_links {
            self.resident_links
                .get_or_init(|| self.trace.with_resident_links())
                .as_ref()
                .unwrap_or(&self.trace)
        } else {
            &self.trace
        }
    }

    /// Guest bytes the unit depends on, as sorted
    /// (address, length) spans.
    pub fn code(&self) -> &[(u32, u32)] {
        &self.trace.code
    }

    /// What the unit's `interpret` calls run, from the base index its
    /// back end was given.
    pub(crate) fn helpers(&self) -> &[Helper] {
        &self.trace.helpers
    }

    pub(crate) fn cut(&self, cut: &[bool]) -> Self {
        Self {
            trace: self.trace.cut(cut),
            pending_summaries: self.pending_summaries.clone(),
            ..Self::default()
        }
    }
}

/// Instruction forms for reports reflect the bytes currently mapped at the site.
pub(crate) fn instruction_form(memory: &adv_cpu_core::Memory, eip: u32) -> Option<tags::Code> {
    let mut bytes = [0; 15];
    let page = (0x1000 - (eip & 0xfff) as usize).min(bytes.len());
    if memory.read_into(eip, &mut bytes).is_err() {
        memory.read_into(eip, &mut bytes[..page]).ok()?;
    }
    let mut decoder =
        iced_x86::Decoder::with_ip(32, &bytes, u64::from(eip), iced_x86::DecoderOptions::NONE);
    Some(decoder.decode().code())
}

use trace::{Edge, Mode, Next};

impl Unit {
    pub(crate) fn prepare_regions(
        &mut self,
        memory: &adv_cpu_core::Memory,
        admit: &dyn Fn(u32, &[u8]) -> Vec<NativeRegion>,
    ) {
        for start in 0..self.trace.primary {
            if !self.trace.merge[start] {
                continue;
            }
            let Some(end) = (start..self.trace.primary)
                .find(|&n| self.trace.insts[n].taken == Some(Edge::Internal(start)))
            else {
                continue;
            };
            let body = &self.trace.insts[start..=end];
            if body.iter().enumerate().any(|(n, i)| {
                i.mode != Mode::Plain
                    || i.call.is_some()
                    || matches!(i.op, decode::Op::Value(_) | decode::Op::Parts(_))
                    || (n != 0 && (self.trace.head(start + n) || self.trace.merge[start + n]))
                    || (n + 1 != body.len()
                        && (i.next != Next::Fall
                            || i.taken.is_some()
                            || i.next_pc != body[n + 1].pc))
            }) {
                continue;
            }
            let pc = body[0].pc;
            let Some(len) = body.last().unwrap().next_pc.checked_sub(pc) else {
                continue;
            };
            let Ok(bytes) = memory.read(pc, len as usize) else {
                continue;
            };
            for region in admit(pc, bytes) {
                if region.instructions() as usize == body.len() {
                    self.regions.push((start, region));
                }
            }
        }
    }
}
