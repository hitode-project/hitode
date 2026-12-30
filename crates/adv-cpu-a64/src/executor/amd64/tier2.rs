//! A loop has one backedge and no interior joins. Charge a whole iteration
//! before entering it, so a budget exit cannot observe a fused pair or
//! eliminated flags between consecutive non-faulting operations.
use super::{
    abi::{EA, PTR, RSP, r},
    fp,
    lower::Lower,
    tier1::{Proof, stack_delta},
};
use crate::{
    encode::{self as a, Index, Size::X},
    translate::front::amd64::{Instruction, K, M, R, gpr, written_gprs},
};

pub(super) const HOT: u8 = 8;

pub(super) fn candidate(insns: &[Instruction]) -> bool {
    let Some((last, body)) = insns.split_last() else {
        return false;
    };
    (last.is_jcc_short_or_near() || last.mnemonic() == M::Jmp)
        && last.near_branch_target() == insns[0].ip()
        && !body.iter().any(Instruction::is_jcc_short_or_near)
        && body.iter().try_fold(0, |delta, i| stack_delta(i, delta)) == Some(0)
}

fn stack_operand(i: &Instruction) -> bool {
    i.memory_base() == R::RSP
        && i.memory_index() == R::None
        && !matches!(i.memory_segment(), R::FS | R::GS)
}

fn pairable(i: &Instruction, next: &Instruction) -> bool {
    let store = i.op0_kind() == K::Memory;
    [i, next].iter().all(|op| {
        op.mnemonic() == M::Mov
            && stack_operand(op)
            && if store {
                op.op0_kind() == K::Memory && op.op1_register().is_gpr64()
            } else {
                op.op1_kind() == K::Memory
                    && op.op0_register().is_gpr64()
                    && op.op0_register() != R::RSP
            }
    }) && next.memory_displacement64() == i.memory_displacement64().wrapping_add(8)
}

pub(super) struct Step {
    pub dead_flags: bool,
    pub pair: bool,
    pub stack_offset: Option<i64>,
}

pub(super) fn prepare(l: &mut Lower<'_>, insns: &[Instruction], proof: &mut Proof) -> Vec<Step> {
    let written = written_gprs(insns);
    let invariant = |r: R| !r.is_gpr() || !written[r.full_register().number()];
    let mut sp = 0;
    let mut steps = Vec::with_capacity(insns.len());
    let mut needs_fp = false;
    for (n, i) in insns.iter().enumerate() {
        let next = insns.get(n + 1);
        let stack_offset = stack_operand(i).then(|| sp + i.memory_displacement64() as i64);
        let pair = next.is_some_and(|next| pairable(i, next));
        let dead_flags = matches!(
            i.mnemonic(),
            M::Add | M::Sub | M::And | M::Or | M::Xor | M::Test | M::Cmp | M::Inc | M::Dec
        ) && next.is_some_and(|next| {
            matches!(next.mnemonic(), M::Add | M::Sub | M::Cmp) && next.op1_kind() != K::Memory
        });
        if !proof.elide[n]
            && i.mnemonic() != M::Lea
            && i.op_kinds().any(|k| k == K::Memory)
            && invariant(i.memory_base())
            && invariant(i.memory_index())
            && l.window.is_some()
        {
            let bytes = i.memory_size().size() as u32;
            if bytes > 0 && !l.proven(i, bytes) {
                l.address(i);
                l.guard(bytes, false, false);
                proof.elide[n] = true;
            }
        }
        if i.op0_register().is_xmm() || i.op1_register().is_xmm() {
            needs_fp = true
        }
        steps.push(Step {
            dead_flags,
            pair,
            stack_offset,
        });
        sp = stack_delta(i, sp).unwrap();
    }
    if steps.iter().any(|s| s.stack_offset.is_some()) {
        l.a.emit(a::mov(X, r(15), RSP));
    }
    if needs_fp {
        fp::preheader(&mut l.a);
        l.fp_armed = true;
    }
    steps
}

pub(super) fn pair(l: &mut Lower<'_>, i: &Instruction, next: &Instruction) {
    let store = i.op0_kind() == K::Memory;
    l.address(i);
    // Reject every crossing, including loads. One host fault then always
    // restarts at the first RIP and a checked replay commits in guest order.
    l.guard(16, true, false);
    if store {
        l.read(gpr(i.op1_register()), r(0));
        l.read(gpr(next.op1_register()), r(1));
        l.access(a::stp(X, Index::Offset, r(0), r(1), PTR, 0), 16);
    } else {
        l.access(a::ldp(X, Index::Offset, r(0), r(1), PTR, 0), 16);
        l.write(gpr(i.op0_register()), r(0));
        l.write(gpr(next.op0_register()), r(1));
    }
}

pub(super) fn folded_address(l: &mut Lower<'_>, delta: i64) {
    if delta.unsigned_abs() <= 4095 {
        let emit = if delta < 0 { a::sub_imm } else { a::add_imm };
        l.a.emit(emit(X, EA, r(15), delta.unsigned_abs() as u32, false));
    } else {
        super::abi::imm(&mut l.a, r(6), delta as u64);
        l.a.emit(a::add(X, EA, r(15), r(6), a::Shift::Lsl, 0));
    }
}
