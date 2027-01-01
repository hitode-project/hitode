//! Critical sections and slim locks as the guest's `ntdll` keeps them, for a
//! thread nobody is contending with. A lock that would wait, wake a waiter or
//! is in a state these functions do not leave behind is the guest code's.
use std::mem::offset_of;

use super::*;
use crate::guest::nt64::{CriticalSection64, SrwState};
use Class::Integer;

/// Offset of the thread id in a 64-bit TEB's `ClientId`.
const TEB_THREAD: u64 = 0x48;
/// Offset of [`Hold`] in the section.
const HOLD: u64 = offset_of!(CriticalSection64, lock_count) as u64;
const SPIN_COUNT: u64 = offset_of!(CriticalSection64, spin_count) as u64;

const fn critical_section(call: Body64Fn) -> DirectBody64 {
    // `ntdll` returns a status even where the documented result is void.
    function(call, Some(Integer), &[Integer])
        .with(Input::Teb)
        .unwrap()
}
pub(super) const ENTER: DirectBody64 = critical_section(enter);
pub(super) const TRY_ENTER: DirectBody64 = critical_section(try_enter);
pub(super) const LEAVE: DirectBody64 = critical_section(leave);
pub(super) const ACQUIRE_EXCLUSIVE: DirectBody64 = function(acquire_exclusive, None, &[Integer]);
pub(super) const ACQUIRE_SHARED: DirectBody64 = function(acquire_shared, None, &[Integer]);
pub(super) const TRY_ACQUIRE_EXCLUSIVE: DirectBody64 =
    function(acquire_exclusive, Some(Integer), &[Integer]);
pub(super) const TRY_ACQUIRE_SHARED: DirectBody64 =
    function(acquire_shared, Some(Integer), &[Integer]);
pub(super) const RELEASE_EXCLUSIVE: DirectBody64 = function(release_exclusive, None, &[Integer]);
pub(super) const RELEASE_SHARED: DirectBody64 = function(release_shared, None, &[Integer]);

/// The part of an `RTL_CRITICAL_SECTION` that taking and leaving it changes.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
struct Hold {
    /// Entries, nested ones and waiting threads included, less one.
    lock: i32,
    recursion: i32,
    owner: u64,
}

const FREE: Hold = Hold {
    lock: -1,
    recursion: 0,
    owner: 0,
};

impl Hold {
    /// Held by `thread`, with counts its own entries explain. More in `lock`
    /// are other threads waiting.
    fn held_by(self, thread: u64) -> bool {
        self.owner == thread && self.recursion > 0 && self.lock >= self.recursion - 1
    }
}

fn hold(memory: &Memory64<'_>, section: u64, teb: u64) -> Result<(u64, Hold, u64), Stop> {
    let at = section.checked_add(HOLD).ok_or(Stop::Slow)?;
    if section == 0 {
        return Err(Stop::Slow);
    }
    let thread = teb.checked_add(TEB_THREAD).ok_or(Stop::Slow)?;
    let thread: u32 = memory.load(thread)?;
    Ok((at, memory.load(at)?, u64::from(thread)))
}

fn take(memory: &mut Memory64<'_>, section: u64, teb: u64) -> Result<(), Stop> {
    let (at, hold, thread) = hold(memory, section, teb)?;
    let taken = if hold == FREE {
        Hold {
            lock: 0,
            recursion: 1,
            owner: thread,
        }
    } else if hold.held_by(thread)
        && let (Some(lock), Some(recursion)) =
            (hold.lock.checked_add(1), hold.recursion.checked_add(1))
    {
        Hold {
            lock,
            recursion,
            ..hold
        }
    } else {
        return Err(Stop::Guest);
    };
    memory.store(at, taken)
}

/// `ntdll` reads the spin count before it takes the section, so one whose end
/// is out of reach faults there. Trying and leaving never look at it.
fn enter(memory: &mut Memory64<'_>, [section, teb, ..]: [u64; 7]) -> Result<u64, Stop> {
    let spin_count = section.checked_add(SPIN_COUNT).ok_or(Stop::Slow)?;
    memory.check(spin_count, size_of::<u64>(), Access::Read)?;
    take(memory, section, teb).map(|()| 0)
}

fn try_enter(memory: &mut Memory64<'_>, [section, teb, ..]: [u64; 7]) -> Result<u64, Stop> {
    take(memory, section, teb).map(|()| 1)
}

fn leave(memory: &mut Memory64<'_>, [section, teb, ..]: [u64; 7]) -> Result<u64, Stop> {
    let (at, hold, thread) = hold(memory, section, teb)?;
    if !hold.held_by(thread) {
        return Err(Stop::Guest);
    }
    let left = match (hold.recursion, hold.lock) {
        (1, 0) => FREE,
        // The last entry goes and a thread waits: it has to be woken.
        (1, _) => return Err(Stop::Guest),
        _ => Hold {
            lock: hold.lock - 1,
            recursion: hold.recursion - 1,
            ..hold
        },
    };
    memory.store(at, left)?;
    Ok(0)
}

const SRW_FREE: SrwState = SrwState {
    exclusive: 0,
    owners: 0,
};
const SRW_EXCLUSIVE: SrwState = SrwState {
    exclusive: 1,
    owners: 1,
};

/// Take the lock, or stop where `ntdll` would wait or answer that it cannot.
/// The result is the TRUE of the functions that try; the others return nothing.
fn acquire_exclusive(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    if memory.load::<SrwState>(lock)? != SRW_FREE {
        return Err(Stop::Guest);
    }
    memory.store(lock, SRW_EXCLUSIVE)?;
    Ok(1)
}

/// As [`acquire_exclusive`]. A thread that waits to own the lock alone goes
/// before any that would share it.
fn acquire_shared(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    let SrwState { exclusive, owners } = memory.load(lock)?;
    let (0, Some(owners)) = (exclusive, owners.checked_add(1)) else {
        return Err(Stop::Guest);
    };
    memory.store(lock, SrwState { exclusive, owners })?;
    Ok(1)
}

/// Threads waiting to share the lock leave no mark in it, so releasing it
/// always wakes them. Only the machine can say there are none.
fn release_exclusive(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    if !memory.host.no_waiters || memory.load::<SrwState>(lock)? != SRW_EXCLUSIVE {
        return Err(Stop::Guest);
    }
    memory.store(lock, SRW_FREE)?;
    Ok(0)
}

/// The last owner to leave wakes a thread that waits to own the lock alone.
/// Those are counted, and no thread waits to share a lock that others share
/// unless one of them is there.
fn release_shared(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    let SrwState { exclusive, owners } = memory.load(lock)?;
    let held_alone = exclusive & 1 != 0;
    let wakes = owners == 1 && exclusive != 0;
    if owners == 0 || held_alone || wakes {
        return Err(Stop::Guest);
    }
    let owners = owners - 1;
    memory.store(lock, SrwState { exclusive, owners })?;
    Ok(0)
}
