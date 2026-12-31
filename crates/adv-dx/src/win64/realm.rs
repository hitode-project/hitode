//! What a 64-bit process sees of the objects and storage the fronts hand it.
//!
//! The fronts keep their objects in the machine's own memory, laid out for
//! Win32, and know each by its address there. The caller lives in another
//! address space, where a [`Realm`] gives the same address an
//! [`InterfaceLayout::Win64`](adv_abi::com::InterfaceLayout) header: a table of
//! eight-byte slots, and no counter, since the host counts references. Each slot
//! leads to a stub that names its method and enters the machine through the
//! first method the process called; [`arrived`] tells it from there.
//!
//! Storage a method maps for its caller appears in the caller's memory
//! [`MIRROR`] above its address in the machine's, from [`lend`] until
//! [`reclaim`]. While a handler runs, its [`Lens`](super::lens::Lens) finds the
//! caller's bytes there.
use super::bridge::Proxies;
use super::lens::{Addresses, NOWHERE};
use super::{Entry, Host, lookup};
use adv_abi::Env;
use adv_abi::com::Header64;
use adv_abi::guest::GuestPtr64;
use adv_abi::guest::ms_x64::{Gpr, Invocation};
use adv_cpu::GuestVa;
use adv_cpu::amd64::{GuestAddressSpace, MemoryError, Permissions, ScalarState};
use adv_cpu::backend::{GuestExt, MemFault, Prot};
use adv_machine::amd64::{Placement, Vm64};
use adv_machine::layout::{THUNK_BASE, THUNK_CAP, THUNK_STRIDE};
use adv_machine::{Ext, Sys};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

const PAGE: u32 = 0x1000;
/// Where a surface finds [pixels of its caller's](Pixels).
const PIXELS: u32 = 0xb000_0000;
/// Addresses for interfaces, in both the machine's memory and the caller's. The
/// machine maps nothing up there, and a process that asks for no address of its
/// own is given none there.
pub(super) const POOL: u32 = 0xe000_0000;
pub(super) const POOL_END: u32 = 0xffff_0000;
/// Room every interface has: a [`Header64`], and what a front keeps in its own.
const INTERFACE: u32 = 16;
/// Interfaces a call finds ready. It creates no more than these.
const READY: usize = 1024;

/// Pages of the caller's that belong to the realm, far from its images, stacks
/// and allocations.
const STUBS: u64 = 0x5000_0000_0000;
const STUB: u64 = 16;
/// Where stubs find the address of the method they enter through.
const GATE: u64 = STUBS + STUB * THUNK_CAP as u64;
const TABLES: u64 = 0x5000_0100_0000;
const TABLES_SIZE: u64 = 0x8_0000;
pub(super) const MIRROR: u64 = 0x5001_0000_0000;
/// The mirror's room: every address below [`PIXELS`], past which no front maps
/// storage for its caller.
const MIRROR_SIZE: u64 = PIXELS as u64;
/// Mapped storage that stays in the caller's memory for the next time.
const RESIDENT: u64 = 0x400_0000;
const CHUNK: u64 = 0x1_0000;

/// What a stub leaves in the high half of R11, which no callee is passed.
const CALLS: u64 = 0xadf0_cadc_0000_0000;

const WRITABLE: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};

/// Addresses for the interfaces of a 64-bit process.
#[derive(Clone, Default)]
pub(crate) struct Interfaces(Rc<RefCell<Pool>>);

#[derive(Default)]
struct Pool {
    free: Vec<u32>,
    live: HashSet<u32>,
    /// Interfaces whose headers the caller has yet to see.
    fresh: Vec<u32>,
    next: u32,
}

impl Interfaces {
    /// Room for an interface, or `None` where there is none left.
    pub fn alloc(&self) -> Option<u32> {
        let pool = &mut *self.0.borrow_mut();
        let key = pool.free.pop()?;
        pool.live.insert(key);
        pool.fresh.push(key);
        Some(key)
    }

    /// How many there are.
    #[cfg(test)]
    pub fn live(&self) -> usize {
        self.0.borrow().live.len()
    }

    /// Whether `key` was one of these.
    pub fn free(&self, key: u32) -> bool {
        let pool = &mut *self.0.borrow_mut();
        let known = pool.live.remove(&key);
        if known {
            pool.free.push(key);
        }
        known
    }
}

/// The interfaces of a 64-bit process, or `None` in a Win32 one, where a front
/// takes room for one from its own heap.
pub(crate) fn interfaces(ext: &Ext) -> Option<Interfaces> {
    ext.try_get::<Rc<Realm>>()
        .map(|realm| realm.interfaces.clone())
}

/// A table of methods, as the front has it and as the caller does.
struct Table {
    wide: u64,
    thunks: Vec<u32>,
}

/// Storage a front maps for its caller.
#[derive(Clone, Copy)]
pub(crate) struct Loan {
    /// What the front frees the storage by, at which point the loan
    /// [ends](forget), or [`SURFACES`].
    pub owner: u32,
    pub at: u32,
    pub length: u32,
    /// Whether the caller finds what the storage holds.
    pub read: bool,
    /// Whether the front wants what the caller leaves there.
    pub written: bool,
}

/// The owner of the pixels of DirectDraw's surfaces, which share an arena.
pub(crate) const SURFACES: u32 = 0;

/// A [`Loan`] the caller has.
pub(super) struct Lent {
    owner: u32,
    at: u32,
    length: u32,
    /// Whether the front wants what the caller leaves there.
    kept: bool,
}

impl Lent {
    pub fn range(&self) -> Range<u64> {
        let start = u64::from(self.at);
        start..start + u64::from(self.length)
    }
}

/// Memory of the caller's that surfaces keep their pixels in: its address, the
/// one a front knows, and its length.
#[derive(Default)]
pub(super) struct Pixels(Vec<(u64, u32, u32)>);

impl Pixels {
    /// The address of `bytes` at `wide`, or one that leads nowhere.
    pub fn keep(&mut self, wide: u64, bytes: u64) -> u32 {
        let Some(length) = u32::try_from(bytes).ok().filter(|&length| length != 0) else {
            return NOWHERE;
        };
        let mut known = self.0.iter();
        if let Some(known) = known.find(|known| known.0 == wide && known.2 >= length) {
            return known.1;
        }
        let skew = wide as u32 % PAGE;
        let Some(room) = length.checked_add(skew + 2 * PAGE - 1) else {
            return NOWHERE;
        };
        let room = room & !(PAGE - 1);
        // Kept in order of address, so gaps lie between neighbors.
        let mut at = PIXELS;
        let mut index = 0;
        for &(_, narrow, length) in &self.0 {
            if narrow - narrow % PAGE - at >= room {
                break;
            }
            at = (narrow + length).next_multiple_of(PAGE) + PAGE;
            index += 1;
        }
        if at > POOL || POOL - at < room {
            return NOWHERE;
        }
        self.0.insert(index, (wide, at + skew, length));
        at + skew
    }

    /// The caller's address of `narrow` and how much follows it.
    pub fn find(&self, narrow: u32) -> Option<(u64, u32)> {
        let index = self.0.partition_point(|&(_, start, _)| start <= narrow);
        let &(wide, start, length) = self.0.get(index.checked_sub(1)?)?;
        let offset = narrow - start;
        (offset < length).then(|| (wide.wrapping_add(offset.into()), length - offset))
    }
}

/// Take back what surfaces no longer need, as they tell by address: the pixels
/// one keeps of its caller's, and those one is locked at.
pub(crate) fn retain_surfaces(ext: &Ext, kept: impl Fn(u32) -> bool, locked: impl Fn(u32) -> bool) {
    if let Some(realm) = ext.try_get::<Rc<Realm>>() {
        let mut pixels = realm.pixels.borrow_mut();
        pixels.0.retain(|&(_, narrow, _)| kept(narrow));
        let mut lent = realm.lent.borrow_mut();
        lent.retain(|lent| lent.owner != SURFACES || locked(lent.at));
    }
}

/// Tell the height and pitch of the surface the caller describes anew, which
/// stand where its description leaves them out. Both are zero after the call.
pub(crate) fn describe_surface(ext: &Ext, (height, pitch): (u32, u32)) {
    if let Some(realm) = ext.try_get::<Rc<Realm>>() {
        realm.described.set((height, pitch));
    }
}

/// Whether DirectDraw has pixels in use that [`retain_surfaces`] may take back.
pub(crate) fn holds_surfaces(ext: &Ext) -> bool {
    ext.try_get::<Rc<Realm>>().is_some_and(|realm| {
        let lent = realm.lent.borrow();
        !realm.pixels.borrow().0.is_empty() || lent.iter().any(|lent| lent.owner == SURFACES)
    })
}

/// End the loans of storage about to be freed.
pub(crate) fn forget(ext: &Ext, owner: u32) {
    if let Some(realm) = ext.try_get::<Rc<Realm>>() {
        let mut lent = realm.lent.borrow_mut();
        lent.retain(|lent| lent.owner != owner);
    }
}

/// Whether the caller has storage mapped, which the front has yet to get back.
#[cfg(feature = "gpu")]
pub(super) fn is_lending(ext: &Ext) -> bool {
    let realm = ext.try_get::<Rc<Realm>>();
    realm.is_some_and(|realm| !realm.lent.borrow().is_empty())
}

/// How the next `Guest::map` call through [`Lens`](super::lens::Lens) interacts
/// with the caller's mirror pages.
#[derive(Clone, Copy, Default)]
pub(super) enum MirrorOp {
    #[default]
    None,
    MapOnly,
    MapAndCopyIn,
    CopyOut,
}

pub(crate) struct Realm {
    interfaces: Interfaces,
    /// Tables by the front's address, and where the next goes.
    tables: RefCell<HashMap<u32, Table>>,
    next_table: Cell<u64>,
    /// Entries by thunk, of methods called through stubs.
    entries: RefCell<HashMap<u32, Entry>>,
    pub(super) lent: RefCell<Vec<Lent>>,
    /// Chunks of [`MIRROR`] the caller has mapped, whether lent or not.
    resident: RefCell<BTreeSet<u64>>,
    /// How the next `Guest::map` call handles mirror storage.
    pub(super) mirroring: Cell<MirrorOp>,
    /// Whether a handler has a lens, without which the caller's memory is out of
    /// its reach.
    pub(super) seeing: Cell<bool>,
    pub(super) pixels: RefCell<Pixels>,
    /// See [`describe_surface`].
    pub(super) described: Cell<(u32, u32)>,
    pub(super) proxies: Rc<RefCell<Proxies>>,
    pub(super) addresses: Rc<RefCell<Addresses>>,
}

/// The realm of the current process, made for the first method it calls. What
/// it cannot do without is mapped here, before any object exists.
pub(super) fn enter(host: &mut dyn Host) -> Result<Rc<Realm>, MemoryError> {
    if let Some(realm) = host.env().ext.try_get::<Rc<Realm>>() {
        let realm = realm.clone();
        if realm.interfaces.0.borrow().free.len() < READY {
            // A process without memory can still use what it has.
            let _ = realm.refill(host);
        }
        return Ok(realm);
    }
    let gate = host.invocation().state.rip;
    let space = host.invocation().space;
    let mut stubs = Vec::with_capacity((GATE - STUBS) as usize + 8);
    for thunk in 0..THUNK_CAP {
        // mov r11, CALLS | thunk; jmp [GATE]
        stubs.extend_from_slice(&[0x49, 0xbb]);
        stubs.extend_from_slice(&(CALLS | u64::from(thunk)).to_le_bytes());
        stubs.extend_from_slice(&[0xff, 0x25]);
        let next = STUBS + stubs.len() as u64 + 4;
        stubs.extend_from_slice(&((GATE - next) as u32).to_le_bytes());
    }
    stubs.extend_from_slice(&gate.to_le_bytes());
    let length = (stubs.len() as u64).next_multiple_of(PAGE.into());
    space.map_zeroed(STUBS, length, WRITABLE)?;
    let code = Permissions {
        read: true,
        write: false,
        execute: true,
    };
    let ready = space
        .write(STUBS, &stubs)
        .and_then(|()| space.protect(STUBS, length, code))
        .and_then(|()| space.map_zeroed(TABLES, TABLES_SIZE, WRITABLE));
    if let Err(error) = ready {
        let _ = space.unmap(STUBS, length);
        return Err(error);
    }
    let realm = Rc::new(Realm {
        interfaces: Interfaces::default(),
        tables: RefCell::default(),
        next_table: Cell::new(TABLES),
        entries: RefCell::default(),
        lent: RefCell::default(),
        resident: RefCell::default(),
        mirroring: Cell::default(),
        seeing: Cell::default(),
        pixels: RefCell::default(),
        described: Cell::default(),
        proxies: Rc::default(),
        addresses: Rc::default(),
    });
    if let Err(error) = realm.refill(host) {
        let space = host.invocation().space;
        let _ = space.unmap(STUBS, length);
        let _ = space.unmap(TABLES, TABLES_SIZE);
        return Err(error);
    }
    let ext = host.env().ext;
    ext.insert(realm.clone());
    crate::ddraw::use_interfaces(ext, &realm.interfaces);
    Ok(realm)
}

/// Keep the realm's addresses from everything a 64-bit process allocates, maps
/// or asks for. Nothing is mapped there until the process calls a front, and what
/// it has there already stays its own.
pub fn reserve_realm(vm: &mut Vm64) -> Result<(), MemoryError> {
    let ranges = [
        u64::from(POOL)..u64::from(POOL_END),
        STUBS..(GATE + 8).next_multiple_of(CHUNK),
        TABLES..TABLES + TABLES_SIZE,
        MIRROR..MIRROR + MIRROR_SIZE,
    ];
    for range in ranges {
        let mut at = range.start;
        while at < range.end {
            let (taken, GuestVa(end)) = vm.region(GuestVa(at));
            let end = end.min(range.end);
            if taken.is_none() {
                vm.reserve(Placement::Fixed(GuestVa(at)), end - at)?;
            }
            // Nothing else can have the rest of the last granule.
            at = end.next_multiple_of(CHUNK);
        }
    }
    Ok(())
}

impl Realm {
    #[cfg(test)]
    pub fn interfaces(&self) -> &Interfaces {
        &self.interfaces
    }

    /// Make room for the interfaces a call may create.
    fn refill(&self, host: &mut dyn Host) -> Result<(), MemoryError> {
        let pool = &mut *self.interfaces.0.borrow_mut();
        let per_page = (PAGE / INTERFACE) as usize;
        let mut next = pool.next.max(POOL);
        while pool.free.len() < READY + per_page {
            if next >= POOL_END {
                return Err(MemoryError::PageLimit);
            }
            let page = next;
            next += PAGE;
            match host
                .invocation()
                .space
                .map_zeroed(page.into(), PAGE.into(), WRITABLE)
            {
                Ok(()) => (),
                // The process put something of its own there.
                Err(MemoryError::AlreadyMapped(_)) => continue,
                Err(error) => return Err(error),
            }
            let env = host.env();
            let mapped =
                env.sys.vm.reserve_at(page, PAGE) && env.cpu.map(page, PAGE, Prot::RW).is_ok();
            if !mapped {
                let _ = host.invocation().space.unmap(page.into(), PAGE.into());
                return Err(MemoryError::HostMapping);
            }
            pool.next = next;
            let keys = (page..page + PAGE).step_by(INTERFACE as usize);
            // The lowest is used first.
            pool.free.extend(keys.rev());
        }
        Ok(())
    }

    /// Show the caller the headers of the interfaces made since the last time.
    pub fn publish(&self, host: &mut dyn Host) -> Result<(), MemoryError> {
        let fresh = {
            let pool = &mut *self.interfaces.0.borrow_mut();
            if pool.fresh.is_empty() {
                return Ok(());
            }
            let mut fresh = std::mem::take(&mut pool.fresh);
            fresh.retain(|key| pool.live.contains(key));
            fresh
        };
        for (index, &key) in fresh.iter().enumerate() {
            if let Err(error) = self.show(host, key) {
                // The caller has yet to see this one and those after it.
                let pool = &mut *self.interfaces.0.borrow_mut();
                pool.fresh.extend(&fresh[index..]);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Show the caller the header of the interface `key`.
    fn show(&self, host: &mut dyn Host, key: u32) -> Result<(), MemoryError> {
        let unreadable = |_| MemoryError::Unmapped(key.into());
        let vtable = host.env().cpu.read_u32(key).map_err(unreadable)?;
        let known = self.tables.borrow().get(&vtable).map(|table| table.wide);
        let wide = match known {
            Some(wide) => wide,
            None => self.table(host, vtable)?,
        };
        let header = Header64 {
            vtable: GuestPtr64::new(wide),
            counter: GuestPtr64::default(),
        };
        GuestPtr64::new(key.into()).write(host.invocation().space, header)
    }

    /// Give the caller a table with the methods of the front's at `vtable`.
    fn table(&self, host: &mut dyn Host, vtable: u32) -> Result<u64, MemoryError> {
        let mut thunks = Vec::new();
        loop {
            let env = host.env();
            let slot = env.cpu.read_u32(vtable + 4 * thunks.len() as u32);
            let Some(thunk) = slot
                .ok()
                .and_then(thunk_at)
                .filter(|&thunk| thunk < env.sys.thunks.len())
            else {
                break;
            };
            // A front may lay out its tables one after the other.
            let starts = env.sys.thunks.get(thunk).name.ends_with("::QueryInterface");
            if starts && !thunks.is_empty() {
                break;
            }
            thunks.push(thunk);
        }
        let wide = self.next_table.get();
        let end = wide + 8 * thunks.len() as u64;
        if end > TABLES + TABLES_SIZE {
            return Err(MemoryError::PageLimit);
        }
        for (slot, &thunk) in thunks.iter().enumerate() {
            let direct = {
                let env = host.env();
                let method = env.sys.thunks.get(thunk);
                let (module, name) = (method.module.clone(), method.name.clone());
                host.method(&module, &name)
            };
            let code = direct.unwrap_or(STUBS + STUB * u64::from(thunk));
            let slot = GuestPtr64::new(wide + 8 * slot as u64);
            slot.write(host.invocation().space, code)?;
        }
        self.next_table.set(end);
        self.tables
            .borrow_mut()
            .insert(vtable, Table { wide, thunks });
        Ok(wide)
    }

    /// Whether `key` is an interface whose own table lists the current method.
    pub fn receives(&self, env: &Env<'_>, key: u32) -> bool {
        if !self.interfaces.0.borrow().live.contains(&key) {
            return false;
        }
        let tables = self.tables.borrow();
        let table = env.cpu.read_u32(key).ok().and_then(|at| tables.get(&at));
        table.is_some_and(|table| table.thunks.contains(&env.thunk))
    }

    /// The front's address for storage or pixels of the caller's, and one that
    /// leads nowhere for any other.
    pub fn narrow(&self, wide: u64) -> u32 {
        if wide == 0 {
            return 0;
        }
        let mirrored = wide.checked_sub(MIRROR).map(u32::try_from);
        if let Some(Ok(at)) = mirrored {
            return at;
        }
        let pixels = self.pixels.borrow();
        let known = pixels.0.iter().find_map(|&(start, narrow, length)| {
            let offset = wide.checked_sub(start)?;
            (offset < length.into()).then(|| narrow + offset as u32)
        });
        known.unwrap_or(u32::MAX)
    }

    /// The caller's address for one a front hands out: an interface, storage it
    /// maps or pixels it was given.
    pub fn wide(&self, narrow: u32) -> u64 {
        match narrow {
            0 | POOL.. => narrow.into(),
            PIXELS.. => {
                let known = self.pixels.borrow().find(narrow);
                known.map_or(0, |(wide, _)| wide)
            }
            _ => MIRROR + u64::from(narrow),
        }
    }

    /// Give the caller pages for storage at `at`, which may have some already.
    pub fn map_mirror(
        &self,
        space: &mut GuestAddressSpace,
        at: u32,
        length: u32,
    ) -> Result<(), MemoryError> {
        let chunks = |range: Range<u64>| range.start / CHUNK..range.end.div_ceil(CHUNK);
        let start = u64::from(at);
        let wanted = chunks(start..start + u64::from(length));
        let resident = &mut *self.resident.borrow_mut();
        if (resident.len() as u64 + wanted.end - wanted.start) * CHUNK > RESIDENT {
            let lent = self.lent.borrow();
            resident.retain(|chunk| {
                let kept = lent.iter().any(|lent| chunks(lent.range()).contains(chunk));
                kept || space.unmap(MIRROR + chunk * CHUNK, CHUNK).is_err()
            });
        }
        for chunk in wanted {
            if !resident.contains(&chunk) {
                space.map_zeroed(MIRROR + chunk * CHUNK, CHUNK, WRITABLE)?;
                resident.insert(chunk);
            }
        }
        Ok(())
    }
}

/// Show the caller the interfaces its call made.
pub(super) fn publish(host: &mut dyn Host) -> Result<(), MemoryError> {
    let realm = host.env().ext.try_get::<Rc<Realm>>().cloned();
    realm.map_or(Ok(()), |realm| realm.publish(host))
}

/// The thunk whose entry is at `address`.
fn thunk_at(address: u32) -> Option<u32> {
    let offset = address.checked_sub(THUNK_BASE)?;
    let thunk = offset / THUNK_STRIDE;
    (offset % THUNK_STRIDE == 0 && thunk < THUNK_CAP).then_some(thunk)
}

/// Pixels lent to a Wine memory DC. A cancelled guest call drops its loan
/// without needing the caller's address space back.
pub struct DcPixels {
    realm: Rc<Realm>,
    at: u32,
    length: u32,
}

impl DcPixels {
    pub fn lend(env: &mut Env<'_>, surface: crate::interop::DcSurface) -> Result<Self, String> {
        let at = surface.pixels;
        let length = surface
            .pitch
            .checked_mul(surface.height)
            .ok_or("DC size overflow")?;
        lend(
            env,
            Loan {
                owner: at,
                at,
                length,
                read: true,
                written: true,
            },
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            realm: env.ext.get::<Rc<Realm>>().clone(),
            at,
            length,
        })
    }

    pub fn address(&self) -> u64 {
        self.realm.wide(self.at)
    }

    pub fn reclaim(self, env: &mut Env<'_>) -> Result<(), String> {
        reclaim(env, self.at, self.length).map_err(|error| error.to_string())
    }
}

impl Drop for DcPixels {
    fn drop(&mut self) {
        self.realm
            .lent
            .borrow_mut()
            .retain(|loan| loan.owner != self.at);
    }
}

pub(crate) fn is_wide(ext: &Ext) -> bool {
    ext.try_get::<Rc<Realm>>().is_some()
}

/// Whether every mirror chunk covering `[at, at + length)` is currently resident
/// in the 64-bit caller's address space.
pub(crate) fn mirror_resident(ext: &Ext, at: u32, length: u32) -> bool {
    let Some(realm) = ext.try_get::<Rc<Realm>>() else {
        return false;
    };
    if length == 0 || at >= PIXELS {
        return true;
    }
    let Some(end) = at.checked_add(length) else {
        return false;
    };
    let start = u64::from(at) / CHUNK;
    let stop = u64::from(end).div_ceil(CHUNK);
    let resident = realm.resident.borrow();
    (start..stop).all(|chunk| resident.contains(&chunk))
}

/// Remove a single exact loan entry without copying back (error rollback).
pub(crate) fn unlend_exact(ext: &Ext, at: u32, length: u32) {
    if let Some(realm) = ext.try_get::<Rc<Realm>>() {
        let mut lent = realm.lent.borrow_mut();
        if let Some(pos) = lent
            .iter()
            .position(|entry| entry.at == at && entry.length == length)
        {
            lent.remove(pos);
        }
    }
}

/// Direct variant of [`lend`] taking split `ext` and `cpu` borrows.
pub(crate) fn lend_direct(
    ext: &Ext,
    cpu: &mut dyn adv_cpu::backend::Guest,
    loan: Loan,
) -> Result<bool, MemFault> {
    let Some(realm) = ext.try_get::<Rc<Realm>>().cloned() else {
        return Ok(false);
    };
    let Loan { at, length, .. } = loan;
    if length == 0 || at >= PIXELS {
        return Ok(false);
    }
    if let Some(lent) = realm
        .lent
        .borrow_mut()
        .iter_mut()
        .find(|lent| (lent.at, lent.length) == (at, length))
    {
        lent.kept |= loan.written;
        return Ok(true);
    }
    let fault = MemFault {
        addr: at,
        len: length,
    };
    if !realm.seeing.get() || at.checked_add(length).is_none() {
        return Err(fault);
    }
    realm.mirroring.set(if loan.read {
        MirrorOp::MapAndCopyIn
    } else {
        MirrorOp::MapOnly
    });
    cpu.map(at, length, Prot::RW)?;
    realm.lent.borrow_mut().push(Lent {
        owner: loan.owner,
        at,
        length,
        kept: loan.written,
    });
    Ok(true)
}

/// Map storage for a 64-bit caller until it is [reclaimed](reclaim), which needs
/// a lens. A caller that has it already keeps it as it is. A Win32 caller has the
/// storage itself.
pub(crate) fn lend(env: &mut Env<'_>, loan: Loan) -> Result<(), MemFault> {
    lend_direct(env.ext, env.cpu, loan).map(|_| ())
}

/// End every loan of storage in `length` bytes at `at`, and give the front what
/// the caller left there.
pub(crate) fn reclaim(env: &mut Env<'_>, at: u32, length: u32) -> Result<(), MemFault> {
    let Some(realm) = env.ext.try_get::<Rc<Realm>>().cloned() else {
        return Ok(());
    };
    let whole = u64::from(at)..u64::from(at) + u64::from(length);
    let within = |lent: &Lent| {
        let range = lent.range();
        range.start < whole.end && whole.start < range.end
    };
    let mut single_kept = None;
    let mut kept_count = 0usize;
    for lent in realm.lent.borrow().iter() {
        if lent.kept && within(lent) {
            single_kept = Some((lent.at, lent.length));
            kept_count += 1;
        }
    }
    if kept_count == 0 {
        realm.lent.borrow_mut().retain(|lent| !within(lent));
        return Ok(());
    }
    if kept_count == 1
        && let Some((at, length)) = single_kept
    {
        realm.mirroring.set(MirrorOp::CopyOut);
        let result = env.cpu.map(at, length, Prot::RW);
        realm.lent.borrow_mut().retain(|lent| !within(lent));
        return result;
    }
    let mut kept = Vec::with_capacity(kept_count);
    for lent in realm.lent.borrow().iter() {
        if lent.kept && within(lent) {
            kept.push((lent.at, vec![0; lent.length as usize]));
        }
    }
    // What the caller made unreadable keeps the front's own contents.
    let read = kept
        .iter_mut()
        .try_for_each(|(at, bytes)| env.cpu.read(*at, bytes));
    realm.lent.borrow_mut().retain(|lent| !within(lent));
    read?;
    kept.iter()
        .try_for_each(|(at, bytes)| env.cpu.write(*at, bytes))
}

/// The caller's address for storage a front maps at `at`.
pub(crate) fn mapped(env: &Env<'_>, at: u32) -> u64 {
    let realm = env.ext.try_get::<Rc<Realm>>();
    realm.map_or(at.into(), |realm| realm.wide(at))
}

/// The front's address for storage its caller names.
pub(crate) fn named(env: &Env<'_>, wide: u64) -> u32 {
    let realm = env.ext.try_get::<Rc<Realm>>();
    realm.map_or(u32::MAX, |realm| realm.narrow(wide))
}

/// The host of a method the guest reached through a stub: the same machine at
/// another thunk.
pub(super) struct Through<'a> {
    pub host: &'a mut dyn Host,
    pub thunk: u32,
}

impl Host for Through<'_> {
    fn invocation(&mut self) -> Invocation<'_> {
        self.host.invocation()
    }
    fn env(&mut self) -> Env<'_> {
        Env {
            thunk: self.thunk,
            ..self.host.env()
        }
    }
    fn method(&mut self, module: &str, name: &str) -> Option<u64> {
        self.host.method(module, name)
    }
}

/// Whether a stub led to the instruction `state` is at.
pub(super) fn is_through_stub(state: &ScalarState) -> bool {
    state.regs[Gpr::R11 as usize] >> 32 == CALLS >> 32
}

/// The thunk and entry of the method whose stub led here, if one did.
pub(super) fn arrived(host: &mut dyn Host) -> Option<(u32, Option<Entry>)> {
    let state = host.invocation().state;
    if !is_through_stub(state) {
        return None;
    }
    let thunk = std::mem::take(&mut state.regs[Gpr::R11 as usize]) as u32;
    let env = host.env();
    let realm = env.ext.try_get::<Rc<Realm>>()?;
    if let Some(&entry) = realm.entries.borrow().get(&thunk) {
        return Some((thunk, Some(entry)));
    }
    let method = env.sys.thunks.get(thunk);
    let entry = lookup(&method.module, &method.name);
    if let Some(entry) = entry {
        realm.entries.borrow_mut().insert(thunk, entry);
    }
    Some((thunk, entry))
}

/// Ask for the exact time of the current thread's next timed wait. A thread of a
/// 64-bit process has no context of the machine's: its scheduler reads the time
/// off [`Outcome::Block`](adv_abi::Outcome::Block) and need not round it.
pub(crate) fn keep_exact_deadline(sys: &mut Sys) {
    if has_context(sys) {
        sys.keep_exact_deadline();
    }
}

/// Tell the machine that the current thread submitted a frame, which one of its
/// contexts then waits with. It paces no threads of a 64-bit process.
pub(crate) fn submitted_frame(sys: &mut Sys) {
    if has_context(sys) {
        sys.submitted_frame();
    }
}

/// Whether the current thread is one of the machine's contexts.
pub(crate) fn has_context(sys: &Sys) -> bool {
    (sys.current as usize) < sys.contexts.len()
}

/// Whether the thread of a call the machine was asked to wait for is gone. The
/// machine has no context for the threads of a 64-bit process, whose scheduler
/// drops the call's continuation when one ends.
#[cfg(feature = "gpu")]
pub(crate) fn has_ended(sys: &Sys, context: adv_machine::CtxId) -> bool {
    match sys.contexts.get(context as usize) {
        Some(context) => context.is_done(),
        None => !sys.contexts.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: A64-CALL-6, A64-AMD64-2
    #[test]
    fn reserved_addresses_are_for_the_realm_alone() {
        let mut vm = Vm64::new(GuestAddressSpace::new(8));
        // An image can lie where interfaces go, short of a whole granule.
        let image = u64::from(POOL) + 2 * CHUNK;
        vm.allocate(Placement::Fixed(GuestVa(image)), PAGE.into())
            .unwrap();
        reserve_realm(&mut vm).unwrap();
        let kept = [
            POOL.into(),
            image + CHUNK,
            u64::from(POOL_END) - CHUNK,
            STUBS,
            GATE & !(CHUNK - 1),
            TABLES,
            MIRROR,
            MIRROR + MIRROR_SIZE - CHUNK,
        ];
        for at in kept {
            let asked = vm.reserve(Placement::Fixed(GuestVa(at)), CHUNK);
            assert!(asked.is_err(), "{at:#x}");
        }
        // What is left below 4 GiB lies on either side of the pool.
        let below = vm
            .reserve_below(Placement::TopDown, CHUNK, 1 << 32, CHUNK)
            .unwrap();
        assert_eq!(below.0, u64::from(POOL_END));
        let below = vm
            .reserve_below(Placement::TopDown, CHUNK, POOL_END.into(), CHUNK)
            .unwrap();
        assert_eq!(below.0, u64::from(POOL) - CHUNK);
        // They take no memory, and the realm still maps pages there.
        assert!(vm.memory.page_permissions(STUBS).is_none());
        for at in [POOL.into(), STUBS, TABLES, MIRROR] {
            vm.memory.map_zeroed(at, PAGE.into(), WRITABLE).unwrap();
        }
    }
}
