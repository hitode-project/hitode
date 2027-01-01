//! Win64 private reservations. A large sparse reservation costs one interval
//! plus its committed runs. Host backing and page protection belong to the VM.

use crate::status::{CONFLICTING_ADDRESSES, INVALID_PARAMETER, NO_MEMORY, NOT_MAPPED_VIEW, Status};
use std::collections::BTreeMap;
use std::ops::Range;

use super::{
    Kind, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_GUARD, PAGE_NOACCESS,
    PAGE_READWRITE,
};
pub use super::{MEM_DECOMMIT, MEM_RELEASE, MEM_TOP_DOWN};
use crate::{process::amd64::Process64, status};
use adv_cpu::GuestVa;
use adv_machine::amd64::{GRANULE, MemoryError, PAGE, Permissions, Placement, USER_END, Vm64};
pub(super) const WORKING_SET_LIMIT_RANGE: Status = 0x4000_0002;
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
pub(crate) fn limit(zero_bits: u64) -> Result<u64, Status> {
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

/// Native MEMORY_BASIC_INFORMATION, including the allocation protection
/// that survives subsequent per-page protection changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BasicInformation64 {
    pub base: GuestVa,
    pub allocation_base: GuestVa,
    pub allocation_protection: u32,
    pub size: u64,
    pub state: u32,
    pub protection: u32,
    pub kind: u32,
}

impl BasicInformation64 {
    pub fn encode(self) -> [u8; 48] {
        let mut bytes = [0; 48];
        bytes[..8].copy_from_slice(&self.base.0.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.allocation_base.0.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.allocation_protection.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.size.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.state.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.protection.to_le_bytes());
        bytes[40..44].copy_from_slice(&self.kind.to_le_bytes());
        bytes
    }
}

pub(crate) fn permissions(protection: u32) -> Result<Permissions, Status> {
    if protection & PAGE_GUARD != 0
        && protection & (PAGE_NOACCESS | super::PAGE_NOCACHE | super::PAGE_WRITECOMBINE) != 0
    {
        return Err(status::INVALID_PAGE_PROTECTION);
    }
    super::Memory::default()
        .prot(protection & !PAGE_GUARD)
        .map(Into::into)
}

fn protection_at(vm: &Vm64, at: GuestVa) -> Option<u32> {
    let guard = vm.guard_permissions(at);
    let perm = guard.or_else(|| vm.memory.page_permissions(at.0))?;
    let protection = match (perm.execute, perm.write, perm.read) {
        (true, true, _) => PAGE_EXECUTE_READWRITE,
        (true, _, true) => super::PAGE_EXECUTE_READ,
        (true, _, _) => super::PAGE_EXECUTE,
        (false, true, _) => PAGE_READWRITE,
        (false, _, true) => super::PAGE_READONLY,
        _ => PAGE_NOACCESS,
    };
    Some(if guard.is_some() {
        protection | PAGE_GUARD
    } else {
        protection
    })
}

fn set_guard(vm: &mut Vm64, range: &Range<u64>, protection: u32) -> Result<(), MemoryError> {
    if protection & PAGE_GUARD != 0 {
        for page in range.clone().step_by(PAGE as usize) {
            vm.guard(GuestVa(page))?;
        }
    }
    Ok(())
}

impl Process64 {
    /// NtAllocateVirtualMemory for a resolved target process. VM placement
    /// includes the target's images, stacks, thread data and other mappings.
    pub fn nt_allocate_virtual_memory(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        size: u64,
        zero_bits: u64,
        kind: u32,
        protection: u32,
    ) -> Result<Range<u64>, Status> {
        self.allocate_in(
            vm,
            base,
            size,
            kind,
            protection,
            (GRANULE..limit(zero_bits)?, GRANULE),
        )
    }

    pub(crate) fn allocate_in(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        size: u64,
        kind: u32,
        protection: u32,
        (limits, alignment): (Range<u64>, u64),
    ) -> Result<Range<u64>, Status> {
        self.check_space(vm)?;
        if kind & !(MEM_RESERVE | MEM_COMMIT | MEM_TOP_DOWN) != 0
            || kind & (MEM_RESERVE | MEM_COMMIT) == 0
        {
            return Err(INVALID_PARAMETER);
        }
        let protection =
            super::without_targets(protection, super::PAGE_TARGETS, INVALID_PARAMETER)?;
        if protection & (super::PAGE_WRITECOPY | super::PAGE_EXECUTE_WRITECOPY) != 0 {
            return Err(status::INVALID_PAGE_PROTECTION);
        }
        let perm = permissions(protection)?;
        let end = page_end(base, size)?;
        let reserve = base == 0 || kind & MEM_RESERVE != 0;
        let range = if reserve {
            let start = base & !(GRANULE - 1);
            let placement = if base != 0 {
                Placement::Fixed(GuestVa(start))
            } else if kind & MEM_TOP_DOWN != 0 {
                Placement::ApertureTopDown
            } else {
                Placement::BottomUp
            };
            let size = end - start;
            let range = if base == 0 { limits } else { GRANULE..USER_END };
            let at =
                vm.reserve_in(placement, size, range, alignment)
                    .map_err(|error| match error {
                        MemoryError::AlreadyMapped(_) => CONFLICTING_ADDRESSES,
                        MemoryError::InvalidPageRange => INVALID_PARAMETER,
                        _ => NO_MEMORY,
                    })?;
            at.0..at.0 + size
        } else {
            let start = GuestVa(base & !(PAGE - 1));
            let (allocation, limit) = vm.region(start);
            if end > limit.0 || !allocation.is_some_and(|at| self.private.contains_key(&at)) {
                return Err(CONFLICTING_ADDRESSES);
            }
            start.0..end
        };
        let at = GuestVa(range.start);
        if kind & MEM_COMMIT != 0
            && vm
                .commit(at, range.end - range.start, perm)
                .and_then(|()| set_guard(vm, &range, protection))
                .is_err()
        {
            if reserve {
                vm.unmap(at).map_err(|_| NO_MEMORY)?;
            }
            return Err(NO_MEMORY);
        }
        if reserve {
            self.private.insert(at, protection);
        }
        Ok(range)
    }

    pub fn nt_protect_virtual_memory(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        size: u64,
        protection: u32,
    ) -> Result<(Range<u64>, u32), Status> {
        self.protect_with_outputs(vm, base, size, protection, &[])
    }

    pub(crate) fn protect_with_outputs(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        size: u64,
        protection: u32,
        outputs: &[(u64, u64)],
    ) -> Result<(Range<u64>, u32), Status> {
        self.check_space(vm)?;
        let protection = super::without_targets(
            protection,
            super::PAGE_TARGETS | super::PAGE_ENCLAVE_UNVALIDATED,
            status::INVALID_PARAMETER_4,
        )?;
        let range = (base & !(PAGE - 1))..page_end(base, size).map_err(|_| INVALID_PARAMETER)?;
        let start = GuestVa(range.start);
        let (allocation, end) = vm.region(start);
        let allocation = allocation
            .filter(|_| range.end <= end.0)
            .ok_or(INVALID_PARAMETER)?;
        if vm.run_end(start).0 < range.end {
            return Err(status::NOT_COMMITTED);
        }
        let old = self
            .native_protection(vm, allocation, start)
            .ok_or(status::NOT_COMMITTED)?;
        if let Some(view) = self.views.get(&allocation) {
            view.validate(protection)?;
        }
        let perm = permissions(protection)?;
        if allocation.0 == u64::from(crate::kuser::ADDRESS) && protection != super::PAGE_READONLY {
            return Err(status::INVALID_PAGE_PROTECTION);
        }
        if self.images.view(allocation).is_none()
            && !self.views.contains_key(&allocation)
            && protection & (super::PAGE_WRITECOPY | super::PAGE_EXECUTE_WRITECOPY) != 0
        {
            return Err(status::INVALID_PAGE_PROTECTION);
        }
        // The syscall already checked current write access. Its outputs
        // must remain writable after the whole rounded view changes.
        let guard = protection & PAGE_GUARD != 0;
        if (guard || !perm.write)
            && outputs
                .iter()
                .any(|&(at, len)| at < range.end && at.saturating_add(len) > range.start)
        {
            return Err(status::ACCESS_VIOLATION);
        }
        let live = self
            .views
            .get(&allocation)
            .is_some_and(|view| view.live.is_some());
        let copy = protection & (super::PAGE_WRITECOPY | super::PAGE_EXECUTE_WRITECOPY) != 0;
        let size = range.end - range.start;
        let source = |vm: &mut Vm64| {
            vm.memory
                .set_copy_on_write(range.start, size, copy)
                .map_err(|_| status::NOT_COMMITTED)
        };
        // A page that stops copying may have read-only storage, which it
        // reaches only once it permits no more writes.
        let last = !copy && !perm.write;
        if live && !last {
            source(vm)?;
        }
        vm.protect_guarded(start, size, perm, guard)
            .map_err(|_| status::NOT_COMMITTED)?;
        if live && last {
            source(vm)?;
        }
        if let Some(view) = self.views.get_mut(&allocation) {
            view.set(range.clone(), protection);
        }
        Ok((range, old))
    }

    fn native_protection(&self, vm: &Vm64, allocation: GuestVa, page: GuestVa) -> Option<u32> {
        let actual = protection_at(vm, page)?;
        let Some(view) = self.views.get(&allocation) else {
            return Some(actual);
        };
        let exact = view
            .pages
            .get(&page.0)
            .copied()
            .or_else(|| self.images.view(allocation)?.protection(page))
            .unwrap_or(view.protection);
        Some((exact & !PAGE_GUARD) | (actual & PAGE_GUARD))
    }

    pub fn nt_query_virtual_memory(
        &self,
        vm: &Vm64,
        address: u64,
    ) -> Result<BasicInformation64, Status> {
        self.check_space(vm)?;
        if address >= USER_END {
            return Err(INVALID_PARAMETER);
        }
        let base = GuestVa(address & !(PAGE - 1));
        let (allocation, end) = vm.region(base);
        let Some(allocation_base) = allocation else {
            return Ok(BasicInformation64 {
                base,
                allocation_base: GuestVa(0),
                allocation_protection: 0,
                size: end.0 - base.0,
                state: super::MEM_FREE,
                protection: PAGE_NOACCESS,
                kind: 0,
            });
        };
        let image = self.images.view(allocation_base).is_some();
        let allocation_protection = if image {
            super::PAGE_EXECUTE_WRITECOPY
        } else if let Some(view) = self.views.get(&allocation_base) {
            view.protection
        } else if allocation_base.0 == u64::from(crate::kuser::ADDRESS) {
            super::PAGE_READONLY
        } else {
            self.private
                .get(&allocation_base)
                .copied()
                .unwrap_or(PAGE_READWRITE)
        };
        let mut end = vm.run_end(base).0;
        let protection = self.native_protection(vm, allocation_base, base);
        if protection.is_some() {
            let mut cursor = base.0 + PAGE;
            while cursor < end
                && self.native_protection(vm, allocation_base, GuestVa(cursor)) == protection
            {
                cursor += PAGE;
            }
            end = cursor;
        }
        Ok(BasicInformation64 {
            base,
            allocation_base,
            allocation_protection,
            size: end - base.0,
            state: if protection.is_some() {
                MEM_COMMIT
            } else {
                MEM_RESERVE
            },
            protection: protection.unwrap_or(0),
            kind: if image {
                Kind::Image
            } else if self.views.contains_key(&allocation_base) {
                Kind::Mapped
            } else {
                Kind::Private
            } as u32,
        })
    }

    /// The returned extent is the pair written back by NtFreeVirtualMemory.
    /// A zero-sized decommit covers the full view but returns size zero.
    pub fn nt_free_virtual_memory(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        size: u64,
        kind: u32,
    ) -> Result<Range<u64>, Status> {
        self.check_space(vm)?;
        let start = GuestVa(base & !(PAGE - 1));
        if start.0 == 0 {
            return Err(INVALID_PARAMETER);
        }
        let (allocation, end) = vm.region(start);
        let allocation = allocation.ok_or(status::MEMORY_NOT_ALLOCATED)?;
        let protection = *self.private.get(&allocation).ok_or(INVALID_PARAMETER)?;
        if size == 0 && start != allocation {
            return Err(status::FREE_VM_NOT_AT_BASE);
        }
        const COALESCE: u32 = 1;
        let until = if size == 0 {
            end.0
        } else {
            base.checked_add(size)
                .and_then(|n| n.checked_next_multiple_of(PAGE))
                .filter(|&n| n <= end.0 || kind & COALESCE != 0)
                .ok_or(status::UNABLE_TO_FREE_VM)?
        };
        match kind {
            MEM_DECOMMIT => {
                vm.decommit(start, until - start.0).map_err(|_| NO_MEMORY)?;
                if size == 0 {
                    return Ok(start.0..start.0);
                }
            }
            MEM_RELEASE => {
                // Wine can shrink either end or split a private view in two.
                // Only a newly created view base requires host alignment.
                if until < end.0
                    && !until.is_multiple_of(
                        adv_cpu::virtual_memory::host_page_size().map_err(|_| NO_MEMORY)? as u64,
                    )
                {
                    return Err(CONFLICTING_ADDRESSES);
                }
                vm.release(start, until - start.0).map_err(|_| NO_MEMORY)?;
                if start == allocation {
                    self.private.remove(&allocation);
                }
                if until < end.0 {
                    self.private.insert(GuestVa(until), protection);
                }
            }
            COALESCE => return Err(status::INVALID_PARAMETER_4),
            flags
                if flags == MEM_RELEASE | COALESCE
                    || flags == MEM_RELEASE | super::MEM_PRESERVE_PLACEHOLDER =>
            {
                return Err(if size == 0 {
                    INVALID_PARAMETER_3
                } else {
                    CONFLICTING_ADDRESSES
                });
            }
            _ => return Err(INVALID_PARAMETER),
        }
        Ok(start.0..until)
    }

    pub fn release_private(&mut self, vm: &mut Vm64, base: GuestVa) -> Result<(), Status> {
        self.nt_free_virtual_memory(vm, base.0, 0, MEM_RELEASE)
            .map(|_| ())
    }

    pub fn nt_unmap_view_of_section(
        &mut self,
        vm: &mut Vm64,
        address: GuestVa,
    ) -> Result<(), Status> {
        self.check_space(vm)?;
        let base = vm.region(address).0.ok_or(NOT_MAPPED_VIEW)?;
        if self.images.view(base).is_some() {
            self.images
                .unmap(vm, address)
                .map_err(|_| NOT_MAPPED_VIEW)?;
        } else if self.views.contains_key(&base) {
            vm.unmap(base).map_err(|_| NOT_MAPPED_VIEW)?;
        } else {
            return Err(NOT_MAPPED_VIEW);
        }
        self.views.remove(&base);
        self.unix_tables.remove(&base);
        Ok(())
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

    // spec: A64-AMD64-2, NT-SYS-2
    #[cfg(unix)]
    #[test]
    fn mem_top_down_prefers_active_aperture_then_falls_back_above() {
        use adv_machine::amd64::Machine64;
        use adv_pe::{Pe64Image, scn};

        let mut exe = vec![0u8; 0x600];
        exe[0..2].copy_from_slice(b"MZ");
        exe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        exe[0x80..0x84].copy_from_slice(b"PE\0\0");
        exe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        exe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        exe[0x94..0x96].copy_from_slice(&0xf0u16.to_le_bytes());
        exe[0x96..0x98].copy_from_slice(&0x0022u16.to_le_bytes());
        exe[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        exe[0x98 + 16..0x98 + 20].copy_from_slice(&0x1000u32.to_le_bytes());
        exe[0x98 + 24..0x98 + 32].copy_from_slice(&GRANULE.to_le_bytes());
        exe[0x98 + 32..0x98 + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        exe[0x98 + 36..0x98 + 40].copy_from_slice(&0x200u32.to_le_bytes());
        exe[0x98 + 56..0x98 + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        exe[0x98 + 60..0x98 + 64].copy_from_slice(&0x200u32.to_le_bytes());
        exe[0x98 + 108..0x98 + 112].copy_from_slice(&16u32.to_le_bytes());
        let sh = 0x188;
        exe[sh..sh + 5].copy_from_slice(b".text");
        exe[sh + 8..sh + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        exe[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        exe[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes());
        exe[sh + 20..sh + 24].copy_from_slice(&0x200u32.to_le_bytes());
        exe[sh + 36..sh + 40].copy_from_slice(&(scn::MEM_READ | scn::MEM_EXECUTE).to_le_bytes());

        let ap_width = 8 * GRANULE;
        let mut m = Machine64::with_aperture(64, GuestVa(0), ap_width as usize).unwrap();
        let mut images = crate::image64::Images64::default();
        let image = Pe64Image::parse(&exe).unwrap();
        images
            .map(&mut m.vm, &image, Placement::Fixed(GuestVa(GRANULE)))
            .unwrap();
        let mut process =
            Process64::new(&mut m.vm, images, GuestVa(GRANULE), 0x1000, false).unwrap();

        let top_down = MEM_RESERVE | MEM_COMMIT | MEM_TOP_DOWN;
        // Normal MEM_TOP_DOWN lands inside the aperture first.
        let inside = process
            .nt_allocate_virtual_memory(&mut m.vm, 0, GRANULE, 0, top_down, PAGE_READWRITE)
            .unwrap();
        assert!(
            inside.end <= ap_width,
            "expected inside aperture ({ap_width:#x}), got {inside:#x?}"
        );

        // Request larger than the aperture falls back cleanly above the aperture.
        let spill = process
            .nt_allocate_virtual_memory(
                &mut m.vm,
                0,
                ap_width + GRANULE,
                0,
                MEM_RESERVE | MEM_TOP_DOWN,
                PAGE_READWRITE,
            )
            .unwrap();
        assert!(
            spill.start >= ap_width && spill.end == USER_END,
            "expected top-down spill above aperture, got {spill:#x?}"
        );

        // Fixed base and PAGE_GUARD invariants remain intact.
        let fixed_at = ap_width + 2 * GRANULE;
        let fixed = process
            .nt_allocate_virtual_memory(
                &mut m.vm,
                fixed_at,
                PAGE,
                0,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE | PAGE_GUARD,
            )
            .unwrap();
        assert_eq!(fixed, fixed_at..fixed_at + PAGE);
        assert!(m.vm.is_guard(GuestVa(fixed_at)));

        // Low-ceiling bounds stay strictly below their limit.
        let low_limit = 4 * GRANULE;
        let low = process
            .allocate_in(
                &mut m.vm,
                0,
                GRANULE,
                top_down,
                PAGE_READWRITE,
                (GRANULE..low_limit, GRANULE),
            )
            .unwrap();
        assert!(
            low.end <= low_limit,
            "expected below {low_limit:#x}, got {low:#x?}"
        );
    }
}
