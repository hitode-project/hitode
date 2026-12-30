//! Win64 private reservations. A large sparse reservation costs one interval
//! plus its committed runs. Host backing and page protection belong to the VM.

use crate::status::{CONFLICTING_ADDRESSES, INVALID_PARAMETER, NO_MEMORY, NOT_MAPPED_VIEW, Status};
use std::collections::BTreeMap;
use std::ops::Range;

const PAGE: u64 = 0x1000;
const GRANULE: u64 = 0x10000;
const USER_END: u64 = 0x7fff_ffff_0000;
const WORKING_SET_LIMIT_RANGE: Status = 0x4000_0002;
const INVALID_PARAMETER_3: Status = 0xc000_00f1;

#[derive(Clone, Copy, Default)]
pub struct Reserve {
    /// Zero lets the allocator select the base.
    pub base: u64,
    pub size: u64,
    pub zero_bits: u64,
    pub top_down: bool,
    /// Zero selects the NT reserve granularity. Larger powers of two
    /// constrain the start, independently of the reservation size.
    pub alignment: u64,
}

struct Reservation {
    end: u64,
    committed: Vec<Range<u64>>,
}

#[derive(Default)]
pub struct Memory {
    reservations: BTreeMap<u64, Reservation>,
}

// Wine's get_zero_bits_limit uses a 32-bit width for counts and the highest
// set bit for masks. Convert its inclusive ceiling to a half-open bound.
fn limit(zero_bits: u64) -> Result<u64, Status> {
    match zero_bits {
        0 => Ok(USER_END),
        1..=21 => Ok(1 << (32 - zero_bits)),
        22..=31 | 33..=0xfffe => Err(INVALID_PARAMETER_3),
        mask => Ok((u64::MAX >> mask.leading_zeros()).min(USER_END - 1) + 1),
    }
}

fn page_end(base: u64, size: u64) -> Result<u64, Status> {
    if size == 0 {
        return Err(INVALID_PARAMETER);
    }
    // Wine checks the length alone against working_set_limit before
    // checking the rounded fixed address against address_space_limit.
    if size > USER_END {
        return Err(WORKING_SET_LIMIT_RANGE);
    }
    base.checked_add(size)
        .and_then(|end| end.checked_next_multiple_of(PAGE))
        .ok_or(INVALID_PARAMETER)
}

impl Memory {
    /// Reserve a half-open interval, rounding the requested start down to
    /// 64 KiB and the end up to a page, as NtAllocateVirtualMemory does.
    pub fn reserve(&mut self, request: Reserve) -> Result<Range<u64>, Status> {
        let Reserve {
            base,
            size,
            zero_bits,
            top_down,
            alignment,
        } = request;
        let align = if alignment == 0 { GRANULE } else { alignment };
        if align < GRANULE || !align.is_power_of_two() {
            return Err(INVALID_PARAMETER);
        }
        let upper = limit(zero_bits)?;
        let end = page_end(base, size)?;
        let range = if base == 0 {
            let start = self
                .free_base(end, upper, align, top_down)
                .ok_or(NO_MEMORY)?;
            start..start + end
        } else {
            // Wine uses ZeroBits only for an automatically selected base.
            let start = base & !(GRANULE - 1);
            if start < GRANULE || end > USER_END || !start.is_multiple_of(align) {
                return Err(INVALID_PARAMETER);
            }
            if self
                .reservations
                .range(..end)
                .next_back()
                .is_some_and(|(_, old)| old.end > start)
            {
                return Err(CONFLICTING_ADDRESSES);
            }
            start..end
        };
        self.reservations.insert(
            range.start,
            Reservation {
                end: range.end,
                committed: Vec::new(),
            },
        );
        Ok(range)
    }

    fn free_base(&self, size: u64, upper: u64, align: u64, top_down: bool) -> Option<u64> {
        let used = self.reservations.range(..upper);
        if top_down {
            let mut end = upper;
            for (&start, reservation) in used.rev() {
                let candidate = end.checked_sub(size)? & !(align - 1);
                if candidate >= reservation.end {
                    return Some(candidate);
                }
                end = start;
            }
            let candidate = end.checked_sub(size)? & !(align - 1);
            (candidate >= GRANULE).then_some(candidate)
        } else {
            let mut candidate = align;
            for (&start, reservation) in used {
                if candidate.checked_add(size)? <= start {
                    return Some(candidate);
                }
                candidate = reservation.end.checked_next_multiple_of(align)?;
            }
            (candidate.checked_add(size)? <= upper).then_some(candidate)
        }
    }

    /// Commit every touched page in a single reservation. Recommitting a
    /// page preserves it and neighboring committed runs coalesce.
    pub fn commit(&mut self, base: u64, size: u64) -> Result<Range<u64>, Status> {
        let pages = (base & !(PAGE - 1))..page_end(base, size)?;
        let (_, reservation) = self
            .reservations
            .range_mut(..=pages.start)
            .next_back()
            .filter(|(_, r)| pages.end <= r.end)
            .ok_or(NOT_MAPPED_VIEW)?;
        let runs = &mut reservation.committed;
        let first = runs.partition_point(|run| run.end < pages.start);
        let last = runs.partition_point(|run| run.start <= pages.end);
        let mut merged = pages.clone();
        if first < last {
            merged.start = merged.start.min(runs[first].start);
            merged.end = merged.end.max(runs[last - 1].end);
        }
        runs.splice(first..last, [merged]);
        Ok(pages)
    }

    pub fn committed(&self, reservation_base: u64) -> Option<&[Range<u64>]> {
        self.reservations
            .get(&reservation_base)
            .map(|r| r.committed.as_slice())
    }

    pub fn release(&mut self, reservation_base: u64) -> Result<(), Status> {
        self.reservations
            .remove(&reservation_base)
            .map(|_| ())
            .ok_or(crate::status::MEMORY_NOT_ALLOCATED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CAGE: u64 = 1 << 32;

    // spec: NT-SYS-2
    #[test]
    fn cage_is_one_sparse_reservation_with_page_aligned_commit_runs() {
        let mut memory = Memory::default();
        let request = Reserve {
            size: CAGE,
            alignment: CAGE,
            ..Reserve::default()
        };
        let cage = memory.reserve(request).unwrap();
        assert_eq!(cage, CAGE..2 * CAGE);
        assert_eq!(memory.reservations.len(), 1);
        assert!(memory.committed(cage.start).unwrap().is_empty());
        let p = cage.start;
        assert_eq!(memory.commit(p + 3, PAGE).unwrap(), p..p + 2 * PAGE);
        memory.commit(p + 3 * PAGE, 1).unwrap();
        memory.commit(p + 2 * PAGE, 1).unwrap();
        memory.commit(p + PAGE, PAGE).unwrap();
        memory.commit(cage.end - 1, 1).unwrap();
        assert_eq!(
            memory.committed(p).unwrap(),
            [p..p + 4 * PAGE, cage.end - PAGE..cage.end]
        );
        assert_eq!(memory.commit(cage.end - 1, 2), Err(NOT_MAPPED_VIEW));
        let high = memory
            .reserve(Reserve {
                top_down: true,
                ..request
            })
            .unwrap();
        assert_eq!(high.start % CAGE, 0);
        assert!(high.end <= USER_END && high.end > USER_END - CAGE);
        memory.release(p).unwrap();
        assert_eq!(memory.reserve(request).unwrap(), cage);
        assert!(memory.committed(p).unwrap().is_empty());
    }

    // spec: NT-SYS-2
    #[test]
    fn fixed_extents_cover_unaligned_ends_and_conflict_on_either_side() {
        let mut memory = Memory::default();
        let base = CAGE + GRANULE;
        let fixed = |base, size| Reserve {
            base,
            size,
            ..Reserve::default()
        };
        assert_eq!(
            memory.reserve(fixed(base + 0xffff, 2)),
            Ok(base..base + 0x11000)
        );
        assert_eq!(
            memory.reserve(fixed(base - 1, 2)),
            Err(CONFLICTING_ADDRESSES)
        );
        assert_eq!(
            memory.reserve(fixed(base + GRANULE, 1)),
            Err(CONFLICTING_ADDRESSES)
        );
        assert_eq!(
            memory.reserve(fixed(base - GRANULE, GRANULE)),
            Ok(base - GRANULE..base)
        );
        assert_eq!(memory.commit(base - 1, 2), Err(NOT_MAPPED_VIEW));
        assert_eq!(memory.reserve(fixed(0, 0)), Err(INVALID_PARAMETER));
    }

    // spec: NT-SYS-2
    #[test]
    fn invalid_fixed_addresses_are_distinct_from_overlap_and_exhaustion() {
        let mut memory = Memory::default();
        let fixed = |base, size| Reserve {
            base,
            size,
            ..Reserve::default()
        };
        for (base, size) in [
            (GRANULE - 1, 1),
            (USER_END, 1),
            (USER_END - 1, 2),
            (u64::MAX - PAGE, 2),
            (u64::MAX, 2),
        ] {
            assert_eq!(memory.reserve(fixed(base, size)), Err(INVALID_PARAMETER));
        }
        assert_eq!(
            memory.reserve(fixed(GRANULE, USER_END + 1)),
            Err(WORKING_SET_LIMIT_RANGE)
        );
        let full = fixed(GRANULE, USER_END - GRANULE);
        assert_eq!(memory.reserve(full), Ok(GRANULE..USER_END));
        assert_eq!(memory.reserve(full), Err(CONFLICTING_ADDRESSES));
        assert_eq!(memory.reserve(fixed(0, PAGE)), Err(NO_MEMORY));
    }

    // spec: NT-SYS-2
    #[test]
    fn zero_bits_constrains_the_entire_selected_interval_in_both_directions() {
        let mut memory = Memory::default();
        let request = Reserve {
            size: GRANULE,
            zero_bits: 1,
            top_down: true,
            ..Reserve::default()
        };
        let high = memory.reserve(request).unwrap();
        assert_eq!(high.end, 1 << 31);
        assert_eq!(memory.reserve(request).unwrap().end, high.start);
        let mask = Reserve {
            zero_bits: 0x1_0000_0000,
            ..request
        };
        assert_eq!(memory.reserve(mask).unwrap().end, 2 * CAGE);
        assert_eq!(
            memory.reserve(Reserve {
                zero_bits: 22,
                ..request
            }),
            Err(INVALID_PARAMETER_3)
        );
        let low = Reserve {
            zero_bits: 0x1ffff,
            top_down: false,
            ..request
        };
        assert_eq!(memory.reserve(low), Ok(GRANULE..2 * GRANULE));
        assert_eq!(memory.reserve(low), Err(NO_MEMORY));
        assert_eq!(
            memory.reserve(Reserve {
                top_down: true,
                ..low
            }),
            Err(NO_MEMORY)
        );
        assert_eq!(
            memory
                .reserve(Reserve {
                    zero_bits: 0,
                    ..low
                })
                .unwrap()
                .start,
            2 * GRANULE
        );
    }
}
