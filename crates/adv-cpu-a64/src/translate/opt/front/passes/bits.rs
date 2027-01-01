//! Integer identities under extension, truncation and partial writes.
use super::{IntOp, IntUnary, Op, Type, Value, constant, significant};

/// Whether constant operands of the operation fold with the reference's
/// arithmetic. The shared flag rules are those of 32-bit operands with an AF
/// that logical operations clear, and no condition reads AF.
pub(super) fn folds(op: Op) -> bool {
    !matches!(op, Op::Flags { .. } | Op::Test { .. })
}

/// The value of another type whose bits in `mask` are those of `v`, through
/// the extensions and merges that partial register writes make.
fn strip(defs: &[Option<Op>], types: &[Type], v: Value, mask: u64, want: Type) -> Option<Value> {
    let clear = |v: Value| match defs[v.0 as usize] {
        Some(Op::Int(IntOp::And, _, m)) => constant(defs, m).is_some_and(|m| m as u64 & mask == 0),
        _ => {
            let bits = significant(defs, v, 4);
            bits < 64 && mask & ((1 << bits) - 1) == 0
        }
    };
    let mut at = v;
    let mut found = None;
    loop {
        let next = match defs[at.0 as usize] {
            Some(Op::IntUnary(IntUnary::Low32 | IntUnary::Widen | IntUnary::SignWiden, a))
                if mask <= u64::from(u32::MAX) =>
            {
                a
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend8, a)) if mask <= 0xff => a,
            Some(Op::IntUnary(IntUnary::ZeroExtend16, a)) if mask <= 0xffff => a,
            Some(Op::Int(IntOp::And, a, m))
                if constant(defs, m).is_some_and(|m| mask & !(m as u64) == 0) =>
            {
                a
            }
            Some(Op::Int(IntOp::Or, a, b)) if clear(a) => b,
            Some(Op::Int(IntOp::Or, a, b)) if clear(b) => a,
            _ => return found,
        };
        if types[next.0 as usize] == want {
            found = Some(next);
        }
        at = next;
    }
}

/// An existing value that equals the result.
pub(super) fn same(op: Op, defs: &[Option<Op>], types: &[Type]) -> Option<Value> {
    match op {
        Op::IntUnary(IntUnary::Low32, a) => strip(defs, types, a, u64::from(u32::MAX), Type::I32),
        // A push and a pop return RSP to where it was.
        Op::Int(IntOp::Add | IntOp::Sub, a, _) if types[a.0 as usize] == Type::I64 => {
            let step = |op| match op {
                Op::Int(IntOp::Add, a, n) => Some((a, constant(defs, n)? as u64)),
                Op::Int(IntOp::Sub, a, n) => Some((a, (constant(defs, n)? as u64).wrapping_neg())),
                _ => None,
            };
            let (mut at, mut sum) = step(op)?;
            while sum != 0 {
                let (a, n) = step(defs[at.0 as usize]?)?;
                sum = sum.wrapping_add(n);
                at = a;
            }
            Some(at)
        }
        _ => None,
    }
}

/// The operation on an earlier value with the same relevant bits.
pub(super) fn simplify(op: Op, defs: &[Option<Op>], types: &[Type]) -> Option<Op> {
    match op {
        Op::IntUnary(kind, a) => {
            let mask = match kind {
                IntUnary::ZeroExtend8 | IntUnary::SignExtend8 => 0xff,
                IntUnary::ZeroExtend16 | IntUnary::SignExtend16 => 0xffff,
                _ => return None,
            };
            let a = strip(defs, types, a, mask, Type::I32)?;
            Some(Op::IntUnary(kind, a))
        }
        Op::Int(IntOp::And, a, m) => {
            let mask = constant(defs, m)? as u64;
            let ty = types[a.0 as usize];
            Some(Op::Int(IntOp::And, strip(defs, types, a, mask, ty)?, m))
        }
        _ => None,
    }
}
