//! Process-owned payloads and opaque alias namespaces.
//!
//! This table knows ownership, identity and aliasing, not API handle semantics.
//! The default namespace preserves the scheduler's existing handle interface.
//! Other namespaces can use the same numeric aliases without making them kernel
//! handles. An identity is a borrowed token: copying or looking it up does not
//! acquire a reference. Anonymous references and alias references are counted
//! separately, so releasing a borrowed token cannot destroy an open alias.

use rustc_hash::FxHashMap as HashMap;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sched::{Handle, Object};
mod timers;

pub(crate) type ObjectChanges = std::sync::mpsc::Sender<(u64, crate::WakePriority)>;

static NEXT_TABLE: AtomicU64 = AtomicU64::new(1);

/// An opaque alias namespace, valid only in the table which created it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Namespace {
    table: u64,
    id: u32,
}

impl Namespace {
    /// The existing kernel-handle namespace. Its token is valid in every table.
    pub const DEFAULT: Self = Self { table: 0, id: 0 };
}

/// A type-checked, non-owning identity. Stale identities are never reused.
pub struct Identity<T: Any> {
    table: u64,
    id: u64,
    slot: u32,
    marker: PhantomData<fn() -> T>,
}

impl<T: Any> Identity<T> {
    /// The table and serial of this identity as an opaque value key.
    pub fn key(self) -> (u64, u64) {
        (self.table, self.id)
    }
}

impl<T: Any> Copy for Identity<T> {}
impl<T: Any> Clone for Identity<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: Any> PartialEq for Identity<T> {
    fn eq(&self, other: &Self) -> bool {
        self.table == other.table && self.id == other.id
    }
}
impl<T: Any> Eq for Identity<T> {}
impl<T: Any> std::hash::Hash for Identity<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.table.hash(state);
        self.id.hash(state);
    }
}
impl<T: Any> std::fmt::Debug for Identity<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("table", &self.table)
            .field("id", &self.id)
            .finish()
    }
}

/// Bounded process resources. Reference limits include both owners and aliases.
#[derive(Clone, Copy, Debug)]
pub struct ObjectLimits {
    pub objects: usize,
    pub aliases: usize,
    /// Includes the default namespace.
    pub namespaces: usize,
    pub references: u32,
}

impl Default for ObjectLimits {
    fn default() -> Self {
        Self {
            objects: 65_536,
            aliases: 262_144,
            namespaces: 1_024,
            references: u32::MAX,
        }
    }
}

struct NamespaceState {
    next: u32,
    last: u32,
    aliases: usize,
}

impl Default for NamespaceState {
    fn default() -> Self {
        Self {
            next: 0x100,
            last: !3,
            aliases: 0,
        }
    }
}

/// Counts aliases per namespace inline for the common single-namespace case.
#[derive(Default)]
struct NamespaceCounts {
    primary: Option<(u32, usize)>,
    extra: Vec<(u32, usize)>,
}

impl NamespaceCounts {
    fn single(ns: u32) -> Self {
        Self {
            primary: Some((ns, 1)),
            extra: Vec::new(),
        }
    }

    #[inline]
    fn contains(&self, ns: u32) -> bool {
        if let Some((p, _)) = self.primary
            && p == ns
        {
            return true;
        }
        self.extra.iter().any(|&(k, _)| k == ns)
    }

    fn increment(&mut self, ns: u32) {
        if let Some((p, count)) = &mut self.primary {
            if *p == ns {
                *count += 1;
                return;
            }
        } else {
            self.primary = Some((ns, 1));
            return;
        }
        if let Some((_, count)) = self.extra.iter_mut().find(|(k, _)| *k == ns) {
            *count += 1;
        } else {
            self.extra.push((ns, 1));
        }
    }

    fn decrement(&mut self, ns: u32) {
        if let Some((p, count)) = &mut self.primary
            && *p == ns
        {
            *count -= 1;
            if *count == 0 {
                self.primary = self.extra.pop();
            }
            return;
        }
        let pos = self
            .extra
            .iter()
            .position(|&(k, _)| k == ns)
            .expect("namespace alias count underflow");
        self.extra[pos].1 -= 1;
        if self.extra[pos].1 == 0 {
            self.extra.swap_remove(pos);
        }
    }
}

struct EntryMeta {
    waiters: Vec<crate::CtxId>,
    owners: u32,
    aliases: u32,
    /// Counts aliases per namespace, so iteration yields each payload once.
    namespaces: NamespaceCounts,
    /// Stable identity for the legacy default-namespace interface.
    kernel_identity: Option<Handle>,
    /// Context currently indexed for thread-exit or mutex-abandonment wakeups.
    indexed_context: Option<crate::CtxId>,
}

impl EntryMeta {
    fn references(&self) -> u32 {
        // All mutations preflight the total, including its arithmetic overflow.
        self.owners + self.aliases
    }
}

/// Hot payload cell kept compact (~40 bytes) so frequent alias/identity
/// lookups stay dense in L1d without pulling in cold waiter/namespace metadata.
struct HotSlot {
    id: u64,
    value: Option<Object>,
}

/// Dense generational slab of live object entries split into hot payloads
/// (`slots`) and cold metadata (`meta`). Hot paths index directly by `slot: u32`
/// without hashing or loading cold metadata.
#[derive(Default)]
struct EntrySlab {
    slots: Vec<HotSlot>,
    meta: Vec<Option<EntryMeta>>,
    free: Vec<u32>,
    by_id: HashMap<u64, u32>,
    len: usize,
}

impl EntrySlab {
    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn insert_slot(&mut self, id: u64, value: Object, meta: EntryMeta) -> u32 {
        let slot = if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = HotSlot {
                id,
                value: Some(value),
            };
            self.meta[slot as usize] = Some(meta);
            slot
        } else {
            let slot = self.slots.len() as u32;
            self.slots.push(HotSlot {
                id,
                value: Some(value),
            });
            self.meta.push(Some(meta));
            slot
        };
        self.by_id.insert(id, slot);
        self.len += 1;
        slot
    }

    #[inline]
    fn value(&self, slot: u32) -> Option<&Object> {
        self.slots.get(slot as usize)?.value.as_ref()
    }

    #[inline]
    fn value_mut(&mut self, slot: u32) -> Option<&mut Object> {
        self.slots.get_mut(slot as usize)?.value.as_mut()
    }

    #[inline]
    fn value_with_id(&self, slot: u32, id: u64) -> Option<&Object> {
        let cell = self.slots.get(slot as usize)?;
        (cell.id == id).then_some(cell.value.as_ref()?)
    }

    #[inline]
    fn value_with_id_mut(&mut self, slot: u32, id: u64) -> Option<&mut Object> {
        let cell = self.slots.get_mut(slot as usize)?;
        if cell.id != id {
            return None;
        }
        cell.value.as_mut()
    }

    #[inline]
    fn meta(&self, slot: u32) -> Option<&EntryMeta> {
        self.meta.get(slot as usize)?.as_ref()
    }

    #[inline]
    fn meta_mut(&mut self, slot: u32) -> Option<&mut EntryMeta> {
        self.meta.get_mut(slot as usize)?.as_mut()
    }

    #[inline]
    fn meta_with_id(&self, slot: u32, id: u64) -> Option<&EntryMeta> {
        let cell = self.slots.get(slot as usize)?;
        if cell.id != id || cell.value.is_none() {
            return None;
        }
        self.meta.get(slot as usize)?.as_ref()
    }

    #[inline]
    fn slot_of_id(&self, id: u64) -> Option<u32> {
        self.by_id.get(&id).copied()
    }

    #[inline]
    fn get_value(&self, id: &u64) -> Option<&Object> {
        let &slot = self.by_id.get(id)?;
        self.value(slot)
    }

    #[inline]
    fn get_value_mut(&mut self, id: &u64) -> Option<&mut Object> {
        let &slot = self.by_id.get(id)?;
        self.value_mut(slot)
    }

    #[inline]
    fn get_meta(&self, id: &u64) -> Option<&EntryMeta> {
        let &slot = self.by_id.get(id)?;
        self.meta(slot)
    }

    #[inline]
    fn get_meta_mut(&mut self, id: &u64) -> Option<&mut EntryMeta> {
        let &slot = self.by_id.get(id)?;
        self.meta_mut(slot)
    }

    #[inline]
    fn get_pair_mut(&mut self, id: &u64) -> Option<(&mut Object, &mut EntryMeta)> {
        let &slot = self.by_id.get(id)?;
        let value = self.slots.get_mut(slot as usize)?.value.as_mut()?;
        let meta = self.meta.get_mut(slot as usize)?.as_mut()?;
        Some((value, meta))
    }

    fn remove_slot(&mut self, slot: u32, id: u64) -> Option<(Object, EntryMeta)> {
        let cell = self.slots.get_mut(slot as usize)?;
        if cell.id != id {
            return None;
        }
        self.by_id.remove(&id);
        cell.id = 0;
        let value = cell.value.take();
        let meta = self.meta[slot as usize].take();
        if let (Some(value), Some(meta)) = (value, meta) {
            self.len -= 1;
            self.free.push(slot);
            Some((value, meta))
        } else {
            None
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&u64, u32, &Object, &EntryMeta)> {
        self.slots
            .iter()
            .zip(&self.meta)
            .enumerate()
            .filter_map(|(i, (s, m))| Some((&s.id, i as u32, s.value.as_ref()?, m.as_ref()?)))
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (&u64, u32, &mut Object, &mut EntryMeta)> {
        self.slots
            .iter_mut()
            .zip(&mut self.meta)
            .enumerate()
            .filter_map(|(i, (s, m))| Some((&s.id, i as u32, s.value.as_mut()?, m.as_mut()?)))
    }

    fn values(&self) -> impl Iterator<Item = (&Object, &EntryMeta)> {
        self.slots
            .iter()
            .zip(&self.meta)
            .filter_map(|(s, m)| Some((s.value.as_ref()?, m.as_ref()?)))
    }

    fn values_mut(&mut self) -> impl Iterator<Item = (&mut Object, &mut EntryMeta)> {
        self.slots
            .iter_mut()
            .zip(&mut self.meta)
            .filter_map(|(s, m)| Some((s.value.as_mut()?, m.as_mut()?)))
    }
}

/// Direct-mapped fast table size for default-namespace kernel handles
/// (`handle & 3 == 0` and `(handle >> 2) < DEFAULT_FAST_SLOTS`, covering
/// `0x0004..0x8000` with zero hash lookups).
const DEFAULT_FAST_SLOTS: usize = 8192;

struct Targets {
    default_fast: Vec<(u64, u32)>,
    by_ns: Vec<HashMap<u64, (u64, u32)>>,
    len: usize,
}

impl Targets {
    fn new() -> Self {
        Self {
            default_fast: Vec::new(),
            by_ns: vec![HashMap::default()],
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn fast_index(ns: u32, alias: u64) -> Option<usize> {
        (ns == 0 && alias & 3 == 0 && (alias >> 2) < DEFAULT_FAST_SLOTS as u64)
            .then_some((alias >> 2) as usize)
    }

    fn ensure_ns(&mut self, ns: u32) {
        let needed = ns as usize + 1;
        if self.by_ns.len() < needed {
            self.by_ns.resize_with(needed, HashMap::default);
        }
    }

    #[inline]
    fn get_pair(&self, ns: u32, alias: u64) -> Option<(u64, u32)> {
        if let Some(idx) = Self::fast_index(ns, alias) {
            let &(id, slot) = self.default_fast.get(idx)?;
            return (id != 0).then_some((id, slot));
        }
        self.by_ns.get(ns as usize)?.get(&alias).copied()
    }

    #[inline]
    fn get(&self, &(ns, alias): &(u32, u64)) -> Option<&u64> {
        if let Some(idx) = Self::fast_index(ns, alias) {
            let (id, _) = self.default_fast.get(idx)?;
            return (*id != 0).then_some(id);
        }
        self.by_ns.get(ns as usize)?.get(&alias).map(|(id, _)| id)
    }

    #[inline]
    fn contains_key(&self, key: &(u32, u64)) -> bool {
        self.get_pair(key.0, key.1).is_some()
    }

    fn insert(&mut self, ns: u32, alias: u64, id: u64, slot: u32) {
        if let Some(idx) = Self::fast_index(ns, alias) {
            if idx >= self.default_fast.len() {
                self.default_fast.resize(idx + 1, (0, u32::MAX));
            }
            let prev = self.default_fast[idx];
            self.default_fast[idx] = (id, slot);
            if prev.0 == 0 {
                self.len += 1;
            }
            return;
        }
        self.ensure_ns(ns);
        if self.by_ns[ns as usize].insert(alias, (id, slot)).is_none() {
            self.len += 1;
        }
    }

    fn remove(&mut self, ns: u32, alias: u64) -> Option<(u64, u32)> {
        if let Some(idx) = Self::fast_index(ns, alias) {
            let cell = self.default_fast.get_mut(idx)?;
            if cell.0 == 0 {
                return None;
            }
            let prev = *cell;
            *cell = (0, u32::MAX);
            self.len -= 1;
            return Some(prev);
        }
        let prev = self.by_ns.get_mut(ns as usize)?.remove(&alias)?;
        self.len -= 1;
        Some(prev)
    }
}

/// One payload table for the process, with independent numeric alias namespaces.
pub struct Objects {
    table: u64,
    generation: std::cell::Cell<u64>,
    changed: ObjectChanges,
    changes: std::sync::mpsc::Receiver<(u64, crate::WakePriority)>,
    entries: EntrySlab,
    targets: Targets,
    kernel_identities: HashMap<Handle, u64>,
    /// Armed timer entries, indexed by deadline and stable payload identity.
    timer_deadlines: BTreeSet<(u64, u64)>,
    /// Thread objects and owned mutexes indexed by context for O(1) thread-exit wakeups.
    context_objects: HashMap<crate::CtxId, Vec<u64>>,
    /// Payloads handed out through public `get_mut`, reconciled lazily on `context_finished`.
    dirty_context_index: Vec<u64>,
    /// Kernel alias metadata. Each duplicate begins with independent flags;
    /// payload identities and nonkernel namespaces have no handle properties.
    handle_flags: BTreeMap<Handle, u32>,
    namespaces: HashMap<u32, NamespaceState>,
    next_object: u64,
    next_namespace: u32,
    limits: ObjectLimits,
}

impl Drop for Objects {
    fn drop(&mut self) {
        for (&id, _, value, _) in self.entries.iter() {
            if let Some(completion) = value.completion() {
                completion.unsubscribe(self.table, id);
            }
        }
    }
}

impl Default for Objects {
    fn default() -> Self {
        Self::with_limits(ObjectLimits::default())
    }
}

impl Objects {
    pub(crate) fn register_waiter(&mut self, handle: Handle, context: crate::CtxId) -> Option<u64> {
        let (id, slot) = self.targets.get_pair(0, u64::from(handle))?;
        let waiters = &mut self.entries.meta_mut(slot).unwrap().waiters;
        if !waiters.contains(&context) {
            waiters.push(context);
        }
        Some(id)
    }

    pub(crate) fn unregister_waiter(&mut self, id: u64, context: crate::CtxId) {
        if let Some(meta) = self.entries.get_meta_mut(&id) {
            meta.waiters.retain(|&id| id != context);
        }
    }

    pub(crate) fn mark_changed(&self, handle: Handle, priority: crate::WakePriority) {
        if let Some((id, slot)) = self.targets.get_pair(0, u64::from(handle)) {
            self.generation.set(self.generation.get().wrapping_add(1));
            // Standalone schedulers acquire directly. Only registered Sys
            // waiters need a queued change, and registration polls immediately.
            if !self.entries.meta(slot).unwrap().waiters.is_empty() {
                let _ = self.changed.send((id, priority));
            }
        }
    }

    pub(crate) fn changed_waiters(&self) -> Vec<(crate::CtxId, crate::WakePriority)> {
        let mut changes = BTreeMap::new();
        for (id, priority) in self.changes.try_iter() {
            self.generation.set(self.generation.get().wrapping_add(1));
            let previous = changes.entry(id).or_insert(priority);
            *previous = (*previous).min(priority);
        }
        let mut waiters = Vec::new();
        for (id, priority) in changes {
            if let Some(meta) = self.entries.get_meta(&id) {
                waiters.extend(meta.waiters.iter().map(|&id| (id, priority)));
            }
        }
        waiters
    }

    fn object_context(value: &Object) -> Option<crate::CtxId> {
        match value {
            Object::Thread { ctx } => Some(*ctx),
            Object::Mutex {
                owner: Some(owner), ..
            } => Some(*owner),
            _ => None,
        }
    }

    fn index_context_object(&mut self, ctx: crate::CtxId, id: u64) {
        self.context_objects.entry(ctx).or_default().push(id);
    }

    fn unindex_context_object(&mut self, ctx: crate::CtxId, id: u64) {
        if let Some(ids) = self.context_objects.get_mut(&ctx) {
            if let Some(pos) = ids.iter().position(|&existing| existing == id) {
                ids.swap_remove(pos);
            }
            if ids.is_empty() {
                self.context_objects.remove(&ctx);
            }
        }
    }

    fn sync_context_index(&mut self, id: u64) {
        let Some((old, new)) = self.entries.slot_of_id(id).and_then(|slot| {
            let value = self.entries.value(slot)?;
            let meta = self.entries.meta(slot)?;
            Some((meta.indexed_context, Self::object_context(value)))
        }) else {
            return;
        };
        if old == new {
            return;
        }
        if let Some(old) = old {
            self.unindex_context_object(old, id);
        }
        if let Some(new) = new {
            self.index_context_object(new, id);
        }
        if let Some(meta) = self.entries.get_meta_mut(&id) {
            meta.indexed_context = new;
        }
    }

    pub(crate) fn sync_handle_context_index(&mut self, handle: Handle) {
        if let Some(&id) = self.targets.get(&(0, u64::from(handle))) {
            self.sync_context_index(id);
        }
    }

    fn sync_context_objects(&mut self) {
        while let Some(id) = self.dirty_context_index.pop() {
            self.sync_context_index(id);
        }
    }

    pub(crate) fn context_finished(&mut self, context: crate::CtxId) {
        self.sync_context_objects();
        if let Some(ids) = self.context_objects.get(&context) {
            for &id in ids {
                let _ = self.changed.send((id, crate::WakePriority::Normal));
            }
        }
    }

    /// Standalone schedulers reuse context slots and have no retired
    /// contexts for the next mutex acquisition to consult. Return whether
    /// releasing the locks can make a pending call ready.
    pub fn abandon_mutexes(&mut self, context: crate::CtxId) -> bool {
        self.sync_context_objects();
        let mut released = false;
        if let Some(ids) = self.context_objects.get_mut(&context) {
            ids.retain(|id| {
                let (value, meta) = self.entries.get_pair_mut(id).unwrap();
                let Object::Mutex { owner, recursion } = value else {
                    return true;
                };
                *owner = None;
                *recursion = 0;
                meta.indexed_context = None;
                released = true;
                false
            });
            if ids.is_empty() {
                self.context_objects.remove(&context);
            }
        }
        released
    }

    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    pub fn reference_limit(&self) -> u32 {
        self.limits.references
    }
    pub fn with_limits(limits: ObjectLimits) -> Self {
        let table = NEXT_TABLE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("object table identity space exhausted");
        let (changed, changes) = std::sync::mpsc::channel();
        Self {
            table,
            generation: std::cell::Cell::new(0),
            changed,
            changes,
            entries: EntrySlab::default(),
            targets: Targets::new(),
            kernel_identities: HashMap::default(),
            timer_deadlines: BTreeSet::new(),
            context_objects: HashMap::default(),
            dirty_context_index: Vec::new(),
            handle_flags: BTreeMap::new(),
            namespaces: [(0, NamespaceState::default())].into_iter().collect(),
            next_object: 0,
            next_namespace: 0,
            limits,
        }
    }

    fn namespace_id(&self, ns: Namespace) -> Option<u32> {
        if ns == Namespace::DEFAULT {
            return Some(0);
        }
        // Namespace IDs are allocated consecutively and never removed.
        // Validate the token without hashing the namespace on every COM call.
        (ns.table == self.table && ns.id <= self.next_namespace).then_some(ns.id)
    }

    #[inline]
    fn token<T: Any>(&self, id: u64, slot: u32) -> Identity<T> {
        Identity {
            table: self.table,
            id,
            slot,
            marker: PhantomData,
        }
    }

    #[inline]
    fn entry_meta<T: Any>(&self, id: Identity<T>) -> Option<&EntryMeta> {
        if id.table != self.table {
            return None;
        }
        match self.entries.value_with_id(id.slot, id.id)? {
            Object::Host(value) if value.is::<T>() => self.entries.meta(id.slot),
            _ => None,
        }
    }

    fn can_reference(&self, meta: &EntryMeta) -> bool {
        meta.references()
            .checked_add(1)
            .is_some_and(|count| count <= self.limits.references)
    }

    fn vacant_alias(&self, ns: u32, alias: u64) -> bool {
        // A closed original kernel handle remains an identity while its payload
        // survives. Reusing that number would make alias_identity ambiguous.
        !self.targets.contains_key(&(ns, alias))
            && (ns != 0
                || u32::try_from(alias)
                    .is_ok_and(|h| h != 0 && !self.kernel_identities.contains_key(&h)))
    }

    fn next_alias(&self, ns: u32) -> Option<u32> {
        if self.targets.len() >= self.limits.aliases {
            return None;
        }
        let state = self.namespaces.get(&ns)?;
        let mut next = state.next;
        loop {
            next = next.checked_add(4).filter(|next| *next <= state.last)?;
            if self.vacant_alias(ns, u64::from(next)) {
                return Some(next);
            }
        }
    }

    fn insert_aliased(&mut self, ns: u32, value: Object) -> Option<u32> {
        let alias = self.next_alias(ns)?;
        self.insert_at(ns, u64::from(alias), value)?;
        self.namespaces.get_mut(&ns).unwrap().next = alias;
        Some(alias)
    }

    fn insert_at(&mut self, ns: u32, alias: u64, value: Object) -> Option<()> {
        if self.entries.len() >= self.limits.objects || self.limits.references == 0 {
            return None;
        }
        if self.targets.len() >= self.limits.aliases || !self.vacant_alias(ns, alias) {
            return None;
        }
        let id = self.next_object.checked_add(1)?;
        self.next_object = id;
        let kernel_identity = (ns == 0).then(|| u32::try_from(alias).ok()).flatten();
        if let Some(completion) = value.completion() {
            completion.subscribe(self.table, id, self.changed.clone());
        }
        let indexed_context = Self::object_context(&value);
        let slot = self.entries.insert_slot(
            id,
            value,
            EntryMeta {
                waiters: Vec::new(),
                owners: 0,
                aliases: 1,
                namespaces: NamespaceCounts::single(ns),
                kernel_identity,
                indexed_context,
            },
        );
        if let Some(ctx) = indexed_context {
            self.index_context_object(ctx, id);
        }
        self.targets.insert(ns, alias, id, slot);
        let state = self.namespaces.get_mut(&ns).unwrap();
        state.aliases += 1;
        if let Some(kernel_identity) = kernel_identity {
            self.kernel_identities.insert(kernel_identity, id);
        }
        Some(())
    }

    fn add_alias(&mut self, ns: u32, alias: u64, id: u64, slot: u32) -> bool {
        if self.targets.len() >= self.limits.aliases || !self.vacant_alias(ns, alias) {
            return false;
        }
        let Some(meta) = self.entries.meta_with_id(slot, id) else {
            return false;
        };
        if !self.can_reference(meta) {
            return false;
        }
        let meta = self.entries.meta_mut(slot).unwrap();
        meta.aliases += 1;
        meta.namespaces.increment(ns);
        if ns == 0 && meta.kernel_identity.is_none() {
            let handle = u32::try_from(alias).expect("vacant_alias validated kernel handle");
            meta.kernel_identity = Some(handle);
            self.kernel_identities.insert(handle, id);
        }
        self.targets.insert(ns, alias, id, slot);
        self.namespaces.get_mut(&ns).unwrap().aliases += 1;
        true
    }

    fn take_unreferenced(&mut self, id: u64, slot: u32) -> Option<Object> {
        if self.entries.meta_with_id(slot, id)?.references() != 0 {
            return None;
        }
        let (value, meta) = self.entries.remove_slot(slot, id).unwrap();
        if let Some(ctx) = meta.indexed_context {
            self.unindex_context_object(ctx, id);
        }
        if let Some(completion) = value.completion() {
            completion.unsubscribe(self.table, id);
        }
        if let Object::Timer {
            deadline: Some(deadline),
            ..
        } = &value
        {
            self.timer_deadlines.remove(&(*deadline, id));
        }
        if let Some(kernel_identity) = meta.kernel_identity {
            self.kernel_identities.remove(&kernel_identity);
        }
        Some(value)
    }

    pub fn new_namespace(&mut self) -> Option<Namespace> {
        self.new_namespace_in(0x104, !3)
    }

    /// Select a bounded, inclusive range for automatic aliases. Explicit
    /// bind_alias calls still accept any numeric alias (such as guest pointers).
    /// The OS personality chooses its ranges; this table only enforces them.
    pub fn new_namespace_in(&mut self, first: u32, last: u32) -> Option<Namespace> {
        if first == 0 || first > last || first & 3 != 0 || last & 3 != 0 {
            return None;
        }
        if self.namespaces.len() >= self.limits.namespaces {
            return None;
        }
        let id = self.next_namespace.checked_add(1)?;
        self.namespaces.insert(
            id,
            NamespaceState {
                next: first - 4,
                last,
                aliases: 0,
            },
        );
        self.targets.ensure_ns(id);
        self.next_namespace = id;
        Some(Namespace {
            table: self.table,
            id,
        })
    }

    /// Live aliases in one namespace; O(1). Invalid tokens report zero.
    pub fn alias_count(&self, ns: Namespace) -> usize {
        self.namespace_id(ns)
            .and_then(|id| self.namespaces.get(&id))
            .map_or(0, |state| state.aliases)
    }

    pub fn object_count(&self) -> usize {
        self.entries.len()
    }

    /// Retained kernel payloads, once per identity rather than once per alias.
    /// Closed original aliases remain visible while another real reference owns
    /// the payload; destroyed identities and nonkernel payloads are excluded.
    pub fn kernel_objects(&self) -> impl Iterator<Item = &Object> {
        self.entries
            .values()
            .filter(|(_, meta)| meta.kernel_identity.is_some())
            .map(|(value, _)| value)
    }

    /// Preflight a default-namespace insertion before external side effects.
    /// Valid until the next mutation of this exclusively owned table.
    pub fn can_insert(&self) -> bool {
        self.entries.len() < self.limits.objects
            && self.limits.references != 0
            && self.next_object.checked_add(1).is_some()
            && self.next_alias(0).is_some()
    }

    /// Total anonymous and alias references, for ownership diagnostics.
    pub fn strong_count<T: Any>(&self, id: Identity<T>) -> Option<u32> {
        Some(self.entry_meta(id)?.references())
    }

    /// Insert with one anonymous owner, to be explicitly retained or released.
    /// Binding an alias adds a separate reference; it does not consume this one.
    pub fn insert_owned<T: Any>(&mut self, value: T) -> Option<Identity<T>> {
        if self.entries.len() >= self.limits.objects || self.limits.references == 0 {
            return None;
        }
        let id = self.next_object.checked_add(1)?;
        self.next_object = id;
        let slot = self.entries.insert_slot(
            id,
            Object::Host(Box::new(value)),
            EntryMeta {
                waiters: Vec::new(),
                owners: 1,
                aliases: 0,
                namespaces: NamespaceCounts::default(),
                kernel_identity: None,
                indexed_context: None,
            },
        );
        Some(self.token(id, slot))
    }

    /// Retain an anonymous strong reference, after checking table, type and limits.
    pub fn retain<T: Any>(&mut self, id: Identity<T>) -> bool {
        let Some(meta) = self.entry_meta(id) else {
            return false;
        };
        if !self.can_reference(meta) {
            return false;
        }
        self.entries.meta_mut(id.slot).unwrap().owners += 1;
        true
    }

    /// Release one anonymous owner. A borrowed alias identity without an owner
    /// cannot be released. The last reference returns the payload for cleanup.
    pub fn release<T: Any>(&mut self, id: Identity<T>) -> Option<Option<T>> {
        if self.entry_meta(id)?.owners == 0 {
            return None;
        }
        self.entries.meta_mut(id.slot)?.owners -= 1;
        Some(
            self.take_unreferenced(id.id, id.slot)
                .map(|object| match object {
                    Object::Host(value) => *value.downcast::<T>().ok().unwrap(),
                    _ => unreachable!("typed identity must name a host payload"),
                }),
        )
    }

    #[inline]
    pub fn owned<T: Any>(&self, id: Identity<T>) -> Option<&T> {
        if id.table != self.table {
            return None;
        }
        match self.entries.value_with_id(id.slot, id.id)? {
            Object::Host(value) => value.downcast_ref(),
            _ => None,
        }
    }

    #[inline]
    pub fn owned_mut<T: Any>(&mut self, id: Identity<T>) -> Option<&mut T> {
        if id.table != self.table {
            return None;
        }
        match self.entries.value_with_id_mut(id.slot, id.id)? {
            Object::Host(value) => value.downcast_mut(),
            _ => None,
        }
    }

    /// Borrow a payload owned by `id` if it has at least one live alias in `ns`.
    #[inline]
    pub fn owned_in<T: Any>(&self, ns: Namespace, id: Identity<T>) -> Option<&T> {
        let ns = self.namespace_id(ns)?;
        if id.table != self.table {
            return None;
        }
        let value = self.entries.value_with_id(id.slot, id.id)?;
        if !self.entries.meta(id.slot)?.namespaces.contains(ns) {
            return None;
        }
        match value {
            Object::Host(value) => value.downcast_ref(),
            _ => None,
        }
    }

    /// Mutably borrow a payload owned by `id` if it has at least one live alias in `ns`.
    #[inline]
    pub fn owned_in_mut<T: Any>(&mut self, ns: Namespace, id: Identity<T>) -> Option<&mut T> {
        let ns = self.namespace_id(ns)?;
        if id.table != self.table {
            return None;
        }
        if !self
            .entries
            .meta_with_id(id.slot, id.id)?
            .namespaces
            .contains(ns)
        {
            return None;
        }
        match self.entries.value_mut(id.slot)? {
            Object::Host(value) => value.downcast_mut(),
            _ => None,
        }
    }

    /// Bind a specified alias, retaining the payload. Existing aliases are never
    /// overwritten. A guest pointer (32-bit or 64-bit) may be an alias in a nondefault namespace.
    pub fn bind_alias<T: Any>(&mut self, ns: Namespace, alias: u64, id: Identity<T>) -> bool {
        let Some(ns) = self.namespace_id(ns) else {
            return false;
        };
        if self.entry_meta(id).is_none() {
            return false;
        }
        self.add_alias(ns, alias, id.id, id.slot)
    }

    /// Borrow an identity without retaining it; refuses stale, foreign or wrong types.
    #[inline]
    pub fn lookup_alias<T: Any>(&self, ns: Namespace, alias: u64) -> Option<Identity<T>> {
        let ns = self.namespace_id(ns)?;
        let (id, slot) = self.targets.get_pair(ns, alias)?;
        match self.entries.value(slot)? {
            Object::Host(value) if value.is::<T>() => Some(self.token(id, slot)),
            _ => None,
        }
    }

    /// `lookup_alias` and `owned` in one pass.
    #[inline]
    pub fn resolve_alias<T: Any>(&self, ns: Namespace, alias: u64) -> Option<(Identity<T>, &T)> {
        let ns = self.namespace_id(ns)?;
        let (id, slot) = self.targets.get_pair(ns, alias)?;
        match self.entries.value(slot)? {
            Object::Host(value) => Some((self.token(id, slot), value.downcast_ref()?)),
            _ => None,
        }
    }

    /// Whether `alias` names `id`; equals `lookup_alias(ns, alias) == Some(id)`
    /// for a live identity.
    #[inline]
    pub fn aliases<T: Any>(&self, ns: Namespace, alias: u64, id: Identity<T>) -> bool {
        id.table == self.table
            && self
                .namespace_id(ns)
                .is_some_and(|ns| self.targets.get_pair(ns, alias).map(|p| p.0) == Some(id.id))
    }

    /// Release one alias reference in precisely this namespace.
    pub fn close_alias(&mut self, ns: Namespace, alias: u64) -> Option<Option<Object>> {
        let ns = self.namespace_id(ns)?;
        let (id, slot) = self.targets.remove(ns, alias)?;
        if ns == 0
            && let Ok(handle) = u32::try_from(alias)
        {
            self.handle_flags.remove(&handle);
        }
        self.namespaces.get_mut(&ns).unwrap().aliases -= 1;
        let meta = self.entries.meta_mut(slot).unwrap();
        meta.aliases -= 1;
        meta.namespaces.decrement(ns);
        Some(self.take_unreferenced(id, slot))
    }

    /// Insert a payload with an automatically allocated alias and exactly one
    /// reference. No anonymous owner is left behind; failures do not mutate the table.
    pub fn insert_host_in<T: Any>(&mut self, ns: Namespace, value: T) -> Option<u32> {
        let ns = self.namespace_id(ns)?;
        self.insert_aliased(ns, Object::Host(Box::new(value)))
    }

    /// Insert a new payload directly at a specified alias with one reference.
    /// Refuses collisions without replacing or leaking the previous payload.
    pub fn insert_host_at<T: Any>(&mut self, ns: Namespace, alias: u64, value: T) -> bool {
        self.namespace_id(ns).is_some_and(|ns| {
            self.insert_at(ns, alias, Object::Host(Box::new(value)))
                .is_some()
        })
    }

    /// Every typed payload with a live alias in `ns`, once regardless of alias count.
    pub fn hosts_in<T: Any>(&self, ns: Namespace) -> impl Iterator<Item = (Identity<T>, &T)> {
        let ns = self.namespace_id(ns);
        self.entries
            .iter()
            .filter_map(move |(&id, slot, value, meta)| {
                if !meta.namespaces.contains(ns?) {
                    return None;
                }
                match value {
                    Object::Host(value) => Some((self.token(id, slot), value.downcast_ref()?)),
                    _ => None,
                }
            })
    }

    pub fn hosts_in_mut<T: Any>(
        &mut self,
        ns: Namespace,
    ) -> impl Iterator<Item = (Identity<T>, &mut T)> {
        let ns = self.namespace_id(ns);
        let table = self.table;
        self.entries
            .iter_mut()
            .filter_map(move |(&id, slot, value, meta)| {
                if !meta.namespaces.contains(ns?) {
                    return None;
                }
                match value {
                    Object::Host(value) => Some((
                        Identity {
                            table,
                            id,
                            slot,
                            marker: PhantomData,
                        },
                        value.downcast_mut()?,
                    )),
                    _ => None,
                }
            })
    }

    /// All typed payloads, including anonymous owners and every namespace, once each.
    pub fn all_hosts<T: Any>(&self) -> impl Iterator<Item = (Identity<T>, &T)> {
        self.entries
            .iter()
            .filter_map(|(&id, slot, value, _)| match value {
                Object::Host(value) => Some((self.token(id, slot), value.downcast_ref()?)),
                _ => None,
            })
    }

    pub fn all_hosts_mut<T: Any>(&mut self) -> impl Iterator<Item = (Identity<T>, &mut T)> {
        let table = self.table;
        self.entries
            .iter_mut()
            .filter_map(move |(&id, slot, value, _)| match value {
                Object::Host(value) => Some((
                    Identity {
                        table,
                        id,
                        slot,
                        marker: PhantomData,
                    },
                    value.downcast_mut()?,
                )),
                _ => None,
            })
    }

    /// Existing default-namespace insertion; zero denotes resource exhaustion.
    pub fn insert(&mut self, object: Object) -> Handle {
        self.insert_aliased(0, object).unwrap_or(0)
    }

    /// Insert a transferred kernel object at the inherited numeric handle.
    /// Existing aliases/identities are never replaced on collision.
    pub fn insert_handle_at(&mut self, handle: Handle, object: Object) -> bool {
        self.insert_at(0, u64::from(handle), object).is_some()
    }

    /// Properties belong to the live kernel alias, rather than its payload.
    pub fn handle_flags(&self, handle: Handle) -> Option<u32> {
        self.targets.get(&(0, u64::from(handle)))?;
        Some(self.handle_flags.get(&handle).copied().unwrap_or(0))
    }

    pub fn set_handle_flags(&mut self, handle: Handle, mask: u32, flags: u32) -> bool {
        let Some(previous) = self.handle_flags(handle) else {
            return false;
        };
        let flags = (previous & !mask) | (flags & mask);
        if flags == 0 {
            self.handle_flags.remove(&handle);
        } else {
            self.handle_flags.insert(handle, flags);
        }
        true
    }

    /// Sorted live kernel aliases carrying the inheritance flag. Enumeration is
    /// bounded by the existing alias limit and excludes anonymous identities.
    pub fn inheritable_handles(&self) -> impl Iterator<Item = Handle> + '_ {
        self.handle_flags
            .iter()
            .filter_map(|(&handle, &flags)| (flags & 1 != 0).then_some(handle))
    }

    pub fn insert_host<T: Any>(&mut self, value: T) -> Handle {
        self.insert(Object::Host(Box::new(value)))
    }

    #[inline]
    pub fn get(&self, handle: Handle) -> Option<&Object> {
        let (_, slot) = self.targets.get_pair(0, u64::from(handle))?;
        self.entries.value(slot)
    }

    #[inline]
    pub(crate) fn get_mut_preserving_context(&mut self, handle: Handle) -> Option<&mut Object> {
        let (_, slot) = self.targets.get_pair(0, u64::from(handle))?;
        self.entries.value_mut(slot)
    }

    #[inline]
    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut Object> {
        let (id, slot) = self.targets.get_pair(0, u64::from(handle))?;
        let value = self.entries.value_mut(slot)?;
        self.dirty_context_index.push(id);
        Some(value)
    }

    pub fn host<T: Any>(&self, handle: Handle) -> Option<&T> {
        match self.get(handle)? {
            Object::Host(value) => value.downcast_ref(),
            _ => None,
        }
    }

    pub fn host_mut<T: Any>(&mut self, handle: Handle) -> Option<&mut T> {
        match self.get_mut_preserving_context(handle)? {
            Object::Host(value) => value.downcast_mut(),
            _ => None,
        }
    }

    /// Legacy iteration by original default-namespace identity, once each.
    /// Use `all_hosts` to include payloads created only in other namespaces.
    pub fn hosts<T: Any>(&self) -> impl Iterator<Item = (Handle, &T)> {
        self.entries
            .values()
            .filter_map(|(value, meta)| match value {
                Object::Host(value) => Some((meta.kernel_identity?, value.downcast_ref()?)),
                _ => None,
            })
    }

    pub fn hosts_mut<T: Any>(&mut self) -> impl Iterator<Item = (Handle, &mut T)> {
        self.entries
            .values_mut()
            .filter_map(|(value, meta)| match value {
                Object::Host(value) => Some((meta.kernel_identity?, value.downcast_mut()?)),
                _ => None,
            })
    }

    pub fn close(&mut self, handle: Handle) -> Option<Option<Object>> {
        self.close_alias(Namespace::DEFAULT, u64::from(handle))
    }

    pub fn duplicate(&mut self, handle: Handle) -> Option<Handle> {
        self.alias_identity(self.identity(handle)?)
    }

    #[inline]
    pub fn identity(&self, handle: Handle) -> Option<Handle> {
        let (_, slot) = self.targets.get_pair(0, u64::from(handle))?;
        self.entries.meta(slot)?.kernel_identity
    }

    /// Borrow the process-local, never-reused owner ID behind a kernel alias.
    /// Looking it up neither retains the object nor creates a handle alias.
    #[inline]
    pub fn object_id(&self, handle: Handle) -> Option<u64> {
        self.targets
            .get_pair(0, u64::from(handle))
            .map(|(id, _)| id)
    }

    pub fn has_identity(&self, identity: Handle) -> bool {
        self.kernel_identities.contains_key(&identity)
    }

    pub fn same_object(&self, first: Handle, second: Handle) -> bool {
        self.identity(first)
            .is_some_and(|object| self.identity(second) == Some(object))
    }

    pub fn alias_identity(&mut self, identity: Handle) -> Option<Handle> {
        let id = *self.kernel_identities.get(&identity)?;
        let slot = self.entries.slot_of_id(id)?;
        let alias = self.next_alias(0)?;
        if !self.add_alias(0, u64::from(alias), id, slot) {
            return None;
        }
        self.namespaces.get_mut(&0).unwrap().next = alias;
        Some(alias)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_owner_ids_share_aliases_without_retention_and_survive_numeric_reuse() {
        let mut objects = Objects::default();
        let handle = objects.insert_host(7u32);
        let owner = objects.object_id(handle).unwrap();
        let token = objects
            .lookup_alias::<u32>(Namespace::DEFAULT, u64::from(handle))
            .unwrap();
        assert_eq!(objects.strong_count(token), Some(1));
        assert_eq!(objects.object_id(handle), Some(owner));
        assert_eq!(objects.strong_count(token), Some(1));
        let alias = objects.duplicate(handle).unwrap();
        assert_eq!(objects.object_id(alias), Some(owner));
        assert_eq!(objects.strong_count(token), Some(2));
        objects.close(handle);
        assert_eq!(objects.object_id(handle), None);
        assert_eq!(objects.object_id(alias), Some(owner));
        objects.close(alias);
        assert!(
            objects.owned(token).is_none(),
            "borrowed ID does not retain ownership"
        );
        assert!(objects.insert_host_at(Namespace::DEFAULT, u64::from(handle), 8u32));
        assert_ne!(objects.object_id(handle), Some(owner));
        assert_eq!(objects.object_id(0), None);
    }

    #[test]
    fn single_pass_resolution_matches_lookup_then_owned() {
        let mut objects = Objects::default();
        let handle = objects.insert_host(7u32);
        let id = objects
            .lookup_alias::<u32>(Namespace::DEFAULT, u64::from(handle))
            .unwrap();
        let (resolved, value) = objects
            .resolve_alias::<u32>(Namespace::DEFAULT, u64::from(handle))
            .unwrap();
        assert_eq!((resolved, *value), (id, 7));
        assert!(objects.aliases(Namespace::DEFAULT, u64::from(handle), id));
        // Wrong types, foreign namespaces and closed aliases resolve to nothing.
        assert!(
            objects
                .resolve_alias::<u64>(Namespace::DEFAULT, u64::from(handle))
                .is_none()
        );
        let other = objects.new_namespace().unwrap();
        assert!(
            objects
                .resolve_alias::<u32>(other, u64::from(handle))
                .is_none()
        );
        assert!(!objects.aliases(other, u64::from(handle), id));
        objects.close(handle);
        assert!(
            objects
                .resolve_alias::<u32>(Namespace::DEFAULT, u64::from(handle))
                .is_none()
        );
        assert!(!objects.aliases(Namespace::DEFAULT, u64::from(handle), id));
        assert!(objects.owned(id).is_none());
    }

    #[test]
    fn kernel_payload_iteration_tracks_retained_identity_not_closed_original_alias() {
        let mut objects = Objects::default();
        let ns = objects.new_namespace().unwrap();
        objects.insert_host_in(ns, 1_u32).unwrap();
        let original = objects.insert_host(2_u32);
        let duplicate = objects.duplicate(original).unwrap();
        assert_eq!(objects.kernel_objects().count(), 1);
        objects.close(original);
        assert_eq!(objects.kernel_objects().count(), 1);
        objects.close(duplicate);
        assert_eq!(objects.kernel_objects().count(), 0);
        assert_eq!(objects.object_count(), 1);
    }

    #[test]
    fn kernel_alias_flags_are_independent_masked_and_removed_with_the_alias() {
        let mut objects = Objects::default();
        let first = objects.insert_host(7_u32);
        assert_eq!(objects.handle_flags(first), Some(0));
        assert!(objects.set_handle_flags(first, 3, 3));
        let alias = objects.duplicate(first).unwrap();
        assert_eq!(objects.handle_flags(alias), Some(0));
        assert_eq!(objects.inheritable_handles().collect::<Vec<_>>(), [first]);
        assert!(objects.set_handle_flags(alias, 1, 1));
        assert!(objects.set_handle_flags(first, 1, 0));
        assert_eq!(objects.handle_flags(first), Some(2));
        assert_eq!(objects.inheritable_handles().collect::<Vec<_>>(), [alias]);
        assert!(objects.same_object(first, alias));
        // Internal ownership cleanup remains independent of API close flags.
        assert!(objects.close(first).is_some());
        assert_eq!(objects.handle_flags(first), None);
        assert!(objects.host::<u32>(alias).is_some());
        assert!(objects.close(alias).is_some());
        assert!(objects.inheritable_handles().next().is_none());
        assert!(!objects.set_handle_flags(alias, 3, 3));
        assert_eq!(objects.handle_flags(0), None);
    }

    // spec: PROC-HANDLE-2
    #[test]
    fn inherited_numeric_aliases_refuse_collisions_and_do_not_mark_other_namespaces() {
        let mut objects = Objects::default();
        assert!(objects.insert_handle_at(0x204, Object::Host(Box::new(7_u32))));
        assert!(!objects.insert_handle_at(0x204, Object::Host(Box::new(8_u32))));
        assert_eq!(objects.host::<u32>(0x204), Some(&7));
        assert!(!objects.insert_handle_at(0, Object::Host(Box::new(8_u32))));
        let ns = objects.new_namespace().unwrap();
        assert!(objects.insert_host_at(ns, 0x204, 9_u32));
        assert!(objects.set_handle_flags(0x204, 1, 1));
        assert!(objects.close(0x204).is_some());
        assert_eq!(objects.handle_flags(0x204), None);
        assert!(objects.inheritable_handles().next().is_none());
        assert!(objects.lookup_alias::<u32>(ns, 0x204).is_some());
    }

    #[test]
    fn counter_and_reference_overflow_refuse_without_mutation() {
        let mut objects = Objects::default();
        let id = objects.insert_owned(7_u32).unwrap();
        objects.entries.get_meta_mut(&id.id).unwrap().owners = u32::MAX;
        assert!(!objects.retain(id));
        assert!(!objects.bind_alias(Namespace::DEFAULT, 0x104, id));
        assert_eq!(objects.strong_count(id), Some(u32::MAX));
        assert_eq!(objects.alias_count(Namespace::DEFAULT), 0);

        let mut objects = Objects::with_limits(ObjectLimits::default());
        objects.next_object = u64::MAX;
        assert!(objects.insert_owned(1_u32).is_none());
        assert_eq!(objects.insert_host(2_u32), 0);
        assert_eq!(objects.object_count(), 0);
        objects.next_namespace = u32::MAX;
        assert!(objects.new_namespace().is_none());
        objects.namespaces.get_mut(&0).unwrap().next = u32::MAX - 3;
        objects.next_object = 0;
        assert_eq!(objects.insert_host(3_u32), 0);
        assert_eq!(objects.object_count(), 0);
    }

    #[test]
    fn wrong_type_identity_is_rejected_by_every_typed_mutation() {
        let mut objects = Objects::default();
        let id = objects.insert_owned(7_u32).unwrap();
        let wrong: Identity<String> = Identity {
            table: id.table,
            id: id.id,
            slot: id.slot,
            marker: PhantomData,
        };
        assert!(objects.owned(wrong).is_none());
        assert!(objects.owned_mut(wrong).is_none());
        assert!(!objects.retain(wrong));
        assert!(objects.release(wrong).is_none());
        assert!(!objects.bind_alias(Namespace::DEFAULT, 0x104, wrong));
        assert_eq!(objects.strong_count(id), Some(1));
    }

    // spec: PROC-MACH-10 PROC-CLOCK-7
    #[test]
    fn standalone_signals_change_generation_without_queueing_notifications() {
        let mut services = crate::Services::new(crate::Clock::virtual_time());
        let event = services.objects.insert(Object::Event {
            manual_reset: true,
            signaled: false,
        });
        let before = services.poll_generation();
        assert!(services.set_event(event));
        assert_ne!(services.poll_generation(), before);
        assert!(services.try_acquire(0, event));
        assert!(services.objects.changes.try_recv().is_err());
    }

    #[test]
    fn context_finished_uses_context_index_and_reconciles_public_mutations() {
        let mut objects = Objects::default();
        for i in 0..4000u32 {
            assert_ne!(objects.insert_host(i), 0);
        }
        let thread7 = objects.insert(Object::Thread { ctx: 7 });
        let mutex7 = objects.insert(Object::Mutex {
            owner: Some(7),
            recursion: 1,
        });
        let mutex8 = objects.insert(Object::Mutex {
            owner: Some(8),
            recursion: 1,
        });
        let mutated = objects.insert(Object::Event {
            manual_reset: true,
            signaled: false,
        });
        objects.register_waiter(thread7, 100).unwrap();
        objects.register_waiter(mutex7, 101).unwrap();
        objects.register_waiter(mutex8, 102).unwrap();
        objects.register_waiter(mutated, 103).unwrap();

        assert_eq!(objects.context_objects.len(), 2);
        assert_eq!(objects.context_objects[&7].len(), 2);
        assert_eq!(objects.context_objects[&8].len(), 1);

        objects.context_finished(7);
        let mut woken: Vec<_> = objects
            .changed_waiters()
            .into_iter()
            .map(|(ctx, _)| ctx)
            .collect();
        woken.sort_unstable();
        assert_eq!(woken, [100, 101]);

        // Public get_mut replacing an event with a Thread object is reconciled lazily.
        *objects.get_mut(mutated).unwrap() = Object::Thread { ctx: 9 };
        objects.context_finished(9);
        let woken: Vec<_> = objects
            .changed_waiters()
            .into_iter()
            .map(|(ctx, _)| ctx)
            .collect();
        assert_eq!(woken, [103]);

        objects.close(thread7);
        objects.close(mutex7);
        objects.close(mutex8);
        objects.close(mutated);
        assert!(objects.context_objects.is_empty());
    }

    #[test]
    fn slab_slot_reuse_rejects_stale_identities_and_handles_default_fast_overflow() {
        let mut objects = Objects::default();
        let first = objects.insert_owned(11_u32).unwrap();
        assert_eq!(objects.owned(first), Some(&11));
        assert_eq!(objects.release(first), Some(Some(11)));
        let second = objects.insert_owned(22_u32).unwrap();
        assert_eq!(first.slot, second.slot);
        assert_ne!(first.id, second.id);
        assert_eq!(objects.owned(first), None);
        assert_eq!(objects.owned(second), Some(&22));
        // Overflow default fast table (> 0x8000) and non-aligned handle in default namespace.
        let high = (DEFAULT_FAST_SLOTS as u32 + 5) * 4;
        assert!(objects.insert_handle_at(high, Object::Host(Box::new(33_u32))));
        assert_eq!(objects.host::<u32>(high), Some(&33));
        assert!(objects.insert_handle_at(0x105, Object::Host(Box::new(44_u32))));
        assert_eq!(objects.host::<u32>(0x105), Some(&44));
        assert!(objects.close(high).is_some());
        assert_eq!(objects.host::<u32>(high), None);
        assert!(objects.close(0x105).is_some());
        assert_eq!(objects.host::<u32>(0x105), None);
    }
}
