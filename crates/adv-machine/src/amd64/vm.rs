//! Sparse user address space. Only committed intervals have backing pages.
use super::{MemoryError, Permissions, SparseMemory};
use adv_cpu::GuestVa;
use adv_sync::shared::SharedReadView;
use std::{collections::BTreeMap, ops::Range, sync::Arc};

pub const PAGE: u64 = adv_cpu::amd64::PAGE_SIZE as u64;
pub const GRANULE: u64 = 0x10000;
pub const END: u64 = 0x7fff_ffff_0000;
pub const RW: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};
pub const RX: Permissions = Permissions {
    read: true,
    write: false,
    execute: true,
};

#[derive(Clone, Copy, Debug)]
pub enum Placement {
    Fixed(GuestVa),
    Hint(GuestVa),
    BottomUp,
    /// Highest available address, as requested by MEM_TOP_DOWN.
    TopDown,
    /// Runtime-owned allocations prefer the top of the direct view.
    ApertureTopDown,
}

/// The device alias owns the backing independently of the CPU mapping.
#[derive(Clone)]
pub struct SharedRegion64 {
    pub guest_base: GuestVa,
    pub len: u64,
    pub read_alias: Arc<dyn SharedReadView>,
}

struct Reservation {
    id: u64,
    end: u64,
    runs: Vec<Range<u64>>,
}

pub struct Vm64 {
    pub memory: SparseMemory,
    reservations: BTreeMap<u64, Reservation>,
    next_id: u64,
    guards: BTreeMap<u64, Permissions>,
    pub(super) thunks: super::ThunkTable64,
    pub(crate) slab: crate::guest_vm::Slab64,
}

fn pages(at: GuestVa, size: u64) -> Result<Range<u64>, MemoryError> {
    if size == 0 {
        return Err(MemoryError::InvalidPageRange);
    }
    let end =
        at.0.checked_add(size)
            .and_then(|n| n.checked_next_multiple_of(PAGE))
            .ok_or(MemoryError::AddressOverflow)?;
    Ok(at.0 & !(PAGE - 1)..end)
}

fn merge(runs: &mut Vec<Range<u64>>, first: usize, last: usize, mut range: Range<u64>) {
    if first != last {
        range.start = range.start.min(runs[first].start);
        range.end = range.end.max(runs[last - 1].end);
    }
    runs.splice(first..last, [range]);
}

impl Vm64 {
    pub fn new(memory: SparseMemory) -> Self {
        Self {
            memory,
            reservations: BTreeMap::new(),
            next_id: 0,
            guards: BTreeMap::new(),
            thunks: super::ThunkTable64::default(),
            slab: crate::guest_vm::Slab64::default(),
        }
    }

    /// Allocation granularity is 64 KiB. A hint permits relocation on conflict.
    pub fn reserve(&mut self, placement: Placement, size: u64) -> Result<GuestVa, MemoryError> {
        self.reserve_below(placement, size, END, GRANULE)
    }

    /// The entire allocation must fit below the exclusive ceiling.
    pub fn reserve_below(
        &mut self,
        placement: Placement,
        size: u64,
        upper: u64,
        alignment: u64,
    ) -> Result<GuestVa, MemoryError> {
        self.reserve_in(placement, size, GRANULE..upper, alignment)
    }

    pub fn reserve_in(
        &mut self,
        placement: Placement,
        size: u64,
        range: Range<u64>,
        alignment: u64,
    ) -> Result<GuestVa, MemoryError> {
        let upper = range.end;
        let lower = range.start.max(GRANULE);
        if lower >= END || alignment < GRANULE || !alignment.is_power_of_two() {
            return Err(MemoryError::InvalidPageRange);
        }
        let upper = upper.min(END);
        let size = pages(GuestVa(0), size)?.end;
        let fits = |start: u64| {
            start >= lower
                && start.is_multiple_of(alignment)
                && start <= upper
                && size <= upper - start
                && self
                    .reservations
                    .range(..start + size)
                    .next_back()
                    .is_none_or(|(_, r)| r.end <= start)
        };
        let start = match placement {
            Placement::Fixed(at) | Placement::Hint(at) if fits(at.0) => at.0,
            Placement::Fixed(at) => {
                if at.0 < GRANULE
                    || !at.0.is_multiple_of(alignment)
                    || at.0 > upper
                    || size > upper - at.0
                {
                    return Err(MemoryError::InvalidPageRange);
                }
                return Err(MemoryError::AlreadyMapped(at.0));
            }
            Placement::TopDown | Placement::ApertureTopDown => {
                let top = |floor, ceiling| {
                    let mut high: u64 = ceiling;
                    for (&base, r) in self.reservations.range(..ceiling).rev() {
                        if high.saturating_sub(size) & !(alignment - 1) >= r.end {
                            break;
                        }
                        high = base;
                    }
                    let at = high.saturating_sub(size) & !(alignment - 1);
                    (at >= floor).then_some(at)
                };
                #[cfg(unix)]
                let aperture = self
                    .memory
                    .aperture()
                    .filter(|_| matches!(placement, Placement::ApertureTopDown))
                    .map(|w| {
                        let start = w.guest_base().0;
                        (start, start.saturating_add(w.width() as u64))
                    });
                #[cfg(not(unix))]
                let aperture = None;
                match aperture {
                    Some((ap_start, ap_end)) => {
                        let in_lo = lower.max(ap_start);
                        let in_hi = upper.min(ap_end);
                        let inside = (in_lo < in_hi).then(|| top(in_lo, in_hi)).flatten();
                        inside
                            .or_else(|| {
                                let above_lo = lower.max(ap_end);
                                (above_lo < upper).then(|| top(above_lo, upper)).flatten()
                            })
                            .or_else(|| {
                                let below_hi = upper.min(ap_start);
                                (lower < below_hi).then(|| top(lower, below_hi)).flatten()
                            })
                            .or_else(|| top(lower, upper))
                    }
                    None => top(lower, upper),
                }
                .ok_or(MemoryError::PageLimit)?
            }
            _ => {
                let mut low = lower.next_multiple_of(alignment);
                for (&base, r) in self.reservations.range(..upper) {
                    if size <= base.saturating_sub(low) {
                        break;
                    }
                    low = low.max(r.end.next_multiple_of(alignment));
                }
                low
            }
        };
        if !fits(start) {
            return Err(MemoryError::PageLimit);
        }
        self.next_id += 1;
        self.reservations.insert(
            start,
            Reservation {
                id: self.next_id,
                end: start + size,
                runs: Vec::new(),
            },
        );
        Ok(GuestVa(start))
    }

    /// Unmapping invalidates this identity even if the same address is reused.
    pub fn reservation_id(&self, at: GuestVa) -> Option<u64> {
        let (_, r) = self.reservations.range(..=at.0).next_back()?;
        (at.0 < r.end).then_some(r.id)
    }

    pub fn reservation_count(&self) -> usize {
        self.reservations.len()
    }

    /// Reserved and committed guest bytes, including mapped views.
    pub fn usage(&self) -> (u64, u64) {
        let mut reserved = 0;
        let mut committed = 0;
        for (&base, region) in &self.reservations {
            reserved += region.end - base;
            for run in &region.runs {
                committed += run.end - run.start;
            }
        }
        (reserved, committed)
    }

    /// Share the CPU's backing pages with an independently owned device reader.
    #[cfg(unix)]
    pub fn map_shared(
        &mut self,
        at: GuestVa,
        len: u64,
        perm: Permissions,
    ) -> Result<SharedRegion64, MemoryError> {
        self.map_shared_with(at, len, perm, SparseMemory::map_shared)
    }

    /// The provider installs the CPU view in this aperture and returns its
    /// independently owned atomic alias. A failed provider may leave a subset
    /// of the pages installed, but must not touch any other reservation.
    #[cfg(unix)]
    pub fn map_shared_with(
        &mut self,
        at: GuestVa,
        len: u64,
        perm: Permissions,
        map: impl FnOnce(
            &mut SparseMemory,
            u64,
            u64,
            Permissions,
        ) -> Result<Arc<dyn SharedReadView>, MemoryError>,
    ) -> Result<SharedRegion64, MemoryError> {
        let bytes = usize::try_from(len).map_err(|_| MemoryError::AddressOverflow)?;
        if !len.is_multiple_of(PAGE)
            || self
                .memory
                .aperture()
                .and_then(|window| window.offset(at, bytes))
                .is_none()
        {
            return Err(MemoryError::InvalidPageRange);
        }
        self.reserve(Placement::Fixed(at), len)?;
        let result = self.map_pages_with(at, len, perm, |memory| {
            let read_alias = map(memory, at.0, len, perm)?;
            if read_alias.len() != bytes {
                return Err(MemoryError::HostMapping);
            }
            Ok(SharedRegion64 {
                guest_base: at,
                len,
                read_alias,
            })
        });
        if result.is_err() {
            self.reservations.remove(&at.0);
        }
        result
    }

    /// Install provider-backed pages in an uncommitted part of an existing
    /// reservation. Publish the run only after all pages have been installed.
    pub fn map_pages_with<T>(
        &mut self,
        at: GuestVa,
        len: u64,
        perm: Permissions,
        map: impl FnOnce(&mut SparseMemory) -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        if !at.0.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) {
            return Err(MemoryError::InvalidPageRange);
        }
        let range = pages(at, len)?;
        let base = self.reservation(&range)?;
        let pages = range.clone().step_by(PAGE as usize);
        if let Some(page) = pages
            .clone()
            .find(|&p| self.memory.page_permissions(p).is_some())
        {
            return Err(MemoryError::AlreadyMapped(page));
        }
        let result = map(&mut self.memory).and_then(|view| {
            if pages
                .clone()
                .all(|p| self.memory.page_permissions(p) == Some(perm))
            {
                Ok(view)
            } else {
                Err(MemoryError::HostMapping)
            }
        });
        if result.is_err() {
            for page in pages {
                if self.memory.page_permissions(page).is_some() {
                    self.memory.unmap(page, PAGE)?;
                }
            }
            return result;
        }
        let runs = &mut self.reservations.get_mut(&base).unwrap().runs;
        let first = runs.partition_point(|r| r.end < range.start);
        let last = runs.partition_point(|r| r.start <= range.end);
        merge(runs, first, last, range);
        result
    }

    pub fn allocate(&mut self, placement: Placement, size: u64) -> Result<GuestVa, MemoryError> {
        let at = self.reserve(placement, size)?;
        if let Err(e) = self.commit(at, size, RW) {
            self.reservations.remove(&at.0);
            return Err(e);
        }
        Ok(at)
    }

    fn reservation(&self, range: &Range<u64>) -> Result<u64, MemoryError> {
        self.reservations
            .range(..=range.start)
            .next_back()
            .filter(|(_, r)| range.end <= r.end)
            .map(|(&base, _)| base)
            .ok_or(MemoryError::Unmapped(range.start))
    }

    /// Start and exclusive end of the containing reservation, or the
    /// exclusive end of the free span starting at the queried address.
    pub fn region(&self, at: GuestVa) -> (Option<GuestVa>, GuestVa) {
        if let Some((&base, r)) = self.reservations.range(..=at.0).next_back()
            && at.0 < r.end
        {
            return (Some(GuestVa(base)), GuestVa(r.end));
        }
        (
            None,
            GuestVa(
                self.reservations
                    .range(at.0..)
                    .next()
                    .map_or(END, |(&base, _)| base),
            ),
        )
    }

    /// Exclusive end of this committed run or hole, without walking a sparse hole.
    pub fn run_end(&self, at: GuestVa) -> GuestVa {
        let (base, end) = self.region(at);
        let Some(base) = base else { return end };
        let runs = &self.reservations[&base.0].runs;
        let index = runs.partition_point(|r| r.end <= at.0);
        match runs.get(index) {
            None => end,
            Some(r) if at.0 < r.start => GuestVa(r.start),
            Some(r) => GuestVa(r.end),
        }
    }

    pub fn guard_permissions(&self, at: GuestVa) -> Option<Permissions> {
        self.guards.get(&(at.0 & !(PAGE - 1))).copied()
    }

    /// Recommit preserves data. Allocate gaps first so a page limit failure
    /// leaves the previous contents and protections intact.
    pub fn commit(&mut self, at: GuestVa, size: u64, perm: Permissions) -> Result<(), MemoryError> {
        let range = pages(at, size)?;
        let base = self.reservation(&range)?;
        let runs = &mut self.reservations.get_mut(&base).unwrap().runs;
        let first = runs.partition_point(|r| r.end < range.start);
        let last = runs.partition_point(|r| r.start <= range.end);
        let mut cursor = range.start;
        let mut added = Vec::new();
        for run in runs[first..last].iter().chain([&(range.end..range.end)]) {
            if cursor < run.start {
                let len = run.start - cursor;
                if let Err(e) = self.memory.map_zeroed(cursor, len, perm) {
                    for (start, size) in added {
                        self.memory.unmap(start, size)?;
                    }
                    return Err(e);
                }
                added.push((cursor, len));
            }
            cursor = cursor.max(run.end);
        }
        merge(runs, first, last, range);
        if first != last {
            self.protect(at, size, perm)?;
        }
        Ok(())
    }

    pub fn protect(
        &mut self,
        at: GuestVa,
        size: u64,
        perm: Permissions,
    ) -> Result<(), MemoryError> {
        self.protect_guarded(at, size, perm, false)
    }

    /// A guard is a logical permission plus an inaccessible CPU page. Change
    /// the CPU view first, keeping guards and thunk registrations intact
    /// until every page in the range succeeds.
    pub fn protect_guarded(
        &mut self,
        at: GuestVa,
        size: u64,
        perm: Permissions,
        guard: bool,
    ) -> Result<(), MemoryError> {
        self.protect_with(at, size, perm, guard, SparseMemory::protect)
    }

    fn protect_with(
        &mut self,
        at: GuestVa,
        size: u64,
        perm: Permissions,
        guard: bool,
        apply: impl FnOnce(&mut SparseMemory, u64, u64, Permissions) -> Result<(), MemoryError>,
    ) -> Result<(), MemoryError> {
        let r = pages(at, size)?;
        self.reservation(&r)?;
        let actual = if guard { Permissions::default() } else { perm };
        let mut old = Vec::new();
        for page in r.clone().step_by(PAGE as usize) {
            old.push(
                self.memory
                    .page_permissions(page)
                    .ok_or(MemoryError::Unmapped(page))?,
            );
        }
        if let Err(error) = apply(&mut self.memory, r.start, r.end - r.start, actual) {
            for (page, previous) in r.step_by(PAGE as usize).zip(old) {
                if self.memory.page_permissions(page) != Some(previous) {
                    self.memory.protect(page, PAGE, previous)?;
                }
            }
            return Err(error);
        }
        if perm.write {
            self.thunks.0.retain(|addr, _| !r.contains(addr));
        }
        if guard {
            self.guards
                .extend(r.step_by(PAGE as usize).map(|page| (page, perm)));
        } else {
            self.guards.retain(|page, _| !r.contains(page));
        }
        Ok(())
    }

    pub fn guard(&mut self, at: GuestVa) -> Result<(), MemoryError> {
        let page = at.0 & !(PAGE - 1);
        let perm = self
            .memory
            .page_permissions(page)
            .ok_or(MemoryError::Unmapped(page))?;
        self.memory.protect(page, PAGE, Permissions::default())?;
        self.guards.entry(page).or_insert(perm);
        Ok(())
    }

    pub fn is_guard(&self, at: GuestVa) -> bool {
        self.guards.contains_key(&(at.0 & !(PAGE - 1)))
    }

    /// A guard traps once, before the interrupted instruction retries.
    pub fn take_guard(&mut self, at: GuestVa) -> Result<bool, MemoryError> {
        let page = at.0 & !(PAGE - 1);
        let Some(&perm) = self.guards.get(&page) else {
            return Ok(false);
        };
        self.memory.protect(page, PAGE, perm)?;
        self.guards.remove(&page);
        Ok(true)
    }

    pub fn decommit(&mut self, at: GuestVa, size: u64) -> Result<(), MemoryError> {
        let range = pages(at, size)?;
        let base = self.reservation(&range)?;
        let runs = &mut self.reservations.get_mut(&base).unwrap().runs;
        let first = runs.partition_point(|r| r.end <= range.start);
        let last = runs.partition_point(|r| r.start < range.end);
        let mut kept = Vec::new();
        for run in &runs[first..last] {
            let start = run.start.max(range.start);
            let end = run.end.min(range.end);
            self.memory.unmap(start, end - start)?;
            self.thunks.0.retain(|addr, _| !(start..end).contains(addr));
            if run.start < start {
                kept.push(run.start..start);
            }
            if end < run.end {
                kept.push(end..run.end);
            }
        }
        runs.splice(first..last, kept);
        self.guards.retain(|page, _| !range.contains(page));
        Ok(())
    }

    /// Release part of a reservation, retaining committed runs and backing
    /// on both sides. The NT owner validates the host alignment of a new base.
    pub fn release(&mut self, at: GuestVa, size: u64) -> Result<(), MemoryError> {
        let range = pages(at, size)?;
        let base = self.reservation(&range)?;
        self.decommit(at, size)?;
        let mut old = self.reservations.remove(&base).unwrap();
        if range.end < old.end {
            let split = old.runs.partition_point(|run| run.end <= range.start);
            let tail = old.runs.split_off(split);
            self.reservations.insert(
                range.end,
                Reservation {
                    id: old.id,
                    end: old.end,
                    runs: tail,
                },
            );
        }
        if base < range.start {
            old.end = range.start;
            self.reservations.insert(base, old);
        }
        Ok(())
    }

    pub fn unmap(&mut self, base: GuestVa) -> Result<(), MemoryError> {
        let end = self
            .reservations
            .get(&base.0)
            .ok_or(MemoryError::Unmapped(base.0))?
            .end;
        self.release(base, end - base.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::{Machine64, Stop64};

    // spec: NT-SYS-2
    #[test]
    fn failed_protection_does_not_publish_guards_or_revoke_thunks() {
        let mut m = Machine64::new(3);
        let base = m.vm.install_thunks(&vec![7; PAGE as usize + 1]).unwrap();
        let middle = GuestVa(base.0 + PAGE);
        m.vm.guard(middle).unwrap();
        for guard in [false, true] {
            let error =
                m.vm.protect_with(base, 3 * PAGE, RW, guard, |memory, at, _, perm| {
                    memory.protect(at, 2 * PAGE, perm)?;
                    Err(MemoryError::HostMapping)
                });
            assert_eq!(error, Err(MemoryError::HostMapping));
            assert_eq!(m.vm.guard_permissions(middle), Some(RX));
            assert_eq!(
                m.vm.memory.page_permissions(middle.0),
                Some(Permissions::default())
            );
            assert_eq!(m.vm.memory.page_permissions(base.0), Some(RX));
            assert!(!m.vm.is_guard(base));
            m.state.rip = base.0;
            assert_eq!(m.run(1), Stop64::HostCall(7));
        }
        m.vm.take_guard(middle).unwrap();
        m.state.rip = middle.0;
        assert_eq!(m.run(1), Stop64::HostCall(7));
    }

    // spec: A64-AMD64-2, NT-SYS-2
    #[cfg(unix)]
    #[test]
    fn aperture_top_down_prefers_any_aperture_base_then_falls_back_outside() {
        let ap_base = 8 * GRANULE;
        let ap_width = 4 * GRANULE;
        let ap_end = ap_base + ap_width;
        let mut vm =
            Vm64::new(SparseMemory::with_aperture(1, GuestVa(ap_base), ap_width as usize).unwrap());
        // Fits inside the aperture first, top-down from ap_end.
        assert_eq!(
            vm.reserve(Placement::ApertureTopDown, 2 * GRANULE),
            Ok(GuestVa(ap_end - 2 * GRANULE))
        );
        assert_eq!(
            vm.reserve(Placement::ApertureTopDown, 2 * GRANULE),
            Ok(GuestVa(ap_base))
        );
        // Aperture is now full; next allocation falls back cleanly above the aperture.
        assert_eq!(
            vm.reserve(Placement::ApertureTopDown, 2 * GRANULE),
            Ok(GuestVa(END - 2 * GRANULE))
        );
        // With upper bound capped at ap_end, falls back below the aperture.
        assert_eq!(
            vm.reserve_below(Placement::ApertureTopDown, 2 * GRANULE, ap_end, GRANULE),
            Ok(GuestVa(ap_base - 2 * GRANULE))
        );
        // A span larger than any single side still finds contiguous space across the boundary.
        let mut spanning =
            Vm64::new(SparseMemory::with_aperture(1, GuestVa(ap_base), ap_width as usize).unwrap());
        assert_eq!(
            spanning.reserve_in(
                Placement::ApertureTopDown,
                6 * GRANULE,
                ap_base - 2 * GRANULE..ap_end + 2 * GRANULE,
                GRANULE,
            ),
            Ok(GuestVa(ap_end - 4 * GRANULE))
        );
    }
}
