use super::Amd64Executor;
use adv_cpu_core::amd64::{Exit64, Fault64, FaultKind64, GuestVa, Prot, SparseMemory};

const G: u64 = 0x1_4000_0000;
const DATA: u64 = G + 0x10000;
const SP: u64 = DATA + 0x8000;

fn executor(code: &[u8]) -> Amd64Executor {
    let mut m = SparseMemory::with_aperture(32, GuestVa(G), 1 << 20).unwrap();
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
            if code.contains(&0xc7) && !profile.contains(H::LSE2) {
                continue;
            }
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
        let unit = super::tier1::compile(&trace, e.memory.aperture(), profile, true, 0);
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
        assert_eq!(e.state.rip, G + 5);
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
fn checked_replay_counts_one_entry_arrival() {
    let mut e = executor(&[0x48, 0x8b, 0x07]); // mov rax,[rdi]
    let outside = G + (2 << 20);
    e.memory.map_zeroed(outside, 4096, Prot::RW.into()).unwrap();
    e.memory.write(outside, &42u64.to_le_bytes()).unwrap();
    e.state.regs[7] = outside;
    assert_eq!(e.warm_entries(&[GuestVa(G)]), 1);
    assert_eq!(e.step(), None);
    assert!(e.code.native.ready(&e.memory, G));
    assert!(!e.code.native.completed);
    assert_eq!(e.state.regs[0], 42);
    assert_eq!(e.observed_entries(), vec![(GuestVa(G), 1)]);
}
