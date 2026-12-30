//! Real x64 callers and callees meet the host on the reference interpreter.
use adv_cpu::amd64::{Permissions, ScalarStep};

use super::super::ByValue;
use super::*;
use crate::com::Header64;

/// Above 4 GiB, so nothing can work by truncating an address.
const CODE: u64 = 0x7ff6_1000_0000;
const HOST: u64 = 0x7ff6_2000_0000;
const DATA: u64 = 0x1_4000_0000;
const STACK: u64 = 0x2_0000_0000;
const TOP: u64 = STACK + 0x1000;
const PAGE: u64 = 0x1000;

const RSP: usize = Gpr::Rsp as usize;

struct Guest {
    state: ScalarState,
    space: GuestAddressSpace,
}

impl Guest {
    fn new(code: &[u8]) -> Self {
        let mut space = GuestAddressSpace::new(8);
        let access = |write, execute| Permissions {
            read: true,
            write,
            execute,
        };
        space.map_zeroed(CODE, PAGE, access(true, true)).unwrap();
        space.write(CODE, code).unwrap();
        space.map_zeroed(DATA, PAGE, access(true, false)).unwrap();
        space.map_zeroed(STACK, PAGE, access(true, false)).unwrap();
        let mut state = ScalarState::new(CODE);
        state.regs[RSP] = TOP - 0x100;
        Self { state, space }
    }

    /// Run until RIP reaches `stop`.
    fn run(&mut self, stop: u64) {
        for _ in 0..100 {
            if self.state.rip == stop {
                return;
            }
            self.state.step(&mut self.space).unwrap();
        }
        panic!("the guest never reached {stop:#x}");
    }

    fn call(&mut self) -> Invocation<'_> {
        Invocation {
            state: &mut self.state,
            space: &mut self.space,
        }
    }
}

#[test]
fn a_method_reads_every_position_and_returns_through_its_hidden_pointer() {
    #[rustfmt::skip]
    let mut guest = Guest::new(&[
        0x48, 0x83, 0xec, 0x38,                         // sub rsp,38h
        0xc7, 0x44, 0x24, 0x20, 0xfe, 0xff, 0xff, 0xff, // mov dword ptr [rsp+20h],-2
        0xf2, 0x0f, 0x11, 0x5c, 0x24, 0x28,             // movsd [rsp+28h],xmm3
        0xff, 0xd0,                                     // call rax
        0x48, 0x83, 0xc4, 0x38,                         // add rsp,38h
    ]);
    let entry = guest.state.regs[RSP];
    let regs = &mut guest.state.regs;
    regs[Gpr::Rax as usize] = HOST;
    regs[Gpr::Rcx as usize] = 0x9_0000_1000;
    regs[Gpr::Rdx as usize] = DATA + 0x40;
    regs[Gpr::R9 as usize] = 0xdead_beef_0000_0007;
    guest.state.xmm[2][..4].copy_from_slice(&1.5f32.to_le_bytes());
    guest.state.xmm[3][..8].copy_from_slice(&(-0.25f64).to_le_bytes());
    guest.run(HOST);

    let result = Some(Class::Aggregate(8));
    let call = guest.call();
    let mut arguments = call.arguments(Callee::Method, result);
    let out = arguments.hidden_return::<[u32; 2]>().unwrap();
    assert_eq!(out.addr(), DATA + 0x40);
    assert_eq!(arguments.next(), Ok(0x9_0000_1000u64), "this");
    assert_eq!(arguments.next(), Ok(1.5f32));
    assert_eq!(arguments.next(), Ok(7u32));
    assert_eq!(arguments.next(), Ok(-2i32));
    assert_eq!(arguments.next(), Ok(-0.25f64));
    out.write(call.space, [11, 22]).unwrap();
    call.finish(Some(ReturnValue::scalar(out))).unwrap();

    assert_eq!(guest.state.rip, CODE + 20);
    guest.run(CODE + 24);
    assert_eq!(guest.state.regs[RSP], entry);
    assert_eq!(guest.state.regs[Gpr::Rax as usize], DATA + 0x40);
    assert_eq!(out.read(&guest.space), Ok([11, 22]));
}

#[test]
fn a_free_function_takes_its_hidden_pointer_in_rcx() {
    let mut guest = Guest::new(&[]);
    guest.state.regs[Gpr::Rcx as usize] = DATA;
    guest.state.regs[Gpr::Rdx as usize] = 5;
    let call = guest.call();
    let mut arguments = call.arguments(Callee::Function, Some(Class::Aggregate(12)));
    let out = arguments.hidden_return::<[u32; 3]>();
    assert_eq!(out, Some(GuestPtr64::new(DATA)));
    assert_eq!(arguments.next(), Ok(5u32));
}

#[test]
fn variadic_floats_come_from_integer_registers_and_the_stack() {
    let mut guest = Guest::new(&[]);
    let mut call = Outgoing::new(true);
    call.push(GuestPtr64::<u8>::new(DATA))
        .push(2.5f64)
        .push(9u32)
        .push(-1.0f64)
        .push(4.0f64);
    call.enter(&mut guest.state, &mut guest.space, HOST, CODE)
        .unwrap();
    // A caller need only fill the integer copies after the ellipsis.
    guest.state.xmm[..4].fill([0xff; 16]);
    let call = guest.call();
    let mut arguments = call.arguments(Callee::Function, Some(Class::Integer));
    assert_eq!(arguments.next(), Ok(GuestPtr64::<u8>::new(DATA)));
    arguments.ellipsis();
    assert_eq!(arguments.next(), Ok(2.5f64));
    assert_eq!(arguments.next(), Ok(9u32));
    assert_eq!(arguments.next(), Ok(-1.0f64));
    assert_eq!(arguments.next(), Ok(4.0f64));
}

#[test]
fn the_host_calls_a_guest_method_through_its_wide_vtable() {
    #[rustfmt::skip]
    let mut guest = Guest::new(&[
        0x48, 0x8b, 0x01,             // mov rax,[rcx]
        0x03, 0x54, 0x24, 0x28,       // add edx,[rsp+28h]
        0x89, 0x54, 0x24, 0x08,       // mov [rsp+8],edx
        0xf2, 0x0f, 0x58, 0xd3,       // addsd xmm2,xmm3
        0x66, 0x0f, 0x28, 0xc2,       // movapd xmm0,xmm2
        0xc3,                         // ret
    ]);
    // A foreign object: its vtable pointer is the last field of the page.
    let object = GuestPtr64::<Header64>::new(DATA + PAGE - 8);
    let vtable = DATA + 0x100;
    object.cast().write(&mut guest.space, vtable).unwrap();
    GuestPtr64::new(vtable + 3 * 8)
        .write(&mut guest.space, CODE)
        .unwrap();
    assert_eq!(object.key(), None);
    let target = object.method(&guest.space, 3).unwrap();
    assert_eq!(target, CODE);

    let mut call = Outgoing::new(false);
    call.push(object)
        .push(40u32)
        .push(1.5f64)
        .push(0.75f64)
        .push(2u32);
    for misalignment in [0, 8] {
        guest.state.regs[RSP] = TOP - 0x100 - misalignment;
        call.enter(&mut guest.state, &mut guest.space, target, HOST)
            .unwrap();
        let entry = guest.state.regs[RSP];
        assert_eq!(entry % 16, 8, "RSP is aligned before the call pushes");
        guest.run(HOST);
        assert_eq!(guest.state.regs[RSP], entry + 8);
        assert_eq!(guest.state.regs[Gpr::Rax as usize], vtable);
        let home = GuestPtr64::<u32>::new(entry + 8).read(&guest.space);
        assert_eq!(home, Ok(42), "the callee owns its home space");
        let ReturnValue::Xmm0(sum) = ReturnValue::read(&guest.state, Class::F64) else {
            panic!("a double returns in XMM0");
        };
        assert_eq!(f64::from_bits(sum as u64), 2.25);
    }
    assert_eq!(
        ReturnValue::read(&guest.state, Class::Integer),
        ReturnValue::Rax(vtable)
    );
}

#[test]
fn results_reach_their_register_and_leave_the_other_alone() {
    for (value, rax, xmm0) in [
        (None, 1, 2),
        (Some(ReturnValue::scalar(-1i32)), 0xffff_ffff, 2),
        (Some(ReturnValue::scalar(0.5f32)), 1, 0x3f00_0000),
    ] {
        let mut guest = Guest::new(&[0xc3]);
        guest.state.regs[Gpr::Rax as usize] = 1;
        guest.state.xmm[0] = 2u128.to_le_bytes();
        let rsp = guest.state.regs[RSP];
        GuestPtr64::new(rsp).write(&mut guest.space, HOST).unwrap();
        let mut stepped = guest.state.clone();
        assert_eq!(stepped.step(&mut guest.space), Ok(ScalarStep::Returned));
        guest.call().finish(value).unwrap();
        // The return itself is what the guest's own RET does.
        assert_eq!(
            (guest.state.rip, guest.state.regs[RSP]),
            (stepped.rip, stepped.regs[RSP])
        );
        assert_eq!(guest.state.regs[Gpr::Rax as usize], rax);
        assert_eq!(u128::from_le_bytes(guest.state.xmm[0]), xmm0);
    }
}

#[test]
fn faults_leave_the_registers_unchanged() {
    let mut guest = Guest::new(&[]);
    let returned = Some(ReturnValue::Rax(7));

    // The fifth argument lies past the end of the stack.
    guest.state.regs[RSP] = TOP - 0x28;
    let before = guest.state.clone();
    let call = guest.call();
    let mut arguments = call.arguments(Callee::Function, None);
    for _ in 0..4 {
        assert_eq!(arguments.next(), Ok(0u64));
    }
    assert_eq!(arguments.next::<u64>(), Err(MemoryError::Unmapped(TOP)));
    assert_eq!(
        arguments.aggregate::<[u8; 3]>(),
        Err::<ByValue<_>, _>(MemoryError::Unmapped(TOP))
    );
    call.finish(None).unwrap();
    guest.state = before.clone();

    let bad = 1 << 47;
    GuestPtr64::new(TOP - 0x28)
        .write(&mut guest.space, bad)
        .unwrap();
    assert_eq!(
        guest.call().finish(returned),
        Err(MemoryError::NonCanonical(bad))
    );
    assert_eq!(guest.state, before);

    for (rsp, error) in [
        (TOP, MemoryError::Unmapped(TOP)),
        (u64::MAX, MemoryError::AddressOverflow),
    ] {
        guest.state.regs[RSP] = rsp;
        let before = guest.state.clone();
        assert_eq!(guest.call().finish(returned), Err(error));
        assert_eq!(guest.state, before);
    }

    let mut call = Outgoing::new(false);
    call.push(1u32).push(2.0f64);
    for (rsp, error) in [
        (STACK + 0x10, MemoryError::Unmapped(STACK - 0x18)),
        (0x10, MemoryError::AddressOverflow),
    ] {
        guest.state.regs[RSP] = rsp;
        let before = guest.state.clone();
        assert_eq!(
            call.enter(&mut guest.state, &mut guest.space, CODE, HOST),
            Err(error)
        );
        assert_eq!(guest.state, before);
    }
}

#[test]
fn a_noncanonical_target_is_refused_before_the_frame_is_written() {
    let mut guest = Guest::new(&[]);
    guest.space.write(STACK, &[0xa5; PAGE as usize]).unwrap();
    let before = guest.state.clone();
    let mut call = Outgoing::new(false);
    call.push(1u32)
        .push(2.0f64)
        .push(3u64)
        .push(4u64)
        .push(5u64);
    for target in [0x0000_8000_0000_0000, 0xffff_7fff_ffff_ffff, 1 << 63] {
        assert_eq!(
            call.enter(&mut guest.state, &mut guest.space, target, HOST),
            Err(MemoryError::NonCanonical(target))
        );
        assert_eq!(guest.state, before);
        let mut stack = [0; PAGE as usize];
        guest.space.read(STACK, &mut stack).unwrap();
        assert!(stack.iter().all(|&byte| byte == 0xa5), "{target:#x}");
    }
    // The last address of the lower half and the first of the upper are fine.
    for target in [0x0000_7fff_ffff_ffff, 0xffff_8000_0000_0000] {
        let mut state = before.clone();
        call.enter(&mut state, &mut guest.space, target, HOST)
            .unwrap();
        assert_eq!(state.rip, target);
    }
}
