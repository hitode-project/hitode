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
    abi::{self, Site},
    fault, fp,
    lower::Window,
    plan::{Arrival, Backoff},
    shadow::Runtime,
};
use crate::{
    asm::Asm,
    policy::{
        amd64::{HELD, LEAST, PROBES},
        worker::COMPUTATION_SLICE,
    },
    translate::{
        front::amd64::{FlowControl, Instruction},
        lower::fp_state,
        opt::{
            back::amd64::{Amd64Config, Guards64, Leave, lower_amd64},
            front::amd64::{
                self as front,
                admission::{Admission64, Entry64, Slice64},
            },
            ir::Func,
            same_inputs,
        },
    },
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Access, Amd64State, DirectLease, PAGE_SIZE, SparseMemory},
};
use std::ops::Range;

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
    /// A path across calls. Every memory access has a recovery site.
    Region { looping: bool },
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
    pages: Pages,
    /// The storage that admissions share.
    slice: Slice64,
    backoff: Backoff,
}

/// One successful admission. A changed input requires fresh ranges and
/// alias checks, but those ranges may still lie on the same granted pages.
struct Proof {
    lease: DirectLease,
    regs: [u64; 16],
    fs: u64,
    gs: u64,
    reads: Vec<(u64, u8, u64)>,
    budget: u64,
    fuel: u64,
}

/// Bytes, and whether the form writes them.
type Span = (Range<u64>, bool);

/// The pages that the visits of a form were granted in one view. A moving
/// pointer comes back to them or continues beside them, so a visit checks
/// only the others. Nothing outlives the lease.
#[derive(Default)]
struct Pages {
    lease: Option<DirectLease>,
    /// Ordered and combined, as [`combine`] leaves them.
    held: Vec<Span>,
    missing: Vec<(Range<u64>, Access)>,
}

fn read(memory: &SparseMemory, at: u64, width: u8) -> Option<u64> {
    let mut bytes = [0; 8];
    memory.read(at, &mut bytes[..usize::from(width)]).ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn page(at: u64) -> u64 {
    at / PAGE_SIZE as u64
}

/// After byte-precise dependency and alias checks, permission is uniform
/// on each guest page. Combine only contiguous pages of the same access.
fn combine(spans: &mut Vec<Span>) {
    spans.sort_unstable_by_key(|(span, write)| (*write, span.start));
    spans.dedup_by(|(next, b), (prev, a)| {
        if a != b || page(next.start) > page(prev.end - 1) + 1 {
            return false;
        }
        prev.end = prev.end.max(next.end);
        true
    });
}

/// The parts of `spans` on pages that `held` lacks for the same access. Both
/// are combined, so one pass over them suffices.
fn missing(held: &[Span], spans: &[Span], out: &mut Vec<(Range<u64>, Access)>) {
    out.clear();
    let mut held = held.iter().peekable();
    for (span, write) in spans {
        let access = if *write { Access::Write } else { Access::Read };
        let mut at = span.start;
        while at < span.end {
            while held
                .next_if(|(old, w)| (*w, page(old.end - 1)) < (*write, page(at)))
                .is_some()
            {}
            let next = held.peek().filter(|(_, w)| w == write);
            let start = next.map_or(u64::MAX, |(old, _)| old.start & !(PAGE_SIZE as u64 - 1));
            if at < start {
                out.push((at..span.end.min(start), access));
            }
            let Some((old, _)) = next.filter(|_| start < span.end) else {
                break;
            };
            at = (page(old.end - 1) + 1).saturating_mul(PAGE_SIZE as u64);
        }
    }
}

impl Pages {
    /// A lease of `spans`, which this combines.
    fn grant(&mut self, memory: &mut SparseMemory, spans: &mut Vec<Span>) -> Option<DirectLease> {
        combine(spans);
        let live = (self.lease).filter(|&lease| memory.direct_base(lease).is_some());
        if live.is_none() {
            self.held.clear();
        }
        missing(&self.held, spans, &mut self.missing);
        if self.missing.is_empty() && live.is_some() {
            return live;
        }
        // The view has not changed since the held pages were checked, so the
        // new lease stands for them as well.
        let lease = memory.direct_lease(&self.missing)?;
        self.lease = Some(lease);
        self.held.extend_from_slice(spans);
        combine(&mut self.held);
        if self.held.len() > HELD {
            self.held.clone_from(spans);
        }
        Some(lease)
    }
}

impl Proof {
    fn prefix(&self, entry: &Entry, fuel: u64) -> Option<u64> {
        if fuel == self.budget {
            return Some(self.fuel);
        }
        if fuel > self.budget {
            return None;
        }
        let admission = match &entry.access {
            Access64::Guarded { .. } | Access64::Region { .. } => return Some(fuel),
            Access64::Leased { admission, .. } | Access64::Mixed(admission) => admission,
        };
        // A prefix only narrows the streams covered by the alias and page checks.
        let whole = fuel - fuel % entry.count;
        if whole <= self.fuel {
            return Some(whole);
        }
        // An uncounted loop may have needed a shorter probe. The new
        // budget could admit more iterations than that probe did.
        admission.counted().then_some(self.fuel)
    }

    fn matches(&self, memory: &SparseMemory, state: &Amd64State, inputs: u16) -> bool {
        self.fs == state.fs_base
            && self.gs == state.gs_base
            && same_inputs(&self.regs, &state.regs, inputs)
            && self
                .reads
                .iter()
                .all(|&(at, width, value)| read(memory, at, width) == Some(value))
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
                Access64::Region { .. } => 0,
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
        let (function, entry) = if insns.iter().any(|i| {
            matches!(
                i.flow_control(),
                FlowControl::Call | FlowControl::IndirectCall
            )
        }) {
            let (func, looping) = front::region(insns)?;
            let body = lower(&func, features, Some(&guards))?;
            let entry = entry(Access64::Region { looping }, body.masked);
            (body.private(guards.base), entry)
        } else if let Some(form) = front::leased(insns, pointer) {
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
            pages: Pages::default(),
            slice: Slice64::default(),
            backoff: Backoff::default(),
        }
    }
}

impl Installed {
    #[cfg(test)]
    pub fn reused_proof(&self) -> bool {
        self.reused
    }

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
        match self.backoff.arrive() {
            Arrival::Try => {}
            Arrival::Skip => return Attempt::Refused,
            Arrival::Retire => return Attempt::Retired,
        }
        let (minimum, price_short) = match self.entry.access {
            Access64::Region { looping } => (self.entry.count, looping && whole),
            _ => (LEAST, whole),
        };
        if fuel < minimum {
            return Attempt::Refused;
        }
        if let Some(slice) = self.slice(root, memory, state, fuel, recovery) {
            self.backoff
                .completed(slice.charged, price_short, slice.rest.is_some());
            return Attempt::Ran(slice);
        }
        if !whole {
            return Attempt::Refused;
        }
        if self.backoff.refuse() {
            Attempt::Retired
        } else {
            Attempt::Refused
        }
    }

    pub fn can_link(&self, slice: &Slice) -> bool {
        self.reused
            && slice.charged >= LEAST
            // A linked arrival has already spent at least one iteration.
            && self.proof.as_ref().is_some_and(|p| p.fuel + self.entry.count <= u64::from(COMPUTATION_SLICE))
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
        if !self.backoff.settled()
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
        let allowed = if matches!(entry.access, Access64::Region { .. }) {
            fuel
        } else {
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
            allowed
        };
        let entry = &self.entry;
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
            && let Some(allowed) = proof.prefix(&self.entry, fuel)
            && proof.matches(memory, state, self.entry.inputs)
        {
            if allowed < LEAST {
                return None;
            }
            self.reused = true;
            return Some((base, allowed));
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
        let slice = &mut self.slice;
        let (lease, allowed) = match &self.entry.access {
            Access64::Region { .. } => unreachable!("no lease"),
            Access64::Guarded { cells, pointer } => {
                let [rsp, rbp] = [state.regs[4], state.regs[5]];
                if pointer.is_some_and(|delta| delta != rbp.wrapping_sub(rsp)) {
                    return None;
                }
                slice.reads.clear();
                slice.grants.clear();
                for (span, write) in cells {
                    let start = rsp.checked_add_signed(span.start.into())?;
                    let end = start.checked_add(u64::from(span.end.abs_diff(span.start)))?;
                    slice.grants.push((start..end, *write));
                }
                (self.pages.grant(memory, &mut slice.grants)?, fuel)
            }
            Access64::Leased { admission, .. } | Access64::Mixed(admission) => {
                let window = memory.aperture()?;
                let start = window.guest_base().0;
                let window = start..start.checked_add(window.width() as u64)?;
                let probes = if admission.counted() { 1 } else { PROBES.len() };
                let mut admitted = None;
                for limit in &PROBES[..probes] {
                    let entry = Entry64 {
                        regs: &state.regs,
                        fs_base: state.fs_base,
                        gs_base: state.gs_base,
                        window: window.clone(),
                        read: &|at, width| read(memory, at, width),
                    };
                    if !admission.admit_into(&entry, fuel, *limit, slice) {
                        break;
                    }
                    if slice.fuel < LEAST {
                        if *limit == PROBES[0] {
                            return None;
                        }
                        break;
                    }
                    if let Some(lease) = self.pages.grant(memory, &mut slice.grants) {
                        admitted = Some((lease, slice.fuel));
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
        let reads = self.proof.take().map_or_else(Vec::new, |p| p.reads);
        let reads = std::mem::replace(&mut slice.reads, reads);
        self.proof = Some(Proof {
            lease,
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
    let body = lower(func, features, guards)?;
    Some(body.private(guards.map_or(0, |guards| guards.base)))
}

impl Function {
    fn private(&self, guest: u64) -> Self {
        let (words, start) = wrap(&self.words, self.masked, guest);
        let sites = self
            .sites
            .iter()
            .map(|site| Site {
                offset: start + site.offset,
                resume: start + site.resume,
                ..*site
            })
            .collect();
        Self {
            words,
            sites,
            masked: self.masked,
        }
    }
}

fn lower(func: &Func, features: HostFeatures, guards: Option<&Guards64>) -> Option<Function> {
    let body = lower_amd64(func, features, Amd64Config { guards })?;
    let sites = body.sites.iter().map(|site| Site {
        offset: site.offset,
        width: site.width.into(),
        write: false,
        resume: site.resume,
        checked: None,
        // Its owner has no lookup to join.
        tlb_rip: None,
        address: abi::Address::Indexed(site.index),
    });
    Some(Function {
        sites: sites.collect(),
        words: body.words,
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
    (LEAVES[leave as u32 as usize], runtime.remaining)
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
        soft: [const { std::cell::Cell::new(None) }; 64],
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
    let skipped = leave >> 32;
    let deopt = LEAVES[leave as u32 as usize] == Leave::Deopt;
    Slice {
        iterations: (fuel - left + skipped).div_ceil(count),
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

#[cfg(test)]
mod tests {
    use super::{super::ssa_tests::Random, *};
    use adv_cpu_core::amd64::{GuestVa, Prot};
    use std::collections::BTreeSet;

    const PAGE: u64 = PAGE_SIZE as u64;

    // spec: A64-AMD64-2, A64-AMD64-3
    #[test]
    fn a_short_probe_covers_prefixes_but_does_not_cap_a_new_budget() {
        use super::super::ssa_run_tests::{DATA, SIZE, compiled, executor};

        // mov eax,[rsi]; add [rsp+8],eax; add rsi,4; test eax,eax; jne
        let code = [
            0x8b, 0x06, 0x01, 0x44, 0x24, 8, 0x48, 0x83, 0xc6, 4, 0x85, 0xc0, 0x75, 0xf2,
        ];
        let mut e = executor(&code);
        e.state.regs[6] = DATA + SIZE - 1536 * 4;
        let mut form = compiled(&code, HostFeatures::get()).unwrap().install(0);
        let mut visit = |fuel| {
            let (_, allowed) = form.authorize(&mut e.memory, &e.state, fuel)?;
            Some((allowed, form.reused))
        };
        assert_eq!(visit(2048 * 5), Some((1024 * 5, false)));
        assert_eq!(visit(LEAST), None);
        assert_eq!(visit(3003), Some((3000, true)));
        assert_eq!(visit(2048 * 5), Some((1024 * 5, true)));
        assert_eq!(visit(1500 * 5), Some((1500 * 5, false)));
    }

    // spec: A64-AMD64-2, A64-AMD64-3
    #[test]
    fn only_pages_without_the_same_grant_are_missing() {
        let mut r = Random(0x5eed_0031);
        let pages = |spans: &[Span]| -> BTreeSet<(u64, bool)> {
            let all = spans.iter();
            all.flat_map(|(s, write)| (page(s.start)..=page(s.end - 1)).map(|n| (n, *write)))
                .collect()
        };
        let mut spans = |most: usize| {
            let mut spans: Vec<Span> = (0..r.below(most))
                .map(|_| {
                    let start = r.below(40 * PAGE_SIZE) as u64;
                    (start..start + 1 + r.below(12_000) as u64, r.below(2) == 0)
                })
                .collect();
            let before = pages(&spans);
            combine(&mut spans);
            assert_eq!(pages(&spans), before);
            spans
        };
        for _ in 0..5000 {
            let (held, visit) = (spans(8), spans(6));
            let mut out = Vec::new();
            missing(&held, &visit, &mut out);
            let out: Vec<Span> = (out.into_iter())
                .map(|(span, access)| (span, access == Access::Write))
                .collect();
            for (span, write) in &out {
                let inside =
                    |(s, w): &Span| w == write && s.start <= span.start && span.end <= s.end;
                assert!(span.start < span.end && visit.iter().any(inside));
            }
            let expected = &pages(&visit) - &pages(&held);
            assert_eq!(pages(&out), expected, "{held:x?} {visit:x?}");
        }
    }

    // spec: A64-AMD64-2, A64-AMD64-3
    #[test]
    fn held_pages_are_bounded_and_end_with_their_view() {
        let mut memory = SparseMemory::with_aperture(128, GuestVa(0), 1 << 20).unwrap();
        memory.map_zeroed(0, 96 * PAGE, Prot::RW.into()).unwrap();
        let mut pages = Pages::default();
        let mut visit = |memory: &mut SparseMemory, n: u64, write| {
            let before = memory.lease_page_checks;
            let mut spans = vec![(n * PAGE + 8..n * PAGE + 16, write)];
            let granted = pages.grant(memory, &mut spans).is_some();
            assert!(pages.held.len() <= HELD);
            (granted, memory.lease_page_checks - before)
        };
        // Every other page, so that none of them combine.
        for n in 0..HELD as u64 {
            assert_eq!(visit(&mut memory, 2 * n, false), (true, 1));
        }
        for n in 0..HELD as u64 {
            assert_eq!(visit(&mut memory, 2 * n, false), (true, 0));
        }
        // A read does not stand for a write.
        assert_eq!(visit(&mut memory, 0, true), (true, 1));
        // That was one too many, so only the latest visit is left.
        assert_eq!(visit(&mut memory, 0, true), (true, 0));
        assert_eq!(visit(&mut memory, 2, false), (true, 1));
        // An unmapped page is refused and takes nothing with it.
        assert_eq!(visit(&mut memory, 100, false), (false, 1));
        assert_eq!(visit(&mut memory, 2, false), (true, 0));
        // Any change of the view ends all of them.
        memory.protect(0, PAGE, Prot::READ.into()).unwrap();
        assert_eq!(visit(&mut memory, 0, true), (false, 1));
        assert_eq!(visit(&mut memory, 2, false), (true, 1));
    }
}
