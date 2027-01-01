//! Private entry to the bodies of AMD64 optimizer forms. Neither a link nor
//! a return slot names a private body. A linked backedge can ask the owner
//! for the current body by RIP and run it under an existing proof.
//!
//! A lease of the direct view covers every unchecked access. A guarded
//! body leases its frame cells and a mixed body leases proven streams and
//! tables. Both check their remaining accesses against the aperture. Shared,
//! copied, sparse or device storage and watched writes fault in the direct
//! view. Failed checks and faults continue at the record of their region.
//! Ordinary code runs from there for the rest of the slice.
use super::{
    abi,
    fault::{self, Site},
    fp,
    lower::Window,
    shadow::Runtime,
};
use crate::{
    asm::Asm,
    translate::{
        front::amd64::{FlowControl, Instruction},
        lower::fp_state,
        opt::{
            back::amd64::{Amd64Config, Guards64, Leave, lower_amd64},
            front::amd64::{
                self as front,
                admission::{Admission64, Entry64},
            },
            ir::Func,
        },
    },
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Access, Amd64State, DirectLease, PAGE_SIZE, SparseMemory},
};
use std::ops::Range;

/// The fewest instructions that a slice must have. The owner and its lease
/// cost more than the form saves on fewer.
const LEAST: u64 = 2048;
/// Refusals in a row after which the ordinary body takes over for good.
const REFUSALS: u32 = 8;
/// The slices of a loop whose length admission cannot tell, when a longer one
/// leaves the accessible memory.
const PROBES: [u64; 3] = [u64::MAX, 1024, 256];

/// A form that the compiler worker built from immutable inputs.
pub(super) struct Compiled {
    pub words: Vec<u32>,
    /// By byte offsets in the words. A leased body has none.
    pub sites: Vec<Site>,
    pub linkable: bool,
    entry: Entry,
}

/// The function of a form at any address.
pub(super) struct Function {
    pub words: Vec<u32>,
    pub sites: Vec<Site>,
    /// Whether it may only run with every exception masked.
    pub masked: bool,
}

/// What the owner checks before a slice. It never changes.
struct Entry {
    inputs: u16,
    access: Access64,
    count: u64,
    /// The host features that the words were chosen for.
    features: HostFeatures,
    /// Whether the body needs every exception masked.
    masked: bool,
}

/// How the owner makes the accesses of a body safe.
enum Access64 {
    /// A lease of all of them.
    Leased {
        admission: Admission64,
        /// A profitable guarded body for a table that may be partly mapped.
        guarded: Option<Box<(usize, Entry)>>,
    },
    /// A lease of the proven accesses and recovery for the rest.
    Mixed(Admission64),
    /// A lease of the promoted cells, from RSP. The body checks the others.
    /// RBP less RSP must be as the form took it.
    Guarded {
        cells: Vec<(Range<i32>, bool)>,
        pointer: Option<u64>,
    },
}

/// The owner's fault sites, which cover the body.
#[derive(Clone, Copy)]
pub(super) struct Recovery<'a> {
    /// What the sites' offsets count from.
    pub base: usize,
    pub sites: &'a [Site],
}

/// One slice of a form.
pub(super) struct Slice {
    /// The iterations that it began.
    pub iterations: u64,
    /// The instructions that it completed.
    pub charged: u64,
    /// The fuel for the ordinary code where an access of the form failed.
    pub rest: Option<u64>,
    #[cfg(test)]
    pub faults: usize,
}

/// A form in the code cache, tried when the owner meets its region.
pub(super) struct Installed {
    /// From the root of the region in the same publication.
    offset: usize,
    #[cfg(test)]
    len: usize,
    entry: Entry,
    proof: Option<Proof>,
    reused: bool,
    /// Arrivals left to the ordinary body before the next attempt.
    skip: u32,
    refusals: u32,
}

/// One successful admission. A changed input requires fresh ranges and
/// alias checks, but those ranges may still lie on the same granted pages.
struct Proof {
    lease: DirectLease,
    grants: Vec<(Range<u64>, Access)>,
    regs: [u64; 16],
    fs: u64,
    gs: u64,
    reads: Vec<(u64, u8, u64)>,
    budget: u64,
    fuel: u64,
}

fn read(memory: &SparseMemory, at: u64, width: u8) -> Option<u64> {
    let mut bytes = [0; 8];
    memory.read(at, &mut bytes[..usize::from(width)]).ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// After byte-precise dependency and alias checks, permission is uniform
/// on each guest page. Combine only contiguous pages of the same access.
fn combine(grants: &mut Vec<(Range<u64>, Access)>) {
    grants.sort_unstable_by_key(|(span, access)| (*access == Access::Write, span.start));
    grants.dedup_by(|(next, b), (prev, a)| {
        let page = |at| at / PAGE_SIZE as u64;
        if a != b || page(next.start) > page(prev.end - 1) + 1 {
            return false;
        }
        prev.end = prev.end.max(next.end);
        true
    });
}

impl Proof {
    fn matches(&self, memory: &SparseMemory, state: &Amd64State, mut inputs: u16) -> bool {
        if self.fs != state.fs_base || self.gs != state.gs_base {
            return false;
        }
        while inputs != 0 {
            let i = inputs.trailing_zeros() as usize;
            if state.regs[i] != self.regs[i] {
                return false;
            }
            inputs &= inputs - 1;
        }
        self.reads
            .iter()
            .all(|&(at, width, value)| read(memory, at, width) == Some(value))
    }

    fn covers(&self, grants: &[(Range<u64>, Access)]) -> bool {
        let page = |at| at / PAGE_SIZE as u64;
        // Both lists are ordered by access and address. A shorter slice
        // may leave several disjoint spans inside one original grant.
        let mut old = self.grants.iter().peekable();
        for (span, access) in grants {
            while old
                .next_if(|(prior, a)| a != access || page(prior.end - 1) < page(span.start))
                .is_some()
            {}
            let Some((prior, _)) = old.peek() else {
                return false;
            };
            if page(prior.start) > page(span.start) || page(prior.end - 1) < page(span.end - 1) {
                return false;
            }
        }
        true
    }
}

pub(super) enum Attempt {
    /// The state has moved.
    Ran(Slice),
    /// Nothing has changed, and the ordinary body runs.
    Refused,
    /// The same, for every later arrival too.
    Retired,
}

impl Compiled {
    pub fn new(
        insns: &[Instruction],
        pointer: u64,
        features: HostFeatures,
        window: Option<Window>,
    ) -> Option<Self> {
        let window = window?;
        let mut guards = Guards64 {
            base: window.base,
            bits: window.width.trailing_zeros(),
            frame: None,
            leased: Vec::new(),
        };
        let entry = |access, masked| Entry {
            inputs: match &access {
                Access64::Leased { admission, .. } | Access64::Mixed(admission) => admission.inputs,
                Access64::Guarded { pointer, .. } => (1 << 4) | (u16::from(pointer.is_some()) << 5),
            },
            access,
            count: insns.len() as u64,
            features,
            masked,
        };
        let guarded = |form: front::Guarded64, mut guards: Guards64| {
            guards.frame = Some(form.isolation);
            let access = Access64::Guarded {
                cells: form.cells,
                pointer: form.pointer,
            };
            let body = compile(&form.func, features, Some(&guards))?;
            let entry = entry(access, body.masked);
            Some((body, entry))
        };
        let (function, entry) = if let Some(form) = front::leased(insns, pointer) {
            let mut body = compile(&form.func, features, None)?;
            let mut alternate = None;
            if form.admission.has_lookup()
                && let Some(other) = front::guarded(insns, pointer)
                && let Some((checked, entry)) = guarded(other, guards)
            {
                let offset = body.words.len() * 4;
                body.words.extend(checked.words);
                body.sites.extend(checked.sites.into_iter().map(|mut site| {
                    site.offset += offset;
                    site.resume += offset;
                    site
                }));
                alternate = Some(Box::new((offset, entry)));
            }
            let access = Access64::Leased {
                admission: form.admission,
                guarded: alternate,
            };
            let entry = entry(access, body.masked);
            (body, entry)
        } else if let Some(form) = front::guarded(insns, pointer) {
            guarded(form, guards)?
        } else {
            let form = front::mixed(insns, &mut guards.leased)?;
            let body = compile(&form.func, features, Some(&guards))?;
            let entry = entry(Access64::Mixed(form.admission), body.masked);
            (body, entry)
        };
        Some(Self {
            words: function.words,
            sites: function.sites,
            // Only a single counted exit can bypass short-visit accounting.
            linkable: !entry.masked
                && matches!(&entry.access, Access64::Leased { admission, .. } if admission.counted())
                && insns[..insns.len() - 1]
                    .iter()
                    .all(|i| i.flow_control() == FlowControl::Next),
            entry,
        })
    }

    pub fn install(self, offset: usize) -> Installed {
        Installed {
            offset,
            #[cfg(test)]
            len: self.words.len() * 4,
            entry: self.entry,
            proof: None,
            reused: false,
            skip: 0,
            refusals: 0,
        }
    }
}

impl Installed {
    #[cfg(test)]
    pub fn span(&self, root: usize) -> Range<usize> {
        root + self.offset..root + self.offset + self.len
    }

    /// Runs one slice in the region at `root` if its accesses are granted.
    /// `whole` says that the owner gives a full slice, so that a refusal
    /// speaks for later arrivals.
    pub fn run(
        &mut self,
        root: usize,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        whole: bool,
        recovery: Recovery<'_>,
    ) -> Attempt {
        if self.refusals == REFUSALS {
            return Attempt::Retired;
        }
        if self.skip != 0 {
            self.skip -= 1;
            return Attempt::Refused;
        }
        if fuel < LEAST {
            return Attempt::Refused;
        }
        if let Some(slice) = self.slice(root, memory, state, fuel, recovery) {
            // Admission bounds the work, but an uncounted loop can leave
            // normally after only a few iterations. Price the work it did.
            // A caller-imposed budget is not evidence of a short visit.
            if slice.charged < LEAST && (whole || slice.rest.is_some()) {
                self.refuse();
            } else {
                self.refusals = 0;
            }
            return Attempt::Ran(slice);
        }
        if !whole {
            return Attempt::Refused;
        }
        self.refuse();
        if self.refusals == REFUSALS {
            return Attempt::Retired;
        }
        Attempt::Refused
    }

    pub fn can_link(&self, slice: &Slice) -> bool {
        self.reused
            && slice.charged >= LEAST
            // A linked arrival has already spent at least one iteration.
            && self.proof.as_ref().is_some_and(|p| p.fuel + self.entry.count <= u64::from(crate::policy::worker::COMPUTATION_SLICE))
            && matches!(self.entry.access, Access64::Leased { .. })
    }

    /// A linked arrival may have less fuel than its original owner visit.
    /// Run only if the entire approved slice still fits. Never build a
    /// proof or switch forms while the caller has linked code on the stack.
    pub fn cached(
        &self,
        root: usize,
        memory: &SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        runtime: &mut Runtime,
    ) -> Option<(u64, u64)> {
        let proof = self.proof.as_ref()?;
        if self.refusals != 0
            || proof.fuel > fuel
            || !matches!(self.entry.access, Access64::Leased { .. })
        {
            return None;
        }
        let base = memory.direct_base(proof.lease)?;
        if !proof.matches(memory, state, self.entry.inputs) {
            return None;
        }
        // SAFETY: a linked call selects only a fully leased integer form.
        // The same state inputs under the renewed lease authorize exactly
        // the original fuel, independently of the caller's remaining fuel.
        // This form does not touch FP control or depend on a TLB. Its
        // segment bases and remaining fuel already belong to this chain.
        unsafe { invoke(root + self.offset, state, runtime, base, proof.fuel) };
        let charged = proof.fuel - runtime.remaining;
        Some((charged, charged.div_ceil(self.entry.count)))
    }

    fn refuse(&mut self) {
        self.refusals += 1;
        self.skip = 1 << self.refusals;
    }

    fn slice(
        &mut self,
        root: usize,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        recovery: Recovery<'_>,
    ) -> Option<Slice> {
        let entry = &self.entry;
        if entry.masked && !fp_state::sse_exceptions_masked(state.mxcsr) {
            return None;
        }
        let (base, allowed) = self.authorize(memory, state, fuel)?;
        let entry = &self.entry;
        if matches!(entry.access, Access64::Leased { .. }) {
            // SAFETY: the proof covers every access for this state and
            // budget. No view change can intervene before the call.
            let (leave, left) =
                unsafe { enter(root + self.offset, state, base, allowed, entry.features) };
            debug_assert_ne!(leave, Leave::Deopt);
            let charged = allowed - left;
            return Some(Slice {
                iterations: charged.div_ceil(entry.count),
                charged,
                rest: None,
                #[cfg(test)]
                faults: 0,
            });
        }
        // SAFETY: the same proof covers the unchecked operands. The
        // remaining sites have guards and recovery records in this unit.
        let mut result = unsafe {
            recover(
                root + self.offset,
                memory,
                state,
                allowed,
                entry.count,
                entry.features,
                recovery,
            )
        };
        if let Some(rest) = &mut result.rest {
            *rest += fuel - allowed;
        }
        Some(result)
    }

    fn authorize(
        &mut self,
        memory: &mut SparseMemory,
        state: &Amd64State,
        fuel: u64,
    ) -> Option<(usize, u64)> {
        if let Some(proof) = &self.proof
            && let Some(base) = memory.direct_base(proof.lease)
            && proof.budget == fuel
            && proof.matches(memory, state, self.entry.inputs)
        {
            self.reused = true;
            return Some((base, proof.fuel));
        }
        self.refresh(memory, state, fuel)
    }

    // Keep range construction and its temporaries off the hit path.
    #[inline(never)]
    fn refresh(
        &mut self,
        memory: &mut SparseMemory,
        state: &Amd64State,
        fuel: u64,
    ) -> Option<(usize, u64)> {
        let mut prior = self
            .proof
            .as_mut()
            .filter(|p| memory.direct_base(p.lease).is_some());
        let access = |write| if write { Access::Write } else { Access::Read };
        let mut check = |memory: &mut SparseMemory, mut grants: Vec<(Range<u64>, Access)>| {
            combine(&mut grants);
            if let Some(proof) = &mut prior
                && proof.covers(&grants)
            {
                // Keep the full authorization even when this visit is shorter.
                Some((proof.lease, std::mem::take(&mut proof.grants)))
            } else {
                Some((memory.direct_lease(&grants)?, grants))
            }
        };
        let (lease, grants, reads, allowed) = match &self.entry.access {
            Access64::Guarded { cells, pointer } => {
                let [rsp, rbp] = [state.regs[4], state.regs[5]];
                if pointer.is_some_and(|delta| delta != rbp.wrapping_sub(rsp)) {
                    return None;
                }
                let grants: Vec<_> = cells
                    .iter()
                    .map(|(span, write)| {
                        let start = rsp.checked_add_signed(span.start.into())?;
                        let end = start.checked_add(u64::from(span.end.abs_diff(span.start)))?;
                        Some((start..end, access(*write)))
                    })
                    .collect::<Option<_>>()?;
                let (lease, grants) = check(memory, grants)?;
                (lease, grants, Vec::new(), fuel)
            }
            Access64::Leased { admission, .. } | Access64::Mixed(admission) => {
                let window = memory.aperture()?;
                let start = window.guest_base().0;
                let window = start..start.checked_add(window.width() as u64)?;
                let probes = if admission.counted() { 1 } else { 3 };
                let mut admitted = None;
                for limit in &PROBES[..probes] {
                    let entry = Entry64 {
                        regs: &state.regs,
                        fs_base: state.fs_base,
                        gs_base: state.gs_base,
                        window: window.clone(),
                        read: &|at, width| read(memory, at, width),
                    };
                    let Some(slice) = admission.admit(&entry, fuel, *limit) else {
                        break;
                    };
                    if slice.fuel < LEAST {
                        if *limit == PROBES[0] {
                            return None;
                        }
                        break;
                    }
                    let grants: Vec<_> = slice
                        .grants
                        .into_iter()
                        .map(|(span, write)| (span, access(write)))
                        .collect();
                    if let Some((lease, grants)) = check(memory, grants) {
                        admitted = Some((lease, grants, slice.reads, slice.fuel));
                        break;
                    }
                }
                let Some(admitted) = admitted else {
                    return self.alternate(memory, state, fuel);
                };
                admitted
            }
        };
        self.reused = false;
        self.proof = Some(Proof {
            lease,
            grants,
            regs: state.regs,
            fs: state.fs_base,
            gs: state.gs_base,
            reads,
            budget: fuel,
            fuel: allowed,
        });
        Some((memory.direct_base(lease)?, allowed))
    }

    fn alternate(
        &mut self,
        memory: &mut SparseMemory,
        state: &Amd64State,
        fuel: u64,
    ) -> Option<(usize, u64)> {
        // Actual indices can stay inside a partial table. Switch once on
        // failed admission, never for a short tail or unmasked exceptions.
        if let Access64::Leased { guarded, .. } = &mut self.entry.access
            && let Some(other) = guarded.take()
        {
            let (offset, entry) = *other;
            self.offset += offset;
            #[cfg(test)]
            {
                self.len -= offset;
            }
            self.entry = entry;
            self.proof = None;
            if self.entry.masked && !fp_state::sse_exceptions_masked(state.mxcsr) {
                return None;
            }
            return self.authorize(memory, state, fuel);
        }
        None
    }
}

/// A function `(state, runtime, base, fuel) -> leave`. For [`enter`] its
/// `base` plus a guest address is the host address, and with guards `base`
/// is where the aperture starts.
pub(super) fn compile(
    func: &Func,
    features: HostFeatures,
    guards: Option<&Guards64>,
) -> Option<Function> {
    let body = lower_amd64(func, features, Amd64Config { guards })?;
    let guest = guards.map_or(0, |guards| guards.base);
    let (words, start) = wrap(&body.words, body.status, guest);
    let sites = body.sites.iter().map(|site| Site {
        offset: start + site.offset,
        width: site.width.into(),
        resume: start + site.resume,
        checked: None,
        // Its owner has no lookup to join.
        tlb_rip: None,
        address: fault::Address::Indexed(site.index),
    });
    Some(Function {
        sites: sites.collect(),
        words,
        masked: body.status,
    })
}

/// The function of a body, and the byte offset of the body in it. With
/// `status` the body runs under the guest's FPCR, and what it adds to FPSR is
/// the guest's.
pub(super) fn wrap(body: &[u32], status: bool, guest: u64) -> (Vec<u32>, usize) {
    let mut a = Asm::new();
    abi::enter_private(&mut a, guest);
    if status {
        fp::preheader(&mut a, None);
    }
    let start = a.offset();
    a.emit_all(body);
    if status {
        fp::restore(&mut a);
    }
    abi::leave_private(&mut a);
    (a.finish(), start)
}

const LEAVES: [Leave; 3] = [Leave::Exit, Leave::Fuel, Leave::Deopt];

/// Runs the function at `root`, and returns how it left and the fuel it did
/// not spend.
///
/// # Safety
/// `root` must hold the words of [`wrap`]. `base` plus a guest address must
/// be the host address of every byte the body accesses, and those bytes must
/// stay the guest's own until this returns. `features` must be those the
/// words were made for.
pub(super) unsafe fn enter(
    root: usize,
    state: &mut Amd64State,
    base: usize,
    fuel: u64,
    features: HostFeatures,
) -> (Leave, u64) {
    let mut runtime = Runtime::slice(state, std::ptr::null(), features);
    // SAFETY: the caller vouches for the code and its accesses.
    let leave = unsafe { invoke(root, state, &mut runtime, base, fuel) };
    runtime.fp.fold(state);
    (LEAVES[leave as usize], runtime.remaining)
}

/// # Safety
/// The private entry and all accesses for this fuel must be covered by
/// the current lease. The runtime must belong to this state.
unsafe fn invoke(
    root: usize,
    state: &mut Amd64State,
    runtime: &mut Runtime,
    base: usize,
    fuel: u64,
) -> u64 {
    // SAFETY: the caller supplies a matching live entry.
    unsafe {
        let entry: unsafe extern "C" fn(*mut Amd64State, *mut Runtime, usize, u64) -> u64 =
            std::mem::transmute(root);
        entry(state, runtime, base, fuel)
    }
}

/// Runs a guarded function, whose accesses may fault in the direct view.
///
/// # Safety
/// `root` must hold the function of [`compile`] with guards for the aperture
/// of `memory`, at offsets that `recovery` lists. A lease must cover all
/// unchecked operands, including any frame cells, for `fuel`.
/// `count` is what an iteration charges.
pub(super) unsafe fn recover(
    root: usize,
    memory: &mut SparseMemory,
    state: &mut Amd64State,
    fuel: u64,
    count: u64,
    features: HostFeatures,
    recovery: Recovery<'_>,
) -> Slice {
    let mut runtime = Runtime::slice(state, std::ptr::null(), features);
    let pointer = std::ptr::from_mut(&mut runtime).cast();
    let active = fault::Active {
        base: recovery.base,
        sites: fault::Sites::Private(recovery.sites),
        runtime: pointer as usize,
        soft: Default::default(),
        #[cfg(test)]
        faults: Default::default(),
    };
    // SAFETY: a function of the native ABI, which ignores the last argument.
    let leave = active.run(|| unsafe {
        let function = std::mem::transmute::<
            usize,
            unsafe extern "C" fn(
                *mut Amd64State,
                *mut std::ffi::c_void,
                usize,
                u64,
                *mut SparseMemory,
            ) -> u64,
        >(root);
        memory.enter_native(function, state, pointer, fuel)
    });
    runtime.fp.fold(state);
    let left = runtime.remaining;
    let deopt = LEAVES[leave as usize] == Leave::Deopt;
    Slice {
        iterations: (fuel - left).div_ceil(count),
        charged: fuel - left,
        rest: deopt.then_some(left),
        #[cfg(test)]
        faults: active.faults.get(),
    }
}

/// Runs a form whose accesses all lie within `grants`, or nothing if one of
/// them is not directly accessible.
///
/// # Safety
/// `root` must hold the words of [`wrap`], and from `state` the body must
/// access no byte outside `grants`.
#[cfg(test)]
pub(super) unsafe fn run(
    root: usize,
    memory: &mut SparseMemory,
    state: &mut Amd64State,
    grants: &[(Range<u64>, Access)],
    fuel: u64,
    features: HostFeatures,
) -> Option<(Leave, u64)> {
    // SAFETY: the lease covers the grants, and execution is serial.
    unsafe { memory.with_direct_lease(grants, |base| enter(root, state, base, fuel, features)) }
}
