//! The instructions of a strip before its values have registers.

use super::{FpOp, Stream, Type, Value, sums};
use crate::encode::{Arr, Logic, Narrowing, Permute, Same, ShiftImm};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Unary {
    Not,
    Shift(ShiftImm, Arr, u32),
    Narrow(Narrowing, Arr),
    FpNeg(bool),
    FpAbs(bool),
    FpToInt(bool, u8),
    IntToFp32,
    Int32ToFp64,
    Widen2sTo2d,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Binary {
    Same(Same, Arr),
    Logic(Logic),
    UnsignedGt(Arr),
    Table,
    Permute(Permute, Arr),
    Fp(FpOp, bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Memory {
    pub stream: Stream,
    pub count: usize,
}

#[derive(PartialEq, Eq)]
pub(super) enum OpCode {
    Load(Memory),
    Store(Memory),
    Broadcast(Value),
    /// What a register that changes holds before the strip.
    Current(Value),
    /// The bytes of a vector.
    Lanes(u128),
    /// This many bytes over and over, where the read of this iteration is.
    Before(Stream, u32, u32),
    /// The bytes of one vector that another selects.
    Select,
    /// The last bytes of one vector, then the first of another.
    Slide(u32),
    BroadcastExactF32(Value),
    ScalarInvariant(Value, bool),
    ScalarConstant(u64),
    Constant(u128),
    Unary(Unary),
    Binary(Binary),
    FpMulElem {
        double: bool,
    },
    FpFma {
        sub: bool,
        double: bool,
    },
    ReduceAdd {
        double: bool,
    },
    CheckNormal {
        double: bool,
        strict_min_exp: bool,
    },
    CheckMulUnderflow {
        double: bool,
        div: bool,
    },
    CheckIntRange {
        double: bool,
        rounding: u8,
    },
    Blend,
    /// What every lane retires.
    Charge(i32),
    /// The sum of what each lane retires.
    ChargeLanes,
    ClassTest(u8),
    LaneStore(Stream, u32),
    /// The rest runs only if a lane stores: those of ones in a mask, or the
    /// others.
    AnyStores {
        ones: bool,
    },
    /// The store of a value in the lanes that store.
    Guarded,
    /// The low bits of a register from the last lane that stores.
    Retain(Value, u32),
    /// The low bits of a register from the last lane of ones in a mask, or
    /// of zeros.
    RetainLast(Value, u32, bool),
    /// Combines all lanes with the low bits of a register.
    Reduce {
        param: Value,
        bits: u32,
        xor: bool,
        negated: bool,
        turn: sums::Turn,
    },
    /// Sets the low bits of a register to the lane of the last iteration.
    Last(Value, u32),
    Publish(Value, u32, Type),
    Update(Value, u32, u32),
    Debit(i32),
}

pub(super) struct Inst {
    pub op: OpCode,
    pub inputs: Vec<usize>,
    pub outputs: Vec<usize>,
}
