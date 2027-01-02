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

// spec: EXEC-PROBE-1, A64-AMD64-1
#[test]
fn selecting_an_instruction_retires_every_copy_until_a_single_step_commits() {
    let mut e = executor(&[
        0xff, 0xc0, 0xeb, 1, 0xcc, // inc eax; jmp body
        0xff, 0xc1, 0xff, 0xc3, 0xcc, // inc ecx; inc ebx; int3
    ]);
    let pc = G + 7;
    assert_eq!(e.dispatch(4), None);
    assert!(e.code.native.ready(&e.memory, G));
    e.state.rip = G;
    e.memory.set_instruction_probes([pc]);
    assert_eq!(e.memory.probe_instruction(pc).unwrap(), [0xff, 0xc3]);
    assert_eq!(e.run_slice(), None);
    assert_eq!(e.run_slice(), Some(Exit64::Probe));
    assert_eq!((e.state.rip, e.state.regs[3]), (pc, 1));
    assert_eq!(e.step(), None);
    assert_eq!((e.state.rip, e.state.regs[3]), (pc + 2, 2));
    e.memory.set_instruction_probes([]);
    e.state.rip = G;
    assert_eq!(e.run_slice(), None);
    assert_eq!((e.state.rip, e.state.regs[3]), (pc + 2, 3));
}

fn promote(e: &mut Amd64Executor, fuel: u64) {
    for _ in 0..super::tier2::HOT {
        assert_eq!(e.dispatch(fuel), None);
        assert!(e.code.native.completed);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(G));
}

// spec: A64-AMD64-1, EXEC-CORE-6
#[test]
fn known_boundaries_skip_the_native_search_and_keep_live_state() {
    use crate::translate::front::amd64::TRACES;
    // syscall; int 0x2d; int1; int 0x29; int3
    let code = [0x0f, 5, 0xcd, 0x2d, 0xf1, 0xcd, 0x29, 0xcc];
    let mut e = executor(&code);
    let mut reference = executor(&code);
    for at in [0, 2, 4, 5, 7] {
        let before = TRACES.get();
        for round in 0..1000u64 {
            for state in [&mut e.state, &mut reference.state] {
                state.rip = G + at;
                state.regs[1] = round;
                state.rflags = 0x202 | (round & 1);
                state.gs_base = DATA + round;
            }
            let expected = reference
                .tier0
                .step(&mut reference.state, &mut reference.memory);
            assert!(expected.is_some());
            assert_eq!(e.run_slice(), expected);
            assert_eq!(e.state, reference.state);
        }
        assert_eq!(TRACES.get() - before, 1, "boundary {at}");
    }
    assert_eq!(
        e.observed_entries(),
        [0, 2, 4, 5, 7].map(|at| (GuestVa(G + at), 1000))
    );
    assert_eq!(e.interpreter_fallbacks(), 0);

    // A write on a third page must not hide unrelated native observations
    // when the final dispatch goes straight to a cached system call.
    for rip in [G + 0x1000, G + 0x2000] {
        e.memory.write(rip, &[0x90, 0xcc]).unwrap();
        e.state.rip = rip;
        assert_eq!(e.step(), None);
    }
    e.memory.write(G + 0x2000, &[0xcc]).unwrap();
    e.state.rip = G;
    assert!(matches!(e.step(), Some(Exit64::Syscall { .. })));
    assert!(e.observed_entries().contains(&(GuestVa(G + 0x1000), 1)));
    assert!(!e.observed_entries().contains(&(GuestVa(G + 0x2000), 1)));
}

// spec: A64-AMD64-1, EXEC-CORE-6
#[test]
fn known_boundaries_follow_code_writes_bindings_and_permissions() {
    let breakpoint = Some(Exit64::Fault(Fault64 {
        rip: GuestVa(G),
        kind: FaultKind64::Breakpoint,
    }));
    let arrive = |e: &mut Amd64Executor| {
        e.state.rip = G;
        e.dispatch(1)
    };
    // call G + 16
    let call = [0xe8, 11, 0, 0, 0];
    let mut e = executor(&call);
    e.memory
        .protect(G, 0x4000, (Prot::READ | Prot::EXEC).into())
        .unwrap();
    assert_eq!(arrive(&mut e), None);
    assert_eq!(e.state.rip, G + 16);
    e.memory.bind_call(G, call);
    for _ in 0..3 {
        assert_eq!(arrive(&mut e), breakpoint);
    }
    // Writable code drops the binding although no byte changes.
    e.memory.protect(G, 0x4000, Prot::RWX.into()).unwrap();
    assert_eq!(arrive(&mut e), None);
    assert_eq!(e.state.rip, G + 16);

    e.memory.write(G, &[0xcc]).unwrap();
    for _ in 0..3 {
        assert_eq!(arrive(&mut e), breakpoint);
    }
    e.memory.write(G, &[0xff, 0xc0]).unwrap(); // inc eax
    assert_eq!(arrive(&mut e), None);
    assert!(e.code.native.completed);
    assert_eq!((e.state.rip, e.state.regs[0]), (G + 2, 1));
    e.memory.write(G, &[0x0f, 5]).unwrap();
    for _ in 0..3 {
        assert!(matches!(arrive(&mut e), Some(Exit64::Syscall { .. })));
    }
    e.memory.protect(G, 0x4000, Prot::RW.into()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            arrive(&mut e),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(G),
                kind: FaultKind64::Fetch(GuestVa(G)),
            }))
        );
    }
    e.memory.protect(G, 0x4000, Prot::RWX.into()).unwrap();
    assert!(matches!(arrive(&mut e), Some(Exit64::Syscall { .. })));

    // Both pages of a SYSCALL that crosses them are dependencies.
    let crossing = G + 0xfff;
    e.memory.write(crossing, &[0x0f, 5]).unwrap();
    for _ in 0..3 {
        e.state.rip = crossing;
        assert!(matches!(e.dispatch(1), Some(Exit64::Syscall { .. })));
    }
    e.memory.write(crossing + 1, &[0x0b]).unwrap(); // ud2
    e.state.rip = crossing;
    assert_eq!(
        e.dispatch(1),
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(crossing),
            kind: FaultKind64::InvalidInstruction,
        }))
    );
}

// spec: A64-AMD64-1
#[test]
fn known_boundaries_still_wait_for_interrupts_and_budgets() {
    use adv_cpu_core::amd64::Backend64;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
        time::Duration,
    };
    let mut cpu = crate::Amd64Cpu::new(SparseMemory::new(1));
    cpu.executor = executor(&[0x0f, 5]);
    let syscall = Exit64::Syscall {
        rip: GuestVa(G),
        next_rip: GuestVa(G + 2),
    };
    for _ in 0..3 {
        cpu.executor.state.rip = G;
        assert_eq!(cpu.run(None), syscall);
    }
    let flag = Arc::new(AtomicU32::new(adv_sync::pending::INTERRUPT));
    cpu.set_host_interrupt_flag(flag.clone());
    cpu.set_host_interrupts(true);
    cpu.executor.state.rip = G;
    let before = cpu.executor.state.clone();
    assert_eq!(cpu.run(None), Exit64::Interrupted { rip: GuestVa(G) });
    assert_eq!(cpu.executor.state, before);
    flag.store(0, Ordering::Release);
    cpu.set_execution_budget(Some(Duration::ZERO));
    assert!(matches!(cpu.run(None), Exit64::BudgetExceeded { .. }));
    assert_eq!(cpu.executor.state, before);
    cpu.set_execution_budget(None);
    assert_eq!(cpu.run(None), syscall);
}

// spec: A64-AMD64-4, A64-AMD64-1
#[test]
fn asynchronous_promotion_rejects_a_rewritten_head() {
    let mut e = executor(&[0x48, 0x83, 0xc0, 1, 0xeb, 0xfa]); // add rax,1; jmp head
    for _ in 0..super::tier2::HOT {
        assert_eq!(e.dispatch(2), None);
    }
    assert_eq!(e.async_tier2_compilations(), 0);
    assert_eq!(e.state.regs[0], u64::from(super::tier2::HOT));
    e.memory.write(G + 3, &[2]).unwrap();
    assert_eq!(e.dispatch(2), None);
    e.code.native.finish_compilation();
    assert_eq!(e.async_tier2_compilations(), 0);
    assert!(!e.code.native.optimized(G));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut expected = e.state.regs[0];
    while e.async_tier2_compilations() == 0 {
        assert!(std::time::Instant::now() < deadline);
        assert_eq!(e.dispatch(2), None);
        expected += 2;
        std::thread::yield_now();
    }
    assert_eq!(e.async_tier2_compilations(), 1);
    assert_eq!(e.state.regs[0], expected);
    assert_eq!(e.interpreter_fallbacks(), 0);
}

// The head fills three cold traces on one page. The latch and a faulting
// load live on the next, outside the head's initial decode.
const TRACE_BYTES: u64 = crate::policy::amd64::TRACE as u64 * 3;
const ADDS: usize = crate::policy::amd64::TRACE * 3 + 19;
const HEAD: u64 = G + 4096 - TRACE_BYTES * 3;
const LENGTH: u64 = ADDS as u64 + 3;

fn long_loop() -> Amd64Executor {
    let mut code = [0x83, 0xc0, 1].repeat(ADDS); // add eax,1
    code.extend([0x8b, 0x16, 0xff, 0xc9, 0x0f, 0x85]); // mov edx,[rsi]; dec ecx; jne head
    code.extend((-(code.len() as i32 + 4)).to_le_bytes());
    let mut e = executor(&[]);
    e.memory.write(HEAD, &code).unwrap();
    e.state.rip = HEAD;
    e.state.regs[1] = 1000;
    e.state.regs[6] = DATA;
    e
}

fn warm_long_loop(e: &mut Amd64Executor) {
    for offset in [TRACE_BYTES, TRACE_BYTES * 2, TRACE_BYTES * 3, 0] {
        assert_eq!(e.dispatch(None), None);
        assert_eq!(e.state.rip, HEAD + offset);
    }
    for _ in 1..super::tier2::HOT {
        assert_eq!(e.dispatch(None), None);
        assert_eq!(e.state.rip, HEAD);
    }
    let hits = u32::from(super::tier2::HOT);
    assert_eq!(
        e.observed_entries(),
        [0, TRACE_BYTES, TRACE_BYTES * 2, TRACE_BYTES * 3]
            .map(|at| (GuestVa(HEAD + at), if at == 0 { hits } else { 1 }))
    );
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-AMD64-4
#[test]
fn a_full_length_loop_compiles_and_preserves_short_budgets() {
    use crate::policy::tier1::LOOP_LIMIT;
    // ADD builds a deep value chain. INC also carries the incoming CF
    // through every instruction, including the decrement at the end.
    for op in [&[0x83, 0xc0, 1][..], &[0xff, 0xc0]] {
        let mut code = op.repeat(LOOP_LIMIT - 2);
        code.extend([0xff, 0xc9, 0x0f, 0x85]); // dec ecx; jne head
        code.extend((-(code.len() as i32 + 4)).to_le_bytes());
        let mut e = executor(&code);
        e.state.regs[1] = 1000;
        e.state.rflags |= 1;
        for _ in 0..super::tier2::HOT {
            loop {
                assert_eq!(e.dispatch(None), None);
                if e.state.rip == G {
                    break;
                }
            }
        }
        e.code.native.finish_compilation();
        assert!(e.code.native.private(G).is_some());
        let mut oracle = executor(&code);
        let mut head = e.state.clone();
        head.regs[1] = 2;
        let len = LOOP_LIMIT as u64;
        for fuel in [65, 96, 97, len - 1, len, 2 * len] {
            e.state = head.clone();
            oracle.state = head.clone();
            compare_dispatch(&mut e, &mut oracle, fuel, fuel);
        }
        assert_eq!(e.optimized_loop_runs(), 1);
    }
}

// spec: A64-AMD64-1, A64-AMD64-4
#[test]
fn a_backedge_inside_a_forward_chain_promotes_short_visits() {
    let mut e = long_loop();
    // Each call starts below the loop and takes exactly one backedge.
    e.memory.write(G, &[0xb9, 2, 0, 0, 0, 0xe9]).unwrap();
    e.memory
        .write(G + 6, &((HEAD - G - 10) as u32).to_le_bytes())
        .unwrap();
    let end = HEAD + ADDS as u64 * 3 + 2 + 2 + 6;
    e.memory.write(end, &[0xcc]).unwrap();
    for _ in 0..2 * super::tier2::HOT {
        e.state.rip = G;
        while e.state.rip != end {
            assert_eq!(e.dispatch(None), None);
        }
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(HEAD));
}

// spec: A64-AMD64-3, A64-AMD64-4
#[test]
fn short_successful_visits_stop_paying_for_private_loop_entry() {
    let mut e = long_loop();
    // The load controls the backedge, so admission cannot predict the trip
    // count. Warm it with many iterations, then exit after a single one.
    let test = HEAD + ADDS as u64 * 3 + 2;
    e.memory.write(test, &[0x84, 0xd2]).unwrap(); // test dl,dl
    e.memory.write(DATA, &[1]).unwrap();
    warm_long_loop(&mut e);
    e.code.native.finish_compilation();
    assert!(e.code.native.private(HEAD).is_some());
    e.memory.write(DATA, &[0]).unwrap();
    for _ in 0..512 {
        e.state.rip = HEAD;
        assert_eq!(e.dispatch(None), None);
        assert_eq!(e.state.rip, test + 8);
    }
    assert!(e.optimized_loop_runs() > 0);
    assert!(e.code.native.joined(HEAD));
    let runs = e.optimized_loop_runs();
    e.state.rip = HEAD;
    assert_eq!(e.dispatch(None), None);
    assert_eq!(e.optimized_loop_runs(), runs);
}

// spec: A64-AMD64-1, A64-AMD64-4
#[test]
fn a_checked_rebuild_keeps_the_external_latch() {
    let mut e = long_loop();
    // Replace two adds with a stack load and two nops.
    e.memory
        .write(HEAD, &[0x8b, 0x44, 0x24, 0xf8, 0x90, 0x90])
        .unwrap();
    for _ in 0..4 {
        assert_eq!(e.dispatch(None), None);
    }
    assert_eq!(e.state.rip, HEAD);
    // An unaligned, readable stack forces a checked rebuild of the head.
    e.state.regs[4] = SP - 1;
    assert_eq!(e.dispatch(None), None);
    e.state.regs[4] = SP;
    for _ in 0..super::tier2::HOT {
        assert_eq!(e.dispatch(None), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(HEAD));
}

// spec: A64-AMD64-1, A64-AMD64-4
#[test]
fn a_cold_second_backedge_does_not_hide_the_hot_latch() {
    let mut e = long_loop();
    let other = HEAD + TRACE_BYTES * 4 + 200;
    e.memory.write(other, &[0xe9]).unwrap();
    e.memory
        .write(
            other + 1,
            &((HEAD.wrapping_sub(other + 5)) as i32).to_le_bytes(),
        )
        .unwrap();
    for offset in [TRACE_BYTES, TRACE_BYTES * 2, TRACE_BYTES * 3, 0] {
        assert_eq!(e.dispatch(None), None);
        assert_eq!(e.state.rip, HEAD + offset);
    }
    e.state.rip = other;
    assert_eq!(e.dispatch(1), None);
    assert_eq!(e.state.rip, HEAD);
    for _ in 1..super::tier2::HOT {
        assert_eq!(e.dispatch(None), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(HEAD));
}

// spec: A64-AMD64-1, A64-AMD64-4
#[test]
fn a_rejected_hot_edge_keeps_the_later_loop_candidate() {
    let mut e = long_loop();
    let other = HEAD + TRACE_BYTES * 4 + 200;
    e.memory.write(other, &[0xe9]).unwrap();
    e.memory
        .write(
            other + 1,
            &((HEAD.wrapping_sub(other + 5)) as i32).to_le_bytes(),
        )
        .unwrap();
    for _ in 0..4 {
        assert_eq!(e.dispatch(None), None);
    }
    // The second edge lies beyond the loop's own backward branch. Make
    // only that edge and the head hot, then run the loop itself.
    for _ in 0..super::tier2::HOT {
        e.state.rip = other;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.dispatch(crate::policy::amd64::TRACE as u64), None);
    }
    e.state.rip = HEAD;
    for _ in 0..super::tier2::HOT {
        assert_eq!(e.dispatch(LENGTH), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(HEAD));
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-AMD64-4
#[test]
fn hot_link_promotes_four_cold_traces_and_preserves_the_tail() {
    let mut e = long_loop();
    warm_long_loop(&mut e);
    e.code.native.finish_compilation();
    assert_eq!(e.async_tier2_compilations(), 1);
    let mut oracle = long_loop();
    oracle.state = e.state.clone();
    let work = LENGTH * 32;
    compare_dispatch(&mut e, &mut oracle, work + 17, work);
    assert_eq!(e.optimized_iterations(), 32);
    assert_eq!(
        e.observed_entries()[0],
        (GuestVa(HEAD), 32 + u32::from(super::tier2::HOT))
    );
    for (_, hits) in &e.observed_entries()[1..] {
        assert_eq!(*hits, 1);
    }
    let head = e.state.clone();
    for fuel in [1, 31, 32, 64, 96, LENGTH - 1, LENGTH] {
        e.state = head.clone();
        oracle.state = head.clone();
        compare_dispatch(&mut e, &mut oracle, fuel, fuel);
    }
    e.state = head;
    e.state.regs[6] = SP;
    oracle.state = e.state.clone();
    for _ in 0..ADDS {
        assert_eq!(
            oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
            None
        );
    }
    let exit = oracle.tier0.step(&mut oracle.state, &mut oracle.memory);
    assert!(matches!(exit, Some(Exit64::Fault(_))));
    assert_eq!(e.dispatch(LENGTH), exit);
    assert_eq!(e.state, oracle.state);
    assert_eq!(e.interpreter_fallbacks(), 0);
}

// spec: A64-AMD64-1, A64-AMD64-4
#[test]
fn rewriting_the_last_trace_cancels_a_pending_loop() {
    let mut e = long_loop();
    warm_long_loop(&mut e);
    e.memory.write(G + 4096 + 2, &[2]).unwrap();
    assert_eq!(e.dispatch(1), None);
    e.code.native.finish_compilation();
    assert_eq!(e.async_tier2_compilations(), 0);
    assert!(!e.code.native.optimized(HEAD));
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-AMD64-4
#[test]
fn a_hot_forward_join_spans_unplaced_traces() {
    // test edx,edx; jz tail; 64 adds; tail: stc; 15 adds; dec ecx; jne head
    let mut code = vec![0x85, 0xd2, 0x0f, 0x84, 192, 0, 0, 0];
    code.extend([0x83, 0xc0, 1].repeat(64));
    let tail = G + code.len() as u64;
    code.push(0xf9);
    code.extend([0x83, 0xc0, 1].repeat(15));
    code.extend([0xff, 0xc9, 0x0f, 0x85]);
    code.extend((-(code.len() as i32 + 4)).to_le_bytes());
    let mut e = executor(&code);
    e.state.regs[1] = 1000;
    // Start in the tail, so its patch waits for an unplaced head.
    e.state.rip = tail;
    assert_eq!(e.dispatch(None), None);
    promote(&mut e, 84);
    assert!(e.code.native.joined(G));
    let mut oracle = executor(&code);
    oracle.state = e.state.clone();
    compare_dispatch(&mut e, &mut oracle, 3 * 84, 3 * 20);
    // The original tail now links straight into the whole region.
    e.state.rip = tail;
    e.state.regs[2] = 1;
    oracle.state = e.state.clone();
    compare_dispatch(&mut e, &mut oracle, 18 + 2 * 84, 18 + 2 * 84);
}

// spec: A64-AMD64-3, A64-TR-1
#[test]
fn long_loop_store_branches_reach_their_recovery_sites() {
    let mut code = [0x89, 0x06].repeat(256); // mov [rsi],eax
    code.extend([0xff, 0xc9, 0x0f, 0x85]); // dec ecx; jne head
    code.extend((-(code.len() as i32 + 4)).to_le_bytes());
    let mut e = executor(&code);
    let insns = super::tier2::recover(&mut e.memory, G, G + 514).unwrap();
    let unit = super::tier1::compile(
        &insns,
        e.memory.aperture().map(Into::into),
        adv_cpu_core::HostFeatures::get(),
        true,
        0,
        false,
        &[],
    );
    assert_eq!(unit.sites.len(), 256);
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
        let unit = super::tier1::compile(
            &trace,
            e.memory.aperture().map(Into::into),
            profile,
            true,
            0,
            false,
            &[],
        );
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
        promote(&mut e, 320);
        assert_eq!(e.dispatch(320), None);
        assert!(e.code.native.completed);
        assert_eq!(e.state, oracle.state, "{profile}");
        let mut expected = [0; 16];
        let mut actual = [0; 16];
        oracle.memory.read(SP - 16, &mut expected).unwrap();
        e.memory.read(SP - 16, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-CTL-10
#[test]
fn direct_leaf_shares_fuel_and_keeps_the_guest_slot() {
    let head = [
        0xff, 0xc1, 0xe8, 121, 0, 0, 0, // inc ecx; call leaf
        0x83, 0xd0, 0, 0x48, 0x8b, 0x54, 0x24, 0xf8, 0xcc, // adc eax,0; mov rdx,[rsp-8]; int3
    ];
    let leaf = G + 128;
    let mut e = executor(&head);
    let mut oracle = executor(&head);
    for cpu in [&mut e, &mut oracle] {
        // add eax,1; mov r8,[rsp]; ret
        cpu.memory
            .write(leaf, &[0x83, 0xc0, 1, 0x4c, 0x8b, 4, 0x24, 0xc3])
            .unwrap();
    }
    let mut hints = [G].into_iter();
    while e.prepare_entries(|| hints.next()) {
        std::thread::yield_now();
    }
    assert_eq!(e.prepared_entries(G..leaf).placed, 1);
    let mut start = e.state.clone();
    start.regs[0] = u64::from(u32::MAX);
    for fuel in [7, 1, 3, 4, 5, 6, 2] {
        e.state = start.clone();
        oracle.state = start.clone();
        let before = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, fuel, fuel);
        assert_eq!(e.charged_instructions() - before, fuel);
        if fuel >= 2 {
            let mut slot = [0; 8];
            e.memory.read(SP - 8, &mut slot).unwrap();
            assert_eq!(u64::from_le_bytes(slot), G + 7);
        }
    }
    assert_eq!(e.observed_entries(), [(GuestVa(G), 7)]);
    // A misaligned slot needs a checked rebuild. Both interior entries
    // now exist independently, but the installed path remains the same.
    for rip in [leaf, G + 7] {
        e.state.rip = rip;
        assert_eq!(e.step(), None);
    }
    start.regs[4] -= 1;
    e.state = start.clone();
    oracle.state = start.clone();
    compare_dispatch(&mut e, &mut oracle, 7, 7);
    // Leaf bytes are outside the interval from the head to the last RIP.
    for cpu in [&mut e, &mut oracle] {
        cpu.memory.write(leaf + 2, &[2]).unwrap();
        cpu.state = start.clone();
    }
    compare_dispatch(&mut e, &mut oracle, 7, 7);
    assert_eq!(e.observed_entries(), [(GuestVa(G), 1)]);
}

// spec: A64-AMD64-1, A64-CTL-10, A64-FLAG-3, A64-CTL-7
#[test]
fn stitched_cross_page_frames_keep_their_slots_flags_and_budget() {
    let wrapper = G + 0x1ffe;
    let leaf = G + 0x3000;
    // test edi,edi; jne out; call wrapper; adc edx,0; jne out; int3
    let code = [
        0x85, 0xff, 0x75, 24, 0xe8, 0xf5, 0x1f, 0, 0, 0x83, 0xd2, 0, 0x75, 16, 0xcc,
    ];
    let mut e = executor(&code);
    let mut oracle = executor(&code);
    for cpu in [&mut e, &mut oracle] {
        // push rbx; test ecx,ecx; jne out; call leaf; pop rbx; ret
        cpu.memory
            .write(
                wrapper,
                &[
                    0x53, 0x85, 0xc9, 0x75, 20, 0xe8, 0xf8, 0x0f, 0, 0, 0x5b, 0xc3,
                ],
            )
            .unwrap();
        cpu.memory.write(leaf, &[0x83, 0xc0, 1, 0xc3]).unwrap(); // add eax,1; ret
    }
    let mut start = e.state.clone();
    start.regs[0] = u64::from(u32::MAX);
    start.regs[3] = 37;
    // Both the wrapper and the continuation are already placed.
    for rip in [wrapper, G + 9] {
        e.state.rip = rip;
        assert_eq!(e.dispatch(1), None);
    }
    let full = 13;
    for fuel in (1..=full).rev() {
        e.state = start.clone();
        oracle.state = start.clone();
        let before = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, fuel, fuel);
        assert_eq!(e.charged_instructions() - before, fuel);
        let mut actual = [0; 24];
        let mut expected = [0; 24];
        e.memory.read(SP - 24, &mut actual).unwrap();
        oracle.memory.read(SP - 24, &mut expected).unwrap();
        assert_eq!(actual, expected);
    }
    assert_eq!(
        e.observed_entries(),
        [
            (GuestVa(G), super::tier2::HOT.into()),
            (GuestVa(G + 9), 1),
            (GuestVa(wrapper), 1)
        ]
    );
    for (reg, steps) in [(7, 2), (1, 6)] {
        e.state = start.clone();
        e.state.regs[reg] = 1;
        oracle.state = e.state.clone();
        let before = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, full, steps);
        assert_eq!(e.charged_instructions() - before, steps);
    }
    // A changed interior page invalidates both the entry and its prefixes.
    for cpu in [&mut e, &mut oracle] {
        cpu.memory.write(leaf + 2, &[2]).unwrap();
        cpu.state = start.clone();
    }
    compare_dispatch(&mut e, &mut oracle, 8, 8);
    assert_eq!(e.observed_entries().first(), Some(&(GuestVa(G), 1)));
}

// spec: A64-AMD64-1, A64-FLAG-3, A64-CTL-7
#[test]
fn stitched_indirect_call_follows_the_loaded_target_once() {
    use crate::policy::amd64::HOT;
    let leaf = G + 4096;
    for operand in [0x16, 0xd6] {
        // cmp rsp,rax; call [rsi] or rsi; adc eax,0; int3
        let code = [0x48, 0x39, 0xc4, 0xff, operand, 0x83, 0xd0, 0, 0xcc];
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        let mut start = e.state.clone();
        start.regs[0] = SP;
        start.regs[6] = if operand == 0x16 { SP - 8 } else { leaf };
        for cpu in [&mut e, &mut oracle] {
            // cmp edi,0; jne out; inc ebx; ret
            cpu.memory
                .write(leaf, &[0x83, 0xff, 0, 0x75, 12, 0xff, 0xc3, 0xc3])
                .unwrap();
            cpu.memory.write(SP - 8, &leaf.to_le_bytes()).unwrap();
        }
        for _ in 0..HOT {
            e.state.rip = leaf;
            assert_eq!(e.dispatch(1), None);
        }
        e.state = start.clone();
        oracle.state = start.clone();
        compare_dispatch(&mut e, &mut oracle, 7, 7);
        assert_eq!(
            e.observed_entries(),
            [(GuestVa(leaf), HOT.into()), (GuestVa(G), 1)]
        );
        // The pushed return address overwrites the memory target itself.
        let other = leaf + 128;
        for cpu in [&mut e, &mut oracle] {
            cpu.state = start.clone();
            if operand == 0x16 {
                cpu.memory.write(SP - 8, &other.to_le_bytes()).unwrap();
            } else {
                cpu.state.regs[6] = other;
            }
        }
        let before = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, 7, 2);
        assert_eq!(e.charged_instructions() - before, 2);
        assert_eq!(e.code.native.depth(), 1);
    }
}

// spec: A64-AMD64-1, A64-CTL-7
#[test]
fn both_arms_of_a_leaf_rejoin_before_the_same_return() {
    let code = [
        0xe8, 3, 0, 0, 0, 0xff, 0xc3, 0xcc, // call leaf; inc ebx; int3
        0x85, 0xc9, 0x74, 2, 0xff, 0xc0, 0xc3, // test ecx,ecx; je ret; inc eax; ret
    ];
    let mut e = executor(&code);
    let mut oracle = executor(&code);
    for argument in [0, 1] {
        for cpu in [&mut e, &mut oracle] {
            cpu.state.rip = G;
            cpu.state.regs[1] = argument;
        }
        let charged = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, 6, 5 + argument);
        assert_eq!(e.charged_instructions() - charged, 5 + argument);
    }
    assert_eq!(e.observed_entries(), [(GuestVa(G), 2)]);
}

// spec: A64-AMD64-1, A64-CTL-10
#[test]
fn bounded_calls_replay_the_installed_path() {
    use crate::policy::amd64::TRACE;
    let leaf = G + 512;
    for (caller, warm) in [
        (TRACE - 9, false),
        (TRACE - 9, true),
        (TRACE - 8, false),
        (TRACE - 5, false),
        (TRACE - 4, false),
    ] {
        let mut code = [0x48, 0xff, 0xc1].repeat(caller - 1); // inc rcx
        let next = code.len() as u32 + 5;
        code.push(0xe8);
        code.extend((512 - next).to_le_bytes());
        code.extend([0x83, 0xd0, 0].repeat(4)); // adc eax,0
        code.push(0xcc);
        let body = [0x83, 0xc0, 1, 0x01, 0xc2, 0x4c, 0x8b, 4, 0x24, 0xc3];
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        for cpu in [&mut e, &mut oracle] {
            cpu.memory.write(leaf, &body).unwrap();
        }
        if warm {
            let mut hints = [G].into_iter();
            while e.prepare_entries(|| hints.next()) {
                std::thread::yield_now();
            }
            assert_eq!(e.prepared_entries(G..leaf).placed, 1);
        }
        let mut start = e.state.clone();
        start.regs[0] = u64::from(u32::MAX);
        let joined = caller + 4 < TRACE;
        let count = (caller
            + if caller + 8 < TRACE {
                8
            } else if joined {
                4
            } else {
                0
            }) as u64;
        // Every bounded prefix stops exactly where the interpreter does.
        for fuel in [count].into_iter().chain(1..count) {
            e.state = start.clone();
            oracle.state = start.clone();
            let before = e.charged_instructions();
            compare_dispatch(&mut e, &mut oracle, fuel, fuel);
            assert_eq!(e.charged_instructions() - before, fuel);
        }
        assert_eq!(
            e.observed_entries(),
            [(GuestVa(G), super::tier2::HOT.into())]
        );
        // A write to the leaf retires only a caller that repeats it.
        e.memory.write(leaf + 2, &[2]).unwrap();
        e.state = start.clone();
        e.state.rip = leaf + 9;
        e.state.regs[4] = SP - 8;
        assert_eq!(e.step(), None);
        assert_eq!(e.code.native.ready(&e.memory, G), !joined);
    }
}

// spec: A64-AMD64-1, A64-FLAG-3, A64-MEM-5
#[test]
fn direct_leaf_checks_changed_returns_and_recovers_faults() {
    let code = [
        0xe8, 4, 0, 0, 0, 0x83, 0xe8, 7, 0xcc, // call leaf; sub eax,7; int3
        0x83, 0xc0, 1, 0x48, 0x89, 0x17, 0xc3, // add eax,1; mov [rdi],rdx; ret
    ];
    for (sp, dst, target, steps) in [
        (SP, SP - 8, G + 5 + (1 << 32), 4),
        (SP, SP - 8, 1 << 47, 4),
        (SP, SP, G + 5, 3),
        (DATA, SP - 8, G + 5, 1),
    ] {
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        e.state.regs[0] = u64::from(u32::MAX);
        e.state.regs[2] = target;
        e.state.regs[4] = sp;
        e.state.regs[7] = dst;
        oracle.state = e.state.clone();
        let mut exit = None;
        for _ in 0..steps {
            exit = oracle.tier0.step(&mut oracle.state, &mut oracle.memory);
        }
        assert_eq!(e.dispatch(5), exit);
        assert_eq!(e.state, oracle.state);
        assert_eq!(e.code.native.depth(), 0);
    }
}

// spec: A64-CTL-4, A64-CTL-5, A64-AMD64-1
#[test]
fn direct_calls_return_only_through_the_matching_fiber_and_slot() {
    for profile in profiles() {
        let mut e = executor(&[
            0xe8, 6, 0, 0, 0, // call target
            0xb8, 7, 0, 0, 0, 0xcc, // mov eax,7; int3
            0x48, 0xff, 0xc0, 0xc2, 0, 0, // target: inc rax; ret 0 (out of line)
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

// spec: A64-AMD64-1
#[test]
fn an_empty_shadow_stack_misses_even_at_zero_slot_and_rip() {
    let mut e = executor(&[0xc3]);
    e.memory.map_zeroed(0, 4096, Prot::RW.into()).unwrap();
    e.state.regs[4] = 0;
    assert_eq!(e.dispatch(1), None);
    assert!(e.code.native.completed);
    assert_eq!((e.state.rip, e.state.regs[4]), (0, 8));
    assert_eq!(e.code.native.depth(), 0);
}

// spec: A64-AMD64-1
#[test]
fn ret_cleanup_commits_once_with_or_without_a_complete_fiber_slot() {
    for size in [7, 8] {
        for cleanup in [0u16, 4088, 4095, u16::MAX] {
            let [lo, hi] = cleanup.to_le_bytes();
            let mut e = executor(&[0xe8, 1, 0, 0, 0, 0xcc, 0xc2, lo, hi]);
            e.set_stack_bounds(SP - 8..SP - 8 + size);
            assert_eq!(e.dispatch(1), None);
            assert_eq!(e.code.native.depth(), usize::from(size == 8));
            assert_eq!(e.dispatch(1), None);
            assert_eq!(
                (e.state.rip, e.state.regs[4]),
                (G + 5, SP + u64::from(cleanup))
            );
            assert_eq!(e.code.native.depth(), 0);
        }
    }
}

// spec: A64-AMD64-1
#[test]
fn a_call_at_the_canonical_boundary_cannot_predict_a_faulting_return() {
    let mut e = executor(&[]);
    let hole = 1 << 47;
    e.memory
        .map_zeroed(hole - 4096, 4096, Prot::RWX.into())
        .unwrap();
    e.memory.write(hole - 16, &[0xc3]).unwrap();
    e.memory
        .write(hole - 5, &[0xe8, 0xf0, 0xff, 0xff, 0xff])
        .unwrap();
    e.state.rip = hole - 5;
    assert_eq!(e.dispatch(1), None);
    assert_eq!(e.code.native.depth(), 0);
    assert_eq!(e.state.rip, hole - 16);
    assert_eq!(
        e.dispatch(1),
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(hole - 16),
            kind: FaultKind64::GeneralProtection,
        }))
    );
    assert_eq!(e.state.regs[4], SP - 8);
    assert_eq!(e.fault_address(), Some(GuestVa(hole)));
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

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn sparse_simd_checks_alignment_before_access() {
    for op in [0x28, 0x29] {
        let mut memory = SparseMemory::new(2);
        memory.map_zeroed(G, 4096, Prot::RWX.into()).unwrap();
        memory.map_zeroed(DATA, 4096, Prot::RW.into()).unwrap();
        memory.write(G, &[0x0f, op, 0]).unwrap(); // movaps load or store
        let mut e = Amd64Executor::new(memory);
        e.state.rip = G;
        e.state.regs[0] = DATA + 1;
        e.state.xmm[0] = [0xff; 16];
        let before = e.state.clone();
        assert_eq!(
            e.dispatch(1),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(G),
                kind: FaultKind64::GeneralProtection,
            }))
        );
        assert_eq!(e.state, before);
        let mut bytes = [0; 16];
        e.memory.read(DATA + 1, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 16]);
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
    promote(&mut cpu.executor, 3);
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
            promote(&mut e, 3);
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
                if n == usize::from(super::tier2::HOT) {
                    e.code.native.finish_compilation();
                }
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

// spec: A64-AMD64-2
#[test]
fn guest_store_and_full_fences_emit_inner_shareable_barriers() {
    // sfence; mfence; nop; int3
    let mut e = executor(&[0x0f, 0xae, 0xf8, 0x0f, 0xae, 0xf0, 0x90, 0xcc]);
    let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
    let unit = super::tier1::compile(&trace, None, H::EMPTY, false, 0, false, &[]);
    assert_eq!(
        &unit.words[unit.offsets[0]..unit.offsets[2]],
        &[0xd503_3abf, 0xd503_3bbf]
    );
}

// spec: A64-AMD64-2
#[test]
fn one_slice_redirects_all_distinct_shared_sites() {
    use super::memory::FAULT_THRESHOLD;
    // mov [rdi],rax; mov rdx,[rdi]; mov [rdi+8],rdx; jmp head
    let mut e = executor(&[
        0x48, 0x89, 7, 0x48, 0x8b, 0x17, 0x48, 0x89, 0x57, 8, 0xeb, 0xf4,
    ]);
    let shared = SP + 0x4000;
    let view = e.memory.map_shared(shared, 4096, Prot::RW.into()).unwrap();
    e.state.regs[7] = shared;
    // Reaching FAULT_THRESHOLD faults redirects all 3 distinct shared sites.
    e.state.regs[0] = 17;
    for _ in 0..FAULT_THRESHOLD {
        assert_eq!(e.dispatch(4), None);
    }
    assert_eq!(e.code.native.faults, 3 * usize::from(FAULT_THRESHOLD));
    assert_eq!(view.load_u8(8), 17);
    // Subsequent slice runs with zero additional faults.
    e.state.regs[0] = 42;
    assert_eq!(e.dispatch(4), None);
    assert_eq!(e.code.native.faults, 3 * usize::from(FAULT_THRESHOLD));
    assert_eq!(view.load_u8(8), 42);
}

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn redirected_rep_keeps_neon_blocks_on_shared_then_private_pages() {
    for (op, streams) in [(0xab, 1), (0xa5, 2)] {
        let mut e = executor(&[0xf3, 0x48, op, 0xcc]); // rep stosq / movsq
        let shared = SP + 0x4000;
        let view = e.memory.map_shared(shared, 8192, Prot::RW.into()).unwrap();
        // Reuse the patched RIP on private pages that have no TLB entries.
        for (src, seed) in [(shared, 17), (shared, 42), (DATA, 73)] {
            let dst = src + 4096;
            e.state.rip = G;
            e.state.regs[0] = 0x0123_4567_89ab_cd00 | seed;
            e.state.regs[1] = 512;
            e.state.regs[6] = src;
            e.state.regs[7] = dst;
            let expected = if streams == 1 {
                e.state.regs[0].to_le_bytes().repeat(512)
            } else {
                (0..4096).map(|i| (i + seed) as u8).collect()
            };
            e.memory.write(src, &expected).unwrap();
            assert_eq!(e.dispatch(512), None);
            assert_eq!(e.state.regs[7], dst + 4096);
            assert_eq!(e.state.regs[1], 0);
            // One direct fault per 64-byte block per stream on the first
            // slice, then none. Scalar recovery would fault per qword.
            assert_eq!(e.code.native.faults, 64 * streams);
            assert_eq!(e.code.native.rep_blocks, 64);
            let mut bytes = [0; 4096];
            if src == shared {
                view.copy_into(4096, &mut bytes);
            } else {
                e.memory.read(dst, &mut bytes).unwrap();
            }
            assert_eq!(bytes.as_slice(), expected);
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
    promote(&mut e, 2);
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

// spec: A64-CTL-10, A64-AMD64-4, WINE-SYS-20
#[test]
fn code_in_a_file_view_dies_with_another_spaces_store() {
    use adv_cpu_core::shared_memory::SharedAllocation;
    use std::os::{fd::AsFd, unix::fs::FileExt};
    const VIEW: u64 = SP + 0x4000;
    let path = std::env::temp_dir().join(format!("adv-view-code-{}", std::process::id()));
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(4096).unwrap();
    let view = || SharedAllocation::map_file(file.as_fd(), 0, 4096, true).unwrap();
    let mut peer = SparseMemory::new(1);
    peer.map_existing_shared(G, 4096, Prot::RW.into(), view())
        .unwrap();
    for (copied, compiled) in [(false, false), (false, true), (true, false), (true, true)] {
        // add rax,1; dec rcx; jne head; int3
        let code = [0x48, 0x83, 0xc0, 1, 0x48, 0xff, 0xc9, 0x75, 0xf7, 0xcc];
        file.write_all_at(&code, 0).unwrap();
        let mut e = executor(&[]);
        let rx = Prot::RX.into();
        if copied {
            e.memory.map_copy_on_write(VIEW, 4096, rx, view())
        } else {
            e.memory.map_existing_shared(VIEW, 4096, rx, view())
        }
        .unwrap();
        e.state.rip = VIEW;
        e.state.regs[1] = 1 << 20;
        for _ in 0..super::tier2::HOT {
            assert_eq!(e.dispatch(3), None);
        }
        if compiled {
            e.code.native.finish_compilation();
            assert!(e.code.native.optimized(VIEW));
        }
        // A refresh without a store keeps all of it.
        e.memory.refresh_shared_code();
        assert!(e.code.native.ready(&e.memory, VIEW));

        peer.write(G + 3, &[2]).unwrap();
        e.memory.refresh_shared_code();
        assert!(!e.code.native.ready(&e.memory, VIEW));
        e.state.rip = VIEW;
        e.state.regs[0] = 0;
        e.state.regs[1] = 4;
        assert_eq!(e.dispatch(3), None);
        assert_eq!(e.state.regs[0], 2);
        // The request of the old bytes may still finish.
        e.code.native.finish_compilation();
        assert!(!e.code.native.optimized(VIEW));
        while e.dispatch(None).is_none() {}
        assert_eq!(e.state.rip, VIEW + 9);
        assert_eq!(e.state.regs[0], 8);
    }
}

// spec: A64-AMD64-2, A64-MEM-11
#[test]
fn shared_tlb_through_both_ways_matches_tier0_until_revoked() {
    // mov [rdi],rax; mov rdx,[rdi]; add rdi,8; jmp head
    let code = [
        0x48, 0x89, 7, 0x48, 0x8b, 0x17, 0x48, 0x83, 0xc7, 8, 0xeb, 0xf4,
    ];
    for base in [SP + 0x4000, 0x7fff_1234_0000] {
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        let at = base + 4096 + 24;
        let map = |cpu: &mut Amd64Executor| {
            let view = cpu.memory.map_shared(base, 8192, Prot::RWX.into()).unwrap();
            // Put the second shared page in way one. A checked call would
            // refill it and displace the other tag from way zero.
            cpu.memory
                .map_zeroed(base + 4096 + (4 << 20), 4096, Prot::RW.into())
                .unwrap();
            cpu.state.regs[7] = at;
            view
        };
        let view = map(&mut e);
        map(&mut oracle);
        for value in 1..=u64::from(super::tier2::HOT) + 1 {
            e.state.regs[0] = value * 0x0102_0304_0506_0708;
            oracle.state.regs[0] = e.state.regs[0];
            compare_dispatch(&mut e, &mut oracle, 4, 4);
            e.code.native.finish_compilation();
            let mut bytes = [0; 8];
            view.copy_into((e.state.regs[7] - base - 8) as usize, &mut bytes);
            assert_eq!(bytes, e.state.regs[0].to_le_bytes());
        }
        assert!(e.code.native.optimized(G));
        let n = (at >> 12) as usize & 1023;
        // SAFETY: the owner is stopped and the table stays live.
        let tlb = unsafe { &*e.memory.native_tlb() };
        assert_eq!(tlb.read[n][1][0], at >> 12);
        assert_eq!(
            tlb.write[n][1][0] & !super::memory::TLB_EXTERNAL_TAG,
            at >> 12
        );
        let saved = view.load_u8(4096 + 24);
        e.state.regs[7] = at;
        e.state.regs[0] = 0;
        e.memory
            .protect(base + 4096, 4096, Prot::READ.into())
            .unwrap();
        for _ in 0..2 {
            assert!(matches!(e.dispatch(4), Some(Exit64::Fault(Fault64 {
                kind: FaultKind64::Write(GuestVa(addr)), ..
            })) if addr == at));
            if e.memory.page_permissions(base).is_some() {
                e.memory.unmap(base, 8192).unwrap();
            }
        }
        drop(e);
        assert_eq!(view.load_u8(4096 + 24), saved);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn mixed_stack_pairs_redirect_to_full_tlb_hits() {
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    let mut e = executor(&[
        0x48, 0x89, 0x04, 0x24, 0x48, 0x89, 0x54, 0x24, 8, // store rax,rdx
        0x4c, 0x8b, 0x04, 0x24, 0x4c, 0x8b, 0x4c, 0x24, 8, // load r8,r9
        0xeb, 0xec,
    ]);
    e.state.regs[4] = SP - 16;
    promote(&mut e, 5);
    e.memory
        .protect(SP - 8192, 4096, Default::default())
        .unwrap();
    e.memory.fill_tlb(SP - 16);
    let threshold = usize::from(super::memory::FAULT_THRESHOLD);
    for round in 0..threshold {
        let value = 23 + round as u64;
        e.state.regs[0] = value;
        e.state.regs[2] = value + 1;
        assert_eq!(e.dispatch(5), None);
        assert_eq!(e.state.rip, G);
        assert_eq!(&e.state.regs[8..10], &[value, value + 1]);
        assert_eq!(e.code.native.faults, 2 * (round + 1));
    }
    e.state.regs[0] = 42;
    e.state.regs[2] = 43;
    assert_eq!(e.dispatch(5), None);
    assert_eq!(e.state.rip, G);
    assert_eq!(&e.state.regs[8..10], &[42, 43]);
    assert_eq!(e.code.native.faults, 2 * threshold);
    // A cold pair must resume at the second MOV after checking only the first.
    e.memory.protect(SP - 4096, 4096, Prot::RW.into()).unwrap();
    e.state.regs[0] = 99;
    e.state.regs[2] = 100;
    assert_eq!(e.dispatch(5), None);
    assert_eq!(e.state.rip, G + 4);
    let mut bytes = [0; 16];
    e.memory.read(SP - 16, &mut bytes).unwrap();
    assert_eq!(
        bytes.as_slice(),
        [99u64, 43].map(u64::to_le_bytes).as_flattened()
    );
}

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn mixed_indirect_call_target_and_return_slot_redirect_once() {
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    for guard in [SP - 8192, DATA + 4096] {
        // nop; call [rsi]; dec rcx; jnz call; int3; add edx,1; ret
        let mut e = executor(&[
            0x90, 0xff, 0x16, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc, 0x83, 0xc2, 1, 0xc3,
        ]);
        e.state.regs[1] = 32;
        e.state.regs[6] = DATA;
        e.memory.write(DATA, &(G + 9).to_le_bytes()).unwrap();
        for rip in [G + 9, G + 3, G + 1] {
            assert_eq!(e.dispatch(32), None);
            assert_eq!(e.state.rip, rip);
        }
        e.memory.protect(guard, 4096, Default::default()).unwrap();
        for _ in 0..2 {
            assert_eq!(e.dispatch(20), None);
        }
        let faults = e.code.native.faults;
        assert!(faults > 0);
        let previous = e.state.regs[2];
        for _ in 0..3 {
            assert_eq!(e.dispatch(20), None);
        }
        assert!(e.state.regs[2] > previous);
        assert_eq!(e.code.native.faults, faults);
        assert_eq!(e.interpreter_fallbacks(), 0);
    }
}

// spec: A64-MEM-5, A64-MEM-7, A64-AMD64-3
#[test]
fn crossing_pair_commits_the_first_guest_store_only() {
    let mut e = executor(&[
        0x48, 0x89, 0x04, 0x24, 0x48, 0x89, 0x54, 0x24, 8, 0xeb, 0xf5,
    ]);
    e.state.regs[4] = SP - 16;
    promote(&mut e, 3);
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
            if mode == u32::from(super::tier2::HOT) {
                e.code.native.finish_compilation();
            }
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
    promote(&mut e, 256);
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
                    if n == super::tier2::HOT {
                        e.code.native.finish_compilation();
                    }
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
        if super::tier2::candidate(&trace) {
            promote(&mut cpu.executor, trace.len() as u64);
        }
        assert_eq!(cpu.run(None), expected, "{profile}");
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
fn indirect_targets_at_equal_page_offsets_stay_linked() {
    let mut e = executor(&[0xff, 0xe0]); // jmp rax
    let targets = [G + 0x1000, G + 0x2000];
    for target in targets {
        e.memory.write(target, &[0x48, 0xff, 0xc3, 0xcc]).unwrap(); // inc rbx; int3
    }
    for target in targets {
        e.state.rip = target;
        assert_eq!(e.dispatch(1), None);
    }
    for target in targets {
        e.state.rip = G;
        e.state.regs[0] = target;
        assert_eq!(e.dispatch(2), None);
        assert_eq!(e.state.rip, target + 3);
    }
    // A different RIP with the same folded index must leave at the target.
    let alias = G + 0x11010;
    assert_eq!(super::shadow::slot(alias), super::shadow::slot(targets[0]));
    e.state.rip = G;
    e.state.regs[0] = alias;
    assert_eq!(e.dispatch(2), None);
    assert_eq!((e.state.rip, e.state.regs[3]), (alias, 4));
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

// spec: A64-AMD64-1, A64-CTL-9, PROC-CLOCK-5
#[test]
fn one_arrival_prepays_several_jumps_and_refunds_the_untaken_suffix() {
    let code = [
        0x85, 0xc9, 0x74, 17, 0xeb, 1, 0xcc, // test ecx,ecx; jz out; jmp next
        0xff, 0xc0, 0xeb, 1, 0xcc, // inc eax; jmp next
        0x90, 0x90, 0x90, 0x90, 0x90, 0xff, 0xc3, 0xcc, // five nops; inc ebx
        0xcc, 0xcc,
    ];
    for (ecx, work) in [(1, 11), (0, 2)] {
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        e.state.regs[1] = ecx;
        oracle.state = e.state.clone();
        let start = e.state.clone();
        for fuel in (1..=11).rev() {
            e.state = start.clone();
            oracle.state = start.clone();
            let before = e.charged_instructions();
            compare_dispatch(&mut e, &mut oracle, fuel, fuel.min(work));
            assert_eq!(e.charged_instructions() - before, fuel.min(work));
        }
        assert_eq!(
            e.observed_entries(),
            [(GuestVa(G), super::tier2::HOT.into())]
        );
    }
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-FLAG-3
#[test]
fn a_short_jump_shares_fuel_and_recovers_flags_in_its_tail() {
    let head = G + 4096 - 9;
    let tail = head + 6;
    let code = [
        0x83, 0xc0, 1, 0xeb, 1, 0xcc, // add eax,1; jmp tail; int3
        0x8b, 0x14, 0x24, 0x83, 0xeb, 1, 0xcc, // mov edx,[rsp]; sub ebx,1; int3
    ];
    let mut e = executor(&[]);
    let mut oracle = executor(&[]);
    for cpu in [&mut e, &mut oracle] {
        cpu.memory.write(head, &code).unwrap();
    }
    let mut start = e.state.clone();
    start.rip = head;
    start.regs[0] = u64::from(u32::MAX);
    start.regs[2] = 42;
    start.regs[4] = SP - 8;
    for fuel in [4, 1, 2, 3] {
        e.state = start.clone();
        oracle.state = start.clone();
        let before = e.charged_instructions();
        compare_dispatch(&mut e, &mut oracle, fuel, fuel);
        assert_eq!(e.charged_instructions() - before, fuel);
    }
    assert_eq!(e.observed_entries(), [(GuestVa(head), 4)]);

    // A separate arrival at the tail must not split the checked rebuild.
    e.state.rip = tail;
    assert_eq!(e.dispatch(2), None);
    start.regs[4] -= 1;
    e.state = start.clone();
    oracle.state = start.clone();
    compare_dispatch(&mut e, &mut oracle, 4, 4);

    // A write on the second page retires both placements.
    start.regs[4] = SP - 8;
    for cpu in [&mut e, &mut oracle] {
        cpu.memory.write(tail + 5, &[2]).unwrap();
        cpu.state = start.clone();
    }
    compare_dispatch(&mut e, &mut oracle, 4, 4);
    assert_eq!(e.observed_entries(), [(GuestVa(head), 1)]);
    start.regs[4] = SP;
    e.state = start.clone();
    oracle.state = start;
    for _ in 0..2 {
        oracle.state.step(&mut oracle.memory).unwrap();
    }
    let exit = oracle.tier0.step(&mut oracle.state, &mut oracle.memory);
    assert!(matches!(exit, Some(Exit64::Fault(_))));
    assert_eq!(e.dispatch(4), exit);
    assert_eq!(e.state.rip, tail);
    assert_eq!(e.state, oracle.state);
}

// spec: A64-AMD64-1, A64-CTL-10
#[test]
fn a_stitched_tail_at_the_address_limit_still_watches_its_code() {
    let mut m = SparseMemory::new(2);
    for page in [0, u64::MAX - 4095] {
        m.map_zeroed(page, 4096, Prot::RWX.into()).unwrap();
    }
    let head = u64::MAX - 3;
    m.write(head, &[0xeb, 1, 0xcc, 0x90]).unwrap(); // jmp to last byte; nop
    m.write(0, &[0x90, 0xcc]).unwrap();
    let mut e = Amd64Executor::new(m);
    e.state.rip = head;
    e.dispatch(3);
    assert!(e.code.native.ready(&e.memory, head));
    e.memory.write(u64::MAX, &[0xcc]).unwrap();
    assert!(!e.observed_entries().iter().any(|e| e.0 == GuestVa(head)));

    // Reaching the trace limit exactly must not reopen the trace at zero.
    const N: usize = crate::translate::front::amd64::TRACE;
    let head = 0u64.wrapping_sub(N as u64);
    e.memory.write(head, &[0x90; N]).unwrap();
    e.memory.write(0, &[0xeb, (head - 2) as u8]).unwrap();
    let (insns, _) = super::kernels::Kernel::discover(&mut e.memory, head);
    assert_eq!(insns.len(), N);
}

// spec: A64-FLAG-2, A64-AMD64-3
#[test]
fn a_jump_out_of_the_trace_keeps_the_flags_of_its_path() {
    // Each tail starts behind the trace: jc +6; mov edx,1; int3;
    // mov edx,2; int3
    const TAIL: [u8; 14] = [0x72, 6, 0xba, 1, 0, 0, 0, 0xcc, 0xba, 2, 0, 0, 0, 0xcc];
    // jz L; `body`; jmp X; L: sub ebx,1; ret; X: tail
    let forward = |body: &[u8]| {
        let mut code = vec![0x74, body.len() as u8 + 2];
        code.extend(body);
        code.extend([0xeb, 4, 0x83, 0xeb, 1, 0xc3]);
        code.extend(TAIL);
        code
    };
    let bodies: [&[u8]; 4] = [
        &[0x83, 0xc0, 1],             // add eax,1
        &[0x83, 0xe8, 1],             // sub eax,1
        &[0x83, 0xf8, 1],             // cmp eax,1
        &[0x83, 0xc0, 1, 0x89, 0xc6], // add eax,1; mov esi,eax
    ];
    for body in bodies {
        let code = forward(body);
        for eax in [0, 1, 0x7fff_ffff, 0xffff_ffff] {
            workload(&code, |e| e.state.regs[0] = eax, &[]);
        }
    }
    let code = forward(bodies[0]);
    let mut e = executor(&code);
    e.state.regs[0] = 0xffff_ffff;
    let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
    // The fallthrough path, to its RET.
    assert_eq!(trace.last().unwrap().ip(), G + 10);
    assert_eq!(e.dispatch(3), None);
    assert!(e.code.native.completed);
    assert_eq!(e.state.rip, G + 11);
    // ZF, AF, PF and CF
    assert_eq!(e.state.rflags & 0x8d5, 0x55);

    // The same in a loop, which both tiers compile: cmp ecx,3; jne L;
    // add eax,1; jmp X; L: sub ebx,1; dec ecx; jne head; int3; X: tail
    let mut code = vec![
        0x83, 0xf9, 3, 0x75, 5, 0x83, 0xc0, 1, 0xeb, 8, 0x83, 0xeb, 1, 0xff, 0xc9, 0x75, 0xef, 0xcc,
    ];
    code.extend(TAIL);
    for eax in [0, 0x7fff_ffff, 0xffff_ffff] {
        workload(
            &code,
            |e| {
                e.state.regs[0] = eax;
                e.state.regs[1] = 90;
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
            let unit = super::tier1::compile(
                &trace,
                e.memory.aperture().map(Into::into),
                profile,
                optimized,
                0,
                false,
                &[],
            );
            let body = |n: usize| &unit.words[unit.offsets[n]..unit.offsets[n + 1]];
            assert_eq!(body(0), [a::add_imm(W, pinned(0), pinned(0), 1, false)]);
            assert_eq!(body(1), [a::subs_imm(W, r(6), pinned(1), 3, false)]);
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
            // A region counts its iterations when it exits.
            let hot = &unit.words[..*unit.offsets.last().unwrap()];
            assert!(!hot.contains(&load));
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
    let unit = super::tier1::compile(
        &trace,
        e.memory.aperture().map(Into::into),
        H::AFP,
        false,
        0,
        false,
        &[],
    );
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

const MAP_LEN: u64 = 16_384;
const OUTPUT: u64 = DATA + MAP_LEN * 16;

fn stream_executor(code: &[u8], width: usize, pages: u64) -> Amd64Executor {
    let mut memory = SparseMemory::with_aperture(pages as usize + 1, GuestVa(G), width).unwrap();
    memory.map_zeroed(G, 4096, Prot::RWX.into()).unwrap();
    memory.write(G, code).unwrap();
    memory
        .map_zeroed(DATA, pages * 4096, Prot::RW.into())
        .unwrap();
    let mut e = Amd64Executor::new(memory);
    e.state.rip = G;
    e.state.regs[1] = MAP_LEN;
    e.state.regs[2] = DATA + MAP_LEN * 4;
    e.state.regs[3] = MAP_LEN;
    e.state.regs[6] = DATA;
    e.state.regs[7] = OUTPUT;
    e.state.regs[8] = 32;
    e.state.rflags = 0xad7;
    e
}

// Warm on separate inputs so the measured round starts at iteration zero.
fn check_map(
    body: &[u8],
    branch: u8,
    setup: impl Fn(&mut Amd64Executor),
    expected: impl Fn(H) -> u64,
) {
    use adv_cpu_core::amd64::{Backend64, Tier0};
    let mut code = body.to_vec();
    code.extend([branch, 0u8.wrapping_sub(body.len() as u8 + 2), 0xcc]);
    let make = |width| stream_executor(&code, width, MAP_LEN * 32 / 4096);
    let mut oracle = make(1 << 20);
    let initial = oracle.state.clone();
    let init = |e: &mut Amd64Executor| {
        e.state = initial.clone();
        let data: Vec<u8> = (0..MAP_LEN * 32).map(|n| (n * 17 + n / 11) as u8).collect();
        e.memory.write(DATA, &data).unwrap();
        setup(e);
    };
    init(&mut oracle);
    let mut tier0 = Tier0::default();
    let mut steps = 0;
    let exit = loop {
        steps += 1;
        if let Some(exit) = tier0.step(&mut oracle.state, &mut oracle.memory) {
            break exit;
        }
    };
    for profile in profiles() {
        // Exercise both the protected aperture and private sparse pages.
        let mut e = make(if profile == H::EMPTY {
            1 << 16
        } else {
            1 << 20
        });
        e.code.native.features = Some(profile);
        promote(&mut e, 256);
        init(&mut e);
        let mut cpu = crate::amd64::Amd64Cpu::new(e.memory);
        cpu.executor.state = e.state;
        cpu.executor.code = e.code;
        let before = cpu.charged_instructions();
        assert_eq!(cpu.run(None), exit, "{profile}");
        // The last trace can end early.
        let charged = cpu.charged_instructions() - before;
        assert!(
            (steps..steps + 256).contains(&charged),
            "{profile}: {charged} for {steps}"
        );
        assert!(cpu.async_tier2_compilations() >= 1);
        assert_eq!(cpu.offloaded_iterations(), expected(profile), "{profile}");
        assert_eq!(cpu.offloaded_loop_runs(), u64::from(expected(profile) != 0));
        assert_eq!(cpu.interpreter_fallbacks(), 0, "{profile}");
        assert_eq!(cpu.executor.state, oracle.state, "{profile}");
        for addr in (G..G + 4096).chain(DATA..DATA + MAP_LEN * 32).step_by(4096) {
            let mut a = [0; 4096];
            let mut b = [0; 4096];
            cpu.executor.memory.read(addr, &mut a).unwrap();
            oracle.memory.read(addr, &mut b).unwrap();
            assert!(a == b, "{profile} page {addr:x}");
        }
    }
}

const MAP: &[u8] = &[
    0x8b, 0x06, // mov eax,[rsi]
    0x6b, 0xc0, 3, // imul eax,eax,3
    0x03, 0x02, // add eax,[rdx]
    0x89, 0x07, // mov [rdi],eax
    0x48, 0x83, 0xc6, 4, 0x48, 0x83, 0xc2, 4, 0x48, 0x83, 0xc7, 4, 0x48, 0xff,
    0xc9, // dec rcx
];

// spec: A64-AMD64-2, A64-AMD64-5
#[test]
fn shared_site_can_later_offload_a_private_stream() {
    // xor dword [rdi+rax*4],5a5a5a5ah; inc eax; cmp eax,ebx; jb head
    let code = [
        0x81, 0x34, 0x87, 0x5a, 0x5a, 0x5a, 0x5a, 0xff, 0xc0, 0x39, 0xd8, 0x72, 0xf3, 0xcc,
    ];
    let mut e = stream_executor(&code, 1 << 20, 80);
    e.memory.unmap(OUTPUT, 4096).unwrap();
    let shared = e.memory.map_shared(OUTPUT, 4096, Prot::RW.into()).unwrap();
    promote(&mut e, 4);
    assert_eq!(shared.load_u8(0), 0x5a);
    e.memory.unmap(OUTPUT, 4096).unwrap();
    e.memory.map_zeroed(OUTPUT, 4096, Prot::RW.into()).unwrap();
    e.state.regs[0] = 0;
    assert_eq!(e.dispatch(4 * MAP_LEN), None);
    assert_eq!(e.offloaded_iterations(), MAP_LEN);
    let mut bytes = [0; 4096];
    e.memory.read(OUTPUT, &mut bytes).unwrap();
    assert_eq!(bytes, [0x5a; 4096]);
    assert_eq!(shared.load_u8(0), 0x5a);
}

// spec: A64-AMD64-2, A64-AMD64-5
#[test]
fn split_adjacent_reads_can_straddle_the_aperture() {
    let code = [
        0x8b, 0x06, // mov eax,[rsi]
        0x03, 0x46, 4, // add eax,[rsi+4]
        0x89, 0x07, // mov [rdi],eax
        0x48, 0x83, 0xc6, 4, 0x48, 0x83, 0xc7, 4, // advance both streams
        0x48, 0xff, 0xc9, 0x75, 0xec, 0xcc, // dec rcx; jne head; int3
    ];
    let mut e = stream_executor(&code, 1 << 17, 80);
    let initial = e.state.clone();
    promote(&mut e, 7);
    e.state = initial;
    // Only the last read of the second stream needs the sparse page.
    e.memory
        .write(DATA + 4 * MAP_LEN - 4, &[2, 0, 0, 0, 3, 0, 0, 0])
        .unwrap();
    assert_eq!(e.dispatch(7 * MAP_LEN), None);
    assert_eq!(e.offloaded_iterations(), MAP_LEN);
    let mut bytes = [0; 4];
    e.memory.read(OUTPUT + 4 * MAP_LEN - 4, &mut bytes).unwrap();
    assert_eq!(u32::from_le_bytes(bytes), 5);
}

// spec: A64-AMD64-5
#[test]
fn split_scalar_maps_match_tier0() {
    check_map(MAP, 0x75, |_| {}, |_| MAP_LEN);
    let indexed = &[
        0x81, 0x34, 0x87, 0x5a, 0x5a, 0x5a, 0x5a, // xor dword [rdi+rax*4],5a5a5a5ah
        0xff, 0xc0, 0x39, 0xd8, // inc eax; cmp eax,ebx
    ];
    for branch in [0x72, 0x7c, 0x75] {
        check_map(indexed, branch, |_| {}, |_| MAP_LEN);
    }
    let reverse = &[
        0x48, 0x83, 0x37, 0x55, // xor qword [rdi],55h
        0x48, 0x83, 0xef, 8, // sub rdi,8
        0x83, 0xe9, 1, // sub ecx,1
    ];
    check_map(
        reverse,
        0x75,
        |e| e.state.regs[7] = OUTPUT + MAP_LEN * 8 - 8,
        |_| MAP_LEN,
    );
}

// spec: A64-AMD64-5
#[test]
fn split_interleaved_fields_only_when_iterations_are_disjoint() {
    for (offset, expected) in [(4, MAP_LEN), (8, 0)] {
        check_map(
            &[
                0x89, 0x0f, // mov [rdi],ecx
                0x89, 0x57, offset, // mov [rdi+offset],edx
                0x48, 0x83, 0xc7, 8, // add rdi,8
                0xff, 0xc9, // dec ecx
            ],
            0x75,
            |_| {},
            |_| expected,
        );
    }
}

// spec: A64-AMD64-5, A64F-FP-5
#[test]
fn split_vector_maps_merge_exceptions_and_recover_exceptional_lanes() {
    let blend = &[
        0x0f, 0x10, 0x06, // movups xmm0,[rsi]
        0x0f, 0x58, 0xc1, // addps xmm0,xmm1
        0x0f, 0x59, 0xc2, // mulps xmm0,xmm2
        0x0f, 0x11, 0x07, // movups [rdi],xmm0
        0x48, 0x83, 0xc6, 16, 0x48, 0x83, 0xc7, 16, 0xff, 0xc9,
    ];
    for (in_place, exceptional) in [(false, false), (true, false), (false, true)] {
        check_map(
            blend,
            0x75,
            |e| {
                e.memory
                    .write(DATA, &vec![0; (MAP_LEN * 16) as usize])
                    .unwrap();
                // Only the first slice raises precision.
                e.memory
                    .write(DATA, &(f32::EPSILON / 2.).to_le_bytes())
                    .unwrap();
                if exceptional {
                    e.memory
                        .write(DATA + MAP_LEN * 13, &1u32.to_le_bytes())
                        .unwrap();
                }
                if in_place {
                    e.state.regs[7] = DATA;
                }
                e.state.xmm[1] = 1f32.to_le_bytes().repeat(4).try_into().unwrap();
                e.state.xmm[2] = 0.5f32.to_le_bytes().repeat(4).try_into().unwrap();
            },
            |h| {
                if h.contains(H::AFP) || !in_place && !exceptional {
                    MAP_LEN
                } else {
                    0
                }
            },
        );
    }
}

// spec: A64-AMD64-5
#[test]
fn split_pitched_widening_pixel_rows() {
    check_map(
        &[
            0xf3, 0x0f, 0x7e, 0x06, // movq xmm0,[rsi]
            0xf3, 0x0f, 0x7e, 0x0f, // movq xmm1,[rdi]
            0x66, 0x0f, 0xe0, 0xc1, // pavgb xmm0,xmm1
            0x66, 0x0f, 0xd6, 0x07, // movq [rdi],xmm0
            0x48, 0x83, 0xc6, 8, 0x48, 0x83, 0xc7, 8, 0xff, 0xc9,
        ],
        0x75,
        |_| {},
        |_| MAP_LEN,
    );
    check_map(
        &[
            0x66, 0x0f, 0x38, 0x30, 0x06, // pmovzxbw xmm0,[rsi]
            0x66, 0x0f, 0xfd, 0xc1, // paddw xmm0,xmm1
            0x66, 0x0f, 0x67, 0xc0, // packuswb xmm0,xmm0
            0xf3, 0x0f, 0x7f, 0x07, // movdqu [rdi],xmm0
            0x4c, 0x01, 0xc6, 0x4c, 0x01, 0xc7, // add rsi,r8; add rdi,r8
            0xff, 0xc9,
        ],
        0x75,
        |e| {
            e.state.regs[1] = MAP_LEN / 2;
            e.state.xmm[1] = 17u16.to_le_bytes().repeat(8).try_into().unwrap();
        },
        |_| MAP_LEN / 2,
    );
}

// spec: A64-AMD64-5, A64-AMD64-2
#[test]
fn split_rejects_aliases_refused_pages_and_short_counts() {
    check_map(MAP, 0x75, |e| e.state.regs[7] = DATA + 4, |_| 0);
    check_map(MAP, 0x75, |e| e.state.regs[1] = 16, |_| 0);
    check_map(
        MAP,
        0x75,
        |e| {
            e.memory
                .protect(OUTPUT + MAP_LEN * 4 - 4096, 4096, Prot::READ.into())
                .unwrap();
        },
        |_| 0,
    );
    check_map(
        MAP,
        0x75,
        |e| {
            e.memory.watch_code(OUTPUT + MAP_LEN * 4 - 4096, 1);
        },
        |_| 0,
    );
    check_map(
        MAP,
        0x75,
        |e| {
            e.memory.unmap(OUTPUT + MAP_LEN * 4 - 4096, 4096).unwrap();
            e.memory
                .map_shared(OUTPUT + MAP_LEN * 4 - 4096, 4096, Prot::RW.into())
                .unwrap();
        },
        |_| 0,
    );
}

// spec: A64-AMD64-5, A64F-FP-5
#[test]
fn exceptional_map_replays_to_the_counter_boundary_then_stays_serial() {
    let code = &[
        0x0f, 0x10, 0x06, 0x0f, 0x58, 0xc1, 0x0f, 0x11, 0x07, // load, addps, store
        0x48, 0x83, 0xc6, 16, 0x48, 0x83, 0xc7, 16, 0x83, 0xc0, 2, 0x39, 0xd8, 0x72, 0xe8,
        0xcc, // add eax,2; cmp eax,ebx; jb head
    ];
    let mut e = stream_executor(code, 1 << 20, 128);
    let mut oracle = stream_executor(code, 1 << 20, 128);
    e.code.native.features = Some(H::EMPTY);
    promote(&mut e, 8);
    e.state = oracle.state.clone();
    for cpu in [&mut e, &mut oracle] {
        cpu.state.regs[3] = MAP_LEN * 2;
        cpu.state.xmm[1] = 1f32.to_le_bytes().repeat(4).try_into().unwrap();
        cpu.memory
            .write(DATA + 16 * 7900, &1u32.to_le_bytes())
            .unwrap();
    }
    let mut tier0 = adv_cpu_core::amd64::Tier0::default();
    for _ in 0..2 {
        assert_eq!(e.dispatch(65_536), None);
        for _ in 0..65_536 {
            assert_eq!(tier0.step(&mut oracle.state, &mut oracle.memory), None);
        }
        assert_eq!(e.state, oracle.state);
        // First round admitted once, second round backed off.
        assert_eq!(e.memory.lease_page_checks, 64);
        assert_eq!(e.code.native.exact_values, 1);
    }
    // Only the exceptional iteration needs any interior dispatches.
    let interior: u32 = e
        .observed_entries()
        .iter()
        .filter(|(rip, _)| rip.0 != G)
        .map(|(_, n)| *n)
        .sum();
    assert!(interior <= 6);
    assert_eq!(e.interpreter_fallbacks(), 0);
    assert_eq!(e.offloaded_loop_runs(), 0);
}

const FILL: &[u8] = &[
    0x89, 0x0f, // mov [rdi],ecx
    0x48, 0x83, 0xc7, 4, // add rdi,4
    0xff, 0xc9, 0x75, 0xf6, 0xcc, // dec ecx; jne head; int3
];

fn fill_executor(pages: u64, width: usize) -> Amd64Executor {
    let mut e = stream_executor(FILL, width, pages);
    e.state.regs[1] = pages * 1024;
    e.state.regs[7] = DATA;
    let initial = e.state.clone();
    promote(&mut e, 4);
    e.state = initial;
    e
}

// spec: A64-AMD64-5, A64-AMD64-3
#[test]
fn split_respects_partial_fuel_and_reuses_helpers() {
    let mut e = fill_executor(48, 1 << 20);
    let mut oracle = stream_executor(FILL, 1 << 20, 48);
    oracle.state = e.state.clone();
    let mut tier0 = adv_cpu_core::amd64::Tier0::default();
    for n in [MAP_LEN, MAP_LEN * 2] {
        assert_eq!(e.dispatch(4 * n + 1), None);
        for _ in 0..4 * n {
            assert_eq!(tier0.step(&mut oracle.state, &mut oracle.memory), None);
        }
        assert_eq!(e.state, oracle.state);
        let mut got = vec![0; 48 * 4096];
        let mut expected = vec![0; got.len()];
        e.memory.read(DATA, &mut got).unwrap();
        oracle.memory.read(DATA, &mut expected).unwrap();
        assert_eq!(got, expected);
    }
    assert_eq!(e.offloaded_loop_runs(), 2);
    assert_eq!(e.offloaded_iterations(), 48 * 1024);
    assert_eq!(
        e.observed_entries(),
        vec![(GuestVa(G), 48 * 1024 + u32::from(super::tier2::HOT))]
    );
}

// spec: A64-AMD64-5
#[test]
fn sparse_fill_scans_only_the_current_round() {
    let mut e = fill_executor(500, 1 << 16);
    let start = e.state.clone();
    e.state.regs[1] = 1024;
    assert_eq!(e.run_slice(), None);
    assert_eq!(e.offloaded_loop_runs(), 0);
    assert_eq!(e.memory.lease_page_checks, 0);

    e.state = start;
    while e.state.rip == G {
        assert_eq!(e.run_slice(), None);
    }
    assert_eq!(e.offloaded_iterations(), 500 * 1024);
    assert_eq!(e.memory.lease_page_checks, 500);
    let mut bytes = vec![0; 500 * 4096];
    e.memory.read(DATA, &mut bytes).unwrap();
    for (i, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(u32::from_le_bytes(*word), 500 * 1024 - i as u32);
    }
    assert_eq!(e.interpreter_fallbacks(), 0);
}

// spec: A64-AMD64-5, A64-AMD64-2
#[test]
fn refused_tail_backs_off_until_mapping_change() {
    let mut e = fill_executor(500, 1 << 22);
    let tail = DATA + 499 * 4096;
    e.memory.protect(tail, 4096, Prot::READ.into()).unwrap();
    let initial = e.state.clone();
    let exit = loop {
        if let Some(exit) = e.run_slice() {
            break exit;
        }
    };
    assert_eq!(
        exit,
        Exit64::Fault(Fault64 {
            rip: GuestVa(G),
            kind: FaultKind64::Write(GuestVa(tail))
        })
    );
    assert_eq!(e.state.regs[1], 1024);
    assert_eq!(e.offloaded_iterations(), 375 * 1024);
    assert!(
        e.memory.lease_page_checks <= 700,
        "{}",
        e.memory.lease_page_checks
    );
    e.memory.protect(tail, 4096, Prot::RW.into()).unwrap();
    e.state = initial;
    assert_eq!(e.run_slice(), None);
    assert_eq!(e.offloaded_iterations(), 500 * 1024);
    assert_eq!(e.interpreter_fallbacks(), 0);
}

// spec: A64-AMD64-5
#[test]
fn split_rejects_carried_values_and_indirect_addresses() {
    for body in [
        &[0x03, 0x06, 0x89, 0x07][..],         // add eax,[rsi]; mov [rdi],eax
        &[0x0f, 0x58, 0xc1, 0x0f, 0x11, 0x07], // addps xmm0,xmm1; movups [rdi],xmm0
        &[0x48, 0x8b, 0x06, 0x89, 0x08],       // mov rax,[rsi]; mov [rax],ecx
        &[0xf0, 0x01, 0x07],                   // lock add [rdi],eax
    ] {
        let mut code = body.to_vec();
        code.extend([
            0x48,
            0x83,
            0xc7,
            16,
            0xff,
            0xc9,
            0x75,
            0u8.wrapping_sub(body.len() as u8 + 8),
        ]);
        let mut e = executor(&code);
        let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
        assert!(super::tier2::candidate(&trace));
        assert!(super::offload::OffloadPlan::classify(&trace).is_none());
    }
}

// spec: A64-AMD64-3, A64-FLAG-2
#[test]
fn direct_zero_branches_keep_exit_and_fuel_flags() {
    use super::abi::pinned;
    use crate::encode::{
        self as a,
        Size::{W, X},
    };
    for profile in profiles() {
        for dec in [&[0x48, 0xff, 0xc9][..], &[0x48, 0x83, 0xe9, 1]] {
            let mut code = vec![0x83, 0xc0, 3]; // add eax,3
            code.extend(dec);
            code.extend([0x75, 0u8.wrapping_sub(code.len() as u8 + 2), 0xcc]);
            let mut e = executor(&code);
            e.code.native.features = Some(profile);
            let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
            let unit = super::tier1::compile(&trace, None, profile, true, 0, false, &[]);
            assert_eq!(
                &unit.words[unit.offsets[1]..unit.offsets[2]],
                &[a::sub_imm(X, pinned(1), pinned(1), 1, false)]
            );
            assert_eq!(
                unit.words[unit.offsets[2]] & 0xff00_001f,
                a::cbz(X, true, pinned(1), 0)
            );
            e.state.regs[0] = u32::MAX as u64 - 29;
            e.state.regs[1] = 19;
            let mut oracle = e.state.clone();
            promote(&mut e, 3);
            for _ in 0..3 * super::tier2::HOT {
                oracle.step(&mut e.memory).unwrap();
            }
            for fuel in [6, 27] {
                for _ in 0..fuel {
                    oracle.step(&mut e.memory).unwrap();
                }
                assert_eq!(e.dispatch(fuel), None);
                assert_eq!(e.state, oracle);
            }
            assert_eq!(e.interpreter_fallbacks(), 0);
        }
        for test in [&[0x85, 0xc9][..], &[0x83, 0xf9, 0]] {
            let mut code = test.to_vec();
            code.extend([0x74, 3, 0x83, 0xc0, 1, 0x83, 0xc2, 1, 0xcc]);
            let mut e = executor(&code);
            let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
            let unit = super::tier1::compile(&trace, None, profile, false, 0, false, &[]);
            assert_eq!(unit.offsets[0], unit.offsets[1]);
            assert_eq!(
                unit.words[unit.offsets[1]] & 0xff00_001f,
                a::cbz(W, false, pinned(1), 0)
            );
            e.code.native.features = Some(profile);
            for value in [0, 1, 1 << 32] {
                e.state.rip = G;
                e.state.regs[1] = value;
                let mut oracle = e.state.clone();
                while oracle.rip != G + code.len() as u64 - 1 {
                    oracle.step(&mut e.memory).unwrap();
                }
                assert_eq!(e.dispatch(4), None);
                assert_eq!(e.state, oracle);
            }
            assert_eq!(e.interpreter_fallbacks(), 0);
        }
    }
}

// spec: A64-AMD64-3
#[test]
fn dword_definitions_elide_only_proven_extensions() {
    let code = [
        0x0f, 0xb6, 0xc1, // movzx eax,cl
        0x89, 0xc0, // mov eax,eax
        0x85, 0xd2, 0x74, 2, // test edx,edx; jz join
        0x89, 0xc3, // mov ebx,eax
        0x89, 0xdb, // join: mov ebx,ebx
        0x48, 0x89, 0xc8, // mov rax,rcx
        0x89, 0xc0, 0xcc, // mov eax,eax
    ];
    for profile in profiles() {
        let mut e = executor(&code);
        let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
        let unit = super::tier1::compile(&trace, None, profile, false, 0, false, &[]);
        let words = |n: usize| unit.offsets[n + 1] - unit.offsets[n];
        assert_eq!((words(0), words(1), words(5), words(7)), (1, 0, 1, 1));
    }
    for choice in [0, 1] {
        workload(
            &code,
            |e| {
                e.state.regs[1] = u64::MAX;
                e.state.regs[2] = choice;
                e.state.regs[3] = 0x1234_5678_9876_5432;
            },
            &[],
        );
    }
}

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn neon_rep_blocks_match_scalar_tails_overlap_direction_and_faults() {
    use super::abi::PTR;
    use crate::encode::{self as a, Index, VReg, VSize::Q};
    use adv_cpu_core::amd64::Tier0;
    for (copy, bytes, code) in [
        (true, 1, &[0xf3, 0xa4, 0xcc][..]),
        (true, 8, &[0xf3, 0x48, 0xa5, 0xcc]),
        (false, 1, &[0xf3, 0xaa, 0xcc]),
        (false, 8, &[0xf3, 0x48, 0xab, 0xcc]),
    ] {
        for profile in profiles() {
            let width = if profile == H::EMPTY {
                1 << 16
            } else {
                1 << 20
            };
            for (src, dst, backward, fault) in [
                (DATA, DATA + 8192, false, false),
                (DATA + 4096 - bytes, DATA + 12288 - bytes, false, false),
                (DATA, DATA + bytes, false, false),
                (DATA + 2048, DATA + 8192, true, false),
                (DATA, SP - 128, false, true),
                (DATA, SP - 125, false, true),
            ] {
                let mut e = with_window(code, width);
                let mut oracle = with_window(code, width);
                e.code.native.features = Some(profile);
                let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
                let unit = super::tier1::compile(
                    &trace,
                    e.memory.aperture().map(Into::into),
                    profile,
                    false,
                    0,
                    false,
                    &[],
                );
                let v = |n| VReg::new(if copy { n } else { 0 });
                for n in [0, 2] {
                    let pair = |op: fn(_, _, _, _, _, _) -> _| {
                        op(Q, Index::Offset, v(n), v(n + 1), PTR, i32::from(n) * 16)
                    };
                    assert!(unit.words.contains(&pair(a::stp_v)));
                    assert_eq!(unit.words.contains(&pair(a::ldp_v)), copy);
                }
                for cpu in [&mut e, &mut oracle] {
                    cpu.state.regs[0] = 0x1234_5678_90ab_cdef;
                    cpu.state.regs[1] = 192 / bytes + 3;
                    cpu.state.regs[6] = src;
                    cpu.state.regs[7] = dst;
                    cpu.state.rflags = if backward { 0x602 } else { 0x202 };
                    let data: Vec<u8> = (0..8192).map(|n| n as u8).collect();
                    cpu.memory.write(DATA, &data).unwrap();
                }
                let mut tier0 = Tier0::default();
                for fuel in [64 / bytes, 256] {
                    let mut exit = None;
                    for _ in 0..fuel {
                        exit = tier0.step(&mut oracle.state, &mut oracle.memory);
                        if exit.is_some() || oracle.state.rip != G {
                            break;
                        }
                    }
                    assert_eq!(e.dispatch(fuel), exit);
                    assert_eq!(e.state, oracle.state, "{profile} {code:x?} {dst:x}");
                    let mut got = vec![0; 32768];
                    let mut expected = vec![0; 32768];
                    e.memory.read(DATA, &mut got).unwrap();
                    oracle.memory.read(DATA, &mut expected).unwrap();
                    assert!(got == expected);
                }
                assert_eq!(e.fault_address().is_some(), fault);
                assert_eq!(e.interpreter_fallbacks(), 0);
            }
        }
    }
}

// spec: A64F-FP-5
#[test]
fn packed_exponent_checks() {
    for (double, op) in [(false, 0x58), (false, 0x59), (true, 0x58), (true, 0x59)] {
        let bytes = [0x66, 0x0f, op, 0xc1, 0xcc];
        for profile in profiles() {
            let mut e = executor(&bytes[usize::from(!double)..]);
            e.code.native.features = Some(profile);
            let insns = crate::translate::front::amd64::trace(&mut e.memory, G);
            let unit = super::tier1::compile(&insns, None, profile, false, 0, false, &[]);
            let words = unit.offsets[1] - unit.offsets[0];
            if profile == H::EMPTY {
                assert!(words <= 18, "packed {double} {op:x}: {words}");
            }
            let (stride, sign, one, tiny, inf) = if double {
                (
                    8,
                    1u64 << 63,
                    1f64.to_bits(),
                    1 << 52,
                    f64::INFINITY.to_bits(),
                )
            } else {
                (
                    4,
                    1 << 31,
                    u64::from(1f32.to_bits()),
                    1 << 23,
                    u64::from(f32::INFINITY.to_bits()),
                )
            };
            for mode in 0..16 {
                for bits in [
                    0,
                    sign,
                    1,
                    tiny - 1,
                    tiny,
                    tiny + 1,
                    inf,
                    inf + 1,
                    inf | sign,
                    inf - 1,
                ] {
                    for lane in (0..16).step_by(stride) {
                        e.state.rip = G;
                        e.state.mxcsr = 0x1f80 | (mode & 7) << 13 | (mode >> 3) << 6;
                        e.state.xmm[0] = [0; 16];
                        e.state.xmm[0][lane..lane + stride]
                            .copy_from_slice(&bits.to_le_bytes()[..stride]);
                        for chunk in e.state.xmm[1].chunks_exact_mut(stride) {
                            chunk.copy_from_slice(&one.to_le_bytes()[..stride]);
                        }
                        let mut expected = e.state.clone();
                        expected.step(&mut e.memory).unwrap();
                        let before = e.code.native.exact_values;
                        assert_eq!(e.dispatch(1), None);
                        assert_eq!(
                            e.state, expected,
                            "{profile} {double} {op:x} {lane} {mode} {bits:x}"
                        );
                        if bits & !sign == 0 {
                            assert_eq!(before, e.code.native.exact_values);
                        }
                    }
                }
            }
        }
    }
}

const XADD: &[u8] = &[0xf0, 0x0f, 0xc1, 0x07, 0x48, 0xff, 0xc9, 0x75, 0xf7, 0xcc];

// Independent vectors: load, multiply, add, store, advance both streams.
const PACKED_MAP: &[u8] = &[
    0x0f, 0x10, 6, 0x0f, 0x59, 0xc1, 0x0f, 0x58, 0xc2, 0x0f, 0x11, 7, 0x48, 0x83, 0xc6, 16, 0x48,
    0x83, 0xc7, 16, 0x48, 0xff, 0xc9, 0x75, 0xe7, 0xcc,
];

// spec: A64F-FP-5, A64-AMD64-3
#[test]
fn serial_packed_map_checks_masks_and_keeps_sticky_flags() {
    if !H::get().contains(H::AFP) {
        return;
    }
    let mut e = stream_executor(PACKED_MAP, 1 << 20, 65);
    let mut oracle = stream_executor(PACKED_MAP, 1 << 20, 65);
    promote(&mut e, 8);
    for masked in [true, false] {
        for cpu in [&mut e, &mut oracle] {
            cpu.state.rip = G;
            cpu.state.regs[1] = 5;
            cpu.state.regs[6] = DATA;
            cpu.state.regs[7] = OUTPUT;
            cpu.state.mxcsr = if masked { 0x5f80 } else { 0x1f00 };
            cpu.state.xmm[1] = 1f32.to_le_bytes().repeat(4).try_into().unwrap();
            cpu.state.xmm[2] = cpu.state.xmm[1];
            cpu.memory
                .write(DATA, &(f32::EPSILON / 2.).to_le_bytes())
                .unwrap();
        }
        // Unmasked execution returns to the owner after the first MULPS.
        compare_dispatch(&mut e, &mut oracle, 24, if masked { 24 } else { 2 });
        let mut actual = [0; 48];
        let mut expected = [0; 48];
        e.memory.read(OUTPUT, &mut actual).unwrap();
        oracle.memory.read(OUTPUT, &mut expected).unwrap();
        assert_eq!(actual, expected);
    }
}

fn check_xadd_code(e: &mut Amd64Executor, profile: H) {
    let trace = crate::translate::front::amd64::trace(&mut e.memory, G);
    for optimized in [false, true] {
        let unit = super::tier1::compile(
            &trace,
            e.memory.aperture().map(Into::into),
            profile,
            optimized,
            0,
            false,
            &[],
        );
        for word in unit.words {
            // Load/store exclusive group (including CAS) and LSE atomic memory operations.
            assert_ne!(word & 0x3f00_0000, 0x0800_0000);
            assert_ne!(word & 0x3f20_0c00, 0x3820_0000);
        }
    }
}

// spec: A64-AMD64-3, A64-ISA-6
#[test]
fn private_xadd_has_no_hardware_atomics() {
    let code = XADD;
    for profile in profiles() {
        for shared in [false, true] {
            let mut e = executor(code);
            if shared {
                e.memory.unmap(DATA, 4096).unwrap();
                e.memory.map_shared(DATA, 4096, Prot::RW.into()).unwrap();
            }
            e.code.native.features = Some(profile);
            check_xadd_code(&mut e, profile);
            e.state.regs[7] = DATA;
            e.state.regs[1] = 100;
            e.state.regs[0] = u64::MAX;
            let mut oracle = executor(code);
            oracle.state = e.state.clone();
            promote(&mut e, 3);
            assert_eq!(e.dispatch(300), None);
            for _ in 0..300 {
                oracle.state.step(&mut oracle.memory).unwrap();
            }
            assert_eq!(e.state, oracle.state);
            let mut expected = [0; 4];
            let mut actual = [0; 4];
            oracle.memory.read(DATA, &mut expected).unwrap();
            e.memory.read(DATA, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

// spec: A64-AMD64-3
#[test]
fn loop_fault_recovers_carry_and_preserved_entry_flags() {
    // mov eax,[rsi]; add rsi,4; dec rcx; jnz head
    let code = [
        0x8b, 6, 0x48, 0x83, 0xc6, 4, 0x48, 0xff, 0xc9, 0x75, 0xf5, 0xcc,
    ];
    let mut e = executor(&code);
    e.state.regs[1] = 100;
    e.state.regs[6] = DATA;
    promote(&mut e, 4);
    for completed in [0, 1, 3] {
        e.state.rip = G;
        e.state.rflags = 0xad7;
        e.state.regs[6] = SP - completed * 4;
        let mut expected = e.state.clone();
        for _ in 0..completed * 4 {
            expected.step(&mut e.memory).unwrap();
        }
        assert!(e.dispatch(100).is_some());
        assert_eq!(e.state, expected);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn a_faulting_store_keeps_its_previous_iterations_carry() {
    let mut code = [0xff, 0x06].repeat(8); // inc dword [rsi]
    code.extend([0x83, 0x07, 1, 0x48, 0x8d, 0x7f, 4, 0xeb, 0xe7]); // add [rdi],1; lea; jmp
    let mut memory = SparseMemory::new(16);
    memory.map_zeroed(G, 4096, Prot::RWX.into()).unwrap();
    memory.map_zeroed(DATA, 4096, Prot::RW.into()).unwrap();
    memory
        .map_zeroed(DATA + 4096, 4096, Prot::READ.into())
        .unwrap();
    memory.write(G, &code).unwrap();
    let mut e = Amd64Executor::new(memory);
    e.state.rip = G;
    e.state.regs[6] = DATA;
    e.state.regs[7] = DATA + 4;
    promote(&mut e, 11);
    e.state.regs[7] = DATA + 4092;
    e.memory
        .write(DATA + 4092, &u32::MAX.to_le_bytes())
        .unwrap();
    let before = e.charged_instructions();
    assert_eq!(
        e.dispatch(22),
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(G + 16),
            kind: FaultKind64::Write(GuestVa(DATA + 4096)),
        }))
    );
    // Tier 2 charges whole iterations, including the faulting one.
    assert_eq!(e.charged_instructions() - before, 22);
    assert_eq!(e.state.rip, G + 16);
    assert_eq!(e.state.rflags & 1, 1);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn loop_exits_restore_pointers_and_flags() {
    // mov eax,[rsi]; test eax,eax; jz exit; mov [rdi],eax
    // add rsi,4; add rdi,4; dec ecx; jnz head
    let code = [
        0x8b, 6, 0x85, 0xc0, 0x74, 14, 0x89, 7, 0x48, 0x83, 0xc6, 4, 0x48, 0x83, 0xc7, 4, 0xff,
        0xc9, 0x75, 0xec, 0xcc,
    ];
    let mut e = executor(&code);
    e.state.regs[1] = 40;
    e.state.regs[6] = DATA;
    e.state.regs[7] = DATA + 4096;
    e.memory.write(DATA, &[1; 160]).unwrap();
    let initial = e.state.clone();
    promote(&mut e, 8);
    for n in [0, 1, 7, 8, 39, 40] {
        e.state = initial.clone();
        e.state.rflags = 0xad7;
        let mut oracle = executor(&code);
        oracle.state = e.state.clone();
        for cpu in [&mut e, &mut oracle] {
            cpu.memory.write(DATA, &[1; 160]).unwrap();
            cpu.memory.write(DATA + n * 4, &[0; 4]).unwrap();
            cpu.memory.write(DATA + 4096, &[0; 160]).unwrap();
        }
        let mut steps = 0u64;
        while oracle.state.rip != G + 20 {
            oracle.state.step(&mut oracle.memory).unwrap();
            steps += 1;
        }
        let before = e.charged_instructions();
        assert_eq!(e.dispatch(320), None);
        // The zero leaves the trace of eight instructions early.
        assert_eq!(e.charged_instructions() - before, steps.next_multiple_of(8));
        assert_eq!(e.state, oracle.state);
        let mut actual = [0; 160];
        let mut expected = [0; 160];
        e.memory.read(DATA + 4096, &mut actual).unwrap();
        oracle.memory.read(DATA + 4096, &mut expected).unwrap();
        assert_eq!(actual, expected);
    }
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn indirect_leaf_checks_target_slot_and_fuel() {
    for operand in [0x16, 0xd6] {
        // nop; call [rsi] or rsi; dec rcx; jnz call; int3
        // add edx,1; ret; sub edx,3; ret
        let code = [
            0x90, 0xff, operand, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc, 0x83, 0xc2, 1, 0xc3, 0x83,
            0xea, 3, 0xc3,
        ];
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        let redirect = |cpu: &mut Amd64Executor, target: u64| {
            cpu.state.regs[6] = if operand == 0x16 { DATA } else { target };
            cpu.memory.write(DATA, &target.to_le_bytes()).unwrap();
        };
        for cpu in [&mut e, &mut oracle] {
            cpu.state.regs[1] = 9;
            cpu.state.regs[2] = u32::MAX as u64 - 4;
            redirect(cpu, G + 9);
        }
        for rip in [G + 9, G + 3, G + 1] {
            assert_eq!(e.dispatch(32), None);
            assert_eq!(e.state.rip, rip);
        }
        let before = e.charged_instructions();
        assert_eq!(e.dispatch(20), None);
        assert_eq!(e.charged_instructions() - before, 20);
        for _ in 0..26 {
            oracle.state.step(&mut oracle.memory).unwrap();
        }
        assert_eq!(e.state, oracle.state);
        assert_eq!(e.code.native.depth(), 0);
        let mut slot = [0; 8];
        e.memory.read(SP - 8, &mut slot).unwrap();
        assert_eq!(u64::from_le_bytes(slot), G + 3);
        redirect(&mut e, G + 13);
        assert_eq!(e.dispatch(32), None);
        assert_eq!(e.state.rip, G + 13);
        assert_eq!(e.code.native.depth(), 1);
        assert_eq!(e.dispatch(2), None);
        assert_eq!(e.state.rip, G + 3);
        assert_eq!(e.code.native.depth(), 0);
        redirect(&mut e, G + 9);
        e.state.rip = G + 1;
        e.memory
            .protect(SP - 4096, 4096, Prot::READ.into())
            .unwrap();
        let before = e.state.clone();
        assert!(e.dispatch(20).is_some());
        assert_eq!(e.state, before);
    }
}

fn compare_dispatch(e: &mut Amd64Executor, oracle: &mut Amd64Executor, fuel: u64, steps: u64) {
    assert_eq!(e.dispatch(fuel), None);
    for _ in 0..steps {
        assert_eq!(
            oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
            None
        );
    }
    assert_eq!(e.state, oracle.state);
}

// spec: A64-AMD64-3, A64-AMD64-5
#[test]
fn overlapping_copy_stays_serial_during_split_backoff() {
    // mov eax,[rsi]; mov [rdi],eax; add rsi,4; add rdi,4; dec ecx; jnz head
    let code = [
        0x8b, 6, 0x89, 7, 0x48, 0x83, 0xc6, 4, 0x48, 0x83, 0xc7, 4, 0xff, 0xc9, 0x75, 0xf0, 0xcc,
    ];
    let mut e = stream_executor(&code, 1 << 20, 65);
    let mut oracle = stream_executor(&code, 1 << 20, 65);
    promote(&mut e, 6);
    e.state = oracle.state.clone();
    for cpu in [&mut e, &mut oracle] {
        cpu.state.regs[7] = DATA + 4;
        cpu.state.regs[1] = 4 * MAP_LEN;
        cpu.memory.write(DATA, &42u32.to_le_bytes()).unwrap();
    }
    for _ in 0..4 {
        let checks = e.memory.lease_page_checks;
        compare_dispatch(&mut e, &mut oracle, 6 * MAP_LEN, 6 * MAP_LEN);
        // At most one scan of the 16 input pages and 17 output pages.
        assert!(e.memory.lease_page_checks - checks <= 33);
    }
    assert_eq!(e.offloaded_loop_runs(), 0);
    let mut got = vec![0; 65 * 4096];
    let mut expected = got.clone();
    e.memory.read(DATA, &mut got).unwrap();
    oracle.memory.read(DATA, &mut expected).unwrap();
    assert_eq!(got, expected);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn loop_fuel_aperture_and_refused_output_page() {
    let edge = G + (1 << 17);
    let mut e = fill_executor(17, 1 << 17);
    let mut oracle = stream_executor(FILL, 1 << 17, 17);
    for cpu in [&mut e, &mut oracle] {
        cpu.state.regs[1] = 8;
        cpu.state.regs[7] = edge - 16;
    }
    // A partial budget, then a single run across the aperture boundary.
    for (fuel, steps) in [(11, 8), (24, 24)] {
        compare_dispatch(&mut e, &mut oracle, fuel, steps);
    }
    let mut actual = [0; 32];
    let mut expected = [0; 32];
    e.memory.read(edge - 16, &mut actual).unwrap();
    oracle.memory.read(edge - 16, &mut expected).unwrap();
    assert_eq!(actual, expected);

    let page = edge - 4096;
    for watched in [false, true] {
        let mut e = fill_executor(17, 1 << 17);
        let mut oracle = stream_executor(FILL, 1 << 17, 17);
        for cpu in [&mut e, &mut oracle] {
            cpu.state.regs[1] = 4;
            cpu.state.regs[7] = page - 8;
            if watched {
                cpu.memory.watch_code(page, 4);
            } else {
                cpu.memory.protect(page, 4096, Prot::READ.into()).unwrap();
            }
        }
        for _ in 0..8 {
            oracle.state.step(&mut oracle.memory).unwrap();
        }
        let exit = oracle.tier0.step(&mut oracle.state, &mut oracle.memory);
        let checks = e.memory.lease_page_checks;
        assert_eq!(e.dispatch(16), exit);
        assert!(e.memory.lease_page_checks - checks <= 2);
        assert_eq!(e.state, oracle.state);
        e.memory.read(page - 8, &mut actual).unwrap();
        oracle.memory.read(page - 8, &mut expected).unwrap();
        assert_eq!(actual, expected);
    }
}

// spec: A64F-FP-5, A64-AMD64-3
#[test]
fn exact_simd_exit_recovers_deferred_loop_flags() {
    // addps xmm0,[rsi]; add rsi,16; dec rcx; jnz head
    let code = [
        0x0f, 0x58, 6, 0x48, 0x83, 0xc6, 16, 0x48, 0xff, 0xc9, 0x75, 0xf4, 0xcc,
    ];
    let mut e = executor(&code);
    e.code.native.features = Some(H::EMPTY);
    e.state.regs[6] = DATA;
    e.state.regs[1] = 33;
    let initial = e.state.clone();
    promote(&mut e, 4);
    for completed in [0, 3] {
        e.state = initial.clone();
        e.state.rflags = 0xad7;
        e.memory.write(DATA, &[0; 64]).unwrap();
        e.memory
            .write(DATA + 16 * completed, &1u32.to_le_bytes())
            .unwrap();
        let mut expected = e.state.clone();
        for _ in 0..4 * completed + 1 {
            expected.step(&mut e.memory).unwrap();
        }
        let exact = e.code.native.exact_values;
        assert_eq!(e.dispatch(32), None);
        assert_eq!(e.code.native.exact_values, exact + 1);
        assert_eq!(e.state, expected);
    }
}

// spec: A64F-FP-5, A64-ISA-4
#[test]
fn packed_subtraction_checks_special_sources_and_aliases() {
    for double in [false, true] {
        for operand in [0xc1, 0xc0, 0x06] {
            // xmm1, xmm0, [rsi]
            let code = [0x66, 0x0f, 0x5c, operand, 0xcc];
            let mut e = executor(&code[usize::from(!double)..]);
            e.code.native.features = Some(H::EMPTY);
            e.state.regs[6] = DATA;
            for bits in [1, 0x8000_0000u32, 0x7f80_0000, 0x7fc0_abcd] {
                e.state.rip = G;
                e.state.mxcsr = 0x1f80;
                let mut src = [0; 16];
                if double {
                    e.state.xmm[0] = 1f64.to_le_bytes().repeat(2).try_into().unwrap();
                    let bits = if bits == 1 {
                        1
                    } else {
                        f64::from(f32::from_bits(bits)).to_bits()
                    };
                    src[8..].copy_from_slice(&bits.to_le_bytes());
                } else {
                    e.state.xmm[0] = 1f32.to_le_bytes().repeat(4).try_into().unwrap();
                    src[12..].copy_from_slice(&bits.to_le_bytes());
                }
                if operand == 6 {
                    e.memory.write(DATA, &src).unwrap();
                } else {
                    e.state.xmm[usize::from(operand == 0xc1)] = src;
                }
                let mut expected = e.state.clone();
                expected.step(&mut e.memory).unwrap();
                assert_eq!(e.dispatch(1), None);
                assert_eq!(e.state, expected);
            }
        }
    }
}

// spec: A64-AMD64-1, A64-CTL-10
#[test]
fn indirect_call_rechecks_the_slot_leaf_and_tail() {
    // call [rsi]; dec rcx; jnz head; int3; mov byte [rdi],0xcd
    let code = [
        0xff, 0x16, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc, 0xc6, 7, 0xcd,
    ];
    let leaf = G + 4096 + 16;
    // Overwrite the target slot, the leaf immediate or the latch register.
    for target in [SP - 8, leaf + 2, G + 4] {
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        for cpu in [&mut e, &mut oracle] {
            cpu.state.regs[1] = 12;
            cpu.state.regs[6] = DATA;
            cpu.state.regs[7] = target;
            cpu.state.regs[5] = 12;
            cpu.memory.write(DATA, &leaf.to_le_bytes()).unwrap();
            cpu.memory.write(leaf, &[0x83, 0xc2, 1, 0xc3]).unwrap();
        }
        let start = e.state.clone();
        e.state.rip = leaf;
        assert_eq!(e.dispatch(1), None);
        e.state = start;
        compare_dispatch(&mut e, &mut oracle, 10, 10);
        assert_eq!(e.code.native.depth(), 0);
        if target == SP - 8 {
            for cpu in [&mut e, &mut oracle] {
                cpu.state.regs[6] = SP - 8;
                cpu.memory.write(SP - 8, &leaf.to_le_bytes()).unwrap();
            }
            // The next call must read the return RIP written by the first.
            compare_dispatch(&mut e, &mut oracle, 5, 5);
            compare_dispatch(&mut e, &mut oracle, 1, 1);
            assert_eq!(e.state.rip, G + 2);
        } else {
            e.state.rip = G + 8;
            oracle.state.rip = G + 8;
            compare_dispatch(&mut e, &mut oracle, 1, 1);
            assert!(!e.code.native.ready(&e.memory, G));
            e.state.rip = G;
            oracle.state.rip = G;
            for n in [1, 2, 2] {
                compare_dispatch(&mut e, &mut oracle, n, n);
            }
            compare_dispatch(&mut e, &mut oracle, 10, 10);
        }
    }
}

/// `0f OP /r` forms over a register or eight bytes of memory.
const MMX_LANES: [u8; 53] = [
    0x63, // packsswb
    0x64, // pcmpgtb
    0x65, // pcmpgtw
    0x66, // pcmpgtd
    0x67, // packuswb
    0x68, // punpckhbw
    0x69, // punpckhwd
    0x6a, // punpckhdq
    0x6b, // packssdw
    0x6f, // movq
    0x74, // pcmpeqb
    0x75, // pcmpeqw
    0x76, // pcmpeqd
    0xd1, // psrlw
    0xd2, // psrld
    0xd3, // psrlq
    0xd4, // paddq
    0xd5, // pmullw
    0xd8, // psubusb
    0xd9, // psubusw
    0xda, // pminub
    0xdb, // pand
    0xdc, // paddusb
    0xdd, // paddusw
    0xde, // pmaxub
    0xdf, // pandn
    0xe0, // pavgb
    0xe1, // psraw
    0xe2, // psrad
    0xe3, // pavgw
    0xe4, // pmulhuw
    0xe5, // pmulhw
    0xe8, // psubsb
    0xe9, // psubsw
    0xea, // pminsw
    0xeb, // por
    0xec, // paddsb
    0xed, // paddsw
    0xee, // pmaxsw
    0xef, // pxor
    0xf1, // psllw
    0xf2, // pslld
    0xf3, // psllq
    0xf4, // pmuludq
    0xf5, // pmaddwd
    0xf6, // psadbw
    0xf8, // psubb
    0xf9, // psubw
    0xfa, // psubd
    0xfb, // psubq
    0xfc, // paddb
    0xfd, // paddw
    0xfe, // paddd
];

/// `0f 38 OP /r` forms, all with an eight-byte source.
const MMX_SSSE3: [u8; 15] = [
    0x00, // pshufb
    0x01, // phaddw
    0x02, // phaddd
    0x03, // phaddsw
    0x04, // pmaddubsw
    0x05, // phsubw
    0x06, // phsubd
    0x07, // phsubsw
    0x08, // psignb
    0x09, // psignw
    0x0a, // psignd
    0x0b, // pmulhrsw
    0x1c, // pabsb
    0x1d, // pabsw
    0x1e, // pabsd
];

/// Bytes around the ModRM byte and the exact width of the memory operand.
struct Mmx {
    opcode: Vec<u8>,
    immediate: Option<u8>,
    width: u64,
    store: bool,
}

impl Mmx {
    fn code(&self, modrm: u8) -> Vec<u8> {
        let mut code = self.opcode.clone();
        code.push(modrm);
        code.extend(self.immediate);
        code
    }
}

/// Every MMX form that takes a memory operand.
fn mmx_forms() -> Vec<Mmx> {
    let form = |opcode: &[u8], immediate, width, store| Mmx {
        opcode: opcode.to_vec(),
        immediate,
        width,
        store,
    };
    let mut forms = Vec::new();
    for opcode in MMX_LANES {
        forms.push(form(&[0x0f, opcode], None, 8, false));
    }
    for opcode in MMX_SSSE3 {
        forms.push(form(&[0x0f, 0x38, opcode], None, 8, false));
    }
    // punpcklbw, punpcklwd, punpckldq, movd load
    for opcode in [0x60, 0x61, 0x62, 0x6e] {
        forms.push(form(&[0x0f, opcode], None, 4, false));
    }
    for selector in [0x00, 0x1b, 0x4e, 0xe4, 0xff] {
        forms.push(form(&[0x0f, 0x70], Some(selector), 8, false)); // pshufw
    }
    for bytes in [0, 1, 7, 8, 9, 15, 16, 255] {
        forms.push(form(&[0x0f, 0x3a, 0x0f], Some(bytes), 8, false)); // palignr
    }
    for lane in [0, 1, 2, 3, 0xfe] {
        forms.push(form(&[0x0f, 0xc4], Some(lane), 2, false)); // pinsrw
    }
    forms.push(form(&[0x0f, 0x7e], None, 4, true)); // movd store
    forms.push(form(&[0x48, 0x0f, 0x7e], None, 8, true)); // movq store
    forms.push(form(&[0x0f, 0x7f], None, 8, true)); // movq store
    forms.push(form(&[0x0f, 0xe7], None, 8, true)); // movntq
    forms
}

/// Conversions from XMM or memory to MMX: truncating, then rounding.
fn mmx_from_float() -> [Mmx; 4] {
    [
        (&[0x0f, 0x2c][..], 8),
        (&[0x0f, 0x2d], 8),
        (&[0x66, 0x0f, 0x2c], 16),
        (&[0x66, 0x0f, 0x2d], 16),
    ]
    .map(|(opcode, width)| Mmx {
        opcode: opcode.to_vec(),
        immediate: None,
        width,
        store: false,
    })
}

/// Lane extremes, shift counts around every lane width, and mixed bytes.
const MMX_VALUES: [u64; 14] = [
    0,
    1,
    15,
    16,
    31,
    32,
    63,
    64,
    1 << 32,
    u64::MAX,
    0x7fff_8000_7f80_80ff,
    0x8000_7fff_ff7f_0180,
    0x0123_4567_89ab_cdef,
    0xfedc_ba98_7654_3210,
];

fn seed_mmx(state: &mut adv_cpu_core::amd64::Amd64State, left: u64, right: u64) {
    use adv_cpu_core::X87Register;
    state.rip = G;
    state.x87_regs = std::array::from_fn(|n| {
        let bits = if n % 2 == 0 { left } else { right };
        X87Register::from_parts(bits, 0x3ff0 + n as u16)
    });
    state.x87_status = 0x6d21; // TOP 5 with condition and masked sticky bits
    state.x87_tag = 0x9c6e;
}

/// One native step against the reference interpreter on its own memory.
fn check_mmx(e: &mut Amd64Executor, oracle: &mut Amd64Executor, what: &str) {
    let steps = e.interpreter_fallbacks();
    let expected =
        adv_cpu_core::amd64::Tier0::default().step(&mut oracle.state, &mut oracle.memory);
    assert_eq!(e.step(), expected, "{what}");
    assert_eq!(e.state, oracle.state, "{what}");
    assert_eq!(e.interpreter_fallbacks(), steps, "{what}");
    assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
    assert_eq!(e.code.native.exact_values, 0, "{what}");
}

// spec: EXEC-AMD64-62, A64-AMD64-1
#[test]
fn mmx_lanes_match_the_interpreter_without_fallback() {
    let mut cases = Vec::new();
    for form in mmx_forms() {
        // mm0,mm1; mm0,mm0; mm6,mm3; mm0,[rdi]. PINSRW and MOVD take a GPR,
        // and MOVNTQ has no register form.
        for modrm in [0xc1, 0xc0, 0xf3, 0x07] {
            if form.opcode[1] != 0xe7 || modrm == 0x07 {
                cases.push(form.code(modrm));
            }
        }
    }
    for lane in [0, 1, 2, 3, 0xfe] {
        cases.push(vec![0x0f, 0xc5, 0xc1, lane]); // pextrw eax,mm1
        cases.push(vec![0x4c, 0x0f, 0xc5, 0xc9, lane]); // pextrw r9,mm1
    }
    cases.push(vec![0x0f, 0xd7, 0xc1]); // pmovmskb eax,mm1
    cases.push(vec![0x4c, 0x0f, 0xd7, 0xc9]); // pmovmskb r9,mm1
    for (opcode, extension) in [
        (0x71, 2),
        (0x71, 4),
        (0x71, 6),
        (0x72, 2),
        (0x72, 4),
        (0x72, 6),
        (0x73, 2),
        (0x73, 6),
    ] {
        for count in [0, 1, 7, 15, 16, 31, 32, 63, 64, 255] {
            cases.push(vec![0x0f, opcode, 0xc5 | extension << 3, count]);
        }
    }
    for profile in profiles() {
        for code in &cases {
            let mut e = executor(code);
            let mut oracle = executor(code);
            e.code.native.features = Some(profile);
            for left in MMX_VALUES {
                for right in MMX_VALUES {
                    for cpu in [&mut e, &mut oracle] {
                        seed_mmx(&mut cpu.state, left, right);
                        cpu.state.regs[0] = left;
                        cpu.state.regs[1] = right;
                        cpu.state.regs[3] = !right;
                        cpu.state.regs[9] = u64::MAX;
                        cpu.state.regs[7] = DATA + 3;
                        cpu.memory.write(DATA + 3, &right.to_le_bytes()).unwrap();
                    }
                    let what = format!("{profile} {code:x?} {left:x} {right:x}");
                    check_mmx(&mut e, &mut oracle, &what);
                    assert_eq!((e.state.x87_status, e.state.x87_tag), (0x4521, 0), "{what}");
                    let mut stored = [[0; 8]; 2];
                    e.memory.read(DATA + 3, &mut stored[0]).unwrap();
                    oracle.memory.read(DATA + 3, &mut stored[1]).unwrap();
                    assert_eq!(stored[0], stored[1], "{what}");
                }
            }
        }
    }
}

// spec: EXEC-AMD64-62, A64-AMD64-1
#[test]
fn mmx_moves_and_emms_match_the_interpreter_without_fallback() {
    let cases: [&[u8]; 16] = [
        &[0x0f, 0x6e, 0xd0],             // movd mm2,eax
        &[0x41, 0x0f, 0x6e, 0xf9],       // movd mm7,r9d
        &[0x48, 0x0f, 0x6e, 0xd0],       // movq mm2,rax
        &[0x49, 0x0f, 0x6e, 0xf9],       // movq mm7,r9
        &[0x0f, 0x7e, 0xd8],             // movd eax,mm3
        &[0x41, 0x0f, 0x7e, 0xf1],       // movd r9d,mm6
        &[0x48, 0x0f, 0x7e, 0xd8],       // movq rax,mm3
        &[0x49, 0x0f, 0x7e, 0xf1],       // movq r9,mm6
        &[0x0f, 0x6e, 0x17],             // movd mm2,[rdi]
        &[0x48, 0x0f, 0x6e, 0x17],       // movq mm2,[rdi]
        &[0x0f, 0x7e, 0x1f],             // movd [rdi],mm3
        &[0x48, 0x0f, 0x7e, 0x1f],       // movq [rdi],mm3
        &[0x0f, 0x7f, 0x1f],             // movq [rdi],mm3
        &[0xf2, 0x41, 0x0f, 0xd6, 0xe1], // movdq2q mm4,xmm9
        &[0xf3, 0x44, 0x0f, 0xd6, 0xcc], // movq2dq xmm9,mm4
        &[0x0f, 0x77],                   // emms
    ];
    let sparse = G + (2 << 20);
    for profile in profiles() {
        for code in cases {
            // Aligned, split across pages, and outside the aperture.
            for at in [DATA, DATA + 4094, sparse, sparse + 4094] {
                let mut e = executor(code);
                let mut oracle = executor(code);
                e.code.native.features = Some(profile);
                for cpu in [&mut e, &mut oracle] {
                    let pages = Prot::RW.into();
                    cpu.memory.map_zeroed(sparse, 8192, pages).unwrap();
                    cpu.memory.write(at, &[0x91; 16]).unwrap();
                    cpu.state.regs[7] = at;
                    cpu.state.regs[0] = 0xfedc_ba98_7654_3210;
                    cpu.state.regs[9] = 0x8765_4321_8bad_f00d;
                    cpu.state.xmm[9] = std::array::from_fn(|n| 0xf0 + n as u8);
                    seed_mmx(&mut cpu.state, 0x0123_4567_89ab_cdef, 0xa5a5_5a5a_c3c3_3c3c);
                }
                let what = format!("{profile} {code:x?} {at:x}");
                check_mmx(&mut e, &mut oracle, &what);
                let state = if code[1] == 0x77 {
                    (0x6d21, 0xffff)
                } else {
                    (0x4521, 0)
                };
                assert_eq!((e.state.x87_status, e.state.x87_tag), state, "{what}");
                let mut stored = [[0; 16]; 2];
                e.memory.read(at, &mut stored[0]).unwrap();
                oracle.memory.read(at, &mut stored[1]).unwrap();
                assert_eq!(stored[0], stored[1], "{what}");
            }
        }
    }
}

// spec: EXEC-AMD64-62, A64-MEM-5
#[test]
fn mmx_operand_faults_leave_x87_state_untouched() {
    for profile in profiles() {
        for form in mmx_forms().into_iter().chain(mmx_from_float()) {
            // Behind a committed prefix: inc rax; OP mm0,[rdi]
            let code = [vec![0x48, 0xff, 0xc0], form.code(0x07)].concat();
            let width = form.width;
            let sparse = G + (2 << 20);
            for (at, writable) in [
                (SP - width + 1, true),
                (SP, true),
                (sparse + 4097 - width, true),
                (DATA, false),
                (sparse, false),
            ] {
                if !writable && !form.store {
                    continue;
                }
                let mut e = executor(&code);
                let mut oracle = executor(&code);
                e.code.native.features = Some(profile);
                for cpu in [&mut e, &mut oracle] {
                    cpu.memory
                        .map_zeroed(sparse, 4096, Prot::RW.into())
                        .unwrap();
                    if !writable {
                        for page in [DATA, sparse] {
                            cpu.memory.protect(page, 4096, Prot::READ.into()).unwrap();
                        }
                    }
                    seed_mmx(&mut cpu.state, 0x0123_4567_89ab_cdef, 0xa5a5_5a5a_c3c3_3c3c);
                    cpu.state.regs[7] = at;
                }
                let what = format!("{profile} {code:x?} {at:x}");
                let mut tier0 = adv_cpu_core::amd64::Tier0::default();
                assert_eq!(tier0.step(&mut oracle.state, &mut oracle.memory), None);
                let before = oracle.state.clone();
                let expected = tier0.step(&mut oracle.state, &mut oracle.memory);
                assert!(matches!(expected, Some(Exit64::Fault(_))), "{what}");
                assert_eq!(e.dispatch(2), expected, "{what}");
                assert_eq!(e.fault_address(), tier0.fault_address(), "{what}");
                assert_eq!(e.state, before, "{what}");
                assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
            }
            // The last bytes of the page complete at the exact width.
            let mut e = executor(&code);
            let mut oracle = executor(&code);
            e.code.native.features = Some(profile);
            for cpu in [&mut e, &mut oracle] {
                seed_mmx(&mut cpu.state, 0x0123_4567_89ab_cdef, 0xa5a5_5a5a_c3c3_3c3c);
                cpu.state.regs[7] = SP - width;
            }
            let what = format!("{profile} {code:x?} page end");
            check_mmx(&mut e, &mut oracle, &what);
            check_mmx(&mut e, &mut oracle, &what);
        }
    }
}

// spec: EXEC-AMD64-62
#[test]
fn pending_x87_exception_stops_native_mmx_before_its_operand() {
    for profile in profiles() {
        let mut cases: Vec<_> = mmx_forms().iter().map(|form| form.code(0x07)).collect();
        for form in mmx_from_float() {
            cases.extend([form.code(0x07), form.code(0xc1)]);
        }
        cases.push(vec![0x0f, 0x2a, 0xc1]); // cvtpi2ps xmm0,mm1
        cases.push(vec![0x66, 0x0f, 0x2a, 0xc1]); // cvtpi2pd xmm0,mm1
        cases.push(vec![0x0f, 0xfc, 0xc1]); // paddb mm0,mm1
        cases.push(vec![0x0f, 0x71, 0xd0, 1]); // psrlw mm0,1
        cases.push(vec![0x0f, 0x7e, 0xc0]); // movd eax,mm0
        cases.push(vec![0x0f, 0xc5, 0xc1, 1]); // pextrw eax,mm1,1
        cases.push(vec![0x0f, 0xd7, 0xc1]); // pmovmskb eax,mm1
        cases.push(vec![0xf2, 0x0f, 0xd6, 0xc1]); // movdq2q mm0,xmm1
        cases.push(vec![0xf3, 0x0f, 0xd6, 0xc1]); // movq2dq xmm0,mm1
        cases.push(vec![0x0f, 0xf7, 0xc1]); // maskmovq mm0,mm1
        cases.push(vec![0x0f, 0x77]); // emms
        for code in &cases {
            let mut e = executor(code);
            let mut oracle = executor(code);
            e.code.native.features = Some(profile);
            for cpu in [&mut e, &mut oracle] {
                seed_mmx(&mut cpu.state, 1, 2);
                cpu.state.x87_status |= 0x80;
                cpu.state.regs[7] = SP;
            }
            let before = e.state.clone();
            let expected =
                adv_cpu_core::amd64::Tier0::default().step(&mut oracle.state, &mut oracle.memory);
            assert!(matches!(expected, Some(Exit64::Fault(_))));
            assert_eq!(e.step(), expected, "{profile} {code:x?}");
            assert_eq!(e.state, before, "{profile} {code:x?}");
            assert_eq!(e.interpreter_fallbacks(), 0);
        }
    }
}

// spec: EXEC-AMD64-62, A64-AMD64-3
#[test]
fn promoted_mmx_loop_blends_pixels_and_returns_to_x87() {
    let code = [
        0x0f, 0x6f, 0x06, // head: movq mm0,[rsi]
        0x0f, 0xef, 0xff, // pxor mm7,mm7
        0x0f, 0x6f, 0xc8, // movq mm1,mm0
        0x0f, 0x60, 0xc7, // punpcklbw mm0,mm7
        0x0f, 0x68, 0xcf, // punpckhbw mm1,mm7
        0x0f, 0xd5, 0xc2, // pmullw mm0,mm2
        0x0f, 0xd5, 0xca, // pmullw mm1,mm2
        0x0f, 0x71, 0xd0, 0x04, // psrlw mm0,4
        0x0f, 0x71, 0xd1, 0x04, // psrlw mm1,4
        0x0f, 0x67, 0xc1, // packuswb mm0,mm1
        0x0f, 0xdc, 0xc3, // paddusb mm0,mm3
        0x0f, 0x7f, 0x07, // movq [rdi],mm0
        0x48, 0x83, 0xc6, 0x08, // add rsi,8
        0x48, 0x83, 0xc7, 0x08, // add rdi,8
        0x48, 0xff, 0xc9, // dec rcx
        0x75, 0xcd, // jnz head
        0x0f, 0x77, // emms
        0xd9, 0xe8, // fld1
        0xcc,
    ];
    workload(
        &code,
        |e| {
            e.state.regs[6] = DATA;
            e.state.regs[7] = DATA + 0x4000;
            e.state.regs[1] = 400;
            seed_mmx(&mut e.state, 0x0018_0014_0010_000c, 0x0102_0408_1020_4080);
            let input: Vec<u8> = (0..3200u32).map(|n| ((n * 73) >> 3) as u8).collect();
            e.memory.write(DATA, &input).unwrap();
        },
        &[],
    );
}

// spec: EXEC-AMD64-62, A64-AMD64-3
#[test]
fn promoted_mmx_extension_loop_matches_the_interpreter() {
    let mut code = vec![
        0x0f, 0x6f, 0x06, // head: movq mm0,[rsi]
        0x0f, 0x70, 0xc8, 0x1b, // pshufw mm1,mm0,1bh
        0x0f, 0xf5, 0xc2, // pmaddwd mm0,mm2
        0x0f, 0xf5, 0xca, // pmaddwd mm1,mm2
        0x0f, 0x6b, 0xc1, // packssdw mm0,mm1
        0x0f, 0x38, 0x1d, 0xc8, // pabsw mm1,mm0
        0x0f, 0x63, 0xc1, // packsswb mm0,mm1
        0x0f, 0x3a, 0x0f, 0xc1, 3, // palignr mm0,mm1,3
        0x0f, 0x38, 0x00, 0xc3, // pshufb mm0,mm3
        0x0f, 0xf6, 0xcb, // psadbw mm1,mm3
        0x0f, 0xc4, 0xc1, 2, // pinsrw mm0,ecx,2
        0x0f, 0xd7, 0xd0, // pmovmskb edx,mm0
        0x0f, 0xfe, 0xe1, // paddd mm4,mm1
        0x0f, 0xe7, 0x07, // movntq [rdi],mm0
        0x48, 0x83, 0xc6, 0x08, // add rsi,8
        0x48, 0x83, 0xc7, 0x08, // add rdi,8
        0x48, 0xff, 0xc9, // dec rcx
    ];
    let back = code.len() as u8 + 2;
    code.extend([0x75, back.wrapping_neg()]); // jnz head
    code.extend([0x0f, 0x77, 0xd9, 0xe8, 0xcc]); // emms; fld1; int3
    workload(
        &code,
        |e| {
            e.state.regs[6] = DATA;
            e.state.regs[7] = DATA + 0x4000;
            e.state.regs[1] = 400;
            seed_mmx(&mut e.state, 0x0018_fff0_0010_800c, 0x0102_8408_1007_4080);
            let input: Vec<u8> = (0..3200u32).map(|n| ((n * 73) >> 3) as u8).collect();
            e.memory.write(DATA, &input).unwrap();
        },
        &[],
    );
}

/// `add eax,2; nop; nop; int3` replaces `add eax,1` and what follows it.
const REWRITE: [u8; 8] = [0x83, 0xc0, 2, 0x90, 0x90, 0xcc, 0xcc, 0xcc];

// spec: EXEC-AMD64-62, A64-AMD64-1
#[test]
fn mmx_stores_over_the_next_instruction_commit_their_x87_state() {
    // movd, movq (both encodings) and movntq to [rip], which is what follows.
    for store in [
        &[0x0f, 0x7e, 0x05][..],
        &[0x48, 0x0f, 0x7e, 0x05],
        &[0x0f, 0x7f, 0x05],
        &[0x0f, 0xe7, 0x05],
    ] {
        let mut code = [store, &[0; 4], &[0x83, 0xc0, 1]].concat();
        code.extend([0xcc; 8]);
        workload(
            &code,
            |e| seed_mmx(&mut e.state, u64::from_le_bytes(REWRITE), 0),
            &[],
        );
    }
}

// spec: EXEC-AMD64-62, A64-AMD64-1
#[test]
fn maskmovq_matches_the_interpreter_and_checks_every_selected_byte_first() {
    let bytes = 0x8877_6655_4433_2211;
    let sparse = G + (2 << 20);
    for profile in profiles() {
        for (code, gs) in [
            (&[0x0f, 0xf7, 0xc1][..], 0),    // maskmovq mm0,mm1
            (&[0x65, 0x0f, 0xf7, 0xc1], 16), // gs:
        ] {
            for mask in [
                0,
                u64::MAX,
                0x80,
                0x8000_0000_0000_0000,
                0x7f80_ff00_0180_7fff,
                0x0000_0000_8080_8080,
            ] {
                for at in [DATA + 3, SP - 8, SP - 4, SP - 1, SP, sparse, sparse + 4092] {
                    let mut e = executor(code);
                    let mut oracle = executor(code);
                    e.code.native.features = Some(profile);
                    for cpu in [&mut e, &mut oracle] {
                        cpu.memory
                            .map_zeroed(sparse, 4096, Prot::RW.into())
                            .unwrap();
                        seed_mmx(&mut cpu.state, bytes, mask);
                        cpu.state.gs_base = gs;
                        cpu.state.regs[7] = at - gs;
                    }
                    let before = e.state.clone();
                    let what = format!("{profile} {code:x?} {mask:x} {at:x}");
                    let expected = adv_cpu_core::amd64::Tier0::default()
                        .step(&mut oracle.state, &mut oracle.memory);
                    assert_eq!(e.step(), expected, "{what}");
                    assert_eq!(e.state, oracle.state, "{what}");
                    assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
                    if expected.is_some() {
                        assert_eq!(e.state, before, "{what}");
                    }
                    for page in [DATA, SP - 4096, sparse] {
                        let mut stored = [[0; 4096]; 2];
                        e.memory.read(page, &mut stored[0]).unwrap();
                        oracle.memory.read(page, &mut stored[1]).unwrap();
                        assert!(stored[0] == stored[1], "{what}");
                    }
                }
            }
        }
        // Selected bytes over the next instruction retire the old code.
        let mut code = vec![0x0f, 0xf7, 0xc1, 0x83, 0xc0, 1];
        code.extend([0xcc; 8]);
        let mut e = executor(&code);
        let mut oracle = executor(&code);
        e.code.native.features = Some(profile);
        for cpu in [&mut e, &mut oracle] {
            seed_mmx(&mut cpu.state, u64::from_le_bytes(REWRITE), u64::MAX);
            cpu.state.regs[7] = G + 3;
        }
        let mut tier0 = adv_cpu_core::amd64::Tier0::default();
        for _ in 0..4 {
            assert_eq!(tier0.step(&mut oracle.state, &mut oracle.memory), None);
            assert_eq!(e.step(), None);
            assert_eq!(e.state, oracle.state);
        }
        assert_eq!(e.state.regs[0], 2);
        assert_eq!(e.interpreter_fallbacks(), 0);
    }
}

/// Run one conversion on both engines under every rounding mode, with and
/// without DAZ/FZ, and with invalid or precision exceptions unmasked.
fn check_conversion(e: &mut Amd64Executor, code: &[u8], source: [u8; 16], inline: bool) {
    let register = code[code.len() - 1] >= 0xc0;
    let mut oracle = executor(code);
    e.memory.write(G, code).unwrap();
    e.memory.write(G + code.len() as u64, &[0xcc]).unwrap();
    for control in [0x1f80, 0x9fc0, 0x1f00, 0x0f80] {
        for rc in 0..4 {
            for cpu in [&mut *e, &mut oracle] {
                let bits = u64::from_le_bytes(source[..8].try_into().unwrap());
                seed_mmx(&mut cpu.state, !bits, bits);
                cpu.state.mxcsr = control | rc << 13;
                cpu.state.xmm[0] = [0xa5; 16];
                cpu.state.xmm[1] = source;
                cpu.state.xmm[9] = source;
                cpu.state.regs[7] = DATA;
                cpu.memory.write(DATA, &source).unwrap();
            }
            let before = oracle.state.clone();
            let exact = e.code.native.exact_values;
            let what = format!("{code:x?} {source:x?} {control:x} {rc}");
            let expected =
                adv_cpu_core::amd64::Tier0::default().step(&mut oracle.state, &mut oracle.memory);
            assert_eq!(e.step(), expected, "{what}");
            assert_eq!(e.state, oracle.state, "{what}");
            assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
            let from_int = code.contains(&0x2a);
            if expected.is_some() || from_int && !register {
                assert_eq!(e.state.x87_status, before.x87_status, "{what}");
                assert_eq!(e.state.x87_tag, before.x87_tag, "{what}");
                assert_eq!(e.state.x87_regs, before.x87_regs, "{what}");
            } else {
                assert_eq!((e.state.x87_status, e.state.x87_tag), (0x4521, 0), "{what}");
            }
            if inline && control & 0x1f80 == 0x1f80 {
                assert_eq!(e.code.native.exact_values, exact, "{what}");
            }
        }
    }
}

// spec: EXEC-AMD64-62, A64-AMD64-1
#[test]
fn mmx_float_conversions_match_the_interpreter_without_fallback() {
    // The first ten values convert inline on every profile.
    let floats = [
        0.0,
        -0.0,
        0.5,
        1.5,
        -2.5,
        -0.75,
        16_777_216.0,
        1_073_741_823.5,
        -1_073_741_823.5,
        1e-30,
        2_147_483_647.0,
        2_147_483_647.5,
        2_147_483_648.0,
        -2_147_483_648.0,
        -2_147_483_648.5,
        -2_147_483_649.0,
        1e30,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    let pack = |low: u64, high: u64| (u128::from(high) << 64 | u128::from(low)).to_le_bytes();
    let mut singles: Vec<_> = floats.iter().map(|&x| (x as f32).to_bits()).collect();
    // 1073741823.5 rounds up to a borderline binary32 exponent.
    singles[7] = 1_073_741_760f32.to_bits();
    singles[8] = (-1_073_741_760f32).to_bits();
    singles.extend([1, 0x807f_ffff, 0x7f80_0001]); // subnormals, signaling NaN
    let mut doubles: Vec<_> = floats.iter().map(|x| x.to_bits()).collect();
    doubles.extend([1, 0x800f_ffff_ffff_ffff, 0x7ff0_0000_0000_0001]);
    let integers = [
        0,
        1,
        -1,
        i32::MIN,
        i32::MAX,
        16_777_217,
        -16_777_219,
        0x7fff_ffbf,
    ];
    for profile in profiles() {
        let mut e = executor(&[]);
        e.code.native.features = Some(profile);
        for (n, form) in mmx_from_float().iter().enumerate() {
            let values = if n < 2 { singles.len() } else { doubles.len() };
            // mm2,xmm1; mm7,xmm9; mm2,[rdi]
            let mut high = form.code(0xf9);
            high.insert(usize::from(n >= 2), 0x41);
            for code in [form.code(0xd1), high, form.code(0x17)] {
                for a in 0..values {
                    for b in 0..values {
                        let source = if n < 2 {
                            let low = u64::from(singles[b]) << 32 | u64::from(singles[a]);
                            // The high half must raise nothing.
                            pack(low, 0x7f80_0001_4f00_0000)
                        } else {
                            pack(doubles[a], doubles[b])
                        };
                        check_conversion(&mut e, &code, source, a < 10 && b < 10);
                    }
                }
            }
        }
        for prefix in [&[][..], &[0x66]] {
            // xmm0,mm1; xmm9,mm3; xmm0,[rdi]
            for (rex, modrm) in [(&[][..], 0xc1), (&[0x44], 0xcb), (&[], 0x07)] {
                let code = [prefix, rex, &[0x0f, 0x2a, modrm]].concat();
                for a in integers {
                    for b in integers {
                        let low = u64::from(b as u32) << 32 | u64::from(a as u32);
                        check_conversion(&mut e, &code, pack(low, !0), true);
                    }
                }
            }
        }
    }
}

// spec: EXEC-AMD64-62, A64-MEM-5
#[test]
fn mmx_conversions_from_integer_memory_ignore_x87_state() {
    for profile in profiles() {
        for code in [&[0x0f, 0x2a, 0x07][..], &[0x66, 0x0f, 0x2a, 0x07]] {
            for at in [SP - 8, SP - 7, SP] {
                let mut e = executor(code);
                let mut oracle = executor(code);
                e.code.native.features = Some(profile);
                for cpu in [&mut e, &mut oracle] {
                    seed_mmx(&mut cpu.state, 1, 2);
                    cpu.state.x87_status |= 0x80;
                    cpu.state.regs[7] = at;
                    cpu.memory.write(SP - 8, &[0x81; 8]).unwrap();
                }
                let before = e.state.clone();
                let what = format!("{profile} {code:x?} {at:x}");
                let mut tier0 = adv_cpu_core::amd64::Tier0::default();
                let expected = tier0.step(&mut oracle.state, &mut oracle.memory);
                assert_eq!(expected.is_some(), at != SP - 8, "{what}");
                assert_eq!(e.step(), expected, "{what}");
                assert_eq!(e.state, oracle.state, "{what}");
                assert_eq!(e.state.x87_regs, before.x87_regs, "{what}");
                assert_eq!(e.state.x87_status, before.x87_status, "{what}");
                assert_eq!(e.state.x87_tag, before.x87_tag, "{what}");
                assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
                if expected.is_some() {
                    assert_eq!(e.state, before, "{what}");
                }
            }
        }
    }
}

// spec: EXEC-AMD64-62, A64-AMD64-3
#[test]
fn promoted_mmx_conversion_loop_matches_the_interpreter() {
    let mut code = vec![
        0x0f, 0x6f, 0x06, // head: movq mm0,[rsi]
        0x0f, 0x2a, 0xc0, // cvtpi2ps xmm0,mm0
        0x0f, 0x59, 0xc1, // mulps xmm0,xmm1
        0x0f, 0x2d, 0xc8, // cvtps2pi mm1,xmm0
        0x0f, 0x2c, 0xd0, // cvttps2pi mm2,xmm0
        0x66, 0x0f, 0x2a, 0x16, // cvtpi2pd xmm2,[rsi]
        0x66, 0x0f, 0x59, 0xd3, // mulpd xmm2,xmm3
        0x66, 0x0f, 0x2d, 0xda, // cvtpd2pi mm3,xmm2
        0x66, 0x0f, 0x2c, 0xe2, // cvttpd2pi mm4,xmm2
        0x0f, 0xfe, 0xca, // paddd mm1,mm2
        0x0f, 0xfe, 0xdc, // paddd mm3,mm4
        0x0f, 0xef, 0xcb, // pxor mm1,mm3
        0x0f, 0x7f, 0x0f, // movq [rdi],mm1
        0x48, 0x83, 0xc6, 0x08, // add rsi,8
        0x48, 0x83, 0xc7, 0x08, // add rdi,8
        0x48, 0xff, 0xc9, // dec rcx
    ];
    let back = code.len() as u8 + 2;
    code.extend([0x75, back.wrapping_neg()]); // jnz head
    code.extend([0x0f, 0x77, 0xd9, 0xe8, 0xcc]); // emms; fld1; int3
    workload(
        &code,
        |e| {
            e.state.regs[6] = DATA;
            e.state.regs[7] = DATA + 0x4000;
            e.state.regs[1] = 400;
            seed_mmx(&mut e.state, 1, 2);
            for lane in e.state.xmm[1].as_chunks_mut::<4>().0 {
                *lane = 0.375f32.to_le_bytes();
            }
            for lane in e.state.xmm[3].as_chunks_mut::<8>().0 {
                *lane = (-1.625f64).to_le_bytes();
            }
            let input: Vec<u8> = (0..800i32)
                .flat_map(|n| ((n - 400) * 37_123).to_le_bytes())
                .collect();
            e.memory.write(DATA, &input).unwrap();
        },
        &[],
    );
}

// spec: A64-CTL-13, A64-AMD64-1, A64-MEM-5
#[test]
fn overflow_relocates_a_blocked_amd64_cache_and_preserves_fault_recovery() {
    if !crate::cache::tests::isolated_pool(
        "executor::amd64::tests::overflow_relocates_a_blocked_amd64_cache_and_preserves_fault_recovery",
    ) {
        return;
    }
    let mut e = executor(&[
        0x48, 0x83, 0xc0, 0x01, // add rax, 1
        0x48, 0x8b, 0x19, // mov rbx, [rcx]
        0x90, // nop
    ]);
    e.state.regs[1] = DATA;
    e.memory.write(DATA, &0x1234_5678u64.to_le_bytes()).unwrap();
    assert_eq!(e.dispatch(1), None);
    assert!(e.code.native.completed);
    assert_eq!(e.state.regs[0], 1);
    let cache = e.code.native.cache_mut().unwrap();
    let (initial_len, initial_base) = (cache.len(), cache.base());
    // A fixed-size lease deliberately takes the space next to the cache.
    let blocker = crate::cache::CodeCache::new(initial_len).unwrap();
    assert_eq!(blocker.base(), initial_base + initial_len);

    // Exhaust the current lease (including any open hot/cold sub-arena) so the
    // next placement must roll over.
    {
        let cache = e.code.native.cache_mut().unwrap();
        let arena_words = cache.split_arena_remaining() / 4;
        if arena_words > 0 {
            let filler = vec![0xd503_201fu32; arena_words];
            assert!(cache.append_split(&filler, &[]).is_some());
        }
        let remaining_words = cache.len().saturating_sub(cache.used()) / 4;
        if remaining_words > 16 {
            let filler = vec![0xd503_201fu32; remaining_words - 16];
            assert!(cache.append(&filler).is_some());
        }
    }

    // Placing at a fresh RIP overflows the pinned lease and must relocate to a
    // strictly larger range rather than looping inside the original slot.
    assert_eq!(e.dispatch(2), None);
    assert!(e.code.native.completed);
    assert_eq!(e.state.regs[7], 0);
    assert_eq!(e.state.regs[3], 0x1234_5678);
    let relocated_len = e.code.native.cache_mut().unwrap().len();
    let relocated_base = e.code.native.cache_mut().unwrap().base();
    assert!(
        relocated_len > initial_len,
        "expected relocated cache to grow beyond {initial_len}, got {relocated_len}"
    );
    assert_ne!(relocated_base, initial_base);

    // Verify fault recovery still maps sites against the relocated cache base.
    e.state.rip = G + 4;
    e.state.regs[1] = SP;
    let exit = e.dispatch(1);
    assert_eq!(
        exit,
        Some(Exit64::Fault(Fault64 {
            rip: GuestVa(G + 4),
            kind: FaultKind64::Read(GuestVa(SP)),
        }))
    );
    assert_eq!(e.interpreter_fallbacks(), 0);
}
