//! Integer arithmetic, tests and moves between register files.

use super::{
    A, Arr, Asr, B, C, Cond, Emitter, Fused, Host, IntOp, IntUnary, Logic, Lsl, Lsr, Op, Reg,
    ResidentCold, T, Type, U, VReg, Value, W, X, add, and, clz, cmp, cmp_imm, csel, cset, eor,
    fcsel, fmov_d, fmov_from_v, fmov_to_v, int_immediate, lsr_imm, madd, mov, msub, mul, mvn, orr,
    rbit, rev, rorv, sbfx, sdiv, shiftv, smulh, smull, sub, ubfx, udiv, umulh, umull, vdup, vlogic,
    vmov,
};

impl Emitter<'_> {
    /// Leaves the result in `d` or `q`, by the type of `out`.
    pub(super) fn integer(&mut self, out: Value, d: Reg, q: VReg, op: Op) {
        match op {
            Op::Test { flags, cond } => {
                let c = self.condition(self.locations[flags.0 as usize], cond);
                self.asm.emit(cset(W, d, c));
            }
            Op::Int(op, a, b) => {
                let size = self.size(a);
                let a = self.gp(a, T);
                let immediate = match self.defs[b.0 as usize] {
                    Some(Op::Constant(_, n)) => int_immediate(op, size, d, a, n as u64),
                    _ => None,
                };
                let word = if let Some(word) = immediate {
                    word
                } else {
                    let b = self.gp(b, U);
                    match op {
                        IntOp::Add => add(size, d, a, b, Lsl, 0),
                        IntOp::Sub => sub(size, d, a, b, Lsl, 0),
                        IntOp::And => and(size, d, a, b, Lsl, 0),
                        IntOp::Or => orr(size, d, a, b, Lsl, 0),
                        IntOp::Xor => eor(size, d, a, b, Lsl, 0),
                        IntOp::Shl => shiftv(size, Lsl, d, a, b),
                        IntOp::Shr => shiftv(size, Lsr, d, a, b),
                        IntOp::Sar => shiftv(size, Asr, d, a, b),
                        IntOp::Ror => rorv(size, d, a, b),
                        IntOp::Mul => mul(size, d, a, b),
                        IntOp::MulHighSigned if size == X => smulh(d, a, b),
                        IntOp::MulHighUnsigned if size == X => umulh(d, a, b),
                        _ => {
                            self.asm.emit(if op == IntOp::MulHighSigned {
                                smull(d, a, b)
                            } else {
                                umull(d, a, b)
                            });
                            lsr_imm(X, d, d, 32)
                        }
                    }
                };
                self.asm.emit(word);
            }
            Op::IntUnary(op, a) => {
                let size = self.size(a);
                let a = self.gp(a, T);
                self.asm.emit(match op {
                    IntUnary::Not => mvn(size, d, a),
                    IntUnary::Neg => sub(size, d, Reg::ZR, a, Lsl, 0),
                    IntUnary::ZeroExtend8 => ubfx(W, d, a, 0, 8),
                    IntUnary::ZeroExtend16 => ubfx(W, d, a, 0, 16),
                    IntUnary::SignExtend8 => sbfx(size, d, a, 0, 8),
                    IntUnary::SignExtend16 => sbfx(size, d, a, 0, 16),
                    IntUnary::High32 => lsr_imm(X, d, a, 32),
                    IntUnary::SignWiden | IntUnary::SignExtend32 => sbfx(X, d, a, 0, 32),
                    IntUnary::ByteSwap => rev(size, d, a),
                    IntUnary::ReverseBits => rbit(W, d, a),
                    IntUnary::LeadingZeros => clz(W, d, a),
                    _ => mov(W, d, a),
                });
            }
            Op::Div {
                signed,
                dividend,
                divisor,
                proved,
            } => {
                let n = self.gp(dividend, T);
                let mut b = self.gp(divisor, U);
                let fail = (!proved).then(|| self.failure(self.region, ResidentCold::Division));
                if let Some(fail) = fail {
                    self.asm.cbz(W, false, b, fail);
                }
                if signed {
                    self.asm.emit(sbfx(X, U, b, 0, 32));
                    b = U;
                }
                self.asm.emit(if signed {
                    sdiv(X, d, n, b)
                } else {
                    udiv(X, d, n, b)
                });
                if let Some(fail) = fail {
                    self.asm.emit(if signed {
                        sbfx(X, U, d, 0, 32)
                    } else {
                        mov(W, U, d)
                    });
                    self.asm.emit(cmp(X, d, U, Lsl, 0));
                    self.asm.b_cond(Cond::Ne, fail);
                }
                if signed {
                    self.asm.emit(mov(W, d, d));
                }
            }
            Op::Remainder {
                quotient,
                dividend,
                divisor,
            } => {
                let q = self.gp(quotient, T);
                let b = self.gp(divisor, U);
                if let Host::Register(n) = self.locations[dividend.0 as usize] {
                    self.asm.emit(msub(W, d, q, b, n));
                } else {
                    self.asm.emit(mul(W, T, q, b));
                    let n = self.gp(dividend, U);
                    self.asm.emit(sub(W, d, n, T, Lsl, 0));
                }
            }
            Op::Select { cond, a, b } => {
                let c = self.gp(cond, T);
                self.asm.emit(cmp_imm(W, c, 0, false));
                self.choose(out, d, q, Cond::Ne, a, b);
            }
            Op::Bits { to, value } => {
                let from = self.func.ty(value);
                if matches!(to, Type::I32 | Type::I64) {
                    if matches!(from, Type::F64 | Type::V128) {
                        let v = self.vr(value, A);
                        self.asm.emit(fmov_from_v(self.size(out), d, v));
                    } else {
                        // An I32 in a register keeps its upper half zero, as
                        // does an I64 shifted right by 32, so neither needs
                        // an instruction in place.
                        let r = self.gp(value, T);
                        let high = matches!(self.defs[value.0 as usize], Some(Op::Int(IntOp::Shr, _, k))
                            if matches!(self.defs[k.0 as usize], Some(Op::Constant(_, 32..))));
                        if !(r == d && (from == Type::I32 || high)) {
                            self.asm.emit(mov(self.size(out), d, r));
                        }
                    }
                } else {
                    if matches!(from, Type::I32 | Type::I64) {
                        let r = self.gp(value, T);
                        self.asm.emit(fmov_to_v(self.size(value), q, r));
                    } else {
                        let v = self.vr(value, A);
                        if to == Type::F64 {
                            self.asm.emit(fmov_d(q, v));
                        } else if q != v {
                            self.asm.emit(vmov(true, q, v));
                        }
                    }
                }
            }
            Op::Fused(fused) => self.fused(out, d, q, fused),
            _ => unreachable!("not an integer operation"),
        }
    }

    /// Leaves `a` if NZCV meets `cond`, else `b`.
    fn choose(&mut self, out: Value, d: Reg, q: VReg, cond: Cond, a: Value, b: Value) {
        if matches!(self.func.ty(out), Type::F64 | Type::V128) {
            let a = self.vr(a, A);
            let b = self.vr(b, B);
            if self.func.ty(out) == Type::F64 {
                self.asm.emit(fcsel(q, a, b, cond));
            } else {
                self.asm.emit_all(&[
                    cset(W, T, cond),
                    sub(X, T, Reg::ZR, T, Lsl, 0),
                    vdup(Arr::D2, C, T),
                    vlogic(Logic::Bsl, true, C, a, b),
                ]);
                self.asm.emit(vmov(true, q, C));
            }
        } else {
            let a = self.gp(a, T);
            let b = self.gp(b, U);
            self.asm.emit(csel(self.size(out), d, a, b, cond));
        }
    }

    fn fused(&mut self, out: Value, d: Reg, q: VReg, fused: Fused) {
        let size = self.size(out);
        match fused {
            Fused::Shifted {
                op,
                a,
                b,
                shift,
                count,
            } => {
                let a = self.gp(a, T);
                let b = self.gp(b, U);
                let shift = match shift {
                    IntOp::Shl => Lsl,
                    IntOp::Shr => Lsr,
                    _ => Asr,
                };
                let count = u32::from(count);
                self.asm.emit(match op {
                    IntOp::Add => add(size, d, a, b, shift, count),
                    IntOp::Sub => sub(size, d, a, b, shift, count),
                    IntOp::And => and(size, d, a, b, shift, count),
                    IntOp::Or => orr(size, d, a, b, shift, count),
                    IntOp::Xor => eor(size, d, a, b, shift, count),
                    _ => unreachable!("no shifted operand"),
                });
            }
            Fused::Extract {
                value,
                low,
                width,
                signed,
            } => {
                let value = self.gp(value, T);
                let field = if signed { sbfx } else { ubfx };
                self.asm
                    .emit(field(W, d, value, u32::from(low), u32::from(width)));
            }
            Fused::Product { a, b, c, subtract } => {
                let a = self.gp(a, T);
                let b = self.gp(b, U);
                if let Host::Register(c) = self.locations[c.0 as usize] {
                    let op = if subtract { msub } else { madd };
                    self.asm.emit(op(size, d, a, b, c));
                } else {
                    // Two scratch registers cannot hold three operands.
                    self.asm.emit(mul(size, T, a, b));
                    let c = self.gp(c, U);
                    let op = if subtract { sub } else { add };
                    self.asm.emit(op(size, d, c, T, Lsl, 0));
                }
            }
            Fused::Choose { flags, cond, a, b } => {
                let cond = self.condition(self.locations[flags.0 as usize], cond);
                self.choose(out, d, q, cond, a, b);
            }
        }
    }
}
