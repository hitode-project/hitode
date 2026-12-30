use super::Amd64Executor;
use adv_cpu_core::amd64::{Exit64, Fault64, FaultKind64, GuestVa, Prot, SparseMemory};

const G: u64 = 0x1_4000_0000;
const DATA: u64 = G + 0x10000;
const SP: u64 = DATA + 0x8000;

fn executor(code: &[u8]) -> Amd64Executor {
    with_window(code, 1 << 20)
}

fn with_window(code: &[u8], width: usize) -> Amd64Executor {
    let mut m = SparseMemory::with_aperture(32, GuestVa(G), width).unwrap();
    m.map_zeroed(G, 0x4000, Prot::RWX.into()).unwrap();
    m.map_zeroed(DATA, 0x8000, Prot::RW.into()).unwrap();
    m.write(G, code).unwrap();
    let mut e = Amd64Executor::new(m);
    e.state.rip = G;
    e.state.regs[4] = SP;
    e.set_stack_bounds(DATA..SP);
    e
}

// spec: A64-MEM-5, A64-MEM-10, A64-AMD64-1
#[test]
fn native_fault_restores_the_committed_prefix() {
    let mut e = executor(&[
        0x48, 0x83, 0xc0, 1, // add rax,1
        0x49, 0x89, 0xc7, // mov r15,rax
        0x48, 0x8b, 0x19, // mov rbx,[rcx]
    ]);
    e.state.regs[1] = SP;
    let mut before = e.state.clone();
    for _ in 0..2 {
        before.step(&mut e.memory).unwrap();
    }
    let exit = e.dispatch(3);
    assert!(matches!(e.execution_mode(), super::ExecutionMode::Tier0));
    assert_eq!(
        exit,
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(G + 7),
            kind: FaultKind64::Read(GuestVa(SP))
        }))
    );
    assert_eq!(e.fault_address(), Some(GuestVa(SP)));
    assert_eq!(e.state, before);
}

// spec: A64-MEM-7, A64-AMD64-2
#[test]
fn native_addr32_wraps_before_segment_addition() {
    let mut e = executor(&[0x65, 0x67, 0x48, 0x8b, 0x41, 0x10]);
    e.state.gs_base = DATA;
    e.state.regs[1] = 0xffff_fff8;
    e.memory.write(DATA + 8, &1234u64.to_le_bytes()).unwrap();
    assert_eq!(e.dispatch(1), None);
    assert!(e.code.native.completed);
    assert_eq!(e.state.regs[0], 1234);
}

use adv_cpu_core::HostFeatures as H;
fn profiles() -> impl Iterator<Item = H> {
    let c = H::LSE
        .union(H::FLAGM)
        .union(H::FLAGM2)
        .union(H::LSE2)
        .union(H::RCPC);
    let d = c.union(H::AFP).union(H::FRINTTS).union(H::RPRES);
    [H::EMPTY, H::LSE, c, d]
        .into_iter()
        .filter(|&profile| H::get().contains(profile))
}

// spec: A64-ISA-4, A64-ISA-5, A64-ISA-6
#[test]
fn atomic_forms_commit_memory_before_registers_and_flags() {
    for profile in profiles() {
        for code in [
            &[0xf0, 0x48, 0x0f, 0xb1, 0x0f][..],
            &[0xf0, 0x48, 0x0f, 0xc1, 0x0f],
            &[0x48, 0x87, 0x0f],
            &[0xf0, 0x0f, 0xb0, 0x0f],
            &[0xf0, 0x66, 0x0f, 0xc1, 0x0f],
            &[0xf0, 0x0f, 0xb1, 0x0f],
            &[0xf0, 0x48, 0x0f, 0xc7, 0x0f],
        ] {
            let mut e = executor(code);
            e.code.native.features = Some(profile);
            let mut oracle = executor(code);
            for old in [0x1234_5678_ffff_ff88u128, 0x5678] {
                for cpu in [&mut e, &mut oracle] {
                    cpu.state.rip = G;
                    cpu.state.regs[7] = DATA;
                    cpu.state.regs[0] = 0x1234_5678_ffff_ff88;
                    cpu.state.regs[1] = u64::MAX;
                    cpu.state.regs[3] = 0x9999;
                    cpu.memory.write(DATA, &old.to_le_bytes()).unwrap();
                }
                oracle.state.step(&mut oracle.memory).unwrap();
                assert_eq!(e.dispatch(1), None);
                assert!(e.code.native.completed, "{profile} {code:x?}");
                assert_eq!(e.state, oracle.state, "{profile} {code:x?}");
                let mut expected = [0; 16];
                let mut actual = [0; 16];
                oracle.memory.read(DATA, &mut expected).unwrap();
                e.memory.read(DATA, &mut actual).unwrap();
                assert_eq!(actual, expected, "{profile} {code:x?}");
            }
        }
    }
}

// spec: A64F-FP-5, A64-ISA-4
#[test]
fn sse_control_modes_and_sticky_flags() {
    for profile in profiles() {
        for code in [
            &[0xf3, 0x0f, 0x58, 0xc1][..],
            &[0xf2, 0x0f, 0x59, 0xc1],
            &[0x0f, 0x5e, 0xc1],
            &[0x66, 0x0f, 0x58, 0xc1],
            &[0x0f, 0x2e, 0xc1],
            &[0x0f, 0x53, 0xc1],
            &[0xf3, 0x48, 0x0f, 0x2d, 0xc1],
            &[0x66, 0x0f, 0x38, 0x37, 0xc1],
        ] {
            let mut e = executor(code);
            e.code.native.features = Some(profile);
            for mode in 0..16 {
                for (left, right) in [
                    (1f32.to_bits(), (f32::EPSILON / 2.).to_bits()),
                    (0x0080_0000, 0x3f00_0000),
                    (1, 0x3f80_0000),
                    (0x7fc0_abcd, 0x4000_0000),
                    (0x4000_0000, 0x3fc0_0000),
                ] {
                    e.state.rip = G;
                    e.state.mxcsr = 0x1f80 | (mode & 7) << 13 | (mode >> 3) << 6;
                    for (n, v) in [left, right].into_iter().enumerate() {
                        for lane in e.state.xmm[n].as_chunks_mut::<4>().0 {
                            lane.copy_from_slice(&v.to_le_bytes())
                        }
                    }
                    let mut expected = e.state.clone();
                    expected.step(&mut e.memory).unwrap();
                    assert_eq!(e.dispatch(1), None);
                    assert!(e.code.native.completed, "{profile} {code:x?} {mode}");
                    assert_eq!(
                        e.state, expected,
                        "{profile} {code:x?} {mode} {left:x} {right:x}"
                    );
                }
            }
        }
    }
}

// spec: A64-CTL-7, A64-MEM-7, A64F-FP-5, A64-AMD64-3
#[test]
fn hot_stack_loop_pairs_and_hoisted_controls() {
    let code = &[
        0x48, 0x83, 0xec, 0x10, // sub rsp,16
        0x48, 0x89, 0x04, 0x24, // mov [rsp],rax
        0x48, 0x89, 0x54, 0x24, 8, // mov [rsp+8],rdx
        0x4c, 0x8b, 0x04, 0x24, // mov r8,[rsp]
        0x4c, 0x8b, 0x4c, 0x24, 8, // mov r9,[rsp+8]
        0x48, 0x83, 0xc4, 0x10, // add rsp,16
        0x48, 0x01, 0xd0, // add rax,rdx
        0xf2, 0x0f, 0x58, 0xc1, // addsd xmm0,xmm1
        0x48, 0xff, 0xc9, // dec rcx
        0x75, 0xda, // jnz start
        0xcc,
    ];
    for profile in profiles() {
        let mut e = executor(code);
        let mut oracle = executor(code);
        e.code.native.features = Some(profile);
        let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
        let unit = super::tier1::compile(&trace, e.memory.aperture(), profile, true, 0, false);
        use super::abi::{PTR, r};
        use crate::encode::{self as a, Index, Size::X};
        for word in [
            a::stp(X, Index::Offset, r(0), r(1), PTR, 0),
            a::ldp(X, Index::Offset, r(0), r(1), PTR, 0),
        ] {
            assert!(unit.words.contains(&word));
        }
        assert_eq!(unit.sites.len(), 2);
        for cpu in [&mut e, &mut oracle] {
            cpu.state.regs[1] = 32;
            cpu.state.regs[2] = u64::MAX / 3;
            cpu.state.mxcsr = 0x5f80;
            cpu.state.xmm[0][..8].copy_from_slice(&1f64.to_le_bytes());
            cpu.state.xmm[1][..8].copy_from_slice(&0.1f64.to_le_bytes());
        }
        for _ in 0..320 {
            oracle.state.step(&mut oracle.memory).unwrap();
        }
        for _ in 0..=super::tier2::HOT {
            assert_eq!(e.dispatch(320), None);
            assert!(e.code.native.completed);
        }
        assert!(e.code.native.optimized(G));
        assert_eq!(e.state, oracle.state, "{profile}");
        let mut expected = [0; 16];
        let mut actual = [0; 16];
        oracle.memory.read(SP - 16, &mut expected).unwrap();
        e.memory.read(SP - 16, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }
}

// spec: A64-CTL-4, A64-CTL-5, A64-AMD64-1
#[test]
fn direct_calls_return_only_through_the_matching_fiber_and_slot() {
    for profile in profiles() {
        let mut e = executor(&[
            0xe8, 6, 0, 0, 0, // call target
            0xb8, 7, 0, 0, 0, 0xcc, // mov eax,7; int3
            0x48, 0xff, 0xc0, 0xc3, // target: inc rax; ret
        ]);
        e.code.native.features = Some(profile);
        for (rip, depth) in [(G + 11, 1), (G + 5, 0), (G + 10, 0)] {
            assert_eq!(e.dispatch(32), None);
            assert!(e.code.native.completed);
            assert_eq!(e.state.rip, rip);
            assert_eq!(e.code.native.depth(), depth);
        }
        // All three destinations are now linked, including the BL continuation.
        e.state.rip = G;
        assert_eq!(e.dispatch(32), None);
        assert_eq!(
            (e.state.rip, e.state.regs[4], e.state.regs[0]),
            (G + 10, SP, 7)
        );
        assert_eq!(e.code.native.depth(), 0);
        e.state.rip = G;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.code.native.depth(), 1);
        e.set_stack_bounds(DATA..DATA + 4096);
        assert_eq!(e.code.native.depth(), 0);
        e.set_stack_bounds(DATA..SP);
        e.state.regs[4] -= 8;
        e.memory.write(SP - 16, &(G + 5).to_le_bytes()).unwrap();
        assert_eq!(e.dispatch(32), None);
        // The slot mismatch keeps the prediction but the IBT can still
        // execute the checked guest target and reach the breakpoint.
        assert_eq!(e.state.rip, G + 10);
        assert_eq!(e.code.native.depth(), 1);
    }
}

// spec: A64-MEM-5, A64-MEM-7, A64-AMD64-2
#[test]
fn negative_segment_and_stack_displacements_cannot_enter_the_alias() {
    for profile in profiles() {
        let mut e = executor(&[0x65, 0x48, 0x8b, 0x04, 0x25, 0xf8, 0xff, 0xff, 0xff]);
        e.code.native.features = Some(profile);
        e.state.gs_base = G;
        assert_eq!(
            e.dispatch(1),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(G),
                kind: FaultKind64::Read(GuestVa(G - 8))
            }))
        );
        // This entry guard ran before the native counter increment.
        assert_eq!(e.observed_entries(), vec![(GuestVa(G), 1)]);
        let mut code = vec![0x48, 0x81, 0xec];
        let guard = e.memory.aperture().unwrap().guard_offsets().len() as u64;
        code.extend_from_slice(&((guard - 8) as u32).to_le_bytes());
        code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0xf0]);
        e.memory.write(G, &code).unwrap();
        e.state.regs[4] = G + guard;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.state.regs[4], G + 8);
        assert_eq!(
            e.dispatch(1),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(G + 7),
                kind: FaultKind64::Read(GuestVa(G - 8))
            }))
        );
    }
}

// spec: A64-MEM-5, A64-MEM-7, A64-AMD64-2
#[test]
fn crossing_stores_check_the_second_page_before_committing() {
    for profile in profiles() {
        for code in [&[0x48, 0x89, 0x07][..], &[0xf3, 0x0f, 0x7f, 0x07]] {
            let mut e = executor(code);
            e.code.native.features = Some(profile);
            e.state.regs[0] = u64::MAX;
            e.state.xmm[0] = [0xff; 16];
            e.state.regs[7] = SP - 3;
            let before = e.state.clone();
            assert_eq!(
                e.dispatch(1),
                Some(Exit64::Fault(Fault64 {
                    rip: GuestVa(G),
                    kind: FaultKind64::Write(GuestVa(SP))
                }))
            );
            assert_eq!(e.state, before);
            let mut bytes = [0; 3];
            e.memory.read(SP - 3, &mut bytes).unwrap();
            assert_eq!(bytes, [0; 3]);
        }
    }
}

// spec: A64-CTL-10, A64-TR-2
#[test]
fn cpu_promotes_a_live_loop_and_discards_it_after_a_code_write() {
    use adv_cpu_core::amd64::Backend64;
    let e = executor(&[0x48, 0x83, 0xc0, 1, 0x48, 0xff, 0xc9, 0x75, 0xf7, 0xcc]);
    let mut cpu = crate::amd64::Amd64Cpu::new(e.memory);
    cpu.executor.state = e.state;
    cpu.executor.state.regs[1] = 50;
    let end = Exit64::Fault(Fault64 {
        rip: GuestVa(G + 9),
        kind: FaultKind64::Breakpoint,
    });
    assert_eq!(cpu.run(None), end);
    assert_eq!(cpu.executor.state.regs[0], 50);
    assert!(cpu.executor.code.native.optimized(G));
    cpu.executor.memory.write(G + 3, &[2]).unwrap();
    cpu.executor.state.rip = G;
    cpu.executor.state.regs[1] = 2;
    assert!(matches!(
        cpu.executor.execution_mode(),
        super::ExecutionMode::Tier0
    ));
    assert_eq!(cpu.run(None), end);
    assert_eq!(cpu.executor.state.regs[0], 54);
    assert!(!cpu.executor.code.native.optimized(G));
}

// spec: A64-CTL-10, A64-AMD64-1
#[test]
fn native_store_invalidates_loop_head_and_inlined_fallthrough() {
    for profile in profiles() {
        for target in [G, G + 3] {
            let mut e = executor(&[
                0xc6, 0x07, 0x90, // mov byte [rdi],90h
                0x48, 0xff, 0xc0, // inc rax
                0xeb, 0xf8, // jmp start
            ]);
            e.code.native.features = Some(profile);
            e.state.regs[7] = DATA;
            for _ in 0..=super::tier2::HOT {
                assert_eq!(e.dispatch(3), None);
                assert!(e.code.native.completed);
            }
            assert!(e.code.native.optimized(G));
            let old = e.state.regs[0];
            e.state.regs[7] = target;
            assert_eq!(e.dispatch(6), None);
            assert_eq!((e.state.rip, e.state.regs[0]), (G + 3, old));
            assert!(!e.code.native.ready(&e.memory, G));
            e.state.rip = target;
            assert_eq!(e.dispatch(1), None);
            assert_eq!(e.state.rip, target + 1);
            assert!(!e.code.native.optimized(G));
        }
    }
}

// spec: A64-ISA-4, A64-ISA-5, A64-CTL-7
#[test]
fn both_native_tiers_match_scalar_widths_flags_and_double_width_arithmetic() {
    let cases: &[(&[u8], usize)] = &[
        (&[0x48, 0x11, 0xc8], 1),                         // adc rax,rcx
        (&[0x19, 0xc8], 1),                               // sbb eax,ecx
        (&[0x66, 0x01, 0xc8], 1),                         // add ax,cx
        (&[0x66, 0x19, 0xc8], 1),                         // sbb ax,cx
        (&[0x10, 0xcc], 1),                               // adc ah,cl
        (&[0x28, 0xe8], 1),                               // sub al,ch
        (&[0x20, 0xc8], 1),                               // and al,cl
        (&[0x48, 0xd3, 0xe0], 1),                         // shl rax,cl
        (&[0xd3, 0xe8], 1),                               // shr eax,cl
        (&[0x66, 0xd3, 0xf8], 1),                         // sar ax,cl
        (&[0xd2, 0xc8], 1),                               // ror al,cl
        (&[0xd2, 0xc4], 1),                               // rol ah,cl
        (&[0x48, 0x39, 0xc8, 0x4c, 0x0f, 0x4e, 0xc1], 2), // cmp; cmovle
        (&[0x48, 0x39, 0xc8, 0x44, 0x0f, 0x46, 0xc1], 2), // cmp; cmovbe
        (&[0x48, 0xf7, 0xe1], 1),                         // mul rcx
        (&[0x48, 0xf7, 0xe9], 1),                         // imul rcx
        (&[0x48, 0xf7, 0xe1, 0x48, 0xf7, 0xf1], 2),       // mul; div
        (&[0x48, 0x99, 0x48, 0xf7, 0xf9], 2),             // cqo; idiv
        (&[0x48, 0x6b, 0xc1, 0xfb], 1),                   // imul rax,rcx,-5
        (&[0x48, 0x03, 0x07, 0x48, 0x29, 0xc8], 2),       // add rax,[rdi]; sub rax,rcx
        (&[0xf0, 0x48, 0x0f, 0xc1, 0x07], 1),
        (&[0xf0, 0x48, 0x0f, 0xb1, 0x0f], 1),
        (&[0x48, 0x87, 0x07], 1),
    ];
    for profile in profiles() {
        for &(body, count) in cases {
            let mut code = body.to_vec();
            code.extend_from_slice(&[0xeb, 0u8.wrapping_sub((body.len() + 2) as u8)]);
            let mut e = executor(&code);
            e.code.native.features = Some(profile);
            let mut oracle = executor(&code);
            for n in 0..32 {
                let x = [
                    0,
                    1,
                    u64::MAX,
                    1 << 63,
                    0x8000_ffff_7fff_8080,
                    0x0123_4567_89ab_cdef,
                    0x7fff_ffff_ffff_ffff,
                    0x1010,
                ][n % 8];
                let mut y = [
                    0,
                    1,
                    2,
                    7,
                    8,
                    15,
                    16,
                    31,
                    32,
                    63,
                    64,
                    0x8000_0000_0000_0001,
                    0xff,
                    0xffff,
                    0x1234_4321,
                    u64::MAX,
                ][n % 16];
                if body.len() == 6 || body.contains(&0xf9) {
                    y = (y & 0x7fff_ffff_ffff_ffff).max(1);
                }
                for cpu in [&mut e, &mut oracle] {
                    cpu.state.regs[0] = x;
                    cpu.state.regs[1] = y;
                    cpu.state.regs[7] = DATA;
                    cpu.state.regs[8] = u64::MAX;
                    cpu.state.rflags = if n % 2 == 0 { 0x202 } else { 0xad7 };
                    cpu.memory.write(DATA, &1u64.to_le_bytes()).unwrap();
                }
                for _ in 0..=count {
                    oracle.state.step(&mut oracle.memory).unwrap();
                }
                assert_eq!(e.dispatch(count as u64 + 1), None);
                assert!(e.code.native.completed, "{profile} {body:x?} {n}");
                assert_eq!(e.state, oracle.state, "{profile} {body:x?} {n}");
                let mut expected = [0; 8];
                let mut actual = [0; 8];
                oracle.memory.read(DATA, &mut expected).unwrap();
                e.memory.read(DATA, &mut actual).unwrap();
                assert_eq!(actual, expected);
            }
            assert!(e.code.native.optimized(G), "{profile} {body:x?}");
        }
    }
}

// spec: A64-MEM-11, A64-CTL-10
#[test]
fn shared_store_is_visible_from_both_native_tiers() {
    let mut e = executor(&[0x48, 0x89, 7, 0xeb, 0xfb]);
    let shared = SP + 0x4000;
    let view = e.memory.map_shared(shared, 4096, Prot::RWX.into()).unwrap();
    e.state.regs[7] = DATA;
    for _ in 0..super::tier2::HOT {
        assert_eq!(e.dispatch(2), None);
    }
    for (fuel, value) in [(1, 123), (2, 456)] {
        e.state.rip = G;
        e.state.regs[7] = shared;
        e.state.regs[0] = value;
        assert_eq!(e.dispatch(fuel), None);
        assert!(e.code.native.completed);
        let mut data = [0; 8];
        view.copy_into(0, &mut data);
        assert_eq!(u64::from_le_bytes(data), value);
    }
    assert!(e.code.native.optimized(G));
    e.memory.watch_code(shared, 1);
    e.state.rip = G;
    e.state.regs[0] = 42;
    assert_eq!(e.dispatch(2), None);
    assert_eq!(view.load_u8(0), 42);
    assert!(!e.code.native.ready(&e.memory, G));
    e.memory.unmap(shared, 4096).unwrap();
    assert_eq!(view.load_u8(0), 42);
}

// spec: A64-MEM-5, A64-MEM-7, A64-AMD64-3
#[test]
fn crossing_pair_commits_the_first_guest_store_only() {
    let mut e = executor(&[
        0x48, 0x89, 0x04, 0x24, 0x48, 0x89, 0x54, 0x24, 8, 0xeb, 0xf5,
    ]);
    e.state.regs[4] = SP - 16;
    for _ in 0..=super::tier2::HOT {
        assert_eq!(e.dispatch(3), None);
    }
    assert!(e.code.native.optimized(G));
    e.state.regs[4] = SP - 8;
    e.state.regs[0] = 0x1234;
    assert_eq!(e.dispatch(3), None);
    let mut first = [0; 8];
    e.memory.read(SP - 8, &mut first).unwrap();
    assert_eq!(u64::from_le_bytes(first), 0x1234);
    assert_eq!(e.interpreter_fallbacks(), 0);
    assert_eq!(
        e.dispatch(1),
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(G + 4),
            kind: FaultKind64::Write(GuestVa(SP))
        }))
    );
}

// spec: A64F-FP-5, A64-AMD64-3
#[test]
fn mixed_sse_loop_stays_native_across_mxcsr_changes() {
    let code = &[
        0xf3, 0x0f, 0x58, 0xc1, // addss xmm0,xmm1
        0x66, 0x0f, 0x59, 0xd3, // mulpd xmm2,xmm3
        0x66, 0x0f, 0x38, 0x37, 0xe5, // pcmpgtq xmm4,xmm5
        0xeb, 0xf1, // jmp start
    ];
    for profile in profiles() {
        let mut e = executor(code);
        e.code.native.features = Some(profile);
        for mode in (0..16).cycle().take(32) {
            e.state.mxcsr = 0x1f80 | (mode & 7) << 13 | (mode >> 3) << 6;
            e.state.xmm[0][..4].copy_from_slice(&1f32.to_le_bytes());
            e.state.xmm[1][..4].copy_from_slice(&(f32::EPSILON / 2.).to_le_bytes());
            for lane in e.state.xmm[2].as_chunks_mut::<8>().0 {
                *lane = 1.1f64.to_le_bytes();
            }
            for lane in e.state.xmm[3].as_chunks_mut::<8>().0 {
                *lane = 3.3f64.to_le_bytes();
            }
            e.state.xmm[4] = [7; 16];
            let mut expected = e.state.clone();
            for _ in 0..4 {
                expected.step(&mut e.memory).unwrap();
            }
            assert_eq!(e.dispatch(4), None);
            assert!(e.code.native.completed);
            assert_eq!(e.state, expected, "{profile} {mode}");
        }
        assert!(e.code.native.optimized(G));
    }
}

// spec: A64-AMD64-1, A64-CTL-10
#[test]
fn warming_and_observations_exclude_stale_entries_and_count_native_backedges() {
    let mut e = executor(&[0x48, 0xff, 0xc9, 0x75, 0xfb, 0xcc]);
    e.state.regs[1] = 32;
    let before = e.state.clone();
    assert_eq!(
        e.warm_entries(&[
            GuestVa(SP),
            GuestVa(DATA),
            GuestVa(G),
            GuestVa(G),
            GuestVa(u64::MAX)
        ]),
        1
    );
    assert_eq!(e.state, before);
    assert!(e.observed_entries().is_empty());
    while e.state.rip == G {
        assert_eq!(e.run_chunk(256), None);
    }
    assert!(e.code.native.optimized(G));
    assert_eq!(e.observed_entries(), vec![(GuestVa(G), 32)]);
    e.memory.write(G, &[0x90]).unwrap();
    assert!(e.observed_entries().is_empty());
    e.state.rip = G;
    assert_eq!(e.step(), None);
    assert_eq!(e.observed_entries(), vec![(GuestVa(G), 1)]);
    e.memory.protect(G, 4096, Prot::RW.into()).unwrap();
    assert!(e.observed_entries().is_empty());
    assert_eq!(e.warm_entries(&[GuestVa(G)]), 0);
}

// spec: A64-FLAG-2, A64-AMD64-3
#[test]
fn negative_immediate_flags_match_both_native_tiers() {
    for profile in profiles() {
        // Group 1 ADD, ADC, SUB, SBB and CMP with -1 encoded at each width.
        for op in [0, 2, 5, 3, 7] {
            let rm = 0xc0 | op << 3;
            for body in [
                &[0x66, 0x83, rm, 0xff][..],               // AX, sign-extended imm8
                &[0x80, rm, 0xff],                         // AL, imm8
                &[0x66, 0x81, rm, 0xff, 0xff],             // AX, imm16
                &[0x83, rm, 0xff],                         // EAX, sign-extended imm8
                &[0x81, rm, 0xff, 0xff, 0xff, 0xff],       // EAX, imm32
                &[0x48, 0x81, rm, 0xff, 0xff, 0xff, 0xff], // RAX, sign-extended imm32
            ] {
                let mut code = body.to_vec();
                code.extend_from_slice(&[0xeb, 0u8.wrapping_sub((body.len() + 2) as u8)]);
                let mut e = executor(&code);
                e.code.native.features = Some(profile);
                for n in 0..2 * super::tier2::HOT {
                    e.state.regs[0] = [1, 0, 0x8000, u64::MAX][usize::from(n % 4)];
                    e.state.rflags = 0x202 | u64::from((n / 4) & 1);
                    let mut expected = e.state.clone();
                    expected.step(&mut e.memory).unwrap();
                    expected.step(&mut e.memory).unwrap();
                    assert_eq!(e.dispatch(2), None);
                    assert!(e.code.native.completed);
                    assert_eq!(e.state, expected, "{profile} {body:x?} {n}");
                }
                assert!(e.code.native.optimized(G));
            }
        }
    }
}

// spec: A64-AMD64-1, A64-MEM-5
#[test]
fn sparse_load_counts_one_entry_arrival() {
    let mut e = executor(&[0x48, 0x8b, 0x07]); // mov rax,[rdi]
    let outside = G + (2 << 20);
    e.memory.map_zeroed(outside, 4096, Prot::RW.into()).unwrap();
    e.memory.write(outside, &42u64.to_le_bytes()).unwrap();
    e.state.regs[7] = outside;
    assert_eq!(e.warm_entries(&[GuestVa(G)]), 1);
    assert_eq!(e.step(), None);
    assert!(e.code.native.ready(&e.memory, G));
    assert!(e.code.native.completed);
    assert_eq!(e.interpreter_fallbacks(), 0);
    assert_eq!(e.state.regs[0], 42);
    assert_eq!(e.observed_entries(), vec![(GuestVa(G), 1)]);
}

fn workload(code: &[u8], setup: impl Fn(&mut Amd64Executor), pages: &[u64]) {
    use adv_cpu_core::amd64::{Backend64, Tier0};
    let mut oracle = with_window(code, 1 << 28);
    setup(&mut oracle);
    let mut tier0 = Tier0::default();
    let expected = loop {
        if let Some(exit) = tier0.step(&mut oracle.state, &mut oracle.memory) {
            break exit;
        }
    };
    assert!(matches!(
        expected,
        Exit64::Fault(Fault64 {
            kind: FaultKind64::Breakpoint,
            ..
        })
    ));
    for profile in profiles() {
        let mut cpu = crate::amd64::Amd64Cpu::new(with_window(code, 1 << 28).memory);
        cpu.executor.state.rip = G;
        cpu.executor.state.regs[4] = SP;
        cpu.executor.set_stack_bounds(DATA..SP);
        cpu.executor.code.native.features = Some(profile);
        setup(&mut cpu.executor);
        let trace = crate::translate::front::amd64::trace(&mut cpu.executor.memory, G);
        let candidate = super::tier2::candidate(&trace);
        assert_eq!(cpu.run(None), expected, "{profile}");
        if candidate {
            assert!(cpu.executor.code.native.optimized(G), "{profile}");
        }
        assert_eq!(cpu.executor.code.native.exact_values, 0, "{profile}");
        assert_eq!(cpu.executor.state, oracle.state, "{profile}");
        assert_eq!(cpu.interpreter_fallbacks(), 0, "{profile}");
        for page in (G..G + 0x4000)
            .step_by(4096)
            .chain((DATA..SP).step_by(4096))
            .chain(pages.iter().copied())
        {
            let mut a = [0; 4096];
            let mut b = [0; 4096];
            cpu.executor.memory.read(page, &mut a).unwrap();
            oracle.memory.read(page, &mut b).unwrap();
            assert!(a == b, "{profile} page {page:x}");
        }
    }
}

// spec: A64-AMD64-1
#[test]
fn indirect_vtable_switch_and_shadow_overflow() {
    workload(
        &[
            0xff, 0x50, 8, // call [rax+8]
            0x31, 0xc0, // xor eax,eax
            0xff, 0x24, 0xc2, // jmp [rdx+rax*8]
            0xff, 0xc9, 0x74, 2, // dec ecx; jz ret
            0xff, 0xd3, 0xc3, // call rbx; ret
            0x49, 0xff, 0xc6, 0xcc, // inc r14; int3
        ],
        |e| {
            e.state.regs[0] = DATA;
            e.state.regs[1] = 140;
            e.state.regs[2] = DATA + 16;
            e.state.regs[3] = G + 8;
            e.memory.write(DATA + 8, &(G + 8).to_le_bytes()).unwrap();
            e.memory.write(DATA + 16, &(G + 15).to_le_bytes()).unwrap();
        },
        &[],
    );
}

// spec: A64-AMD64-2
#[test]
fn sparse_win64_frame_teb_shared_data_and_dll() {
    let pages = [
        0x30_0000,
        0x50_0000,
        0x50_1000,
        0x7ffe_0000,
        0x7ff0_0000_0000,
        0x7fff_0000_0000,
    ];
    workload(
        &[
            0x65, 0x48, 0x8b, 4, 0x25, 0x60, 0, 0, 0,    // mov rax,gs:[60h]
            0x50, // push rax
            0x4c, 0x8b, 0x04, 0x24, // mov r8,[rsp]
            0x48, 0x8b, 0x0c, 0x25, 0, 0, 0xfe, 0x7f, // mov rcx,[7ffe0000h]
            0x4c, 0x03, 0x06, // add r8,[rsi]
            0x4c, 0x89, 0x07, // mov [rdi],r8
            0x48, 0x8b, 0x1f, // mov rbx,[rdi]
            0x48, 0x89, 0x1a, // mov [rdx],rbx
            0x41, 0x5f, 0xcc, // pop r15; int3
        ],
        |e| {
            for (n, addr) in pages.into_iter().enumerate() {
                e.memory.map_zeroed(addr, 4096, Prot::RW.into()).unwrap();
                e.memory
                    .write(addr, &(0x1000 + n as u64).to_le_bytes())
                    .unwrap();
            }
            e.state.regs[4] = pages[0] + 4096;
            e.state.regs[2] = DATA;
            e.state.regs[7] = pages[2] - 3;
            e.state.regs[6] = pages[4];
            e.state.gs_base = pages[5];
            e.memory
                .write(pages[5] + 0x60, &42u64.to_le_bytes())
                .unwrap();
        },
        &pages,
    );
}

// spec: A64-AMD64-2
#[test]
fn sparse_permissions_and_watch_revoke_write_hits() {
    let page = 0x7fff_1234_0000;
    for profile in profiles() {
        let mut e = executor(&[0x48, 0x89, 0x07, 0xcc]);
        e.code.native.features = Some(profile);
        e.state.regs[7] = page;
        e.memory.map_zeroed(page, 4096, Prot::RWX.into()).unwrap();
        e.state.regs[0] = 1;
        assert_eq!(e.step(), None);
        e.state.rip = G;
        e.memory.watch_code(page, 1);
        let generation = e.memory.code_generation();
        assert_eq!(e.step(), None);
        assert_ne!(generation, e.memory.code_generation());
        e.memory.protect(page, 4096, Prot::READ.into()).unwrap();
        for _ in 0..2 {
            e.state.rip = G;
            assert!(
                matches!(e.step(),Some(Exit64::Fault(Fault64{kind:FaultKind64::Write(GuestVa(at)),..})) if at==page)
            );
            if e.memory.page_permissions(page).is_some() {
                e.memory.unmap(page, 4096).unwrap();
            }
        }
        assert_eq!(e.interpreter_fallbacks(), 0);
    }
}

// spec: A64-AMD64-3
#[test]
fn forward_diamond_promotes_and_preserves_both_exits() {
    let code = &[
        0x83, 0xf9, 3, 0x74, 0x10, // cmp ecx,3; je done
        0x85, 0xd2, 0x74, 0x05, // test edx,edx; jz else
        0x83, 0xc0, 1, 0xeb, 3, // add eax,1; jmp join
        0x83, 0xe8, 2, // sub eax,2
        0xff, 0xc9, 0x75, 0xeb, // dec ecx; jne head
        0xcc,
    ];
    for choice in [0, 1] {
        workload(
            code,
            |e| {
                e.state.regs[1] = 80;
                e.state.regs[2] = choice;
            },
            &[],
        );
    }
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn emitted_hot_path_costs() {
    use super::abi::{RUN, STACK, pinned, r};
    use crate::encode::{
        self as a, Cond,
        Size::{W, X},
    };
    for profile in profiles() {
        let mut e = executor(&[
            0x83, 0xc0, 1, // add eax,1
            0x83, 0xf9, 3, // cmp ecx,3
            0x7c, 3, // jl join
            0x83, 0xc2, 1, // add edx,1
            0x83, 0xe9, 1, // sub ecx,1
            0x48, 0x8b, 0x5c, 0x24, 8, // mov rbx,[rsp+8]
            0x48, 0x89, 0x54, 0x24, 16, // mov [rsp+16],rdx
            0x75, 0xe6, // jne head
        ]);
        let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
        assert!(super::tier2::candidate(&trace));
        for optimized in [false, true] {
            let unit =
                super::tier1::compile(&trace, e.memory.aperture(), profile, optimized, 0, false);
            let body = |n: usize| &unit.words[unit.offsets[n]..unit.offsets[n + 1]];
            assert_eq!(body(0), [a::add_imm(W, pinned(0), pinned(0), 1, false)]);
            assert_eq!(body(1), [a::cmp_imm(W, pinned(1), 3, false)]);
            assert_eq!(body(2).len(), 1);
            assert_eq!(body(2)[0] & 0xff00_001f, a::b_cond(Cond::Lt, 0));
            assert_eq!(body(5), [a::ldr(X, pinned(3), STACK, 8)]);
            assert_eq!(body(6), [a::str(X, pinned(2), STACK, 16)]);
            assert!(!unit.words.iter().any(|w| w & 0x3fff_fc00 == 0x38bf_c000));
            let load = a::ldr(
                X,
                r(4),
                RUN,
                std::mem::offset_of!(super::shadow::Runtime, counters) as u32,
            );
            assert_eq!(unit.words.contains(&load), !optimized);
        }
    }
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-AMD64-3
#[test]
fn scalar_rmw_bits_flags_and_strings() {
    workload(
        &[
            0x48, 0x63, 0x06, // movsxd rax,dword [rsi]
            0xf0, 0x48, 0x01, 0x07, // lock add [rdi],rax
            0x48, 0x39, 0x07, 0x0f, 0x94, 0xc2, // cmp [rdi],rax; sete dl
            0x48, 0x85, 0x07, 0x0f, 0x95, 0x47, 8, // test [rdi],rax; setnz [rdi+8]
            0x48, 0x0f, 0xba, 0x2f, 7, // bts [rdi],7
            0xf0, 0x48, 0x0f, 0xbb, 0x0f, // lock btc [rdi],rcx
            0x48, 0x0f, 0xb3, 0x0f, // btr [rdi],rcx
            0x48, 0x0f, 0xa3, 0x0f, 0x9c, // bt [rdi],rcx; pushfq
            0x48, 0x0f, 0xbc, 0x1f, // bsf rbx,[rdi]
            0x4c, 0x0f, 0xbd, 0x07, // bsr r8,[rdi]
            0xf3, 0x4c, 0x0f, 0xb8, 0x0f, // popcnt r9,[rdi]
            0x48, 0xc1, 0x27, 2, 0x48, 0xff, 0x0f, // shl qword [rdi],2; dec qword [rdi]
            0xff, 0x37, 0x8f, 0x47, 16, // push [rdi]; pop [rdi+16]
            0x9d, 0x9f, 0xf5, 0x9e, // popfq; lahf; cmc; sahf
            0x66, 0x9c, 0xf5, 0x66, 0x9d, // pushfw; cmc; popfw
            0x48, 0x83, 0xc7, 32, 0xfc, 0xb9, 0x21, 1, 0, 0, 0xf3,
            0xa4, // mov ecx,289; rep movsb
            0xb9, 3, 0, 0, 0, 0xfd, 0xf3, 0x48, 0xab, // std; rep stosq
            0xfc, 0xf3, 0xa6, 0xcc, // cld; repe cmpsb (zero count)
        ],
        |e| {
            e.state.regs[1] = 11;
            e.state.regs[6] = DATA + 0xf80;
            e.state.regs[7] = DATA + 0x2fc0;
            e.memory.write(DATA + 0xf80, &[0xa5; 300]).unwrap();
        },
        &[],
    );
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn aliases_scans_and_double_shifts() {
    for value in [0, 1, 0xfedc_ba98_7654_3210] {
        for count in [0, 1, 15, 16, 17, 31, 63] {
            workload(
                &[
                    0x48, 0x0f, 0xa5, 0xd0, 0x9c, // shld rax,rdx,cl; pushfq
                    0x66, 0x0f, 0xad, 0xd3, 0x9c, // shrd bx,dx,cl; pushfq
                    0x48, 0xf7, 0xd8, 0x48, 0x0f, 0xc8, // neg rax; bswap rax
                    0x48, 0x93, 0x48, 0xf7, 0xd3, // xchg rax,rbx; not rbx
                    0xf3, 0x4c, 0x0f, 0xbc, 0xd2, 0x9c, // tzcnt r10,rdx
                    0xf3, 0x66, 0x44, 0x0f, 0xbd, 0xda, 0x9c, // lzcnt r11w,dx
                    0x4c, 0x0f, 0xbc, 0xe2, // bsf r12,rdx
                    0x0f, 0xb6, 0xdc, 0x48, 0x0f, 0xbf, 0xc3, // movzx ebx,ah; movsx rax,bx
                    0x66, 0x98, 0x98, 0x48, 0x98, 0x66, 0x99, 0xcc,
                ],
                |e| {
                    e.state.regs[0] = 0xa3c0_1259_1f07_e5d2;
                    e.state.regs[1] = count;
                    e.state.regs[2] = value;
                    e.state.regs[3] = 0x789a;
                    e.state.regs[12] = u64::MAX;
                },
                &[],
            );
        }
    }
}

// spec: A64-AMD64-2
#[test]
fn repeated_comparisons_stop_on_the_selected_element() {
    workload(
        &[
            0xb9, 32, 0, 0, 0, 0xf3, 0xa6, 0x9c, // repe cmpsb
            0xb9, 32, 0, 0, 0, 0xf2, 0xae, 0xcc, // repne scasb
        ],
        |e| {
            e.state.regs[0] = 42;
            e.state.regs[6] = DATA;
            e.state.regs[7] = DATA + 4096;
            e.memory.write(DATA + 4096 + 7, &[5, 1, 2, 42]).unwrap();
        },
        &[],
    );
}

// spec: A64-AMD64-1, A64F-FP-5
#[test]
fn vector_dot_shuffle_compare_and_conversion() {
    workload(
        &[
            0x0f, 0x58, 0xc1, // addps xmm0,xmm1
            0x0f, 0xc6, 0xc0, 0x1b, // shufps xmm0,xmm0,1bh
            0x66, 0x0f, 0x3a, 0x40, 0xc1, 0xf3, // dpps xmm0,xmm1,f3h
            0x0f, 0x28, 0xd0, // movaps xmm2,xmm0
            0x0f, 0xc2, 0xd1, 1, // cmpltps xmm2,xmm1
            0x0f, 0x50, 0xc2, // movmskps eax,xmm2
            0x66, 0x0f, 0x5b, 0xd8, // cvtps2dq xmm3,xmm0
            0x0f, 0x5b, 0xe3, // cvtdq2ps xmm4,xmm3
            0x66, 0x0f, 0x38, 0, 0xe5, // pshufb xmm4,xmm5
            0x66, 0x0f, 0x38, 0x17, 0xe2, // ptest xmm4,xmm2
            0xf3, 0x0f, 0x7f, 0x27, 0xcc, // movdqu [rdi],xmm4; int3
        ],
        |e| {
            e.state.regs[7] = DATA + 4090;
            for (n, v) in [[-0.0f32, 1.25, 0., 3.], [0., -0., 1.5, 4.]]
                .into_iter()
                .enumerate()
            {
                for (lane, x) in e.state.xmm[n].as_chunks_mut::<4>().0.iter_mut().zip(v) {
                    *lane = x.to_le_bytes();
                }
            }
            e.state.xmm[5] = std::array::from_fn(|i| (15 - i) as u8);
        },
        &[],
    );
    let mut e = executor(&[0x0f, 0x58, 0xc1, 0xcc]);
    let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
    let unit = super::tier1::compile(&trace, e.memory.aperture(), H::AFP, false, 0, false);
    assert_eq!(
        &unit.words[unit.offsets[0]..unit.offsets[1]],
        &[0x4e31_d610]
    );
}

// spec: A64-AMD64-1, A64F-FP-5
#[test]
fn resident_simd_operands_and_aliases() {
    let mut cases = Vec::new();
    for (prefix, ops) in [
        (
            &[0x66, 0x0f][..],
            &[
                0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d,
                0x74, 0x75, 0x76, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd7, 0xd8, 0xd9, 0xda, 0xdb, 0xdc,
                0xdd, 0xde, 0xdf, 0xe0, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe8, 0xe9, 0xea, 0xeb, 0xec,
                0xed, 0xee, 0xef, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc,
                0xfd, 0xfe,
            ][..],
        ),
        (
            &[0x66, 0x0f, 0x38],
            &[
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0x10, 0x14, 0x15, 0x17, 0x1c, 0x1d, 0x1e,
                0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x28, 0x29, 0x2b, 0x30, 0x31, 0x32, 0x33, 0x34,
                0x35, 0x37, 0x38, 0x39, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41,
            ],
        ),
        (
            &[0x0f],
            &[0x12, 0x14, 0x15, 0x16, 0x50, 0x54, 0x55, 0x56, 0x57],
        ),
        (&[0xf3, 0x0f], &[0x10, 0x12, 0x16, 0x7e]),
        (&[0xf2, 0x0f], &[0x10, 0x12]),
    ] {
        for opcode in ops {
            cases.push([prefix, &[*opcode, 0xc1]].concat());
        }
    }
    for opcode in [
        0x0c, 0x0d, 0x0e, 0x0f, 0x14, 0x15, 0x16, 0x17, 0x20, 0x21, 0x22, 0x42,
    ] {
        cases.push(vec![0x66, 0x0f, 0x3a, opcode, 0xc1, 0xa5]);
    }
    for prefix in [0xf3, 0xf2, 0x66] {
        cases.push(vec![prefix, 0x0f, 0x70, 0xc1, 0x1b]);
    }
    for profile in profiles() {
        let mut e = executor(&[]);
        e.code.native.features = Some(profile);
        for code in &cases {
            e.memory.write(G, code).unwrap();
            e.memory.write(G + code.len() as u64, &[0xcc]).unwrap();
            e.state.rip = G;
            e.state.regs[1] = 0xa55a;
            e.state.xmm =
                std::array::from_fn(|n| std::array::from_fn(|j| (n * 137 + j * 35 + 61) as u8));
            let mut expected = e.state.clone();
            expected
                .step(&mut e.memory)
                .unwrap_or_else(|err| panic!("{code:x?} {err:?}"));
            assert_eq!(e.step(), None, "{code:x?}");
            assert_eq!(e.state, expected, "{profile} {code:x?}");
            assert_eq!(e.interpreter_fallbacks(), 0, "{code:x?}");
            assert_eq!(e.code.native.exact_values, 0, "{code:x?}");
        }
    }
}

// spec: A64F-FP-5, A64-AMD64-1
#[test]
fn fp_conversions_predicates_rounding_and_signed_zero() {
    let mut cases = vec![];
    for (prefix, double) in [
        (&[][..], false),
        (&[0x66][..], true),
        (&[0xf3][..], false),
        (&[0xf2][..], true),
    ] {
        for opcode in [0x51, 0x58, 0x59, 0x5a, 0x5d, 0x5f] {
            cases.push(([prefix, &[0x0f, opcode, 0xc1]].concat(), double));
        }
        for predicate in 0..8 {
            cases.push(([prefix, &[0x0f, 0xc2, 0xc1, predicate]].concat(), double));
        }
    }
    for op in [8, 9, 10, 11] {
        for mode in [0, 1, 2, 3, 4, 8, 12] {
            cases.push((vec![0x66, 0x0f, 0x3a, op, 0xc1, mode], op & 1 != 0));
        }
    }
    for prefix in [0x66, 0xf3, 0xf2] {
        if prefix != 0xf2 {
            cases.push((vec![prefix, 0x0f, 0x5b, 0xc1], false));
        }
        cases.push((vec![prefix, 0x0f, 0xe6, 0xc1], prefix != 0xf3));
        if prefix != 0x66 {
            for op in [0x2a, 0x2c, 0x2d] {
                cases.push((vec![prefix, 0x48, 0x0f, op, 0xc1], prefix == 0xf2));
            }
        }
    }
    for profile in profiles() {
        let mut e = executor(&[]);
        e.code.native.features = Some(profile);
        for (code, double) in &cases {
            e.memory.write(G, code).unwrap();
            e.memory.write(G + code.len() as u64, &[0xcc]).unwrap();
            for mode in 0..4 {
                e.state.rip = G;
                e.state.mxcsr = 0x1f80 | (mode << 13);
                e.state.regs[1] = 0x1234_5678_90ab_cdef;
                for (idx, lanes) in [[0.0f64, 2.5, 0., -1.75], [-0., 1.75, 4., 0.]]
                    .into_iter()
                    .enumerate()
                {
                    if *double {
                        for (lane, x) in e.state.xmm[idx]
                            .as_chunks_mut::<8>()
                            .0
                            .iter_mut()
                            .zip(lanes)
                        {
                            *lane = x.to_le_bytes();
                        }
                    } else {
                        for (lane, x) in e.state.xmm[idx]
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(lanes)
                        {
                            *lane = (x as f32).to_le_bytes();
                        }
                    }
                }
                let mut expected = e.state.clone();
                expected
                    .step(&mut e.memory)
                    .unwrap_or_else(|err| panic!("{code:x?} {err:?}"));
                assert_eq!(e.step(), None, "{code:x?}");
                assert_eq!(e.state, expected, "{profile} {code:x?} {mode}");
                assert_eq!(e.interpreter_fallbacks(), 0, "{code:x?}");
                assert_eq!(e.code.native.exact_values, 0, "{code:x?}");
            }
        }
    }
}

// spec: A64-AMD64-1
#[test]
fn sse42_string_validity_polarity_and_outputs() {
    for profile in profiles() {
        let mut e = executor(&[]);
        e.code.native.features = Some(profile);
        for control in 0..128 {
            for opcode in 0x60..=0x63 {
                let code = [0x66, 0x0f, 0x3a, opcode, 0xc1, control, 0xcc];
                e.memory.write(G, &code).unwrap();
                e.state.rip = G;
                e.state.regs[0] = (-5i64) as u64;
                e.state.regs[2] = 12;
                e.state.xmm[0] = [1, 2, 4, 5, 0, 0, 8, 9, 10, 11, 0x80, 0xff, 1, 1, 3, 4];
                e.state.xmm[1] = [1, 2, 4, 5, 1, 2, 0xff, 128, 0, 0, 1, 2, 4, 5, 1, 2];
                let mut expected = e.state.clone();
                expected.step(&mut e.memory).unwrap();
                assert_eq!(e.step(), None);
                assert_eq!(e.state, expected, "{profile} {code:x?}");
                assert_eq!(e.interpreter_fallbacks(), 0);
                assert_eq!(e.code.native.exact_values, 0);
            }
        }
    }
}

// spec: A64F-FP-5, A64-AMD64-1
#[test]
fn store_mxcsr_sees_sticky_flags_and_load_replaces_them() {
    workload(
        &[
            0x0f, 0x5e, 0xc1, // divps xmm0,xmm1
            0x0f, 0xae, 0x1f, // stmxcsr [rdi]
            0x0f, 0xae, 0x57, 4, // ldmxcsr [rdi+4]
            0x66, 0x0f, 0x5b, 0xd0, // cvtps2dq xmm2,xmm0
            0x0f, 0xae, 0x5f, 8, 0xcc,
        ],
        |e| {
            e.state.regs[7] = DATA;
            e.memory.write(DATA + 4, &0x3f80u32.to_le_bytes()).unwrap();
            for (n, v) in [2f32, 3.].into_iter().enumerate() {
                for lane in e.state.xmm[n].as_chunks_mut::<4>().0 {
                    *lane = v.to_le_bytes();
                }
            }
        },
        &[],
    );
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn memory_destination_fault_preserves_the_preceding_flags() {
    for profile in profiles() {
        let mut e = executor(&[0x83, 0xc0, 0x10, 0xf0, 0x48, 0x83, 0x2f, 1, 0xcc]);
        e.code.native.features = Some(profile);
        e.state.regs[0] = 0xffff_fff0;
        e.state.regs[7] = DATA;
        e.memory.protect(DATA, 4096, Prot::READ.into()).unwrap();
        let mut before = e.state.clone();
        before.step(&mut e.memory).unwrap();
        assert_eq!(
            e.dispatch(256),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(G + 3),
                kind: FaultKind64::Write(GuestVa(DATA))
            }))
        );
        assert_eq!(e.state, before);
        assert_eq!(e.interpreter_fallbacks(), 0);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn self_modifying_memory_alu_preserves_flags() {
    // add dword ptr [rip+0], 0x008ed00d rewrites the next `add eax, 1`
    // (0xcc01c083) into three NOPs before `int3` (0xcc909090).
    let code = [
        0x81, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0d, 0xd0, 0x8e, 0x00, 0x83, 0xc0, 0x01, 0xcc,
    ];
    workload(&code, |_| {}, &[]);
}
