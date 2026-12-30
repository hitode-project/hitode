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
