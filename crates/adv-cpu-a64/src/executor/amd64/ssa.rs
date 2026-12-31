//! Private entry to the bodies of AMD64 optimizer forms. The owner calls one
//! outside its linked code, for registers alone or under a lease of the
//! direct view that covers every access. No linked code, branch table or
//! shadow slot ever names such a body.
use super::{abi, fp, shadow::Runtime};
use crate::{
    asm::Asm,
    translate::{
        front::amd64::Instruction,
        lower::fp_state,
        opt::{
            back::amd64::{Amd64Config, Leave, lower_amd64},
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
    entry: Entry,
}

/// What the owner checks before a slice. It never changes.
struct Entry {
    admission: Admission64,
    count: u64,
    /// The host features that the words were chosen for.
    features: HostFeatures,
    /// Whether the body needs every exception masked.
    masked: bool,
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
    /// The state has moved. The slice began this many iterations.
    Ran(u64),
    /// Nothing has changed, and the ordinary body runs.
    Refused,
    /// The same, for every later arrival too.
    Retired,
}

impl Compiled {
    pub fn new(insns: &[Instruction], pointer: u64, features: HostFeatures) -> Option<Self> {
        let form = front::leased(insns, pointer)?;
        let (words, masked) = compile(&form.func, features)?;
        let entry = Entry {
            admission: form.admission,
            count: insns.len() as u64,
            features,
            masked,
        };
        Some(Self { words, entry })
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
    ) -> Attempt {
        if self.skip != 0 {
            self.skip -= 1;
            return Attempt::Refused;
        }
        if fuel < LEAST {
            return Attempt::Refused;
        }
        if let Some(charged) = self.slice(root + self.offset, memory, state, fuel) {
            self.refusals = 0;
            return Attempt::Ran(charged.div_ceil(self.entry.count));
        }
        if !whole {
            return Attempt::Refused;
        }
        self.refusals += 1;
        if self.refusals == REFUSALS {
            return Attempt::Retired;
        }
        self.skip = 1 << self.refusals;
        Attempt::Refused
    }

    fn slice(
        &self,
        root: usize,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
    ) -> Option<u64> {
        let Entry {
            admission,
            features,
            masked,
            ..
        } = &self.entry;
        if *masked && !fp_state::sse_exceptions_masked(state.mxcsr) {
            return None;
        }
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
            let slice = admission.admit(&entry, fuel, *limit)?;
            if slice.fuel < LEAST {
                return None;
            }
            let grants: Vec<_> = (slice.grants.into_iter())
                .map(|(span, write)| (span, if write { Access::Write } else { Access::Read }))
                .collect();
            // SAFETY: the words come from `wrap`, and admission computed
            // from this state what the slice's fuel lets the body access.
            let left = unsafe { run(root, memory, state, &grants, slice.fuel, *features) };
            if let Some((leave, left)) = left {
                debug_assert_ne!(leave, Leave::Deopt);
                return Some(slice.fuel - left);
            }
        }
        None
    }
}

/// A function `(state, runtime, base, fuel) -> leave` at any address, and
/// whether it may only run with every exception masked.
pub(super) fn compile(func: &Func, features: HostFeatures) -> Option<(Vec<u32>, bool)> {
    let config = Amd64Config { recoverable: false };
    let body = lower_amd64(func, features, config)?;
    Some((wrap(&body.words, body.status), body.status))
}

/// With `status` the body runs under the guest's FPCR, and what it adds to
/// FPSR is the guest's.
pub(super) fn wrap(body: &[u32], status: bool) -> Vec<u32> {
    let mut a = Asm::new();
    abi::enter_private(&mut a);
    if status {
        fp::preheader(&mut a, None);
    }
    a.emit_all(body);
    if status {
        fp::restore(&mut a);
    }
    abi::leave_private(&mut a);
    a.finish()
}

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
    let leave = [Leave::Exit, Leave::Fuel, Leave::Deopt][leave as usize];
    (leave, runtime.remaining)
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
