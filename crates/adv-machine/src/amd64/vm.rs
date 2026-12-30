//! Sparse user address space. Only committed intervals have backing pages.
use super::{MemoryError, Permissions, SparseMemory};
use adv_cpu::GuestVa;
use std::{collections::BTreeMap, ops::Range};

pub const PAGE: u64 = adv_cpu::amd64::PAGE_SIZE as u64;
const GRANULE: u64 = 0x10000;
const END: u64 = 0x7fff_ffff_0000;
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
    TopDown,
}

struct Reservation {
    end: u64,
    runs: Vec<Range<u64>>,
}

pub struct Vm64 {
    pub memory: SparseMemory,
    reservations: BTreeMap<u64, Reservation>,
    guards: BTreeMap<u64, Permissions>,
    pub(super) thunks: super::ThunkTable64,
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

impl Vm64 {
    pub fn new(memory: SparseMemory) -> Self {
        Self {
            memory,
            reservations: BTreeMap::new(),
            guards: BTreeMap::new(),
            thunks: super::ThunkTable64::default(),
        }
    }

    /// Allocation granularity is 64 KiB. A hint permits relocation on conflict.
    pub fn reserve(&mut self, placement: Placement, size: u64) -> Result<GuestVa, MemoryError> {
        let size = pages(GuestVa(0), size)?.end;
        let fits = |start: u64| {
            start >= GRANULE
                && start.is_multiple_of(GRANULE)
                && start <= END
                && size <= END - start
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
                    || !at.0.is_multiple_of(GRANULE)
                    || at.0 > END
                    || size > END - at.0
                {
                    return Err(MemoryError::InvalidPageRange);
                }
                return Err(MemoryError::AlreadyMapped(at.0));
            }
            Placement::TopDown => {
                let mut high = END;
                for (&base, r) in self.reservations.iter().rev() {
                    if high.saturating_sub(size) & !(GRANULE - 1) >= r.end {
                        break;
                    }
                    high = base;
                }
                high.saturating_sub(size) & !(GRANULE - 1)
            }
            _ => {
                let mut low = GRANULE;
                for (&base, r) in &self.reservations {
                    if size <= base - low {
                        break;
                    }
                    low = r.end.next_multiple_of(GRANULE);
                }
                low
            }
        };
        if !fits(start) {
            return Err(MemoryError::PageLimit);
        }
        self.reservations.insert(
            start,
            Reservation {
                end: start + size,
                runs: Vec::new(),
            },
        );
        Ok(GuestVa(start))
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
        let mut merged = range.clone();
        if first != last {
            merged.start = merged.start.min(runs[first].start);
            merged.end = merged.end.max(runs[last - 1].end);
        }
        runs.splice(first..last, [merged]);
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
        let r = pages(at, size)?;
        self.reservation(&r)?;
        self.memory.protect(r.start, r.end - r.start, perm)?;
        self.guards.retain(|page, _| !r.contains(page));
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

    pub fn unmap(&mut self, base: GuestVa) -> Result<(), MemoryError> {
        let end = self
            .reservations
            .get(&base.0)
            .ok_or(MemoryError::Unmapped(base.0))?
            .end;
        self.decommit(base, end - base.0)?;
        self.reservations.remove(&base.0);
        Ok(())
    }
}
