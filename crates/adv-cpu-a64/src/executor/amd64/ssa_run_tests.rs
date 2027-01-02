//! Optimizer forms in the real executor: a loop becomes hot, the worker
//! compiles it, and the owner picks its body for every slice.
use super::ssa_front_tests::{arithmetic, decoded, settled, typical};
use super::ssa_tests::Random;
use super::{Amd64Executor, ssa, tier2::HOT};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Exit64, Fault64, FaultKind64, GuestVa, Prot, SparseMemory},
};
use std::collections::BTreeMap;

pub(super) const G: u64 = 0x1_4000_0000;
pub(super) const DATA: u64 = G + 0x10000;
pub(super) const SIZE: u64 = 0x10000;
pub(super) const SP: u64 = DATA + 0x8000;

pub(super) fn executor(code: &[u8]) -> Amd64Executor {
    executor_in(GuestVa(G), 1 << 20, code)
}

/// The same with an aperture of `width` bytes from `base`.
pub(super) fn executor_in(base: GuestVa, width: usize, code: &[u8]) -> Amd64Executor {
    let mut memory = SparseMemory::with_aperture(128, base, width).unwrap();
    memory.map_zeroed(G, 0x4000, Prot::RWX.into()).unwrap();
    memory.map_zeroed(DATA, SIZE, Prot::RW.into()).unwrap();
    memory.write(G, code).unwrap();
    let mut e = Amd64Executor::new(memory);
    e.state.rip = G;
    e.state.regs[4] = SP;
    e
}

/// A loop at `G` whose region the worker has installed, and the reference.
pub(super) struct Pair {
    pub native: Amd64Executor,
    pub oracle: Amd64Executor,
    code: std::ops::Range<u64>,
    /// What the interpreter did while the loop became hot.
    warm: u64,
}

impl Pair {
    /// Warms the loop from the registers that `prepare` sets.
    pub fn new(code: &[u8], prepare: impl Fn(&mut Amd64Executor)) -> Self {
        Self::of(executor, code, prepare)
    }

    pub fn of(
        make: impl Fn(&[u8]) -> Amd64Executor,
        code: &[u8],
        prepare: impl Fn(&mut Amd64Executor),
    ) -> Self {
        let mut native = make(code);
        prepare(&mut native);
        let start = native.state.clone();
        for _ in 0..HOT {
            native.state = start.clone();
            native.dispatch(64);
        }
        native.code.native.finish_compilation();
        assert!(native.code.native.optimized(G), "{code:02x?}");
        native.code.native.faults = 0;
        let mut oracle = make(code);
        prepare(&mut oracle);
        native.memory.write(DATA, &[0; SIZE as usize]).unwrap();
        prepare(&mut native);
        native.state = start;
        let warm = native.interpreter_fallbacks();
        let mut pair = Self {
            native,
            oracle,
            code: G..G + code.len() as u64,
            warm,
        };
        pair.compare("warm");
        pair
    }

    /// Until both leave the loop or fault.
    pub fn finish(&mut self, fuel: Option<u64>, what: &str) -> Option<Exit64> {
        let mut exit = None;
        while exit.is_none() && self.code.contains(&self.native.state.rip) {
            exit = self.native.dispatch(fuel);
        }
        let mut expected = None;
        while expected.is_none() && self.code.contains(&self.oracle.state.rip) {
            expected = self.reference();
        }
        assert_eq!(exit, expected, "{what}");
        self.compare(what);
        exit
    }

    pub fn fallbacks(&self) -> u64 {
        self.native.interpreter_fallbacks() - self.warm
    }

    fn reference(&mut self) -> Option<Exit64> {
        let e = &mut self.oracle;
        e.tier0.step(&mut e.state, &mut e.memory)
    }

    /// The reference retires `count` instructions.
    pub fn retire(&mut self, count: u64, what: &str) {
        for _ in 0..count {
            assert_eq!(self.reference(), None, "{what}");
        }
        self.compare(what);
    }

    pub fn compare(&mut self, what: &str) {
        let state = settled(&self.native.state, &self.oracle.state);
        assert_eq!(state, self.oracle.state, "{what}");
        for page in (DATA..DATA + SIZE).step_by(4096) {
            let read = |e: &Amd64Executor| {
                let mut bytes = [0; 4096];
                e.memory.read(page, &mut bytes).map(|()| bytes).ok()
            };
            assert!(read(&self.native) == read(&self.oracle), "{what}: {page:x}");
        }
    }
}

/// Sums words into a slot and copies them: add eax,[rsi+rcx*4-4];
/// add [rsp+8],eax; mov [rdi+rcx*4-4],eax; dec ecx; jne.
const SUM: &[u8] = &[
    0x03, 0x44, 0x8e, 0xfc, 0x01, 0x44, 0x24, 0x08, 0x89, 0x44, 0x8f, 0xfc, 0xff, 0xc9, 0x75, 0xf0,
];
const COUNT: u64 = 5;

fn sum(trips: u64) -> impl Fn(&mut Amd64Executor) {
    move |e| {
        let words: Vec<u8> = (0..0x4000u32).map(|n| (n * 37 + n / 5) as u8).collect();
        e.memory.write(DATA, &words).unwrap();
        e.state.regs[1] = trips;
        e.state.regs[6] = DATA;
        e.state.regs[7] = DATA + 0xa000;
    }
}

// spec: A64-OPT-3, A64-AMD64-4, A64-AMD64-1
#[test]
fn hot_loops_run_in_the_form_as_in_the_reference() {
    let mut r = Random(0x5eed_0009);
    let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
    let mut run = 0;
    while run < 250 {
        let mut code = Vec::new();
        for _ in 0..1 + r.below(8) {
            code.extend(typical(&mut r));
            if r.below(8) == 0 {
                // cmp eax, edx; jb over the next part or out of the loop
                code.extend([0x39, 0xd0, 0x72, [0, 0x70][r.below(2)]]);
            }
        }
        match r.below(4) {
            0 => code.extend([0xff, 0xc9, 0x75, 0]),
            1 => code.extend([0x48, 0xff, 0xc9, 0x75, 0]),
            2 => code.extend([0xff, 0xc1, 0x39, 0xd9, 0x7c, 0]),
            _ => code.extend([0x48, 0x83, 0xc1, 1, 0x48, 0x39, 0xd9, 0x72, 0]),
        }
        let end = code.len() - 1;
        code[end] = (code.len() as u8).wrapping_neg();
        let seed = r.next();
        let prepare = |e: &mut Amd64Executor| {
            let mut r = Random(seed);
            let bytes: Vec<u8> = (0..SIZE).map(|_| r.next() as u8).collect();
            e.memory.write(DATA, &bytes).unwrap();
            e.state.regs = std::array::from_fn(|_| r.value());
            e.state.regs[1] = 1 + r.below(1500) as u64;
            e.state.regs[3] = 1500 + r.below(500) as u64;
            e.state.regs[4] = SP + 8 * r.below(64) as u64;
            e.state.regs[5] = e.state.regs[4] + 64;
            for reg in [6, 7, 8] {
                e.state.regs[reg] = DATA + 0x2000 + 4 * r.below(0x2800) as u64;
            }
            if r.below(8) == 0 {
                e.state.regs[7] = e.state.regs[4].wrapping_add(8 * r.below(4) as u64);
            }
        };
        // The body may write the counter, and some of these never end.
        let mut probe = executor(&code);
        prepare(&mut probe);
        let (mut steps, mut fault) = (0, None);
        while probe.state.rip.wrapping_sub(G) < code.len() as u64
            && fault.is_none()
            && steps < 60_000
        {
            fault = probe.tier0.step(&mut probe.state, &mut probe.memory);
            steps += 1;
        }
        if steps == 60_000 || steps < 100 {
            continue;
        }
        run += 1;
        let mut pair = Pair::new(&code, prepare);
        let what = format!("{code:02x?}");
        let fuel = [None, Some(2048 + r.below(9000) as u64)][r.below(2)];
        let exit = pair.finish(fuel, &what);
        let e = &pair.native;
        let ran = e.optimized_loop_runs() != 0;
        // Only an instruction that faults is the interpreter's.
        assert!(pair.fallbacks() <= u64::from(exit.is_some()), "{what}");
        for (name, hit) in [
            ("form", ran),
            ("form and fault", ran && exit.is_some()),
            ("ordinary", !ran),
            ("again", e.optimized_loop_runs() > 1),
        ] {
            *seen.entry(name).or_default() += u32::from(hit);
        }
    }
    for (name, least) in [
        ("form", 60),
        ("form and fault", 1),
        ("ordinary", 20),
        ("again", 10),
    ] {
        assert!(seen[name] >= least, "{name}: {seen:?}");
    }
}

// spec: A64-OPT-3, A64-OPT-6, A64-AMD64-3
#[test]
fn a_slot_at_the_last_stack_displacement_keeps_its_stores() {
    // add eax,[rsi]; mov [rsp+0x7ffffffc],eax; dec ecx; jne. The form loads
    // the word once, which makes it worth running.
    let code = [
        0x03, 0x06, 0x89, 0x84, 0x24, 0xfc, 0xff, 0xff, 0x7f, 0xff, 0xc9, 0x75, 0xf3,
    ];
    const SLOT: u64 = DATA + 0x4000;
    const WORD: u32 = 0x0102_0304;
    let mut pair = Pair::new(&code, |e| {
        e.memory.write(DATA, &WORD.to_le_bytes()).unwrap();
        e.state.regs[0] = 0;
        e.state.regs[1] = 5000;
        e.state.regs[4] = SLOT - 0x7fff_fffc;
        e.state.regs[6] = DATA;
    });
    pair.finish(None, "slot");
    assert!(pair.native.optimized_loop_runs() > 0);
    let mut slot = [0; 4];
    pair.native.memory.read(SLOT, &mut slot).unwrap();
    assert_eq!(u32::from_le_bytes(slot), WORD.wrapping_mul(5000));
    assert_eq!(pair.fallbacks(), 0);
}

// spec: A64-CTL-7, A64-AMD64-4
#[test]
fn a_slice_of_the_form_ends_at_its_last_whole_iteration() {
    let mut pair = Pair::new(SUM, sum(2500));
    let mut trips = 0;
    for extra in 0..COUNT {
        let fuel = 2050 + extra;
        assert_eq!(pair.native.dispatch(fuel), None);
        trips += 2050 / COUNT;
        assert_eq!(pair.native.state.rip, G);
        pair.retire(2050, &format!("{fuel}"));
        assert_eq!(pair.native.optimized_iterations(), trips);
    }
    // Less than the form is worth goes to the ordinary body.
    assert_eq!(pair.native.dispatch(2045), None);
    pair.retire(2045, "ordinary");
    assert_eq!(pair.native.optimized_loop_runs(), COUNT);
    let hits = 2500 - pair.native.state.regs[1] as u32 + u32::from(HOT);
    assert_eq!(pair.native.observed_entries()[0], (GuestVa(G), hits));
    pair.finish(None, "end");
    assert_eq!(pair.fallbacks(), 0);
}

// spec: A64-MEM-14, A64-AMD64-1, A64-AMD64-2
#[test]
fn a_refused_loop_keeps_its_ordinary_body() {
    let page = |e: &mut Amd64Executor, prot: Prot| {
        e.memory
            .protect(DATA + 0xa000, 0x1000, prot.into())
            .unwrap();
    };
    // The output is the promoted slot.
    let mut pair = Pair::new(SUM, |e| {
        sum(1000)(e);
        e.state.regs[7] = SP + 8 - 4 * 900;
    });
    pair.finish(None, "alias");
    assert_eq!(pair.native.optimized_loop_runs(), 0);
    assert_eq!(pair.fallbacks(), 0);

    // A store that the page refuses faults at its own instruction.
    let mut pair = Pair::new(SUM, sum(1000));
    page(&mut pair.native, Prot::READ);
    page(&mut pair.oracle, Prot::READ);
    let exit = pair.finish(None, "read-only");
    let fault = Fault64 {
        rip: GuestVa(G + 8),
        kind: FaultKind64::Write(GuestVa(DATA + 0xa000 + 999 * 4)),
    };
    assert_eq!(exit, Some(Exit64::Fault(fault)));
    assert_eq!(pair.native.optimized_loop_runs(), 0);

    // Watched code in the output page needs the checks of the ordinary body.
    let mut pair = Pair::new(SUM, sum(1000));
    for e in [&mut pair.native, &mut pair.oracle] {
        page(e, Prot::RWX);
        e.memory.write(DATA + 0xaff0, &[0x90, 0xeb, 0xfd]).unwrap();
    }
    let start = pair.native.state.clone();
    pair.native.state.rip = DATA + 0xaff0;
    assert_eq!(pair.native.dispatch(4), None);
    pair.native.state = start;
    assert_ne!(pair.native.memory.code_lines(DATA + 0xaff0), Some(0));
    pair.finish(None, "watched");
    assert_eq!(pair.native.optimized_loop_runs(), 0);
    assert_eq!(pair.fallbacks(), 0);
}

/// Scales floats in place and drops a quotient, whose exceptions stay:
/// movaps xmm0,[rsi]; mulps xmm0,xmm1; movaps [rsi],xmm0; divps xmm0,xmm2;
/// add rsi,16; dec ecx; jne.
const SCALE: &[u8] = &[
    0x0f, 0x28, 0x06, 0x0f, 0x59, 0xc1, 0x0f, 0x29, 0x06, 0x0f, 0x5e, 0xc2, 0x48, 0x83, 0xc6, 0x10,
    0xff, 0xc9, 0x75, 0xec,
];

fn scale(mxcsr: u32, offset: u64) -> impl Fn(&mut Amd64Executor) {
    move |e| {
        let words = (0..0x1000u32).flat_map(|n| (n as f32 + 0.5).to_le_bytes());
        let words: Vec<u8> = words.collect();
        e.memory.write(DATA, &words).unwrap();
        e.state.regs[1] = 1000;
        e.state.regs[6] = DATA + offset;
        for (r, x) in [(1, 2.0f32), (2, 0.0)] {
            e.state.xmm[r] = std::array::from_fn(|n| x.to_le_bytes()[n % 4]);
        }
        e.state.mxcsr = mxcsr;
    }
}

/// The host's FPCR and FPSR.
pub(super) fn control() -> [u64; 2] {
    let (fpcr, fpsr);
    // SAFETY: this reads two registers.
    unsafe {
        std::arch::asm!("mrs {}, fpcr", "mrs {}, fpsr", out(reg) fpcr, out(reg) fpsr);
    }
    [fpcr, fpsr]
}

// spec: A64-OPT-4, A64-AMD64-2
#[test]
fn arithmetic_keeps_its_exceptions_and_the_host_its_control() {
    // Without a form, a quotient that is not finite leaves native code.
    if !arithmetic() {
        return;
    }
    let mut pair = Pair::new(SCALE, scale(0x7f80, 0));
    let host = control();
    pair.finish(None, "masked");
    assert_eq!(host, control());
    // Only the dropped quotient divides by zero.
    assert_eq!(pair.native.state.mxcsr, 0x7f84);
    assert!(pair.native.optimized_loop_runs() > 0);
    assert_eq!(pair.fallbacks(), 0);

    // An exception that is not masked belongs to its own instruction, and so
    // does an address off its alignment.
    for (mxcsr, offset) in [(0x1d80, 0), (0x1f80, 4)] {
        let mut pair = Pair::new(SCALE, scale(0x1f80, 0));
        for e in [&mut pair.native, &mut pair.oracle] {
            scale(mxcsr, offset)(e);
        }
        assert!(pair.finish(None, "fault").is_some());
        assert_eq!(pair.native.optimized_loop_runs(), 0);
    }
}

// spec: A64-OPT-3
#[test]
fn a_forwarded_lane_has_zeros_above_it() {
    // A store of the low lane of xmm0 and a load of it to xmm1, as movss,
    // movsd and movq.
    let pairs: [([&[u8]; 2], usize); 3] = [
        ([&[0xf3, 0x0f, 0x11], &[0xf3, 0x0f, 0x10]], 4),
        ([&[0xf2, 0x0f, 0x11], &[0xf2, 0x0f, 0x10]], 8),
        ([&[0x66, 0x0f, 0xd6], &[0xf3, 0x0f, 0x7e]], 8),
    ];
    // [rsp + 8], which a register holds, and [rsi], which stays in memory
    let operands: [[&[u8]; 2]; 2] = [
        [&[0x44, 0x24, 0x08], &[0x4c, 0x24, 0x08]],
        [&[0x06], &[0x0e]],
    ];
    for ([store, load], width) in pairs {
        for [from, to] in operands {
            let mut code = [store, from, load, to, &[0xff, 0xc9, 0x75, 0]].concat();
            let end = code.len() - 1;
            code[end] = (code.len() as u8).wrapping_neg();
            let mut pair = Pair::new(&code, |e| {
                e.state.regs[1] = 1000;
                e.state.regs[6] = DATA;
                e.state.xmm[0] = std::array::from_fn(|n| n as u8 + 1);
                e.state.xmm[1] = [0xff; 16];
            });
            pair.finish(None, &format!("{code:02x?}"));
            assert!(pair.native.optimized_loop_runs() > 0);
            let lane = pair.native.state.xmm[1];
            assert_eq!(lane[..width], pair.native.state.xmm[0][..width]);
            assert!(lane[width..].iter().all(|&b| b == 0), "{lane:02x?}");
        }
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn repeated_refusals_link_the_ordinary_body() {
    let mut pair = Pair::new(SUM, |e| {
        sum(4000)(e);
        // The slot aliases the input: every slice is refused.
        e.state.regs[6] = SP + 8 - 4 * 2000;
        e.state.regs[7] = DATA + 0x1000;
    });
    assert!(!pair.native.code.native.joined(G));
    let start = pair.native.state.clone();
    let mut arrivals = 0;
    while !pair.native.code.native.joined(G) {
        pair.native.state = start.clone();
        assert_eq!(pair.native.dispatch(None), None);
        arrivals += 1;
        assert!(arrivals < 1000);
    }
    assert!(arrivals > 100, "{arrivals}");
    assert_eq!(pair.native.optimized_loop_runs(), 0);
    pair.native.state = start;
    assert_eq!(pair.native.dispatch(None), None);
    assert_eq!(pair.fallbacks(), 0);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn linked_code_never_names_the_form() {
    let mut pair = Pair::new(SUM, sum(3000));
    let private = pair.native.code.native.private(G).expect("a form");
    for fuel in [Some(7), Some(2100), Some(4000), None] {
        assert_eq!(pair.native.dispatch(fuel), None);
        for body in pair.native.code.native.bodies() {
            assert!(!private.contains(&body));
        }
    }
    assert!(pair.native.optimized_loop_runs() > 0);
    assert!(!pair.native.code.native.joined(G));
}

// spec: A64-AMD64-4, A64-MEM-10
#[test]
fn a_rewritten_loop_drops_its_form() {
    let mut pair = Pair::new(SUM, sum(2500));
    assert_eq!(pair.native.dispatch(5000), None);
    pair.retire(5000, "before");
    assert_eq!(pair.native.optimized_loop_runs(), 1);
    for e in [&mut pair.native, &mut pair.oracle] {
        // sub eax,[rsi+rcx*4-4]
        e.memory.write(G, &[0x2b]).unwrap();
    }
    assert_eq!(pair.native.dispatch(5000), None);
    assert!(!pair.native.code.native.optimized(G));
    assert_eq!(pair.native.optimized_loop_runs(), 1);
    pair.finish(None, "after");
    assert_eq!(pair.fallbacks(), 0);
}

pub(super) fn compiled(code: &[u8], features: HostFeatures) -> Option<ssa::Compiled> {
    let e = executor(code);
    let window = e.memory.aperture().map(Into::into);
    ssa::Compiled::new(&decoded(code), 64, features, window)
}

/// The words from the target of the only backward branch to that branch.
pub(super) fn iteration(words: &[u32]) -> &[u32] {
    let back: Vec<_> = (words.iter().enumerate())
        .filter_map(|(at, &w)| {
            let field = |low: u32, bits: u32| ((w << (32 - low - bits)) as i32) >> (32 - bits);
            let distance = match w {
                _ if w >> 26 == 0b000101 => field(0, 26),
                _ if w >> 24 == 0b0101_0100 => field(5, 19),
                _ if w >> 25 & 0x3f == 0b011010 => field(5, 19),
                _ if w >> 25 & 0x3f == 0b011011 => field(5, 14),
                _ => 0,
            };
            (distance < 0).then(|| (at as i32 + distance) as usize..at + 1)
        })
        .collect();
    let [range] = &back[..] else {
        panic!("{back:?}");
    };
    &words[range.clone()]
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn an_iteration_of_the_form_is_only_its_work() {
    let form = compiled(SUM, HostFeatures::get()).unwrap();
    let words = iteration(&form.words);
    let mut accesses = Vec::new();
    for &w in words {
        // Loads and stores, the pairs among them.
        if w >> 25 & 0b0101 == 0b0100 {
            // [x27, xM], neither extended nor scaled
            assert_eq!(w & 0x3b20_fc00, 0x3820_6800, "{w:08x}");
            assert_eq!(w >> 5 & 31, 27, "{w:08x}");
            accesses.push(w >> 22 & 3 == 0);
        }
        // No state or runtime pointer, and no trip through NZCV registers.
        assert_ne!(w & 0xffdf_0000, 0xd51b_0000, "{w:08x}");
    }
    // The slot lives in a register: one load and one store are left.
    assert_eq!(accesses, [false, true]);
    // The rest are nine operations, three branches and two copies.
    assert!(words.len() <= 16, "{}: {words:08x?}", words.len());
}

/// Sum three dword lookups by bytes of a four-byte input, store the sum,
/// then optionally use it as an index into a second table.
fn lookups(tail: &[u8]) -> Vec<u8> {
    let mut code = vec![
        0x0f, 0xb6, 0x44, 0x8e, 0xfc, // movzx eax,byte [rsi+rcx*4-4]
        0x8b, 0x04, 0x83, // mov eax,[rbx+rax*4]
        0x0f, 0xb6, 0x54, 0x8e, 0xfd, // movzx edx,byte [rsi+rcx*4-3]
        0x03, 0x04, 0x93, // add eax,[rbx+rdx*4]
        0x0f, 0xb6, 0x54, 0x8e, 0xfe, // movzx edx,byte [rsi+rcx*4-2]
        0x03, 0x04, 0x93, // add eax,[rbx+rdx*4]
        0x89, 0x44, 0x8f, 0xfc, // mov [rdi+rcx*4-4],eax
    ];
    code.extend(tail);
    code.extend([0x48, 0xff, 0xc9, 0x75]); // dec rcx; jne
    code.push((code.len() as u8 + 1).wrapping_neg());
    code
}

const TABLE: u64 = DATA + 0x4e00;
const INDIRECT: &[u8] = &[0x41, 0x8b, 0x14, 0x80]; // mov edx,[r8+rax*4]

fn prepare_lookups(e: &mut Amd64Executor) {
    let bytes: Vec<_> = (0..4096).map(|i| (i * 37 + i / 7) as u8).collect();
    let table: Vec<_> = (0..256u32).flat_map(u32::to_le_bytes).collect();
    e.memory.write(DATA, &bytes).unwrap();
    e.memory.write(TABLE, &table).unwrap();
    e.state.regs[1] = 1024;
    e.state.regs[3] = TABLE;
    e.state.regs[6] = DATA;
    e.state.regs[7] = DATA + 0xa000;
    e.state.regs[8] = DATA + 0xc000;
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-AMD64-3, A64-AMD64-4
#[test]
fn linked_latch_uses_only_a_live_proof_that_fits() {
    let mut code = lookups(&[]);
    let next = G + code.len() as u64;
    code.extend([0xff, 0xc3, 0x0f, 5]); // inc ebx; syscall
    let mut pair = Pair::new(&code, |e| {
        prepare_lookups(e);
        e.state.regs[1] = 1023;
        // Jump to the Tier 1 head. Its first iteration is already paid
        // when the latch reaches the cached form.
        e.memory
            .write(G + 4096, &[0xe9, 0xfb, 0xef, 0xff, 0xff])
            .unwrap();
        e.memory.watch_code(G + 4096, 5);
    });
    pair.code.end = next;
    let start = pair.native.state.clone();
    // The first two full visits have no cached exit.
    for _ in 0..2 {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
        }
        pair.finish(None, "warm");
    }
    assert!(!pair.native.code.native.linked_form(G));
    pair.native.state.rip = next;
    assert_eq!(pair.native.dispatch(None), None);
    for _ in 0..=HOT {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
        }
        pair.finish(None, "warm exit");
    }
    // Moving inputs withdraw the link. A brief repeat must not patch a
    // changing loop, but a later stable phase can earn the same latch again.
    assert!(pair.native.code.native.linked_form(G));
    for trips in [1022, 1022, 1023] {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            e.state.regs[1] = trips;
        }
        pair.finish(None, "changing inputs");
        assert!(!pair.native.code.native.linked_form(G));
    }
    for n in 1..=HOT {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
        }
        pair.finish(None, "stable again");
        assert_eq!(pair.native.code.native.linked_form(G), n == HOT);
    }
    let count = 9;
    let pages = pair.native.memory.lease_page_checks;
    // A bounded owner visit runs a prefix without shortening the proof
    // that the next linked arrival must fit in full.
    for e in [&mut pair.native, &mut pair.oracle] {
        e.state = start.clone();
    }
    let before = pair.native.charged_instructions();
    assert_eq!(pair.native.dispatch(4096), None);
    assert_eq!(pair.native.charged_instructions() - before, 455 * count);
    pair.retire(455 * count, "owner prefix");
    for (trips, budget, watch, hit) in [
        (1024, None, false, true),
        (1023, None, false, false),
        (1024, Some(4096), false, false),
        (1024, Some(2 + count * 1024), false, true),
        (1024, None, true, false),
    ] {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            e.state.rip = G + 4096;
            e.state.regs[1] = trips;
            if watch {
                e.memory.watch_code(DATA + 0xa000, 1);
            }
        }
        let before = pair.native.charged_instructions();
        let runs = pair.native.optimized_loop_runs();
        assert_eq!(pair.native.dispatch(budget), None);
        let retired = 1 + count * if hit { trips } else { 1 } + u64::from(hit);
        assert_eq!(pair.native.charged_instructions() - before, retired);
        assert_eq!(pair.native.optimized_loop_runs() - runs, u64::from(hit));
        assert_eq!(pair.native.memory.lease_page_checks, pages);
        pair.retire(retired, "linked latch");
        assert!(pair.native.code.native.linked_form(G));
    }
    // A rejected full visit withdraws the link. Explicitly bounded
    // arrivals above did not retarget the latch.
    assert_eq!(pair.native.dispatch(None), None);
    assert!(!pair.native.code.native.linked_form(G));
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn a_shorter_slice_can_leave_a_gap_in_a_combined_grant() {
    let mut pair = Pair::new(SUM, |e| {
        sum(2048)(e);
        e.state.regs[7] = SP - 0x2000;
    });
    let checked = pair.native.memory.lease_page_checks;
    for trips in [2048, 800, 2048] {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state.rip = G;
            e.state.regs[1] = trips;
        }
        pair.finish(None, "output before the slot");
        assert_eq!(pair.native.memory.lease_page_checks - checked, 6);
    }
    assert_eq!(pair.native.optimized_loop_runs(), 3);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn a_moving_input_checks_only_the_pages_it_adds() {
    let mut pair = Pair::new(SUM, sum(800));
    let start = pair.native.state.clone();
    let mut visit = |input: u64, change: Option<u64>| {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            e.state.regs[6] = DATA + input;
            if let Some(at) = change {
                e.memory.watch_code(DATA + at, 1);
            }
        }
        let checked = pair.native.memory.lease_page_checks;
        let runs = pair.native.optimized_loop_runs();
        pair.finish(None, &format!("{input:x}"));
        assert_eq!(pair.native.optimized_loop_runs(), runs + 1);
        pair.native.memory.lease_page_checks - checked
    };
    // The input, the slot for its load and its store, and the output.
    assert_eq!(visit(0, None), 4);
    assert_eq!(visit(0x3000, None), 1);
    assert_eq!(visit(4, None), 0);
    // This one ends in the second page.
    assert_eq!(visit(0x800, None), 1);
    for input in [0x3004, 0x400, 0, 0x804] {
        assert_eq!(visit(input, None), 0);
    }
    // A watch elsewhere still changes the view.
    assert_eq!(visit(0, Some(0x4000)), 4);
    assert_eq!(visit(0x3000, None), 1);
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-AMD64-3
#[test]
fn a_moving_input_still_faults_on_a_page_it_may_not_read() {
    let mut pair = Pair::new(SUM, sum(800));
    for e in [&mut pair.native, &mut pair.oracle] {
        e.memory.unmap(DATA + 0x4000, 0x4000).unwrap();
    }
    let start = pair.native.state.clone();
    // The refusal leaves the next two visits to the ordinary body. The form
    // then returns to the pages that it held before.
    for (input, runs, pages) in [(0, 1, 4), (0x3800, 0, 2), (0, 0, 0), (0, 0, 0), (0, 1, 0)] {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            e.state.regs[6] = DATA + input;
        }
        let before = pair.native.optimized_loop_runs();
        let checked = pair.native.memory.lease_page_checks;
        let exit = pair.finish(None, &format!("{input:x}"));
        assert_eq!(exit.is_some(), input != 0);
        assert_eq!(pair.native.optimized_loop_runs() - before, runs);
        assert_eq!(pair.native.memory.lease_page_checks - checked, pages);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn coalescing_page_grants_preserves_byte_alias_checks() {
    // The store and the promoted slot share a page without overlapping.
    let mut pair = Pair::new(SUM, |e| {
        sum(800)(e);
        e.state.regs[7] = SP + 16;
    });
    let start = pair.native.state.clone();
    let checked = pair.native.memory.lease_page_checks;
    pair.finish(None, "disjoint");
    assert_eq!(pair.native.optimized_loop_runs(), 1);
    // Input and slot reads, then a single combined output page.
    assert_eq!(pair.native.memory.lease_page_checks - checked, 3);
    for e in [&mut pair.native, &mut pair.oracle] {
        e.state = start.clone();
        e.state.regs[7] = SP;
    }
    pair.finish(None, "overlapping");
    assert_eq!(pair.native.optimized_loop_runs(), 1);
}

// spec: A64-AMD64-2, A64-AMD64-3, A64-OPT-6
#[test]
fn repeated_lookups_renew_their_pages_until_a_watch() {
    for tail in [&[][..], INDIRECT] {
        let mut pair = Pair::new(&lookups(tail), prepare_lookups);
        let start = pair.native.state.clone();
        pair.finish(None, "first");
        let checked = pair.native.memory.lease_page_checks;
        assert!(checked > 0);
        for trips in [1024, 800] {
            for e in [&mut pair.native, &mut pair.oracle] {
                e.state = start.clone();
                e.state.regs[1] = trips;
                e.memory.write(DATA, &[1, 2, 3]).unwrap();
            }
            pair.finish(None, "same pages");
            assert_eq!(pair.native.memory.lease_page_checks, checked);
        }
        assert_eq!(pair.native.optimized_loop_runs(), 3);
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            e.state.regs[1] = 800;
            e.memory.watch_code(DATA + 0xa000, 1);
        }
        pair.finish(None, "watched output");
        assert!(pair.native.memory.lease_page_checks > checked);
        assert!(pair.native.memory.code_generation() > 0);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3, A64-OPT-3
#[test]
fn an_entry_load_can_move_the_range_without_a_mapping_change() {
    // mov rax,[rsp+24]; mov edx,[rax+rcx*4]; dec rcx; jne head
    let code = [
        0x48, 0x8b, 0x44, 0x24, 24, 0x8b, 0x14, 0x88, 0x48, 0xff, 0xc9, 0x75, 0xf3,
    ];
    let mut pair = Pair::new(&code, |e| {
        e.state.regs[1] = 800;
        e.memory.write(SP + 24, &DATA.to_le_bytes()).unwrap();
    });
    let start = pair.native.state.clone();
    pair.finish(None, "first");
    assert_eq!(pair.native.optimized_loop_runs(), 1);
    let checked = pair.native.memory.lease_page_checks;
    for e in [&mut pair.native, &mut pair.oracle] {
        e.state = start.clone();
        e.memory
            .write(SP + 24, &(DATA + 4096).to_le_bytes())
            .unwrap();
    }
    pair.finish(None, "moved");
    assert!(pair.native.memory.lease_page_checks > checked);
}

// spec: A64-AMD64-2, A64-AMD64-3, A64-OPT-6, A64-CTL-7
#[test]
fn lookup_loops_check_each_table_once_per_slice() {
    for tail in [&[][..], INDIRECT] {
        let code = lookups(tail);
        let insns = decoded(&code);
        let features = HostFeatures::get();
        let window = Some(super::lower::Window {
            base: 0,
            width: 1 << 33,
            guard_end: (1 << 33) + (128 << 10),
        });
        let ordinary = super::tier1::compile(&insns, window, features, true, 0, false, &[]);
        let before = &ordinary.words[ordinary.offsets[0]..*ordinary.offsets.last().unwrap()];
        let form = ssa::Compiled::new(&insns, 64, features, window).unwrap();
        let after = iteration(&form.words);
        // Aperture check: lsr by the window width followed by cbnz.
        use crate::encode::{Reg, Size::X, lsr_imm};
        let shift = lsr_imm(X, Reg::new(0), Reg::new(0), 33);
        let checks = |words: &[u32]| {
            words
                .windows(2)
                .filter(|w| w[0] & !1023 == shift && w[1] >> 24 == 0xb5)
                .count()
        };
        let remaining = usize::from(!tail.is_empty());
        // The input and output streams and both byte-indexed tables are in
        // bounds from the entry. The store still tests its alignment.
        let guards = super::address_tests::guards(before, 1 << 33);
        let expected = super::address_tests::Guards {
            aperture: remaining,
            alignment: 1,
            inherited: 0,
        };
        assert_eq!(guards, expected);
        // The moves cost no more than their address and host access, and a
        // second lookup in a table shares its address. What the additions
        // cost besides depends on who reads their flags.
        let words = |n: usize| ordinary.offsets[n + 1] - ordinary.offsets[n];
        assert_eq!([0, 1, 2, 4, 6].map(words), [3, 2, 1, 1, 5]);
        assert_eq!(checks(after), remaining);
        assert_eq!(form.sites.len(), remaining);
        assert!(after.len() < before.len());

        let mut pair = Pair::new(&code, prepare_lookups);
        let count = insns.len() as u64;
        let pages = pair.native.memory.lease_page_checks;
        let before = pair.native.charged_instructions();
        assert_eq!(pair.native.dispatch(count * 511 + 3), None);
        assert_eq!(pair.native.charged_instructions() - before, count * 511);
        pair.retire(count * 511, "budget");
        assert_eq!(pair.native.optimized_iterations(), 511);
        // One input page, two table pages and one output page.
        assert_eq!(pair.native.memory.lease_page_checks - pages, 4);
        pair.finish(None, "tail");
        assert_eq!(pair.native.optimized_iterations(), 1024);
        assert_eq!(pair.fallbacks(), 0);
    }
}

// spec: A64-AMD64-2, A64-OPT-5, A64-OPT-6
#[test]
fn a_lookup_based_at_a_written_frame_cell_observes_every_store() {
    let code = [
        0x0f, 0xb6, 0xc3, // movzx eax,bl
        0x8b, 0x14, 0x04, // mov edx,[rsp+rax]
        0x01, 0x14, 0x24, // add [rsp],edx
        0x48, 0xff, 0xc9, // dec rcx
        0x75, 0xf2, // jne head
    ];
    let mut pair = Pair::new(&code, |e| {
        e.state.regs[1] = 1000;
        e.memory.write(SP, &1u32.to_le_bytes()).unwrap();
    });
    assert_eq!(pair.finish(None, "lookup in the frame"), None);
}

// spec: A64-AMD64-2, A64-OPT-5, A64-OPT-6
#[test]
fn a_lookup_as_wide_as_a_frame_cell_still_aliases_it() {
    for (mask, load, add) in [
        (3, &[0x0f, 0xb6, 0x14, 0x04][..], &[0x01, 0x14, 0x24][..]),
        (7, &[0x0f, 0xb6, 0x14, 0x04], &[0x48, 0x01, 0x14, 0x24]),
        (1, &[0x8b, 0x14, 0x84], &[0x48, 0x01, 0x14, 0x24]),
    ] {
        // movzx eax,bl; and eax,mask; load [rsp+index]; add [rsp],(e)dx
        let mut code = [
            &[0x0f, 0xb6, 0xc3, 0x83, 0xe0, mask],
            load,
            add,
            &[0x48, 0xff, 0xc9, 0x75],
        ]
        .concat();
        code.push((code.len() as u8 + 1).wrapping_neg());
        let mut pair = Pair::new(&code, |e| {
            e.state.regs[1] = 1000;
            e.memory.write(SP, &1u64.to_le_bytes()).unwrap();
        });
        assert_eq!(pair.finish(None, "overlapping lookup"), None);
    }
}

// spec: A64-AMD64-2, A64-OPT-6
#[test]
fn a_linear_read_modify_write_checks_each_page_once() {
    // add [rdi+rcx*4-4],eax; dec rcx; jne head
    let code = [0x01, 0x44, 0x8f, 0xfc, 0x48, 0xff, 0xc9, 0x75, 0xf7];
    let mut pair = Pair::new(&code, |e| {
        e.state.regs[0] = 3;
        e.state.regs[1] = 8192;
        e.state.regs[7] = DATA;
    });
    let pages = pair.native.memory.lease_page_checks;
    assert_eq!(pair.finish(None, "linear update"), None);
    assert_eq!(pair.native.memory.lease_page_checks - pages, 8);
    for trips in [1024, 8192] {
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state.rip = G;
            e.state.regs[1] = trips;
        }
        pair.finish(None, "reuse the original grant");
        assert_eq!(pair.native.memory.lease_page_checks - pages, 8);
    }
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-OPT-5, A64-OPT-6
#[test]
fn a_lookup_lease_protects_accesses_but_does_not_freeze_table_contents() {
    let code = lookups(&[]);
    let mut pair = Pair::new(&code, |e| {
        prepare_lookups(e);
        // The first stores change entries read by later iterations.
        e.state.regs[7] = TABLE + 1024 - 4096;
    });
    pair.finish(None, "alias");
    assert_eq!(pair.native.optimized_iterations(), 1024);

    for watched in [false, true] {
        let mut pair = Pair::new(&code, prepare_lookups);
        for e in [&mut pair.native, &mut pair.oracle] {
            if watched {
                e.memory.watch_code(DATA + 0xa000, 1);
            } else {
                e.memory.unmap(DATA + 0x5000, 4096).unwrap();
            }
        }
        let exit = pair.finish(None, "refused lease");
        if watched {
            assert_eq!(exit, None);
        } else {
            assert!(matches!(
                exit,
                Some(Exit64::Fault(Fault64 {
                    kind: FaultKind64::Read(_),
                    ..
                }))
            ));
        }
        assert_eq!(pair.native.optimized_loop_runs(), 0);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3, A64-OPT-6, A64-CTL-7
#[test]
fn a_mixed_loop_keeps_the_results_before_its_first_unleased_read() {
    let mut code = lookups(INDIRECT);
    // Put the dependent read before the first store. The preceding six
    // operations replace both registers and flags without any store.
    code[24..32].rotate_left(4);
    let mut pair = Pair::new(&code, prepare_lookups);
    for e in [&mut pair.native, &mut pair.oracle] {
        e.state.regs[8] = DATA + SIZE;
    }
    let Some(Exit64::Fault(fault)) = pair.finish(None, "before store") else {
        panic!("the dependent read should fault");
    };
    assert_eq!(fault.rip, GuestVa(G + 24));
    // Returning to the loop head would have retired no part of the iteration.
    assert_eq!(pair.native.optimized_iterations(), 1);
    assert_eq!(pair.native.optimized_recoveries(), 1);
}

// spec: A64-AMD64-2, A64-AMD64-3, A64-OPT-6, A64-CTL-7
#[test]
fn a_dependent_load_recovers_after_the_committed_store() {
    let code = lookups(INDIRECT);
    for outside in [false, true] {
        let mut pair = Pair::new(&code, |e| {
            prepare_lookups(e);
            e.state.regs[8] = DATA;
        });
        let start = pair.native.state.clone();
        pair.finish(None, "full mixed proof");
        assert_eq!(pair.native.optimized_iterations(), 1024);
        for e in [&mut pair.native, &mut pair.oracle] {
            e.state = start.clone();
            // All sums are zero until the first byte of one input selects
            // entry 255. Only then does the dependent access leave its page.
            let end = if outside { G + (1 << 20) } else { DATA + SIZE };
            let index = ((end - DATA) / 4) as u32;
            e.memory
                .write(TABLE + 255 * 4, &index.to_le_bytes())
                .unwrap();
            e.memory.write(DATA, &[0; 4096]).unwrap();
            e.memory.write(DATA + 4 * 600, &[255]).unwrap();
        }
        let before = pair.native.charged_instructions();
        let Some(Exit64::Fault(fault)) = pair.finish(Some(5003), "dependent") else {
            panic!("the dependent load should fault");
        };
        assert_eq!(fault.rip, GuestVa(G + 28));
        // 423 whole iterations precede the eighth operation of the next.
        // The ordinary retry can charge the whole final trace and replay.
        let charged = pair.native.charged_instructions() - before;
        assert!(
            (423 * 10 + 8..=424 * 10 + 1).contains(&charged),
            "{charged}"
        );
        assert!(pair.native.code.native.reused_proof(G));
        assert_eq!(pair.native.optimized_iterations(), 1024 + 424);
        assert_eq!(pair.native.optimized_recoveries(), 1);
        assert_eq!(pair.native.code.native.faults != 0, !outside);
    }

    // cmp ecx,700; je out, after the last indirect read
    let code = lookups(&[INDIRECT, &[0x81, 0xf9, 0xbc, 2, 0, 0, 0x74, 5]].concat());
    let mut pair = Pair::new(&code, prepare_lookups);
    pair.finish(None, "side exit");
    assert_eq!(pair.native.optimized_iterations(), 325);
}
