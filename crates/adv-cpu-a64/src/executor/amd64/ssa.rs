//! Private entry to the bodies of AMD64 optimizer forms. The owner calls one
//! outside its linked code, for registers alone or under a lease of the
//! direct view that covers every access.
use super::{abi, shadow::Runtime};
use crate::{
    asm::Asm,
    translate::opt::{
        back::amd64::{Amd64Config, Leave, lower_amd64},
        ir::Func,
    },
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Access, Amd64State, SparseMemory},
};
use std::ops::Range;

/// A function `(state, runtime, base, fuel) -> leave` at any address.
pub(super) fn compile(func: &Func, features: HostFeatures) -> Option<Vec<u32>> {
    let config = Amd64Config { recoverable: false };
    Some(wrap(&lower_amd64(func, features, config)?.words))
}

pub(super) fn wrap(body: &[u32]) -> Vec<u32> {
    let mut a = Asm::new();
    abi::enter_private(&mut a);
    a.emit_all(body);
    abi::leave_private(&mut a);
    a.finish()
}

/// Runs the function at `root`, and returns how it left and the fuel it did
/// not spend.
///
/// # Safety
/// `root` must hold the words of [`wrap`]. `base` plus a guest address must
/// be the host address of every byte the body accesses, and those bytes must
/// stay the guest's own until this returns.
pub(super) unsafe fn enter(
    root: usize,
    state: &mut Amd64State,
    base: usize,
    fuel: u64,
) -> (Leave, u64) {
    let mut runtime = Runtime::slice(state, std::ptr::null(), HostFeatures::EMPTY);
    // SAFETY: the caller vouches for the code and its accesses.
    let leave = unsafe {
        let entry: unsafe extern "C" fn(*mut Amd64State, *mut Runtime, usize, u64) -> u64 =
            std::mem::transmute(root);
        entry(state, &mut runtime, base, fuel)
    };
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
) -> Option<(Leave, u64)> {
    // SAFETY: the lease covers the grants, and execution is serial.
    unsafe { memory.with_direct_lease(grants, |base| enter(root, state, base, fuel)) }
}
