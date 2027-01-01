//! Address proofs and guards against the interpreter, and the host words
//! that a guest access costs on the path which is normally taken.
use super::{
    Amd64Executor, lower::Window, ssa_front_tests::decoded, ssa_tests::Random, tier1, tier2,
};
use crate::encode::{self as a, Reg, Size::X};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Exit64, GuestVa, Prot, SparseMemory},
};

const G: u64 = 0x1_4000_0000;
const WIDTH: u64 = 1 << 20;
const DATA: u64 = G + 0x10000;
/// The last pages of the aperture, in front of its guard.
const TOP: u64 = G + WIDTH - 0x4000;
/// Mapped, but only reachable through the sparse tables.
const FAR: u64 = G + 0x40_0000;
const FIXED: u64 = DATA + 0x8000;
const SP: u64 = DATA + 0x6000;
const WRITABLE: [(u64, usize); 3] = [(DATA, 0x8000), (TOP, 0x4000), (FAR, 0x4000)];

/// Encode an instruction with a memory operand and a 32-bit displacement.
fn mem(prefix: &[u8], op: &[u8], wide: bool, reg: u8, at: (u8, Option<(u8, u8)>, i32)) -> Vec<u8> {
    let (base, index, disp) = at;
    let number = index.map_or(4, |(reg, _)| reg);
    let rex = 0x40 | u8::from(wide) << 3 | (reg >> 3) << 2 | (number >> 3) << 1 | base >> 3;
    let mut code = prefix.to_vec();
    code.push(rex);
    code.extend(op);
    let sib = index.is_some() || base & 7 == 4;
    code.push(0x80 | (reg & 7) << 3 | if sib { 4 } else { base & 7 });
    if sib {
        let scale = index.map_or(0, |(_, scale)| scale);
        code.push(scale << 6 | (number & 7) << 3 | base & 7);
    }
    code.extend(disp.to_le_bytes());
    // Use the short form without a displacement where the operand allows it.
    if disp == 0 && base & 7 != 5 {
        code.truncate(code.len() - 4);
        let at = code.len() - 1 - usize::from(sib);
        code[at] &= 0x3f;
    }
    code
}

fn looped(mut body: Vec<u8>) -> Vec<u8> {
    body.extend([0x49, 0xff, 0xcf, 0x0f, 0x85]); // dec r15; jne head
    body.extend((-(body.len() as i32 + 4)).to_le_bytes());
    body
}

fn executor(base: u64, width: usize, code: &[u8]) -> Amd64Executor {
    let mut m = SparseMemory::with_aperture(256, GuestVa(base), width).unwrap();
    m.map_zeroed(G, 0x4000, Prot::RWX.into()).unwrap();
    for (at, len) in WRITABLE {
        m.map_zeroed(at, len as u64, Prot::RW.into()).unwrap();
        let bytes: Vec<_> = (0..len as u32).map(|n| (n * 37 + n / 251) as u8).collect();
        m.write(at, &bytes).unwrap();
    }
    m.map_zeroed(FIXED, 0x4000, Prot::READ.into()).unwrap();
    m.write(G, code).unwrap();
    let mut e = Amd64Executor::new(m);
    e.state.rip = G;
    e.state.regs[4] = SP;
    e
}

/// Run to the trap behind the code, or to a fault, in both engines. Return
/// whether the run began with an optimized region.
fn compare(
    (base, width): (u64, usize),
    code: &[u8],
    fuel: Option<u64>,
    what: &str,
    prepare: impl Fn(&mut Amd64Executor),
) -> bool {
    let code = [code, &[0xcc]].concat();
    let mut native = executor(base, width, &code);
    let mut oracle = executor(base, width, &code);
    let trace = decoded(&code[..code.len() - 1]);
    let mut optimized = false;
    if tier2::candidate(&trace) {
        // Promote the loop on operands that suit every access. The compared
        // run then arrives at the region with its own.
        for _ in 0..4 * tier2::HOT {
            native.state.rip = G;
            native.state.regs = [0; 16];
            for reg in [3, 6, 7] {
                native.state.regs[reg] = DATA + 0x1000;
            }
            native.state.regs[4] = SP;
            native.state.regs[15] = 2000;
            for _ in 0..8 {
                if native.dispatch(None).is_some() {
                    break;
                }
            }
            native.code.native.finish_compilation();
            optimized = native.code.native.optimized(G);
            if optimized {
                break;
            }
        }
        let fresh = executor(base, width, &code);
        for (at, len) in WRITABLE {
            let mut bytes = vec![0; len];
            fresh.memory.read(at, &mut bytes).unwrap();
            native.memory.write(at, &bytes).unwrap();
        }
        native.state = fresh.state;
    }
    prepare(&mut native);
    prepare(&mut oracle);
    let end = G + code.len() as u64;
    let run = |step: &mut dyn FnMut() -> Option<Exit64>| {
        (0..1_000_000).find_map(|_| step()).expect("the code ends")
    };
    let exit = run(&mut || native.dispatch(fuel));
    let expected = run(&mut || oracle.tier0.step(&mut oracle.state, &mut oracle.memory));
    assert!(oracle.state.rip < end);
    assert_eq!(exit, expected, "{what}: {code:02x?}");
    assert_eq!(native.state, oracle.state, "{what}: {code:02x?}");
    for (at, len) in WRITABLE {
        let read = |e: &Amd64Executor| {
            let mut bytes = vec![0; len];
            e.memory.read(at, &mut bytes).unwrap();
            bytes
        };
        assert!(read(&native) == read(&oracle), "{what} {at:x}: {code:02x?}");
    }
    optimized
}

const WINDOWS: [(u64, usize); 2] = [(G, WIDTH as usize), (0, 1 << 33)];

/// Three pointers, an index that is sometimes bounded, and accesses of all
/// kinds around each other, including some that change their own registers.
fn random_body(r: &mut Random) -> Vec<u8> {
    const BASES: [u8; 4] = [6, 7, 3, 4];
    let mut code = Vec::new();
    for _ in 0..r.below(14) + 2 {
        let base = BASES[r.below(4)];
        let index = (r.below(4) == 0).then(|| (1, r.below(4) as u8));
        let disp = [0, 0, 4, 8, 16, 24, 32, 3, -8, 0x2000][r.below(10)];
        let at = (base, index, disp);
        let reg = [0, 2, 9][r.below(3)];
        let wide = r.below(2) == 0;
        code.extend(match r.below(20) {
            0..3 => mem(&[], &[0x8b], wide, reg, at),
            3..6 => mem(&[], &[0x89], wide, reg, at),
            6 => mem(&[], &[0x0f, 0xb6], false, reg, at),
            7 => mem(&[], &[0x88], false, reg, at),
            8 => mem(&[0x66], &[0x89], false, reg, at),
            9 => mem(&[], &[0x01], wide, reg, at),
            10 => mem(&[], &[0xff], wide, 0, at),
            11 => mem(&[], &[0x0f, 0xc1], wide, reg, at),
            12 => mem(&[0x66], &[0x0f, 0x6f], false, r.below(4) as u8, at),
            13 => mem(&[0x66], &[0x0f, 0x7f], false, r.below(4) as u8, at),
            14 => mem(&[0xf3], &[0x0f, 0x7f], false, r.below(4) as u8, at),
            15 => mem(&[], &[0x3b], wide, reg, at),
            16 => vec![0x0f, 0xb6, 0xc8], // movzx ecx,al
            17 => vec![0x48, 0x83, 0xc0 | base & 3 | 4, 8], // add rsp/rdi/rsi,8
            18 => vec![0x50, 0x58],       // push rax; pop rax
            _ => vec![0xff, 0xc1],        // inc ecx
        });
        // Balance RSP, so that a loop stays a candidate.
        if code.ends_with(&[0x48, 0x83, 0xc4, 8]) {
            code.extend([0x48, 0x83, 0xec, 8]);
        }
    }
    code
}

fn random_pointer(r: &mut Random) -> u64 {
    let at = [
        DATA,
        DATA + 0x1000,
        DATA + 0x2000,
        TOP,
        FAR,
        FIXED,
        TOP + 0x4000,
    ][r.below(7)];
    let by = [0, 0, 8, 16, 0x40, 1, 7, 12, 0xff8, 0xffc, 0xffd, 0xfff][r.below(12)];
    if r.below(40) == 0 {
        return [0, u64::MAX - 7, G - 4, 1 << 47][r.below(4)];
    }
    at + by - if r.below(4) == 0 { 16 } else { 0 }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn random_accesses_match_the_reference() {
    let mut optimized = 0;
    for seed in 1..=600u64 {
        let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut code = random_body(&mut r);
        if seed % 2 == 0 {
            if seed % 4 == 0 {
                // Long enough for the steps of a slice to fit the guard.
                code.extend([0x90].repeat(60));
            }
            code = looped(code);
        }
        let regs = [(); 3].map(|()| random_pointer(&mut r));
        let index = [0, 1, 3, 0xff, 0xffff_ffff, u64::MAX][r.below(6)];
        let trips = [1, 2, 40, 300][r.below(4)];
        // A short budget keeps the optimizer's private form out of the way.
        for (window, fuel) in WINDOWS
            .into_iter()
            .zip([None, Some(1999)])
            .chain(WINDOWS.into_iter().zip([Some(1999), None]))
        {
            let region = compare(window, &code, fuel, &format!("seed {seed}"), |e| {
                for (reg, value) in [6, 7, 3].into_iter().zip(regs) {
                    e.state.regs[reg] = value;
                }
                e.state.regs[1] = index;
                e.state.regs[0] = 0x1122_3344_5566_7788;
                e.state.regs[15] = trips;
            });
            optimized += u32::from(region);
        }
    }
    // A misaligned vector access keeps the other loops from going round.
    assert!(optimized > 600, "{optimized} of 1200");
}

/// mov edx,[rsi+rcx*4]; mov [rdi+rcx*4],edx; `step`; then padding.
fn stream(step: &[u8]) -> Vec<u8> {
    let mut code = mem(&[], &[0x8b], false, 2, (6, Some((1, 2)), 0));
    code.extend(mem(&[], &[0x89], false, 2, (7, Some((1, 2)), 0)));
    code.extend(step);
    code.extend([0x90].repeat(60));
    looped(code)
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn stepping_streams_stop_exactly_at_every_edge() {
    let up = &[0xff, 0xc1][..]; // inc ecx
    let down = &[0xff, 0xc9][..]; // dec ecx
    let wide = &[0x48, 0xff, 0xc1][..]; // inc rcx
    for (step, first) in [
        (up, 0),
        (up, 5),
        (up, 0xffff_fffe),
        // The first write clears the upper half.
        (up, u64::MAX),
        (up, 0xffff_ffff_0000_0000),
        (down, 300),
        (down, 3),
        (wide, 0),
        (wide, u64::MAX),
        (wide, -200i64 as u64),
    ] {
        for (from, to) in [
            (DATA, DATA + 0x2000),
            (DATA, TOP + 0x4000 - 0x40),
            (TOP + 0x4000 - 0x40, DATA),
            (DATA, FAR),
            (FAR, DATA),
            (DATA, FIXED - 0x40),
        ] {
            for fuel in [None, Some(200_000), Some(1999), Some(97)] {
                for window in WINDOWS {
                    let what = format!("{step:x?} {first:x} {from:x} {to:x} {fuel:?}");
                    let region = compare(window, &stream(step), fuel, &what, |e| {
                        e.state.regs[1] = first;
                        e.state.regs[6] = from;
                        e.state.regs[7] = to;
                        e.state.regs[15] = 320;
                    });
                    assert!(region, "{what}");
                }
            }
        }
    }
}

// spec: A64-AMD64-2
#[test]
fn a_long_chain_of_scales_keeps_its_value() {
    let mut code = vec![0x48, 0x89, 0xc8]; // mov rax,rcx
    for _ in 0..22 {
        code.extend([0x48, 0x8d, 4, 0xc5, 0, 0, 0, 0]); // lea rax,[rax*8]
    }
    code.extend(mem(&[], &[0x8b], false, 2, (6, Some((0, 0)), 0)));
    code.extend([0x90].repeat(60));
    for (code, hot) in [(code.clone(), false), (looped(code), true)] {
        for first in [0, 1, 5] {
            for window in WINDOWS {
                let region = compare(window, &code, None, "scales", |e| {
                    e.state.regs[1] = first;
                    e.state.regs[6] = DATA + 64;
                    e.state.regs[15] = 20;
                });
                assert_eq!(region, hot);
            }
        }
    }
}

const WIDE: Window = Window {
    base: 0,
    width: 1 << 40,
    guard_end: (1 << 40) + (128 << 10),
};

/// The branches on x6 that an access emits before its host instruction.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Guards {
    /// Against the aperture, possibly with an alignment in the same test.
    pub aperture: usize,
    /// Only against an alignment, in front of a store that is in bounds.
    pub alignment: usize,
    /// On a test that an earlier access made.
    pub inherited: usize,
}

pub(super) fn guards(words: &[u32], width: usize) -> Guards {
    let mut found = Guards::default();
    let any = |w: u32| w & !(31 << 5);
    let test = |mask| any(a::and_imm(X, Reg::new(6), Reg::new(0), mask));
    for pair in words.windows(2) {
        if pair[1] & 0xff00_001f != a::cbz(X, true, Reg::new(6), 0) {
            continue;
        }
        let above = !(width as u64 - 1);
        if [0, 1, 3, 7, 15]
            .iter()
            .any(|low| any(pair[0]) == test(above | low))
        {
            found.aperture += 1;
        } else if [1, 3, 7, 15].iter().any(|&low| any(pair[0]) == test(low)) {
            found.alignment += 1;
        } else {
            found.inherited += 1;
        }
    }
    found
}

/// The words of every instruction on its usual path, and their guards.
fn costs(code: &[u8], optimize: bool) -> (Vec<usize>, Guards) {
    let trace = decoded(code);
    let unit = tier1::compile(&trace, Some(WIDE), HostFeatures::get(), optimize, 0, false);
    let sizes = unit.offsets.windows(2).map(|n| n[1] - n[0]).collect();
    let words = &unit.words[unit.offsets[0]..*unit.offsets.last().unwrap()];
    (sizes, guards(words, WIDE.width))
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn common_accesses_cost_few_words() {
    let load = |reg, base, disp| mem(&[], &[0x8b], false, reg, (base, None, disp));
    let store = |reg, base, disp| mem(&[], &[0x89], false, reg, (base, None, disp));
    let cases: &[(&str, Vec<u8>, &[usize])] = &[
        ("load [reg]", load(0, 3, 0), &[3]),
        ("load [reg+disp]", load(0, 3, 16), &[4]),
        ("store [reg]", store(0, 3, 0), &[3]),
        ("store [reg+disp]", store(0, 3, 16), &[4]),
        (
            "store byte",
            mem(&[], &[0x88], false, 0, (3, None, 0)),
            &[3],
        ),
        (
            "store indexed",
            mem(&[], &[0x89], false, 0, (3, Some((1, 2)), 0)),
            &[4],
        ),
        ("store static", vec![0x89, 5, 0, 0x10, 0, 0], &[4]),
        (
            "movdqa load",
            mem(&[0x66], &[0x0f, 0x6f], false, 0, (6, None, 0)),
            &[4],
        ),
        (
            "movdqa store",
            mem(&[0x66], &[0x0f, 0x7f], false, 0, (7, None, 0)),
            &[3],
        ),
        (
            "movdqu store",
            mem(&[0xf3], &[0x0f, 0x7f], false, 0, (7, None, 0)),
            &[6],
        ),
        (
            "fields",
            [load(0, 3, 16), load(1, 3, 20), load(2, 3, 24)].concat(),
            &[4, 3, 3],
        ),
        (
            "fields around a spill",
            [load(0, 3, 16), store(0, 4, 8), load(2, 3, 24)].concat(),
            &[4, 1, 3],
        ),
        (
            "stack table",
            [
                load(0, 4, 8),
                load(2, 4, 16),
                mem(&[], &[0x0f, 0xb6], false, 1, (3, None, 0)),
                mem(&[], &[0x8b], false, 0, (4, Some((1, 2)), 64)),
            ]
            .concat(),
            &[1, 1, 3, 3],
        ),
    ];
    for (name, code, expected) in cases {
        assert_eq!(costs(code, false).0, *expected, "{name}");
    }
}

/// Sixteen steps over two streams, a table, a stack table and a pointer
/// that each step loads anew.
fn long_loop() -> Vec<u8> {
    let mut code = Vec::new();
    for n in 0..16 {
        let (from, to) = (n * 2, n * 12);
        for part in [
            mem(&[], &[0x0f, 0xb6], false, 0, (6, None, from)),
            mem(&[], &[0x0f, 0xb6], false, 1, (6, None, from + 1)),
            mem(&[], &[0x8b], false, 2, (8, Some((0, 2)), 0)),
            mem(&[], &[0x89], false, 2, (7, None, to)),
            mem(&[], &[0x0f, 0xb6], false, 0, (4, Some((1, 0)), 64)),
            mem(&[], &[0x88], false, 0, (7, None, to + 4)),
            mem(&[], &[0x8b], true, 9, (10, Some((1, 3)), 0)),
            mem(&[], &[0x8b], false, 0, (9, None, 8)),
            mem(&[], &[0x89], false, 0, (9, None, 12)),
            mem(&[], &[0x8b], false, 0, (4, None, 16)),
            mem(&[], &[0x89], false, 0, (7, None, to + 8)),
        ] {
            code.extend(part);
        }
    }
    code.extend([0x48, 0x83, 0xc6, 32]); // add rsi,32
    code.extend([0x48, 0x81, 0xc7, 192, 0, 0, 0]); // add rdi,192
    looped(code)
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn long_loops_guard_their_streams_once() {
    let code = long_loop();
    // Only the two fields of the pointer that each step loads need their
    // aperture test in the loop. Four-byte stores still test alignment.
    let (sizes, found) = costs(&code, true);
    let expected = Guards {
        aperture: 32,
        alignment: 32,
        inherited: 0,
    };
    assert_eq!((sizes.len(), found), (180, expected));
    // At a displacement of zero the first load of the stream needs no address.
    assert_eq!(sizes[..11], [1, 2, 2, 3, 3, 2, 2, 4, 4, 1, 4]);
    for step in sizes[11..176].chunks(11) {
        assert_eq!(step, [2, 2, 2, 4, 3, 2, 2, 4, 4, 1, 4]);
    }
    // Without a loop entry to check them, only neighbors share a test.
    let (_, found) = costs(&code, false);
    let expected = Guards {
        aperture: 144,
        alignment: 0,
        inherited: 16,
    };
    assert_eq!(found, expected);
}

// spec: A64-AMD64-2
#[test]
fn an_update_tests_its_operand_once() {
    let add = mem(&[], &[0x01], false, 0, (3, None, 16)); // add [rbx+16],eax
    let (_, found) = costs(&add, false);
    let expected = Guards {
        aperture: 1,
        alignment: 0,
        inherited: 1,
    };
    assert_eq!(found, expected);
    // In bounds for the whole loop, the store has only its alignment left.
    let (_, found) = costs(&looped(add), true);
    let expected = Guards {
        aperture: 0,
        alignment: 1,
        inherited: 0,
    };
    assert_eq!(found, expected);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn a_lower_address_arm_contributes_to_a_later_join() {
    let mut code = vec![
        0x85, 0xd2, // test edx,edx
        0xe8, 6, 0, 0, 0, 0xcc, // call A; int3
        0x48, 0x89, 0xd0, 0xeb, 14, // B: mov rax,rdx; jmp T
        0x48, 0xb8, // A: mov rax,DATA
    ];
    code.extend(DATA.to_le_bytes());
    code.extend([0x74, 2, 0xeb, 0xed, 0x8b, 0x08, 0xc3]); // jz T; jmp B; T: mov ecx,[rax]; ret
    for pointer in [0, FAR] {
        compare(WINDOWS[0], &code, None, "lower arm", |e| {
            e.state.regs[2] = pointer
        });
    }
}
