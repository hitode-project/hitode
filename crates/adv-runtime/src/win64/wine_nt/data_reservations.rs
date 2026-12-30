//! Non-executable private data reservations for the Wine64 application front.
//! The sparse store remains the owner of committed bytes and permissions.
use super::{Nt, read_u64, write_u64};
use adv_cpu::amd64::{Access, GuestAddressSpace, MemoryError, Permissions};
use adv_nt::status::{
    ACCESS_VIOLATION, CONFLICTING_ADDRESSES, FREE_VM_NOT_AT_BASE, INVALID_HANDLE,
    INVALID_PARAMETER, MEMORY_NOT_ALLOCATED, NO_MEMORY, SUCCESS, UNABLE_TO_FREE_VM,
};
use std::collections::BTreeMap;

const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65536;
// A bounded private-data arena, disjoint from the existing low image and
// software surface arenas. Reservation alone consumes no guest pages.
const START: u64 = 0x3_0000_0000;
const END: u64 = 0x10_0000_0000;
const RW: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};

pub(super) const MEM_COMMIT: u32 = 0x1000;
pub(super) const MEM_RESERVE: u32 = 0x2000;
pub(super) const MEM_DECOMMIT: u32 = 0x4000;
pub(super) const MEM_RELEASE: u32 = 0x8000;
pub(super) const PAGE_NOACCESS: u32 = 1;
pub(super) const PAGE_READONLY: u32 = 2;
pub(super) const PAGE_READWRITE: u32 = 4;
pub(super) const PAGE_WRITECOPY: u32 = 8;
pub(super) const PAGE_EXECUTE: u32 = 0x10;
pub(super) const PAGE_EXECUTE_READ: u32 = 0x20;
pub(super) const PAGE_EXECUTE_READWRITE: u32 = 0x40;
pub(super) const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;

fn round_up(n: u64, align: u64) -> Option<u64> {
    n.checked_add(align - 1).map(|n| n & !(align - 1))
}
fn page_span(address: u64, bytes: u64) -> Result<(u64, u64), u32> {
    if bytes == 0 {
        return Err(INVALID_PARAMETER);
    }
    let base = address & !(PAGE - 1);
    let end = round_up(address.checked_add(bytes).ok_or(INVALID_PARAMETER)?, PAGE)
        .ok_or(INVALID_PARAMETER)?;
    Ok((base, end))
}

fn permission(protection: u32) -> Option<Permissions> {
    match protection {
        PAGE_NOACCESS => Some(Permissions::default()),
        PAGE_READONLY => Some(Permissions {
            read: true,
            write: false,
            execute: false,
        }),
        PAGE_READWRITE | PAGE_WRITECOPY => Some(RW),
        PAGE_EXECUTE | PAGE_EXECUTE_READ => Some(Permissions {
            read: true,
            write: false,
            execute: true,
        }),
        PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => Some(Permissions {
            read: true,
            write: true,
            execute: true,
        }),
        _ => None,
    }
}
fn protection(p: Permissions) -> Option<u32> {
    Some(match (p.read, p.write, p.execute) {
        (_, true, true) => PAGE_EXECUTE_READWRITE,
        (true, false, true) => PAGE_EXECUTE_READ,
        (false, false, true) => PAGE_EXECUTE,
        (_, true, false) => PAGE_READWRITE,
        (true, false, false) => PAGE_READONLY,
        (false, false, false) => PAGE_NOACCESS,
    })
}

/// Coalesced half-open committed page intervals `[start, end)`, disjoint and non-adjacent.
#[derive(Default)]
struct CommittedRuns(BTreeMap<u64, u64>);

impl CommittedRuns {
    fn contains(&self, page: u64) -> bool {
        self.0
            .range(..=page)
            .next_back()
            .is_some_and(|(_, &end)| page < end)
    }

    fn next_committed(&self, page: u64) -> Option<u64> {
        if self.contains(page) {
            return Some(page);
        }
        self.0.range(page..).next().map(|(&start, _)| start)
    }

    fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        if let Some((&prev_s, &prev_e)) = self.0.range(..=start).next_back()
            && prev_e >= start
        {
            start = prev_s;
            end = end.max(prev_e);
            self.0.remove(&prev_s);
        }
        let mut to_remove = Vec::new();
        for (&s, &e) in self.0.range(start..=end) {
            end = end.max(e);
            to_remove.push(s);
        }
        for s in to_remove {
            self.0.remove(&s);
        }
        self.0.insert(start, end);
    }

    fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut overlaps = Vec::new();
        if let Some((&prev_s, &prev_e)) = self.0.range(..start).next_back()
            && prev_e > start
        {
            overlaps.push((prev_s, prev_e));
        }
        for (&s, &e) in self.0.range(start..end) {
            overlaps.push((s, e));
        }
        for (s, e) in overlaps {
            self.0.remove(&s);
            if s < start {
                self.0.insert(s, start);
            }
            if e > end {
                self.0.insert(end, e);
            }
        }
    }

    fn runs_in(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        if start >= end {
            return out;
        }
        if let Some((_, &prev_e)) = self.0.range(..start).next_back()
            && prev_e > start
        {
            out.push((start, prev_e.min(end)));
        }
        for (&s, &e) in self.0.range(start..end) {
            out.push((s, e.min(end)));
        }
        out
    }

    fn all_runs(&self) -> Vec<(u64, u64)> {
        self.0.iter().map(|(&s, &e)| (s, e)).collect()
    }
}

struct Reservation {
    end: u64,
    committed: CommittedRuns,
}

#[derive(Default)]
pub(super) struct DataReservations(BTreeMap<u64, Reservation>);

pub(super) struct Info {
    pub base: u64,
    pub allocation: u64,
    pub len: u64,
    pub state: u32,
    pub protect: u32,
}

impl DataReservations {
    fn at(&self, address: u64) -> Option<(u64, &Reservation)> {
        let (&base, reservation) = self.0.range(..=address).next_back()?;
        (address < reservation.end).then_some((base, reservation))
    }

    pub(super) fn contains(&self, address: u64) -> bool {
        self.at(address).is_some()
    }

    pub(super) fn overlaps(&self, base: u64, size: u64) -> bool {
        let Some(end) = base.checked_add(size) else {
            return true;
        };
        self.overlap_end(base, end).is_some()
    }

    pub(super) fn overlap_end(&self, base: u64, end: u64) -> Option<u64> {
        let (_, region) = self.0.range(..end).next_back()?;
        (region.end > base).then_some(region.end)
    }

    pub(super) fn next_base(&self, page: u64) -> Option<u64> {
        self.0.range(page..).next().map(|(&base, _)| base)
    }

    fn reserve(&mut self, memory: &GuestAddressSpace, size: u64) -> Result<(u64, u64), u32> {
        let (_, len) = page_span(0, size)?;
        let mut base = START;
        loop {
            let end = base
                .checked_add(len)
                .filter(|end| *end <= END)
                .ok_or(NO_MEMORY)?;
            if let Some((_, r)) = self
                .0
                .range(..end)
                .next_back()
                .filter(|(_, r)| r.end > base)
            {
                base = round_up(r.end, GRANULARITY).ok_or(NO_MEMORY)?;
                continue;
            }
            if let Some(mapped) = memory.next_mapped_page(base).filter(|page| *page < end) {
                base = round_up(mapped.checked_add(PAGE).ok_or(NO_MEMORY)?, GRANULARITY)
                    .ok_or(NO_MEMORY)?;
                continue;
            }
            self.0.insert(
                base,
                Reservation {
                    end,
                    committed: CommittedRuns::default(),
                },
            );
            return Ok((base, len));
        }
    }

    #[cfg(test)]
    pub(super) fn allocate(
        &mut self,
        memory: &mut GuestAddressSpace,
        base: u64,
        bytes: u64,
        flags: u32,
    ) -> Result<(u64, u64), u32> {
        self.allocate_with_protect(memory, base, bytes, flags, PAGE_READWRITE)
    }

    pub(super) fn allocate_with_protect(
        &mut self,
        memory: &mut GuestAddressSpace,
        base: u64,
        bytes: u64,
        flags: u32,
        protect: u32,
    ) -> Result<(u64, u64), u32> {
        let perms = permission(protect).ok_or(INVALID_PARAMETER)?;
        if base == 0 {
            if flags != MEM_RESERVE {
                return Err(INVALID_PARAMETER);
            }
            return self.reserve(memory, bytes);
        }
        if flags != MEM_COMMIT {
            return Err(CONFLICTING_ADDRESSES);
        }
        self.commit(memory, base, bytes, perms)
    }

    fn commit(
        &mut self,
        memory: &mut GuestAddressSpace,
        address: u64,
        bytes: u64,
        perms: Permissions,
    ) -> Result<(u64, u64), u32> {
        let (start, end) = page_span(address, bytes)?;
        let (allocation, reservation) = self.at(start).ok_or(MEMORY_NOT_ALLOCATED)?;
        if end > reservation.end {
            return Err(CONFLICTING_ADDRESSES);
        }
        let owned_runs = reservation.committed.runs_in(start, end);
        let mut pending = Vec::<(u64, u64)>::new();
        let mut cursor = start;
        for &(rs, re) in &owned_runs {
            if cursor < rs {
                if memory
                    .next_mapped_page(cursor)
                    .is_some_and(|page| page < rs)
                {
                    return Err(CONFLICTING_ADDRESSES);
                }
                pending.push((cursor, rs - cursor));
            }
            for page in (rs..re).step_by(PAGE as usize) {
                if memory.page_permissions(page).is_none() {
                    return Err(CONFLICTING_ADDRESSES);
                }
            }
            cursor = re;
        }
        if cursor < end {
            if memory
                .next_mapped_page(cursor)
                .is_some_and(|page| page < end)
            {
                return Err(CONFLICTING_ADDRESSES);
            }
            pending.push((cursor, end - cursor));
        }
        for (i, &(base, len)) in pending.iter().enumerate() {
            if let Err(e) = memory.map_zeroed(base, len, perms) {
                for &(mapped, length) in &pending[..i] {
                    // These ranges were mapped by this transaction and have
                    // not been published to any caller.
                    memory
                        .unmap(mapped, length)
                        .expect("newly mapped data pages");
                }
                return Err(match e {
                    MemoryError::PageLimit => NO_MEMORY,
                    _ => CONFLICTING_ADDRESSES,
                });
            }
        }
        for &(rs, re) in &owned_runs {
            let _ = memory.protect(rs, re - rs, perms);
        }
        let reservation = self.0.get_mut(&allocation).unwrap();
        for (base, len) in pending {
            reservation.committed.insert(base, base + len);
        }
        Ok((start, end - start))
    }

    pub(super) fn release(
        &mut self,
        memory: &mut GuestAddressSpace,
        base: u64,
        size: u64,
        flags: u32,
    ) -> Result<(), u32> {
        if size != 0 || flags != MEM_RELEASE {
            return Err(INVALID_PARAMETER);
        }
        let reservation = self.0.get(&base).ok_or(MEMORY_NOT_ALLOCATED)?;
        let runs = reservation.committed.all_runs();
        // Preflight every page so failure does not discard part of a reservation.
        for &(rs, re) in &runs {
            if (rs..re)
                .step_by(PAGE as usize)
                .any(|page| memory.page_permissions(page).is_none())
            {
                return Err(CONFLICTING_ADDRESSES);
            }
        }
        for (rs, re) in runs {
            memory.unmap(rs, re - rs).expect("preflighted data run");
        }
        self.0.remove(&base);
        Ok(())
    }

    fn decommit(
        &mut self,
        memory: &mut GuestAddressSpace,
        address: u64,
        bytes: u64,
        outputs: [u64; 2],
    ) -> Result<(u64, u64), u32> {
        let (allocation, reservation) = self.at(address).ok_or(MEMORY_NOT_ALLOCATED)?;
        let (start, end) = if bytes == 0 {
            if address & !(PAGE - 1) != allocation {
                return Err(FREE_VM_NOT_AT_BASE);
            }
            (allocation, reservation.end)
        } else {
            page_span(address, bytes)?
        };
        if end > reservation.end {
            return Err(UNABLE_TO_FREE_VM);
        }
        if outputs
            .into_iter()
            .any(|ptr| ptr < end && ptr.saturating_add(7) >= start)
        {
            // Never invalidate an in/out pointer before writing the result.
            return Err(ACCESS_VIOLATION);
        }

        // Compare the owned and actual sparse runs before touching anything:
        // holes in the reservation are fine, missing or foreign pages are not.
        let runs = reservation.committed.runs_in(start, end);
        let mut cursor = start;
        for &(rs, re) in &runs {
            if cursor < rs
                && memory
                    .next_mapped_page(cursor)
                    .is_some_and(|page| page < rs)
            {
                return Err(CONFLICTING_ADDRESSES);
            }
            for page in (rs..re).step_by(PAGE as usize) {
                if memory.page_permissions(page).is_none() {
                    return Err(CONFLICTING_ADDRESSES);
                }
            }
            cursor = re;
        }
        if memory
            .next_mapped_page(cursor)
            .is_some_and(|page| page < end)
        {
            return Err(CONFLICTING_ADDRESSES);
        }

        let reservation = self.0.get_mut(&allocation).unwrap();
        for (rs, re) in runs {
            memory
                .unmap(rs, re - rs)
                .expect("preflighted owned data run");
            reservation.committed.remove(rs, re);
        }
        Ok((start, if bytes == 0 { 0 } else { end - start }))
    }

    pub(super) fn protect(
        &self,
        memory: &mut GuestAddressSpace,
        address: u64,
        bytes: u64,
        new: u32,
    ) -> Result<(u64, u64, u32), u32> {
        let p = permission(new).ok_or(INVALID_PARAMETER)?;
        let (base, end) = page_span(address, bytes)?;
        let (_, r) = self.at(base).ok_or(MEMORY_NOT_ALLOCATED)?;
        if end > r.end
            || (base..end)
                .step_by(PAGE as usize)
                .any(|page| !r.committed.contains(page) || memory.page_permissions(page).is_none())
        {
            return Err(CONFLICTING_ADDRESSES);
        }
        let old = protection(memory.page_permissions(base).unwrap()).unwrap();
        memory
            .protect(base, end - base, p)
            .map_err(|_| CONFLICTING_ADDRESSES)?;
        Ok((base, end - base, old))
    }

    pub(super) fn info(&self, memory: &GuestAddressSpace, address: u64) -> Option<Info> {
        let page = address & !(PAGE - 1);
        let (allocation, r) = self.at(page)?;
        if !r.committed.contains(page) {
            if memory.page_permissions(page).is_some() {
                return None;
            }
            let next_owned = r.committed.next_committed(page).unwrap_or(r.end);
            let end = memory
                .next_mapped_page(page)
                .unwrap_or(r.end)
                .min(next_owned)
                .min(r.end);
            return Some(Info {
                base: page,
                allocation,
                len: end - page,
                state: MEM_RESERVE,
                protect: 0,
            });
        }
        let protect = protection(memory.page_permissions(page)?)?;
        let mut end = page + PAGE;
        while end < r.end
            && r.committed.contains(end)
            && memory.page_permissions(end).and_then(protection) == Some(protect)
        {
            end += PAGE;
        }
        Some(Info {
            base: page,
            allocation,
            len: end - page,
            state: MEM_COMMIT,
            protect,
        })
    }
}

impl Nt {
    /// ProcessThreadStackAllocation is the reservation step in Wine's
    /// RtlCreateUserStack. Wine commits the usable range separately.
    pub(super) fn reserve_thread_stack(
        &mut self,
        memory: &mut GuestAddressSpace,
        process: u64,
        info: u64,
        length: u32,
    ) -> u32 {
        if process != u64::MAX {
            return INVALID_HANDLE;
        }
        if length != 24 {
            return adv_nt::status::INFO_LENGTH_MISMATCH;
        }
        let Some(output) = info.checked_add(16) else {
            return ACCESS_VIOLATION;
        };
        if info == 0 || memory.check(output, 8, Access::Write).is_err() {
            return ACCESS_VIOLATION;
        }
        let (Ok(size), Ok(zero_bits)) = (read_u64(memory, info), read_u64(memory, info + 8)) else {
            return ACCESS_VIOLATION;
        };
        if zero_bits != 0 {
            return INVALID_PARAMETER;
        }
        let (base, _) = match self.private_data.reserve(memory, size) {
            Ok(range) => range,
            Err(status) => return status,
        };
        if memory.write(output, &base.to_le_bytes()).is_err() {
            self.private_data.0.remove(&base);
            return ACCESS_VIOLATION;
        }
        SUCCESS
    }

    pub(super) fn decommit_data(
        &mut self,
        memory: &mut GuestAddressSpace,
        process: u64,
        base_ptr: u64,
        size_ptr: u64,
    ) -> Result<u32, String> {
        if process != u64::MAX {
            return Ok(INVALID_HANDLE);
        }
        let outputs = [base_ptr, size_ptr];
        for ptr in outputs {
            let Some(last) = ptr.checked_add(7) else {
                return Ok(ACCESS_VIOLATION);
            };
            if ptr == 0
                || memory.check(ptr, 8, Access::Write).is_err()
                || [ptr, last]
                    .into_iter()
                    .any(|p| memory.page_permissions(p).is_some_and(|p| p.execute))
            {
                return Ok(ACCESS_VIOLATION);
            }
        }
        let (Ok(base), Ok(size)) = (read_u64(memory, base_ptr), read_u64(memory, size_ptr)) else {
            return Ok(ACCESS_VIOLATION);
        };
        let (start, len) = match self.private_data.decommit(memory, base, size, outputs) {
            Ok(range) => range,
            Err(status) => return Ok(status),
        };
        write_u64(memory, base_ptr, start)?;
        write_u64(memory, size_ptr, len)?;
        Ok(SUCCESS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: EXEC-AMD64-68
    #[test]
    fn fiber_stacks_have_disjoint_reservations_and_release_their_committed_pages() {
        let mut m = GuestAddressSpace::new(8);
        let mut nt = Nt::new(std::path::PathBuf::new(), std::path::PathBuf::new());
        let info = 0x2000;
        m.map_zeroed(info, PAGE, RW).unwrap();
        write_u64(&mut m, info, GRANULARITY).unwrap();
        write_u64(&mut m, info + 16, 0x1234).unwrap();
        assert_eq!(nt.reserve_thread_stack(&mut m, 0, info, 24), INVALID_HANDLE);
        assert_eq!(
            nt.reserve_thread_stack(&mut m, u64::MAX, info, 16),
            adv_nt::status::INFO_LENGTH_MISMATCH
        );
        assert_eq!(
            nt.reserve_thread_stack(&mut m, u64::MAX, info + PAGE - 16, 24),
            ACCESS_VIOLATION
        );
        assert_eq!(read_u64(&m, info + 16).unwrap(), 0x1234);
        assert_eq!(nt.reserve_thread_stack(&mut m, u64::MAX, info, 24), SUCCESS);
        let first = read_u64(&m, info + 16).unwrap();
        assert_eq!(first, START);
        assert_eq!(m.page_permissions(first), None);
        assert_eq!(nt.reserve_thread_stack(&mut m, u64::MAX, info, 24), SUCCESS);
        let second = read_u64(&m, info + 16).unwrap();
        assert!(second >= first + GRANULARITY);
        let top = first + GRANULARITY;
        write_u64(&mut m, info, top - PAGE).unwrap();
        write_u64(&mut m, info + 8, PAGE).unwrap();
        let args = [
            u64::MAX,
            info,
            0,
            info + 8,
            u64::from(MEM_COMMIT),
            u64::from(PAGE_READWRITE),
            0,
            0,
        ];
        assert_eq!(nt.allocate(&mut m, &args).unwrap(), SUCCESS);
        write_u64(&mut m, top - 8, 1).unwrap();
        nt.private_data
            .release(&mut m, first, 0, MEM_RELEASE)
            .unwrap();
        assert_eq!(m.page_permissions(top - 8), None);
        assert!(nt.private_data.contains(second));
    }

    // spec: EXEC-AMD64-68
    #[test]
    fn large_reservation_skips_existing_pages_and_repeated_commit_preserves_bytes() {
        let mut m = GuestAddressSpace::new(8);
        m.map_zeroed(START, PAGE, RW).unwrap();
        m.write(START, &[0x55]).unwrap();
        let mut r = DataReservations::default();
        let big = 256 * 1024 * 1024;
        let (base, len) = r.allocate(&mut m, 0, big, MEM_RESERVE).unwrap();
        assert_eq!(base, START + GRANULARITY);
        assert_eq!(len, big);
        assert_eq!(m.page_permissions(base), None);
        let mid = base + big / 2;
        let initial = r.info(&m, mid).unwrap();
        assert_eq!(
            (initial.allocation, initial.state, initial.protect),
            (base, MEM_RESERVE, 0)
        );
        assert_eq!(r.allocate(&mut m, mid, PAGE, MEM_COMMIT), Ok((mid, PAGE)));
        m.write(mid, &[0x53]).unwrap();
        m.write(mid + PAGE - 1, &[0xb6]).unwrap();
        assert_eq!(
            r.allocate(&mut m, mid, 2 * PAGE, MEM_COMMIT),
            Ok((mid, 2 * PAGE))
        );
        let mut bytes = [0; 2];
        m.read(mid + PAGE - 1, &mut bytes).unwrap();
        assert_eq!(bytes, [0xb6, 0]);
        m.write(mid + PAGE, &[0x71]).unwrap();
        assert_eq!(r.allocate(&mut m, mid, PAGE, MEM_COMMIT), Ok((mid, PAGE)));
        m.read(mid + PAGE - 1, &mut bytes).unwrap();
        assert_eq!(bytes, [0xb6, 0x71]);
        let info = r.info(&m, mid).unwrap();
        assert_eq!(
            (info.allocation, info.len, info.state, info.protect),
            (base, 2 * PAGE, MEM_COMMIT, PAGE_READWRITE)
        );
        assert_eq!(r.protect(&mut m, mid, PAGE, 0x99), Err(INVALID_PARAMETER));
        assert_eq!(
            r.protect(&mut m, mid, PAGE, PAGE_EXECUTE_READWRITE),
            Ok((mid, PAGE, PAGE_READWRITE))
        );
        assert_eq!(r.info(&m, mid).unwrap().protect, PAGE_EXECUTE_READWRITE);
        assert_eq!(
            r.protect(&mut m, mid, PAGE, PAGE_READONLY),
            Ok((mid, PAGE, PAGE_EXECUTE_READWRITE))
        );
        assert!(m.write(mid, &[0]).is_err());
        assert_eq!(r.info(&m, mid).unwrap().protect, PAGE_READONLY);
        assert_eq!(
            r.release(&mut m, mid, 0, MEM_RELEASE),
            Err(MEMORY_NOT_ALLOCATED)
        );
        assert_eq!(r.release(&mut m, base, 0, MEM_RELEASE), Ok(()));
        assert!(m.page_permissions(mid).is_none());
        assert!(m.page_permissions(mid + PAGE).is_none());
        let mut marker = [0];
        m.read(START, &mut marker).unwrap();
        assert_eq!(marker, [0x55]);
    }

    // spec: EXEC-AMD64-68
    #[test]
    fn exhausted_commit_rolls_back_only_new_pages_and_rejects_external_overlap() {
        let mut m = GuestAddressSpace::new(2);
        let mut r = DataReservations::default();
        let (base, _) = r.allocate(&mut m, 0, 4 * PAGE, MEM_RESERVE).unwrap();
        let mid = base + PAGE;
        r.allocate(&mut m, mid, PAGE, MEM_COMMIT).unwrap();
        m.write(mid, &[0x8b]).unwrap();
        assert_eq!(
            r.allocate(&mut m, base, 4 * PAGE, MEM_COMMIT),
            Err(NO_MEMORY)
        );
        assert!(m.page_permissions(base).is_none());
        assert!(m.page_permissions(base + 2 * PAGE).is_none());
        let mut v = [0];
        m.read(mid, &mut v).unwrap();
        assert_eq!(v, [0x8b]);
        m.map_zeroed(base, PAGE, RW).unwrap();
        m.write(base, &[0x22]).unwrap();
        assert_eq!(
            r.allocate(&mut m, base, PAGE, MEM_COMMIT),
            Err(CONFLICTING_ADDRESSES)
        );
        assert_eq!(r.release(&mut m, base, 0, MEM_RELEASE), Ok(()));
        m.read(base, &mut v).unwrap();
        assert_eq!(v, [0x22]);
    }

    fn free_call(
        nt: &mut Nt,
        memory: &mut GuestAddressSpace,
        process: u64,
        base_ptr: u64,
        size_ptr: u64,
    ) -> u32 {
        use super::super::{R8, R9, RCX, RDX, RSP, SYSCALLS, SyscallEffect};
        use adv_cpu::amd64::ScalarState;
        let mut state = ScalarState::new(0);
        state.regs[0] = SYSCALLS
            .iter()
            .position(|&(name, _)| name == "NtFreeVirtualMemory")
            .unwrap() as u64;
        state.regs[RCX] = process;
        state.regs[RDX] = base_ptr;
        state.regs[R8] = size_ptr;
        state.regs[R9] = u64::from(MEM_DECOMMIT);
        state.regs[RSP] = 0x2100;
        match nt.syscall(memory, &mut state, None).unwrap() {
            SyscallEffect::Status(status) => status,
            _ => panic!("unexpected syscall effect"),
        }
    }

    const BASE_OUT: u64 = 0x2000;
    const SIZE_OUT: u64 = 0x2008;

    fn decommit_fixture(pages: u64) -> (Nt, GuestAddressSpace, u64) {
        let mut memory = GuestAddressSpace::new(8);
        memory.map_zeroed(BASE_OUT, PAGE, RW).unwrap();
        let mut nt = Nt::new(std::path::PathBuf::new(), std::path::PathBuf::new());
        let (base, _) = nt
            .private_data
            .allocate(&mut memory, 0, pages * PAGE, MEM_RESERVE)
            .unwrap();
        (nt, memory, base)
    }

    // spec: EXEC-AMD64-68
    #[test]
    fn nt_data_decommit_keeps_reservation_and_recommit_zeroes_only_retired_bytes() {
        use super::super::read_u32;
        let (mut nt, mut memory, base) = decommit_fixture(5);
        let middle = base + 2 * PAGE;
        let tail = base + 4 * PAGE;
        for (address, marker) in [(base, 0x11), (middle, 0x22), (tail, 0x33)] {
            nt.private_data
                .allocate(&mut memory, address, PAGE, MEM_COMMIT)
                .unwrap();
            memory.write(address, &[marker]).unwrap();
        }
        memory.write(middle + PAGE - 1, &[0x44]).unwrap();
        nt.private_data
            .protect(&mut memory, middle, PAGE, PAGE_READONLY)
            .unwrap();

        // Round the requested range outward, including committed and uncommitted pages.
        write_u64(&mut memory, BASE_OUT, base + PAGE + 7).unwrap();
        write_u64(&mut memory, SIZE_OUT, 2 * PAGE).unwrap();
        assert_eq!(
            free_call(&mut nt, &mut memory, u64::MAX, BASE_OUT, SIZE_OUT),
            SUCCESS
        );
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), base + PAGE);
        assert_eq!(read_u64(&memory, SIZE_OUT).unwrap(), 3 * PAGE);
        assert!(memory.page_permissions(middle).is_none());

        let generation = memory.mapping_generation();
        assert_eq!(
            free_call(&mut nt, &mut memory, u64::MAX, BASE_OUT, SIZE_OUT),
            SUCCESS
        );
        assert_eq!(memory.mapping_generation(), generation);
        let info = 0x2200;
        assert_eq!(
            nt.query_virtual(&mut memory, &[u64::MAX, middle, 0, info, 48, 0, 0, 0])
                .unwrap(),
            SUCCESS,
        );
        assert_eq!(read_u64(&memory, info + 8).unwrap(), base);
        assert_eq!(read_u32(&memory, info + 32).unwrap(), MEM_RESERVE);
        assert_eq!(read_u32(&memory, info + 36).unwrap(), 0);

        write_u64(&mut memory, BASE_OUT, middle).unwrap();
        write_u64(&mut memory, SIZE_OUT, PAGE).unwrap();
        assert_eq!(
            nt.allocate(
                &mut memory,
                &[
                    u64::MAX,
                    BASE_OUT,
                    0,
                    SIZE_OUT,
                    u64::from(MEM_COMMIT),
                    u64::from(PAGE_READWRITE),
                    0,
                    0
                ],
            )
            .unwrap(),
            SUCCESS,
        );
        let mut restored = [0xff; PAGE as usize];
        memory.read(middle, &mut restored).unwrap();
        assert_eq!(restored, [0; PAGE as usize]);
        for (address, marker) in [(base, 0x11), (tail, 0x33)] {
            let mut actual = [0; 1];
            memory.read(address, &mut actual).unwrap();
            assert_eq!(actual, [marker]);
        }

        // Size zero at the allocation base decommits the whole range, including holes.
        write_u64(&mut memory, BASE_OUT, base).unwrap();
        write_u64(&mut memory, SIZE_OUT, 0).unwrap();
        assert_eq!(
            free_call(&mut nt, &mut memory, u64::MAX, BASE_OUT, SIZE_OUT),
            SUCCESS
        );
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), base);
        assert_eq!(read_u64(&memory, SIZE_OUT).unwrap(), 0);
        for page in (base..base + 5 * PAGE).step_by(PAGE as usize) {
            assert_eq!(memory.page_permissions(page), None);
            assert!(nt.private_data.contains(page));
        }
    }

    // spec: EXEC-AMD64-68
    #[test]
    fn nt_data_decommit_failures_leave_pages_reservation_and_outputs_intact() {
        let (mut nt, mut memory, base) = decommit_fixture(3);
        for (page, marker) in [(base, 1), (base + 2 * PAGE, 2)] {
            nt.private_data
                .allocate(&mut memory, page, PAGE, MEM_COMMIT)
                .unwrap();
            memory.write(page, &[marker]).unwrap();
        }
        let foreign = base + PAGE;
        memory.map_zeroed(foreign, PAGE, RW).unwrap();
        memory.write(foreign, &[3]).unwrap();
        let self_retiring_size_out = base + 16;
        write_u64(&mut memory, self_retiring_size_out, PAGE).unwrap();
        let generation = memory.mapping_generation();
        for (address, size, process, base_out, size_out, expected) in [
            (base, PAGE, 0x100, BASE_OUT, SIZE_OUT, INVALID_HANDLE),
            (base, PAGE, u64::MAX, 0, SIZE_OUT, ACCESS_VIOLATION),
            (base, PAGE, u64::MAX, BASE_OUT, 0, ACCESS_VIOLATION),
            (base, PAGE, u64::MAX, BASE_OUT, 0x3000, ACCESS_VIOLATION),
            (
                0x4000,
                PAGE,
                u64::MAX,
                BASE_OUT,
                SIZE_OUT,
                MEMORY_NOT_ALLOCATED,
            ),
            (
                base + PAGE,
                0,
                u64::MAX,
                BASE_OUT,
                SIZE_OUT,
                FREE_VM_NOT_AT_BASE,
            ),
            (
                base,
                4 * PAGE,
                u64::MAX,
                BASE_OUT,
                SIZE_OUT,
                UNABLE_TO_FREE_VM,
            ),
            (
                base,
                u64::MAX,
                u64::MAX,
                BASE_OUT,
                SIZE_OUT,
                INVALID_PARAMETER,
            ),
            (base, 0, u64::MAX, BASE_OUT, SIZE_OUT, CONFLICTING_ADDRESSES),
            (
                base,
                PAGE,
                u64::MAX,
                BASE_OUT,
                self_retiring_size_out,
                ACCESS_VIOLATION,
            ),
        ] {
            write_u64(&mut memory, BASE_OUT, address).unwrap();
            write_u64(&mut memory, SIZE_OUT, size).unwrap();
            assert_eq!(
                free_call(&mut nt, &mut memory, process, base_out, size_out),
                expected
            );
            assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), address);
            assert_eq!(read_u64(&memory, SIZE_OUT).unwrap(), size);
            assert_eq!(memory.mapping_generation(), generation);
        }
        for (page, marker) in [(base, 1), (foreign, 3), (base + 2 * PAGE, 2)] {
            let mut actual = [0; 1];
            memory.read(page, &mut actual).unwrap();
            assert_eq!(actual, [marker]);
        }
        assert_eq!(read_u64(&memory, self_retiring_size_out).unwrap(), PAGE);
        let owned = &nt.private_data.0[&base];
        assert_eq!(owned.end, base + 3 * PAGE);
        assert_eq!(
            owned.committed.all_runs(),
            [(base, base + PAGE), (base + 2 * PAGE, base + 3 * PAGE)]
        );
    }

    // spec: EXEC-AMD64-68
    #[test]
    fn nt_data_reserve_commit_query_and_release_use_the_guest_contract() {
        use super::super::{Nt, STATUS_SUCCESS, read_u32, read_u64, write_u64};
        let mut m = GuestAddressSpace::new(8);
        m.map_zeroed(0x2000, PAGE, RW).unwrap();
        let mut nt = Nt::new(std::path::PathBuf::new(), std::path::PathBuf::new());
        let (base_out, size_out, info) = (0x2000, 0x2008, 0x2100);
        write_u64(&mut m, base_out, 0).unwrap();
        write_u64(&mut m, size_out, 256 * 1024 * 1024).unwrap();
        let alloc = |flags| {
            [
                u64::MAX,
                base_out,
                0,
                size_out,
                u64::from(flags),
                u64::from(PAGE_READWRITE),
                0,
                0,
            ]
        };
        assert_eq!(
            nt.allocate(&mut m, &alloc(MEM_RESERVE)).unwrap(),
            STATUS_SUCCESS
        );
        let base = read_u64(&m, base_out).unwrap();
        let middle = base + 128 * 1024 * 1024;
        assert_eq!(
            nt.query_virtual(&mut m, &[u64::MAX, middle, 0, info, 48, 0, 0, 0])
                .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u32(&m, info + 32).unwrap(), MEM_RESERVE);
        write_u64(&mut m, base_out, middle).unwrap();
        write_u64(&mut m, size_out, PAGE).unwrap();
        assert_eq!(
            nt.allocate(&mut m, &alloc(MEM_COMMIT)).unwrap(),
            STATUS_SUCCESS
        );
        m.write(middle, &[0x39]).unwrap();
        write_u64(&mut m, size_out, 2 * PAGE).unwrap();
        assert_eq!(
            nt.allocate(&mut m, &alloc(MEM_COMMIT)).unwrap(),
            STATUS_SUCCESS
        );
        let mut v = [0];
        m.read(middle, &mut v).unwrap();
        assert_eq!(v, [0x39]);
        assert_eq!(
            nt.query_virtual(&mut m, &[u64::MAX, middle, 0, info, 48, 0, 0, 0])
                .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u64(&m, info + 8).unwrap(), base);
        assert_eq!(read_u64(&m, info + 24).unwrap(), 2 * PAGE);
        assert_eq!(read_u32(&m, info + 32).unwrap(), MEM_COMMIT);
        assert_eq!(
            nt.are_mapped_files_same(&m, middle, middle + 1),
            CONFLICTING_ADDRESSES
        );
        write_u64(&mut m, base_out, base).unwrap();
        write_u64(&mut m, size_out, 0).unwrap();
        assert_eq!(
            nt.free_data(
                &mut m,
                &[
                    u64::MAX,
                    base_out,
                    size_out,
                    u64::from(MEM_RELEASE),
                    0,
                    0,
                    0,
                    0
                ]
            )
            .unwrap(),
            STATUS_SUCCESS
        );
        assert!(m.page_permissions(middle).is_none());
    }
}
