//! Landing pads publish the resident register file at the faulting guest RIP.
use super::abi::{BASE, PTR, RUN, STACK};
use super::store::Chunk;
use crate::cache::CHUNK;
use adv_cpu_core::execution_abi::HostContextSnapshot;
use std::cell::Cell;

#[derive(Clone, Copy)]
pub(super) enum Address {
    Pointer,
    Stack(i64),
    Indexed(crate::encode::Reg),
}

#[derive(Clone, Copy)]
pub(super) struct Site {
    pub offset: usize,
    pub width: u32,
    pub resume: usize,
    pub checked: Option<crate::asm::Label>,
    pub tlb_rip: Option<u64>,
    pub address: Address,
}

/// Linked execution can cross chunks. A private optimizer body cannot.
pub(super) enum Sites<'a> {
    Linked(&'a [Chunk]),
    Private(&'a [Site]),
}

pub(super) struct Active<'a> {
    pub base: usize,
    pub sites: Sites<'a>,
    pub runtime: usize,
    pub soft: [Cell<Option<&'a Site>>; 16],
    #[cfg(test)]
    pub faults: Cell<usize>,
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
            // and sorted sites.
            let Some(active) = (unsafe { slot.get().as_ref() }) else {
                return 0;
            };
            if snapshot.gpr[RUN.number() as usize] as usize != active.runtime {
                return 0;
            }
            let offset = pc.wrapping_sub(active.base);
            let sites = match active.sites {
                Sites::Private(sites) => sites,
                Sites::Linked(chunks) => {
                    let Some(chunk) = chunks.get(offset / CHUNK) else {
                        return 0;
                    };
                    &chunk.sites
                }
            };
            let Ok(n) = sites.binary_search_by_key(&offset, |s| s.offset) else {
                return 0;
            };
            let site = &sites[n];
            let start = match site.address {
                Address::Stack(delta) => {
                    snapshot.gpr[STACK.number() as usize].wrapping_add_signed(delta)
                }
                Address::Indexed(index) => snapshot.gpr[BASE.number() as usize]
                    .wrapping_add(snapshot.gpr[index.number() as usize]),
                Address::Pointer => snapshot.gpr[PTR.number() as usize],
            };
            let delta = address.wrapping_sub(start as usize);
            if delta >= site.width as usize {
                return 0;
            }
            #[cfg(test)]
            active.faults.set(active.faults.get().wrapping_add(1));
            if site.tlb_rip.is_some() {
                // Signal context: bounded, allocation-free, one slot per PC.
                for slot in &active.soft {
                    match slot.get() {
                        Some(previous) if previous.offset != offset => continue,
                        None => slot.set(Some(site)),
                        _ => {}
                    }
                    break;
                }
            }
            active.base + site.resume
        })
        .unwrap_or(0)
}
