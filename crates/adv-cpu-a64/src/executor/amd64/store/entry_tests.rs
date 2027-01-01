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
    let compile =
        |path: &[Instruction]| tier1::compile(path, window, HostFeatures::get(), false, 0, false);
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
    let mut unit = tier1::compile(
        &[decode(&[0x8b, 0x01], 4096)], // mov eax,[rcx]
        None,
        HostFeatures::EMPTY,
        false,
        0,
        false,
    );
    let bytes = unit.words.len() * 4;
    // Only the unit would fit in the tail of a chunk of promoted code.
    cache.select(CHUNK - bytes, 2 * CHUNK);
    let mut redirects = Redirects::default();
    let first = append(&mut cache, &mut chunks, &mut redirects, &mut unit).unwrap();
    let second = append(&mut cache, &mut chunks, &mut redirects, &mut unit).unwrap();
    assert_eq!(second, first + bytes);
    assert_eq!(chunks[0].stubs, None);
    let (enter, leave, memory) = chunks[1].stubs.unwrap();
    assert_eq!(enter, cache.base() + CHUNK);
    assert!(enter < leave && leave < first);
    for root in [first, second] {
        let call = root + unit.entry - 4;
        let exit = root + unit.stubs.as_ref().unwrap().exit;
        assert_eq!(cache.word(call), a::bl(-((call - enter) as i32)));
        assert_eq!(cache.word(exit), a::b(-((exit - leave) as i32)));
        let start = root + unit.stubs.as_ref().unwrap().memory.unwrap();
        for (i, target) in memory.into_iter().enumerate() {
            assert!(leave < target && target < first);
            let at = start + i * 4;
            assert_eq!(cache.word(at), a::b(-((at - target) as i32)));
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
    assert!(!e.code.native.entries[&4098].checked);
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
        assert_eq!(e.code.native.entries[&4098].checked, fuel == 3);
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
    let mut leaf = [0x83, 0xc0, 1].repeat(35);
    leaf.push(0xc3);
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
    for fuel in [1, 17, 37, 39, 78, 137] {
        e.state = initial.clone();
        let mut oracle = initial.clone();
        let before = e.charged_instructions();
        assert_eq!(e.dispatch(fuel), None);
        let used = e.charged_instructions() - before;
        assert_eq!(used, if fuel < 39 { fuel } else { fuel / 39 * 39 });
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
    use super::super::ssa_run_tests::{DATA, G, executor};
    if adv_cpu_core::virtual_memory::host_page_size().unwrap() == 4096 {
        return;
    }
    let mut e = executor(&[0x8b, 0x06, 0xcc]); // mov eax,[rsi]; int3
    e.memory
        .protect(DATA + 4096, 4096, Default::default())
        .unwrap();
    let ordinary = DATA + 0x8000;
    for (address, faults) in [
        (DATA, 1),
        (ordinary, 1),
        (DATA, 2),
        (ordinary + 4096, 2),
        (DATA, 2),
    ] {
        e.memory
            .write(address, &(address as u32).to_le_bytes())
            .unwrap();
        e.state.regs[6] = address;
        e.state.rip = G;
        assert_eq!(e.dispatch(1), None);
        assert_eq!(e.state.regs[0], address as u32 as u64);
        assert_eq!(e.code.native.faults, faults);
    }
}
