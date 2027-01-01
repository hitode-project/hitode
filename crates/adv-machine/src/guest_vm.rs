//! Architecture-neutral guest address-space allocation and shared-mapping boundary.
//!
//! [`GuestVm`] provides uniform guest memory access, storage allocation, low-4 GiB
//! allocation, and shared audio/counter mappings across both Win32 ([`Vm32`]) and
//! Win64 ([`crate::amd64::Vm64`]).

use std::collections::BTreeMap;
use std::rc::Rc;

use adv_cpu::backend::{CounterStorage, Guest, Prot, SharedRegion};
use adv_cpu::{Guest32, GuestMem, GuestVa, MemFault64};

use crate::amd64::{GRANULE as GRANULE64, PAGE as PAGE64, Placement, RW, USER_END, Vm64};
use crate::layout::{GRANULE as GRANULE32, PAGE as PAGE32};
use crate::vm::Vm;

/// Architecture-neutral guest VM interface for host services and drivers.
pub trait GuestVm {
    /// Immutable view of guest memory.
    fn mem(&self) -> &dyn GuestMem;

    /// Mutable view of guest memory.
    fn mem_mut(&mut self) -> &mut dyn GuestMem;

    /// Allocate at least `bytes` of zeroed RW guest storage aligned to `align`
    /// (must be a power of two).
    fn alloc_storage(&mut self, bytes: u32, align: u32) -> Result<u64, MemFault64>;

    /// Release guest storage previously returned by [`Self::alloc_storage`],
    /// [`Self::alloc_low`], or [`Self::map_shared_audio_region`]. Passing `0` is a no-op.
    fn free_storage(&mut self, addr: u64);

    /// Allocate at least `bytes` of zeroed RW guest storage below 4 GiB.
    fn alloc_low(&mut self, bytes: u32) -> Result<u32, MemFault64>;

    /// Map a dedicated zeroed shared audio PCM region and return `(guest_addr, region)`.
    fn map_shared_audio_region(&mut self, bytes: u32) -> Result<(u64, SharedRegion), MemFault64>;

    /// Map a dedicated zeroed execution-owner counter slab and return `(guest_addr, storage)`.
    fn map_shared_counter_slab(
        &mut self,
        bytes: u32,
    ) -> Result<(u64, Rc<dyn CounterStorage>), MemFault64>;

    /// Access the underlying Win32 VM and CPU when running on [`Vm32`].
    fn as_win32_mut(&mut self) -> Option<(&mut Vm, &mut dyn Guest)> {
        None
    }
}

/// Zero-cost [`GuestVm`] adapter over Win32 [`Vm`] and [`Guest`].
pub struct Vm32<'a> {
    pub vm: &'a mut Vm,
    pub cpu: Guest32<'a>,
}

impl<'a> Vm32<'a> {
    pub fn new(vm: &'a mut Vm, cpu: &'a mut (dyn Guest + 'a)) -> Self {
        Self {
            vm,
            cpu: Guest32::new(cpu),
        }
    }
}

impl GuestVm for Vm32<'_> {
    fn mem(&self) -> &dyn GuestMem {
        &self.cpu
    }

    fn mem_mut(&mut self) -> &mut dyn GuestMem {
        &mut self.cpu
    }

    fn alloc_storage(&mut self, bytes: u32, align: u32) -> Result<u64, MemFault64> {
        let align = align.max(1);
        if !align.is_power_of_two() || align > GRANULE32 {
            return Err(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            });
        }
        self.vm
            .alloc(self.cpu.0, bytes.max(1), Prot::RW)
            .map(u64::from)
            .map_err(Into::into)
    }

    fn free_storage(&mut self, addr: u64) {
        if addr == 0 {
            return;
        }
        if let Ok(addr32) = u32::try_from(addr) {
            let _ = self.vm.free(self.cpu.0, addr32);
        }
    }

    fn alloc_low(&mut self, bytes: u32) -> Result<u32, MemFault64> {
        self.vm
            .alloc(self.cpu.0, bytes.max(1), Prot::RW)
            .map_err(Into::into)
    }

    fn map_shared_audio_region(&mut self, bytes: u32) -> Result<(u64, SharedRegion), MemFault64> {
        let len = bytes
            .max(1)
            .checked_next_multiple_of(PAGE32)
            .ok_or(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            })?;
        let addr = self.vm.reserve(len).ok_or(MemFault64 {
            addr: 0,
            len: u64::from(len),
        })?;
        match self.cpu.0.map_shared_audio(addr, len) {
            Ok(region) => Ok((u64::from(addr), region)),
            Err(error) => {
                self.vm.release_reservation(addr);
                Err(error.into())
            }
        }
    }

    fn map_shared_counter_slab(
        &mut self,
        bytes: u32,
    ) -> Result<(u64, Rc<dyn CounterStorage>), MemFault64> {
        let len = bytes
            .max(1)
            .checked_next_multiple_of(PAGE32)
            .ok_or(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            })?;
        let addr = self.vm.reserve(len).ok_or(MemFault64 {
            addr: 0,
            len: u64::from(len),
        })?;
        match self.cpu.0.map_shared_counters(addr, len) {
            Ok(storage) => Ok((u64::from(addr), storage)),
            Err(error) => {
                self.vm.release_reservation(addr);
                Err(error.into())
            }
        }
    }

    fn as_win32_mut(&mut self) -> Option<(&mut Vm, &mut dyn Guest)> {
        Some((self.vm, self.cpu.0))
    }
}

/// Power-of-two size classes from 16 bytes to 2048 bytes (half a 4 KiB page).
const SLAB_CLASSES: usize = 8;
const SLAB_MIN_SHIFT: u32 = 4; // 16 bytes
const SLAB_MAX_SIZE: u32 = 1 << (SLAB_MIN_SHIFT + SLAB_CLASSES as u32 - 1); // 2048 bytes

struct SlabPage {
    class: u8,
    /// Allocation bitmap for up to 256 slots (4096 / 16 = 256).
    live: [u64; 4],
}

/// Sub-page slab allocator owned by [`Vm64`] so small host allocations
/// (such as 16-byte COM headers or 64-byte parameter blocks) pack densely
/// into 4 KiB pages carved from 64 KiB granules.
#[derive(Default)]
pub(crate) struct Slab64 {
    free: [Vec<u64>; SLAB_CLASSES],
    pages: BTreeMap<u64, SlabPage>,
    /// Uncommitted tail `(next_page, end)` of the current 64 KiB slab granule.
    chunk: Option<(u64, u64)>,
}

impl Slab64 {
    fn class_for(bytes: u32, align: u32) -> Option<(usize, u32)> {
        let effective = bytes.max(1).max(align).checked_next_power_of_two()?;
        if effective > SLAB_MAX_SIZE {
            return None;
        }
        let slot_size = effective.max(1 << SLAB_MIN_SHIFT);
        let class = (slot_size.trailing_zeros() - SLAB_MIN_SHIFT) as usize;
        Some((class, slot_size))
    }

    fn mark_live(live: &mut [u64; 4], index: usize) {
        live[index / 64] |= 1u64 << (index % 64);
    }

    fn clear_live(live: &mut [u64; 4], index: usize) -> bool {
        let mask = 1u64 << (index % 64);
        let word = &mut live[index / 64];
        let was_live = (*word & mask) != 0;
        *word &= !mask;
        was_live
    }
}

impl Vm64 {
    fn commit_slab_page(&mut self) -> Result<u64, MemFault64> {
        if let Some((next, end)) = self.slab.chunk
            && next < end
        {
            self.commit(GuestVa(next), PAGE64, RW)
                .map_err(|e| MemFault64::from_memory_error(next, PAGE64, e))?;
            self.slab.chunk = if next + PAGE64 < end {
                Some((next + PAGE64, end))
            } else {
                None
            };
            return Ok(next);
        }
        let base = self
            .reserve_in(
                Placement::ApertureTopDown,
                GRANULE64,
                (1u64 << 32)..USER_END,
                GRANULE64,
            )
            .or_else(|_| self.reserve(Placement::ApertureTopDown, GRANULE64))
            .map_err(|e| MemFault64::from_memory_error(0, GRANULE64, e))?;
        if let Err(error) = self.commit(base, PAGE64, RW) {
            let _ = self.unmap(base);
            return Err(MemFault64::from_memory_error(base.0, PAGE64, error));
        }
        self.slab.chunk = Some((base.0 + PAGE64, base.0 + GRANULE64));
        Ok(base.0)
    }

    fn alloc_slab(&mut self, class: usize, slot_size: u32) -> Result<u64, MemFault64> {
        if let Some(addr) = self.slab.free[class].pop() {
            let zeroes = [0u8; SLAB_MAX_SIZE as usize];
            if let Err(error) = self.memory.write(addr, &zeroes[..slot_size as usize]) {
                self.slab.free[class].push(addr);
                return Err(MemFault64::from_memory_error(
                    addr,
                    u64::from(slot_size),
                    error,
                ));
            }
            let page_base = addr & !(PAGE64 - 1);
            let index = ((addr - page_base) / u64::from(slot_size)) as usize;
            if let Some(page) = self.slab.pages.get_mut(&page_base) {
                Slab64::mark_live(&mut page.live, index);
            }
            return Ok(addr);
        }
        let page_base = self.commit_slab_page()?;
        let count = (PAGE64 / u64::from(slot_size)) as usize;
        let mut live = [0u64; 4];
        Slab64::mark_live(&mut live, 0);
        self.slab.pages.insert(
            page_base,
            SlabPage {
                class: class as u8,
                live,
            },
        );
        // Push remaining slots in reverse so pops hand out ascending addresses.
        let free = &mut self.slab.free[class];
        free.reserve(count - 1);
        for index in (1..count).rev() {
            free.push(page_base + index as u64 * u64::from(slot_size));
        }
        Ok(page_base)
    }
}

impl GuestVm for Vm64 {
    fn mem(&self) -> &dyn GuestMem {
        &self.memory
    }

    fn mem_mut(&mut self) -> &mut dyn GuestMem {
        &mut self.memory
    }

    fn alloc_storage(&mut self, bytes: u32, align: u32) -> Result<u64, MemFault64> {
        let align = align.max(1);
        if !align.is_power_of_two() {
            return Err(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            });
        }
        if let Some((class, slot_size)) = Slab64::class_for(bytes, align) {
            return self.alloc_slab(class, slot_size);
        }
        let size = u64::from(bytes.max(1));
        let align64 = u64::from(align).max(GRANULE64);
        let at = self
            .reserve_in(
                Placement::ApertureTopDown,
                size,
                (1u64 << 32)..USER_END,
                align64,
            )
            .or_else(|_| {
                self.reserve_in(
                    Placement::ApertureTopDown,
                    size,
                    GRANULE64..USER_END,
                    align64,
                )
            })
            .map_err(|e| MemFault64::from_memory_error(0, size, e))?;
        if let Err(error) = self.commit(at, size, RW) {
            let _ = self.unmap(at);
            return Err(MemFault64::from_memory_error(at.0, size, error));
        }
        Ok(at.0)
    }

    fn free_storage(&mut self, addr: u64) {
        if addr == 0 {
            return;
        }
        let page_base = addr & !(PAGE64 - 1);
        if let Some(page) = self.slab.pages.get_mut(&page_base) {
            let class = page.class as usize;
            let slot_size = 1u64 << (SLAB_MIN_SHIFT + class as u32);
            let offset = addr - page_base;
            if offset.is_multiple_of(slot_size) {
                let index = (offset / slot_size) as usize;
                if Slab64::clear_live(&mut page.live, index) {
                    self.slab.free[class].push(addr);
                }
            }
            return;
        }
        let _ = self.unmap(GuestVa(addr));
    }

    fn alloc_low(&mut self, bytes: u32) -> Result<u32, MemFault64> {
        let size = u64::from(bytes.max(1));
        let at = self
            .reserve_in(
                Placement::ApertureTopDown,
                size,
                GRANULE64..(1u64 << 32),
                GRANULE64,
            )
            .map_err(|e| MemFault64::from_memory_error(0, size, e))?;
        if let Err(error) = self.commit(at, size, RW) {
            let _ = self.unmap(at);
            return Err(MemFault64::from_memory_error(at.0, size, error));
        }
        Ok(at.0 as u32)
    }

    fn map_shared_audio_region(&mut self, bytes: u32) -> Result<(u64, SharedRegion), MemFault64> {
        let len = u64::from(bytes.max(1))
            .checked_next_multiple_of(PAGE64)
            .ok_or(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            })?;
        let at = self
            .reserve(Placement::ApertureTopDown, len)
            .map_err(|e| MemFault64::from_memory_error(0, len, e))?;
        let read_alias =
            match self.map_pages_with(at, len, RW, |memory| memory.map_shared(at.0, len, RW)) {
                Ok(alias) => alias,
                Err(error) => {
                    let _ = self.unmap(at);
                    return Err(MemFault64::from_memory_error(at.0, len, error));
                }
            };
        Ok((
            at.0,
            SharedRegion {
                guest_base: at.0 as u32,
                len: len as u32,
                read_alias,
            },
        ))
    }

    fn map_shared_counter_slab(
        &mut self,
        bytes: u32,
    ) -> Result<(u64, Rc<dyn CounterStorage>), MemFault64> {
        let len = u64::from(bytes.max(1))
            .checked_next_multiple_of(PAGE64)
            .ok_or(MemFault64 {
                addr: 0,
                len: u64::from(bytes),
            })?;
        let at = self
            .reserve(Placement::ApertureTopDown, len)
            .map_err(|e| MemFault64::from_memory_error(0, len, e))?;
        let allocation = match self.map_pages_with(at, len, RW, |memory| {
            memory.map_shared_allocation(at.0, len, RW)
        }) {
            Ok(allocation) => allocation,
            Err(error) => {
                let _ = self.unmap(at);
                return Err(MemFault64::from_memory_error(at.0, len, error));
            }
        };
        Ok((at.0, Rc::new(allocation) as Rc<dyn CounterStorage>))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::SparseMemory;
    use adv_cpu::GuestMemExt;

    #[test]
    fn vm64_slab_packs_small_allocations_reuses_and_zeroes_slots() {
        let mut vm = Vm64::new(SparseMemory::new(64));
        let mut addrs = Vec::new();
        for _ in 0..256 {
            let addr = vm.alloc_storage(16, 8).unwrap();
            assert_eq!(addr % 16, 0);
            addrs.push(addr);
        }
        // All 256 16-byte slots fit inside a single 4 KiB page and single 64 KiB reservation.
        assert_eq!(vm.reservation_count(), 1);
        assert_eq!(vm.usage().1, PAGE64);

        let first = addrs[0];
        vm.mem_mut()
            .write_u64(first, 0xdead_beef_cafe_babe)
            .unwrap();
        vm.free_storage(first);
        // Double-free is ignored without duplicating free list entries.
        vm.free_storage(first);

        let reused = vm.alloc_storage(16, 8).unwrap();
        assert_eq!(reused, first);
        assert_eq!(vm.mem().read_u64(reused).unwrap(), 0);

        // Next allocation spills to a second 4 KiB page in the SAME 64 KiB granule.
        let extra = vm.alloc_storage(16, 8).unwrap();
        assert_eq!(vm.reservation_count(), 1);
        assert_eq!(vm.usage().1, 2 * PAGE64);
        assert_eq!(extra & !(PAGE64 - 1), (first & !(PAGE64 - 1)) + PAGE64);
    }

    #[test]
    fn vm64_alloc_low_and_large_storage_and_shared_regions() {
        let mut vm = Vm64::new(SparseMemory::new(64));
        let low = vm.alloc_low(64).unwrap();
        assert!(low >= GRANULE64 as u32);
        vm.mem_mut().write_u32(u64::from(low), 0x1234_5678).unwrap();
        assert_eq!(vm.mem().read_u32(u64::from(low)).unwrap(), 0x1234_5678);
        vm.free_storage(u64::from(low));

        let large = vm.alloc_storage(8192, 4096).unwrap();
        assert_eq!(large % 4096, 0);
        vm.mem_mut().write_u64(large + 8184, 42).unwrap();
        assert_eq!(vm.mem().read_u64(large + 8184).unwrap(), 42);
        vm.free_storage(large);

        #[cfg(unix)]
        {
            let (audio_addr, region) = vm.map_shared_audio_region(4096).unwrap();
            vm.mem_mut().write(audio_addr, &[1, 2, 3, 4]).unwrap();
            assert_eq!(region.read_alias.load_u8(2), 3);
            vm.free_storage(audio_addr);

            let (ctr_addr, counters) = vm.map_shared_counter_slab(4096).unwrap();
            counters.store(0, 99);
            assert_eq!(vm.mem().read_u32(ctr_addr).unwrap(), 99);
            vm.mem_mut().write_u32(ctr_addr, 123).unwrap();
            assert_eq!(counters.load(0), 123);
            vm.free_storage(ctr_addr);
        }
    }
}
