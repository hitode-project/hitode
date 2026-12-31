//! The AMD64 front end of the optimizer against the reference interpreter,
//! on random encodings. The interpreter retires as many instructions as the
//! form did, and the states and the memories must be equal.
use super::Amd64Executor;
use super::ssa_tests::{DATA, Native, Random, bytes, data, run_leased};
use crate::translate::front::amd64::{
    Instruction, K as OpKind, M as Mnemonic, R as Register, decode,
};
use crate::translate::opt::{back::amd64::Leave, front::amd64, ir::Func, verify::verify};
use adv_cpu_core::amd64::{Amd64State, Prot, SparseMemory};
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
        assert_eq!(&state, expected, "{what}\nfrom {from:x?}");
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
        let Some(f) = amd64::straight(&[i]) else {
            continue;
        };
        built += 1;
        let what = format!("{:?} {:02x?}", i.code(), &code[..i.len()]);
        let mut expected = from.clone();
        fuzz.step(&code[..i.len()], &mut expected);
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
                // Both ways would lead to the same instruction.
                || i.is_jcc_short_or_near() && i.near_branch_target() == i.next_ip()
                || !left && !accessible(&i, &now)
                || !i.is_jcc_short_or_near() && amd64::straight(&[i]).is_none()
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
        let f = amd64::straight(&insns).expect("every instruction has a lowering");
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

/// The form of the instructions `bytes` encode.
fn form(bytes: &[u8]) -> Option<Func> {
    let mut insns: Vec<Instruction> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        insns.push(decode(&bytes[at..], CODE + at as u64));
        at += insns.last().unwrap().len();
    }
    amd64::straight(&insns)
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
    assert!(amd64::straight(&[]).is_none());
}
