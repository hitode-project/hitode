//! Memory and string functions of the C runtime.
use std::cmp::Ordering;

use super::*;
use Class::Integer;

/// The longest range one call covers. Anything longer runs as guest code,
/// where it can be preempted.
pub(super) const LONGEST: u64 = 16 << 20;
const PAGE: usize = 0x1000;
/// Bytes a search reads at once. Strings are mostly shorter.
const PIECE: usize = 0x100;

#[derive(Clone, Copy, Debug)]
pub(super) enum Bulk {
    Copy,
    Fill,
}

pub(super) const MEMMOVE: DirectBody64 = DirectBody64 {
    bulk: Some(Bulk::Copy),
    ..function(memmove, Some(Integer), &[Integer; 3])
};
pub(super) const MEMSET: DirectBody64 = DirectBody64 {
    bulk: Some(Bulk::Fill),
    ..function(memset, Some(Integer), &[Integer; 3])
};
pub(super) const MEMCMP: DirectBody64 = function(memcmp, Some(Integer), &[Integer; 3]);
pub(super) const MEMCHR: DirectBody64 = function(memchr, Some(Integer), &[Integer; 3]);
pub(super) const STRCMP: DirectBody64 = function(strcmp, Some(Integer), &[Integer; 2]);
pub(super) const STRNCMP: DirectBody64 = function(strncmp, Some(Integer), &[Integer; 3]);
pub(super) const WCSCMP: DirectBody64 = function(wcscmp, Some(Integer), &[Integer; 2]);
pub(super) const STRLEN: DirectBody64 = function(strlen, Some(Integer), &[Integer]);
pub(super) const STRCHR: DirectBody64 = function(strchr, Some(Integer), &[Integer; 2]);
pub(super) const WCSLEN: DirectBody64 = function(wcslen, Some(Integer), &[Integer]);

/// A length to fill or copy at once.
fn whole(length: u64) -> Result<usize, Stop> {
    if length > LONGEST {
        return Err(Stop::Slow);
    }
    Ok(length as usize)
}

/// Bytes from `at` to the end of its page.
fn page_rest(at: u64) -> usize {
    PAGE - at as usize % PAGE
}

impl Bulk {
    pub(super) fn step(self, call: Invocation<'_>, host: Host<'_>) -> Result<(), Stop> {
        let length = call.gpr(Gpr::R8);
        let target = call.gpr(Gpr::Rcx);
        let source = call.gpr(Gpr::Rdx);
        call.return_target().map_err(|_| Stop::Slow)?;
        let mut memory = Memory64 {
            return_slot: call.gpr(Gpr::Rsp),
            space: call.space,
            host,
        };
        memory.check(target, length as usize, Access::Write)?;
        let remaining = length - LONGEST;
        let mut args = [target + remaining, source, LONGEST, 0, 0, 0, 0];
        match self {
            Self::Copy => {
                // Copying the suffix first must not destroy unread bytes.
                if source.wrapping_sub(target) < length {
                    return Err(Stop::Slow);
                }
                memory.check(source, length as usize, Access::Read)?;
                args[1] += remaining;
                memmove(&mut memory, args)?;
            }
            Self::Fill => {
                memset(&mut memory, args)?;
            }
        }
        call.state.regs[Gpr::R8 as usize] = remaining;
        Ok(())
    }
}

fn memmove(memory: &mut Memory64<'_>, [target, source, length, ..]: [u64; 7]) -> Result<u64, Stop> {
    let length = whole(length)?;
    // Both ranges are in reach before the first write, so no piece can stop.
    memory.check(source, length, Access::Read)?;
    memory.check(target, length, Access::Write)?;
    #[cfg(unix)]
    if length >= PAGE && memory.space.try_copy_direct(target, source, length) {
        return Ok(target);
    }
    let mut buffer = [0; PAGE];
    let mut copy = |offset: usize, count: usize| {
        let piece = &mut buffer[..count];
        memory.read(source + offset as u64, piece)?;
        memory.write(target + offset as u64, piece)
    };
    // A target inside the source would overwrite bytes not yet read.
    if target.wrapping_sub(source) < length as u64 {
        let mut end = length;
        while end != 0 {
            let count = end.min(PAGE);
            end -= count;
            copy(end, count)?;
        }
    } else {
        for start in (0..length).step_by(PAGE) {
            copy(start, (length - start).min(PAGE))?;
        }
    }
    Ok(target)
}

fn memset(memory: &mut Memory64<'_>, [target, value, length, ..]: [u64; 7]) -> Result<u64, Stop> {
    let length = whole(length)?;
    memory.check(target, length, Access::Write)?;
    #[cfg(unix)]
    if length >= PAGE && memory.space.try_fill_direct(target, value as u8, length) {
        return Ok(target);
    }
    let filled = [value as u8; PAGE];
    for start in (0..length).step_by(PAGE) {
        let count = (length - start).min(PAGE);
        memory.write(target + start as u64, &filled[..count])?;
    }
    Ok(target)
}

/// Compare up to `length` units of two ranges, a piece at a time, until `decide`
/// finds the order of one. The result is -1, 0 or 1, and nothing on a page past
/// the deciding unit is read.
fn compare<T: bytemuck::Pod>(
    memory: &Memory64<'_>,
    ranges: [u64; 2],
    length: u64,
    decide: impl Fn(&[T], &[T]) -> Option<Ordering>,
) -> Result<u64, Stop> {
    let size = size_of::<T>();
    let mut buffers = [[T::zeroed(); PIECE]; 2];
    let mut done = 0;
    while done < length {
        let offset = done * size as u64;
        if offset >= LONGEST {
            return Err(Stop::Slow);
        }
        let at = ranges.map(|start| start.checked_add(offset));
        let [Some(left), Some(right)] = at else {
            return Err(Stop::Slow);
        };
        // A misaligned unit may lie across two pages.
        let units = page_rest(left).min(page_rest(right)) / size;
        let count = (length - done).min(units.clamp(1, PIECE) as u64) as usize;
        let [a, b] = &mut buffers;
        let (a, b) = (&mut a[..count], &mut b[..count]);
        memory.read(left, bytemuck::cast_slice_mut(a))?;
        memory.read(right, bytemuck::cast_slice_mut(b))?;
        if let Some(order) = decide(a, b) {
            return Ok(u64::from(order as i32 as u32));
        }
        done += count as u64;
    }
    Ok(0)
}

fn memcmp(memory: &mut Memory64<'_>, [left, right, length, ..]: [u64; 7]) -> Result<u64, Stop> {
    compare(memory, [left, right], length, |a: &[u8], b| {
        Some(a.cmp(b)).filter(|order| order.is_ne())
    })
}

/// [`compare`] for strings, which also ends at a terminator both have.
fn compare_strings<T: bytemuck::Pod + Ord>(
    memory: &Memory64<'_>,
    strings: [u64; 2],
    length: u64,
) -> Result<u64, Stop> {
    compare(memory, strings, length, |a: &[T], b| {
        let mut pairs = a.iter().zip(b);
        let (a, b) = pairs.find(|&(a, b)| a != b || *a == T::zeroed())?;
        Some(a.cmp(b))
    })
}

fn strcmp(memory: &mut Memory64<'_>, [left, right, ..]: [u64; 7]) -> Result<u64, Stop> {
    compare_strings::<u8>(memory, [left, right], u64::MAX)
}

fn strncmp(memory: &mut Memory64<'_>, [left, right, length, ..]: [u64; 7]) -> Result<u64, Stop> {
    compare_strings::<u8>(memory, [left, right], length)
}

fn wcscmp(memory: &mut Memory64<'_>, [left, right, ..]: [u64; 7]) -> Result<u64, Stop> {
    compare_strings::<u16>(memory, [left, right], u64::MAX)
}

/// Byte offset of the first `N`-byte unit that `matches`, reading no page past
/// the one that holds it. `None` once `length` bytes hold no match.
fn find<const N: usize>(
    memory: &Memory64<'_>,
    start: u64,
    length: u64,
    matches: impl Fn([u8; N]) -> bool,
) -> Result<Option<u64>, Stop> {
    let mut buffer = [0; PIECE];
    let mut done = 0;
    while done < length {
        if done >= LONGEST {
            return Err(Stop::Slow);
        }
        let at = start.checked_add(done).ok_or(Stop::Slow)?;
        // A misaligned unit may lie across two pages.
        let units = (page_rest(at) / N).clamp(1, PIECE / N);
        let count = (length - done).min((units * N) as u64) as usize;
        let piece = &mut buffer[..count];
        memory.read(at, piece)?;
        let (units, _) = piece.as_chunks::<N>();
        if let Some(index) = units.iter().position(|&unit| matches(unit)) {
            return Ok(Some(done + (index * N) as u64));
        }
        done += count as u64;
    }
    Ok(None)
}

/// [`find`] in a string, which ends at its terminator.
fn find_in_string<const N: usize>(
    memory: &Memory64<'_>,
    start: u64,
    matches: impl Fn([u8; N]) -> bool,
) -> Result<u64, Stop> {
    find(memory, start, u64::MAX, matches)?.ok_or(Stop::Slow)
}

fn memchr(memory: &mut Memory64<'_>, [start, byte, length, ..]: [u64; 7]) -> Result<u64, Stop> {
    let found = find(memory, start, length, |[unit]| unit == byte as u8)?;
    Ok(found.map_or(0, |offset| start + offset))
}

fn strlen(memory: &mut Memory64<'_>, [string, ..]: [u64; 7]) -> Result<u64, Stop> {
    find_in_string(memory, string, |[unit]| unit == 0)
}

fn wcslen(memory: &mut Memory64<'_>, [string, ..]: [u64; 7]) -> Result<u64, Stop> {
    Ok(find_in_string(memory, string, |unit| unit == [0; 2])? / 2)
}

/// The terminator is part of the string, so searching for zero finds it.
fn strchr(memory: &mut Memory64<'_>, [string, byte, ..]: [u64; 7]) -> Result<u64, Stop> {
    let byte = byte as u8;
    let at = string + find_in_string(memory, string, |[unit]| unit == byte || unit == 0)?;
    let found: u8 = memory.load(at)?;
    Ok(if found == byte { at } else { 0 })
}
