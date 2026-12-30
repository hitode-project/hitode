//! A long-mode superblock has one entry, one linear path and side exits.
//! Every taken edge re-enters through the target's entry guards.
use adv_cpu_core::amd64::{SparseMemory, check_target};
pub(crate) use iced_x86::{
    Code, ConditionCode, Instruction, Mnemonic as M, OpKind as K, Register as R,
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
    if i.has_lock_prefix()
        && !matches!(i.mnemonic(), M::Cmpxchg | M::Xchg | M::Xadd | M::Cmpxchg16b)
    {
        return false;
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
        M::Nop | M::Endbr64 => true,
        M::Call | M::Jmp => {
            i.op0_kind() == K::NearBranch64 && check_target(i.near_branch_target()).is_ok()
        }
        M::Ret => matches!(i.code(), Code::Retnq | Code::Retnq_imm16),
        M::Push | M::Pop => matches!(
            i.code(),
            Code::Push_r64 | Code::Pop_r64 | Code::Pushq_imm8 | Code::Pushq_imm32
        ),
        M::Lea => true,
        M::Mov => scalar,
        M::Cmpxchg16b => true,
        M::Xadd | M::Xchg | M::Cmpxchg => {
            scalar && i.op0_kind() == K::Memory && i.op1_kind() == K::Register
        }
        M::Shl | M::Shr | M::Sar | M::Rol | M::Ror => scalar && i.op0_kind() == K::Register,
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
        | M::Dec => scalar && i.op0_kind() == K::Register,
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

pub(crate) fn trace(memory: &mut SparseMemory, start: u64) -> Vec<Instruction> {
    let mut rip = start;
    let mut insns = Vec::new();
    for _ in 0..32 {
        let Ok(i) = memory.with_executable_bytes(rip, |bytes| {
            Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE).decode()
        }) else {
            break;
        };
        if i.is_invalid() || !supported(&i) {
            break;
        }
        memory.watch_code(rip, i.len());
        rip = i.next_ip();
        insns.push(i);
        if matches!(i.mnemonic(), M::Jmp | M::Call | M::Ret)
            || (i.is_jcc_short_or_near() && i.near_branch_target() <= i.ip())
        {
            break;
        }
    }
    insns
}

/// Include implicit writes (MUL, CMPXCHG), conditional definitions and
/// subregister aliases when proving a loop address invariant.
pub(crate) fn written_gprs(insns: &[Instruction]) -> [bool; 16] {
    use iced_x86::{InstructionInfoFactory, OpAccess};
    let mut writes = [false; 16];
    let mut info = InstructionInfoFactory::new();
    for i in insns {
        for used in info.info(i).used_registers() {
            if used.register().is_gpr()
                && matches!(
                    used.access(),
                    OpAccess::Write
                        | OpAccess::CondWrite
                        | OpAccess::ReadWrite
                        | OpAccess::ReadCondWrite
                )
            {
                writes[used.register().full_register().number()] = true;
            }
        }
    }
    writes
}
