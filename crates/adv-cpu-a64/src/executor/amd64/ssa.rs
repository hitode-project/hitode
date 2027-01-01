//! Private entry to the bodies of AMD64 optimizer forms. The owner calls one
//! outside its linked code. No linked code, branch table or shadow slot ever
//! names such a body.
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
        front::amd64::Instruction,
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
    amd64::{Access, Amd64State, SparseMemory},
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
    /// Arrivals left to the ordinary body before the next attempt.
    skip: u32,
    refusals: u32,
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
            entry,
        })
    }

    pub fn install(self, offset: usize) -> Installed {
        Installed {
            offset,
            #[cfg(test)]
            len: self.words.len() * 4,
            entry: self.entry,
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
        if let Some(slice) = self.slice(root + self.offset, memory, state, fuel, recovery) {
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
        let (admission, mixed) = match &entry.access {
            Access64::Leased { admission, .. } => (admission, false),
            Access64::Mixed(admission) => (admission, true),
            Access64::Guarded { cells, pointer } => {
                let [rsp, rbp] = [state.regs[4], state.regs[5]];
                if pointer.is_some_and(|delta| delta != rbp.wrapping_sub(rsp)) {
                    return None;
                }
                let grants = cells.iter().map(|(span, write)| {
                    let start = rsp.checked_add_signed(span.start.into())?;
                    let end = start.checked_add(u64::from(span.end.abs_diff(span.start)))?;
                    let access = if *write { Access::Write } else { Access::Read };
                    Some((start..end, access))
                });
                let grants: Vec<_> = grants.collect::<Option<_>>()?;
                // Nothing in the slice can change what the lease found.
                // SAFETY: nothing runs under this lease itself.
                unsafe { memory.with_direct_lease(&grants, |_| ()) }?;
                // SAFETY: the words come from `wrap` with guards for this
                // aperture, their sites are in `recovery`, and the cells
                // are open.
                return Some(unsafe {
                    let Entry {
                        count, features, ..
                    } = *entry;
                    recover(root, memory, state, fuel, count, features, recovery)
                });
            }
        };
        let features = self.entry.features;
        let window = memory.aperture()?;
        let start = window.guest_base().0;
        let window = start..start.checked_add(window.width() as u64)?;
        let probes = if admission.counted() { 1 } else { 3 };
        for limit in &PROBES[..probes] {
            let entry = Entry64 {
                regs: &state.regs,
                fs_base: state.fs_base,
                gs_base: state.gs_base,
                window: window.clone(),
                read: &|at, width| {
                    let mut bytes = [0; 8];
                    let value = &mut bytes[..usize::from(width)];
                    memory.read(at, value).ok()?;
                    Some(u64::from_le_bytes(bytes))
                },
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
            let grants: Vec<_> = (slice.grants.into_iter())
                .map(|(span, write)| (span, if write { Access::Write } else { Access::Read }))
                .collect();
            if mixed {
                // As for frame cells, nothing can revoke these grants
                // before the owner returns from the body.
                // SAFETY: no code runs inside the lease.
                if unsafe { memory.with_direct_lease(&grants, |_| ()) }.is_none() {
                    continue;
                }
                // SAFETY: the lease covers the unchecked operands for
                // slice.fuel. All others have guards and recovery sites.
                let mut result = unsafe {
                    recover(
                        root,
                        memory,
                        state,
                        slice.fuel,
                        self.entry.count,
                        features,
                        recovery,
                    )
                };
                // Ordinary code also gets the fuel outside this lease.
                if let Some(rest) = &mut result.rest {
                    *rest += fuel - slice.fuel;
                }
                return Some(result);
            }
            // SAFETY: the words come from `wrap`, and admission computed
            // from this state what the slice's fuel lets the body access.
            let left = unsafe { run(root, memory, state, &grants, slice.fuel, features) };
            if let Some((leave, left)) = left {
                debug_assert_ne!(leave, Leave::Deopt);
                let charged = slice.fuel - left;
                return Some(Slice {
                    iterations: charged.div_ceil(self.entry.count),
                    charged,
                    rest: None,
                    #[cfg(test)]
                    faults: 0,
                });
            }
        }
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
            return self.slice(root + offset, memory, state, fuel, recovery);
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
    let leave = unsafe {
        let entry: unsafe extern "C" fn(*mut Amd64State, *mut Runtime, usize, u64) -> u64 =
            std::mem::transmute(root);
        entry(state, &mut runtime, base, fuel)
    };
    runtime.fp.fold(state);
    (LEAVES[leave as usize], runtime.remaining)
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
