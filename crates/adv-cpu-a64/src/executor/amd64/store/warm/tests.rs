use super::*;
use crate::{
    cache::CodeCache,
    executor::amd64::{Amd64Executor, fault},
    translate::front::amd64::TRACES,
};
use adv_cpu_core::{
    amd64::{GuestVa, Prot},
    fault_recovery,
};
use rustc_hash::FxHashSet;

const G: u64 = 0x1000;

fn executor(at: &[(u64, &[u8])]) -> Amd64Executor {
    let mut memory = SparseMemory::with_aperture(32, GuestVa(0), 1 << 20).unwrap();
    memory.map_zeroed(G, 0x4000, Prot::RWX.into()).unwrap();
    memory.map_zeroed(0x8000, 0x1000, Prot::RW.into()).unwrap();
    memory.write(G, &[0xcc; 0x4000]).unwrap();
    for (rip, code) in at {
        memory.write(*rip, code).unwrap();
    }
    fault_recovery::install_amd64(fault::redirect).unwrap();
    let mut e = Amd64Executor::new(memory);
    // Other tests share the pool, so never depend on growing a lease there.
    e.code.native.cache = Some(CodeCache::new(4 * CHUNK).unwrap());
    e
}

fn prepare(e: &mut Amd64Executor, hints: impl IntoIterator<Item = u64>) -> bool {
    let mut hints = hints.into_iter();
    e.prepare_entries(|| hints.next())
}

/// Wait for the worker without letting the owner place anything.
fn compiled(e: &mut Amd64Executor) {
    let store = &mut e.code.native;
    while store.warm.drafts.values().any(|draft| draft.done.is_none()) {
        store.collect();
        thread::yield_now();
    }
}

fn run(e: &mut Amd64Executor, rip: u64, fuel: u64) {
    e.state.rip = rip;
    assert_eq!(e.run_chunk(fuel), None);
}

// spec: A64-AMD64-1
#[test]
fn hinted_entries_run_without_another_translation_or_an_early_hit() {
    // inc rax; jmp +0xffa to the next page; inc rbx; nop
    let mut e = executor(&[
        (G, &[0x48, 0xff, 0xc0, 0xe9, 0xf8, 0x0f, 0, 0]),
        (G + 0x1000, &[0x48, 0xff, 0xc3, 0x90]),
        (G + 0x2000, &[0xff, 0xd0]), // call rax
    ]);
    let before = e.state.clone();
    let hints = [G, G + 0x1000, G + 0x2000, G, 0x8000, u64::MAX];
    assert!(prepare(&mut e, hints));
    compiled(&mut e);
    assert!(!prepare(&mut e, []));
    assert!(e.code.native.warm.worker.is_none());
    assert_eq!(e.state, before);
    assert!(e.observed_entries().is_empty());
    assert_eq!(e.prepared_entries(0..u64::MAX).placed, 2);
    assert_eq!(e.prepared_entries(0..u64::MAX).used, 0);
    // The call waits for the registers that its first visit brings.
    assert!(!e.code.native.entries.contains_key(&(G + 0x2000)));

    let traces = TRACES.get();
    run(&mut e, G, 4);
    assert_eq!(TRACES.get(), traces);
    assert_eq!((e.state.regs[0], e.state.regs[3]), (1, 1));
    assert_eq!(e.state.rip, G + 0x1004);
    assert_eq!(
        e.observed_entries(),
        [(GuestVa(G), 1), (GuestVa(G + 0x1000), 1)]
    );
    assert_eq!(e.prepared_entries(0..u64::MAX).used, 2);
}

// spec: A64-AMD64-1
#[test]
fn a_unit_whose_bytes_changed_is_never_placed() {
    for claimed in [false, true] {
        let mut e = executor(&[(G, &[0x48, 0xff, 0xc0, 0x90])]);
        prepare(&mut e, [G]);
        compiled(&mut e);
        e.memory.write(G, &[0x48, 0xff, 0xc3]).unwrap(); // inc rbx
        if !claimed {
            prepare(&mut e, []);
            assert!(!e.code.native.entries.contains_key(&G));
            assert_eq!(e.code.native.free_counters, [0]);
        }
        run(&mut e, G, 2);
        assert_eq!((e.state.regs[0], e.state.regs[3]), (0, 1));
        let prepared = Prepared {
            total_stale: 1,
            ..Prepared::default()
        };
        assert_eq!(e.prepared_entries(0..u64::MAX), prepared);
        assert_eq!(e.code.native.counters, [1]);
    }
}

// spec: A64-AMD64-1
#[test]
fn a_cold_miss_claims_a_finished_unit_and_withdraws_an_unfinished_one() {
    let mut e = executor(&[(G, &[0x48, 0xff, 0xc0, 0x90])]);
    prepare(&mut e, [G]);
    compiled(&mut e);
    let traces = TRACES.get();
    run(&mut e, G, 2);
    assert_eq!(TRACES.get(), traces);
    assert_eq!(e.prepared_entries(0..u64::MAX).used, 1);
    assert_eq!(e.prepared_entries(0..G).placed, 0);
    // The claim left nothing to do but to let the worker go.
    assert!(e.code.native.warm.worker.is_some());
    assert!(!prepare(&mut e, []));
    assert!(e.code.native.warm.worker.is_none());
    // New code at the address is the guest's own translation.
    e.memory.write(G, &[0x48, 0xff, 0xc3]).unwrap();
    run(&mut e, G, 2);
    let prepared = e.prepared_entries(0..u64::MAX);
    assert_eq!((prepared.placed, prepared.used), (1, 0));

    let mut e = executor(&[(G, &[0x48, 0xff, 0xc0, 0x90])]);
    prepare(&mut e, [G]);
    // A result with another ticket belongs to a withdrawn draft.
    e.code.native.warm.drafts.get_mut(&G).unwrap().ticket = 0;
    drop(e.code.native.warm.worker.as_mut().unwrap().jobs.take());
    let thread = e.code.native.warm.worker.as_mut().unwrap().thread.take();
    thread.unwrap().join().unwrap();
    run(&mut e, G, 2);
    assert_eq!(e.state.regs[0], 1);
    assert_eq!(e.prepared_entries(0..u64::MAX), Prepared::default());
    assert_eq!(e.observed_entries(), [(GuestVa(G), 1)]);
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn warming_stops_before_the_cache_reclaims_live_code() {
    let mut e = executor(&[(G, &[0x90, 0xcc]), (G + 0x1000, &[0x90, 0xcc])]);
    e.code.native.cache = Some(CodeCache::new(CHUNK).unwrap());
    run(&mut e, G, 1);
    let root = e.code.native.entries[&G].root;
    prepare(&mut e, [G + 0x1000, G + 0x2000]);
    compiled(&mut e);
    let cache = e.code.native.cache_mut().unwrap();
    cache.select(CHUNK - 8, CHUNK);
    prepare(&mut e, []);
    assert_eq!(e.code.native.entries.len(), 1);
    assert_eq!(e.code.native.entries[&G].root, root);
    assert_eq!(e.prepared_entries(0..u64::MAX).placed, 0);
    assert_eq!(e.code.native.free_counters.len(), 1);
    // The end is final, and takes no further address.
    assert!(!e.prepare_entries(|| unreachable!()));
}

// spec: A64-AMD64-1
#[test]
fn one_step_decodes_a_bounded_window() {
    let mut e = executor(&[(G, &[0x90; 0x1000])]);
    let mut hints = G..G + 1000;
    assert!(e.prepare_entries(|| hints.next()));
    assert_eq!(e.code.native.warm.drafts.len(), WINDOW);
    assert_eq!(hints.start, G + WINDOW as u64);
    // Finished and withdrawn units share the window with the next ones.
    compiled(&mut e);
    e.code.native.warm.sent = WINDOW / 4;
    for draft in e.code.native.warm.drafts.values_mut().take(WINDOW / 2) {
        draft.pages[0].1 = u64::MAX;
    }
    let store = &mut e.code.native;
    store.submit(&mut e.memory, || unreachable!());
    store.warm.sent = 0;
    while e.prepare_entries(|| hints.next()) {
        compiled(&mut e);
    }
    assert_eq!(e.prepared_entries(0..u64::MAX).total_stale, WINDOW / 2);
    let placed = e.prepared_entries(0..u64::MAX).placed;
    assert_eq!(placed, 1000 - WINDOW / 2);
    run(&mut e, G, 32);
    assert_eq!(e.state.rip, G + 32);
}

// spec: A64-AMD64-1
#[test]
fn withdrawn_units_still_count_against_the_worker() {
    let mut e = executor(&[(G, &[0x90; 0x1000])]);
    for round in 1..4 {
        prepare(&mut e, G..G + 1000);
        assert!(e.code.native.warm.sent <= WINDOW, "round {round}");
        // Withdraw every draft while the worker still has its units.
        let store = &mut e.code.native;
        let drafts = std::mem::take(&mut store.warm.drafts);
        store
            .free_counters
            .extend(drafts.into_values().map(|draft| draft.counter));
    }
    let mut hints = G..G + 1000;
    while e.prepare_entries(|| hints.next()) {
        thread::yield_now();
    }
    assert_eq!(e.code.native.warm.sent, 0);
    // A late unit names a counter which another entry may own by then.
    let entries = e.code.native.entries.values();
    let counters: FxHashSet<_> = entries.map(|entry| entry.counter).collect();
    assert_eq!(counters.len(), e.code.native.entries.len());
}
