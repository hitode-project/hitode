//! Guest address-space bookkeeping.
//!
//! Every region the host puts in the guest (images, stacks, heaps, host pages) is recorded
//! here, so image loading can tell whether a preferred base is free. Dynamic allocations
//! are first-fit over 64 KiB granules (the Windows allocation granularity) inside
//! [`DYN_START`, `DYN_END`). The host's own reservations fill it top-down, as Windows
//! places system memory, so the low addresses stay free for the guest's bottom-up
//! `NtAllocateVirtualMemory`, which starts at [`Vm::first_free`]. Mapping is done through the caller's [`Guest`], so this also
//! works from inside trap handlers.

use std::collections::BTreeMap;

use adv_cpu::backend::{Guest, MemFault, Prot};

use crate::layout::{DYN_END, DYN_START, GRANULE, PAGE};

pub struct Vm {
    /// Reserved regions: start -> size.
    used: BTreeMap<u32, u32>,
    first_free: u32,
    /// Every granule in [`top_free`, `DYN_END`) is reserved.
    top_free: u32,
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

pub const fn align_up(v: u32, a: u32) -> u32 {
    (v + a - 1) & !(a - 1)
}

impl Vm {
    pub fn new() -> Self {
        Self {
            used: BTreeMap::new(),
            first_free: DYN_START,
            top_free: DYN_END,
        }
    }

    fn overlaps(&self, addr: u32, size: u32) -> bool {
        let end = u64::from(addr) + u64::from(size);
        // The region starting at or before `addr`, and any starting inside [addr, end).
        let before = self
            .used
            .range(..=addr)
            .next_back()
            .is_some_and(|(&s, &l)| u64::from(s) + u64::from(l) > u64::from(addr));
        before
            || self
                .used
                .range(addr..)
                .next()
                .is_some_and(|(&s, _)| u64::from(s) < end)
    }

    /// First free dynamic granule. Reservations advance it; releases expose holes.
    pub fn first_free(&self) -> u32 {
        self.first_free
    }

    fn advance_free(&mut self) {
        // One pass: a guest that keeps refilling a low hole walks everything
        // packed above it each time.
        let Some((base, _)) = self.containing(self.first_free) else {
            return;
        };
        for (&start, &len) in self.used.range(base..) {
            if start > self.first_free {
                break;
            }
            let end = (u64::from(start) + u64::from(len))
                .next_multiple_of(u64::from(GRANULE))
                .min(u64::from(DYN_END)) as u32;
            self.first_free = self.first_free.max(end);
        }
    }

    /// Lower `top_free` past the reservations that end at it.
    fn advance_top(&mut self) {
        while let Some((&start, &len)) = self.used.range(DYN_START..self.top_free).next_back() {
            let end = u64::from(start) + u64::from(len);
            if end.next_multiple_of(u64::from(GRANULE)) < u64::from(self.top_free) {
                break;
            }
            self.top_free = start & !(GRANULE - 1);
        }
    }

    /// Releasing `[addr, addr + size)` reopens the top run down to its end.
    fn released(&mut self, addr: u32, size: u32) {
        self.first_free = self.first_free.min(addr.max(DYN_START));
        let end = (u64::from(addr) + u64::from(size))
            .next_multiple_of(u64::from(GRANULE))
            .min(u64::from(DYN_END)) as u32;
        self.top_free = self.top_free.max(end);
    }

    /// The lowest free granule-aligned range of `size` bytes, as
    /// `NtAllocateVirtualMemory` places memory without a base.
    fn find_low(&self, size: u32) -> Option<u32> {
        let mut cursor = self.first_free;
        for (&start, &len) in self.used.range(self.first_free..DYN_END) {
            if start >= cursor && start - cursor >= size {
                return Some(cursor);
            }
            // A fixed region may end at 4 GiB or cross DYN_END. There can be
            // no later dynamic allocation; never round that end back to zero.
            let end = start.checked_add(len)?.checked_add(GRANULE - 1)? & !(GRANULE - 1);
            cursor = cursor.max(end);
        }
        (DYN_END.checked_sub(cursor)? >= size).then_some(cursor)
    }

    /// The highest free granule-aligned range of `size` bytes, as the host's
    /// reservations are placed top-down.
    fn find_free(&self, size: u32) -> Option<u32> {
        let mut cursor = self.top_free;
        for (&start, &len) in self.used.range(..self.top_free).rev() {
            let end = (u64::from(start) + u64::from(len))
                .next_multiple_of(u64::from(GRANULE))
                .max(u64::from(DYN_START));
            if end <= u64::from(cursor) && u64::from(cursor) - end >= u64::from(size) {
                return Some(cursor - size);
            }
            cursor = cursor.min(start & !(GRANULE - 1));
            if cursor <= DYN_START {
                return None;
            }
        }
        (cursor.checked_sub(DYN_START)? >= size).then(|| cursor - size)
    }

    /// The highest free granule-aligned range of `size` bytes inside `[DYN_START, DYN_END)`.
    pub fn find_top_free(&self, size: u32) -> Option<u32> {
        let size = size.max(1).checked_add(GRANULE - 1)? & !(GRANULE - 1);
        self.find_free(size)
    }

    /// Reserve `[addr, addr + size)` without mapping. Fails if any part is taken.
    pub fn reserve_at(&mut self, addr: u32, size: u32) -> bool {
        if size == 0 || u64::from(addr) + u64::from(size) > 1 << 32 || self.overlaps(addr, size) {
            return false;
        }
        self.used.insert(addr, size);
        self.advance_free();
        self.advance_top();
        true
    }

    /// Reserve a free granule-aligned region of at least `size` bytes, without mapping.
    pub fn reserve(&mut self, size: u32) -> Option<u32> {
        let size = size.max(1).checked_add(GRANULE - 1)? & !(GRANULE - 1);
        let addr = self.find_free(size)?;
        self.used.insert(addr, size);
        self.advance_free();
        self.advance_top();
        Some(addr)
    }

    /// Release a reservation that was never mapped, without touching CPU pages.
    pub fn release_reservation(&mut self, addr: u32) {
        if let Some(size) = self.used.remove(&addr) {
            self.released(addr, size);
        }
    }

    /// Reserve exactly `size` bytes at a free granule-aligned address. Like a
    /// Windows section view, the rest of the last granule is neither part of the
    /// region nor available to later reservations.
    pub fn reserve_exact(&mut self, size: u32) -> Option<u32> {
        let granules = size.max(1).checked_add(GRANULE - 1)? & !(GRANULE - 1);
        let addr = self.find_free(granules)?;
        self.used.insert(addr, size.max(1));
        self.advance_free();
        self.advance_top();
        Some(addr)
    }

    /// Reserve and map `size` bytes (rounded up to a granule).
    pub fn alloc(&mut self, cpu: &mut dyn Guest, size: u32, prot: Prot) -> Result<u32, MemFault> {
        let addr = self.reserve(size).ok_or(MemFault { addr: 0, len: size })?;
        let size = self.used[&addr];
        if let Err(error) = cpu.map(addr, size, prot) {
            self.release_reservation(addr);
            return Err(error);
        }
        Ok(addr)
    }

    /// Reserve a thread stack and map only `[start + guard, end)` (the guard
    /// stays unmapped). Stacks are guest memory that Windows allocates
    /// bottom-up, so they take the lowest free range.
    pub fn alloc_with_guard(
        &mut self,
        cpu: &mut dyn Guest,
        size: u32,
        guard: u32,
        prot: Prot,
    ) -> Result<u32, MemFault> {
        let requested = size
            .checked_add(guard)
            .ok_or(MemFault { addr: 0, len: size })?;
        let fault = MemFault {
            addr: 0,
            len: requested,
        };
        let granules = requested.max(1).checked_add(GRANULE - 1).ok_or(fault)? & !(GRANULE - 1);
        let addr = self.find_low(granules).ok_or(fault)?;
        self.used.insert(addr, granules);
        self.advance_free();
        self.advance_top();
        let total = self.used[&addr];
        if let Err(error) = cpu.map(addr + guard, total - guard, prot) {
            self.release_reservation(addr);
            return Err(error);
        }
        Ok(addr)
    }

    /// Size of the region starting at `addr`, if it is one.
    pub fn region(&self, addr: u32) -> Option<u32> {
        self.used.get(&addr).copied()
    }

    /// `(start, size)` of the region containing `addr`.
    pub fn containing(&self, addr: u32) -> Option<(u32, u32)> {
        self.used
            .range(..=addr)
            .next_back()
            .map(|(&b, &s)| (b, s))
            .filter(|&(b, s)| addr - b < s)
    }

    /// Next reserved boundary; callers can describe a free interval without
    /// scanning hundreds of thousands of unmapped pages.
    pub fn next_region(&self, address: u32) -> Option<u32> {
        self.used.range(address..).next().map(|(&base, _)| base)
    }

    /// Unmap and release the region starting at `addr`. Unmapped pages (guards) are skipped.
    pub fn free(&mut self, cpu: &mut dyn Guest, addr: u32) -> Result<(), MemFault> {
        let size = self
            .used
            .get(&addr)
            .copied()
            .ok_or(MemFault { addr, len: 0 })?;
        if cpu.unmap(addr, size).is_err() {
            let limit = u64::from(addr) + u64::from(size);
            let mut cursor = addr;
            let mut coalesced = true;
            let mut first_run = true;
            while u64::from(cursor) < limit {
                let Some(run_start) = (match cpu.next_mapped_page(cursor, limit) {
                    Ok(page) => page,
                    Err(_) => {
                        coalesced = false;
                        break;
                    }
                }) else {
                    break;
                };
                if first_run && run_start > addr {
                    let remaining = (limit - u64::from(run_start)) as u32;
                    if cpu.unmap(run_start, remaining).is_ok() {
                        break;
                    }
                }
                first_run = false;
                let mut run_end = u64::from(run_start) + u64::from(PAGE);
                while run_end < limit {
                    match cpu.next_mapped_page(run_end as u32, run_end + u64::from(PAGE)) {
                        Ok(Some(page)) if u64::from(page) == run_end => {
                            run_end += u64::from(PAGE);
                        }
                        Ok(_) => break,
                        Err(_) => {
                            coalesced = false;
                            break;
                        }
                    }
                }
                if !coalesced {
                    break;
                }
                let run_len = (run_end - u64::from(run_start)) as u32;
                if cpu.unmap(run_start, run_len).is_err() {
                    for offset in (0..run_len).step_by(PAGE as usize) {
                        let _ = cpu.unmap(run_start + offset, PAGE);
                    }
                }
                if run_end >= limit {
                    break;
                }
                cursor = run_end as u32;
            }
            if !coalesced {
                for offset in (0..size).step_by(PAGE as usize) {
                    let _ = cpu.unmap(addr + offset, PAGE);
                }
            }
            // The guard-page fallback must not hide a failed physical unpin or
            // make an allocation available for reuse while its pins still live.
            if cpu.has_locked_pages(addr, size) {
                return Err(MemFault { addr, len: size });
            }
        }
        self.used.remove(&addr);
        self.released(addr, size);
        Ok(())
    }

    /// Unmap the known mapped `(start, len)` runs of the region starting at
    /// `addr`, then release its reservation.
    pub fn free_runs(
        &mut self,
        cpu: &mut dyn Guest,
        addr: u32,
        runs: impl IntoIterator<Item = (u32, u32)>,
    ) -> Result<(), MemFault> {
        let size = self
            .used
            .get(&addr)
            .copied()
            .ok_or(MemFault { addr, len: 0 })?;
        for (start, len) in runs {
            if len == 0 {
                continue;
            }
            if cpu.unmap(start, len).is_err() {
                for offset in (0..len).step_by(PAGE as usize) {
                    let _ = cpu.unmap(start + offset, PAGE);
                }
            }
        }
        if cpu.has_locked_pages(addr, size) {
            return Err(MemFault { addr, len: size });
        }
        self.used.remove(&addr);
        self.released(addr, size);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::backend::Reg;

    #[derive(Default)]
    struct MappingGuest {
        fail_next: bool,
        locked: bool,
        requests: Vec<(u32, u32)>,
    }
    impl Guest for MappingGuest {
        fn reg(&self, _: Reg) -> u32 {
            0
        }
        fn set_reg(&mut self, _: Reg, _: u32) {}
        fn read(&self, addr: u32, data: &mut [u8]) -> Result<(), MemFault> {
            Err(MemFault {
                addr,
                len: data.len() as u32,
            })
        }
        fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), MemFault> {
            Err(MemFault {
                addr,
                len: data.len() as u32,
            })
        }
        fn map(&mut self, addr: u32, len: u32, _: Prot) -> Result<(), MemFault> {
            self.requests.push((addr, len));
            if std::mem::take(&mut self.fail_next) {
                Err(MemFault { addr, len })
            } else {
                Ok(())
            }
        }
        fn protect(&mut self, _: u32, _: u32, _: Prot) -> Result<(), MemFault> {
            Ok(())
        }
        fn unmap(&mut self, addr: u32, len: u32) -> Result<(), MemFault> {
            if self.locked {
                Err(MemFault { addr, len })
            } else {
                Ok(())
            }
        }
        fn has_locked_pages(&self, _: u32, _: u32) -> bool {
            self.locked
        }
    }

    // spec: EXEC-CALL-3
    #[test]
    fn allocations_skip_the_reserved_prefix_and_reuse_freed_holes() {
        let mut vm = Vm::new();
        for page in 0..4096 {
            assert!(vm.reserve_at(DYN_START + page * GRANULE, GRANULE));
        }
        assert_eq!(vm.first_free(), DYN_START + 4096 * GRANULE);
        let hole = DYN_START + 31 * GRANULE;
        vm.release_reservation(hole);
        assert_eq!(vm.first_free(), hole);
        assert!(vm.reserve_at(hole, GRANULE));
        assert_eq!(vm.first_free(), DYN_START + 4096 * GRANULE);
    }

    #[test]
    fn host_reservations_fill_top_down_and_reuse_freed_holes() {
        let mut vm = Vm::new();
        for page in 1..=4096 {
            assert_eq!(vm.reserve(GRANULE), Some(DYN_END - page * GRANULE));
        }
        assert_eq!(vm.first_free(), DYN_START);
        let hole = DYN_END - 32 * GRANULE;
        vm.release_reservation(hole);
        assert_eq!(vm.reserve(GRANULE), Some(hole));
        assert_eq!(vm.reserve(GRANULE), Some(DYN_END - 4097 * GRANULE));
    }

    #[test]
    fn failed_unpin_keeps_the_allocation_owned_until_release_can_finish() {
        let mut vm = Vm::new();
        let mut guest = MappingGuest::default();
        let address = vm.alloc(&mut guest, PAGE, Prot::RW).unwrap();
        guest.locked = true;
        assert!(vm.free(&mut guest, address).is_err());
        assert_eq!(vm.region(address), Some(GRANULE));
        assert!(!vm.reserve_at(address, GRANULE));

        guest.locked = false;
        vm.free(&mut guest, address).unwrap();
        assert_eq!(vm.region(address), None);
        assert_eq!(vm.reserve(GRANULE), Some(address));
    }

    #[test]
    fn exact_reservations_leave_the_granule_tail_unreserved_but_unusable() {
        let mut vm = Vm::new();
        let view = vm.reserve_exact(0x3000).unwrap();
        assert_eq!(vm.region(view), Some(0x3000));
        assert_eq!(vm.containing(view + 0x3000), None);
        assert_eq!(vm.reserve(PAGE), Some(view - GRANULE));
    }

    #[test]
    fn reserve_at_rejects_overlap() {
        let mut vm = Vm::new();
        assert!(vm.reserve_at(0x40_0000, 0xd3000));
        assert!(!vm.reserve_at(0x40_0000, 0x1000));
        assert!(!vm.reserve_at(0x3f_f000, 0x2000));
        assert!(!vm.reserve_at(0x4d_2000, 0x1000));
        assert!(vm.reserve_at(0x4d_3000, 0x1000));
    }

    #[test]
    fn reserve_skips_fixed_regions_in_dynamic_range() {
        let mut vm = Vm::new();
        // e.g. a DLL at its preferred base
        assert!(vm.reserve_at(DYN_END - GRANULE, 0x2000));
        let a = vm.reserve(0x1000).unwrap();
        assert_eq!(a, DYN_END - 2 * GRANULE);
        let b = vm.reserve(0x2_0000).unwrap();
        assert_eq!(b, a - 0x2_0000);
    }

    #[test]
    fn failed_mapping_rolls_back_only_its_reservation_and_reuses_address() {
        for guard in [0, PAGE] {
            let mut vm = Vm::new();
            let (held, expected) = if guard == 0 {
                (DYN_END - GRANULE, DYN_END - 2 * GRANULE)
            } else {
                (DYN_START, DYN_START + GRANULE)
            };
            assert!(vm.reserve_at(held, GRANULE));
            let mut guest = MappingGuest {
                fail_next: true,
                ..MappingGuest::default()
            };
            let allocate = |vm: &mut Vm, guest: &mut MappingGuest| {
                if guard == 0 {
                    vm.alloc(guest, PAGE, Prot::RW)
                } else {
                    vm.alloc_with_guard(guest, PAGE, guard, Prot::RW)
                }
            };
            assert!(allocate(&mut vm, &mut guest).is_err());
            assert_eq!(vm.region(expected), None);
            assert_eq!(vm.region(held), Some(GRANULE));
            assert_eq!(allocate(&mut vm, &mut guest).unwrap(), expected);
            assert_eq!(guest.requests, [(expected + guard, GRANULE - guard); 2]);
        }
    }

    #[test]
    fn overflowing_size_and_guard_never_map_or_reserve_zero_bytes() {
        let mut vm = Vm::new();
        let mut guest = MappingGuest::default();
        for size in [u32::MAX, u32::MAX - 1, u32::MAX - GRANULE + 2] {
            assert!(vm.reserve(size).is_none());
            assert!(vm.alloc(&mut guest, size, Prot::RW).is_err());
        }
        assert!(
            vm.alloc_with_guard(&mut guest, u32::MAX, PAGE, Prot::RW)
                .is_err()
        );
        assert!(
            vm.alloc_with_guard(&mut guest, u32::MAX - PAGE, PAGE, Prot::RW)
                .is_err()
        );
        assert!(guest.requests.is_empty());
        assert_eq!(
            vm.alloc(&mut guest, PAGE, Prot::RW).unwrap(),
            DYN_END - GRANULE
        );
    }

    #[test]
    fn fixed_region_ending_at_four_gib_cannot_wrap_the_dynamic_cursor() {
        let mut vm = Vm::new();
        assert!(vm.reserve_at(DYN_START + GRANULE, 0u32.wrapping_sub(DYN_START + GRANULE)));
        assert_eq!(vm.reserve(PAGE), Some(DYN_START));
        assert_eq!(vm.reserve(PAGE), None);
    }

    #[test]
    fn free_coalesces_guarded_and_sparse_mapped_runs() {
        #[derive(Default)]
        struct SparseGuest {
            mapped: std::collections::BTreeSet<u32>,
            unmap_calls: Vec<(u32, u32)>,
        }
        impl Guest for SparseGuest {
            fn reg(&self, _: Reg) -> u32 {
                0
            }
            fn set_reg(&mut self, _: Reg, _: u32) {}
            fn read(&self, addr: u32, data: &mut [u8]) -> Result<(), MemFault> {
                Err(MemFault {
                    addr,
                    len: data.len() as u32,
                })
            }
            fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), MemFault> {
                Err(MemFault {
                    addr,
                    len: data.len() as u32,
                })
            }
            fn next_mapped_page(&self, addr: u32, limit: u64) -> Result<Option<u32>, MemFault> {
                Ok(self
                    .mapped
                    .range(addr..)
                    .next()
                    .copied()
                    .filter(|&p| u64::from(p) < limit))
            }
            fn map(&mut self, addr: u32, len: u32, _: Prot) -> Result<(), MemFault> {
                for off in (0..len).step_by(PAGE as usize) {
                    self.mapped.insert(addr + off);
                }
                Ok(())
            }
            fn protect(&mut self, _: u32, _: u32, _: Prot) -> Result<(), MemFault> {
                Ok(())
            }
            fn unmap(&mut self, addr: u32, len: u32) -> Result<(), MemFault> {
                self.unmap_calls.push((addr, len));
                let all_mapped = (0..len)
                    .step_by(PAGE as usize)
                    .all(|off| self.mapped.contains(&(addr + off)));
                if !all_mapped {
                    return Err(MemFault { addr, len });
                }
                for off in (0..len).step_by(PAGE as usize) {
                    self.mapped.remove(&(addr + off));
                }
                Ok(())
            }
        }

        // 1 MiB guarded stack: coalesces to one unmap call for [addr + PAGE, addr + 1 MiB).
        let mut vm = Vm::new();
        let mut guest = SparseGuest::default();
        let stack = vm
            .alloc_with_guard(&mut guest, 1024 * 1024 - PAGE, PAGE, Prot::RW)
            .unwrap();
        vm.free(&mut guest, stack).unwrap();
        assert!(guest.mapped.is_empty());
        assert_eq!(
            guest.unmap_calls,
            vec![(stack, 1024 * 1024), (stack + PAGE, 1024 * 1024 - PAGE)]
        );

        // Two sparse committed runs inside one 1 MiB reservation.
        guest.unmap_calls.clear();
        let base = vm.reserve(1024 * 1024).unwrap();
        guest.map(base + 2 * PAGE, 5 * PAGE, Prot::RW).unwrap();
        guest.map(base + 20 * PAGE, 10 * PAGE, Prot::RW).unwrap();
        vm.free(&mut guest, base).unwrap();
        assert!(guest.mapped.is_empty());
        assert!(
            guest.unmap_calls.len() <= 4,
            "expected O(runs) unmap calls, got {:?}",
            guest.unmap_calls
        );
        assert!(guest.unmap_calls.contains(&(base + 2 * PAGE, 5 * PAGE)));
        assert!(guest.unmap_calls.contains(&(base + 20 * PAGE, 10 * PAGE)));

        // free_runs unmaps only the known runs directly.
        guest.unmap_calls.clear();
        let base = vm.reserve(1024 * 1024).unwrap();
        guest.map(base + PAGE, 3 * PAGE, Prot::RW).unwrap();
        guest.map(base + 64 * PAGE, 4 * PAGE, Prot::RW).unwrap();
        vm.free_runs(
            &mut guest,
            base,
            [(base + PAGE, 3 * PAGE), (base + 64 * PAGE, 4 * PAGE)],
        )
        .unwrap();
        assert!(guest.mapped.is_empty());
        assert_eq!(
            guest.unmap_calls,
            vec![(base + PAGE, 3 * PAGE), (base + 64 * PAGE, 4 * PAGE)]
        );
    }

    #[test]
    fn find_top_free_never_crosses_below_dyn_start() {
        let mut vm = Vm::new();
        assert_eq!(vm.find_top_free(0x7100_0000), None);
        assert!(vm.reserve_at(0x1000, PAGE));
        assert!(vm.reserve_at(DYN_START + GRANULE, DYN_END - (DYN_START + GRANULE)));
        assert_eq!(vm.find_top_free(GRANULE), Some(DYN_START));
        assert_eq!(vm.find_top_free(2 * GRANULE), None);
    }
}
