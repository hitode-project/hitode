//! Guest counters retain one Objects owner until both public and internal
//! references vanish. The storage is worker-confined and survives guest unmap.
use super::*;
use adv_cpu::backend::{GuestExt, Prot};
use std::cell::Cell;
use std::rc::Rc;

pub use adv_machine::GuestWord as GuestReferences;

pub(super) enum GuestCounter {
    Public(GuestReferences),
    Shared(Rc<BindingReferences>),
}

impl std::ops::Deref for GuestCounter {
    type Target = GuestReferences;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Public(counter) => counter,
            Self::Shared(counts) => &counts.public,
        }
    }
}

/// The execution owner can change a binding without borrowing Objects. The
/// public counter and all bindings keep the same single table owner alive.
pub struct BindingReferences {
    public: GuestReferences,
    pub(super) internal: Cell<u32>,
}

impl BindingReferences {
    pub(super) fn retain(&self) -> bool {
        let limit = self.public.limit();
        if self.public.load() >= limit {
            return false;
        }
        self.public.set_limit(limit - 1);
        self.internal.set(self.internal.get() + 1);
        true
    }

    pub(super) fn is_final(&self) -> bool {
        self.internal.get() == 1 && self.public.load() == 0
    }

    pub(super) fn release(&self) {
        self.internal.set(self.internal.get() - 1);
        self.public.set_limit(self.public.limit() + 1);
    }

    /// Acquire the entire incoming set before releasing any outgoing slot.
    /// A public owner on each outgoing object excludes destruction even when
    /// several slots bind the same object. Leave zero edges to the handler.
    pub fn replace(changes: &[(Option<&Self>, Option<&Self>)]) -> bool {
        for (i, &(old, new)) in changes.iter().enumerate() {
            if old.is_some_and(|o| o.public.load() == 0) || new.is_some_and(|n| !n.retain()) {
                for (_, acquired) in &changes[..i] {
                    if let Some(counts) = acquired {
                        counts.release();
                    }
                }
                return false;
            }
        }
        for (old, _) in changes {
            if let Some(counts) = old {
                counts.release();
            }
        }
        true
    }
}

impl Com {
    /// Enroll a guest-counted object before publishing its first binding.
    pub fn share_bindings<T: Any>(
        &self,
        objects: &mut Objects,
        id: ComIdentity<T>,
    ) -> Option<Rc<BindingReferences>> {
        let object = objects.owned_in_mut(self.namespace, id)?;
        if object.internal != 0 || !object.separate.is_empty() {
            return None;
        }
        let counts = match object.guest.take()? {
            GuestCounter::Public(public) => Rc::new(BindingReferences {
                public,
                internal: Cell::new(0),
            }),
            GuestCounter::Shared(counts) => counts,
        };
        object.guest = Some(GuestCounter::Shared(counts.clone()));
        Some(counts)
    }

    /// A borrowed surface delegates public references to its controlling texture.
    /// Its own internal metadata ownership remains independent.
    pub fn alias_guest<T: Any>(
        &self,
        env: &mut Env<'_>,
        id: ComIdentity<T>,
        parent: ComIdentity<T>,
    ) {
        let Some(address) = self
            .object(&env.sys.objects, parent)
            .and_then(|o| o.guest.as_ref())
            .map(|c| c.address)
        else {
            return;
        };
        let pointers: Vec<_> = self
            .object(&env.sys.objects, id)
            .unwrap()
            .aliases
            .iter()
            .copied()
            .collect();
        for pointer in pointers {
            let _ = env.cpu.write_u32(pointer + 4, address);
        }
    }
    /// Interfaces reserve a zeroed second word for their shared counter address.
    /// Unsupported CPU backends keep ordinary vtable handlers via that zero word.
    pub fn enable_guest<T: Any>(&self, env: &mut Env<'_>, id: ComIdentity<T>) -> bool {
        let Some(object) = self.object(&env.sys.objects, id) else {
            return false;
        };
        if object.guest.is_some() {
            return true;
        }
        if self.references(&env.sys.objects, id) != Some(1)
            || env.sys.objects.reference_limit() != u32::MAX
        {
            return false;
        }
        let pointers: Vec<_> = object.aliases.iter().copied().collect();
        if pointers
            .iter()
            .any(|p| !env.cpu.accessible(p + 4, 4, Prot::WRITE))
        {
            return false;
        }
        let limit = u32::MAX - pointers.len() as u32 - object.internal;
        let separate: Vec<_> = object.separate.keys().copied().collect();
        let mut counters = Vec::new();
        for _ in 0..=separate.len() {
            let Some(counter) = env.sys.guest_words.allocate(env.cpu, &mut env.sys.vm) else {
                return false;
            };
            counter.set_limit(limit);
            counters.push(counter);
        }
        let shared = counters.pop().unwrap();
        shared.store(self.shared(&env.sys.objects, id).unwrap());
        for pointer in pointers {
            let address = separate
                .iter()
                .position(|&p| p == pointer)
                .map_or(shared.address, |at| counters[at].address);
            // All complete ranges were checked before any publication.
            env.cpu
                .write_u32(pointer + 4, address)
                .expect("validated COM header");
        }
        let object = env.sys.objects.owned_mut(id).unwrap();
        for (count, counter) in object.separate.values_mut().zip(counters) {
            counter.store(count.host);
            count.guest = Some(counter);
        }
        object.guest = Some(GuestCounter::Public(shared));
        true
    }
}
