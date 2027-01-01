//! A loop has one backedge and balanced forward joins. Charge a whole iteration
//! before entering it, so a budget exit cannot observe a fused pair or
//! eliminated flags between consecutive non-faulting operations.
use super::{
    abi::{PTR, r},
    lower::Lower,
    tier1::{Proof, stack_delta},
};
use crate::{
    encode::{self as a, Index, Size::X},
    policy::tier1::LOOP_LIMIT,
    translate::front::amd64::{Instruction, K, M, R, gpr, trace_until},
};

#[cfg(test)]
pub(super) use crate::policy::amd64::HOT;

/// Only an observed backedge pays for decoding across cold trace boundaries.
/// Use a single decoder walk so forward joins survive those boundaries and
/// instruction-specific stops still end the path.
pub(super) fn recover(
    memory: &mut adv_cpu_core::amd64::SparseMemory,
    head: u64,
    latch: u64,
) -> Option<Vec<Instruction>> {
    let insns = trace_until(memory, head, LOOP_LIMIT, latch);
    (insns.last()?.ip() == latch && candidate(&insns)).then_some(insns)
}

pub(super) fn candidate(insns: &[Instruction]) -> bool {
    let Some((last, body)) = insns.split_last() else {
        return false;
    };
    (last.is_jcc_short_or_near() || last.mnemonic() == M::Jmp && last.op0_kind() == K::NearBranch64)
        && last.near_branch_target() == insns[0].ip()
        && balanced_joins(insns)
        && body.iter().try_fold(0, |delta, i| stack_delta(i, delta)) == Some(0)
}

pub fn balanced_joins(insns: &[Instruction]) -> bool {
    insns.iter().enumerate().all(|(n, i)| {
        if !i.is_jcc_short_or_near() && i.mnemonic() != M::Jmp {
            return true;
        }
        let Some(to) = insns.iter().position(|j| j.ip() == i.near_branch_target()) else {
            return true;
        };
        to <= n
            || insns[n + 1..to]
                .iter()
                .try_fold(0, |d, k| stack_delta(k, d))
                == Some(0)
    })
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

pub(super) fn prepare(
    l: &mut Lower<'_>,
    insns: &[Instruction],
    proof: &mut Proof,
    checked: bool,
    written: u16,
) -> Vec<bool> {
    let invariant = |r: R| !r.is_gpr() || written & (1 << gpr(r).index) == 0;

    let mut pairs = Vec::with_capacity(insns.len());

    for (n, i) in insns.iter().enumerate() {
        let next = insns.get(n + 1);
        let pair = proof.elide[n]
            && next.is_some_and(|next| {
                pairable(i, next)
                    && !insns.iter().any(|j| {
                        (j.is_jcc_short_or_near() || j.mnemonic() == M::Jmp)
                            && j.near_branch_target() == next.ip()
                    })
            });
        if !checked
            && !proof.elide[n]
            && !matches!(
                i.mnemonic(),
                M::Lea | M::Bt | M::Bts | M::Btr | M::Btc | M::Push | M::Pop
            )
            && i.op_kinds().any(|k| k == K::Memory)
            && invariant(i.memory_base())
            && invariant(i.memory_index())
            && l.window.is_some()
        {
            let bytes = i.memory_size().size() as u32;
            if bytes > 0 && !l.proven(i, bytes) {
                l.address(i);
                l.inside(super::abi::EA, l.slow);
                proof.elide[n] = true;
            }
        }

        pairs.push(pair);
    }

    pairs
}

pub(super) fn pair(
    l: &mut Lower<'_>,
    i: &Instruction,
    next: &Instruction,
    done: crate::asm::Label,
) {
    let store = i.op0_kind() == K::Memory;
    l.address(i);

    if store {
        l.read(gpr(i.op1_register()), r(0));
        l.read(gpr(next.op1_register()), r(1));
        l.pair_access(
            a::stp(X, Index::Offset, r(0), r(1), PTR, 0),
            r(0),
            true,
            done,
        );
    } else {
        l.pair_access(
            a::ldp(X, Index::Offset, r(0), r(1), PTR, 0),
            super::abi::pinned(gpr(i.op0_register()).index),
            false,
            done,
        );
        l.write(gpr(i.op0_register()), r(0));
        l.write(gpr(next.op0_register()), r(1));
    }
}
