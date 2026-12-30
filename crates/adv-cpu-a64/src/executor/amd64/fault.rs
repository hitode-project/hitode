//! Each guest access targets scratch registers. Committed cold registers and
//! XMMs are already canonical. The landing pad spills HOT and FLAGS according
//! to the fixed native ABI, then the owner retries at the exact guest RIP.
use super::abi::{EA, PTR, RUN};
use adv_cpu_core::execution_abi::HostContextSnapshot;
use std::cell::Cell;

#[derive(Clone, Copy)]
pub(super) struct Site {
    pub offset: usize,
    pub rip: u64,
    pub width: u32,
    pub resume: usize,
    /// Plain MOV stores have no other effect and can complete through the
    /// checked owner using the staged x1 value from the signal snapshot.
    pub store_next: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct Refusal {
    pub site: Site,
    pub linear: u64,
    pub value: u64,
}

pub(super) struct Active<'a> {
    pub base: usize,
    pub sites: &'a [Site],
    pub runtime: usize,
    pub fault: Cell<Option<Refusal>>,
}

thread_local! {
    static ACTIVE: Cell<*const Active<'static>> = const { Cell::new(std::ptr::null()) };
}

impl Active<'_> {
    pub fn run<T>(&self, body: impl FnOnce() -> T) -> T {
        ACTIVE.with(|slot| {
            let old = slot.replace(std::ptr::from_ref(self).cast());
            let result = body();
            slot.set(old);
            result
        })
    }
}

pub(super) unsafe fn redirect(pc: usize, address: usize, snapshot: &HostContextSnapshot) -> usize {
    ACTIVE
        .try_with(|slot| {
            // SAFETY: installed for a synchronous native call with immutable code
            // and sorted sites. Only this interrupted thread writes the fault cell.
            let Some(active) = (unsafe { slot.get().as_ref() }) else {
                return 0;
            };
            if snapshot.gpr[RUN.number() as usize] as usize != active.runtime {
                return 0;
            }
            let Ok(n) = active
                .sites
                .binary_search_by_key(&pc.wrapping_sub(active.base), |s| s.offset)
            else {
                return 0;
            };
            let site = active.sites[n];
            let start = snapshot.gpr[PTR.number() as usize];
            let delta = address.wrapping_sub(start as usize);
            if delta >= site.width as usize {
                return 0;
            }
            active.fault.set(Some(Refusal {
                site,
                linear: snapshot.gpr[EA.number() as usize],
                value: snapshot.gpr[1],
            }));
            active.base + site.resume
        })
        .unwrap_or(0)
}
