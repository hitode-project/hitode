//! Guest counters retain one Objects owner until both public and internal
//! references vanish. The storage is worker-confined and survives guest unmap.
use super::*;
use crate::guest::GuestPtr64;
use adv_cpu::amd64::{GuestAddressSpace, MemoryError};
use adv_cpu::backend::{Guest, MemFault, Prot};
use std::cell::Cell;
use std::rc::Rc;

pub use adv_machine::GuestWord as GuestReferences;

/// How an object lays out its guest interfaces and their vtables. Each interface
/// starts with its vtable pointer, followed by the address of its shared
/// reference counter; both fields and every vtable slot are one pointer wide.
///
/// Interface pointers are `u32` keys in either layout, so 64-bit headers must
/// lie below 4 GiB for now, although their vtables may lie anywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterfaceLayout {
    #[default]
    Win32,
    Win64,
}

impl InterfaceLayout {
    pub const fn pointer_size(self) -> u32 {
        match self {
            Self::Win32 => 4,
            Self::Win64 => 8,
        }
    }
    /// Where an interface keeps its counter address: right after the vtable pointer.
    pub const fn counter_offset(self) -> u32 {
        self.pointer_size()
    }
    /// Bytes an interface reserves, zeroed past the vtable pointer.
    pub const fn header_size(self) -> u32 {
        2 * self.pointer_size()
    }
    /// Offset of method `slot` in a vtable.
    pub const fn slot_offset(self, slot: u16) -> u32 {
        slot as u32 * self.pointer_size()
    }
    /// Whether an interface may live at `pointer`: non-null, pointer-aligned,
    /// and with its whole header below 4 GiB. Field addresses of an admitted
    /// interface therefore never wrap.
    pub(super) const fn admits(self, pointer: u32) -> bool {
        pointer != 0
            && pointer & (self.pointer_size() - 1) == 0
            && pointer.checked_add(self.header_size() - 1).is_some()
    }
    /// Counters live below 4 GiB, so a 64-bit field holds a zero-extended address.
    fn write_counter(
        self,
        cpu: &mut dyn Guest,
        interface: u32,
        counter: u32,
    ) -> Result<(), MemFault> {
        let field = interface + self.counter_offset();
        match self {
            Self::Win32 => cpu.write(field, &counter.to_le_bytes()),
            Self::Win64 => cpu.write(field, &u64::from(counter).to_le_bytes()),
        }
    }
}

/// The header of an [`InterfaceLayout::Win64`] interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct Header64 {
    /// May point anywhere in the address space, as may the methods it lists.
    pub vtable: GuestPtr64<u64>,
    /// The shared count, or null while the host counts references.
    pub counter: GuestPtr64<u32>,
}

const _: () = {
    let layout = InterfaceLayout::Win64;
    assert!(core::mem::size_of::<Header64>() == layout.header_size() as usize);
    assert!(core::mem::offset_of!(Header64, counter) == layout.counter_offset() as usize);
};

impl GuestPtr64<Header64> {
    /// The key [`Com`] knows this interface by, if a whole aligned header at
    /// this address lies below 4 GiB.
    pub fn key(self) -> Option<u32> {
        let key = self.narrow()?.addr();
        InterfaceLayout::Win64.admits(key).then_some(key)
    }

    /// The code address of method `slot`. An interface the guest implements
    /// may lie anywhere and has no counter, so only its vtable pointer is read.
    /// A null vtable has no methods, though a high slot of one would lie past
    /// the unmapped low pages.
    pub fn method(self, space: &GuestAddressSpace, slot: u16) -> Result<u64, MemoryError> {
        let vtable = self.cast::<GuestPtr64<u64>>().read(space)?;
        if vtable.is_null() {
            return Err(MemoryError::Unmapped(0));
        }
        vtable
            .offset(u64::from(slot))
            .ok_or(MemoryError::AddressOverflow)?
            .read(space)
    }
}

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
        let object = self.object(&env.sys.objects, id).unwrap();
        let layout = object.layout;
        let pointers: Vec<_> = object.aliases.iter().copied().collect();
        for pointer in pointers {
            let _ = layout.write_counter(env.cpu, pointer, address);
        }
    }
    /// Interfaces reserve a zeroed second field for their shared counter address
    /// ([`InterfaceLayout`]). Unsupported CPU backends keep ordinary vtable
    /// handlers via that zero field.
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
        let layout = object.layout;
        if pointers.iter().any(|p| {
            !env.cpu.accessible(
                p + layout.counter_offset(),
                layout.pointer_size(),
                Prot::WRITE,
            )
        }) {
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
            layout
                .write_counter(env.cpu, pointer, address)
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
