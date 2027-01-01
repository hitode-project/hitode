//! Worker-confined words shared with authored guest code. Device callbacks
//! cannot receive the Rc storage. The VM retains mappings for process lifetime.
use crate::Vm;
use crate::guest_vm::{GuestVm, Vm32};
use adv_cpu::backend::{CounterStorage, Guest};
use std::cell::RefCell;
use std::rc::Rc;

type Slot = (u64, usize, Rc<dyn CounterStorage>);
type FreeSlots = Rc<RefCell<Vec<Slot>>>;

pub struct GuestWord {
    pub address: u64,
    offset: usize,
    storage: Rc<dyn CounterStorage>,
    free: FreeSlots,
}
impl Drop for GuestWord {
    fn drop(&mut self) {
        self.free
            .borrow_mut()
            .push((self.address, self.offset, self.storage.clone()));
    }
}
impl GuestWord {
    pub fn load(&self) -> u32 {
        self.storage.load(self.offset)
    }
    pub fn store(&self, value: u32) {
        self.storage.store(self.offset, value);
    }
    pub fn limit(&self) -> u32 {
        self.storage.load(self.offset + 4)
    }
    pub fn set_limit(&self, value: u32) {
        self.storage.store(self.offset + 4, value);
    }
}

#[derive(Default)]
pub struct GuestWordPool {
    slab: Option<(u64, Rc<dyn CounterStorage>)>,
    next: usize,
    free: FreeSlots,
}
impl GuestWordPool {
    pub fn allocate(&mut self, cpu: &mut dyn Guest, vm: &mut Vm) -> Option<GuestWord> {
        let mut vm32 = Vm32::new(vm, cpu);
        self.allocate_in(&mut vm32)
    }

    pub fn allocate_in(&mut self, vm: &mut dyn GuestVm) -> Option<GuestWord> {
        const SIZE: u32 = 65536;
        if let Some((address, offset, storage)) = self.free.borrow_mut().pop() {
            let word = GuestWord {
                address,
                offset,
                storage,
                free: self.free.clone(),
            };
            word.store(0);
            word.set_limit(0);
            return Some(word);
        }
        if self.slab.is_none() || self.next == SIZE as usize {
            let (address, storage) = vm.map_shared_counter_slab(SIZE).ok()?;
            self.slab = Some((address, storage));
            self.next = 0;
        }
        let (base, storage) = self.slab.as_ref()?;
        let counter = GuestWord {
            address: *base + self.next as u64,
            offset: self.next,
            storage: storage.clone(),
            free: self.free.clone(),
        };
        self.next += 8;
        Some(counter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clock, Machine, layout::PARK_ADDR};
    use adv_cpu::{
        JitCpu,
        backend::{GuestExt, Prot},
    };
    struct Empty;
    impl crate::Resolver for Empty {
        fn provides(&self, _: &str) -> bool {
            false
        }
        fn host_fn(&self, _: &str, _: &str) -> Option<crate::HostFn> {
            None
        }
    }
    // spec: PROC-MACH-8
    #[test]
    fn counter_alias_survives_guest_unmap_and_audio_markers_stay_context_local() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let a = m.spawn("audio", PARK_ADDR, &[], 65536).unwrap();
        let b = m.spawn("other", PARK_ADDR, &[], 65536).unwrap();
        let address = m.sys.context(a).audio_guest.as_ref().unwrap().address as u32;
        assert!(!m.sys.audio_called_after(a, 0));
        m.cpu.write_u32(address, 1).unwrap();
        assert!(m.sys.audio_called_after(a, u64::MAX));
        assert!(!m.sys.audio_called_after(b, 0));
        let first = m.sys.clock.now_us() + 10_000;
        let second = first + 10_000;
        m.sys.clock.advance_to(first);
        assert_eq!(m.sys.observe_audio_service(b), None);
        assert!(m.sys.audio_called_after(a, u64::MAX));
        assert_eq!(m.sys.observe_audio_service(a), Some(first));
        assert!(m.sys.audio_called_after(a, first - 1));
        assert!(!m.sys.audio_called_after(a, first));
        m.sys.clock.advance_to(second);
        assert_eq!(m.sys.observe_audio_service(a), Some(first));
        m.cpu.write_u32(address, 1).unwrap();
        assert_eq!(m.sys.observe_audio_service(a), Some(second));
        assert_eq!(m.sys.observe_audio_service(b), None);
        let word = m
            .sys
            .services
            .guest_words
            .allocate(&mut m.cpu, &mut m.sys.vm)
            .unwrap();
        word.store(123);
        let word_addr = word.address as u32;
        assert_eq!(m.cpu.read_u32(word_addr).unwrap(), 123);
        let base = word_addr & !65535;
        m.cpu.unmap(base, 65536).unwrap();
        word.store(456);
        assert_eq!(word.load(), 456);
        assert!(!m.cpu.accessible(word_addr, 4, Prot::READ));
    }

    // spec: PROC-MACH-8, PERS-SCOPE-4
    #[test]
    fn failed_counter_mapping_does_not_unmap_existing_cpu_storage() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        // The host's first reservation takes the top of the dynamic range.
        let base = crate::layout::DYN_END - crate::layout::GRANULE;
        m.cpu.map(base, 65536, Prot::RW).unwrap();
        m.cpu.write_u32(base, 0x12345678).unwrap();
        assert!(
            m.sys
                .services
                .guest_words
                .allocate(&mut m.cpu, &mut m.sys.vm)
                .is_none()
        );
        assert_eq!(m.cpu.read_u32(base).unwrap(), 0x12345678);
        assert_eq!(m.sys.vm.region(base), None);
    }

    // spec: PROC-MACH-8, PERS-SCOPE-4
    #[test]
    fn dead_counter_slots_are_zeroed_and_reused_without_growing_the_mapping() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let word = m
            .sys
            .services
            .guest_words
            .allocate(&mut m.cpu, &mut m.sys.vm)
            .unwrap();
        let address = word.address;
        word.store(123);
        word.set_limit(456);
        drop(word);
        let reused = m
            .sys
            .services
            .guest_words
            .allocate(&mut m.cpu, &mut m.sys.vm)
            .unwrap();
        assert_eq!(reused.address, address);
        assert_eq!((reused.load(), reused.limit()), (0, 0));
        assert_eq!(m.cpu.read_u32(address as u32).unwrap(), 0);
    }
}
