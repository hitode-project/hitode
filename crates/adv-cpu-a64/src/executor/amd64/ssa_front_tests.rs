//! The AMD64 front end of the optimizer against the reference interpreter,
//! on random encodings. The interpreter retires as many instructions as the
//! form did, and the states and the memories must be equal.
use super::ssa_tests::{DATA, Native, Random, bytes, data, run_leased};
use super::{Amd64Executor, ssa};
use crate::translate::front::amd64::{
    ConditionCode, Instruction, K as OpKind, M as Mnemonic, R as Register, decode,
};
use crate::translate::opt::{
    back::amd64::Leave,
    front::amd64::{self, admission::Entry64},
    ir::{BlockData, Func, Op},
    verify::verify,
};
use adv_cpu_core::amd64::{Access, Amd64State, Prot, SparseMemory};
use std::collections::BTreeMap;

/// Guest code, close enough to the data for a relative displacement.
const CODE: u64 = DATA.end + 0x1_0000;

/// One- and two-byte opcodes with a lowering, as first and last opcode. A
/// repeated range is drawn more often.
const ONE: &[(u8, u8)] = &[
    (0x00, 0x05),
    (0x08, 0x0d),
    (0x10, 0x15),
    (0x18, 0x1d),
    (0x20, 0x25),
    (0x28, 0x2d),
    (0x30, 0x35),
    (0x38, 0x3d),
    (0x50, 0x5f),
    (0x63, 0x63),
    (0x68, 0x6b),
    (0x80, 0x81),
    (0x83, 0x8b),
    (0x8d, 0x8d),
    (0x90, 0x99),
    (0xa8, 0xa9),
    (0xb0, 0xbf),
    (0xc0, 0xc1),
    (0xc6, 0xc7),
    (0xd0, 0xd3),
    (0xf6, 0xf7),
    (0xf6, 0xf7),
    (0xf6, 0xf7),
    (0xfe, 0xff),
    (0xfe, 0xff),
    (0xfe, 0xff),
    (0xfe, 0xff),
];
const TWO: &[(u8, u8)] = &[
    (0x1f, 0x1f),
    (0x40, 0x4f),
    (0x40, 0x4f),
    (0x90, 0x9f),
    (0xa3, 0xa3),
    (0xaf, 0xaf),
    (0xb6, 0xb7),
    (0xba, 0xba),
    (0xbe, 0xbf),
    (0xc8, 0xcf),
];

/// A random encoding, which may have no meaning.
fn encoding(r: &mut Random) -> [u8; 24] {
    let mut out = [0; 24];
    let mut n = 0;
    let mut put = |byte| {
        out[n] = byte;
        n += 1;
    };
    if r.below(8) == 0 {
        put([0x64, 0x65][r.below(2)]);
    }
    if r.below(8) == 0 {
        put(0x67);
    }
    if r.below(3) == 0 {
        put(0x66);
    }
    if r.below(3) != 0 {
        put(0x40 | r.below(16) as u8);
    }
    let table = if r.below(3) == 0 {
        put(0x0f);
        TWO
    } else {
        ONE
    };
    let (first, last) = table[r.below(table.len())];
    put(first + r.below(usize::from(last - first) + 1) as u8);
    for _ in 0..12 {
        put(r.next() as u8);
    }
    out
}

fn memory_operand(i: &Instruction) -> Option<u32> {
    let accesses = !matches!(i.mnemonic(), Mnemonic::Lea | Mnemonic::Nop);
    (0..i.op_count()).find(|&n| accesses && i.op_kind(n) == OpKind::Memory)
}

fn linear(i: &Instruction, state: &Amd64State) -> Option<u64> {
    let n = memory_operand(i)?;
    i.virtual_address(n, 0, |reg, _, _| {
        Some(match reg {
            Register::FS => state.fs_base,
            Register::GS => state.gs_base,
            reg if reg.is_gpr() => state.regs[reg.full_register().number()],
            _ => 0,
        })
    })
}

/// Whether every byte the instruction accesses is data.
fn accessible(i: &Instruction, state: &Amd64State) -> bool {
    let inside = |at: u64| DATA.contains(&at) && DATA.contains(&at.wrapping_add(7));
    let stack = match i.mnemonic() {
        Mnemonic::Push => inside(state.regs[4].wrapping_sub(8)),
        Mnemonic::Pop => inside(state.regs[4]),
        _ => true,
    };
    stack && linear(i, state).is_none_or(inside)
}

fn state(r: &mut Random) -> Amd64State {
    let mut state = Amd64State::new(CODE);
    state.rflags = 0x202 | r.next() & 0x8d5;
    state.regs = std::array::from_fn(|_| r.value());
    state.xmm = std::array::from_fn(|_| std::array::from_fn(|_| r.next() as u8));
    state.regs[4] = DATA.start + 0x8000 + r.below(0x1000) as u64;
    state
}

struct Fuzz {
    native: Native,
    memory: SparseMemory,
    oracle: Amd64Executor,
}

impl Fuzz {
    fn new(r: &mut Random) -> Self {
        let memory = data(r);
        let mut other = SparseMemory::new(32);
        for (at, len, prot) in [
            (DATA.start, DATA.end - DATA.start, Prot::RW),
            (CODE, 0x1000, Prot::RWX),
        ] {
            other.map_zeroed(at, len, prot.into()).unwrap();
        }
        other.write(DATA.start, &bytes(&memory)).unwrap();
        Self {
            native: Native::new(),
            memory,
            oracle: Amd64Executor::new(other),
        }
    }

    fn step(&mut self, code: &[u8], state: &mut Amd64State) {
        self.oracle.memory.write(state.rip, code).unwrap();
        let stop = self.oracle.tier0.step(state, &mut self.oracle.memory);
        assert_eq!(stop, None, "{code:02x?}");
    }

    /// Runs the form from `from` and compares it with the reference, which
    /// has already run to `expected`.
    fn check(
        &mut self,
        f: &Func,
        from: &Amd64State,
        expected: &Amd64State,
        count: u64,
        what: &str,
    ) {
        assert_eq!(verify(f), Ok(()), "{what}");
        let root = self.native.place(f);
        let mut state = from.clone();
        let fuel = 1000;
        let left = run_leased(root, &mut self.memory, &mut state, fuel);
        assert_eq!(left, (Leave::Exit, count), "{what}");
        same(&state, expected, from, f, what);
    }

    fn compare_memory(&self, what: &str) {
        let mut other = vec![0; (DATA.end - DATA.start) as usize];
        self.oracle.memory.read(DATA.start, &mut other).unwrap();
        let at = bytes(&self.memory)
            .iter()
            .zip(&other)
            .position(|(a, b)| a != b);
        assert_eq!(at, None, "{what}");
    }
}

/// Compares the parts that these forms change, and then the rest.
fn same(state: &Amd64State, expected: &Amd64State, from: &Amd64State, f: &Func, what: &str) {
    let parts = |s: &Amd64State| (s.rip, s.rflags, s.regs);
    let context = || format!("{what}\nfrom {:x?}\n{f:?}", parts(from));
    assert_eq!(parts(state), parts(expected), "{}", context());
    assert!(state == expected, "{}", context());
}

/// Moves the operand of a random instruction into the data.
fn aim(r: &mut Random, code: &mut [u8], state: &mut Amd64State) {
    let i = decode(code, CODE);
    let Some(from) = linear(&i, state) else {
        return;
    };
    let to = DATA.start + 0x100 + r.below(0x7000) as u64;
    let by = to.wrapping_sub(from);
    match i.memory_segment() {
        Register::FS => state.fs_base = state.fs_base.wrapping_add(by),
        Register::GS => state.gs_base = state.gs_base.wrapping_add(by),
        _ if i.is_ip_rel_memory_operand() => {
            let old = (i.memory_displacement64().wrapping_sub(i.next_ip()) as u32).to_le_bytes();
            let at = code.windows(4).position(|bytes| bytes == old).unwrap();
            let disp = to.wrapping_sub(i.next_ip()) as u32;
            code[at..at + 4].copy_from_slice(&disp.to_le_bytes());
        }
        _ if i.memory_base().is_gpr64() => {
            let base = &mut state.regs[i.memory_base().number()];
            *base = base.wrapping_add(by);
        }
        _ => {}
    }
}

// spec: A64-OPT-3, A64-FLAG-3
#[test]
fn random_encodings_match_the_reference() {
    let mut r = Random(0x5eed_0006);
    let mut fuzz = Fuzz::new(&mut r);
    let mut seen: BTreeMap<(String, u32, bool), u32> = BTreeMap::new();
    let mut built = 0;
    while built < 16_000 {
        let mut code = encoding(&mut r);
        let mut from = state(&mut r);
        aim(&mut r, &mut code, &mut from);
        let i = decode(&code, CODE);
        if i.is_invalid() || !accessible(&i, &from) {
            continue;
        }
        let Some(f) = amd64::build(&[i]) else {
            continue;
        };
        built += 1;
        let what = format!("{:?} {:02x?}", i.code(), &code[..i.len()]);
        let mut expected = from.clone();
        fuzz.step(&code[..i.len()], &mut expected);
        // Storing twice needs the first result in memory again.
        let stores = i.op0_kind() == OpKind::Memory || i.mnemonic() == Mnemonic::Push;
        let f = match r.below(3) {
            _ if !stores => {
                fuzz.check(&f, &from, &expected, 1, &what);
                amd64::optimized(&[i], true).expect("a lowering")
            }
            0 => f,
            n => amd64::optimized(&[i], n == 1).expect("a lowering"),
        };
        fuzz.check(&f, &from, &expected, 1, &what);
        if built % 64 == 0 || i.op0_kind() == OpKind::Memory {
            fuzz.compare_memory(&what);
        }
        let width = if i.op0_kind() == OpKind::Register {
            i.op0_register().size() as u32
        } else {
            i.memory_size().size() as u32
        };
        let memory = memory_operand(&i).is_some();
        *seen
            .entry((format!("{:?}", i.mnemonic()), width, memory))
            .or_default() += 1;
    }
    let mut missing = Vec::new();
    let mut need = |names: &str, widths: &[u32], memory: &[bool]| {
        for name in names.split(' ') {
            for &width in widths {
                for &memory in memory {
                    if !seen.contains_key(&(name.to_string(), width, memory)) {
                        missing.push((name.to_string(), width, memory));
                    }
                }
            }
        }
    };
    let both = [false, true];
    need(
        "Mov Add Sub And Or Xor Adc Sbb Cmp Test Inc Dec Neg Not Shl Shr Sar Mul Imul",
        &[1, 2, 4, 8],
        &both,
    );
    need("Movzx Movsx", &[2, 4, 8], &both);
    need("Movsxd", &[8], &both);
    need("Rol Ror Bt", &[4, 8], &both);
    need("Sete Setg Setb Setp", &[1], &both);
    need("Cmove Cmovg Cmovb Cmovs", &[2, 4, 8], &both);
    need("Lea Bswap", &[4, 8], &[false]);
    need("Push", &[8], &both);
    need("Pop Xchg", &[8], &[false]);
    assert_eq!(missing, []);
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn random_traces_leave_where_the_reference_does() {
    let mut r = Random(0x5eed_0061);
    let mut fuzz = Fuzz::new(&mut r);
    let (mut taken, mut whole, mut stores) = (0, 0, 0);
    for _ in 0..1500 {
        let mut from = state(&mut r);
        for reg in [0, 3, 5, 6, 9, 13, 14] {
            from.regs[reg] = DATA.start + 0x4000 + r.below(0x8000) as u64;
        }
        from.fs_base = DATA.start + 0x4000;
        let len = 1 + r.below(14);
        let mut now = from.clone();
        let mut insns: Vec<Instruction> = Vec::new();
        let mut count = 0;
        let mut left = false;
        while insns.len() < len {
            let ip = insns.last().map_or(CODE, |i| i.next_ip());
            let mut code = encoding(&mut r);
            if r.below(6) == 0 {
                code[0] = 0x70 | r.below(16) as u8;
            }
            let i = decode(&code, ip);
            if i.is_invalid()
                || left && memory_operand(&i).is_some()
                // The other test has loops and joins.
                || i.is_jcc_short_or_near()
                    && (CODE..CODE + 0x100).contains(&i.near_branch_target())
                || !left && !accessible(&i, &now)
                || !i.is_jcc_short_or_near() && amd64::build(&[i]).is_none()
            {
                continue;
            }
            insns.push(i);
            if left {
                continue;
            }
            stores += u32::from(i.op0_kind() == OpKind::Memory);
            count += 1;
            fuzz.step(&code[..i.len()], &mut now);
            left = now.rip != i.next_ip();
        }
        let what: Vec<String> = insns.iter().map(|i| format!("{:?}", i.code())).collect();
        let what = what.join("; ");
        let f = match r.below(3) {
            0 => amd64::build(&insns),
            n => amd64::optimized(&insns, n == 1),
        };
        let f = f.expect("every instruction has a lowering");
        fuzz.check(&f, &from, &now, count, &what);
        fuzz.compare_memory(&what);
        taken += u32::from(left);
        whole += u32::from(!left);
    }
    assert!(
        taken > 200 && whole > 200 && stores > 200,
        "{taken} {whole} {stores}"
    );
}

/// Where the reference leaves a loop, how, and what the form charged: each
/// iteration costs the whole trace, less what follows an exit. Nothing if an
/// access leaves the data or a fault ends the run.
fn iterate(
    fuzz: &mut Fuzz,
    insns: &[Instruction],
    from: &Amd64State,
    fuel: u64,
) -> Option<(Leave, u64, Amd64State)> {
    let count = insns.len() as u64;
    let mut state = from.clone();
    let mut charged = 0;
    loop {
        if fuel - charged < count {
            return Some((Leave::Fuel, charged, state));
        }
        charged += count;
        let mut n = 0;
        loop {
            if !accessible(&insns[n], &state) {
                return None;
            }
            let stop = fuzz.oracle.tier0.step(&mut state, &mut fuzz.oracle.memory);
            assert_eq!(stop, None);
            if n + 1 == insns.len() && state.rip == CODE {
                break;
            }
            match (n + 1..insns.len()).find(|&k| insns[k].ip() == state.rip) {
                Some(k) => n = k,
                None => return Some((Leave::Exit, charged - (count - n as u64 - 1), state)),
            }
        }
    }
}

/// A random loop: straight code, side exits, arms that join, and a branch
/// back. Its bytes start at `CODE`.
fn random_loop(r: &mut Random) -> (Vec<u8>, Vec<Instruction>) {
    let len = 2 + r.below(12);
    let mut parts: Vec<Vec<u8>> = Vec::new();
    // The part each forward branch goes to.
    let mut joins: Vec<(usize, usize)> = Vec::new();
    while parts.len() < len {
        let n = parts.len();
        if n + 2 < len && r.below(5) == 0 {
            if r.below(8) != 0 {
                // cmp or test of two registers
                let op = [0x39, 0x85][r.below(2)];
                parts.push(vec![0x48, op, 0xc0 | r.below(64) as u8]);
            }
            let n = parts.len();
            parts.push(vec![0x70 | r.below(16) as u8, 0x60]);
            if r.below(4) != 0 {
                joins.push((n, n + 1 + r.below(len - n)));
            }
            continue;
        }
        // The arm before a join may jump over the other one.
        if n + 1 < len && r.below(3) == 0 && joins.iter().any(|&(_, to)| to == n + 1) {
            parts.push(vec![0xeb, 0]);
            joins.push((n, n + 1 + r.below(len - n)));
            continue;
        }
        let code = encoding(r);
        let i = decode(&code, CODE);
        let stack = matches!(i.mnemonic(), Mnemonic::Push | Mnemonic::Pop);
        let reads = !matches!(i.condition_code(), ConditionCode::None)
            || matches!(i.mnemonic(), Mnemonic::Adc | Mnemonic::Sbb);
        if !i.is_invalid() && !stack && (!reads || r.below(8) == 0) && amd64::build(&[i]).is_some()
        {
            parts.push(code[..i.len()].to_vec());
        }
    }
    // dec ecx, or a condition that the body leaves.
    if r.below(4) != 0 {
        parts.push(vec![0xff, 0xc9]);
        parts.push(vec![0x75, 0]);
    } else {
        parts.push(vec![0x70 | r.below(16) as u8, 0]);
    }
    let mut at = vec![0];
    for part in &parts {
        at.push(at.last().unwrap() + part.len());
    }
    joins.push((parts.len() - 1, 0));
    for (n, to) in joins {
        let end = parts[n].len() - 1;
        parts[n][end] = (at[to] as i64 - at[n + 1] as i64) as u8;
    }
    let bytes = parts.concat();
    let insns = (0..parts.len())
        .map(|n| decode(&bytes[at[n]..], CODE + at[n] as u64))
        .collect();
    (bytes, insns)
}

// spec: A64-OPT-3, A64-OPT-6, A64-FLAG-3
#[test]
fn random_loops_charge_and_leave_as_the_reference() {
    let mut r = Random(0x5eed_0007);
    let mut fuzz = Fuzz::new(&mut r);
    let mut seen = BTreeMap::new();
    let mut run = 0;
    while run < 2000 {
        let (code, insns) = random_loop(&mut r);
        let mut from = state(&mut r);
        for reg in [0, 3, 5, 6, 7, 9, 13, 14] {
            from.regs[reg] = DATA.start + 0x4000 + r.below(0x8000) as u64;
        }
        from.fs_base = DATA.start + 0x4000;
        from.regs[1] = 1 + r.below(12) as u64;
        let count = insns.len() as u64;
        let fuel = match r.below(3) {
            0 => r.below(40) as u64,
            _ => count * 40 + r.below(9) as u64,
        };
        let before = bytes(&fuzz.memory);
        fuzz.oracle.memory.write(CODE, &code).unwrap();
        let Some((leave, charged, expected)) = iterate(&mut fuzz, &insns, &from, fuel) else {
            fuzz.oracle.memory.write(DATA.start, &before).unwrap();
            continue;
        };
        let what: Vec<String> = insns.iter().map(|i| format!("{:?}", i.code())).collect();
        let what = format!("{what:?} {code:02x?}");
        let leased = r.below(4) != 0;
        let Some(f) = amd64::optimized(&insns, leased) else {
            // A condition may join two producers.
            fuzz.oracle.memory.write(DATA.start, &before).unwrap();
            *seen.entry("refused").or_insert(0) += 1;
            continue;
        };
        run += 1;
        let root = fuzz.native.place(&f);
        let mut state = from.clone();
        let left = run_leased(root, &mut fuzz.memory, &mut state, fuel);
        assert_eq!(left, (leave, charged), "{what}\n{f:?}");
        same(&state, &expected, &from, &f, &what);
        fuzz.compare_memory(&what);
        for (name, hit) in [
            ("fuel", leave == Leave::Fuel),
            ("exit", leave == Leave::Exit),
            ("again", charged > 2 * count),
            (
                "side",
                state.rip != CODE && state.rip != insns.last().unwrap().next_ip(),
            ),
            (
                "joined",
                f.blocks.iter().filter(|b| b.head.is_some()).count() > 3,
            ),
            (
                "tagged",
                f.records.iter().any(|r| !r.flag_groups.is_empty()),
            ),
            ("stored", bytes(&fuzz.memory) != before),
        ] {
            *seen.entry(name).or_insert(0) += u32::from(hit);
        }
    }
    for name in [
        "fuel", "exit", "again", "side", "joined", "tagged", "stored",
    ] {
        assert!(seen[name] > 40, "{name}: {seen:?}");
    }
    assert!(seen["refused"] < run, "{seen:?}");
}

// spec: A64-FLAG-3
#[test]
fn long_shifts_define_the_carry_of_a_loop() {
    let mut r = Random(0x5eed_0071);
    let mut fuzz = Fuzz::new(&mut r);
    for shift in [
        // shl rax, 32; shr rax, 40; sar rax, 32
        &[0x48, 0xc1, 0xe0, 32][..],
        &[0x48, 0xc1, 0xe8, 40],
        &[0x48, 0xc1, 0xf8, 32],
        // shl al, 20; shr ax, 17; sar al, 9
        &[0xc0, 0xe0, 20],
        &[0x66, 0xc1, 0xe8, 17],
        &[0xc0, 0xf8, 9],
    ] {
        // Two producers of the carry join before the shift, and DEC keeps it.
        // cmp rax, rbx; jb +3; add rsi, rsi; `shift`; dec ecx; jnz
        let join = &[0x48, 0x39, 0xd8, 0x72, 3, 0x48, 0x01, 0xf6];
        let mut code = [join, shift, &[0xff, 0xc9, 0x75, 0]].concat();
        let end = code.len() - 1;
        code[end] = (code.len() as u8).wrapping_neg();
        let insns = decoded(&code);
        let root = fuzz.native.place(&amd64::optimized(&insns, true).unwrap());
        fuzz.oracle.memory.write(CODE, &code).unwrap();
        for fuel in 0..64 {
            let mut state = state(&mut r);
            state.regs[1] = 1 + r.below(12) as u64;
            let (leave, charged, expected) =
                iterate(&mut fuzz, &insns, &state, fuel).expect("no access");
            let left = run_leased(root, &mut fuzz.memory, &mut state, fuel);
            assert_eq!(left, (leave, charged), "{shift:02x?}");
            assert_eq!(state, expected, "{shift:02x?}");
        }
    }
}

pub(super) fn decoded(bytes: &[u8]) -> Vec<Instruction> {
    let mut insns: Vec<Instruction> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        insns.push(decode(&bytes[at..], CODE + at as u64));
        at += insns.last().unwrap().len();
    }
    insns
}

/// An instruction of a stack-heavy loop: it addresses the frame, a stream
/// that a counter indexes, or a pointer that a constant advances.
pub(super) fn typical(r: &mut Random) -> Vec<u8> {
    let reg = (r.below(4) as u8) << 3;
    let wide = [0x40, 0x48][r.below(2)];
    let op = [0x8b, 0x89, 0x03, 0x01, 0x33, 0x3b, 0x8a, 0x88][r.below(8)];
    let slot = 4 * r.below(10) as u8 + r.below(8) as u8 / 7;
    match r.below(12) {
        // [rsp + slot]
        0..4 => vec![wide, op, 0x44 | reg, 0x24, slot],
        // [rbp - 64 + slot], in the same frame
        4 => vec![wide, op, 0x45 | reg, slot.wrapping_sub(64)],
        // [rsi + rcx * 4], [r8]
        5 => vec![wide, op, 0x04 | reg, 0x8e],
        6 => vec![wide | 1, op, reg],
        // [rdi + 8], which nothing moves
        7 => vec![wide, op, 0x47 | reg, 8],
        // add r8, step
        8 => vec![0x49, 0x83, 0xc0, [4, 8, 0xf8, 0][r.below(4)]],
        // inc or add of a slot
        9 => vec![wide, 0xff, 0x44, 0x24, slot],
        10 => vec![wide, 0x83, 0x44, 0x24, slot, 5],
        // push rax; pop rdx
        _ => vec![0x50, 0x5a],
    }
}

// spec: A64-OPT-3, A64-MEM-14
#[test]
fn admitted_loops_stay_in_their_grants() {
    let mut r = Random(0x5eed_0008);
    let mut fuzz = Fuzz::new(&mut r);
    let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
    let mut run = 0;
    while run < 2000 {
        let mut code = Vec::new();
        for _ in 0..1 + r.below(8) {
            code.extend(typical(&mut r));
            if r.below(10) == 0 {
                // cmp eax, edx; jb to a place in the loop or out of it
                code.extend([0x39, 0xd0, 0x72, [3, 0x70][r.below(2)]]);
            }
        }
        // add or sub of the counter; cmp ecx, ebx or a flag of the step
        match r.below(5) {
            0 => code.extend([0xff, 0xc9, 0x75, 0]),
            1 => code.extend([0x48, 0xff, 0xc9, 0x75, 0]),
            2 => code.extend([0xff, 0xc1, 0x39, 0xd9, 0x7c, 0]),
            3 => code.extend([0x48, 0x83, 0xc1, 1, 0x48, 0x39, 0xd9, 0x72, 0]),
            _ => code.extend([0x83, 0xe9, 2, 0x83, 0xf9, 3, 0x7f, 0]),
        }
        let end = code.len() - 1;
        code[end] = (code.len() as u8).wrapping_neg();
        let insns = decoded(&code);
        let mut from = state(&mut r);
        from.regs[1] = 1 + r.below(20) as u64;
        from.regs[3] = 20 + r.below(20) as u64;
        from.regs[4] = DATA.start + 0x8000 + 8 * r.below(64) as u64;
        from.regs[5] = from.regs[4] + 64;
        for reg in [6, 7, 8] {
            from.regs[reg] = DATA.start + 0x4000 + 4 * r.below(0x1000) as u64;
        }
        if r.below(6) == 0 {
            from.regs[7] = from.regs[4].wrapping_add(8 * r.below(4) as u64);
        }
        let Some(form) = amd64::leased(&insns, 64) else {
            *seen.entry("opaque").or_default() += 1;
            continue;
        };
        let count = insns.len() as u64;
        let what = format!("{code:02x?}");
        let read = |at, width: u8| {
            let mut value = [0; 8];
            let to = &mut value[..usize::from(width)];
            fuzz.memory.read(at, to).ok()?;
            Some(u64::from_le_bytes(value))
        };
        let entry = Entry64 {
            regs: &from.regs,
            fs_base: 0,
            gs_base: 0,
            window: DATA,
            read: &read,
        };
        let Some(slice) = form.admission.admit(&entry, 50 * count, u64::MAX) else {
            *seen.entry("refused").or_default() += 1;
            continue;
        };
        run += 1;
        assert_eq!(slice.fuel, slice.trips * count);
        fuzz.oracle.memory.write(CODE, &code).unwrap();
        let (leave, charged, expected) =
            iterate(&mut fuzz, &insns, &from, slice.fuel).expect("the data is granted");
        // The loop's own condition ends exactly the iterations it counts.
        let ends = form.admission.counted() && slice.trips < 50;
        assert!(!ends || leave == Leave::Exit, "{what}\n{from:x?}");
        let root = fuzz.native.place(&form.func);
        let mut state = from.clone();
        let grants: Vec<_> = (slice.grants.iter())
            .map(|(range, write)| {
                let access = if *write { Access::Write } else { Access::Read };
                (range.clone(), access)
            })
            .collect();
        // SAFETY: admission computed the grants from this state.
        let left = unsafe { ssa::run(root, &mut fuzz.memory, &mut state, &grants, slice.fuel) };
        let left = left.map(|(leave, left)| (leave, slice.fuel - left));
        assert_eq!(left, Some((leave, charged)), "{what}\n{:?}", form.func);
        same(&state, &expected, &from, &form.func, &what);
        fuzz.compare_memory(&what);
        let blocks = &form.func.blocks;
        let accesses = |b: &BlockData| {
            let ops = b.insts.iter();
            ops.filter(|(_, op)| matches!(op, Op::Load { .. } | Op::Store { .. }))
                .count()
        };
        for (name, hit) in [
            (
                "loop accesses",
                blocks[1..].iter().any(|b| accesses(b) != 0),
            ),
            (
                "no loop access",
                blocks[1..].iter().all(|b| accesses(b) == 0),
            ),
            (
                "cells",
                form.func.records.iter().any(|r| !r.frame.is_empty()),
            ),
            ("counted", form.admission.counted()),
            ("again", slice.trips > 2),
            ("whole", leave == Leave::Exit && charged == slice.fuel),
        ] {
            *seen.entry(name).or_default() += u32::from(hit);
        }
    }
    for (name, least) in [
        ("loop accesses", 500),
        ("no loop access", 200),
        ("cells", 1000),
        ("counted", 1200),
        ("again", 1000),
        ("whole", 500),
        ("refused", 40),
    ] {
        assert!(seen[name] >= least, "{name}: {seen:?}");
    }
    assert!(seen["opaque"] < run, "{seen:?}");
}

/// The form of the instructions `bytes` encode.
fn form(bytes: &[u8]) -> Option<Func> {
    amd64::build(&decoded(bytes))
}

// spec: A64-OPT-6
#[test]
fn untouched_state_stays_in_the_owner() {
    // add rax, rcx; mov [rdi], r9
    let f = form(&[0x48, 0x01, 0xc8, 0x4c, 0x89, 0x0f]).unwrap();
    assert_eq!(f.kept, 0xffff_fffe);
    // Writing a register's entry value back changes nothing.
    // mov rax, rax; xchg rcx, rcx
    let f = form(&[0x48, 0x89, 0xc0, 0x48, 0x87, 0xc9]).unwrap();
    assert_eq!(f.kept, u32::MAX);
}

// spec: A64-OPT-3
#[test]
fn instructions_without_a_lowering_reject_the_form() {
    for bytes in [
        // lock add [rax], ecx
        &[0xf0, 0x01, 0x08][..],
        // xchg [rax], ecx, which is locked without the prefix
        &[0x87, 0x08],
        // bt [rax], ecx, which selects a dword
        &[0x0f, 0xa3, 0x08],
        // rol al, cl
        &[0xd2, 0xc0],
        // div rcx
        &[0x48, 0xf7, 0xf1],
        // pause
        &[0xf3, 0x90],
        // mfence
        &[0x0f, 0xae, 0xf0],
        // mov eax, fs
        &[0x8c, 0xe0],
        // call rax
        &[0xff, 0xd0],
        // cpuid
        &[0x0f, 0xa2],
    ] {
        assert!(form(bytes).is_none(), "{bytes:02x?}");
        assert!(form(&[&[0x90], bytes].concat()).is_none(), "{bytes:02x?}");
    }
    assert!(amd64::build(&[]).is_none());
}
