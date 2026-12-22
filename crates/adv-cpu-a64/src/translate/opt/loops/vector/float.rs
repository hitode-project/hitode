//! Floating-point values in lanes, with the checks that exclude what the scalar
//! code would treat differently.

use super::{
    Binary, Builder, FpOp, Op, OpCode, SINGLE_A, SINGLE_B, SINGLE_C, SINGLE_EXACT, SINGLE_RESULT,
    Shape, Type, Unary, Value, ops,
};
use crate::encode::{Arr, ShiftImm};

fn single_proved(proved: u8) -> bool {
    const REQ: u8 = SINGLE_A | SINGLE_B | SINGLE_RESULT;
    proved & SINGLE_EXACT != 0 || proved & REQ == REQ
}

fn single_fma_proved(proved: u8) -> bool {
    const REQ: u8 = SINGLE_A | SINGLE_B | SINGLE_C | SINGLE_RESULT;
    proved & SINGLE_EXACT != 0 || proved & REQ == REQ
}

/// A side of an operation, and what the scalar code proved about it.
#[derive(Clone, Copy)]
struct Operand {
    value: Value,
    normal: bool,
    exact_f32: bool,
}

impl Builder<'_> {
    fn known_exact_f32(&self, v: Value) -> bool {
        let v = self.resolve(v);
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            return f64::from(f as f32).to_bits() == f.to_bits();
        }
        match defs.op(v) {
            Some(
                Op::X87Load { single: true, .. } | Op::X87Single(..) | Op::Fma { single: true, .. },
            ) => true,
            Some(Op::FpUnary(_, a)) => self.known_exact_f32(a),
            _ => false,
        }
    }

    pub fn float_store(&mut self, v: Value, width: u8) -> Option<usize> {
        let v = self.resolve(v);
        let double = self.shape == Shape::Float64;
        // Direct F64 store (`FSTP m64`) in a 2-wide binary64 strip.
        if double && width == 8 && self.values.func.ty(v) == Type::F64 {
            return self.float_val(v, false, false);
        }
        // Only admit explicit `Op::X87Store` conversions here; never reuse a
        // raw `Op::Load` from `self.mapped`, whose packed lane width may differ
        // from the FP strip's store narrowing layout (e.g. 2×u32 vs 2×i64 XTN).
        let Op::X87Store {
            value,
            width: sw,
            rounding,
            integer,
            proved,
        } = self.values.defs.op(v)?
        else {
            return None;
        };
        if let Some(&id) = self.mapped.get(&(v, u32::MAX)) {
            return Some(id);
        }
        if sw != width {
            return None;
        }
        let id = if integer {
            if width != 4 {
                return None;
            }
            // `proved` proves the rounded integer fits in i32, not that `value`
            // is binary32-exact; `.4s` broadcasts must still prove exactness.
            let src = self.float_val(value, !proved, false)?;
            if !proved {
                self.effect(OpCode::CheckIntRange { double, rounding }, vec![src]);
            }
            self.emit(OpCode::Unary(Unary::FpToInt(double, rounding)), vec![src])
        } else {
            let expected_width = if double { 8 } else { 4 };
            if width != expected_width {
                return None;
            }
            let src = self.float_val(value, !proved, false)?;
            if !proved {
                self.check_normal(src, false);
            }
            src
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
    }

    pub fn float_val(&mut self, v: Value, need_check: bool, exact_f32: bool) -> Option<usize> {
        let v = self.resolve(v);
        let known = (v, u32::MAX);
        if let Some(&id) = self.mapped.get(&known) {
            self.check_once(id, need_check);
            return Some(id);
        }
        let defs = self.values.defs;
        let id = if let Some(bits) = defs.constant(v) {
            self.float_constant(bits as u64, need_check)?
        } else if defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
        {
            let double = self.shape == Shape::Float64;
            let op = if !double && !(exact_f32 || self.known_exact_f32(v)) {
                OpCode::BroadcastExactF32(v)
            } else {
                OpCode::Broadcast(v)
            };
            let id = self.emit(op, vec![]);
            self.check_once(id, need_check);
            id
        } else {
            self.float_op(defs.op(v)?, need_check, exact_f32)?
        };
        self.mapped.insert(known, id);
        Some(id)
    }

    fn check_once(&mut self, id: usize, needed: bool) {
        if needed && self.checked.insert(id) {
            self.check_normal(id, false);
        }
    }

    /// Excludes the least normal exponent too if `strict_min_exp`, as the
    /// scalar `x87_single` does, so a subnormal result rounded up to it cannot
    /// hide from the check.
    fn check_normal(&mut self, id: usize, strict_min_exp: bool) {
        let double = self.shape == Shape::Float64;
        let check = OpCode::CheckNormal {
            double,
            strict_min_exp,
        };
        self.effect(check, vec![id]);
    }

    fn float_constant(&mut self, bits: u64, need_check: bool) -> Option<usize> {
        let f = f64::from_bits(bits);
        let double = self.shape == Shape::Float64;
        if !double && f64::from(f as f32).to_bits() != bits {
            return None;
        }
        if need_check && (!f.is_finite() || (f != 0.0 && f.is_subnormal())) {
            return None;
        }
        Some(self.constant(if double {
            u128::from(bits)
        } else {
            u128::from((f as f32).to_bits())
        }))
    }

    fn float_op(&mut self, op: Op, need_check: bool, exact_f32: bool) -> Option<usize> {
        let double = self.shape == Shape::Float64;
        Some(match op {
            Op::X87Load {
                bits,
                single,
                proved,
                ..
            } => {
                if !double && !single {
                    return None;
                }
                let raw = *self.mapped.get(&(bits, u32::MAX))?;
                if double && single {
                    // 4-byte f32 stream loaded as 2×f32 into low 64 bits; only
                    // admit proved f32->f64 loads so subnormal f32 cannot hide.
                    if !proved {
                        return None;
                    }
                    self.emit(OpCode::Unary(Unary::Widen2sTo2d), vec![raw])
                } else {
                    self.check_once(raw, !proved);
                    raw
                }
            }
            Op::FromInt(a) => self.float_from_int(a)?,
            Op::X87Single(op, a, b, proved) if !double => {
                let operand = |value, bit| {
                    let exact = proved & (bit | SINGLE_EXACT) != 0;
                    Operand {
                        value,
                        normal: exact,
                        exact_f32: exact,
                    }
                };
                let sides = [operand(a, SINGLE_A), operand(b, SINGLE_B)];
                self.float_binary(op, sides, single_proved(proved))?
            }
            Op::Fp(op, a, b, proved) if double => {
                let sides = [a, b].map(|value| Operand {
                    value,
                    normal: proved,
                    exact_f32: false,
                });
                self.float_binary(op, sides, proved)?
            }
            Op::Fma {
                op,
                a,
                b,
                c,
                single,
                proved,
            } if single == !double
                && if single {
                    single_fma_proved(proved)
                } else {
                    proved & SINGLE_RESULT != 0
                } =>
            {
                let sub = ops::fused(op)?;
                let av = self.float_val(a, false, single)?;
                let bv = self.float_val(b, false, single)?;
                let cv = self.float_val(c, false, single)?;
                self.emit(OpCode::FpFma { sub, double }, vec![av, bv, cv])
            }
            Op::FpUnary(op, a) => {
                let av = self.float_val(a, need_check, exact_f32)?;
                self.emit(OpCode::Unary(ops::float_unary(op, double)), vec![av])
            }
            _ => return None,
        })
    }

    fn float_from_int(&mut self, a: Value) -> Option<usize> {
        let defs = self.values.defs;
        let double = self.shape == Shape::Float64;
        let loaded = self.mapped.get(&(a, u32::MAX)).copied();
        // Full 32-bit signed integer stream (`fild dword ptr [esi]`) is exact in binary64.
        if double
            && matches!(defs.op(a), Some(Op::Load { width: 4, .. }))
            && let Some(int_vec) = loaded
        {
            return Some(self.emit(OpCode::Unary(Unary::Int32ToFp64), vec![int_vec]));
        }
        // Small integer stream loads (u8/u16/i8/i16) are exact in both binary32 and binary64.
        let (mut int_vec, sign_ext_bits) = match defs.op(a)? {
            Op::Load { width: 1 | 2, .. } => (loaded?, 0),
            Op::IntUnary(op, inner) => {
                let (width, signed) = ops::extension(op)?;
                let int_vec = *self.mapped.get(&(inner, u32::MAX))?;
                (int_vec, if signed { 32 - u32::from(width) * 8 } else { 0 })
            }
            _ => return None,
        };
        if sign_ext_bits != 0 {
            for op in [ShiftImm::Shl, ShiftImm::Sshr] {
                let op = Unary::Shift(op, Arr::S4, sign_ext_bits);
                int_vec = self.emit(OpCode::Unary(op), vec![int_vec]);
            }
        }
        let f32s = self.emit(OpCode::Unary(Unary::IntToFp32), vec![int_vec]);
        Some(if double {
            self.emit(OpCode::Unary(Unary::Widen2sTo2d), vec![f32s])
        } else {
            f32s
        })
    }

    fn float_binary(&mut self, op: FpOp, sides: [Operand; 2], proved: bool) -> Option<usize> {
        let double = self.shape == Shape::Float64;
        let by_scalar = self.scalar_side(&sides).filter(|_| op == FpOp::Mul);
        let (res, inputs) = if let Some(at) = by_scalar {
            let (vector, scalar) = (sides[1 - at], sides[at]);
            let av = self.float_operand(vector)?;
            let sv = if proved {
                self.float_scalar(scalar.value, double, scalar.exact_f32)?
            } else {
                self.float_operand(scalar)?
            };
            (
                self.emit(OpCode::FpMulElem { double }, vec![av, sv]),
                [av, sv],
            )
        } else {
            let av = self.float_operand(sides[0])?;
            let bv = self.float_operand(sides[1])?;
            (self.binary(Binary::Fp(op, double), av, bv), [av, bv])
        };
        if !proved {
            self.checked.insert(res);
            self.check_normal(res, true);
            if matches!(op, FpOp::Mul | FpOp::Div) {
                let div = op == FpOp::Div;
                let inputs = vec![res, inputs[0], inputs[1]];
                self.effect(OpCode::CheckMulUnderflow { double, div }, inputs);
            }
        }
        Some(res)
    }

    fn float_operand(&mut self, side: Operand) -> Option<usize> {
        self.float_val(side.value, !side.normal, side.exact_f32)
    }

    /// Which side no iteration changes, if just one is such.
    fn scalar_side(&self, sides: &[Operand; 2]) -> Option<usize> {
        match [0, 1].map(|at| self.is_scalar_invariant(sides[at].value)) {
            [false, true] => Some(1),
            [true, false] => Some(0),
            _ => None,
        }
    }

    fn is_scalar_invariant(&self, v: Value) -> bool {
        let v = self.resolve(v);
        if self.mapped.contains_key(&(v, u32::MAX)) {
            return false;
        }
        let defs = self.values.defs;
        defs.constant(v).is_some()
            || defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
    }

    fn float_scalar(&mut self, v: Value, double: bool, exact_f32: bool) -> Option<usize> {
        let v = self.resolve(v);
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            if !double && f64::from(f as f32).to_bits() != f.to_bits() {
                return None;
            }
            let packed = if double {
                bits as u64
            } else {
                u64::from((f as f32).to_bits())
            };
            return Some(self.emit(OpCode::ScalarConstant(packed), vec![]));
        }
        let check_exact = !double && !(exact_f32 || self.known_exact_f32(v));
        Some(self.emit(OpCode::ScalarInvariant(v, check_exact), vec![]))
    }
}
