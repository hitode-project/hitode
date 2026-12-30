use super::*;

// spec: NT-SYS-2
#[test]
fn sparse_reservations_preserve_recommits_and_release_holes() {
    let mut vm = Vm64::new(SparseMemory::new(3));
    let base = GuestVa(1 << 32);
    let size = 1 << 35;
    vm.reserve(Placement::Fixed(base), size).unwrap();
    assert!(vm.reserve(Placement::Fixed(base), PAGE).is_err());
    assert_ne!(vm.reserve(Placement::Hint(base), PAGE).unwrap(), base);
    assert!(vm.reserve(Placement::TopDown, PAGE).unwrap() > base);
    let middle = GuestVa(base.0 + PAGE);
    vm.commit(middle, PAGE, RW).unwrap();
    vm.memory.write(middle.0, &[7]).unwrap();
    assert_eq!(vm.commit(base, PAGE * 4, RW), Err(MemoryError::PageLimit));
    assert!(vm.memory.page_permissions(base.0).is_none());
    vm.commit(base, PAGE * 3, RX).unwrap();
    assert!(vm.memory.write(middle.0, &[0]).is_err());
    vm.guard(middle).unwrap();
    let mut byte = [0];
    assert!(vm.memory.read(middle.0, &mut byte).is_err());
    assert!(vm.take_guard(middle).unwrap());
    assert!(!vm.take_guard(middle).unwrap());
    vm.memory.read(middle.0, &mut byte).unwrap();
    assert_eq!(byte, [7]);
    vm.decommit(middle, PAGE).unwrap();
    vm.commit(middle, PAGE, RW).unwrap();
    vm.memory.read(middle.0, &mut byte).unwrap();
    assert_eq!(byte, [0]);
    vm.unmap(base).unwrap();
    vm.reserve(Placement::Fixed(base), size).unwrap();
    assert!(vm.memory.page_permissions(middle.0).is_none());
}

#[test]
fn ms_thunk_returns_to_syscall_above_four_gib() {
    let mut m = Machine64::new(8);
    let thunk = m.vm.install_thunks(&[42]).unwrap();
    let stack = Stack64::new(&mut m.vm, 0x10000, 4096).unwrap();
    let code = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    m.vm.memory
        .write(code.0, &[0xff, 0xd0, 0x0f, 5, 0xcc])
        .unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    m.state.rip = code.0;
    m.state.regs[0] = thunk.0;
    m.state.regs[1] = stack.top.0;
    m.state.regs[RSP] = stack.top.0 - 48;
    m.vm.memory
        .write(stack.top.0 - 16, &thunk.0.to_le_bytes())
        .unwrap();
    assert_eq!(m.run(3), Stop64::HostCall(42));
    assert_eq!(m.argument(0), Ok(stack.top.0));
    assert_eq!(m.argument(4), Ok(thunk.0));
    m.state.regs[0] = 37;
    assert_eq!(m.run(2), Stop64::Syscall(37));
    assert_eq!(m.state.regs[1], code.0 + 4);
    assert_eq!(m.run(1), Stop64::Breakpoint);
}

#[test]
fn thunk_registration_ends_with_its_backing_page() {
    let mut m = Machine64::new(1);
    let at = m.vm.install_thunks(&[17]).unwrap();
    m.vm.unmap(at).unwrap();
    m.vm.allocate(Placement::Fixed(at), PAGE).unwrap();
    m.vm.memory.write(at.0, &[0xcc, 0xc3]).unwrap();
    m.vm.protect(at, PAGE, RX).unwrap();
    m.state.rip = at.0;
    assert_eq!(m.run(1), Stop64::Breakpoint);
}

// spec: NT-PROC-2
#[test]
fn rejected_switch_keeps_both_architectures_and_dispatch_stacks() {
    let mut m = Machine64::new(1);
    m.state.fs_base = 0x1_0000_0040;
    m.state.gs_base = 0x2_0000_0000;
    m.state.xmm[15] = [9; 16];
    let mut next = m.capture(vec![11, 12]);
    next.state.abi = adv_cpu::GuestAbi::SysV64;
    next.state.regs[15] = 32;
    next.state.gs_base = GuestVa(1 << 47);
    let mut active = vec![1];
    let before = m.state.clone();
    let parked = next.state.clone();
    assert!(m.switch(&mut active, &mut next).is_err());
    assert_eq!((&m.state, &next.state), (&before, &parked));
    assert_eq!(active, [1]);
    assert_eq!(next.thread, [11, 12]);
    next.state.gs_base = GuestVa(0x3_0000_0000);
    let mut other = Machine64::new(1);
    assert_eq!(
        other.switch(&mut active, &mut next),
        Err(SwitchError::AddressSpace)
    );
    m.switch(&mut active, &mut next).unwrap();
    assert_eq!(active, [11, 12]);
    assert_eq!(m.state.regs[15], 32);
    assert_eq!(m.abi, adv_cpu::GuestAbi::SysV64);
    m.switch(&mut active, &mut next).unwrap();
    assert_eq!(m.state, before);
    assert_eq!(active, [1]);
}

// spec: A64-AMD64-2, A64-MEM-11
#[cfg(unix)]
#[test]
fn shared_guest_stores_reach_the_device_until_unmap() {
    let at = GuestVa(1 << 32);
    let mut m = Machine64::with_aperture(3, at, GRANULE as usize).unwrap();
    let shared = m.vm.map_shared(at, 2 * PAGE, RW).unwrap();
    let code = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    // inc dword ptr [rcx] across the page boundary, then break.
    m.vm.memory.write(code.0, &[0xff, 0x01, 0xcc]).unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    let offset = PAGE - 2;
    let value = at.0 + offset;
    m.vm.memory.write(value, &0xffffu32.to_le_bytes()).unwrap();
    assert_eq!(shared.read_alias.load_u8(offset as usize), 0xff);
    m.state.regs[1] = value;
    m.state.rip = code.0;
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    let mut bytes = [0; 4];
    shared.read_alias.copy_into(offset as usize, &mut bytes);
    assert_eq!(u32::from_le_bytes(bytes), 0x10000);
    m.vm.unmap(at).unwrap();
    assert!(matches!(
        m.vm.memory.read(value, &mut bytes),
        Err(MemoryError::Unmapped(_))
    ));
    m.vm.allocate(Placement::Fixed(at), 2 * PAGE).unwrap();
    m.vm.memory.write(value, &[0; 4]).unwrap();
    drop(m);
    assert_eq!(shared.read_alias.load_u8(PAGE as usize), 1);
}

// spec: NT-SYS-1, EXEC-CORE-6
#[cfg(unix)]
#[test]
fn shared_provider_rolls_back_partial_maps_and_retains_the_device_alias() {
    use adv_sync::shared::SharedReadView;
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };

    struct Samples(AtomicU8);
    impl SharedReadView for Samples {
        fn len(&self) -> usize {
            GRANULE as usize
        }
        fn load_u8(&self, i: usize) -> u8 {
            if i == 0 {
                self.0.load(Ordering::Relaxed)
            } else {
                0
            }
        }
    }

    let at = GuestVa(USER_END - GRANULE);
    let mut m = Machine64::with_aperture(16, at, GRANULE as usize).unwrap();
    let error =
        m.vm.map_shared_with(at, GRANULE, RW, |memory, start, len, perm| {
            memory.map_zeroed(start + len - PAGE, PAGE, perm)?;
            Err(MemoryError::HostMapping)
        });
    assert!(matches!(error, Err(MemoryError::HostMapping)));
    assert_eq!(m.vm.reservation_count(), 0);
    assert!(m.vm.memory.page_permissions(USER_END - PAGE).is_none());
    for (base, len) in [
        (at, GRANULE + PAGE),
        (at, PAGE + 1),
        (GuestVa(at.0 + 1), PAGE),
    ] {
        assert!(
            m.vm.map_shared_with(base, len, RW, |_, _, _, _| unreachable!())
                .is_err()
        );
    }
    let thunk = m.vm.install_thunks(&[9]).unwrap();
    assert_eq!(thunk, at);
    m.state.rip = at.0;
    assert_eq!(m.run_until_exit(), Stop64::HostCall(9));
    assert!(
        m.vm.map_shared_with(at, GRANULE, RW, |_, _, _, _| unreachable!())
            .is_err()
    );
    m.vm.unmap(at).unwrap();

    let samples = Arc::new(Samples(AtomicU8::new(0)));
    let shared =
        m.vm.map_shared_with(at, GRANULE, RW, |memory, start, len, perm| {
            memory.map_zeroed(start, len, perm)?;
            Ok(samples.clone())
        })
        .unwrap();
    samples.0.store(42, Ordering::Relaxed);
    assert_eq!(shared.read_alias.load_u8(0), 42);
    m.vm.memory.write(at.0, &[0xcc]).unwrap();
    m.vm.protect(at, PAGE, RX).unwrap();
    assert!(m.vm.memory.write(at.0, &[0x90]).is_err());
    m.state.rip = at.0;
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    let generation = m.vm.memory.code_generation();
    m.vm.protect(at, PAGE, RW).unwrap();
    m.vm.memory.write(at.0, &[0x90, 0xcc]).unwrap();
    assert_ne!(generation, m.vm.memory.code_generation());
    m.vm.protect(at, PAGE, RX).unwrap();
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, at.0 + 1);
    let generation = m.vm.memory.code_generation();
    m.vm.unmap(shared.guest_base).unwrap();
    assert_ne!(generation, m.vm.memory.code_generation());
    assert_eq!(m.vm.reservation_count(), 0);
    drop(samples);
    m.vm.allocate(Placement::Fixed(at), PAGE).unwrap();
    m.vm.memory.write(at.0, &[99]).unwrap();
    assert_eq!(shared.read_alias.load_u8(0), 42);
}

// spec: NT-SYS-2
#[test]
fn guard_growth_keeps_the_last_live_page_at_capacity() {
    let mut vm = Vm64::new(SparseMemory::new(4));
    let mut stack = Stack64::new(&mut vm, GRANULE, PAGE).unwrap();
    for _ in 0..2 {
        let old_guard = GuestVa(stack.limit.0 - PAGE);
        assert!(vm.is_guard(old_guard));
        stack.grow(&mut vm, old_guard).unwrap();
        vm.memory.write(old_guard.0, &[37]).unwrap();
    }
    let limit = stack.limit;
    let guard = GuestVa(limit.0 - PAGE);
    assert_eq!(stack.grow(&mut vm, guard), Err(MemoryError::PageLimit));
    assert_eq!(stack.limit, limit);
    assert!(vm.is_guard(guard));
    assert!(vm.memory.page_permissions(guard.0 - PAGE).is_none());
    let mut value = [0];
    vm.memory.read(limit.0, &mut value).unwrap();
    assert_eq!(value, [37]);
}

#[test]
fn step_limit_also_honors_the_backend_deadline() {
    use std::time::Duration;
    let mut machine = Machine64::new(1);
    let code = machine.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    machine.vm.memory.write(code.0, &[0x90, 0xcc]).unwrap();
    machine.vm.protect(code, PAGE, RX).unwrap();
    machine.state.rip = code.0;
    machine.cpu.set_execution_budget(Some(Duration::ZERO));
    assert_eq!(machine.run(2), Stop64::Budget);
    assert_eq!(machine.state.rip, code.0);
    machine.cpu.set_execution_budget(None);
    assert_eq!(machine.run(2), Stop64::Breakpoint);
    assert_eq!(machine.state.rip, code.0 + 1);
}
