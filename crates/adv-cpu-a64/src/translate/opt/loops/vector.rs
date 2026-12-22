//! Replace the integer or floating-point data path of a loop with a vector of
//! guest iterations. Compute only the low bits that stores or sums observe.
//! The original scalar iteration following the batch region establishes the
//! architectural state. A strip leaves exact only the registers that some
//! iterations do not set, and those that add up a value from each.
//!
//! `values` and `flow` find what a loop does, with `ops` for the operations and
//! `sums` for what depends on earlier iterations. `build` orders a strip as
//! `code`, whose lanes come from `integer` and `float`. `allocate` and `emit`
//! turn that into a `program`. `conditional`, `guarded` and `dot` are other
//! shapes of batch.

use super::{
    Access, Address, BatchBody, BatchEmitter, Block, Cc, Defs, End, FlagKind, FmaOp, FpOp, FpUnary,
    Func, IntOp, IntUnary, Loop, LoopKernel, Op, Plan, SINGLE_A, SINGLE_B, SINGLE_C, SINGLE_EXACT,
    SINGLE_RESULT, Stream, Target, Type, Value, VecOp, VecUnary,
};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use crate::encode::*;

mod allocate;
mod build;
mod code;
mod conditional;
mod dot;
mod emit;
mod float;
mod flow;
mod guarded;
mod integer;
mod ops;
mod program;
mod sums;
mod values;
use allocate::AllocatedCode;
use build::Builder;
use code::{Binary, Inst, Memory, OpCode, Unary};
use conditional::Path as ClassPath;
use flow::{Cost, Paths, Tree};
use integer::Mask;
use ops::{Integer, PackedUnary, packed_binary};
use program::{ADDRESS, Program, SCALAR, Step, Transfer};
use values::{Known, MASKED, Values};

/// The iterations that a case of a strip replaces.
pub(in crate::translate::opt) enum Work {
    Paths([ClassPath; 2]),
    /// How many iterations avoid `BatchBody::through` and how many do not.
    Stores([u32; 2]),
}

pub(in crate::translate::opt) struct Vector;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Scalar(u8),
    Packed(u8),
    /// 4-wide binary32 independent floating-point vector strip (`A64-TR-9`).
    Float32,
    /// 2-wide binary64 independent floating-point vector strip (`A64-TR-9`).
    Float64,
}

impl Shape {
    fn lanes(self) -> u8 {
        match self {
            Self::Scalar(width) => 16 / width,
            Self::Packed(_) | Self::Float64 => 2,
            Self::Float32 => 4,
        }
    }

    fn arr(self) -> Arr {
        match self {
            Self::Scalar(width) => Arr::new(width.trailing_zeros(), true),
            Self::Packed(_) | Self::Float64 => Arr::D2,
            Self::Float32 => Arr::S4,
        }
    }

    fn integers(self) -> Arr {
        if self == Self::Packed(8) {
            Arr::S4
        } else {
            self.arr()
        }
    }

    fn is_float(self) -> bool {
        matches!(self, Self::Float32 | Self::Float64)
    }

    fn repeat(self) -> bool {
        self == Self::Packed(16)
    }
}

impl LoopKernel for Vector {
    fn recognize(&self, func: &Func, loop_: &Loop) -> Option<Plan> {
        let defs = Defs::new(func);
        if loop_.trip.again == Cc::e {
            return None;
        }
        let groups = loop_.groups();
        let has_write = loop_.streams.iter().any(|s| s.write());
        if has_write
            && func.resident
            && loop_.streams.iter().any(|s| s.write() && s.width == 8)
            && let Some(plan) = conditional::recognize(func, loop_, &defs, &groups)
        {
            return Some(plan);
        }
        let fits = |group: &[(usize, Stream)]| {
            // Full vectors use the twelve allocator slots directly. Narrower
            // columns need an interleaved transfer, which takes at most four.
            let limit = if group[0].1.width == 16 { 12 } else { 4 };
            group.len() <= limit
        };
        let whole = |group: &[(usize, Stream)]| {
            let s = group[0].1;
            s.stride == 0 || s.stride.unsigned_abs() == group.len() as u32 * u32::from(s.width)
        };
        if !groups
            .iter()
            .all(|group| whole(group) && (!has_write || fits(group)))
        {
            return None;
        }
        let paths = Paths::new(func, loop_)?;
        if paths.guard.is_some() && !func.resident {
            return None;
        }
        let values = Values::new(func, loop_, &defs, &paths, &groups)?;
        if !has_write
            && values.reduction.is_none()
            && values.sums.is_empty()
            && values.retained.is_empty()
        {
            return None;
        }
        let has_fp = values.reduction.is_some()
            || loop_.blocks.iter().any(|&b| {
                func.blocks[b.0 as usize].insts.iter().any(|&(r, op)| {
                    r.is_some_and(|v| func.ty(v) == Type::F64)
                        || matches!(op, Op::X87Store { .. } | Op::X87Load { .. })
                })
            });
        if !has_fp && let Some(plan) = dot::recognize(&values, &paths, &groups) {
            return Some(plan);
        }
        if !groups.iter().all(|group| fits(group)) {
            return None;
        }
        let width = loop_.streams.iter().map(|s| s.width).max()?;
        let shapes = if has_fp {
            if paths.branches
                || loop_
                    .streams
                    .iter()
                    .any(|s| s.write() && !matches!(s.width, 4 | 8))
            {
                return None;
            }
            if let Some(red) = values.reduction {
                if red.single {
                    vec![Shape::Float32]
                } else {
                    vec![Shape::Float64]
                }
            } else {
                vec![Shape::Float32, Shape::Float64]
            }
        } else if width >= 8 {
            if paths.branches
                || !matches!(width, 8 | 16)
                || groups
                    .iter()
                    .any(|g| g[0].1.stride != 0 && g[0].1.width != width)
            {
                return None;
            }
            vec![Shape::Packed(width)]
        } else {
            vec![Shape::Scalar(1), Shape::Scalar(2), Shape::Scalar(4)]
        };
        for shape in shapes {
            if matches!(shape, Shape::Scalar(w) if w < width) {
                continue;
            }
            if !values.echoes.is_empty() && shape != Shape::Scalar(width) {
                break;
            }
            let mut builder = Builder::new(&values, shape);
            if let Some(allocated) = builder.build(&groups) {
                let mut inputs: Vec<Value> = builder
                    .insts
                    .iter()
                    .filter_map(|i| match i.op {
                        OpCode::Broadcast(v)
                        | OpCode::Current(v)
                        | OpCode::BroadcastExactF32(v)
                        | OpCode::ScalarInvariant(v, _) => Some(v),
                        _ => None,
                    })
                    .collect();
                if let Some(red) = values.reduction {
                    inputs.push(red.param);
                }
                let program = Program {
                    shape,
                    backwards: values.backwards(),
                    preheader: allocated.preheader,
                    code: allocated.body,
                    unroll2: allocated.unroll2,
                    epilogue: allocated.epilogue,
                };
                let exclusive = paths.guard.as_ref().map(|guard| guard.stream);
                let echoes = values.echoes.values().map(|echo| echo.groups).collect();
                let body: Box<dyn BatchBody> = match (allocated.stored, paths.guard) {
                    (Some(stored), Some(guard)) => Box::new(guarded::Body {
                        program,
                        guard,
                        stored,
                    }),
                    _ => Box::new(program),
                };
                return Some(Plan {
                    name: "V",
                    lanes: shape.lanes(),
                    inputs,
                    arm_pairs: false,
                    exclusive,
                    echoes,
                    body,
                });
            }
        }
        None
    }
}

fn low_mask(width: u8) -> u32 {
    u32::MAX >> (32 - u32::from(width) * 8)
}
