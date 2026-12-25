//! Which operations of an iteration a strip can take over. The first part maps
//! an operation to what lanes compute it with, for each path that builds lanes.
//! [`replaces`] is the condition on every operation of the loop, whether or not
//! a lane needs its result.

use super::{
    Binary, Defs, FlagKind, FmaOp, FpUnary, Func, IntOp, IntUnary, Op, Type, Unary, VecOp, VecUnary,
};
use crate::encode::{Arr, Logic, Permute, Same, ShiftImm};

/// An integer operation as independent lanes compute it.
pub(super) enum Integer {
    Logic(Logic),
    /// A lane keeps the low bits of the result, whatever its width.
    Same(Same),
    /// By a constant in `b`.
    Left,
    Right {
        signed: bool,
    },
}

pub(super) fn integer(op: IntOp) -> Option<Integer> {
    Some(match op {
        IntOp::And => Integer::Logic(Logic::And),
        IntOp::Or => Integer::Logic(Logic::Orr),
        IntOp::Xor => Integer::Logic(Logic::Eor),
        IntOp::Add => Integer::Same(Same::Add),
        IntOp::Sub => Integer::Same(Same::Sub),
        IntOp::Mul => Integer::Same(Same::Mul),
        IntOp::Shl => Integer::Left,
        IntOp::Shr => Integer::Right { signed: false },
        IntOp::Sar => Integer::Right { signed: true },
        _ => return None,
    })
}

/// The bytes an operation extends, and whether it copies their sign.
pub(super) fn extension(op: IntUnary) -> Option<(u8, bool)> {
    Some(match op {
        IntUnary::ZeroExtend8 => (1, false),
        IntUnary::ZeroExtend16 => (2, false),
        IntUnary::SignExtend8 => (1, true),
        IntUnary::SignExtend16 => (2, true),
        _ => return None,
    })
}

/// Whether integer lanes compute a unary operation.
pub(super) fn integer_unary(op: IntUnary) -> bool {
    op == IntUnary::Not || extension(op).is_some()
}

/// Whether a multiply-add subtracts the product, if lanes compute it.
pub(super) fn fused(op: FmaOp) -> Option<bool> {
    match op {
        FmaOp::Add => Some(false),
        FmaOp::RevSub => Some(true),
        _ => None,
    }
}

pub(super) fn float_unary(op: FpUnary, double: bool) -> Unary {
    match op {
        FpUnary::Neg => Unary::FpNeg(double),
        FpUnary::Abs => Unary::FpAbs(double),
    }
}

/// An operation on whole vectors of 16 bytes if `full`, or of 8.
pub(super) fn packed_binary(op: VecOp, full: bool) -> Option<Binary> {
    Some(match op {
        VecOp::Unpack(op @ (Permute::Zip1 | Permute::Zip2), log, false) if !full && log < 2 => {
            Binary::Permute(op, Arr::D2)
        }
        VecOp::Pack(_, _, false) if !full => Binary::Permute(Permute::Zip1, Arr::S4),
        VecOp::And(q) if q == full => Binary::Logic(Logic::And),
        VecOp::AndNot(q) if q == full => Binary::Logic(Logic::Bic),
        VecOp::Or(q) if q == full => Binary::Logic(Logic::Orr),
        VecOp::Xor(q) if q == full => Binary::Logic(Logic::Eor),
        VecOp::Same(op, log, q) if q == full => Binary::Same(same_lanes(op, log)?, vectors(log)),
        _ => return None,
    })
}

/// An operation on lanes of up to 32 bits that does not mix them.
pub(super) fn same_lanes(op: Same, log: u8) -> Option<Same> {
    (log <= 2 && !matches!(op, Same::Addp | Same::Sshl | Same::Ushl)).then_some(op)
}

pub(super) fn vectors(log: u8) -> Arr {
    Arr::new(u32::from(log), true)
}

pub(super) enum PackedUnary {
    /// The low 8 bytes.
    Low,
    ShuffleWords(u8),
    Shift(ShiftImm, Arr, u32),
}

pub(super) fn packed_unary(op: VecUnary, full: bool) -> Option<PackedUnary> {
    Some(match op {
        VecUnary::Low64 if !full => PackedUnary::Low,
        VecUnary::Shuffle(1, imm, false) if !full => PackedUnary::ShuffleWords(imm),
        VecUnary::ShiftImm(op, log @ 0..=2, n, q) if q == full => {
            PackedUnary::Shift(op, vectors(log), u32::from(n))
        }
        _ => return None,
    })
}

/// Whether a strip can stand for iterations with this operation. What stores
/// and later iterations need, lanes compute, and that may still fail. The
/// scalar iteration after the strip computes the rest once, so what is left out
/// must have no effect of its own. The strip validates floating point itself.
pub(super) fn replaces(func: &Func, defs: &Defs, op: Op) -> bool {
    match op {
        Op::Int(IntOp::Ror, _, b) => defs.constant(b).is_some(),
        Op::Int(op, _, b) => match integer(op) {
            Some(Integer::Left | Integer::Right { .. }) => defs.constant(b).is_some(),
            other => other.is_some(),
        },
        Op::IntUnary(op, _) => integer_unary(op),
        Op::Vec(op, ..) => [false, true]
            .iter()
            .any(|&q| packed_binary(op, q).is_some()),
        // Only conditional strips compute this one.
        Op::VecUnary(VecUnary::Shuffle(..), _) => false,
        Op::VecUnary(op, _) => [false, true].iter().any(|&q| packed_unary(op, q).is_some()),
        Op::Fma { op, .. } => fused(op).is_some(),
        Op::Bits { to, value } => to != Type::F64 && func.ty(value) != Type::F64,
        Op::Flags { kind, .. } => matches!(
            kind,
            FlagKind::Add
                | FlagKind::AddCarry
                | FlagKind::Sub
                | FlagKind::SubBorrow
                | FlagKind::Increment
                | FlagKind::Decrement
                | FlagKind::Logic
                | FlagKind::Shl
                | FlagKind::Shr
                | FlagKind::Sar
                | FlagKind::Rol
                | FlagKind::Ror
                | FlagKind::MulSigned
        ),
        Op::Load { .. }
        | Op::Store { .. }
        | Op::PageCross { .. }
        | Op::Aligned { .. }
        | Op::FrameDisjoint { .. }
        | Op::Validate
        | Op::FpValidate { .. }
        | Op::Constant(..)
        | Op::Test { .. }
        | Op::Select { .. }
        | Op::X87Load { .. }
        | Op::X87Single(..)
        | Op::Fp(..)
        | Op::FpUnary(..)
        | Op::FromInt(_)
        | Op::X87Store { .. }
        | Op::X87StoreC1 { .. } => true,
        _ => false,
    }
}
