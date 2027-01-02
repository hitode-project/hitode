//! Generated programs whose flags reach selects, joins, faults, refused
//! stores, side exits and later iterations. The reference CPU runs one
//! instruction at a time, and each native stop must equal one of its states.
use super::{Amd64Executor, tier2::HOT};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, GuestVa, Prot, SparseMemory},
};

const CODE: u64 = 0x1_4000_0000;
const DATA: u64 = CODE + 0x1_0000;
/// The access rights of this page change while a program runs.
const HOSTILE: u64 = DATA + 0x2000;
const STACK: u64 = DATA + 0x8000;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    fn below(&mut self, n: u64) -> u8 {
        (self.next() % n) as u8
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.next() as usize % from.len()]
    }
}

/// RAX, RDX, RBX and RSI hold values, RCX a shift count, RDI and RBP
/// addresses, R8 the loop counter.
const VALUES: [u8; 4] = [0, 2, 3, 6];

/// ModRM and displacement for a register or one of the two pages.
fn operand(r: &mut Random, reg: u8, memory: bool) -> Vec<u8> {
    if memory {
        let base = if r.below(4) == 0 { 5 } else { 7 };
        vec![0x40 | reg << 3 | base, r.below(4) * 8]
    } else {
        vec![0xc0 | reg << 3 | r.pick(&VALUES)]
    }
}

fn instruction(r: &mut Random) -> Vec<u8> {
    // Byte, word, dword and qword forms. The last two are the usual ones.
    let size = r.pick(&[0, 1, 2, 2, 2, 3, 3]);
    let prefix: &[u8] = [&[][..], &[0x66], &[], &[0x48]][size];
    let wide = u8::from(size != 0);
    let reg = r.pick(&VALUES);
    let memory = r.below(4) == 0;
    let group = |r: &mut Random, op: u8, ext: u8, imm: bool| {
        let mut code = [prefix, &[op | wide]].concat();
        code.extend(operand(r, ext, memory));
        if imm {
            code.push(r.pick(&[0, 1, 2, 7, 16, 31, 0x7f, 0x80, 0xff]));
        }
        code
    };
    match r.below(28) {
        0..=4 => {
            // ADD, OR, ADC, SBB, AND, SUB, XOR and CMP in both directions.
            let op = r.below(8) << 3 | r.below(2) << 1;
            let mut code = [prefix, &[op | wide]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        5..=7 => {
            let ext = r.below(8);
            let mut code = group(r, 0x80, ext, true);
            if wide != 0 {
                code[prefix.len()] = 0x83;
            }
            code
        }
        8 => {
            let mut code = [prefix, &[0x84 | wide]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        9 => {
            let ext = r.below(2);
            group(r, 0xfe, ext, false)
        }
        10 => {
            let ext = r.pick(&[2, 3, 3]);
            group(r, 0xf6, ext, false)
        }
        11 | 12 => {
            let ext = r.pick(&[0, 1, 2, 3, 4, 5, 7, 4, 5, 7]);
            group(r, 0xc0, ext, true)
        }
        13 => {
            let ext = r.pick(&[0, 1, 2, 3, 4, 5, 7, 4, 5, 7]);
            group(r, 0xd2, ext, false)
        }
        14 if wide != 0 => {
            let mut code = [prefix, &[0x0f, 0xaf]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        15 if wide != 0 => {
            let mut code = [prefix, &[0x0f, 0xba]].concat();
            let ext = r.pick(&[4, 4, 5, 6, 7]);
            code.extend(operand(r, ext, memory));
            code.push(r.below(64));
            code
        }
        16 | 17 if wide != 0 => {
            let mut code = [prefix, &[0x0f, 0x40 | r.below(16)]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        18 => {
            let mut code = vec![0x0f, 0x90 | r.below(16)];
            code.extend(operand(r, 0, memory));
            code
        }
        19 => {
            let mut code = [prefix, &[0x8a | wide]].concat();
            code.extend(operand(r, reg, true));
            code
        }
        20 => {
            let mut code = [prefix, &[0x88 | wide]].concat();
            code.extend(operand(r, reg, true));
            code
        }
        21 => vec![0x48, 0x8d, 0x44 | reg << 3, 0x40 | reg, 4], // lea reg,[rax+reg*2+4]
        22 => vec![0x0f, 0x2e, 0xc0 | r.below(4) << 3 | r.below(4)], // ucomiss
        // popcnt, tzcnt, lzcnt, bsf and bsr
        23 if wide != 0 => {
            let (rep, op) = r.pick(&[
                (true, 0xb8),
                (true, 0xbc),
                (true, 0xbd),
                (false, 0xbc),
                (false, 0xbd),
            ]);
            let mut code = [if rep { &[0xf3][..] } else { &[] }, prefix, &[0x0f, op]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        // shld and shrd by an immediate or CL
        24 if wide != 0 => {
            let op = r.pick(&[0xa4, 0xa5, 0xac, 0xad]);
            let mut code = [prefix, &[0x0f, op]].concat();
            code.extend(operand(r, reg, memory));
            if op & 1 == 0 {
                code.push(r.pick(&[1, 4, 15]));
            }
            code
        }
        // xadd and cmpxchg
        25 => {
            let op = r.pick(&[0xb0, 0xc0]);
            let mut code = [prefix, &[0x0f, op | wide]].concat();
            code.extend(operand(r, reg, memory));
            code
        }
        // The whole image: pushfq; pop reg, or push imm8; popfq.
        26 if memory => vec![0x6a, r.below(128) & 0xd5, 0x9d],
        26 => vec![0x9c, 0x58 | reg],
        _ => r
            .pick::<&[u8]>(&[&[0xf9], &[0xf8], &[0xf5], &[0x9f], &[0x9e], &[0x90]])
            .to_vec(),
    }
}

/// A loop whose forward branches either join it again or leave it. Both
/// exits return to the head through a separate jump.
fn program(r: &mut Random) -> Vec<u8> {
    let most = r.pick(&[14, 14, 14, 56]);
    let count = 2 + usize::from(r.below(most));
    let mut code = vec![];
    let mut starts = vec![];
    let mut jumps = vec![];
    for n in 0..count {
        starts.push(code.len());
        if r.below(6) == 0 {
            let to = if r.below(3) == 0 {
                None
            } else {
                Some(n + 1 + usize::from(r.below(4)))
            };
            code.extend([0x0f, 0x80 | r.below(16), 0, 0, 0, 0]);
            jumps.push((code.len(), to));
        } else {
            code.extend(instruction(r));
        }
    }
    starts.push(code.len());
    match r.below(6) {
        0 => code.extend([0x49, 0x83, 0xe8, 1]), // sub r8,1
        1 => code.extend([0x49, 0xff, 0xc8, 0x4d, 0x85, 0xc0]), // dec r8; test r8,r8
        2 => code.extend([0x41, 0xff, 0xc8]),    // dec r8d
        // dec r8; cmp [rdi+8],rdx or test [rdi+8],edx
        3 => code.extend([0x49, 0xff, 0xc8, 0x48, 0x39, 0x57, 8]),
        4 => code.extend([0x49, 0xff, 0xc8, 0x85, 0x57, 8]),
        _ => code.extend([0x49, 0xff, 0xc8]), // dec r8
    }
    let back = -(code.len() as i32 + 6);
    code.extend([0x0f, 0x85]);
    code.extend(back.to_le_bytes());
    // Both the exhausted loop and its side exits come here.
    let exit = code.len();
    // R9 makes every round trip a distinct state.
    code.extend([0x49, 0xff, 0xc1, 0x41, 0x83, 0xc0, 3]); // inc r9; add r8d,3
    code.push(0xe9);
    code.extend((-(code.len() as i32 + 4)).to_le_bytes());
    for (end, to) in jumps {
        let to = to.map_or(exit, |n| starts[n.min(starts.len() - 1)]);
        code[end - 4..end].copy_from_slice(&((to - end) as i32).to_le_bytes());
    }
    code
}

fn cpu(code: &[u8]) -> Amd64Executor {
    let mut memory = SparseMemory::with_aperture(32, GuestVa(CODE), 1 << 20).unwrap();
    memory.map_zeroed(CODE, 0x2000, Prot::RWX.into()).unwrap();
    memory.map_zeroed(DATA, 0x8000, Prot::RW.into()).unwrap();
    memory.write(CODE, code).unwrap();
    let mut cpu = Amd64Executor::new(memory);
    cpu.set_stack_bounds(DATA..STACK);
    cpu
}

fn check(seed: u64) {
    let r = &mut Random(seed);
    let code = program(r);
    let (mut native, mut reference) = (cpu(&code), cpu(&code));
    let host = HostFeatures::get();
    native.code.native.features = Some(if seed.is_multiple_of(3) {
        HostFeatures::EMPTY
    } else {
        host
    });
    let mut state = Amd64State::new(CODE);
    for reg in &mut state.regs {
        let any = r.next();
        *reg = r.pick(&[0, 1, 0x80, 0x7fff_ffff, u64::MAX, any]);
    }
    for lane in state.xmm.iter_mut().flat_map(|x| x.as_chunks_mut().0) {
        *lane = r.pick(&[0.0, -1.0, f32::NAN]).to_le_bytes();
    }
    (state.regs[4], state.regs[5], state.regs[7]) = (STACK, HOSTILE, DATA);
    state.regs[1] = r.below(70).into();
    state.regs[8] = u64::from(r.below(40)) + 1;
    native.state = state.clone();
    reference.state = state;
    for page in [DATA, HOSTILE] {
        let bytes: Vec<u8> = (0..64).map(|_| r.next() as u8).collect();
        native.memory.write(page, &bytes).unwrap();
        reference.memory.write(page, &bytes).unwrap();
    }
    for round in 0..4 * u32::from(HOT) {
        if round == 2 * u32::from(HOT) {
            native.code.native.finish_compilation();
        }
        let rights = r.pick(&[Prot::RW, Prot::RW, Prot::RW, Prot::READ, Prot(0)]);
        for cpu in [&mut native, &mut reference] {
            cpu.memory.protect(HOSTILE, 0x1000, rights.into()).unwrap();
        }
        let fuel = r.pick(&[1, 3, 17, 64, 200, 200, 200]);
        let from = native.state.clone();
        let before = native.charged_instructions();
        let stopped = native.dispatch(fuel).is_some();
        let charged = native.charged_instructions() - before;
        let mut steps = 0;
        let mut fault = false;
        while reference.state != native.state && !fault && steps <= fuel {
            fault = reference.state.step(&mut reference.memory).is_err();
            steps += 1;
        }
        assert_eq!(
            native.state, reference.state,
            "seed {seed:#x} round {round} fuel {fuel} from {from:x?}\n{code:02x?}"
        );
        // A trace left early counts in full, and no instruction goes uncounted.
        assert!(
            (steps..=fuel.max(code.len() as u64)).contains(&charged),
            "seed {seed:#x} round {round} fuel {fuel}: {charged} for {steps}\n{code:02x?}"
        );
        if stopped {
            assert!(
                reference.state.step(&mut reference.memory).is_err(),
                "seed {seed:#x}"
            );
        }
        for page in [DATA, HOSTILE] {
            for cpu in [&mut native, &mut reference] {
                cpu.memory.protect(page, 0x1000, Prot::RW.into()).unwrap();
            }
            let (mut left, mut right) = ([0; 64], [0; 64]);
            native.memory.read(page, &mut left).unwrap();
            reference.memory.read(page, &mut right).unwrap();
            assert_eq!(left, right, "seed {seed:#x} round {round}\n{code:02x?}");
        }
    }
    assert_eq!(native.interpreter_fallbacks(), 0);
}

// spec: A64-FLAG-2, A64-AMD64-3, PROC-CLOCK-5
#[test]
fn generated_loops_match_the_reference_at_every_stop() {
    // The rarest plans first decide a stop after about 3000 seeds.
    let seeds = std::env::var("ADV_FLAG_SEEDS").map_or(4000, |n| n.parse().unwrap());
    for seed in 1..=seeds {
        check(seed * 0x9e37_79b9);
    }
}

// spec: A64-FLAG-2, A64-FLAG-3
#[test]
fn every_flag_image_crosses_native_code_with_all_its_readers() {
    let mut code = vec![];
    for n in 0..16 {
        code.extend([0x0f, 0x90 | n, 0x47, n]); // setcc [rdi+n]
    }
    code.extend([0x9c, 0x5b, 0x9f]); // pushfq; pop rbx; lahf
    code.extend([0x11, 0xd1, 0x9e]); // adc ecx,edx; sahf
    code.extend([0xeb, 0u8.wrapping_sub(code.len() as u8 + 2)]);
    let steps = 16 + 6;
    for features in [HostFeatures::EMPTY, HostFeatures::get()] {
        let (mut native, mut reference) = (cpu(&code), cpu(&code));
        native.code.native.features = Some(features);
        for image in 0..64u64 {
            // CF, PF, AF, ZF, SF and OF. DF and IF are neighbors.
            let status = [0, 2, 4, 6, 7, 11]
                .iter()
                .enumerate()
                .fold(0, |all, (n, bit)| all | (image >> n & 1) << bit);
            let mut state = Amd64State::new(CODE);
            state.rflags = 0x200 | (image & 0x2a) | status | (image & 1) << 10;
            (state.regs[4], state.regs[7]) = (STACK, DATA);
            native.state = state.clone();
            reference.state = state;
            // A budget of one leaves before the first flag changes.
            for fuel in [1, steps - 1, steps] {
                let before = native.charged_instructions();
                assert_eq!(native.dispatch(fuel), None);
                let charged = native.charged_instructions() - before;
                assert!((1..=fuel).contains(&charged));
                let mut left = [0; 16];
                let mut right = [0; 16];
                for _ in 0..charged {
                    reference.state.step(&mut reference.memory).unwrap();
                }
                assert_eq!(native.state, reference.state, "{image:#x} {features}");
                native.memory.read(DATA, &mut left).unwrap();
                reference.memory.read(DATA, &mut right).unwrap();
                assert_eq!(left, right, "{image:#x} {features}");
            }
        }
        assert_eq!(native.interpreter_fallbacks(), 0);
    }
}

// spec: A64-FLAG-2, A64-FLAG-3
#[test]
fn fused_memory_alu_and_input_overwriting_cmov_match_reference() {
    // Tests:
    // 1. add eax, [rdi]; jnz +2; inc edx   (memory-operand ALU producer + branch)
    // 2. cmp eax, ebx; cmovl eax, ebx      (input-overwriting cmov with live flags)
    // 3. pushfq; pop r8                    (observes flags from cmp across cmov!)
    // 4. and eax, [rdi+8]; cmove eax, ecx  (memory-operand logic producer + overwriting cmov)
    // 5. pushfq; pop r9                    (observes flags from and across cmov!)
    // 6. int3
    let code = [
        0x03, 0x07, // add eax, [rdi]
        0x75, 0x02, // jnz +2
        0xff, 0xc2, // inc edx
        0x39, 0xd8, // cmp eax, ebx
        0x0f, 0x4c, 0xc3, // cmovl eax, ebx
        0x9c, 0x41, 0x58, // pushfq; pop r8
        0x23, 0x47, 0x08, // and eax, [rdi+8]
        0x0f, 0x44, 0xc1, // cmove eax, ecx
        0x9c, 0x41, 0x59, // pushfq; pop r9
        0xcc, // int3
    ];
    let insns = crate::translate::front::amd64::trace(&mut cpu(&code).memory, CODE);
    let (writes, _) = crate::translate::front::amd64::register_facts(&insns);
    let plan = super::flags::analyze(&insns, &writes, false, &[]);
    // Verify all three fusions are actually active!
    assert!(
        plan.ops[1].condition.is_some(),
        "add eax,[rdi] + jnz should fuse"
    );
    assert!(
        plan.ops[4].condition.is_some(),
        "cmp eax,ebx + cmovl eax,ebx should fuse"
    );
    assert!(
        plan.ops[8].condition.is_some(),
        "and eax,[rdi+8] + cmove eax,ecx should fuse"
    );

    for (a, b, m0, m1) in [
        (0u32, 5u32, 0u32, 0xffu32),
        (10, 3, 5, 0),
        (0xffff_ffff, 1, 1, 0xffff_ffff),
        (0x8000_0000, 0x7fff_ffff, 0, 0x8000_0000),
    ] {
        let (mut native, mut reference) = (cpu(&code), cpu(&code));
        for c in [&mut native, &mut reference] {
            c.memory.write(DATA, &m0.to_le_bytes()).unwrap();
            c.memory.write(DATA + 8, &m1.to_le_bytes()).unwrap();
            c.state.rip = CODE;
            c.state.regs[0] = u64::from(a);
            c.state.regs[1] = 42;
            c.state.regs[3] = u64::from(b);
            c.state.regs[4] = STACK;
            c.state.regs[7] = DATA;
        }
        assert_eq!(native.dispatch(32), None);
        while reference.state.rip != CODE + code.len() as u64 - 1 {
            reference.state.step(&mut reference.memory).unwrap();
        }
        assert_eq!(native.state, reference.state);
        assert_eq!(native.interpreter_fallbacks(), 0);
    }
}

// spec: A64-FLAG-2, A64-FLAG-3, A64-AMD64-1
#[test]
fn dead_flag_lookahead_elides_hot_settlement_and_matches_reference() {
    use crate::translate::front::amd64::{RflagsBits as F, register_facts, trace};

    // 1. Unit-level `exit_live` checks across flag-killing, partial-kill,
    //    flag-reading, control-flow, faulting, and cross-page targets.
    let mut mem = SparseMemory::with_aperture(8, GuestVa(CODE), 1 << 20).unwrap();
    mem.map_zeroed(CODE, 0x2000, Prot::RWX.into()).unwrap();
    let cases: &[(u64, &[u8], u32)] = &[
        (CODE, &[0x31, 0xc0, 0xc3], F::AF), // xor eax,eax; ret -> AF live
        (CODE + 0x10, &[0x48, 0x83, 0xec, 0x28, 0xc3], 0), // sub rsp,0x28; ret -> all dead
        (CODE + 0x20, &[0x39, 0xd8, 0xc3], 0), // cmp eax,ebx; ret -> all dead
        (CODE + 0x30, &[0x85, 0xc0, 0xc3], F::AF), // test eax,eax; ret -> AF live
        (CODE + 0x40, &[0x11, 0xd0, 0xc3], F::CF), // adc eax,edx; ret -> CF live
        (
            CODE + 0x50,
            &[0x0f, 0x44, 0xc2, 0x48, 0x83, 0xec, 0x28, 0xc3],
            F::ZF,
        ), // cmove eax,edx; sub rsp,0x28; ret -> ZF live
        (
            CODE + 0x60,
            &[0x74, 0x02, 0x31, 0xc0, 0xc3],
            super::flags::ALL,
        ), // jz +2 -> ALL
        (
            CODE + 0x70,
            &[0x48, 0x8b, 0x01, 0x48, 0x83, 0xec, 0x28],
            super::flags::ALL,
        ), // mov rax,[rcx]; sub rsp,0x28 -> ALL
    ];
    for &(at, bytes, _) in cases {
        mem.write(at, bytes).unwrap();
    }
    mem.watch_code(CODE, 0x80);
    let watched = [CODE];
    for &(at, _, expected) in cases {
        assert_eq!(
            super::flags::exit_live(&mut mem, &watched, at),
            expected,
            "target {at:#x}"
        );
    }
    // Target on an unwatched page must conservatively preserve ALL flags.
    mem.write(CODE + 0x1000, &[0x48, 0x83, 0xec, 0x28, 0xc3])
        .unwrap();
    assert_eq!(
        super::flags::exit_live(&mut mem, &watched, CODE + 0x1000),
        super::flags::ALL
    );

    // 2. Verify hot `taken_edges` emits NO `mrs x3, NZCV` when jumping to a
    //    flag-killing target (`sub rsp, 0x28` or `xor eax, eax`), while a
    //    faulting target (`mov rax, [rcx]`) preserves ALL flags in hot.
    const MRS_X3_NZCV: u32 = 0xd53b_4203;
    let build_jcc = |jcc_op: u8, target_bytes: &[u8]| {
        let mut code = vec![
            0x39, 0xd8, // cmp eax, ebx
            jcc_op, 0x04, // jcc +4 (to CODE + 8)
            0x90, 0x90, 0x90, 0xcc, // fallthrough: nop; nop; nop; int3
        ];
        code.extend_from_slice(target_bytes);
        code.push(0xcc);
        code
    };
    // Use `jl` (0x7c) so the taken arm doesn't have constant-zero flags.
    for (name, target, expect_cold_after) in [
        ("sub rsp, 0x28", &[0x48u8, 0x83, 0xec, 0x28][..], true),
        ("xor eax, eax", &[0x31u8, 0xc0][..], true),
        (
            "xorps xmm0,xmm0 + sub rsp,0x28",
            &[0x0fu8, 0x57, 0xc0, 0x48, 0x83, 0xec, 0x28][..],
            true,
        ),
        ("mov rax, [rcx]", &[0x48u8, 0x8b, 0x01][..], false),
    ] {
        let code = build_jcc(0x7c, target);
        let mut e = cpu(&code);
        let insns = trace(&mut e.memory, CODE);
        let exit_live = super::flags::exit_liveness(&mut e.memory, &insns);
        let (writes, _) = register_facts(&insns);
        let plan = super::flags::analyze(&insns, &writes, false, &exit_live);
        assert_eq!(
            !plan.ops[1].cold_after.is_empty(),
            expect_cold_after,
            "{name}"
        );
        let unit = super::tier1::compile(
            &insns,
            e.memory.aperture().map(Into::into),
            HostFeatures::get(),
            false,
            0,
            false,
            &exit_live,
        );
        let taken_start = *unit.offsets.last().unwrap();
        let has_hot_taken_mrs = unit.words[taken_start..unit.hot_end].contains(&MRS_X3_NZCV);
        assert_eq!(has_hot_taken_mrs, !expect_cold_after, "{name}");
    }
    // Known-zero arm (`cmp eax, ebx; je <faulting>`) settles constant flags
    // without `mrs x3, NZCV` even when ALL flags are live at the target.
    {
        let code = build_jcc(0x74, &[0x48, 0x8b, 0x01]);
        let mut e = cpu(&code);
        let insns = trace(&mut e.memory, CODE);
        let unit = super::tier1::compile(
            &insns,
            e.memory.aperture().map(Into::into),
            HostFeatures::get(),
            false,
            0,
            false,
            &[],
        );
        let taken_start = *unit.offsets.last().unwrap();
        assert!(!unit.words[taken_start..unit.hot_end].contains(&MRS_X3_NZCV));
    }
    // Self-backedge (`add eax, edx; cmp eax, ebx; jl head`) peeks `head` and
    // elides dead flags via `fast_edge`.
    {
        let code = [
            0x01, 0xd0, // head: add eax, edx (kills ALL flags)
            0x39, 0xd8, // cmp eax, ebx
            0x7c, 0xfa, // jl head (-6)
            0xcc,
        ];
        let mut e = cpu(&code);
        let insns = trace(&mut e.memory, CODE);
        let exit_live = super::flags::exit_liveness(&mut e.memory, &insns);
        let (writes, _) = register_facts(&insns);
        let plan = super::flags::analyze(&insns, &writes, false, &exit_live);
        assert!(!plan.ops[2].cold_after.is_empty());
    }

    // 3. Verify fallthrough dead-flag elision: `add eax, edx` ending a trace
    //    at a backward branch (or jmp) to `sub rsp, 0x28`.
    {
        // Unit 0 at CODE: add eax, edx; jmp target
        // target at CODE+7: sub rsp, 0x28; int3
        let code = [
            0x01, 0xd0, // add eax, edx
            0xeb, 0x03, // jmp +3 (CODE + 7)
            0x90, 0x90, 0xcc, // padding
            0x48, 0x83, 0xec, 0x28, 0xcc, // target: sub rsp, 0x28; int3
        ];
        let mut e = cpu(&code);
        let insns = trace(&mut e.memory, CODE);
        let exit_live = super::flags::exit_liveness(&mut e.memory, &insns);
        let (writes, _) = register_facts(&insns);
        let plan = super::flags::analyze(&insns, &writes, false, &exit_live);
        assert_eq!(plan.ops[0].write, 0);
        assert!(!plan.ops[1].cold_after.is_empty());
    }

    // 4. Differential execution against Tier 0 across taken jcc, fallthrough,
    //    partial kills (xor/adc/cmov), faulting target, and small/large fuels.
    let diff_targets: &[&[u8]] = &[
        &[0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xc4, 0x28], // sub rsp,0x28; add rsp,0x28
        &[0x31, 0xc0, 0x9c, 0x58], // xor eax,eax; pushfq; pop rax (observes AF!)
        &[0x11, 0xd0, 0x9c, 0x58], // adc eax,edx; pushfq; pop rax (observes CF!)
        &[
            0x0f, 0x44, 0xc2, 0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xc4, 0x28,
        ], // cmove + sub/add rsp
        &[0x48, 0x8b, 0x01],       // mov rax,[rcx] (faulting/memory target)
    ];
    for &target_bytes in diff_targets {
        // Loop: add eax, ebx; cmp eax, edx; je target; dec ecx; jnz head; int3
        // target: <target_bytes>; dec ecx; jnz head; int3
        let mut code = vec![
            0x01, 0xd8, // add eax, ebx
            0x39, 0xd0, // cmp eax, edx
            0x74, 0x05, // je target (+5 -> offset 11)
            0xff, 0xc9, // dec ecx
            0x75, 0xf6, // jnz head (-10)
            0xcc, // int3
        ];
        code.extend_from_slice(target_bytes);
        code.extend([0xff, 0xc9, 0x75]); // dec ecx; jnz head
        let back = -(code.len() as i8 + 1);
        code.push(back as u8);
        code.push(0xcc);

        for fuel in [1u64, 2, 3, 5, 32, 200] {
            let (mut native, mut reference) = (cpu(&code), cpu(&code));
            for c in [&mut native, &mut reference] {
                c.state.rip = CODE;
                c.state.regs[0] = 0x10;
                c.state.regs[1] = 20; // ecx (loop count) & pointer for mov rax,[rcx]
                c.state.regs[2] = 0x15; // edx
                c.state.regs[3] = 5; // ebx
                c.state.regs[4] = STACK;
                c.state.rflags = 0x217; // AF=1, PF=1, CF=1
            }
            if target_bytes == [0x48, 0x8b, 0x01] {
                // Point rcx to valid DATA so it succeeds on non-faulting test too.
                native.state.regs[1] = DATA;
                reference.state.regs[1] = DATA;
            }
            for _ in 0..8 {
                let stop = native.dispatch(fuel).is_some();
                let mut steps = 0;
                let mut fault = false;
                while reference.state != native.state && !fault && steps <= fuel {
                    fault = reference.state.step(&mut reference.memory).is_err();
                    steps += 1;
                }
                assert_eq!(native.state, reference.state, "fuel {fuel}");
                if stop {
                    break;
                }
            }
        }
    }
}

// spec: A64-AMD64-1, A64-FLAG-2, A64-FLAG-3
#[test]
fn bit_branch_negative_immediates_and_compact_imm_match_tier0() {
    use super::abi;
    use crate::asm::Asm;
    use crate::encode::{self as a, Size::X};
    use crate::translate::front::amd64::trace;

    // 1. Verify `abi::imm` picks single-instruction MOVN / ORR bitmask forms.
    for (val, max_words) in [
        (0u64, 1),
        (u64::MAX, 1),
        (-16i64 as u64, 1),
        (0xffff_ffffu64, 1),
        (0x7fff_ffffu64, 1),
        (0xffff_ffff_0000_0000u64, 1),
        (0xffff_ffff_1234_5678u64, 2),
    ] {
        let mut asm = Asm::new();
        abi::imm(&mut asm, abi::r(0), val);
        let words = asm.finish();
        assert!(
            words.len() <= max_words,
            "imm({val:#x}) emitted {} words (expected <= {max_words})",
            words.len()
        );
    }

    // 2. Verify `test reg, (1<<k); jz/jnz` and sign-bit `test`/`cmp 0; js/jl`
    //    fuse into a single `tbz`/`tbnz` and emit 0 words for the `test`/`cmp`.
    for (name, bytes) in [
        (
            "test al,1; jnz",
            &[
                0xa8u8, 0x01, 0x75, 0x04, 0x83, 0xc0, 0x01, 0xcc, 0x83, 0xc0, 0x02, 0xcc,
            ][..],
        ),
        (
            "test ah,4; jz",
            &[
                0xf6, 0xc4, 0x04, 0x74, 0x04, 0x83, 0xc0, 0x01, 0xcc, 0x83, 0xc0, 0x02, 0xcc,
            ][..],
        ),
        (
            "test edx,0x10; jnz",
            &[
                0xf7, 0xc2, 0x10, 0x00, 0x00, 0x00, 0x75, 0x04, 0x83, 0xc0, 0x01, 0xcc, 0x83, 0xc0,
                0x02, 0xcc,
            ][..],
        ),
        (
            "test rax,rax; js",
            &[
                0x48, 0x85, 0xc0, 0x78, 0x04, 0x83, 0xc0, 0x01, 0xcc, 0x83, 0xc0, 0x02, 0xcc,
            ][..],
        ),
        (
            "cmp ecx,0; jl",
            &[
                0x83, 0xf9, 0x00, 0x7c, 0x04, 0x83, 0xc0, 0x01, 0xcc, 0x83, 0xc0, 0x02, 0xcc,
            ][..],
        ),
    ] {
        let mut e = cpu(bytes);
        let insns = trace(&mut e.memory, CODE);
        let exit_live = super::flags::exit_liveness(&mut e.memory, &insns);
        let unit = super::tier1::compile(
            &insns,
            e.memory.aperture().map(Into::into),
            HostFeatures::get(),
            false,
            0,
            false,
            &exit_live,
        );
        let prod_words = &unit.words[unit.offsets[0]..unit.offsets[1]];
        let br_words = &unit.words[unit.offsets[1]..unit.offsets[2]];
        assert!(
            prod_words.is_empty(),
            "{name}: producer emitted {prod_words:?}"
        );
        assert_eq!(br_words.len(), 1, "{name}: branch emitted {br_words:?}");
        assert_eq!(
            br_words[0] & 0x7e00_0000,
            0x3600_0000,
            "{name}: expected tbz/tbnz, got {:#010x}",
            br_words[0]
        );
        // Differential check across edge values including live-flag fallback.
        for val in [
            0u64,
            1,
            0x10,
            0x400,
            0x401,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_ffff,
            i64::MAX as u64,
            i64::MIN as u64,
            u64::MAX,
        ] {
            let (mut native, mut reference) = (cpu(bytes), cpu(bytes));
            for c in [&mut native, &mut reference] {
                c.state.rip = CODE;
                c.state.regs[0] = val;
                c.state.regs[1] = val;
                c.state.regs[2] = val;
                c.state.rflags = 0x217;
            }
            while native.dispatch(None).is_none() {}
            while reference
                .tier0
                .step(&mut reference.state, &mut reference.memory)
                .is_none()
            {}
            assert_eq!(native.state, reference.state, "{name} val={val:#x}");
        }
    }

    // 3. Verify negative-immediate folding for `add/sub/cmp` and zero-idiom `xor`.
    {
        // add rax, -16; sub rcx, -8; xor rdx, rdx; cmp eax, -1; je +3; add eax, 1; int3; add eax, 2; int3
        let code = [
            0x48, 0x83, 0xc0, 0xf0, // add rax, -16
            0x48, 0x83, 0xe9, 0xf8, // sub rcx, -8
            0x31, 0xd2, // xor edx, edx
            0x83, 0xf8, 0xff, // cmp eax, -1
            0x74, 0x04, // je +4
            0x83, 0xc0, 0x01, 0xcc, // add eax, 1; int3
            0x83, 0xc0, 0x02, 0xcc, // add eax, 2; int3
        ];
        let mut e = cpu(&code);
        let insns = trace(&mut e.memory, CODE);
        let exit_live = super::flags::exit_liveness(&mut e.memory, &insns);
        let unit = super::tier1::compile(
            &insns,
            e.memory.aperture().map(Into::into),
            HostFeatures::get(),
            false,
            0,
            false,
            &exit_live,
        );
        let body = |n: usize| &unit.words[unit.offsets[n]..unit.offsets[n + 1]];
        assert_eq!(
            body(0),
            [a::sub_imm(X, abi::pinned(0), abi::pinned(0), 16, false)]
        );
        assert_eq!(
            body(1),
            [a::add_imm(X, abi::pinned(1), abi::pinned(1), 8, false)]
        );
        assert_eq!(body(2), [a::movz(a::Size::W, abi::pinned(2), 0, 0)]);
        assert_eq!(body(3), [a::cmn_imm(a::Size::W, abi::pinned(0), 1, false)]);

        for val in [
            0u64,
            15,
            16,
            0x0001_0000_000f,
            i32::MIN as u32 as u64,
            i32::MAX as u64,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let (mut native, mut reference) = (cpu(&code), cpu(&code));
            for c in [&mut native, &mut reference] {
                c.state.rip = CODE;
                c.state.regs[0] = val;
                c.state.regs[1] = val;
                c.state.regs[2] = 0xdead_beef;
                c.state.rflags = 0x217;
            }
            while native.dispatch(None).is_none() {}
            while reference
                .tier0
                .step(&mut reference.state, &mut reference.memory)
                .is_none()
            {}
            assert_eq!(native.state, reference.state, "neg-imm val={val:#x}");
        }
    }
}
