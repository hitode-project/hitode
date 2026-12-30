//! Backward flag demand on the superblock's forward edges. A fault, an
//! unknown successor or a fuel stop observes the complete incoming image.
//! Undefined bits are preserved by the reference CPU, so never kill them.
use super::{
    abi::{self, imm, r},
    lower::Lower,
};
use crate::translate::front::amd64::RflagsBits as F;
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::Lsl,
        Size::{W, X},
    },
    translate::front::amd64::{ConditionCode as C, Instruction, K, M, gpr, width},
};

const ALL: u32 = F::ZF | F::SF | F::OF | F::CF | F::PF | F::AF;

pub(super) fn immediate(value: u64) -> Option<(u32, bool)> {
    if value < 4096 {
        Some((value as u32, false))
    } else if value & 4095 == 0 && value < 1 << 24 {
        Some(((value >> 12) as u32, true))
    } else {
        None
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Demand {
    pub dead: bool,
    pub condition: Option<Cond>,
    pub zero_branch: bool,
    pub taken: bool,
    pub fallthrough: bool,
}

fn nzcv(op: M, cc: C) -> Option<Cond> {
    let sub = matches!(op, M::Sub | M::Cmp);
    let carry = if sub { Cond::Lo } else { Cond::Hs };
    Some(match cc {
        C::e => Cond::Eq,
        C::ne => Cond::Ne,
        C::s => Cond::Mi,
        C::ns => Cond::Pl,
        C::o => Cond::Vs,
        C::no => Cond::Vc,
        C::l => Cond::Lt,
        C::ge => Cond::Ge,
        C::le => Cond::Le,
        C::g => Cond::Gt,
        C::b if !matches!(op, M::Inc | M::Dec) => carry,
        C::ae if !matches!(op, M::Inc | M::Dec) => carry.invert(),
        C::be if sub => Cond::Ls,
        C::a if sub => Cond::Hi,
        _ => return None,
    })
}

fn definitions(i: &Instruction) -> u32 {
    match i.mnemonic() {
        M::Add | M::Adc | M::Sub | M::Sbb | M::Cmp | M::Neg | M::Popcnt => ALL,
        M::And | M::Or | M::Xor | M::Test => ALL & !F::AF,
        M::Inc | M::Dec => ALL & !F::CF,
        _ => 0,
    }
}

pub(super) fn analyze(insns: &[Instruction], optimize: bool) -> Vec<Demand> {
    let mut plan = vec![Demand::default(); insns.len()];
    let mut live = vec![ALL; insns.len() + 1];
    let mut target = vec![None; insns.len()];
    for (n, i) in insns.iter().enumerate().rev() {
        let mut out = live[n + 1];
        if i.is_jcc_short_or_near() || i.mnemonic() == M::Jmp {
            target[n] = insns.iter().position(|j| j.ip() == i.near_branch_target());
            let taken = target[n].map_or(ALL, |to| live[to]);
            out = if i.mnemonic() == M::Jmp {
                taken
            } else {
                out | taken
            };
        }
        let defs = definitions(i);
        let writes_memory =
            i.op0_kind() == K::Memory && !matches!(i.mnemonic(), M::Cmp | M::Test | M::Lea);
        plan[n].dead = defs != 0 && !writes_memory && out & defs == 0;
        let may_stop = i.op_kinds().any(|k| k == K::Memory) && i.mnemonic() != M::Lea
            || i.is_string_instruction()
            || matches!(
                i.mnemonic(),
                M::Push
                    | M::Pop
                    | M::Call
                    | M::Ret
                    | M::Leave
                    | M::Pushf
                    | M::Popf
                    | M::Pushfq
                    | M::Popfq
                    | M::Div
                    | M::Idiv
            )
            || adv_cpu_core::amd64::SimdValue::decode(i).is_some();
        live[n] = if may_stop {
            ALL
        } else {
            (out & !defs) | (i.rflags_read() & ALL)
        };
    }
    for (n, pair) in insns.windows(2).enumerate() {
        let (i, j) = (&pair[0], &pair[1]);
        if !matches!(
            i.mnemonic(),
            M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Test | M::Cmp | M::Or | M::Xor
        ) || width(i) < 32
            || i.op0_kind() != K::Register
            || i.op1_kind() == K::Memory
            || j.op_kinds().any(|k| k == K::Memory)
            || target.contains(&Some(n + 1))
        {
            continue;
        }
        let Some(c) = nzcv(i.mnemonic(), j.condition_code()) else {
            continue;
        };
        let defs = definitions(i);
        let fallthrough = live[n + 2] & defs != 0;
        if !j.is_jcc_short_or_near() && fallthrough {
            // A live-out image may re-read both producer operands after
            // the select. Do not overwrite one of them before recovery.
            let dst = j.op0_register().full_register();
            if dst == i.op0_register().full_register() || dst == i.op1_register().full_register() {
                continue;
            }
        }
        let taken = j.is_jcc_short_or_near()
            && target[n + 1].is_none_or(|to| (to <= n && !optimize) || live[to] & defs != 0);
        let zero_branch = j.is_jcc_short_or_near()
            && !taken
            && matches!(c, Cond::Eq | Cond::Ne)
            && match i.mnemonic() {
                M::Dec => true,
                M::Test => i.op1_register() == i.op0_register(),
                M::Sub | M::Cmp if i.op1_kind() != K::Register => {
                    i.immediate(1) == u64::from(i.mnemonic() == M::Sub)
                }
                _ => false,
            };
        plan[n + 1] = Demand {
            condition: Some(c),
            zero_branch,
            taken,
            fallthrough,
            ..Demand::default()
        };
    }
    plan
}

impl Lower<'_> {
    /// Emit the producer in its architectural destination. Only an edge
    /// needing all six bits will reconstruct the original operands.
    pub fn fast_alu(&mut self, i: &Instruction, set: bool, save: bool) {
        let op = i.mnemonic();
        let size = if width(i) == 64 { X } else { W };
        let x = abi::pinned(gpr(i.op0_register()).index);
        let compare = matches!(op, M::Cmp | M::Test);
        if compare && !set {
            return;
        }
        let z = if compare { Reg::ZR } else { x };
        if save && !compare {
            self.a.emit(a::mov(size, r(0), x));
        }
        let sub = matches!(op, M::Sub | M::Dec | M::Cmp);
        let value = if matches!(op, M::Inc | M::Dec) {
            Some(1)
        } else if i.op1_kind() != K::Register {
            Some(i.immediate(1))
        } else {
            None
        };
        if matches!(op, M::Add | M::Sub | M::Cmp | M::Inc | M::Dec)
            && let Some((v, shift)) = value.and_then(immediate)
        {
            let f = match (sub, set) {
                (true, true) => a::subs_imm,
                (false, true) => a::adds_imm,
                (true, false) => a::sub_imm,
                _ => a::add_imm,
            };
            self.a.emit(f(size, z, x, v, shift));
            return;
        }
        let y = if let Some(v) = value {
            imm(&mut self.a, r(1), v);
            r(1)
        } else {
            abi::pinned(gpr(i.op1_register()).index)
        };
        let f = match op {
            M::And | M::Test if set => a::ands,
            M::And => a::and,
            M::Or => a::orr,
            M::Xor => a::eor,
            _ if sub && set => a::subs,
            _ if sub => a::sub,
            _ if set => a::adds,
            _ => a::add,
        };
        self.a.emit(f(size, z, x, y, Lsl, 0));
        if set && matches!(op, M::Or | M::Xor) {
            self.a.emit(a::ands(size, Reg::ZR, z, z, Lsl, 0));
        }
    }

    pub fn materialize(&mut self, i: &Instruction, zero_branch: bool) {
        self.dead_flags = false;
        if matches!(i.mnemonic(), M::Cmp | M::Test) {
            self.read(gpr(i.op0_register()), r(0));
        } else if zero_branch {
            // SUB/DEC kept no saved operand on the hot edge.
            let size = if width(i) == 64 { X } else { W };
            self.a.emit(a::add_imm(
                size,
                r(0),
                abi::pinned(gpr(i.op0_register()).index),
                1,
                false,
            ));
        }
        if matches!(i.mnemonic(), M::Inc | M::Dec) {
            imm(&mut self.a, r(1), 1);
        } else if i.op1_kind() == K::Register && i.op1_register() == i.op0_register() {
            self.a.emit(a::mov(X, r(1), r(0)));
        } else {
            self.source(i, 1, r(1));
        }
        self.alu(i.mnemonic(), width(i));
    }
}
