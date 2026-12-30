//! Critical sections and slim locks as the guest's `ntdll` keeps them, for a
//! thread nobody is contending with. A lock that would wait, wake a waiter or
//! is in a state these functions do not leave behind is the guest code's.
use super::*;
use Class::Integer;

/// Offset of the thread id in a 64-bit TEB's `ClientId`.
const TEB_THREAD: u64 = 0x48;
/// Offset of [`Hold`] in the 40-byte `RTL_CRITICAL_SECTION`, after `DebugInfo`.
const HOLD: u64 = 8;
/// Offset of its last field, `SpinCount`.
const SPIN_COUNT: u64 = 0x20;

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
pub(super) const RELEASE_EXCLUSIVE: DirectBody64 = function(release_exclusive, None, &[Integer]);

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

/// `SRWLOCK` keeps its state in the low half of its pointer. Bit 0 says it is
/// held exclusively, the rest of the low word counts threads waiting for that,
/// and the high word counts holders.
const SRW_FREE: u64 = 0;
const SRW_EXCLUSIVE: u64 = 0x1_0001;

fn exchange(memory: &mut Memory64<'_>, lock: u64, from: u64, to: u64) -> Result<u64, Stop> {
    if memory.load::<u64>(lock)? != from {
        return Err(Stop::Guest);
    }
    memory.store(lock, to)?;
    Ok(0)
}

fn acquire_exclusive(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    exchange(memory, lock, SRW_FREE, SRW_EXCLUSIVE)
}

/// Threads waiting to share the lock leave no mark in it, so releasing it
/// always wakes them. Only the machine can say there are none.
fn release_exclusive(memory: &mut Memory64<'_>, [lock, ..]: [u64; 7]) -> Result<u64, Stop> {
    if !memory.host.no_waiters {
        return Err(Stop::Guest);
    }
    exchange(memory, lock, SRW_EXCLUSIVE, SRW_FREE)
}
