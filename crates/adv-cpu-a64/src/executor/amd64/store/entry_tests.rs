use super::*;
use crate::translate::front::amd64::decode;
use adv_cpu_core::amd64::{GuestVa, Prot};

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn first_root_reserves_both_stubs_in_its_chunk() {
    let mut cache = CodeCache::new(2 * CHUNK).unwrap();
    let mut chunks = Vec::new();
    let mut unit = tier1::compile(
        &[decode(&[0xeb, 0], 4096)],
        None,
        HostFeatures::EMPTY,
        false,
        0,
        false,
    );
    let bytes = unit.words.len() * 4;
    // Only the unit would fit in the tail of a chunk of promoted code.
    cache.select(CHUNK - bytes, 2 * CHUNK);
    let soft = FxHashSet::default();
    let first = append(&mut cache, &mut chunks, &soft, &mut unit).unwrap();
    let second = append(&mut cache, &mut chunks, &soft, &mut unit).unwrap();
    assert_eq!(second, first + bytes);
    assert_eq!(chunks[0].stubs, None);
    let (enter, leave) = chunks[1].stubs.unwrap();
    assert_eq!(enter, cache.base() + CHUNK);
    assert!(enter < leave && leave < first);
    for root in [first, second] {
        let call = root + unit.entry - 4;
        let exit = root + unit.stubs.as_ref().unwrap().exit;
        assert_eq!(cache.word(call), a::bl(-((call - enter) as i32)));
        assert_eq!(cache.word(exit), a::b(-((exit - leave) as i32)));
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
    // Give the jump a counter with both a page adjustment and a displacement.
    e.code.native.counters.resize(20_000, 0);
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
fn linked_entry_counts_past_the_code_index_limit() {
    let mut memory = SparseMemory::new(1);
    memory.map_zeroed(4096, 4096, Prot::RWX.into()).unwrap();
    memory.write(4096, &[0xeb, 0xfe]).unwrap(); // jmp self
    let mut e = super::super::Amd64Executor::new(memory);
    e.state.rip = 4096;
    assert_eq!(e.dispatch(1), None);
    let slot = e.code.native.entries[&4096].counter;
    e.code.native.counters[slot] = u64::from(u32::MAX) - 1;
    for _ in 0..3 {
        assert_eq!(e.dispatch(1), None);
    }
    assert_eq!(e.code.native.counters[slot], u64::from(u32::MAX) + 2);
    assert_eq!(e.observed_entries(), [(GuestVa(4096), u32::MAX)]);
}
