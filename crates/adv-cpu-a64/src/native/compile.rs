//! Build entry points and reusable Tier-1 translation buffers (A64A-ROLE-4).

#[cfg(native)]
pub(crate) mod workers;

#[cfg(native)]
mod pool;
#[cfg(native)]
pub(super) use pool::{Compiler, Job, JobForm, Request, ResidentForm, ResidentRecovery, Task};

#[cfg(test)]
use crate::jit_map::Mark;
use crate::translate::jit::{self, Code};
#[cfg(test)]
use crate::translate::lower::Site;
#[cfg(native)]
pub(super) use crate::translate::{lower::resident::ResidentCold, opt::front::Reject};

#[cfg(native)]
pub(super) fn stream_sites(unit: &Unit, site: u32) -> impl Iterator<Item = u32> + '_ {
    let mut factory = None;
    let key = unit
        .trace
        .insts
        .iter()
        .enumerate()
        .find(|(_, inst)| inst.pc == site)
        .and_then(|(i, _)| unit.summary_stream(i, &mut factory));
    unit.trace
        .insts
        .iter()
        .enumerate()
        .filter_map(move |(i, inst)| {
            (key.is_some() && unit.summary_stream(i, &mut factory) == key).then_some(inst.pc)
        })
}

#[cfg(native)]
use crate::facts::Key;
#[cfg(test)]
use crate::translate::front::trace::Redirect;
#[cfg(native)]
use crate::translate::lower::{InternalLink, Link};
#[cfg(native)]
use crate::translate::opt::computation::Proof;
use crate::translate::{front::Unit, jit::Features, lower::Stubs};

/// The last unit translated, in buffers the next translation reuses.
#[derive(Default)]
pub struct Workspace {
    #[cfg(test)]
    pub(crate) unit: Unit,
    pub(crate) code: Code,
    /// Translate the next entry as cold: one path, no loop trace.
    #[cfg(test)]
    pub(crate) cold: bool,
    #[cfg(test)]
    pub(crate) resident_links: bool,
}

impl Workspace {
    #[cfg(test)]
    pub fn words(&self) -> &[u32] {
        self.code.asm.words()
    }

    /// Byte offset of each site in `words`.
    #[cfg(test)]
    pub fn sites(&self) -> &[(usize, Site)] {
        &self.code.sites
    }

    /// Instructions the entry prepays: the unit runs only with that much
    /// countdown.
    #[cfg(native)]
    pub fn retired(&self) -> u32 {
        self.code.retired
    }

    /// Guest bytes the unit depends on, as sorted
    /// (address, length) spans.
    #[cfg(test)]
    pub fn code(&self) -> &[(u32, u32)] {
        self.unit.code()
    }

    #[cfg(native)]
    pub fn links(&self) -> &[Link] {
        &self.code.links
    }

    #[cfg(native)]
    pub(crate) fn internal_links(&self) -> &[InternalLink] {
        &self.code.internal_links
    }

    /// Where each stretch of the unit starts, for samplers.
    #[cfg(test)]
    pub fn marks(&self) -> &[Mark] {
        &self.code.marks
    }
}

/// Translates the unit at `eip` into `work`, to be placed at host address
/// `at`. Units end before any of `stops`, the accesses of instructions
/// `checked` accepts check their page first, and the unit's helpers are
/// numbered from `helpers`. x87 arithmetic runs natively under the
/// control word `control`, the guest's at translation. Each translated byte is
/// registered with `watch_code`, so a store to it reaches the owner.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn translate<'r>(
    work: &mut Workspace,
    memory: &mut adv_cpu_core::memory::Memory,
    eip: u32,
    stops: &[u32],
    checked: &dyn Fn(u32) -> bool,
    helpers: u32,
    features: Features,
    at: usize,
    stubs: Stubs,
    host: &dyn Fn(u32, u32) -> Option<u32>,
    redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
    admit: &dyn Fn(u32, &[u8]) -> Vec<adv_cpu_core::native_region::NativeRegion>,
    control: u16,
    pe: bool,
) {
    work.unit
        .build(memory, eip, stops, host, redirect, !work.cold);
    work.unit.prepare_regions(memory, admit);
    // As the owner, which keys a unit only by the facts it reads.
    let pe = pe && work.unit.fact_mask() & crate::facts::PE != 0;
    jit::lower_unit(
        &mut work.code,
        &work.unit,
        eip,
        checked,
        helpers,
        features,
        at,
        stubs,
        control,
        pe,
        work.resident_links,
    );
}

impl Workspace {
    #[cfg(native)]
    pub(super) fn placement(&mut self) -> crate::translate::lower::Tier1Placement<'_> {
        let code = &mut self.code;
        crate::translate::lower::Tier1Placement {
            words: code.asm.words_mut(),
            hot_end: code.hot_end,
            far: &code.far,
            sites: &code.sites,
            marks: &code.marks,
            retired: code.retired,
            version: code.version,
            table_positions: &code.table_positions,
            links: &code.links,
            internal_links: &code.internal_links,
            uses_permissions: code.uses_permissions,
            far_overflow: code.far_overflow,
        }
    }

    #[cfg(native)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_tier1(
        &mut self,
        unit: &Unit,
        eip: u32,
        checked: &dyn Fn(u32) -> bool,
        helpers: u32,
        features: Features,
        at: usize,
        stubs: Stubs,
        resident_links: bool,
        facts: Key,
        arrivals: usize,
    ) {
        jit::lower_tier1(
            &mut self.code,
            unit,
            eip,
            checked,
            helpers,
            features,
            at,
            stubs,
            resident_links,
            facts,
            arrivals,
        );
    }
}

#[cfg(native)]
fn computation_facts(proof: &Proof) -> jit::ComputationFacts<'_> {
    jit::ComputationFacts {
        frame_cache: if proof.scope_frame().is_none() {
            proof.frame_cache()
        } else {
            None
        },
        scope_access: proof.scope_frame().map(|frame| frame.access.as_slice()),
        scope_mmx: proof.scoped_mmx(),
        scope_gpr_writes: proof.scoped_gpr_writes(),
        divisions: proof.divisions(),
    }
}

#[cfg(native)]
pub(crate) fn lower_computation_relocatable(
    unit: &Unit,
    code: &mut Code,
    eip: u32,
    features: Features,
    (control, pe, proof): (u16, bool, Option<&Proof>),
) -> Option<jit::RelocatableComputation> {
    let assumptions = proof.map(computation_facts);
    jit::lower_computation_relocatable(unit, code, eip, features, (control, pe, assumptions))
}

#[cfg(all(native, test))]
pub(crate) fn lower_computation<'a>(
    unit: &Unit,
    code: &'a mut Code,
    eip: u32,
    features: Features,
    at: usize,
    stubs: Stubs,
    (control, pe, proof): (u16, bool, Option<&Proof>),
) -> Option<jit::ComputationCode<'a>> {
    let assumptions = proof.map(computation_facts);
    jit::lower_computation(
        unit,
        code,
        eip,
        features,
        at,
        stubs,
        (control, pe, assumptions),
    )
}
