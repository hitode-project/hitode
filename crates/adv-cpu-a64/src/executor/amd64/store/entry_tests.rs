use super::*;
use crate::translate::front::amd64::decode;
use adv_cpu_core::amd64::{GuestVa, Prot};

// spec: A64-AMD64-1, A64-CTL-4, A64-CTL-9
#[test]
fn tier1_linked_path_word_budgets() {
    use crate::translate::front::amd64::trace;

    const HEAD: u64 = 0x1_4000_0000;
    let mut memory = SparseMemory::with_aperture(4, GuestVa(HEAD), 1 << 20).unwrap();
    memory.map_zeroed(HEAD, 4096, Prot::RWX.into()).unwrap();
    let code = [
        0xe8, 3, 0, 0, 0, // call leaf
        0x89, 0xc1, 0xcc, // mov ecx,eax; int3
        0x8b, 4, 0x24, 0xc3, // leaf: mov eax,[rsp]; ret
    ];
    memory.write(HEAD, &code).unwrap();
    let mut head = trace(&mut memory, HEAD);
    let leaf = trace(&mut memory, HEAD + 8);
    let window = memory.aperture().map(Into::into);
    let compile = |path: &[Instruction]| {
        tier1::compile(path, window, HostFeatures::get(), false, 0, false, &[])
    };
    // Count from the linked entry, including fuel and stack guards.
    let caller = compile(&head);
    let call = caller.links.iter().find(|link| link.call).unwrap();
    let words = (call.offset - caller.entry) / 4 + 1;
    assert!(words <= 26, "entry through BL: {words} words");
    let callee = compile(&leaf);
    let through_return = |unit: &tier1::Unit| {
        let hit = unit
            .words
            .iter()
            .position(|&w| w & !(31 << 5) == a::ret(abi::r(0)))
            .unwrap();
        hit + 1 - unit.entry / 4
    };
    let words = through_return(&callee);
    assert!(words <= 23, "entry through predicted return: {words} words");

    Store::default().stitch(&mut memory, &mut head, u64::MAX, None);
    let joined = compile(&head);
    let [exit] = &joined.links[..] else {
        panic!("expected a single continuation edge");
    };
    assert_eq!(exit.target, HEAD + 7);
    let words = (exit.offset - joined.entry) / 4 + 1;
    assert!(words <= 30, "call, leaf and continuation: {words} words");
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn first_root_reserves_shared_stubs_in_its_chunk() {
    let mut cache = CodeCache::new(2 * CHUNK).unwrap();
    let mut chunks = Vec::new();
    let compile_one = || {
        tier1::compile(
            &[decode(&[0x8b, 0x01], 4096)], // mov eax,[rcx]
            None,
            HostFeatures::EMPTY,
            false,
            0,
            false,
            &[],
        )
    };
    let mut unit1 = compile_one();
    let mut unit2 = compile_one();
    let bytes = unit1.words.len() * 4;
    let hot_bytes = unit1.hot_end * 4;
    let cold_bytes = bytes - hot_bytes;
    assert!(hot_bytes > 0 && cold_bytes > 0);
    // Only the unit would fit in the tail of a chunk of promoted code.
    cache.select(CHUNK - bytes, 2 * CHUNK);
    let mut redirects = Redirects::default();
    let first = append(
        &mut cache,
        &mut chunks,
        &mut redirects,
        &mut unit1,
        true,
        ArenaKind::Cold,
    )
    .unwrap();
    let second = append(
        &mut cache,
        &mut chunks,
        &mut redirects,
        &mut unit2,
        true,
        ArenaKind::Cold,
    )
    .unwrap();
    assert_eq!(second.root, first.root + hot_bytes);
    let first_cold = first.cold.expect("split cold placement");
    let second_cold = second.cold.expect("split cold placement");
    assert_eq!(second_cold + cold_bytes, first_cold);
    assert_eq!(chunks[0].stubs, None);
    let (enter, leave, memory, _ret_miss) = chunks[1].stubs.unwrap();
    assert_eq!(enter, cache.base() + CHUNK);
    assert!(enter < leave && leave < first.root);
    for (placed, unit) in [(first, &unit1), (second, &unit2)] {
        assert_eq!(unit.entry, 0, "Tier-1 unit has zero root prologue words");
        let cold = placed.cold.unwrap();
        let exit = cold + (unit.stubs.as_ref().unwrap().exit - hot_bytes);
        assert_eq!(cache.word(exit), a::b(-((exit - leave) as i32)));
        let calls = &unit.stubs.as_ref().unwrap().memory_calls;
        assert!(!calls.is_empty());
        for &(off, kind) in calls {
            let target = memory[kind as usize];
            assert!(leave < target && target < placed.root);
            let at = cold + (off - hot_bytes);
            assert_eq!(cache.word(at), a::bl(-((at - target) as i32)));
        }
    }
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-AMD64-3
#[test]
fn linked_entry_refunds_short_fuel_and_a_refused_stack_guard() {
    const END: u64 = 1 << 20;
    let mut memory = SparseMemory::with_aperture(4, GuestVa(0), END as usize).unwrap();
    memory.map_zeroed(4096, 4096, Prot::RWX.into()).unwrap();
    memory
        .map_zeroed(END - 4096, 4096, Prot::RW.into())
        .unwrap();
    // jmp next; mov rax,[rsp]; nop; int3
    memory
        .write(4096, &[0xeb, 0, 0x48, 0x8b, 4, 0x24, 0x90, 0xcc])
        .unwrap();
    let mut e = super::super::Amd64Executor::new(memory);
    e.state.rip = 4098;
    e.state.regs[4] = END - 8;
    assert_eq!(e.dispatch(2), None);
    assert!(!e.code.native.checked(4098));
    e.state.regs[0] = 42;
    e.state.regs[4] -= 1;
    e.state.rflags = 0xad7;
    for fuel in [2, 3] {
        e.state.rip = 4096;
        let charged = e.charged_instructions();
        let mut expected = e.state.clone();
        expected.rip = 4098;
        assert_eq!(e.dispatch(fuel), None);
        assert_eq!(e.state, expected);
        assert_eq!(e.charged_instructions() - charged, 1);
        assert_eq!(e.code.native.checked(4098), fuel == 3);
        assert_eq!(e.code.native.counters[0], 1);
    }
    assert_eq!(e.dispatch(2), None);
    assert_eq!((e.state.rip, e.state.regs[0]), (4103, 0));
    assert_eq!(
        e.observed_entries(),
        [(GuestVa(4096), 2), (GuestVa(4098), 2)]
    );
}

// spec: A64-AMD64-1
#[test]
fn linked_visits_leave_the_dispatch_heat_unchanged() {
    let mut memory = SparseMemory::new(1);
    memory.map_zeroed(4096, 4096, Prot::RWX.into()).unwrap();
    memory.write(4096, &[0xff, 0xe0]).unwrap(); // jmp rax
    let mut e = super::super::Amd64Executor::new(memory);
    e.state.rip = 4096;
    e.state.regs[0] = 4096;
    assert_eq!(e.dispatch(1), None);
    let slot = e.code.native.entries[&4096].counter;
    let before = e.charged_instructions();
    assert_eq!(e.dispatch(128), None);
    assert_eq!(e.charged_instructions() - before, 128);
    assert_eq!(e.code.native.counters[slot], 2);
    let hot = crate::policy::amd64::HOT;
    for _ in 0..hot {
        assert_eq!(e.dispatch(1), None);
    }
    assert_eq!(e.observed_entries(), [(GuestVa(4096), hot.into())]);
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-CTL-7
#[test]
fn a_call_chain_can_grow_at_slice_exhaustion_and_retire_with_its_callee() {
    use super::super::ssa_run_tests::{G, SP, executor};
    let mut code = vec![0xe8, 0xfb, 0x0f, 0, 0]; // call across a page
    code.extend([0xff, 0xc9, 0x75, 0xf7, 0xcc]); // dec ecx; jne head
    let mut leaf = [0x83, 0xc0, 1].repeat(TRACE + 3);
    leaf.push(0xc3);
    let count = (TRACE + 7) as u64;
    let mut e = executor(&code);
    e.memory.write(G + 4096, &leaf).unwrap();
    e.state.regs[1] = 100_000;
    let initial = e.state.clone();
    let mut reference = executor(&code);
    reference.memory.write(G + 4096, &leaf).unwrap();
    for _ in 0..16 {
        assert_eq!(e.dispatch(None), None);
        if e.code.native.compiler.is_some() {
            e.code.native.finish_compilation();
            if e.code.native.joined(G) {
                break;
            }
        }
    }
    assert!(e.code.native.joined(G));
    for fuel in [1, 17, 37, count, 2 * count, 3 * count + 20] {
        e.state = initial.clone();
        let mut oracle = initial.clone();
        let before = e.charged_instructions();
        assert_eq!(e.dispatch(fuel), None);
        let used = e.charged_instructions() - before;
        assert_eq!(
            used,
            if fuel < count {
                fuel
            } else {
                fuel / count * count
            }
        );
        for _ in 0..used {
            oracle.step(&mut reference.memory).unwrap();
        }
        assert_eq!(e.state, oracle);
    }
    e.memory.write(G + 4098, &[2]).unwrap();
    e.code.native.sync(&e.memory);
    assert!(!e.code.native.ready(&e.memory, G));
    let mut slot = [0; 8];
    e.memory.read(SP - 8, &mut slot).unwrap();
    assert_eq!(u64::from_le_bytes(slot), G + 5);
}

// spec: A64-AMD64-2
#[test]
fn an_access_can_return_to_the_window_without_oscillating() {
    use super::super::memory::{FAULT_THRESHOLD, MAX_CHECKED_RESTORES};
    use super::super::ssa_run_tests::{DATA, G, executor};
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    let mut e = executor(&[0x8b, 0x06, 0xcc]); // mov eax,[rsi]; int3
    e.memory
        .protect(DATA + 4096, 4096, Default::default())
        .unwrap();
    let ordinary = DATA + 0x8000;
    let mut total_faults = 0usize;
    let run_at = |e: &mut super::super::Amd64Executor, address: u64| {
        e.memory
            .write(address, &(address as u32).to_le_bytes())
            .unwrap();
        e.state.regs[6] = address;
        e.state.rip = G;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.state.regs[0], address as u32 as u64);
    };
    // Each restore cycle requires FAULT_THRESHOLD faults to redirect, then a
    // checked access to ordinary memory restores the site up to MAX_CHECKED_RESTORES times.
    for round in 0..usize::from(MAX_CHECKED_RESTORES) {
        for k in 0..usize::from(FAULT_THRESHOLD) {
            run_at(&mut e, DATA);
            total_faults += 1;
            assert_eq!(e.code.native.faults, total_faults);
            assert_eq!(
                !e.code.native.redirects.originals.is_empty(),
                k + 1 == usize::from(FAULT_THRESHOLD)
            );
        }
        // Checked access on a fresh ordinary page restores the site cleanly.
        run_at(&mut e, ordinary + (round as u64) * 4096);
        assert_eq!(e.code.native.faults, total_faults);
        assert!(e.code.native.redirects.originals.is_empty());
    }
    // After MAX_CHECKED_RESTORES restores, another FAULT_THRESHOLD faults keeps
    // the site permanently on the sparse path without oscillating.
    for _ in 0..usize::from(FAULT_THRESHOLD) {
        run_at(&mut e, DATA);
        total_faults += 1;
        assert_eq!(e.code.native.faults, total_faults);
    }
    assert!(!e.code.native.redirects.originals.is_empty());
    run_at(&mut e, ordinary + u64::from(MAX_CHECKED_RESTORES) * 4096);
    assert!(!e.code.native.redirects.originals.is_empty());
    run_at(&mut e, DATA);
    assert_eq!(e.code.native.faults, total_faults);
}

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn tier1_cold_memory_is_compact_and_hot_end_avoids_cross_tbz() {
    use crate::translate::front::amd64::trace;

    const HEAD: u64 = 0x1_4000_0000;
    let mut memory = SparseMemory::with_aperture(4, GuestVa(HEAD), 1 << 20).unwrap();
    memory.map_zeroed(HEAD, 4096, Prot::RWX.into()).unwrap();
    // Realistic load/store/stack/branch trace:
    //   push rbp; mov eax,[rcx]; mov edx,[rcx+8]; add eax,edx;
    //   mov [rcx+16],eax; test eax,eax; jz +0; pop rbp; ret
    let code = [
        0x55, // push rbp
        0x8b, 0x01, // mov eax,[rcx]
        0x8b, 0x51, 0x08, // mov edx,[rcx+8]
        0x01, 0xd0, // add eax,edx
        0x89, 0x41, 0x10, // mov [rcx+16],eax
        0x85, 0xc0, // test eax,eax
        0x74, 0x02, // jz +2
        0x5d, // pop rbp
        0xc3, // ret
        0x90, 0xcc, // nop; int3
    ];
    memory.write(HEAD, &code).unwrap();
    let path = trace(&mut memory, HEAD);
    let window = memory.aperture().map(Into::into);
    let unit = tier1::compile(&path, window, HostFeatures::get(), false, 0, false, &[]);
    assert!(unit.hot_end > unit.entry / 4);
    assert!(unit.hot_end < unit.words.len());
    // Cold section stays compact (chunk-shared read/write/ret_miss stubs, zero eager NOP veneers).
    let cold_words = unit.words.len() - unit.hot_end;
    assert!(
        cold_words <= 140,
        "unexpectedly bloated cold section: {cold_words} words (total {})",
        unit.words.len()
    );
    // Verify NO TBZ/TBNZ instruction in the hot section branches into the cold section.
    for (idx, &w) in unit.words[..unit.hot_end].iter().enumerate() {
        // TBZ/TBNZ encoding: bits [30:25] == 0b011011 (0x36/0x37/0xb6/0xb7).
        if w & 0x7e00_0000 == 0x3600_0000 {
            let imm14 = ((w >> 5) & 0x3fff) as i32;
            let disp = (imm14 << 18) >> 18;
            let target = (idx as isize + disp as isize) as usize;
            assert!(
                target < unit.hot_end,
                "TBZ/TBNZ at hot word {idx} branches across hot_end ({}) to {target}",
                unit.hot_end
            );
        }
    }
}

// spec: A64-AMD64-1
#[test]
fn shadow_return_stack_resyncs_three_deep_and_unwinds_stale_entries() {
    use super::super::ssa_run_tests::{DATA, G, SP, executor};

    // f0: call f1; mov eax,1; int3
    // f1: call f2; int3
    // f2: call f3; int3
    // f3: add rsp, 16; ret 0  (out-of-line return skipping f2 and f1 -> resyncs depth 2!)
    let mut code = Vec::new();
    // f0 (G + 0): call f1 (+6 -> G+11)
    code.extend([0xe8, 6, 0, 0, 0]);
    code.extend([0xb8, 1, 0, 0, 0, 0xcc]); // G+5: mov eax,1; int3
    // f1 (G + 11): call f2 (G+17)
    code.extend([0xe8, 1, 0, 0, 0, 0xcc]);
    // f2 (G + 17): call f3 (G+23)
    code.extend([0xe8, 1, 0, 0, 0, 0xcc]);
    // f3 (G + 23): add rsp, 16; ret 0 (prevents stitching so shadow::pop runs)
    code.extend([0x48, 0x83, 0xc4, 16, 0xc2, 0, 0]);

    let mut e = executor(&code);
    e.set_stack_bounds(DATA..SP);
    // Warm up and run the 2-frame skip (depth 3 -> matches entry at depth -2).
    while e.state.rip != G + 10 {
        assert_eq!(e.dispatch(32), None);
    }
    assert_eq!(e.state.regs[0], 1);
    assert_eq!(e.state.regs[4], SP);
    assert_eq!(e.code.native.depth(), 0);

    // Repeat with all units already placed and linked: should complete in ONE slice!
    e.state.rip = G;
    e.state.regs[0] = 0;
    e.state.regs[4] = SP;
    assert_eq!(e.dispatch(64), None);
    assert_eq!(
        (e.state.rip, e.state.regs[0], e.state.regs[4]),
        (G + 10, 1, SP)
    );
    assert_eq!(e.code.native.depth(), 0);

    // Now test >3-frame unwind (5 nested calls, innermost does `add rsp, 32; ret 0`
    // back to the outermost caller): must unwind stale entries so depth returns to 0!
    let mut deep = Vec::new();
    for _ in 0..5 {
        deep.extend([0xe8, 1, 0, 0, 0, 0xcc]); // call next; int3 (6 bytes each)
    }
    // At G + 30: add rsp, 32; ret 0 -> returns to G + 5!
    deep.extend([0x48, 0x83, 0xc4, 32, 0xc2, 0, 0]);
    let mut e2 = executor(&deep);
    e2.set_stack_bounds(DATA..SP);
    while e2.state.rip != G + 5 {
        assert_eq!(e2.dispatch(32), None);
    }
    assert_eq!(e2.state.regs[4], SP);
    assert_eq!(e2.code.native.depth(), 0);
}

// spec: A64-AMD64-1
#[test]
fn two_way_ibt_keeps_colliding_targets_and_populates_on_place() {
    use super::super::ssa_run_tests::{G, executor};

    // Indirect jump dispatcher at G: jmp rax
    let mut e = executor(&[0xff, 0xe0]);
    let t1 = G + 0x1000;
    // Collides with t1 in 17-bit folded set index: delta 0x40020 flips bit 18
    // (above the 17-bit slice) and bit 5, which cancels (0x40020 >> 13) == 0x20.
    let t2 = t1 + 0x40020;
    assert_eq!(
        super::super::shadow::slot(t1),
        super::super::shadow::slot(t2)
    );
    e.memory
        .map_zeroed(t2 & !4095, 4096, Prot::RWX.into())
        .unwrap();
    e.memory.write(t1, &[0xb8, 1, 0, 0, 0, 0xcc]).unwrap();
    e.memory.write(t2, &[0xb8, 2, 0, 0, 0, 0xcc]).unwrap();
    // Place both targets.
    for target in [t1, t2] {
        e.state.rip = target;
        assert_eq!(e.dispatch(1), None);
    }
    assert_ne!(e.code.native.ibt.lookup(t1), 0);
    assert_ne!(e.code.native.ibt.lookup(t2), 0);
    // Both colliding targets must hit inline through the 2-way IBT in a single slice!
    for (target, expected) in [(t1, 1), (t2, 2), (t1, 1), (t2, 2)] {
        e.state.rip = G;
        e.state.regs[0] = target;
        e.state.regs[0] = target;
        assert_eq!(e.dispatch(2), None);
        assert_eq!((e.state.rip, e.state.regs[0]), (target + 5, expected));
    }
    // Retiring t1 clears only t1, keeping t2 live in the same set.
    e.memory.write(t1 + 1, &[9]).unwrap();
    e.code.native.sync(&e.memory);
    assert_eq!(e.code.native.ibt.lookup(t1), 0);
    assert_ne!(e.code.native.ibt.lookup(t2), 0);
}

// spec: A64-AMD64-2
#[test]
fn mapping_generation_change_restores_sticky_16k_redirect() {
    use super::super::memory::FAULT_THRESHOLD;
    use super::super::ssa_run_tests::{DATA, G, executor};
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    // mov eax,[rsi]; int3
    let mut e = executor(&[0x8b, 0x06, 0xcc]);
    // Restrict neighbor 4 KiB page in the same 16 KiB granule so DATA faults.
    e.memory
        .protect(DATA + 4096, 4096, Default::default())
        .unwrap();
    e.memory.write(DATA, &0x1234_5678u32.to_le_bytes()).unwrap();
    for k in 0..usize::from(FAULT_THRESHOLD) {
        e.state.regs[6] = DATA;
        e.state.regs[0] = 0;
        e.state.rip = G;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.state.regs[0], 0x1234_5678);
        assert_eq!(e.code.native.faults, k + 1);
        assert_eq!(
            !e.code.native.redirects.originals.is_empty(),
            k + 1 == usize::from(FAULT_THRESHOLD)
        );
    }

    // Simulate clearing PAGE_GUARD / VirtualProtect upgrading the granule back to RW.
    e.memory
        .protect(DATA + 4096, 4096, Prot::RW.into())
        .unwrap();
    // Next dispatch sees mapping_generation change, restores the site to the direct fast path,
    // and executes with zero additional faults!
    e.state.rip = G;
    e.state.regs[0] = 0;
    assert_eq!(e.dispatch(1), None);
    assert_eq!(e.state.regs[0], 0x1234_5678);
    assert_eq!(e.code.native.faults, usize::from(FAULT_THRESHOLD));
    assert!(e.code.native.redirects.originals.is_empty());
}

// spec: A64-AMD64-1, PROC-CLOCK-5
#[test]
fn pause_spin_loop_yields_after_burst_with_exact_charge_and_flags() {
    use super::super::ssa_run_tests::{G, executor};
    use crate::policy::amd64::PAUSE_BURST;

    // Spin loop: dec rcx; pause; jne head; int3 (3 instructions per iteration)
    let code = [0x48, 0xff, 0xc9, 0xf3, 0x90, 0x75, 0xf9, 0xcc];
    let mut e = executor(&code);
    let mut oracle = executor(&code);
    // Warm up until the loop is promoted and its backedge runs natively.
    e.state.regs[1] = 1000;
    for _ in 0..2 * u32::from(tier2::HOT) {
        e.state.rip = G;
        assert_eq!(e.dispatch(3), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(G));
    // Reset to clean state and run a large fuel slice (65536): PAUSE burst must
    // exit early cleanly after PAUSE_BURST iterations with exact charge & flags!
    e.reset_pause_budget();
    e.state.rip = G;
    e.state.regs[1] = 1000;
    oracle.state = e.state.clone();
    let before = e.charged_instructions();
    assert_eq!(e.dispatch(65536), None);
    let charged = e.charged_instructions() - before;
    let expected_steps = 3 * u64::from(PAUSE_BURST) - 1;
    assert_eq!(charged, expected_steps);
    assert_eq!(e.state.rip, G + 5);
    for _ in 0..expected_steps {
        oracle.state.step(&mut oracle.memory).unwrap();
    }
    assert_eq!(e.state, oracle.state);
    assert_eq!(e.interpreter_fallbacks(), 0);
}

// spec: A64-AMD64-1, PROC-CLOCK-5
#[test]
fn pause_burst_reschedules_when_budgeted() {
    use crate::cpu::amd64::Amd64Cpu;
    use adv_cpu_core::amd64::{Backend64, Exit64};
    use std::time::Duration;

    const G: u64 = 0x4000;
    // Spin loop: dec rcx; pause; jne head; int3
    let code = [0x48, 0xff, 0xc9, 0xf3, 0x90, 0x75, 0xf9, 0xcc];
    let mut memory = SparseMemory::with_aperture(4, GuestVa(0), 1 << 20).unwrap();
    memory.map_zeroed(G, 4096, Prot::RWX.into()).unwrap();
    memory.write(G, &code).unwrap();
    let mut cpu = Amd64Cpu::new(memory);
    cpu.executor.state.rip = G;
    cpu.executor.state.regs[1] = 10_000;
    cpu.set_execution_budget(Some(Duration::from_secs(10)));
    let exit = cpu.run(None);
    assert_eq!(exit, Exit64::Reschedule);
    assert!(cpu.executor.state.regs[1] > 9_000);
}

// spec: A64-AMD64-4
#[test]
fn join_relinks_existing_callers_for_promoted_tier2_loop() {
    use super::super::ssa_run_tests::{G, executor};

    // Caller at G+0x1000 jumps into loop head at G.
    // Loop at G: add eax, 1; dec ecx; jne G; int3
    let loop_code = [0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf9, 0xcc];
    let mut e = executor(&loop_code);
    let caller = G + 0x1000;
    let mut jmp = vec![0xe9];
    jmp.extend((G.wrapping_sub(caller + 5) as i32).to_le_bytes());
    e.memory.write(caller, &jmp).unwrap();
    // Place caller first, then loop head so caller links to Tier-1 loop head.
    e.state.regs[1] = 1;
    e.state.rip = caller;
    assert_eq!(e.dispatch(1), None);
    assert_eq!(e.state.rip, G);
    assert_eq!(e.dispatch(3), None);
    assert_eq!(e.state.rip, G + 7);
    let tier1_body = e.code.native.entries[&G].body;
    // Warm loop head until promoted and compiled.
    for _ in 0..2 * u32::from(tier2::HOT) {
        e.state.regs[1] = 2;
        e.state.rip = G;
        assert_eq!(e.dispatch(10), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(G));
    // Force plain Tier-2 join (without private SSA body) to test Promotion::None relinking.
    if !e.code.native.joined(G) {
        e.code
            .native
            .entries
            .get_mut(&G)
            .unwrap()
            .region
            .as_mut()
            .unwrap()
            .ssa = None;
        e.code.native.join(G);
    }
    let tier2_body = e.code.native.entries[&G].body;
    assert_ne!(tier2_body, tier1_body);
    assert_eq!(e.code.native.ibt.lookup(G), tier2_body);
    // Verify caller's linked branch was patched to jump directly to tier2_body!
    let patch = e
        .code
        .native
        .edges
        .linked
        .of(G)
        .into_iter()
        .find(|p| p.source.0 == caller)
        .expect("caller linked to loop head");
    let cache = e.code.native.cache.as_ref().unwrap();
    assert_eq!(
        cache.word(patch.at),
        a::b((tier2_body as isize - patch.at as isize) as i32)
    );
}

// spec: A64-AMD64-4
#[test]
fn grow_skips_recompiling_identical_call_unit() {
    use super::super::ssa_run_tests::{G, executor};

    // Indirect call to an unseen target: extend() cannot inline anything beyond
    // the original 2-instruction unit, so grow() must NOT queue a zero-gain build.
    let code = [0x90, 0xff, 0xd0, 0xcc]; // nop; call rax; int3
    let mut e = executor(&code);
    e.state.regs[0] = G + 0x1000;
    e.memory.write(G + 0x1000, &[0xc3]).unwrap();
    assert_eq!(e.dispatch(2), None);
    assert!(e.code.native.entries.contains_key(&G));
    assert!(e.code.native.compiler.is_none());
    e.state.rip = G;
    e.code.native.grow(&mut e.memory, &e.state);
    assert!(e.code.native.entries[&G].sampled);
    assert!(e.code.native.compiler.is_none());
}

// spec: A64-AMD64-4
#[test]
fn short_loop_head_below_trace_limit_enters_discover_on_external_backedge() {
    use super::super::ssa_run_tests::{G, executor};

    // Head at G has < TRACE instructions (ends at a cross-page forward jump so
    // it is not stitched); a block on the next page jumps back to G. Connecting
    // that backedge must mark G Promotion::Discover even though count < TRACE.
    let tail = G + 0x1000;
    let mut head = vec![0x83, 0xc0, 1, 0xe9]; // add eax,1; jmp tail
    head.extend((tail.wrapping_sub(G + 8) as i32).to_le_bytes());
    let mut e = executor(&head);
    let mut back = vec![0xff, 0xc9, 0x0f, 0x85]; // dec ecx; jne G
    back.extend((G.wrapping_sub(tail + 8) as i32).to_le_bytes());
    back.push(0xcc);
    e.memory.write(tail, &back).unwrap();
    e.state.regs[1] = 2;
    assert_eq!(e.dispatch(2), None); // places G (count == 2 < TRACE)
    assert!(e.code.native.entries[&G].count < TRACE as u64);
    assert_eq!(e.dispatch(2), None); // places tail with backedge to G
    assert!(matches!(
        e.code.native.entries[&G].promotion,
        Promotion::Discover
    ));
}

// spec: A64-AMD64-1, A64-AMD64-2
#[test]
fn run_with_executes_directly_without_swapping_executor_state() {
    use crate::cpu::amd64::Amd64Cpu;
    use adv_cpu_core::amd64::{Amd64State, Exit64};

    const G: u64 = 0x4000;
    // add eax, 3; add eax, 4; int3
    let code = [0x83, 0xc0, 3, 0x83, 0xc0, 4, 0xcc];
    let mut mem = SparseMemory::with_aperture(4, GuestVa(0), 1 << 20).unwrap();
    mem.map_zeroed(G, 4096, Prot::RWX.into()).unwrap();
    mem.write(G, &code).unwrap();

    let mut cpu = Amd64Cpu::new(SparseMemory::new(1));
    cpu.executor.state.rip = 0xdead;
    cpu.executor.state.regs[0] = 0xbeef;

    let mut state = Amd64State::new(G);
    // Single-step 1 instruction via steps: Some(1).
    let exit = cpu.run_with(&mut state, &mut mem, Some(1));
    assert!(matches!(exit, Exit64::BudgetExceeded { rip, .. } if rip == GuestVa(G + 3)));
    assert_eq!((state.rip, state.regs[0]), (G + 3, 3));
    assert_eq!(
        (cpu.executor.state.rip, cpu.executor.state.regs[0]),
        (0xdead, 0xbeef)
    );

    // Run to completion via steps: None.
    let exit = cpu.run_with(&mut state, &mut mem, None);
    assert!(
        matches!(exit, Exit64::Fault(_)),
        "unexpected exit: {exit:?}"
    );
    assert_eq!((state.rip, state.regs[0]), (G + 6, 7));
    assert_eq!(
        (cpu.executor.state.rip, cpu.executor.state.regs[0]),
        (0xdead, 0xbeef)
    );
}

// spec: A64-AMD64-2
#[test]
fn sparse_locked_store_hits_private_tlb_and_matches_reference() {
    use super::super::ssa_run_tests::{G, executor};

    // lock add dword ptr [rsi], 5; xchg [rsi+4], eax; int3
    let code = [0xf0, 0x83, 0x06, 0x05, 0x87, 0x46, 0x04, 0xcc];
    let mut native = executor(&code);
    let mut reference = executor(&code);
    // Map a private page OUTSIDE the 1 MiB aperture so both locked writes go through
    // the sparse write_locked_ptr stub (and hit NativeTlb::write on the second run).
    const FAR: u64 = 0x2_0000_0000;
    for cpu in [&mut native, &mut reference] {
        cpu.memory.map_zeroed(FAR, 4096, Prot::RW.into()).unwrap();
        cpu.memory.write(FAR, &10u32.to_le_bytes()).unwrap();
        cpu.memory.write(FAR + 4, &20u32.to_le_bytes()).unwrap();
        cpu.state.regs[0] = 99;
        cpu.state.regs[6] = FAR;
    }
    for _ in 0..4 {
        native.state.rip = G;
        reference.state.rip = G;
        assert_eq!(native.dispatch(2), None);
        for _ in 0..2 {
            reference.state.step(&mut reference.memory).unwrap();
        }
        assert_eq!(native.state, reference.state);
        let (mut l, mut r) = ([0u8; 8], [0u8; 8]);
        native.memory.read(FAR, &mut l).unwrap();
        reference.memory.read(FAR, &mut r).unwrap();
        assert_eq!(l, r);
    }
    assert_eq!(native.interpreter_fallbacks(), 0);
}

// spec: A64-AMD64-1, A64-CTL-4
#[test]
fn indirect_jmp_canonical_check_stays_off_hot_ibt_hit_path() {
    use super::super::ssa_run_tests::{G, executor};
    use adv_cpu_core::amd64::Exit64;

    let unit = tier1::compile(
        &[decode(&[0xff, 0xe0], G)], // jmp rax
        None,
        HostFeatures::EMPTY,
        false,
        0,
        false,
        &[],
    );
    assert_eq!(unit.entry, 0);
    // SBFM/SBFX 64-bit opcode mask: bits [31:22] == 0b1001001101 (0x9340_0000).
    let hot_sbfx = unit.words[..unit.hot_end]
        .iter()
        .any(|&w| w & 0xffc0_0000 == 0x9340_0000);
    assert!(!hot_sbfx, "indirect jmp hot path must not run inline SBFX");
    let cold_sbfx = unit.words[unit.hot_end..]
        .iter()
        .any(|&w| w & 0xffc0_0000 == 0x9340_0000);
    assert!(cold_sbfx, "indirect jmp cold IBT-miss must keep SBFX");

    // Non-canonical target still faults identically to Tier 0.
    let mut native = executor(&[0xff, 0xe0]);
    let mut reference = executor(&[0xff, 0xe0]);
    let bad = 1u64 << 47;
    native.state.regs[0] = bad;
    reference.state.regs[0] = bad;
    let got = native.dispatch(4);
    let expected = reference
        .tier0
        .step(&mut reference.state, &mut reference.memory);
    assert!(matches!(got, Some(Exit64::Fault(_))));
    assert_eq!(got, expected);
    assert_eq!(native.state, reference.state);
}

// spec: A64-AMD64-2
#[test]
fn mapping_change_on_unrelated_page_keeps_pending_fault_counts() {
    use super::super::memory::FAULT_THRESHOLD;
    use super::super::ssa_run_tests::{DATA, G, executor};
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    let mut e = executor(&[0x8b, 0x06, 0xcc]); // mov eax,[rsi]; int3
    e.memory
        .protect(DATA + 4096, 4096, Default::default())
        .unwrap();
    let other = DATA + 0x8000;
    e.memory.write(DATA, &0x1234_5678u32.to_le_bytes()).unwrap();
    // Fault FAULT_THRESHOLD - 1 times, interleave an unrelated protection
    // change (bumps mapping_generation), then verify the very next fault
    // still reaches FAULT_THRESHOLD and redirects the site.
    for _ in 0..(FAULT_THRESHOLD - 1) {
        e.state.regs[6] = DATA;
        e.state.rip = G;
        assert_eq!(e.dispatch(1), None);
        assert!(e.code.native.redirects.originals.is_empty());
        e.memory.protect(other, 4096, Prot::READ.into()).unwrap();
        e.memory.protect(other, 4096, Prot::RW.into()).unwrap();
    }
    e.state.regs[6] = DATA;
    e.state.rip = G;
    assert_eq!(e.dispatch(1), None);
    assert!(
        !e.code.native.redirects.originals.is_empty(),
        "unrelated mapping changes must not clear pending fault counts"
    );
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-CTL-1
#[test]
fn hot_compaction_packs_sampled_units_and_callees_into_hot_arena() {
    use super::super::ssa_run_tests::{G, executor};

    // Three linked blocks on the same page so `caller` emits a genuine
    // `fast_flags` shortcut into `mid` (whose prefix kills all status flags):
    //   caller (G):      add eax, 1; jmp mid
    //   mid    (G+0x40): add eax, 2; call leaf; int3
    //   leaf   (G+0x80): add eax, 4; ret 0  (ret imm16 prevents extend() from inlining leaf)
    let mid = G + 0x40;
    let leaf = G + 0x80;
    let mut caller_code = vec![0x83, 0xc0, 1, 0xe9]; // add eax, 1; jmp rel32
    caller_code.extend((mid.wrapping_sub(G + 8) as i32).to_le_bytes());
    let mut e = executor(&caller_code);
    let mut mid_code = vec![0x83, 0xc0, 2, 0xe8]; // add eax, 2; call rel32
    mid_code.extend((leaf.wrapping_sub(mid + 8) as i32).to_le_bytes());
    mid_code.push(0xcc);
    e.memory.write(mid, &mid_code).unwrap();
    e.memory
        .write(leaf, &[0x83, 0xc0, 4, 0xc2, 0, 0]) // add eax, 4; ret 0
        .unwrap();

    // Place all three units in the Cold sub-arena first with fuel >= TRACE so
    // the `fast_flags` jump executes natively.
    let saved_sp = e.state.regs[4];
    let enough_fuel = u64::from(crate::policy::amd64::TRACE as u32) + 8;
    e.state.rip = leaf;
    assert_eq!(e.dispatch(1), None);
    e.state.rip = mid;
    e.state.regs[0] = 0;
    e.state.regs[4] = saved_sp;
    assert_eq!(e.dispatch(4), None);
    assert_eq!((e.state.rip, e.state.regs[0]), (mid + 8, 6));
    e.state.rip = G;
    e.state.regs[0] = 0;
    e.state.regs[4] = saved_sp;
    assert_eq!(e.dispatch(enough_fuel), None);
    assert_eq!((e.state.rip, e.state.regs[0]), (mid + 8, 7));

    let cold_mid_root = e.code.native.entries[&mid].root;
    let cold_leaf_root = e.code.native.entries[&leaf].root;
    let epoch = e.code.native.compact_epoch;
    assert!(!e.code.native.entries[&mid].is_compacted(epoch));
    assert!(!e.code.native.entries[&leaf].is_compacted(epoch));

    // Simulate post-boot cold code exceeding 2 * HOT_COLD_ARENA so compaction
    // activates, keeping chunk 0's stubs/veneers intact.
    {
        let cache = e.code.native.cache.as_mut().unwrap();
        let pad_words = vec![a::NOP; HOT_COLD_ARENA / 2];
        assert!(cache.append(&pad_words).is_some());
        assert!(cache.used() > 2 * HOT_COLD_ARENA);
    }

    // Trigger grow() on `mid` (whose trace does NOT grow because `leaf` ends
    // with `ret 0`): `mid` AND its direct callee `leaf` must both compact into
    // `ArenaKind::Hot`.
    e.state.rip = mid;
    e.code.native.grow(&mut e.memory, &e.state);
    e.code.native.finish_compilation();

    let epoch = e.code.native.compact_epoch;
    assert!(e.code.native.entries[&mid].is_compacted(epoch));
    assert!(e.code.native.entries[&leaf].is_compacted(epoch));
    assert!(!e.code.native.optimized(mid));
    assert!(!e.code.native.optimized(leaf));
    assert!(e.code.native.compacted_bytes > 0);

    let hot_range = e
        .code
        .native
        .cache
        .as_ref()
        .unwrap()
        .split_arena_range(ArenaKind::Hot)
        .expect("dedicated hot sub-arena opened");
    let hot_mid_root = e.code.native.entries[&mid].root;
    let hot_leaf_root = e.code.native.entries[&leaf].root;
    assert_ne!(hot_mid_root, cold_mid_root);
    assert_ne!(hot_leaf_root, cold_leaf_root);
    assert!(hot_range.contains(&hot_mid_root));
    assert!(hot_range.contains(&hot_leaf_root));
    assert!(
        hot_mid_root.abs_diff(hot_leaf_root) < 4096,
        "compacted hot units should pack densely together"
    );

    // Caller's linked branches (both the hot `fast_flags` shortcut and the
    // settled cold-stub branch) must point directly to `mid`'s compacted body,
    // and IBT must reflect the new body.
    let mid_body = e.code.native.entries[&mid].body;
    assert_eq!(e.code.native.ibt.lookup(mid), mid_body);
    let caller_patches: Vec<_> = e
        .code
        .native
        .edges
        .linked
        .of(mid)
        .into_iter()
        .filter(|p| p.source.0 == G)
        .collect();
    let fast_patch = caller_patches
        .iter()
        .copied()
        .find(|p| p.fast_flags)
        .expect("same-page caller into flag-killing mid must emit a fast_flags shortcut");
    let settled_patch = caller_patches
        .iter()
        .copied()
        .find(|p| !p.fast_flags)
        .expect("same-page caller must also link its settled exit to mid");
    let cache = e.code.native.cache.as_ref().unwrap();
    for patch in [fast_patch, settled_patch] {
        assert_eq!(
            cache.word(patch.at),
            a::b((mid_body as isize - patch.at as isize) as i32)
        );
    }

    // Full chain executes natively through compacted bodies with exact state
    // and fuel >= TRACE (taking the fast_flags shortcut).
    e.state.rip = G;
    e.state.regs[0] = 10;
    e.state.regs[4] = saved_sp;
    assert_eq!(e.dispatch(enough_fuel), None);
    assert_eq!((e.state.rip, e.state.regs[0]), (mid + 8, 17));

    // Checked rebuild on a compacted entry preserves `born`, updates `checked`,
    // redirects `fast_flags` callers to their settlement stub, and relinks
    // ordinary callers to the checked body.
    let mid_born = e.code.native.entries[&mid].born;
    e.state.rip = mid;
    assert!(
        e.code
            .native
            .place(&mut e.memory, &e.state, true, u64::MAX)
            .is_some()
    );
    assert_eq!(e.code.native.entries[&mid].born, mid_born);
    assert!(e.code.native.entries[&mid].guards.checked);
    let checked_body = e.code.native.entries[&mid].body;
    assert_ne!(checked_body, mid_body);
    let cache = e.code.native.cache.as_ref().unwrap();
    assert_eq!(
        cache.word(fast_patch.at),
        a::b((fast_patch.cold as isize - fast_patch.at as isize) as i32)
    );
    assert_eq!(
        cache.word(settled_patch.at),
        a::b((checked_body as isize - settled_patch.at as isize) as i32)
    );

    // Guest code invalidation cleanly retires the compacted `leaf` entry and
    // re-executes the modified code.
    e.memory.write(leaf + 2, &[9]).unwrap(); // add eax, 9
    e.code.native.sync(&e.memory);
    assert!(!e.code.native.ready(&e.memory, leaf));
    assert_eq!(e.code.native.ibt.lookup(leaf), 0);
    e.state.rip = G;
    e.state.regs[0] = 10;
    e.state.regs[4] = saved_sp;
    while e.state.rip != mid + 8 {
        assert_eq!(e.dispatch(6), None);
    }
    assert_eq!((e.state.rip, e.state.regs[0]), (mid + 8, 22));
}

// spec: A64-AMD64-4
#[test]
fn rejected_loop_discovery_stays_linked_across_hot_compaction() {
    use super::super::ssa_run_tests::{G, executor};

    // Head at G jumps across a page to `tail`, which branches back to G.
    // Because the head includes `int3`? No, make the loop exceed LOOP_LIMIT or
    // contain an unrecoverable indirect jump so tier2::recover returns None.
    // Here head jumps to tail (on next page), tail has an indirect jump / non-loop
    // pattern: use `head` with `jmp tail`, and `tail` with `push rbp; pop rbp; dec ecx; jnz head`
    // where head has `sub rsp, 8` (unbalanced RSP -> tier2::recover rejects it!).
    let tail = G + 0x1000;
    let mut head = vec![0x48, 0x83, 0xec, 0x08, 0xe9]; // sub rsp, 8; jmp tail
    head.extend((tail.wrapping_sub(G + 9) as i32).to_le_bytes());
    let mut e = executor(&head);
    // tail: add rsp, 8; dec ecx; jne G; int3  (cross-page jump inside makes recover fail)
    let mut back = vec![0x48, 0x83, 0xc4, 0x08, 0xff, 0xc9, 0x0f, 0x85];
    back.extend((G.wrapping_sub(tail + 12) as i32).to_le_bytes());
    back.push(0xcc);
    e.memory.write(tail, &back).unwrap();

    // Place head and tail so head enters Promotion::Discover.
    e.state.regs[1] = 2;
    assert_eq!(e.dispatch(2), None);
    assert_eq!(e.dispatch(3), None);
    assert!(matches!(
        e.code.native.entries[&G].promotion,
        Promotion::Discover
    ));

    // Warm head past HOT so promote() tries tier2::recover, rejects it, links
    // the backedge, and clears `can_discover`.
    for _ in 0..=u32::from(tier2::HOT) {
        e.state.rip = G;
        e.state.regs[1] = 2;
        assert_eq!(e.dispatch(5), None);
    }
    assert!(matches!(
        e.code.native.entries[&G].promotion,
        Promotion::None
    ));
    assert!(!e.code.native.entries[&G].can_discover);

    // Compact `tail` into ArenaKind::Hot: `G` must NOT re-enter Discover and
    // `tail`'s backedge must stay linked directly to `G.body`!
    {
        let cache = e.code.native.cache.as_mut().unwrap();
        let pad_words = vec![a::NOP; HOT_COLD_ARENA / 2];
        assert!(cache.append(&pad_words).is_some());
    }
    e.state.rip = tail;
    e.code.native.grow(&mut e.memory, &e.state);
    e.code.native.finish_compilation();
    let epoch = e.code.native.compact_epoch;
    assert!(e.code.native.entries[&tail].is_compacted(epoch));
    assert!(matches!(
        e.code.native.entries[&G].promotion,
        Promotion::None
    ));
    assert!(!e.code.native.entries[&G].has_back());
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn working_set_heat_sampling_compacts_hot_chain_without_fuel_exhaustion() {
    use super::super::ssa_run_tests::{G, executor};

    // Short chain ending at `int3` so execution ALWAYS exits before exhausting
    // COMPUTATION_SLICE (simulating frequent host-thunk / syscall exits):
    //   head (G):      add eax, 1; call mid; int3
    //   mid  (G+0x40): add eax, 2; jmp leaf  (tail-calls leaf)
    //   leaf (G+0x80): add eax, 4; ret 0     (ret imm16 prevents stitching)
    let mid = G + 0x40;
    let leaf = G + 0x80;
    let mut head_code = vec![0x83, 0xc0, 1, 0xe8]; // add eax,1; call mid
    head_code.extend((mid.wrapping_sub(G + 8) as i32).to_le_bytes());
    head_code.push(0xcc);
    let mut e = executor(&head_code);
    let mut mid_code = vec![0x83, 0xc0, 2, 0xe9]; // add eax,2; jmp leaf
    mid_code.extend((leaf.wrapping_sub(mid + 8) as i32).to_le_bytes());
    e.memory.write(mid, &mid_code).unwrap();
    e.memory
        .write(leaf, &[0x83, 0xc0, 4, 0xc2, 0, 0]) // add eax, 4; ret 0
        .unwrap();

    // Place all three units in Cold first (distinct dispatches keep mid & leaf
    // separate from head because leaf ends with `ret 0`).
    let saved_sp = e.state.regs[4];
    for &(rip, fuel) in &[(leaf, 1u64), (mid, 2), (G, 8)] {
        e.state.rip = rip;
        e.state.regs[0] = 0;
        e.state.regs[4] = saved_sp;
        assert_eq!(e.dispatch(fuel), None);
    }
    let cold_head = e.code.native.entries[&G].root;
    let cold_mid = e.code.native.entries[&mid].root;
    let cold_leaf = e.code.native.entries[&leaf].root;

    // Simulate > 1 MiB of cold code so working-set compaction activates.
    {
        let cache = e.code.native.cache.as_mut().unwrap();
        let pad = vec![a::NOP; HOT_COLD_ARENA / 2];
        assert!(cache.append(&pad).is_some());
    }

    // Run repeated short slices (fuel = 16, NEVER hitting COMPUTATION_SLICE or
    // grow()). Working-set heat sampling must compact head -> mid -> leaf into
    // a single 16 KiB-aligned `hot_arena` in DFS trace order!
    for _ in 0..(usize::from(COMPACT_HEAT) * HEAT_SAMPLE_STRIDE as usize + 2) {
        e.state.rip = G;
        e.state.regs[0] = 10;
        e.state.regs[4] = saved_sp;
        assert_eq!(e.dispatch(16), None);
        assert_eq!((e.state.rip, e.state.regs[0]), (G + 8, 17));
    }

    let epoch = e.code.native.compact_epoch;
    assert!(e.code.native.entries[&G].is_compacted(epoch));
    assert!(e.code.native.entries[&mid].is_compacted(epoch));
    assert!(e.code.native.entries[&leaf].is_compacted(epoch));
    let hot_range = e
        .code
        .native
        .cache
        .as_ref()
        .unwrap()
        .split_arena_range(ArenaKind::Hot)
        .expect("hot sub-arena opened by working-set heat sampling");
    assert_eq!(
        hot_range.start & ((16 << 10) - 1),
        0,
        "hot sub-arena should align to a 16 KiB Apple Silicon page boundary"
    );
    let hot_head = e.code.native.entries[&G].root;
    let hot_mid = e.code.native.entries[&mid].root;
    let hot_leaf = e.code.native.entries[&leaf].root;
    assert_ne!(hot_head, cold_head);
    assert_ne!(hot_mid, cold_mid);
    assert_ne!(hot_leaf, cold_leaf);
    assert!(hot_range.contains(&hot_head));
    assert!(hot_range.contains(&hot_mid));
    assert!(hot_range.contains(&hot_leaf));
    assert!(
        hot_head < hot_mid && hot_mid < hot_leaf,
        "DFS compaction should place caller -> callee -> leaf contiguously in order"
    );
    assert!(
        hot_leaf - hot_head < 4096,
        "hot chain should pack within a single 4 KiB / 16 KiB page"
    );
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn hot_compaction_rotates_epoch_on_scene_transition_within_budget() {
    use super::super::ssa_run_tests::{G, executor};

    let scene2 = G + 0x100;
    let mut e = executor(&[0x83, 0xc0, 1, 0xcc]); // scene1: add eax, 1; int3
    e.memory.write(scene2, &[0x83, 0xc0, 5, 0xcc]).unwrap(); // scene2: add eax, 5; int3

    e.state.rip = G;
    assert_eq!(e.dispatch(2), None);
    e.state.rip = scene2;
    assert_eq!(e.dispatch(2), None);
    {
        let cache = e.code.native.cache.as_mut().unwrap();
        let pad = vec![a::NOP; HOT_COLD_ARENA / 2];
        assert!(cache.append(&pad).is_some());
    }

    // Fill scene1's epoch budget artificially, then run scene2 repeatedly to
    // trigger scene-transition epoch rotation.
    let epoch1 = e.code.native.compact_epoch;
    e.code.native.compacted_bytes = COMPACT_BUDGET;
    e.code.native.cold_sample_hits = ROTATE_COLD_SAMPLES - 1;
    e.code.native.hot_sample_hits = 0;

    for _ in 0..(HEAT_SAMPLE_STRIDE as usize * 2) {
        e.state.rip = scene2;
        e.state.regs[0] = 0;
        assert_eq!(e.dispatch(2), None);
        assert_eq!((e.state.rip, e.state.regs[0]), (scene2 + 3, 5));
    }
    let epoch2 = e.code.native.compact_epoch;
    assert_ne!(epoch2, epoch1, "scene transition must rotate compact_epoch");
    assert!(e.code.native.entries[&scene2].is_compacted(epoch2));
    assert!(e.code.native.compacted_bytes < COMPACT_BUDGET);
}

// spec: A64-AMD64-1
#[test]
fn push_pop_narrow_test_and_zero_idiom_cut_hot_arm64_words() {
    use super::super::ssa_run_tests::{G, executor};
    use crate::translate::front::amd64::trace;

    // Prologue/epilogue + narrow bool check + zero idiom + 32-bit imm + setne:
    //   push rbp; push rbx; mov eax, 0x55555555; test al, al; jz +2;
    //   xor ecx, ecx; test edx, esi; setne bl; pop rbx; pop rbp; ret
    let code = [
        0x55, // push rbp
        0x53, // push rbx
        0xb8, 0x55, 0x55, 0x55, 0x55, // mov eax, 0x55555555
        0x84, 0xc0, // test al, al
        0x74, 0x02, // jz +2
        0x31, 0xc9, // xor ecx, ecx
        0x85, 0xf2, // test edx, esi
        0x0f, 0x95, 0xc3, // setne bl
        0x5b, // pop rbx
        0x5d, // pop rbp
        0xc3, // ret
    ];
    let mut e = executor(&code);
    let mut reference = executor(&code);
    let path = trace(&mut e.memory, G);
    let window = e.memory.aperture().map(Into::into);
    let unit = tier1::compile(&path, window, HostFeatures::get(), false, 0, false, &[]);
    // `mov eax, 0x55555555` uses single-word `orr w, wzr, #0x55555555`,
    // `test al, al; jz` uses `tst w, #0xff` without `ubfx`,
    // `push`/`pop` operate directly on pinned GPRs without scratch `mov`.
    assert!(
        unit.hot_end <= 42,
        "expected tight hot word count <= 42, got {}",
        unit.hot_end
    );
    // Verify `xor eax, eax` with live flags avoids `mrs nzcv` (0xd53b_4200).
    let zero_unit = tier1::compile(
        &[decode(&[0x31, 0xc0], G)], // xor eax, eax
        window,
        HostFeatures::get(),
        false,
        0,
        false,
        &[],
    );
    let has_mrs_nzcv = zero_unit.words[..zero_unit.hot_end]
        .iter()
        .any(|&w| (w & !31) == 0xd53b_4200);
    assert!(
        !has_mrs_nzcv,
        "xor eax, eax with live flags must avoid mrs nzcv"
    );

    // Differential verification across both zero and non-zero `edx & esi` and `al`.
    let ret_target = G + 0x200;
    e.memory.write(ret_target, &[0xcc]).unwrap();
    reference.memory.write(ret_target, &[0xcc]).unwrap();
    let sp = e.state.regs[4];
    for &(al, edx, esi) in &[(0u64, 0x5df4793u64, 0u64), (1, 7, 3), (0x100, 8, 8)] {
        e.memory.write(sp, &ret_target.to_le_bytes()).unwrap();
        reference
            .memory
            .write(sp, &ret_target.to_le_bytes())
            .unwrap();
        for cpu in [&mut e, &mut reference] {
            cpu.state.rip = G;
            cpu.state.regs[0] = al;
            cpu.state.regs[1] = 0xdead_beef;
            cpu.state.regs[2] = edx;
            cpu.state.regs[3] = 0x1234;
            cpu.state.regs[4] = sp;
            cpu.state.regs[5] = 0x5678;
            cpu.state.regs[6] = esi;
            cpu.state.rflags = 0x202;
        }
        assert_eq!(e.dispatch(16), None);
        while reference.state.rip != ret_target {
            reference.state.step(&mut reference.memory).unwrap();
        }
        assert_eq!(e.state, reference.state);
    }
}

// spec: A64-AMD64-2
#[test]
fn mid_guard_does_not_bypass_check_across_inlined_return() {
    use super::super::ssa_run_tests::{G, executor};
    use adv_cpu_core::amd64::Permissions;

    // Caller: call callee; mov edx, [r8+4]; int3
    // Callee: test eax, eax; jz skip; mov ecx, [r8]; skip: ret
    // When eax == 0, the taken branch skips `mov ecx, [r8]` and returns
    // inline to `mov edx, [r8+4]`. If `prove_mid` stops propagating bypass
    // across `ret`, `[r8+4]` would drop its aperture check and fail on a
    // sparse address outside the aperture.
    let callee = G + 0x40;
    let rel = (callee - (G + 5)) as i32;
    let mut caller = vec![0xe8];
    caller.extend_from_slice(&rel.to_le_bytes());
    caller.extend_from_slice(&[
        0x41, 0x8b, 0x50, 0x04, // mov edx, [r8+4]
        0xcc, // int3
    ]);
    let callee_code = [
        0x85, 0xc0, // test eax, eax
        0x74, 0x03, // jz +3 (to ret)
        0x41, 0x8b, 0x08, // mov ecx, [r8]
        0xc3, // ret
    ];

    let mut e = executor(&caller);
    e.memory.write(callee, &callee_code).unwrap();
    let sparse = 0x0000_0080_0000_0000u64; // well outside the 2 MiB test aperture
    let rw = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    e.memory.map_zeroed(sparse, 0x1000, rw).unwrap();
    e.memory
        .write(sparse, &0x1122_3344u32.to_le_bytes())
        .unwrap();
    e.memory
        .write(sparse + 4, &0x5566_7788u32.to_le_bytes())
        .unwrap();

    // First verify the stitched trace executes cleanly when eax == 0 and r8
    // points to sparse memory outside the aperture.
    e.state.rip = G;
    e.state.regs[0] = 0; // eax == 0 -> skips [r8], hits inlined ret -> [r8+4]
    e.state.regs[8] = sparse;
    assert_eq!(e.dispatch(64), None);
    assert_eq!(e.state.regs[2], 0x5566_7788);
    assert_eq!(e.state.rip, G + 9);

    // Also verify eax != 0 reads both [r8] and [r8+4] from sparse memory.
    e.state.rip = G;
    e.state.regs[0] = 1;
    e.state.regs[1] = 0;
    e.state.regs[2] = 0;
    e.state.regs[8] = sparse;
    assert_eq!(e.dispatch(64), None);
    assert_eq!(e.state.regs[1], 0x1122_3344);
    assert_eq!(e.state.regs[2], 0x5566_7788);
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn hot_compaction_filling_phase_does_not_spuriously_rotate_epoch() {
    use super::super::ssa_run_tests::{G, executor};

    let mut e = executor(&[0x83, 0xc0, 1, 0xcc]);
    e.state.rip = G;
    assert_eq!(e.dispatch(2), None);
    {
        let cache = e.code.native.cache.as_mut().unwrap();
        let pad = vec![a::NOP; HOT_COLD_ARENA / 2];
        assert!(cache.append(&pad).is_some());
    }

    let epoch1 = e.code.native.compact_epoch;
    // Simulate filling phase: budget is NOT full yet, so cold observations
    // must NOT accumulate toward post-fill rotation.
    e.code.native.compacted_bytes = 0;
    e.code.native.cold_sample_hits = 0;
    e.code.native.hot_sample_hits = 0;
    for _ in 0..(HEAT_SAMPLE_STRIDE as usize * 2) {
        e.state.rip = G;
        e.state.regs[0] = 0;
        assert_eq!(e.dispatch(2), None);
    }
    assert_eq!(
        e.code.native.compact_epoch, epoch1,
        "filling phase must not trigger a spurious epoch rotation"
    );
    assert_eq!(
        e.code.native.cold_sample_hits, 0,
        "cold rotation samples must not accumulate while budget is still filling"
    );
}
