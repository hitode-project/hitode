//! Pure 64-bit COM interface and vtable allocator over [`Vm64`] / [`GuestVm`].
//!
//! Each Win64 COM interface gets a 16-byte [`Header64`] allocated dynamically
//! below 4 GiB via [`GuestVm::alloc_low`] (so its `u32` key fits [`Com`] and
//! hot direct bodies without any fixed reservation or 32-bit shadow machine).
//! Its 64-bit vtable lives above 4 GiB in [`GuestVm::alloc_storage`], and each
//! slot points either to a direct host body (via [`Host::method`]) or to a
//! 16-byte stub in a single dynamically allocated 64 KiB `RX` stub region.
use super::{Entry, Host, lookup};
use adv_abi::com::Header64;
use adv_abi::guest::GuestPtr64;
use adv_abi::guest::ms_x64::Gpr;
use adv_cpu::GuestMemExt;
use adv_cpu::amd64::{MemoryError, ScalarState};
use adv_machine::amd64::{Placement, RX, Vm64};
use adv_machine::{Ext, GuestVm, ServiceEnv};
use std::collections::{HashMap, HashSet};

const PAGE: u32 = 0x1000;
const INTERFACE: u32 = 16;
const STUB: u64 = 16;
/// 4,095 16-byte stubs + 8-byte gate pointer fit in one 64 KiB `RX` region.
const MAX_METHODS: u32 = 4095;
const STUBS_SIZE: u64 = 0x1_0000;
const GATE_OFFSET: u64 = STUB * MAX_METHODS as u64;

/// Tag left in the high 32 bits of R11 by every COM vtable stub.
const CALLS: u64 = 0xadf0_cadc_0000_0000;

#[derive(Clone, PartialEq, Eq, Hash)]
enum VtableKey {
    Static(&'static str, usize, usize),
    Named(&'static str, &'static str),
    Dynamic(String, Vec<String>),
}

struct MethodSlot {
    name: String,
    entry: Option<Entry>,
}

/// Per-process Win64 COM arena stored in [`Ext`].
pub(crate) struct ComArena64 {
    stubs_base: u64,
    methods: Vec<MethodSlot>,
    method_ids: HashMap<(String, String), u32>,
    tables: HashMap<VtableKey, u64>,
    /// Newly created vtables waiting for direct-body patching via [`Host::method`].
    unpatched: Vec<(u64, String, Vec<String>)>,
    /// Free 16-byte COM header slots below 4 GiB.
    free: Vec<u32>,
    live: HashSet<u32>,
}

impl ComArena64 {
    /// Ensure this process has a live [`ComArena64`] in `ext`, allocating its
    /// single 64 KiB `RX` stub region on first entry.
    pub(crate) fn enter(vm: &mut Vm64, ext: &mut Ext, gate: u64) -> Result<(), MemoryError> {
        if ext.try_get::<Self>().is_some() {
            return Ok(());
        }
        let stubs_base = vm.allocate(Placement::ApertureTopDown, STUBS_SIZE)?;
        let gate_addr = stubs_base.0 + GATE_OFFSET;
        let mut stubs = Vec::with_capacity(GATE_OFFSET as usize + 8);
        for id in 0..MAX_METHODS {
            // mov r11, CALLS | id; jmp [rip + rel32_to_gate]
            stubs.extend_from_slice(&[0x49, 0xbb]);
            stubs.extend_from_slice(&(CALLS | u64::from(id)).to_le_bytes());
            stubs.extend_from_slice(&[0xff, 0x25]);
            let next = stubs_base.0 + stubs.len() as u64 + 4;
            stubs.extend_from_slice(&((gate_addr - next) as u32).to_le_bytes());
        }
        stubs.extend_from_slice(&gate.to_le_bytes());
        let ready = vm
            .memory
            .write(stubs_base.0, &stubs)
            .and_then(|()| vm.protect(stubs_base, STUBS_SIZE, RX));
        if let Err(error) = ready {
            let _ = vm.unmap(stubs_base);
            return Err(error);
        }
        ext.insert(Self {
            stubs_base: stubs_base.0,
            methods: Vec::new(),
            method_ids: HashMap::new(),
            tables: HashMap::new(),
            unpatched: Vec::new(),
            free: Vec::new(),
            live: HashSet::new(),
        });
        Ok(())
    }

    fn method_stub(&mut self, module: &str, name: &str) -> Result<u64, MemoryError> {
        let key = (module.to_owned(), name.to_owned());
        if let Some(&id) = self.method_ids.get(&key) {
            return Ok(self.stubs_base + STUB * u64::from(id));
        }
        let id = u32::try_from(self.methods.len()).map_err(|_| MemoryError::PageLimit)?;
        if id >= MAX_METHODS {
            return Err(MemoryError::PageLimit);
        }
        let entry = lookup(module, name);
        self.methods.push(MethodSlot {
            name: key.1.clone(),
            entry,
        });
        self.method_ids.insert(key, id);
        Ok(self.stubs_base + STUB * u64::from(id))
    }

    fn build_vtable(
        &mut self,
        vm: &mut dyn GuestVm,
        key: VtableKey,
        module: &str,
        methods: &[&str],
    ) -> Result<u64, MemoryError> {
        if let Some(&table) = self.tables.get(&key) {
            return Ok(table);
        }
        let mut slots = Vec::with_capacity(methods.len());
        for &name in methods {
            slots.push(self.method_stub(module, name)?);
        }
        let bytes = u32::try_from(slots.len() * 8).map_err(|_| MemoryError::AddressOverflow)?;
        let table = vm
            .alloc_storage(bytes.max(8), 8)
            .map_err(|_| MemoryError::PageLimit)?;
        if let Err(error) = vm.mem_mut().write(table, bytemuck::cast_slice(&slots)) {
            vm.free_storage(table);
            return Err(MemoryError::Unmapped(error.addr));
        }
        self.tables.insert(key, table);
        self.unpatched.push((
            table,
            module.to_owned(),
            methods.iter().map(|&m| m.to_owned()).collect(),
        ));
        Ok(table)
    }

    fn alloc_slot(&mut self, vm: &mut dyn GuestVm) -> Result<u32, MemoryError> {
        if let Some(key) = self.free.pop() {
            self.live.insert(key);
            return Ok(key);
        }
        let page = vm.alloc_low(PAGE).map_err(|_| MemoryError::PageLimit)?;
        let keys = (page..page + PAGE).step_by(INTERFACE as usize);
        self.free.extend(keys.rev());
        let key = self.free.pop().ok_or(MemoryError::PageLimit)?;
        self.live.insert(key);
        Ok(key)
    }

    fn free_slot(&mut self, key: u32) -> bool {
        let known = self.live.remove(&key);
        if known {
            self.free.push(key);
        }
        known
    }

    /// Allocate a Win64 COM interface header below 4 GiB and point its vtable
    /// at the 64-bit table for `(module, methods)`.
    pub(crate) fn alloc_interface(
        env: &mut ServiceEnv<'_>,
        module: &'static str,
        methods: &'static [&'static str],
    ) -> Option<u32> {
        let arena = env.ext.try_get_mut::<Self>()?;
        let key_tag = VtableKey::Static(module, methods.as_ptr() as usize, methods.len());
        let table = arena.build_vtable(env.vm, key_tag, module, methods).ok()?;
        let key = arena.alloc_slot(env.vm).ok()?;
        let header = Header64 {
            vtable: GuestPtr64::new(table),
            counter: GuestPtr64::default(),
        };
        if env
            .vm
            .mem_mut()
            .write(u64::from(key), bytemuck::bytes_of(&header))
            .is_err()
        {
            arena.free_slot(key);
            return None;
        }
        Some(key)
    }

    /// Allocate a Win64 COM interface with a dynamically supplied method list.
    #[cfg(test)]
    pub(crate) fn alloc_interface_dynamic(
        vm: &mut dyn GuestVm,
        ext: &mut Ext,
        module: &str,
        methods: &[&str],
    ) -> Option<u32> {
        let arena = ext.try_get_mut::<Self>()?;
        let key_tag = VtableKey::Dynamic(
            module.to_owned(),
            methods.iter().map(|&m| m.to_owned()).collect(),
        );
        let table = arena.build_vtable(vm, key_tag, module, methods).ok()?;
        let key = arena.alloc_slot(vm).ok()?;
        let header = Header64 {
            vtable: GuestPtr64::new(table),
            counter: GuestPtr64::default(),
        };
        if vm
            .mem_mut()
            .write(u64::from(key), bytemuck::bytes_of(&header))
            .is_err()
        {
            arena.free_slot(key);
            return None;
        }
        Some(key)
    }

    /// Allocate a Win64 COM interface header below 4 GiB, lazily building and
    /// caching its 64-bit vtable under `(module, face)`.
    pub(crate) fn alloc_interface_named<F, S>(
        env: &mut ServiceEnv<'_>,
        module: &'static str,
        face: &'static str,
        methods: F,
    ) -> Option<u32>
    where
        F: FnOnce() -> Vec<S>,
        S: AsRef<str>,
    {
        let arena = env.ext.try_get_mut::<Self>()?;
        let key_tag = VtableKey::Named(module, face);
        let table = if let Some(&existing) = arena.tables.get(&key_tag) {
            existing
        } else {
            let list = methods();
            let refs: Vec<&str> = list.iter().map(AsRef::as_ref).collect();
            arena.build_vtable(env.vm, key_tag, module, &refs).ok()?
        };
        let key = arena.alloc_slot(env.vm).ok()?;
        let header = Header64 {
            vtable: GuestPtr64::new(table),
            counter: GuestPtr64::default(),
        };
        if env
            .vm
            .mem_mut()
            .write(u64::from(key), bytemuck::bytes_of(&header))
            .is_err()
        {
            arena.free_slot(key);
            return None;
        }
        Some(key)
    }

    /// Build or fetch a 64-bit vtable for `(module, methods)`.
    pub(crate) fn ensure_vtable_dynamic(
        env: &mut ServiceEnv<'_>,
        module: &str,
        methods: &[String],
    ) -> Option<u64> {
        let arena = env.ext.try_get_mut::<Self>()?;
        let key_tag = VtableKey::Dynamic(module.to_owned(), methods.to_vec());
        let refs: Vec<&str> = methods.iter().map(String::as_str).collect();
        arena.build_vtable(env.vm, key_tag, module, &refs).ok()
    }

    /// Pop an unallocated 16-byte COM header slot below 4 GiB without marking it live yet.
    pub(crate) fn pop_raw_slot(env: &mut ServiceEnv<'_>) -> Option<u32> {
        let arena = env.ext.try_get_mut::<Self>()?;
        if let Some(key) = arena.free.pop() {
            return Some(key);
        }
        let page = env.vm.alloc_low(PAGE).ok()?;
        let keys = (page..page + PAGE).step_by(INTERFACE as usize);
        arena.free.extend(keys.rev());
        arena.free.pop()
    }

    /// Return an unused raw COM header slot to the free list.
    pub(crate) fn push_raw_slot(ext: &mut Ext, key: u32) {
        if let Some(arena) = ext.try_get_mut::<Self>() {
            arena.free.push(key);
        }
    }

    /// Record a previously reserved slot as live.
    pub(crate) fn mark_live(ext: &mut Ext, key: u32) {
        if let Some(arena) = ext.try_get_mut::<Self>() {
            arena.live.insert(key);
        }
    }

    /// Release a Win64 COM interface header slot back to the free pool.
    pub(crate) fn free_interface(ext: &mut Ext, key: u32) -> bool {
        ext.try_get_mut::<Self>()
            .is_some_and(|arena| arena.free_slot(key))
    }

    /// Count of currently live Win64 COM interface headers.
    #[cfg(test)]
    pub(crate) fn live_count(ext: &Ext) -> usize {
        ext.try_get::<Self>().map_or(0, |arena| arena.live.len())
    }

    /// Patch any newly created 64-bit vtables with direct host body entries
    /// supplied by [`Host::method`].
    pub(crate) fn patch_direct(host: &mut dyn Host) -> Result<(), MemoryError> {
        let pending = {
            let parts = host.parts();
            let Some(arena) = parts.ext.try_get_mut::<Self>() else {
                return Ok(());
            };
            if arena.unpatched.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut arena.unpatched)
        };
        for (table, module, methods) in pending {
            for (slot, name) in methods.iter().enumerate() {
                if let Some(direct) = host.method(&module, name) {
                    let parts = host.parts();
                    parts
                        .vm
                        .memory
                        .write_u64(table + 8 * slot as u64, direct)
                        .map_err(|e| MemoryError::Unmapped(e.addr))?;
                }
            }
        }
        Ok(())
    }

    /// Whether a stub led to the instruction `state` is at.
    pub(crate) fn is_through_stub(state: &ScalarState) -> bool {
        state.regs[Gpr::R11 as usize] >> 32 == CALLS >> 32
    }

    /// Decode the stub method that arrived at the gate, returning its
    /// `(method_id, Ok(entry))` without allocating on the resolved hot path, or
    /// `(method_id, Err(message))` when the method has no 64-bit entry.
    pub(crate) fn arrived(host: &mut dyn Host) -> Option<(u32, Result<Entry, String>)> {
        let parts = host.parts();
        if !Self::is_through_stub(parts.state) {
            return None;
        }
        let id = std::mem::take(&mut parts.state.regs[Gpr::R11 as usize]) as u32;
        let arena = parts.ext.try_get::<Self>()?;
        let slot = arena.methods.get(id as usize)?;
        let resolved = match slot.entry {
            Some(entry) => Ok(entry),
            None => Err(format!("{} has no 64-bit entry", slot.name)),
        };
        Some((id, resolved))
    }

    /// Look up a host COM method entry if `target` points directly at one of
    /// this arena's own stubs.
    pub(crate) fn stub_entry(ext: &Ext, target: u64) -> Option<(u32, Option<Entry>)> {
        let arena = ext.try_get::<Self>()?;
        let offset = target.checked_sub(arena.stubs_base)?;
        if offset >= GATE_OFFSET || !offset.is_multiple_of(STUB) {
            return None;
        }
        let id = (offset / STUB) as u32;
        let slot = arena.methods.get(id as usize)?;
        Some((id, slot.entry))
    }
}
