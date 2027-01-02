use super::super::*;
use crate::{
    cache::DOMAIN,
    encode::{Reg, Size::X},
    translate::front::amd64::TRACE,
};
use adv_cpu_core::amd64::{GuestVa, Prot};

const G: u64 = 0x1_0000;
const CALLEE: u64 = G + 0x1000;
const OTHER: u64 = G + 0x2000;
const LEAF: u64 = G + 0x3000;
const DATA: u64 = 0x4_0000;
const SP: u64 = DATA + 0x800;

struct Guest {
    memory: SparseMemory,
    state: Amd64State,
    store: Store,
}

impl Guest {
    fn new(code: &[(u64, &[u8])]) -> Self {
        let mut memory = SparseMemory::with_aperture(32, GuestVa(0), 1 << 20).unwrap();
        memory.map_zeroed(G, 0x8000, Prot::RWX.into()).unwrap();
        memory.write(G, &[0xcc; 0x8000]).unwrap();
        memory.map_zeroed(DATA, 0x1000, Prot::RW.into()).unwrap();
        for (rip, bytes) in code {
            memory.write(*rip, bytes).unwrap();
        }
        fault_recovery::install_amd64(fault::redirect).unwrap();
        // Other tests share the pool, so never depend on growing a lease.
        let mut store = Store {
            cache: Some(CodeCache::new(2 * CHUNK).unwrap()),
            ..Store::default()
        };
        store.select(DATA..SP);
        let mut state = Amd64State::new(G);
        state.regs[4] = SP;
        Self {
            memory,
            state,
            store,
        }
    }

    fn run(&mut self, rip: u64, fuel: u64) {
        self.state.rip = rip;
        self.resume(fuel);
    }

    fn resume(&mut self, fuel: u64) {
        let run = self.store.run(
            &mut self.memory,
            &mut self.state,
            Some(fuel),
            &Tier0::default(),
        );
        assert!(matches!(run, Run::Complete));
    }

    fn root(&self, rip: u64) -> usize {
        self.store.entries[&rip].root
    }

    fn placed(&self, rip: u64) -> bool {
        self.store.entries.contains_key(&rip)
    }

    fn word(&self, patch: Patch) -> u32 {
        self.store.cache.as_ref().unwrap().word(patch.at)
    }

    fn linked(&self, rip: u64) -> Vec<Patch> {
        self.store.edges.linked.of(rip)
    }

    fn pending(&self, rip: u64) -> Vec<Patch> {
        self.store.edges.pending.of(rip)
    }
}

/// `jmp` or `call` with a 32-bit displacement.
fn near(opcode: u8, from: u64, to: u64) -> Vec<u8> {
    let mut code = vec![opcode];
    code.extend((to.wrapping_sub(from + 5) as i32).to_le_bytes());
    code
}

/// add eax, 1, as often as a cold unit holds
fn full_unit() -> Vec<u8> {
    [0x83, 0xc0, 1].repeat(TRACE)
}

// spec: A64-AMD64-1, A64-CTL-9
#[test]
fn a_shorter_replacement_does_not_depend_on_the_old_last_page() {
    let head = CALLEE - 2;
    let mut g = Guest::new(&[(head, &[0x90, 0x90, 0x90, 0xcc]), (OTHER, &[0x90])]);
    g.run(head, 3);
    g.memory.write(head + 1, &[0xcc]).unwrap();
    g.run(head, 1);
    let root = g.root(head);
    g.memory.write(CALLEE, &[0xcc]).unwrap();
    g.run(OTHER, 1);
    assert_eq!(g.root(head), root);
}

// spec: A64-AMD64-1, A64-CTL-9
#[test]
fn a_rewritten_target_gives_its_callers_their_cold_branches_back() {
    let call = near(0xe8, G, CALLEE);
    let jump = near(0xe9, OTHER, CALLEE);
    let mut g = Guest::new(&[
        (G, &call),
        (G + 5, &[0x90, 0xcc]), // nop; int3
        (OTHER, &jump),
        (CALLEE, &[0xb8, 1, 0, 0, 0, 0xc2, 0, 0]), // mov eax,1; ret 0 (out of line)
    ]);
    g.run(G, 1);
    g.run(OTHER, 1);
    let sources = [G, OTHER].map(|rip| g.root(rip));
    let cold = [0, 1].map(|n| g.pending(CALLEE)[n]);
    let words = cold.map(|patch| g.word(patch));
    for value in [1u8, 2, 3] {
        // Change the callee while the caller's return is predicted.
        g.run(G, 1);
        g.memory.write(CALLEE + 1, &[value]).unwrap();
        g.run(G + 5, 1);
        if value != 1 {
            assert!(!g.placed(CALLEE));
            assert!(g.linked(CALLEE).is_empty());
            assert_eq!(g.store.ibt.lookup(CALLEE), 0);
            assert_ne!(g.store.ibt.lookup(OTHER), 0);
            assert_eq!(g.store.depth(), 0);
            for (patch, word) in cold.iter().zip(words) {
                assert_eq!(g.word(*patch), word);
            }
        }
        g.run(CALLEE, 2);
        assert_eq!(g.state.rip, G + 5);
        assert_eq!(g.pending(CALLEE).len(), 0);
        assert_eq!(g.linked(CALLEE).len(), 2);
        // Both sources now reach the new body in one slice.
        for (rip, fuel) in [(G, 3), (OTHER, 3)] {
            g.state.regs[0] = 0;
            g.state.regs[4] = SP - if rip == G { 0 } else { 8 };
            g.run(rip, fuel);
            assert_eq!((g.state.rip, g.state.regs[0]), (G + 5, value.into()));
        }
        assert_eq!([G, OTHER].map(|rip| g.root(rip)), sources);
    }
}

// spec: A64-AMD64-1, A64-CTL-9
#[test]
fn an_inlined_leaf_takes_only_the_unit_that_repeats_it() {
    // call rsi; dec rcx; jnz head; int3
    let code = [0xff, 0xd6, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc];
    let jump = near(0xe9, OTHER, G);
    let mut g = Guest::new(&[
        (G, &code),
        (OTHER, &jump),
        (LEAF, &[0x83, 0xc2, 1, 0xc3]), // add edx,1; ret
        (CALLEE, &[0x90, 0xcc]),
    ]);
    g.run(LEAF, 1);
    g.state.rip = G;
    g.state.regs[6] = LEAF;
    g.state.regs[1] = 12;
    for fuel in [1, 2, 2] {
        g.resume(fuel);
    }
    g.run(G, 12);
    g.run(OTHER, 1);
    let outside = g.root(OTHER);
    assert_eq!(
        g.linked(G).iter().filter(|p| p.source.0 == OTHER).count(),
        1
    );
    // The leaf's page changes. Nothing on the caller's page does.
    g.memory.write(LEAF + 2, &[2]).unwrap();
    g.run(CALLEE, 1);
    assert!(!g.placed(LEAF) && !g.placed(G));
    assert!(g.placed(G + 2));
    assert_eq!(g.root(OTHER), outside);
    g.state.regs[1] = 4;
    g.state.regs[2] = 0;
    g.run(OTHER, 1);
    while g.state.rip != G + 7 {
        g.resume(20);
    }
    assert_eq!((g.state.regs[1], g.state.regs[2]), (0, 8));

    // An ordinary unit at the same address does not inherit the dependence.
    g.memory.write(G, &[0x90, 0xcc]).unwrap();
    g.run(G, 1);
    g.run(LEAF, 1);
    let root = g.root(G);
    g.memory.write(LEAF + 2, &[3]).unwrap();
    g.run(CALLEE, 1);
    assert!(!g.placed(LEAF));
    assert_eq!(g.root(G), root);
}

/// A full head on one page whose backward jump comes from another.
fn held() -> Guest {
    let jump = near(0xe9, CALLEE, G);
    let mut g = Guest::new(&[(G, &full_unit()), (CALLEE, &jump), (OTHER, &[0x90, 0xcc])]);
    g.run(G, TRACE as u64);
    g.run(CALLEE, 1);
    assert_eq!(g.store.entries[&G].back_slice().len(), 1);
    g
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-CTL-9
#[test]
fn a_held_backedge_outlives_its_head_but_not_its_source() {
    let mut g = held();
    let latch = g.root(CALLEE);
    let mut patch = g.store.entries[&G].back_slice()[0];
    let cold = g.word(patch);
    // As after the head's form took the backedge over.
    let body = g.store.entries[&G].body;
    link(
        g.store.cache.as_mut().unwrap(),
        &mut g.store.chunks,
        &mut patch,
        body,
    );
    assert_ne!(g.word(patch), cold);
    g.memory.write(G + 2, &[2]).unwrap();
    g.run(OTHER, 1);
    assert!(!g.placed(G));
    assert_eq!(g.root(CALLEE), latch);
    assert_eq!(g.word(patch), cold);
    // The next head holds the same branch and can find its loop.
    g.run(G, TRACE as u64);
    let head = &g.store.entries[&G];
    assert!(head.back_slice().iter().any(|held| held.at == patch.at));
    assert!(matches!(head.promotion, Promotion::Discover));
    // Sweeping retains only the current head's dependency on the latch.
    g.store.edges.forget_dead(&g.store.entries);
    assert_eq!(g.store.edges.dependents.of(CALLEE).len(), 1);
    // A new latch must not leave its old branch in the head.
    g.memory.write(CALLEE, &[0x90, 0xcc]).unwrap();
    g.run(OTHER, 1);
    assert!(!g.placed(G) && !g.placed(CALLEE));
    g.run(G, TRACE as u64);
    assert!(!g.store.entries[&G].has_back());
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-CTL-9
#[test]
fn a_rejected_backedge_is_an_ordinary_branch() {
    let mut g = held();
    for _ in 0..2 * u64::from(tier2::HOT) {
        g.run(CALLEE, 1);
        g.run(G, TRACE as u64);
    }
    // The bytes between the two pages are no loop.
    assert!(!g.store.entries[&G].has_back());
    assert!(g.linked(G).iter().any(|patch| patch.source.0 == CALLEE));
    let head = g.root(G);
    g.memory.write(CALLEE, &[0x90, 0xcc]).unwrap();
    g.run(OTHER, 1);
    assert!(!g.placed(CALLEE));
    assert_eq!(g.root(G), head);
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-CTL-9
#[test]
fn a_joined_region_survives_a_change_behind_its_exit() {
    // test edx,edx; jz tail; nop; tail: stc; adds; dec ecx; jne head. The
    // last byte ends the page.
    let mut code = vec![0x85, 0xd2, 0x74, 1, 0x90, 0xf9];
    code.extend([0x83, 0xc0, 1].repeat(4));
    code.extend([0xff, 0xc9, 0x75]);
    code.push((-(code.len() as i32 + 1)) as u8);
    let head = CALLEE - code.len() as u64;
    let mut g = Guest::new(&[(head, &code), (CALLEE, &[0xbb, 1, 0, 0, 0, 0xcc])]);
    g.state.regs[1] = 1000;
    g.state.rip = head;
    let count = 10;
    for _ in 0..2 * tier2::HOT {
        g.resume(count);
    }
    g.store.finish_compilation();
    assert!(g.store.optimized(head));
    if !g.store.joined(head) {
        // A private form keeps the region apart until it retires.
        let entry = g.store.entries.get_mut(&head).unwrap();
        entry.region.as_mut().unwrap().ssa = None;
        g.store.join(head);
    }
    g.state.regs[1] = 1;
    g.run(head, 100);
    g.run(CALLEE, 1);
    let region = g.store.entries[&head].region.as_ref().unwrap().root;
    for value in [2u8, 3] {
        g.memory.write(CALLEE + 1, &[value]).unwrap();
        g.state.regs[1] = 1;
        g.run(head, count);
        assert_eq!(g.state.rip, CALLEE);
        assert!(!g.placed(CALLEE) && g.store.joined(head));
        g.resume(1);
        g.state.regs[1] = 3;
        g.state.regs[3] = 0;
        g.run(head, 100);
        assert_eq!((g.state.rip, g.state.regs[3]), (CALLEE + 5, value.into()));
        let same = g.store.entries[&head].region.as_ref().unwrap().root;
        assert_eq!(same, region);
    }
}

// spec: A64-AMD64-1, A64-CTL-1, A64-CTL-9
#[test]
fn a_recycled_source_leaves_no_branch_for_its_target_to_restore() {
    let jump = near(0xe9, G, CALLEE);
    let mut g = Guest::new(&[
        (G, &jump),
        (CALLEE, &[0x90, 0xcc]),
        (OTHER, &[0x90, 0xcc]),
        (LEAF, &[0x90, 0xcc]),
    ]);
    g.run(G, 1);
    let old = g.pending(CALLEE)[0].at;
    g.store.cache_mut().unwrap().select(CHUNK, 2 * CHUNK);
    g.run(CALLEE, 1);
    assert_eq!(g.linked(CALLEE).len(), 1);
    let target = g.root(CALLEE);
    // Placing the next unit recycles the chunk of the source.
    g.store
        .cache_mut()
        .unwrap()
        .select(2 * CHUNK - 4, 2 * CHUNK);
    g.run(OTHER, 1);
    assert!(!g.placed(G));
    assert_eq!(g.root(CALLEE), target);
    assert!(g.linked(CALLEE).is_empty());
    let base = g.store.cache.as_ref().unwrap().base();
    assert!(old < base + CHUNK);
    let used = g.store.cache.as_ref().unwrap().used();
    let code = |g: &Guest| -> Vec<u32> {
        let cache = g.store.cache.as_ref().unwrap();
        (0..used)
            .step_by(4)
            .map(|at| cache.word(base + at))
            .collect()
    };
    let before = code(&g);
    g.memory.write(CALLEE, &[0x91]).unwrap();
    g.run(OTHER, 1);
    assert!(!g.placed(CALLEE));
    assert_eq!(code(&g), before);
}

// spec: A64-AMD64-1, A64-CTL-9
#[test]
fn sources_that_come_and_go_do_not_grow_the_table() {
    let jump = near(0xe9, G, CALLEE);
    let mut g = Guest::new(&[(G, &jump), (CALLEE, &[0x90, 0xcc])]);
    g.run(CALLEE, 1);
    let target = g.root(CALLEE);
    for n in 0..1500u32 {
        // The bytes behind the jump change, so only the source does.
        g.memory.write(G + 8, &n.to_le_bytes()).unwrap();
        g.run(G, 1);
    }
    assert_eq!(g.root(CALLEE), target);
    assert!(g.linked(CALLEE).len() <= 1025);
}

// spec: A64-CTL-1, A64-CTL-4
#[test]
fn cross_domain_bl_preserves_the_return_pc() {
    let mut cache = CodeCache::new(DOMAIN + (64 << 10)).unwrap();
    let saved = Reg::new(15);
    let root = cache
        .append(&[a::mov(X, saved, Reg::LR), a::NOP, a::ret(saved)])
        .unwrap();
    let veneer_slab = cache.append(&[a::NOP; 3]).unwrap();
    let mut chunks = vec![Chunk {
        veneers: Some((veneer_slab, veneer_slab + 12)),
        ..Chunk::default()
    }];
    // Place target beyond ±128 MiB reach from `root + 4` so a lazy veneer is allocated.
    cache.select(DOMAIN + 8, cache.len());
    let target = cache
        .append(&[a::movz(X, Reg::new(0), 42, 0), a::ret(Reg::LR)])
        .unwrap();
    let mut patch = Patch {
        at: root + 4,
        cold: root + 8,
        veneer: 0,
        call: true,
        fast_flags: false,
        source: (0, 0),
        latch: None,
    };
    link(&mut cache, &mut chunks, &mut patch, target);
    cache.sync();
    assert_eq!(patch.veneer, veneer_slab);
    assert_eq!(
        cache.word(root + 4),
        a::bl((veneer_slab - (root + 4)) as i32)
    );
    assert_eq!(cache.word(veneer_slab + 8), a::br(Reg::new(6)));
    // SAFETY: both sequences are synchronized AAPCS64 leaves in this lease.
    let run = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn() -> u64>(root) };
    assert_eq!(unsafe { run() }, 42);
}

// spec: A64-AMD64-1, A64-CTL-1
#[test]
fn a_rewritten_latch_leaves_no_backedge_in_the_new_head() {
    use adv_cpu_core::amd64::Prot;

    let mut memory = SparseMemory::new(4);
    memory.map_zeroed(0x1000, 0x3000, Prot::RWX.into()).unwrap();
    memory.write(0x1000, &[0x90; TRACE]).unwrap();
    memory.write(0x1000 + TRACE as u64, &[0xcc]).unwrap();
    memory
        .write(0x2000, &[0xe9, 0xfb, 0xef, 0xff, 0xff])
        .unwrap(); // jmp 0x1000
    memory.write(0x3000, &[0x90, 0xcc]).unwrap();
    fault_recovery::install_amd64(fault::redirect).unwrap();
    let mut store = Store {
        cache: Some(CodeCache::new(2 * CHUNK).unwrap()),
        ..Store::default()
    };
    let mut state = Amd64State::new(0x2000);
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert!(store.edges.pending.of(0x1000)[0].latch.is_some());
    memory.write(0x2000, &[0x90, 0xcc]).unwrap();
    store.cache_mut().unwrap().select(CHUNK, 2 * CHUNK);
    state.rip = 0x2000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    let replacement = store.entries[&0x2000].root;
    state.rip = 0x1000;
    assert!(matches!(
        store.run(
            &mut memory,
            &mut state,
            Some(TRACE as u64),
            &Tier0::default()
        ),
        Run::Complete
    ));
    assert!(!store.entries[&0x1000].has_back());
    store.cache_mut().unwrap().select(2 * CHUNK - 4, 2 * CHUNK);
    state.rip = 0x3000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!(store.entries[&0x2000].root, replacement);
    for _ in 0..tier2::HOT {
        state.rip = 0x1000;
        assert!(matches!(
            store.run(
                &mut memory,
                &mut state,
                Some(TRACE as u64),
                &Tier0::default()
            ),
            Run::Complete
        ));
    }
    state.rip = 0x3000;
    assert!(matches!(
        store.run(&mut memory, &mut state, Some(1), &Tier0::default()),
        Run::Complete
    ));
    assert_eq!(state.rip, 0x3001);
}
