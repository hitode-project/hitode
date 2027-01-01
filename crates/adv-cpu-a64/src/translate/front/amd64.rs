//! Long-mode superblocks have one guarded entry, forward joins and side exits.
use adv_cpu_core::amd64::{SparseMemory, check_target};
pub(crate) use iced_x86::{
    Code, ConditionCode, FlowControl, Instruction, Mnemonic as M, OpKind as K, Register as R,
    RflagsBits,
};
use iced_x86::{Decoder, DecoderOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gpr {
    pub index: usize,
    pub bits: u32,
    pub shift: u32,
}

pub(crate) fn gpr(reg: R) -> Gpr {
    Gpr {
        index: reg.full_register().number(),
        bits: reg.size() as u32 * 8,
        shift: if matches!(reg, R::AH | R::BH | R::CH | R::DH) {
            8
        } else {
            0
        },
    }
}

pub(crate) fn addr32(i: &Instruction) -> bool {
    i.memory_base().is_gpr32()
        || i.memory_index().is_gpr32()
        || i.memory_base() == R::EIP
        || (i.memory_base() == R::None && i.memory_index() == R::None && i.memory_displ_size() == 4)
}

pub(crate) fn width(i: &Instruction) -> u32 {
    if i.op0_kind() == K::Memory {
        i.memory_size().size() as u32 * 8
    } else {
        i.op0_register().size() as u32 * 8
    }
}

fn supported(i: &Instruction) -> bool {
    if i.is_string_instruction() {
        return matches!(
            i.mnemonic(),
            M::Movsb
                | M::Movsw
                | M::Movsd
                | M::Movsq
                | M::Lodsb
                | M::Lodsw
                | M::Lodsd
                | M::Lodsq
                | M::Cmpsb
                | M::Cmpsw
                | M::Cmpsd
                | M::Cmpsq
                | M::Scasb
                | M::Scasw
                | M::Scasd
                | M::Scasq
                | M::Stosb
                | M::Stosw
                | M::Stosd
                | M::Stosq
        );
    }
    let scalar = (0..i.op_count()).all(|n| match i.op_kind(n) {
        K::Register => i.op_register(n).is_gpr(),
        K::Memory => matches!(i.memory_size().size(), 1 | 2 | 4 | 8),
        k => matches!(
            k,
            K::Immediate8
                | K::Immediate8to16
                | K::Immediate8to32
                | K::Immediate8to64
                | K::Immediate16
                | K::Immediate32
                | K::Immediate32to64
                | K::Immediate64
        ),
    });
    match i.mnemonic() {
        M::Nop
        | M::Endbr64
        | M::Endbr32
        | M::Rdsspd
        | M::Rdsspq
        | M::Pause
        | M::Lfence
        | M::Sfence
        | M::Mfence
        | M::Prefetcht0
        | M::Prefetcht1
        | M::Prefetcht2
        | M::Prefetchnta
        | M::Prefetchw => true,
        M::Cld
        | M::Std
        | M::Stc
        | M::Clc
        | M::Cmc
        | M::Lahf
        | M::Sahf
        | M::Pushf
        | M::Popf
        | M::Pushfq
        | M::Popfq
        | M::Cbw
        | M::Cwde
        | M::Cdqe
        | M::Cwd => true,
        M::Leave => i.code() == Code::Leaveq,
        M::Movsxd => i.code() == Code::Movsxd_r64_rm32,
        M::Movnti
        | M::Movsx
        | M::Movzx
        | M::Neg
        | M::Not
        | M::Bswap
        | M::Bt
        | M::Bts
        | M::Btr
        | M::Btc
        | M::Bsf
        | M::Bsr
        | M::Tzcnt
        | M::Lzcnt
        | M::Popcnt
        | M::Shld
        | M::Shrd => scalar,
        _ if i.condition_code() != ConditionCode::None
            && i.op_count() == 1
            && scalar
            && width(i) == 8 =>
        {
            true
        }
        M::Call | M::Jmp => {
            matches!(i.code(), Code::Call_rm64 | Code::Jmp_rm64)
                || i.op0_kind() == K::NearBranch64 && check_target(i.near_branch_target()).is_ok()
        }
        M::Ret => matches!(i.code(), Code::Retnq | Code::Retnq_imm16),
        M::Push | M::Pop => matches!(
            i.code(),
            Code::Push_r64
                | Code::Pop_r64
                | Code::Push_rm64
                | Code::Pop_rm64
                | Code::Pushq_imm8
                | Code::Pushq_imm32
        ),
        M::Lea => true,
        M::Mov => scalar,
        M::Cmpxchg8b | M::Cmpxchg16b => true,
        M::Xadd | M::Xchg | M::Cmpxchg => scalar && i.op1_kind() == K::Register,
        M::Crc32
        | M::Bextr
        | M::Andn
        | M::Blsi
        | M::Blsmsk
        | M::Blsr
        | M::Rcl
        | M::Rcr
        | M::Shl
        | M::Shr
        | M::Sar
        | M::Rol
        | M::Ror => scalar,
        M::Mul | M::Imul | M::Div | M::Idiv => scalar,
        M::Cqo | M::Cdq => true,
        _ if adv_cpu_core::amd64::SimdValue::decode(i).is_some() => true,
        M::Add
        | M::Adc
        | M::Sub
        | M::Sbb
        | M::And
        | M::Xor
        | M::Or
        | M::Cmp
        | M::Test
        | M::Inc
        | M::Dec => scalar,
        _ if i.is_jcc_short_or_near() => check_target(i.near_branch_target()).is_ok(),
        _ => {
            i.condition_code() != ConditionCode::None
                && i.op_count() == 2
                && scalar
                && i.op0_kind() == K::Register
                && width(i) >= 16
        }
    }
}

#[cfg(test)]
pub(crate) fn decode(bytes: &[u8], ip: u64) -> Instruction {
    Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE).decode()
}

#[cfg(test)]
thread_local! {
    /// Searches for a native unit on this thread.
    pub(crate) static TRACES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) use crate::policy::amd64::TRACE;

pub(crate) fn trace(memory: &mut SparseMemory, start: u64) -> Vec<Instruction> {
    #[cfg(test)]
    TRACES.set(TRACES.get() + 1);
    trace_until(memory, start, TRACE, u64::MAX)
}

pub(crate) fn trace_until(
    memory: &mut SparseMemory,
    start: u64,
    limit: usize,
    last: u64,
) -> Vec<Instruction> {
    let insns = decode_path(memory, start, limit, last);
    watch_path(memory, &insns);
    insns
}

/// The predicted address is only a selection hint. The native CALL still
/// reads and checks its actual operand before writing the guest stack.
pub(crate) fn call_target(
    memory: &SparseMemory,
    state: &adv_cpu_core::amd64::Amd64State,
    insns: &[Instruction],
) -> Option<u64> {
    let (call, body) = insns.split_last()?;
    // The owner observes the entry state, not the state at the CALL. A
    // previously written register is no prediction of its later value.
    let changed = if body.is_empty() {
        0
    } else {
        register_facts(body).0.into_iter().fold(0, |all, w| all | w)
    };
    let input = |reg| {
        let index = gpr(reg).index;
        (changed & (1 << index) == 0).then_some(state.regs[index])
    };
    if call.op0_kind() == K::Register {
        return input(call.op0_register());
    }
    let at = call.virtual_address(0, 0, |reg, _, _| match reg {
        R::FS => Some(state.fs_base),
        R::GS => Some(state.gs_base),
        _ if reg.is_segment_register() => Some(0),
        _ => input(reg),
    })?;
    let mut slot = [0; 8];
    memory.read(at, &mut slot).ok()?;
    Some(u64::from_le_bytes(slot))
}

/// Contiguous runs of fetched bytes, in execution order. A return can
/// resume on a lower page, and a single instruction can cross a page.
pub(crate) fn paths(insns: &[Instruction]) -> impl Iterator<Item = &[Instruction]> {
    insns.chunk_by(|i, j| {
        // Even an adjacent transfer stops decode_path. A jump over the
        // other arm of a forward join still belongs to its original run.
        i.next_ip() == j.ip()
            && !matches!(i.mnemonic(), M::Call | M::Ret)
            && !(i.is_jmp_short_or_near() && i.near_branch_target() == j.ip())
    })
}

/// A selected taken arm becomes the linear successor. The other arm is
/// now the explicit side exit. A prefix ending at the branch keeps its
/// original condition and both original successors.
pub(crate) fn orient_branches(insns: &mut [Instruction]) {
    for n in 1..insns.len() {
        let next = insns[n].ip();
        let i = &mut insns[n - 1];
        if i.is_jcc_short_or_near() && next != i.next_ip() {
            i.negate_condition_code();
            i.set_near_branch64(i.next_ip());
        }
    }
}

/// Each decoded path is contiguous, even when its last byte is u64::MAX.
/// Watch each run separately when joining paths.
pub(crate) fn watch_path(memory: &mut SparseMemory, path: &[Instruction]) {
    if let Some(end) = path.last() {
        let start = path[0].ip();
        memory.watch_code(start, end.next_ip().wrapping_sub(start) as usize);
    }
}

/// Speculative extensions watch only the paths they actually append.
pub(crate) fn decode_path(
    memory: &SparseMemory,
    start: u64,
    limit: usize,
    last: u64,
) -> Vec<Instruction> {
    let mut rip = start;
    let mut insns = Vec::new();
    for _ in 0..limit {
        // Page dependencies cover a single ascending interval, even when
        // the final instruction ends at the top of the address space.
        if rip < start || rip > last || memory.has_instruction_probe(rip) {
            break;
        }
        let Ok(i) = memory.with_executable_bytes(rip, |bytes| {
            Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE).decode()
        }) else {
            break;
        };
        let legacy = !supported(&i);
        if i.is_invalid() || legacy && !adv_cpu_core::amd64::LegacyValue::supports(&i) {
            break;
        }
        if i.is_string_instruction() && !insns.is_empty() {
            break;
        }
        rip = i.next_ip();
        insns.push(i);
        let forward_join = i.mnemonic() == M::Jmp
            && i.op0_kind() == K::NearBranch64
            && i.near_branch_target() > rip
            && insns
                .iter()
                .any(|j| j.is_jcc_short_or_near() && j.near_branch_target() == rip);
        if legacy
            || i.is_string_instruction()
            || matches!(i.mnemonic(), M::Popf | M::Popfq | M::Ldmxcsr)
            || matches!(i.mnemonic(), M::Jmp | M::Call | M::Ret) && !forward_join
            || (i.is_jcc_short_or_near() && i.near_branch_target() <= i.ip())
        {
            break;
        }
    }
    insns
}

/// The general registers that instructions name or use implicitly, by number.
pub(crate) fn registers(insns: &[Instruction]) -> u16 {
    let mut factory = iced_x86::InstructionInfoFactory::new();
    let mut all = 0;
    for i in insns {
        let used = factory.info(i).used_registers().iter();
        for r in used.map(|r| r.register()).filter(|r| r.is_gpr()) {
            all |= 1 << gpr(r).index;
        }
    }
    all
}

/// For each register, bits above the indicated width are known zero.
#[derive(Clone, Copy)]
pub(crate) struct Upper {
    pub gpr: u16,
    single: u16,
    double: u16,
}

impl Upper {
    const fn all(mask: u16) -> Self {
        Self {
            gpr: mask,
            single: mask,
            double: mask,
        }
    }
    fn intersect(&mut self, other: Self) {
        self.gpr &= other.gpr;
        self.single &= other.single;
        self.double &= other.double;
    }

    pub fn scalar(self, reg: R, double: bool) -> bool {
        let mask = if double { self.double } else { self.single };
        mask & (1 << reg.number()) != 0
    }

    fn define(&mut self, i: &Instruction, input: Self) {
        let dst = i.op0_register();
        let src = i.op1_register();
        let bit = 1 << dst.number();
        let memory = i.op1_kind() == K::Memory;
        let width = match i.mnemonic() {
            M::Movd => 4,
            M::Movq => 8,
            M::Movss if memory => 4,
            M::Movsd if memory => 8,
            M::Xorps | M::Xorpd | M::Pxor if src == dst => 4,
            M::Movaps | M::Movapd | M::Movups | M::Movupd | M::Movdqa | M::Movdqu | M::Cvtdq2ps
                if src.is_xmm() =>
            {
                if input.scalar(src, false) {
                    4
                } else if input.scalar(src, true) {
                    8
                } else {
                    return;
                }
            }
            M::Addss | M::Subss | M::Mulss | M::Divss | M::Sqrtss | M::Movss
                if input.scalar(dst, false) =>
            {
                4
            }
            M::Addsd | M::Subsd | M::Mulsd | M::Divsd | M::Sqrtsd | M::Movsd
                if input.scalar(dst, true) =>
            {
                8
            }
            _ => return,
        };
        if width == 4 {
            self.single |= bit;
        }
        self.double |= bit;
    }
}

/// Include implicit clobbers and intersect known upper zeros at forward joins.
pub(crate) fn register_facts(insns: &[Instruction]) -> (Vec<u16>, Vec<Upper>) {
    use iced_x86::{InstructionInfoFactory, OpAccess};
    let mut written = vec![0; insns.len()];
    let mut zero = Upper::all(0);
    let mut before = vec![Upper::all(u16::MAX); insns.len()];
    let mut factory = InstructionInfoFactory::new();
    for (n, i) in insns.iter().enumerate() {
        zero.intersect(before[n]);
        before[n] = zero;
        let info = factory.info(i);
        for used in info.used_registers() {
            if matches!(
                used.access(),
                OpAccess::Write
                    | OpAccess::CondWrite
                    | OpAccess::ReadWrite
                    | OpAccess::ReadCondWrite
            ) {
                let reg = used.register();
                if reg.is_gpr() {
                    let bit = 1 << gpr(reg).index;
                    written[n] |= bit;
                    zero.gpr &= !bit;
                } else if reg.is_xmm() && reg.number() < 16 {
                    let bit = 1 << reg.number();
                    zero.single &= !bit;
                    zero.double &= !bit;
                }
            }
        }
        if i.op0_kind() == K::Register && i.op0_register().is_xmm() {
            zero.define(i, before[n]);
        }
        for op in 0..i.op_count() {
            let r = i.op_register(op);
            if i.op_kind(op) == K::Register
                && r.is_gpr32()
                && !matches!(i.mnemonic(), M::Bsf | M::Bsr)
                && matches!(info.op_access(op), OpAccess::Write | OpAccess::ReadWrite)
            {
                zero.gpr |= 1 << gpr(r).index;
            }
        }
        if (i.is_jcc_short_or_near() || i.mnemonic() == M::Jmp)
            && let Some(to) = insns
                .iter()
                .position(|j| j.ip() == i.near_branch_target())
                .filter(|&to| to > n)
        {
            before[to].intersect(zero);
        }
    }
    (written, before)
}
