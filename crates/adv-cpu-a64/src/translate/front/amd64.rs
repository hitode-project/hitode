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

pub(crate) const TRACE: usize = 32;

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
    let mut rip = start;
    let mut insns = Vec::new();
    for _ in 0..limit {
        // Page dependencies cover a single ascending interval, even when
        // the final instruction ends at the top of the address space.
        if rip < start || rip > last {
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
        memory.watch_code(rip, i.len());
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

/// Track full-register clobbers (including implicit writes) separately
/// from definite dword definitions. Intersect facts at forward joins.
/// Return the clobbers of each instruction and the facts in front of it.
pub(crate) fn gpr_facts(insns: &[Instruction]) -> (Vec<u16>, Vec<u16>) {
    use iced_x86::{InstructionInfoFactory, OpAccess};
    let mut written = vec![0; insns.len()];
    let mut zero = 0;
    let mut before = vec![u16::MAX; insns.len()];
    let mut factory = InstructionInfoFactory::new();
    for (n, i) in insns.iter().enumerate() {
        zero &= before[n];
        before[n] = zero;
        let info = factory.info(i);
        for used in info.used_registers() {
            if used.register().is_gpr()
                && matches!(
                    used.access(),
                    OpAccess::Write
                        | OpAccess::CondWrite
                        | OpAccess::ReadWrite
                        | OpAccess::ReadCondWrite
                )
            {
                let bit = 1 << gpr(used.register()).index;
                written[n] |= bit;
                zero &= !bit;
            }
        }
        for op in 0..i.op_count() {
            let r = i.op_register(op);
            if i.op_kind(op) == K::Register
                && r.is_gpr32()
                && !matches!(i.mnemonic(), M::Bsf | M::Bsr)
                && matches!(info.op_access(op), OpAccess::Write | OpAccess::ReadWrite)
            {
                zero |= 1 << gpr(r).index;
            }
        }
        if (i.is_jcc_short_or_near() || i.mnemonic() == M::Jmp)
            && let Some(to) = insns
                .iter()
                .position(|j| j.ip() == i.near_branch_target() && j.ip() > i.ip())
        {
            before[to] &= zero;
        }
    }
    (written, before)
}
