//! Landing pads publish the resident register file at the faulting guest RIP.
use super::abi::{Address, BASE, PTR, RUN, STACK, Site};
use crate::cache::CHUNK;
use adv_cpu_core::execution_abi::HostContextSnapshot;
use std::cell::Cell;
use std::mem::MaybeUninit;

/// Linked execution can cross chunks. A private optimizer body cannot.
pub(super) enum Sites<'a> {
    /// The owner supplies the chunk lookup only for the fault path.
    /// Each chunk keeps split-hot sites and contiguous/extra sites in two
    /// independently sorted streams so placement stays O(1).
    Linked(&'a dyn Fn(usize) -> Option<(&'a [Site], &'a [Site])>),
    Private(&'a [Site]),
}

pub(super) type SoftFault<'a> = (&'a Site, u64, u8);

const SOFT_CAP: usize = 64;

pub(super) struct Active<'a> {
    pub base: usize,
    pub sites: Sites<'a>,
    pub runtime: usize,
    pub soft_len: Cell<usize>,
    soft: [Cell<MaybeUninit<SoftFault<'a>>>; SOFT_CAP],
    #[cfg(test)]
    pub faults: Cell<usize>,
}

thread_local! {
    static ACTIVE: Cell<*const Active<'static>> = const { Cell::new(std::ptr::null()) };
}

impl<'a> Active<'a> {
    #[inline(always)]
    pub fn new(base: usize, sites: Sites<'a>, runtime: usize) -> Self {
        Self {
            base,
            sites,
            runtime,
            soft_len: Cell::new(0),
            soft: [const { Cell::new(MaybeUninit::uninit()) }; SOFT_CAP],
            #[cfg(test)]
            faults: Cell::new(0),
        }
    }

    #[inline]
    pub fn has_soft_faults(&self) -> bool {
        self.soft_len.get() != 0
    }

    /// Iterate over all recorded soft faults (`0..soft_len`).
    #[inline]
    pub fn soft_faults(&self) -> impl Iterator<Item = SoftFault<'a>> + '_ {
        let len = self.soft_len.get().min(SOFT_CAP);
        self.soft[..len].iter().map(|slot| {
            // SAFETY: slots `0..len` are initialized before `soft_len` is incremented.
            unsafe { slot.get().assume_init() }
        })
    }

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
            // and sorted sites.
            let Some(active) = (unsafe { slot.get().as_ref() }) else {
                return 0;
            };
            if snapshot.gpr[RUN.number() as usize] as usize != active.runtime {
                return 0;
            }
            let offset = pc.wrapping_sub(active.base);
            let (primary, extra): (&[Site], &[Site]) = match active.sites {
                Sites::Private(sites) => (sites, &[]),
                Sites::Linked(chunks) => {
                    let Some(pair) = chunks(offset / CHUNK) else {
                        return 0;
                    };
                    pair
                }
            };
            let site = if let Ok(n) = primary.binary_search_by_key(&offset, |s| s.offset) {
                &primary[n]
            } else if let Ok(n) = extra.binary_search_by_key(&offset, |s| s.offset) {
                &extra[n]
            } else {
                return 0;
            };
            let start = match site.address {
                Address::Stack(delta) => {
                    snapshot.gpr[STACK.number() as usize].wrapping_add_signed(delta)
                }
                Address::Indexed(index) => snapshot.gpr[BASE.number() as usize]
                    .wrapping_add(snapshot.gpr[index.number() as usize]),
                Address::Offset(delta) => {
                    snapshot.gpr[PTR.number() as usize].wrapping_add_signed(delta)
                }
                Address::Pointer => snapshot.gpr[PTR.number() as usize],
            };
            let delta = address.wrapping_sub(start as usize);
            if delta >= site.width as usize {
                return 0;
            }
            #[cfg(test)]
            active.faults.set(active.faults.get().wrapping_add(1));
            if site.tlb_rip.is_some() {
                let guest_addr = start.wrapping_sub(snapshot.gpr[BASE.number() as usize]);
                // Signal context: bounded, allocation-free, one slot per PC.
                let len = active.soft_len.get().min(SOFT_CAP);
                let mut found = false;
                for slot in &active.soft[..len] {
                    // SAFETY: slots `0..len` were initialized before `soft_len` reached `len`.
                    let (previous, _, hits) = unsafe { slot.get().assume_init() };
                    if previous.offset == offset {
                        slot.set(MaybeUninit::new((site, guest_addr, hits.saturating_add(1))));
                        found = true;
                        break;
                    }
                }
                if !found && len < SOFT_CAP {
                    active.soft[len].set(MaybeUninit::new((site, guest_addr, 1)));
                    active.soft_len.set(len + 1);
                }
            }
            active.base + site.resume
        })
        .unwrap_or(0)
}
