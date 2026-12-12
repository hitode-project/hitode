use super::{
    FlagKind, FpOp, Front, IntOp, Op, Reject, SseConvertKind, Type, Value, VecOp, VecToInt,
    VecUnary,
};
use crate::encode::{Float, Logic};
use crate::translate::front::forms::{Loc, Simd, SimdKind as Kind};

impl Front<'_> {
    pub(super) fn simd(&mut self, s: Simd) -> Result<(), Reject> {
        if self.assumed.x87 && s.mmx() {
            return Err(Reject::Mmx(self.index));
        }
        if s.kind == Kind::Emms {
            self.update_mmx_meta(true, None);
            return Ok(());
        }
        // Frame cells are at most eight bytes.
        if s.memory() && s.width == 16 && self.frame_offset(s.mem).is_some() {
            return Err(Reject::Unsupported(self.index));
        }
        // An aligned access off its alignment faults where the ordinary
        // path runs it; a constant address needs no test.
        let constant = !s.mem.fs
            && s.mem.base.is_none()
            && s.mem.index.is_none()
            && s.mem.disp.is_multiple_of(16);
        if s.memory() && s.aligned && !constant {
            let addr = self.address(s.mem)?;
            let pc = self.unit.trace.insts[self.index].pc;
            self.func.push(self.block, Op::Aligned { addr, pc });
        }
        if s.kind == Kind::StoreControl {
            let live = *self.mxcsr.get_or_insert_with(|| {
                self.func.entry.push(super::Source::Mxcsr);
                self.func.param(super::Block(0), Type::I32)
            });
            let mask = self.imm(0x3f);
            let sticky = self.int(IntOp::And, live, mask);
            let control = self.imm(self.assumed.mxcsr & !0x3f);
            let value = self.int(IntOp::Or, control, sticky);
            return self.write(s.mem, 4, value);
        }
        let full = matches!(s.dst, Loc::Xmm(_));
        let src = match s.src {
            Loc::Xmm(r) => self.state.xmm[r as usize],
            Loc::Mmx(r) => self.state.mmx[r as usize],
            Loc::Gpr(r) => self.state.regs[r as usize],
            Loc::Mem => self.read(
                s.mem,
                s.width,
                if matches!(s.kind, Kind::InsertWord | Kind::ScalarFromInt(_)) {
                    Type::I32
                } else {
                    Type::V128
                },
            )?,
            Loc::Imm => self.constant(Type::V128, u128::from(s.imm)),
        };
        let dst = match s.dst {
            Loc::Xmm(r) => self.state.xmm[r as usize],
            Loc::Mmx(r) => self.state.mmx[r as usize],
            _ => src,
        };
        let value = match s.kind {
            Kind::Move => {
                if s.width == 8 && matches!(s.dst, Loc::Mmx(_) | Loc::Xmm(_)) {
                    let src = self.bits(Type::V128, src);
                    self.value(Op::VecUnary(VecUnary::Low64, src))
                } else if s.width < 16 && matches!(s.dst, Loc::Mmx(_) | Loc::Xmm(_)) {
                    let mask = self.constant(Type::V128, (1u128 << (s.width * 8)) - 1);
                    let src = self.bits(Type::V128, src);
                    self.value(Op::Vec(VecOp::And(full), src, mask))
                } else {
                    src
                }
            }
            Kind::MoveLow(2) => self.value(Op::Vec(VecOp::MoveLow32, dst, src)),
            Kind::MoveLow(3) => self.value(Op::Vec(VecOp::Insert64(false, false), dst, src)),
            Kind::MoveHalf(high) => self.value(Op::Vec(VecOp::Insert64(high, !high), dst, src)),
            Kind::Half(high) if s.dst == Loc::Mem => {
                if high {
                    self.value(Op::VecUnary(VecUnary::High64, src))
                } else {
                    src
                }
            }
            Kind::Half(high) => self.value(Op::Vec(VecOp::Insert64(high, false), dst, src)),
            Kind::Shuffle(log2) => {
                self.value(Op::VecUnary(VecUnary::Shuffle(log2, s.imm, full), src))
            }
            Kind::ShuffleWords(high) => {
                self.value(Op::VecUnary(VecUnary::ShuffleWords(high, s.imm), src))
            }
            Kind::Shufps => self.value(Op::Vec(VecOp::Shufps(s.imm), dst, src)),
            Kind::Shufpd => self.value(Op::Vec(VecOp::Shufpd(s.imm), dst, src)),
            Kind::MulDwords => self.value(Op::Vec(VecOp::MulDwords(full), dst, src)),
            Kind::SadBytes => self.value(Op::Vec(VecOp::SadBytes(full), dst, src)),
            Kind::ShiftBytes(left) => {
                self.value(Op::VecUnary(VecUnary::ShiftBytes(left, s.imm), dst))
            }
            Kind::ExtractWord => {
                let lane = s.imm & if matches!(s.src, Loc::Xmm(_)) { 7 } else { 3 };
                self.value(Op::VecToInt(VecToInt::ExtractWord(lane), src))
            }
            Kind::InsertWord => {
                let lane = s.imm & if full { 7 } else { 3 };
                let word = self.bits(Type::V128, src);
                self.value(Op::Vec(VecOp::InsertWord(lane, full), dst, word))
            }
            Kind::ByteMask => {
                let wide = matches!(s.src, Loc::Xmm(_));
                self.value(Op::VecToInt(VecToInt::ByteMask(wide), src))
            }
            Kind::SignMask(double) => self.value(Op::VecToInt(VecToInt::SignMask(double), src)),
            Kind::Logic(op) => {
                let op = match op {
                    Logic::And => VecOp::And(full),
                    Logic::Orr => VecOp::Or(full),
                    Logic::Eor => VecOp::Xor(full),
                    _ => return Err(Reject::Unsupported(self.index)),
                };
                self.value(Op::Vec(op, dst, src))
            }
            Kind::AndNot => self.value(Op::Vec(VecOp::AndNot(full), dst, src)),
            Kind::Same(op, log2) => self.value(Op::Vec(VecOp::Same(op, log2, full), dst, src)),
            Kind::Unpack(op, log2) => self.value(Op::Vec(VecOp::Unpack(op, log2, full), dst, src)),
            Kind::Pack(op, log2) => self.value(Op::Vec(VecOp::Pack(op, log2, full), dst, src)),
            Kind::MulHigh(signed) => self.value(Op::Vec(VecOp::MulHigh(signed, full), dst, src)),
            Kind::MulAdd => self.value(Op::Vec(VecOp::MulAdd(full), dst, src)),
            Kind::ShiftImm(op, log2) => {
                self.value(Op::VecUnary(VecUnary::ShiftImm(op, log2, s.imm, full), dst))
            }
            Kind::ShiftBy(op, log2) => self.value(Op::Vec(VecOp::Shift(op, log2, full), dst, src)),
            Kind::Compare(false, true) if s.imm == 1 => {
                self.sse_input(dst, Some(src), true, false);
                self.value(Op::Vec(VecOp::LessF64, dst, src))
            }
            Kind::Double(op, scalar) | Kind::Float(op, scalar) => {
                let op = match op {
                    Float::Fadd => FpOp::Add,
                    Float::Fsub => FpOp::Sub,
                    Float::Fmul => FpOp::Mul,
                    Float::Fdiv => FpOp::Div,
                    _ => return Err(Reject::Unsupported(self.index)),
                };
                let single = matches!(s.kind, Kind::Float(..));
                self.sse_input(dst, Some(src), !scalar, single);
                if !scalar {
                    self.value(Op::SsePackedFp {
                        op,
                        double: !single,
                        a: dst,
                        b: src,
                        proved: false,
                    })
                } else if single {
                    let result = self.value(Op::Fp32(op, dst, src));
                    self.value(Op::Vec(VecOp::MoveLow32, dst, result))
                } else {
                    let a = self.bits(Type::F64, dst);
                    let b = self.bits(Type::F64, src);
                    let result = self.value(Op::SseFp64(op, a, b));
                    self.low(dst, result)
                }
            }
            Kind::MinMax(max, scalar, double) => {
                self.sse_input(dst, Some(src), !scalar, !double);
                let result = self.value(Op::SseMinMax {
                    max,
                    scalar,
                    double,
                    a: dst,
                    b: src,
                    proved: false,
                });
                if !scalar {
                    result
                } else if double {
                    self.value(Op::Vec(VecOp::Insert64(false, false), dst, result))
                } else {
                    self.value(Op::Vec(VecOp::MoveLow32, dst, result))
                }
            }
            Kind::Sqrt(scalar, double) => {
                self.sse_input(src, None, !scalar, !double);
                let result = self.value(Op::SseSqrt {
                    scalar,
                    double,
                    a: src,
                    proved: false,
                });
                if !scalar {
                    result
                } else if double {
                    self.value(Op::Vec(VecOp::Insert64(false, false), dst, result))
                } else {
                    self.value(Op::Vec(VecOp::MoveLow32, dst, result))
                }
            }
            Kind::Widen(scalar) => {
                // `cvtss2sd` (scalar) / `cvtps2pd` (packed low 2 f32 -> 2 f64).
                self.sse_input(src, None, !scalar, true);
                let result = self.value(Op::SseConvert {
                    kind: if scalar {
                        SseConvertKind::WidenScalar
                    } else {
                        SseConvertKind::WidenPacked
                    },
                    a: src,
                    proved: false,
                });
                if scalar {
                    self.value(Op::Vec(VecOp::Insert64(false, false), dst, result))
                } else {
                    result
                }
            }
            Kind::Narrow(scalar) => {
                // `cvtsd2ss` (scalar) / `cvtpd2ps` (packed 2 f64 -> low 2 f32).
                self.sse_input(src, None, !scalar, false);
                let result = self.value(Op::SseConvert {
                    kind: if scalar {
                        SseConvertKind::NarrowScalar
                    } else {
                        SseConvertKind::NarrowPacked
                    },
                    a: src,
                    proved: false,
                });
                if scalar {
                    self.value(Op::Vec(VecOp::MoveLow32, dst, result))
                } else {
                    result
                }
            }
            Kind::ScalarFromInt(double) => {
                let src = self.bits(Type::I32, src);
                let result = self.value(Op::FromInt(src));
                if double {
                    self.low(dst, result)
                } else {
                    let result = self.bits(Type::V128, result);
                    let result = self.value(Op::VecUnary(VecUnary::NarrowScalar, result));
                    self.value(Op::Vec(VecOp::MoveLow32, dst, result))
                }
            }
            Kind::ScalarToInt(double, truncate) => {
                // CVT[T]SD2SI / CVT[T]SS2SI never raise DE under DAZ = 0.
                if truncate {
                    let value = if double {
                        self.bits(Type::F64, src)
                    } else {
                        let widened = self.value(Op::VecUnary(VecUnary::WidenScalar, src));
                        self.bits(Type::F64, widened)
                    };
                    self.value(Op::ToInt {
                        value,
                        wide: false,
                        sse: true,
                    })
                } else {
                    self.value(Op::SseScalarToInt {
                        value: src,
                        double,
                        truncate: false,
                    })
                }
            }
            Kind::PackedToInt(truncate, double) if !s.mmx() => {
                // CVTTPS2DQ / CVTPS2DQ / CVTTPD2DQ / CVTPD2DQ never raise DE;
                // assumed.mxcsr enforces default RC/DAZ and PE = 1.
                self.value(Op::SsePackedToInt {
                    value: src,
                    double,
                    truncate,
                })
            }
            Kind::FromInt(false) if !s.mmx() && s.width == 16 => {
                self.value(Op::VecUnary(VecUnary::FromInt4s, src))
            }
            Kind::FromInt(true) if !s.mmx() => self.value(Op::VecUnary(VecUnary::FromInt2d, src)),
            Kind::FlagCompare(double, ordered) => {
                self.sse_input(dst, Some(src), false, !double);
                let (width, a, b) = if double {
                    (8, self.bits(Type::F64, dst), self.bits(Type::F64, src))
                } else {
                    (32, dst, src)
                };
                self.state.flags = self.value(Op::Flags {
                    kind: if ordered {
                        FlagKind::OrderedCompare
                    } else {
                        FlagKind::UnorderedCompare
                    },
                    width,
                    a,
                    b,
                    prior: Some(self.state.flags),
                });
                return Ok(());
            }
            _ => {
                return Err(if s.mmx() {
                    Reject::Mmx(self.index)
                } else {
                    Reject::Unsupported(self.index)
                });
            }
        };
        match s.dst {
            Loc::Xmm(r) => self.state.xmm[r as usize] = self.bits(Type::V128, value),
            Loc::Mmx(r) => self.state.mmx[r as usize] = self.bits(Type::V128, value),
            Loc::Gpr(r) => self.state.regs[r as usize] = self.bits(Type::I32, value),
            Loc::Mem => self.write(s.mem, s.width, value)?,
            _ => return Err(Reject::Unsupported(self.index)),
        }
        if s.mmx() {
            let dst_mmx = match s.dst {
                Loc::Mmx(r) => Some(r),
                _ => None,
            };
            self.update_mmx_meta(false, dst_mmx);
        }
        Ok(())
    }
    fn update_mmx_meta(&mut self, emms: bool, dst_mmx: Option<u8>) {
        if emms {
            self.state.mmx_meta_bits.0 = (self.state.mmx_meta_bits.0 & !0x300) | 0x200;
            self.state.mmx_meta_bits.1 |= 0x300;
            if self.state.mmx_meta_bits.1 == u32::MAX {
                self.state.mmx_meta = self.imm(self.state.mmx_meta_bits.0);
            } else {
                let clear = self.imm(!0x300);
                let set = self.imm(0x200);
                let masked = self.int(IntOp::And, self.state.mmx_meta, clear);
                self.state.mmx_meta = self.int(IntOp::Or, masked, set);
            }
        } else {
            let write_bit = dst_mmx.map_or(0, |n| 1u32 << n);
            self.state.mmx_meta_bits.0 = (self.state.mmx_meta_bits.0 & !0x300) | 0x500 | write_bit;
            self.state.mmx_meta_bits.1 |= 0x700 | write_bit;
            if self.state.mmx_meta_bits.1 == u32::MAX {
                self.state.mmx_meta = self.imm(self.state.mmx_meta_bits.0);
            } else {
                let clear = self.imm(!0x300);
                let set = self.imm(0x500 | write_bit);
                let masked = self.int(IntOp::And, self.state.mmx_meta, clear);
                self.state.mmx_meta = self.int(IntOp::Or, masked, set);
            }
        }
    }
    fn sse_input(&mut self, a: Value, b: Option<Value>, packed: bool, single: bool) {
        let pc = self.func.blocks[self.block.0 as usize].pcs[0];
        self.func.push(
            self.block,
            Op::SseInput {
                a,
                b,
                packed,
                single,
                pc,
            },
        );
    }

    fn low(&mut self, dst: Value, src: Value) -> Value {
        let lo = self.bits(Type::V128, src);
        self.value(Op::Vec(VecOp::Insert64(false, false), dst, lo))
    }
}
