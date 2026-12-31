//! COM identity/reference rules from IUnknown's documented contract, with no
//! guest execution or native devices. Frontends keep vtables in guest memory.
use std::cell::Cell;
use std::rc::Rc;

use adv_abi::com::{Com, IUNKNOWN, QueryError};
use adv_machine::{Namespace, ObjectLimits, Objects};

const A: [u8; 16] = [1; 16];
const B: [u8; 16] = [2; 16];
const C: [u8; 16] = [3; 16];

#[test]
fn aggregated_interface_lookup_is_borrowed_even_at_reference_limit_and_seals_iids() {
    let mut objects = Objects::with_limits(ObjectLimits {
        references: 2,
        ..ObjectLimits::default()
    });
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert_eq!(
        com.resolve_interface::<u32>(&mut objects, 0x1000, A),
        Ok(0x1000)
    );
    assert_eq!(com.references(&objects, id), Some(1));
    assert_eq!(
        com.query::<u32>(&mut objects, 0x1000, A),
        Err(QueryError::ReferenceLimit)
    );
    assert!(!com.register_interface(&mut objects, id, B, 0x1000));
    assert_eq!(
        com.resolve_interface::<u32>(&mut objects, 0x1000, B),
        Err(QueryError::NoInterface)
    );
    assert_eq!(com.references(&objects, id), Some(1));
    assert!(
        com.release_identity(&mut objects, id)
            .unwrap()
            .destroyed
            .is_some()
    );
    assert_eq!(
        com.resolve_interface::<u32>(&mut objects, 0x1000, A),
        Err(QueryError::InvalidObject)
    );
    assert_eq!(objects.object_count(), 0);
}

#[test]
fn bindings_keep_zero_public_reference_identity_and_getters_can_retain_it_again() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(com.retain_internal(&mut objects, id));
    assert_eq!(com.references(&objects, id), Some(1));
    assert_eq!(objects.strong_count(id), Some(3));
    let release = com.release_identity(&mut objects, id).unwrap();
    assert_eq!(release.references, 0);
    assert!(release.destroyed.is_none());
    assert_eq!(com.get::<u32>(&objects, 0x1000), Some(&7));
    assert!(com.release_identity(&mut objects, id).is_none());
    assert_eq!(com.query::<u32>(&mut objects, 0x1000, A), Ok(0x1000));
    assert_eq!(com.references(&objects, id), Some(1));
    assert!(com.release_internal(&mut objects, id).unwrap().is_none());
    assert!(com.release_internal(&mut objects, id).is_none());
    assert_eq!(com.references(&objects, id), Some(1));
    assert!(
        com.release_identity(&mut objects, id)
            .unwrap()
            .destroyed
            .is_some()
    );
    assert_eq!(objects.object_count(), 0);
}

#[test]
fn last_binding_releases_zero_public_reference_payload_and_all_aliases_once() {
    let drops = Rc::new(Cell::new(0));
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com
        .create(&mut objects, 0x1000, A, Payload(drops.clone()))
        .unwrap();
    assert!(com.register_interface(&mut objects, id, B, 0x2000));
    assert!(com.retain_internal(&mut objects, id));
    assert!(com.retain_internal(&mut objects, id));
    assert_eq!(
        com.release_identity(&mut objects, id).unwrap().references,
        0
    );
    assert!(com.release_internal(&mut objects, id).unwrap().is_none());
    let destroyed = com.release_internal(&mut objects, id).unwrap().unwrap();
    assert_eq!(destroyed.interfaces, vec![0x1000, 0x2000]);
    assert_eq!(objects.object_count(), 0);
    assert_eq!(objects.alias_count(com.namespace()), 0);
    assert_eq!(drops.get(), 0);
    drop(destroyed);
    assert_eq!(drops.get(), 1);
}

#[test]
fn internal_ownership_refuses_limits_and_foreign_identities_transactionally() {
    let mut objects = Objects::with_limits(ObjectLimits {
        references: 2,
        ..ObjectLimits::default()
    });
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(!com.retain_internal(&mut objects, id));
    assert_eq!(com.references(&objects, id), Some(1));
    assert_eq!(objects.strong_count(id), Some(2));
    assert!(com.release_internal(&mut objects, id).is_none());
    let other = Com::new(&mut objects).unwrap();
    assert!(!other.retain_internal(&mut objects, id));
    assert!(other.release_internal(&mut objects, id).is_none());
    assert!(
        com.release_identity(&mut objects, id)
            .unwrap()
            .destroyed
            .is_some()
    );
}

struct Payload(Rc<Cell<u32>>);
impl Drop for Payload {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn multiple_interfaces_have_one_canonical_iunknown_and_one_payload() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(com.register_interface(&mut objects, id, B, 0x2000));
    assert_eq!(com.references(&objects, id), Some(1));
    assert_eq!(
        objects.strong_count(id),
        Some(3),
        "two internal aliases plus one client owner"
    );
    assert_eq!(objects.object_count(), 1);
    assert_eq!(com.query::<u32>(&mut objects, 0x2000, A), Ok(0x1000));
    assert_eq!(com.query::<u32>(&mut objects, 0x1000, B), Ok(0x2000));
    assert_eq!(com.query::<u32>(&mut objects, 0x2000, B), Ok(0x2000));
    assert_eq!(com.query::<u32>(&mut objects, 0x1000, IUNKNOWN), Ok(0x1000));
    assert_eq!(com.query::<u32>(&mut objects, 0x2000, IUNKNOWN), Ok(0x1000));
    assert_eq!(com.references(&objects, id), Some(6));
    assert_eq!(
        com.identity::<u32>(&objects, 0x1000),
        com.identity::<u32>(&objects, 0x2000)
    );
    assert_eq!(
        com.query::<u32>(&mut objects, 0x2000, C),
        Err(QueryError::NoInterface)
    );
    assert_eq!(com.references(&objects, id), Some(6));
    for count in (1..=5).rev() {
        let released = com.release::<u32>(&mut objects, 0x2000).unwrap();
        assert_eq!(released.references, count);
        assert!(released.destroyed.is_none());
        assert_eq!(com.get::<u32>(&objects, 0x2000), Some(&7));
    }
    let last = com.release::<u32>(&mut objects, 0x2000).unwrap();
    assert_eq!(last.references, 0);
    let destroyed = last.destroyed.unwrap();
    assert_eq!(destroyed.value, 7);
    assert_eq!(destroyed.interfaces, vec![0x1000, 0x2000]);
    assert_eq!(objects.alias_count(com.namespace()), 0);
    assert_eq!(objects.object_count(), 0);
    assert!(com.add_ref::<u32>(&mut objects, 0x1000).is_none());
    assert!(com.release::<u32>(&mut objects, 0x2000).is_none());
    assert!(com.get_identity(&objects, id).is_none());
}

#[test]
fn shared_interface_pointers_do_not_add_internal_references() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(com.register_interface(&mut objects, id, B, 0x1000));
    assert_eq!(objects.alias_count(com.namespace()), 1);
    assert_eq!(objects.strong_count(id), Some(2));
    assert_eq!(com.query::<u32>(&mut objects, 0x1000, B), Ok(0x1000));
    assert_eq!(
        com.release_identity(&mut objects, id).unwrap().references,
        1
    );
    let last = com
        .release_identity(&mut objects, id)
        .unwrap()
        .destroyed
        .unwrap();
    assert_eq!(last.interfaces, vec![0x1000]);
}

#[test]
fn interface_set_is_static_after_first_query_even_a_failed_query() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert_eq!(
        com.query::<u32>(&mut objects, 0x1000, B),
        Err(QueryError::NoInterface)
    );
    assert!(!com.register_interface(&mut objects, id, B, 0x2000));
    assert!(!com.register_interface(&mut objects, id, IUNKNOWN, 0x2000));
    assert!(com.register_interface(&mut objects, id, A, 0x1000));
    assert_eq!(com.references(&objects, id), Some(1));
}

#[test]
fn invalid_collision_and_exhaustion_drop_unpublished_payloads_once() {
    let drops = Rc::new(Cell::new(0));
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    assert!(
        com.create(&mut objects, 0, A, Payload(drops.clone()))
            .is_none()
    );
    assert!(
        com.create(&mut objects, 3, A, Payload(drops.clone()))
            .is_none()
    );
    let id = com
        .create(&mut objects, 0x1000, A, Payload(drops.clone()))
        .unwrap();
    assert!(
        com.create(&mut objects, 0x1000, A, Payload(drops.clone()))
            .is_none()
    );
    assert_eq!(objects.object_count(), 1);
    assert_eq!(drops.get(), 3);
    let last = com
        .release_identity(&mut objects, id)
        .unwrap()
        .destroyed
        .unwrap();
    assert_eq!(drops.get(), 3);
    drop(last);
    assert_eq!(drops.get(), 4);

    let mut objects = Objects::with_limits(ObjectLimits {
        references: 1,
        ..ObjectLimits::default()
    });
    let com = Com::new(&mut objects).unwrap();
    assert!(
        com.create(&mut objects, 0x1000, A, Payload(drops.clone()))
            .is_none()
    );
    assert_eq!(objects.object_count(), 0);
    assert_eq!(objects.alias_count(com.namespace()), 0);
    assert_eq!(drops.get(), 5);
}

#[test]
fn query_and_add_ref_refuse_exhausted_limits_without_returning_success() {
    let mut objects = Objects::with_limits(ObjectLimits {
        references: 3,
        ..ObjectLimits::default()
    });
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(com.register_interface(&mut objects, id, B, 0x2000));
    assert_eq!(com.references(&objects, id), Some(1));
    assert!(com.add_ref::<u32>(&mut objects, 0x1000).is_none());
    assert_eq!(
        com.query::<u32>(&mut objects, 0x2000, A),
        Err(QueryError::ReferenceLimit)
    );
    assert_eq!(com.references(&objects, id), Some(1));
    assert_eq!(
        com.release_identity(&mut objects, id).unwrap().references,
        0
    );
    assert_eq!(objects.object_count(), 0);
}

#[test]
fn namespace_type_and_process_boundaries_are_enforced() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let other = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x104, A, 7_u32).unwrap();
    let kernel = objects.insert_host(9_u32);
    assert_eq!(kernel, 0x104);
    assert!(objects.close(0x104).is_some());
    assert_eq!(com.get::<u32>(&objects, 0x104), Some(&7));
    assert!(com.get::<String>(&objects, 0x104).is_none());
    assert!(com.add_ref::<String>(&mut objects, 0x104).is_none());
    assert!(other.get::<u32>(&objects, 0x104).is_none());
    assert!(other.release_identity(&mut objects, id).is_none());
    let mut foreign = Objects::default();
    assert!(com.add_ref_identity(&mut foreign, id).is_none());
    assert!(com.create(&mut foreign, 0x104, A, 10_u32).is_none());
    assert_eq!(foreign.object_count(), 0);
    assert_eq!(objects.alias_count(Namespace::DEFAULT), 0);
    assert_eq!(com.references(&objects, id), Some(1));
}

#[test]
fn closing_an_interface_alias_outside_com_is_detected_before_partial_release() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    com.register_interface(&mut objects, id, B, 0x2000);
    com.add_ref_identity(&mut objects, id).unwrap();
    objects.close_alias(com.namespace(), 0x2000).unwrap();
    let count = objects.strong_count(id);
    assert!(com.release_identity(&mut objects, id).is_none());
    assert_eq!(objects.strong_count(id), count);
}

#[test]
fn process_exit_drops_live_com_payloads_once_with_outstanding_references() {
    let drops = Rc::new(Cell::new(0));
    {
        let mut objects = Objects::default();
        let com = Com::new(&mut objects).unwrap();
        let id = com
            .create(&mut objects, 0x1000, A, Payload(drops.clone()))
            .unwrap();
        com.register_interface(&mut objects, id, B, 0x2000);
        com.add_ref_identity(&mut objects, id).unwrap();
        com.query::<Payload>(&mut objects, 0x2000, IUNKNOWN)
            .unwrap();
        assert_eq!(drops.get(), 0);
    }
    assert_eq!(drops.get(), 1);
}

// spec: PERS-SCOPE-13
#[test]
fn separately_counted_interfaces_keep_their_own_counts_and_share_one_lifetime() {
    let mut objects = Objects::default();
    let com = Com::new(&mut objects).unwrap();
    let id = com.create(&mut objects, 0x1000, A, 7_u32).unwrap();
    assert!(com.register_interface(&mut objects, id, B, 0x1000));
    assert!(com.register_separate(&mut objects, id, IUNKNOWN, 0x2000));
    assert!(com.register_separate(&mut objects, id, C, 0x3000));
    assert!(!com.register_separate(&mut objects, id, C, 0x1000));
    // IUnknown now names its own pointer, counted apart from A and B.
    assert_eq!(com.query::<u32>(&mut objects, 0x1000, IUNKNOWN), Ok(0x2000));
    assert_eq!(com.add_ref::<u32>(&mut objects, 0x2000), Some(2));
    assert_eq!(com.add_ref::<u32>(&mut objects, 0x1000), Some(2));
    assert_eq!(com.query::<u32>(&mut objects, 0x2000, C), Ok(0x3000));
    assert_eq!(com.query::<u32>(&mut objects, 0x3000, B), Ok(0x1000));
    assert_eq!(com.references(&objects, id), Some(6));
    for (pointer, counts) in [(0x1000, &[2, 1, 0][..]), (0x2000, &[1, 0])] {
        for &expected in counts {
            let released = com.release::<u32>(&mut objects, pointer).unwrap();
            assert_eq!(released.references, expected);
            assert!(released.destroyed.is_none());
        }
    }
    // A count at zero does not release another interface's references.
    assert!(com.release::<u32>(&mut objects, 0x1000).is_none());
    let last = com.release::<u32>(&mut objects, 0x3000).unwrap();
    assert_eq!(last.references, 0);
    let destroyed = last.destroyed.unwrap();
    assert_eq!(destroyed.interfaces, vec![0x1000, 0x2000, 0x3000]);
    assert_eq!(objects.object_count(), 0);
}

mod interface_headers {
    //! Guest counters publish their address after a vtable pointer of the
    //! process's width, without disturbing what surrounds it.
    use adv_abi::com::{Com, Header64, InterfaceLayout};
    use adv_abi::guest::GuestPtr64;
    use adv_abi::{Env, Registry};
    use adv_cpu::JitCpu;
    use adv_cpu::amd64::{GuestAddressSpace, MemoryError, Permissions};
    use adv_cpu::backend::{Guest, GuestExt, Prot};
    use adv_machine::{Clock, Machine, layout::PARK_ADDR};

    use super::{A, B, C};

    const DATA: u32 = 0x410000;
    const PAGE: u32 = 0x1000;
    const FILL: u8 = 0xa5;
    /// A vtable above 4 GiB, whose upper half a counter at offset 4 would overwrite.
    const VTABLE: u64 = 0x7ff6_1234_0000_8000;
    const LAYOUTS: [InterfaceLayout; 2] = [InterfaceLayout::Win32, InterfaceLayout::Win64];

    fn machine() -> Machine<JitCpu> {
        let cpu = JitCpu::new(PARK_ADDR, false).unwrap();
        let mut machine = Machine::new(cpu, Registry::default(), Clock::virtual_time()).unwrap();
        machine.cpu.map(DATA, PAGE, Prot::RW).unwrap();
        machine.cpu.write(DATA, &[FILL; PAGE as usize]).unwrap();
        machine.sys.current = machine.spawn("com", PARK_ADDR, &[], 65536).unwrap();
        machine
    }
    fn env(machine: &mut Machine<JitCpu>) -> Env<'_> {
        Env {
            context: machine.sys.current,
            cpu: &mut machine.cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            thunk: 0,
        }
    }
    /// A guest pointer field of the layout's width.
    fn pointer(machine: &Machine<JitCpu>, layout: InterfaceLayout, at: u32) -> u64 {
        let mut bytes = [0; 8];
        let size = layout.pointer_size() as usize;
        machine.cpu.read(at, &mut bytes[..size]).unwrap();
        u64::from_le_bytes(bytes)
    }
    fn vtable(layout: InterfaceLayout) -> u64 {
        match layout {
            InterfaceLayout::Win32 => u64::from(VTABLE as u32),
            InterfaceLayout::Win64 => VTABLE,
        }
    }
    fn interface(machine: &mut Machine<JitCpu>, layout: InterfaceLayout, at: u32) -> u32 {
        let size = layout.pointer_size() as usize;
        let mut header = vtable(layout).to_le_bytes()[..size].to_vec();
        header.resize(layout.header_size() as usize, 0);
        machine.cpu.write(at, &header).unwrap();
        at
    }

    #[test]
    fn layouts_give_field_and_slot_offsets_of_each_width() {
        let [win32, win64] = LAYOUTS;
        assert_eq!((win32.counter_offset(), win32.header_size()), (4, 8));
        assert_eq!((win64.counter_offset(), win64.header_size()), (8, 16));
        // IUnknown's three methods, then the first of a derived interface.
        assert_eq!([0, 1, 2, 3].map(|n| win32.slot_offset(n)), [0, 4, 8, 12]);
        assert_eq!([0, 1, 2, 3].map(|n| win64.slot_offset(n)), [0, 8, 16, 24]);
        assert_eq!(win64.slot_offset(u16::MAX), 0x7fff8);
        assert_eq!(InterfaceLayout::default(), win32);
    }

    // spec: PROC-MACH-8
    #[test]
    fn counters_follow_the_whole_vtable_pointer_in_every_header() {
        for layout in LAYOUTS {
            let mut m = machine();
            let com = Com::new(&mut m.sys.objects).unwrap();
            let size = layout.header_size();
            let [first, second, separate] =
                [0, 1, 2].map(|i| interface(&mut m, layout, DATA + i * size));
            let objects = &mut m.sys.objects;
            let id = com
                .create_with_layout(objects, layout, first.into(), A, 7u32)
                .unwrap();
            assert!(com.register_interface(objects, id, B, second.into()));
            assert!(com.register_separate(objects, id, C, separate.into()));
            assert!(com.enable_guest(&mut env(&mut m), id));

            for at in [first, second, separate] {
                assert_eq!(pointer(&m, layout, at), vtable(layout), "{layout:?}");
            }
            let counter = |m: &_, at| pointer(m, layout, at + layout.counter_offset());
            let shared = counter(&m, first);
            assert_eq!(counter(&m, second), shared);
            assert_ne!(counter(&m, separate), shared);
            assert!(shared != 0 && shared <= u64::from(u32::MAX));
            assert_eq!(m.cpu.read_u32(DATA + 3 * size).unwrap(), 0xa5a5_a5a5);

            // The guest counts through the published address.
            let shared = shared as u32;
            assert_eq!(m.cpu.read_u32(shared).unwrap(), 1);
            m.cpu.write_u32(shared, 2).unwrap();
            assert_eq!(
                com.release::<u32>(&mut m.sys.objects, second.into())
                    .unwrap()
                    .references,
                1
            );
            assert_eq!(
                com.add_ref::<u32>(&mut m.sys.objects, separate.into()),
                Some(1)
            );
            assert_eq!(m.cpu.read_u32(shared).unwrap(), 1);
        }
    }

    #[test]
    fn null_interfaces_and_null_vtables_have_no_methods() {
        const OBJECT: u64 = 0x7ff6_1234_8000;
        /// Slot 8192 of a table at null.
        const LOW: u64 = 0x10000;
        let mut space = GuestAddressSpace::new(3);
        let access = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        for page in [0, LOW, OBJECT] {
            space.map_zeroed(page, u64::from(PAGE), access).unwrap();
        }
        space.write(LOW, &VTABLE.to_le_bytes()).unwrap();
        // Page 0 holds a pointer to that page, as if null were an interface.
        space.write(0, &LOW.to_le_bytes()).unwrap();

        let null = GuestPtr64::<Header64>::default();
        assert_eq!(null.method(&space, 0), Err(MemoryError::Unmapped(0)));
        let object = GuestPtr64::<Header64>::new(OBJECT);
        for slot in [0, 1, 8192] {
            assert_eq!(object.method(&space, slot), Err(MemoryError::Unmapped(0)));
        }
        // The same entry is reachable through a table that is there.
        space.write(OBJECT, &LOW.to_le_bytes()).unwrap();
        assert_eq!(object.method(&space, 0), Ok(VTABLE));
    }

    // spec: PERS-SCOPE-4
    #[test]
    fn a_header_without_a_writable_counter_field_publishes_nothing() {
        // The last eight bytes of the page hold a 32-bit header, but only the
        // vtable pointer of a 64-bit one.
        for (layout, enabled) in LAYOUTS.into_iter().zip([true, false]) {
            let mut m = machine();
            let com = Com::new(&mut m.sys.objects).unwrap();
            let first = interface(&mut m, layout, DATA);
            let last = DATA + PAGE - 8;
            m.cpu.write(last, &VTABLE.to_le_bytes()).unwrap();
            let id = com
                .create_with_layout(&mut m.sys.objects, layout, first.into(), A, 7u32)
                .unwrap();
            assert!(com.register_interface(&mut m.sys.objects, id, B, last.into()));
            assert_eq!(com.enable_guest(&mut env(&mut m), id), enabled);
            let field = pointer(&m, layout, first + layout.counter_offset());
            assert_eq!(field != 0, enabled);
            assert_eq!(pointer(&m, layout, last), vtable(layout));
        }
    }

    // spec: PROC-MACH-8
    #[test]
    fn aliased_interfaces_share_their_parents_counter_at_each_width() {
        for layout in LAYOUTS {
            let mut m = machine();
            let com = Com::new(&mut m.sys.objects).unwrap();
            let parent_at = interface(&mut m, layout, DATA);
            let child_at = interface(&mut m, layout, DATA + layout.header_size());
            let parent = com
                .create_with_layout(&mut m.sys.objects, layout, parent_at.into(), A, 1u32)
                .unwrap();
            let child = com
                .create_with_layout(&mut m.sys.objects, layout, child_at.into(), B, 2u32)
                .unwrap();
            assert!(com.enable_guest(&mut env(&mut m), parent));
            com.alias_guest(&mut env(&mut m), child, parent);
            let counter = |at| pointer(&m, layout, at + layout.counter_offset());
            assert_ne!(counter(parent_at), 0);
            assert_eq!(counter(child_at), counter(parent_at));
            assert_eq!(pointer(&m, layout, child_at), vtable(layout));
        }
    }

    #[test]
    fn interfaces_must_be_aligned_for_their_vtable_pointer() {
        for (layout, accepted) in LAYOUTS.into_iter().zip([true, false]) {
            let mut objects = adv_machine::Objects::default();
            let com = Com::new(&mut objects).unwrap();
            let id = com
                .create_with_layout(&mut objects, layout, 0x1000, A, 7u32)
                .unwrap();
            assert_eq!(
                com.register_interface(&mut objects, id, B, 0x2004),
                accepted
            );
            assert_eq!(
                com.create_with_layout(&mut objects, layout, 0x3004, A, 8u32)
                    .is_some(),
                accepted
            );
            assert!(
                com.create_with_layout(&mut objects, layout, 0x4002, A, 9u32)
                    .is_none()
            );
        }
    }

    #[test]
    fn headers_must_fit_their_architecture_address_space() {
        for (layout, last) in LAYOUTS.into_iter().zip([0xffff_fff8u64, u64::MAX - 15]) {
            let mut objects = adv_machine::Objects::default();
            let com = Com::new(&mut objects).unwrap();
            let past = last + u64::from(layout.pointer_size());
            let created = com.create_with_layout(&mut objects, layout, past, A, 7u32);
            assert!(created.is_none(), "{layout:?}");
            let id = com
                .create_with_layout(&mut objects, layout, last, A, 7u32)
                .unwrap();
            assert!(!com.register_interface(&mut objects, id, B, past));
            assert!(!com.register_separate(&mut objects, id, C, past));
            assert_eq!(com.identity::<u32>(&objects, past), None);
        }
        // Win64 headers above 4 GiB are admitted directly.
        let mut objects = adv_machine::Objects::default();
        let com = Com::new(&mut objects).unwrap();
        let high = 0x1_0000_2000u64;
        let id = com
            .create_with_layout(&mut objects, InterfaceLayout::Win64, high, A, 9u32)
            .unwrap();
        assert_eq!(com.canonical(&objects, id), Some(high));
        assert_eq!(com.get::<u32>(&objects, high), Some(&9));
    }

    #[test]
    fn wide_headers_have_a_key_only_when_the_object_table_admits_them() {
        for (address, key32, key64) in [
            (0x1000, Some(0x1000), Some(0x1000)),
            (0xffff_fff0, Some(0xffff_fff0), Some(0xffff_fff0)),
            (0, None, None),
            (0x1004, None, None),
            (0xffff_fff8, None, Some(0xffff_fff8)),
            // The low half of an address is not its 32-bit key, while key64 admits it.
            (0x1_0000_1000, None, Some(0x1_0000_1000)),
            (u64::MAX - 7, None, None),
        ] {
            let interface = GuestPtr64::<Header64>::new(address);
            assert_eq!(interface.key(), key32, "{address:#x}");
            assert_eq!(interface.key64(), key64, "{address:#x}");
            if let Some(key) = key64 {
                let mut objects = adv_machine::Objects::default();
                let com = Com::new(&mut objects).unwrap();
                let layout = InterfaceLayout::Win64;
                assert!(
                    com.create_with_layout(&mut objects, layout, key, A, 7u32)
                        .is_some()
                );
            }
        }
    }

    #[test]
    fn wide_methods_resolve_through_the_whole_vtable_pointer() {
        const HEAP: u64 = 0x1_4000_0000;
        const TABLE: u64 = 0x7ff6_1234_8000;
        let mut space = GuestAddressSpace::new(8);
        let access = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        for page in [HEAP, TABLE] {
            space.map_zeroed(page, u64::from(PAGE), access).unwrap();
        }
        let interface = GuestPtr64::<Header64>::new(HEAP + 0x20);
        let header = Header64 {
            vtable: GuestPtr64::new(TABLE),
            counter: GuestPtr64::new(0x5000),
        };
        interface.write(&mut space, header).unwrap();
        assert_eq!(interface.read(&space), Ok(header));
        for slot in [0, 2, 511] {
            let method = 0x7ff6_4321_0000 | u64::from(slot);
            let layout = InterfaceLayout::Win64;
            GuestPtr64::new(TABLE + u64::from(layout.slot_offset(slot)))
                .write(&mut space, method)
                .unwrap();
            assert_eq!(interface.method(&space, slot), Ok(method));
        }
        let past = TABLE + u64::from(PAGE);
        assert_eq!(
            interface.method(&space, 512),
            Err(MemoryError::Unmapped(past))
        );
        let null = GuestPtr64::<Header64>::default();
        assert_eq!(null.method(&space, 0), Err(MemoryError::Unmapped(0)));
        let wrapping = Header64 {
            vtable: GuestPtr64::new(u64::MAX - 7),
            ..header
        };
        interface.write(&mut space, wrapping).unwrap();
        assert_eq!(
            interface.method(&space, 1),
            Err(MemoryError::AddressOverflow)
        );
    }

    #[cfg(unix)]
    #[test]
    fn pure64_com_guest_counters_live_above_4_gib_without_win32_machine() {
        use adv_cpu::GuestMemExt;
        use adv_machine::{Clock, GuestVm, Services, amd64::Vm64};

        let mut vm = Vm64::new(GuestAddressSpace::new(64));
        let mut services = Services::new(Clock::virtual_time());
        let com = Com::new(&mut services.objects).unwrap();

        let header = vm.alloc_storage(16, 8).unwrap();
        assert!(header >> 32 != 0);
        vm.mem_mut().write_u64(header, VTABLE).unwrap();

        let id = com
            .create_with_layout(
                &mut services.objects,
                InterfaceLayout::Win64,
                header,
                A,
                77u32,
            )
            .unwrap();
        assert!(com.enable_guest_in(&mut vm, &mut services, id));

        let counter_addr = vm.mem().read_u64(header + 8).unwrap();
        assert!(counter_addr >> 32 != 0);
        assert_eq!(vm.mem().read_u32(counter_addr).unwrap(), 1);
        vm.mem_mut().write_u32(counter_addr, 3).unwrap();
        assert_eq!(com.references(&services.objects, id), Some(3));
        assert_eq!(
            com.release::<u32>(&mut services.objects, header)
                .unwrap()
                .references,
            2
        );
        assert_eq!(vm.mem().read_u32(counter_addr).unwrap(), 2);
    }
}
