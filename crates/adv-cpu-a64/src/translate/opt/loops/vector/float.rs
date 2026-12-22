//! Floating-point values in lanes, with the checks that exclude what the scalar
//! code would treat differently.

use super::{
    Binary, Builder, FpOp, IntUnary, Op, OpCode, SINGLE_A, SINGLE_B, SINGLE_C, SINGLE_EXACT,
    SINGLE_RESULT, Shape, Type, Unary, Value, ops,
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
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![src],
                );
            }
            src
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
    }

    pub fn float_val(&mut self, v: Value, need_check: bool, exact_f32: bool) -> Option<usize> {
        let v = self.resolve(v);
        let double = self.shape == Shape::Float64;
        if let Some(&id) = self.mapped.get(&(v, u32::MAX)) {
            if need_check && self.checked.insert(id) {
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![id],
                );
            }
            return Some(id);
        }
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            if !double && f64::from(f as f32).to_bits() != f.to_bits() {
                return None;
            }
            if need_check && (!f.is_finite() || (f != 0.0 && f.is_subnormal())) {
                return None;
            }
            let packed = if double {
                bits & u128::from(u64::MAX)
            } else {
                u128::from((f as f32).to_bits())
            };
            let id = self.constant(packed);
            self.mapped.insert((v, u32::MAX), id);
            return Some(id);
        }
        if defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
        {
            let id = if !double && !(exact_f32 || self.known_exact_f32(v)) {
                self.emit(OpCode::BroadcastExactF32(v), vec![])
            } else {
                self.emit(OpCode::Broadcast(v), vec![])
            };
            if need_check && self.checked.insert(id) {
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![id],
                );
            }
            self.mapped.insert((v, u32::MAX), id);
            return Some(id);
        }
        let id = match defs.op(v)? {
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
                    if !proved && self.checked.insert(raw) {
                        self.effect(
                            OpCode::CheckNormal {
                                double,
                                strict_min_exp: false,
                            },
                            vec![raw],
                        );
                    }
                    raw
                }
            }
            Op::FromInt(a) => {
                // Full 32-bit signed integer stream (`fild dword ptr [esi]`) is exact in binary64.
                if double
                    && matches!(defs.op(a), Some(Op::Load { width: 4, .. }))
                    && let Some(&int_vec) = self.mapped.get(&(a, u32::MAX))
                {
                    let id = self.emit(OpCode::Unary(Unary::Int32ToFp64), vec![int_vec]);
                    self.mapped.insert((v, u32::MAX), id);
                    return Some(id);
                }
                // Small integer stream loads (u8/u16/i8/i16) are exact in both binary32 and binary64.
                let (src_val, sign_ext_bits) = match defs.op(a) {
                    Some(Op::Load { width: 1 | 2, .. }) => (a, 0u32),
                    Some(Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::ZeroExtend16, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 0)
                    }
                    Some(Op::IntUnary(IntUnary::SignExtend8, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 24)
                    }
                    Some(Op::IntUnary(IntUnary::SignExtend16, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 16)
                    }
                    _ => return None,
                };
                let mut int_vec = *self.mapped.get(&(src_val, u32::MAX))?;
                if sign_ext_bits != 0 {
                    let shifted = self.emit(
                        OpCode::Unary(Unary::Shift(ShiftImm::Shl, Arr::S4, sign_ext_bits)),
                        vec![int_vec],
                    );
                    int_vec = self.emit(
                        OpCode::Unary(Unary::Shift(ShiftImm::Sshr, Arr::S4, sign_ext_bits)),
                        vec![shifted],
                    );
                }
                if double {
                    let f32s = self.emit(OpCode::Unary(Unary::IntToFp32), vec![int_vec]);
                    self.emit(OpCode::Unary(Unary::Widen2sTo2d), vec![f32s])
                } else {
                    self.emit(OpCode::Unary(Unary::IntToFp32), vec![int_vec])
                }
            }
            Op::X87Single(op, a, b, proved) if !double => {
                let proved_all = single_proved(proved);
                let a_exact = proved & (SINGLE_A | SINGLE_EXACT) != 0;
                let b_exact = proved & (SINGLE_B | SINGLE_EXACT) != 0;
                if op == FpOp::Mul
                    && let Some((vec_val, scalar_val, scalar_exact)) =
                        self.mul_by_scalar_pair(a, a_exact, b, b_exact)
                {
                    let vec_exact = if vec_val == a { a_exact } else { b_exact };
                    let av = self.float_val(vec_val, !vec_exact, vec_exact)?;
                    let sv = if proved_all {
                        self.float_scalar(scalar_val, false, scalar_exact)?
                    } else {
                        self.float_val(scalar_val, !scalar_exact, scalar_exact)?
                    };
                    let res = self.emit(OpCode::FpMulElem { double: false }, vec![av, sv]);
                    if !proved_all {
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: false,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        self.effect(
                            OpCode::CheckMulUnderflow {
                                double: false,
                                div: false,
                            },
                            vec![res, av, sv],
                        );
                    }
                    res
                } else {
                    let av = self.float_val(a, !a_exact, a_exact)?;
                    let bv = self.float_val(b, !b_exact, b_exact)?;
                    let res = self.binary(Binary::Fp(op, false), av, bv);
                    if !proved_all {
                        // Exclude min-normal exponent 1 (2^-126) just like scalar
                        // `x87_single`, so tininess-before-rounding cannot round a
                        // subnormal product/quotient up to 2^-126 and hide from checks.
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: false,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        if matches!(op, FpOp::Mul | FpOp::Div) {
                            self.effect(
                                OpCode::CheckMulUnderflow {
                                    double: false,
                                    div: op == FpOp::Div,
                                },
                                vec![res, av, bv],
                            );
                        }
                    }
                    res
                }
            }
            Op::Fp(op, a, b, proved) if double => {
                if op == FpOp::Mul
                    && let Some((vec_val, scalar_val, _)) =
                        self.mul_by_scalar_pair(a, false, b, false)
                {
                    let av = self.float_val(vec_val, !proved, false)?;
                    let sv = if proved {
                        self.float_scalar(scalar_val, true, false)?
                    } else {
                        self.float_val(scalar_val, !proved, false)?
                    };
                    let res = self.emit(OpCode::FpMulElem { double: true }, vec![av, sv]);
                    if !proved {
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: true,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        self.effect(
                            OpCode::CheckMulUnderflow {
                                double: true,
                                div: false,
                            },
                            vec![res, av, sv],
                        );
                    }
                    res
                } else {
                    let av = self.float_val(a, !proved, false)?;
                    let bv = self.float_val(b, !proved, false)?;
                    let res = self.binary(Binary::Fp(op, true), av, bv);
                    if !proved {
                        // Exclude min-normal exponent 1 (2^-1022) so tininess-before-
                        // rounding cannot round a subnormal result up to 2^-1022.
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: true,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        if matches!(op, FpOp::Mul | FpOp::Div) {
                            self.effect(
                                OpCode::CheckMulUnderflow {
                                    double: true,
                                    div: op == FpOp::Div,
                                },
                                vec![res, av, bv],
                            );
                        }
                    }
                    res
                }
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
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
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

    fn mul_by_scalar_pair(
        &self,
        a: Value,
        a_exact: bool,
        b: Value,
        b_exact: bool,
    ) -> Option<(Value, Value, bool)> {
        let a_inv = self.is_scalar_invariant(a);
        let b_inv = self.is_scalar_invariant(b);
        if b_inv && !a_inv {
            Some((a, b, b_exact))
        } else if a_inv && !b_inv {
            Some((b, a, a_exact))
        } else {
            None
        }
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
