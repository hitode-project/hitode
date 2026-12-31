//! SSE and SSE2 instructions on XMM registers. A legacy instruction keeps the
//! lanes of its destination that it does not write. Arithmetic runs with every
//! exception masked, so it never fails, and its sticky flags stay with the
//! host until the owner folds them into MXCSR.
use super::Front64;
use crate::encode::{Narrowing, Permute, Same, ShiftImm};
use crate::translate::front::amd64::{K, M, gpr};
use crate::translate::opt::ir::*;

/// Lane-wise operations of the destination and an aligned operand.
fn binary(op: M) -> Option<VecOp> {
    use Same::*;
    let same = |op, log2| VecOp::Same(op, log2, true);
    let unpack = |op, log2| VecOp::Unpack(op, log2, true);
    Some(match op {
        M::Pand | M::Andps | M::Andpd => VecOp::And(true),
        M::Pandn | M::Andnps | M::Andnpd => VecOp::AndNot(true),
        M::Por | M::Orps | M::Orpd => VecOp::Or(true),
        M::Pxor | M::Xorps | M::Xorpd => VecOp::Xor(true),
        M::Paddb => same(Add, 0),
        M::Paddw => same(Add, 1),
        M::Paddd => same(Add, 2),
        M::Paddq => same(Add, 3),
        M::Psubb => same(Sub, 0),
        M::Psubw => same(Sub, 1),
        M::Psubd => same(Sub, 2),
        M::Psubq => same(Sub, 3),
        M::Paddsb => same(Sqadd, 0),
        M::Paddsw => same(Sqadd, 1),
        M::Paddusb => same(Uqadd, 0),
        M::Paddusw => same(Uqadd, 1),
        M::Psubsb => same(Sqsub, 0),
        M::Psubsw => same(Sqsub, 1),
        M::Psubusb => same(Uqsub, 0),
        M::Psubusw => same(Uqsub, 1),
        M::Pcmpeqb => same(Cmeq, 0),
        M::Pcmpeqw => same(Cmeq, 1),
        M::Pcmpeqd => same(Cmeq, 2),
        M::Pcmpgtb => same(Cmgt, 0),
        M::Pcmpgtw => same(Cmgt, 1),
        M::Pcmpgtd => same(Cmgt, 2),
        M::Pminub => same(Umin, 0),
        M::Pmaxub => same(Umax, 0),
        M::Pminsw => same(Smin, 1),
        M::Pmaxsw => same(Smax, 1),
        M::Pavgb => same(Urhadd, 0),
        M::Pavgw => same(Urhadd, 1),
        M::Pmullw => same(Mul, 1),
        M::Pmulhw => VecOp::MulHigh(true, true),
        M::Pmulhuw => VecOp::MulHigh(false, true),
        M::Pmaddwd => VecOp::MulAdd(true),
        M::Pmuludq => VecOp::MulDwords(true),
        M::Psadbw => VecOp::SadBytes(true),
        M::Punpcklbw => unpack(Permute::Zip1, 0),
        M::Punpcklwd => unpack(Permute::Zip1, 1),
        M::Punpckldq | M::Unpcklps => unpack(Permute::Zip1, 2),
        M::Punpcklqdq | M::Unpcklpd => unpack(Permute::Zip1, 3),
        M::Punpckhbw => unpack(Permute::Zip2, 0),
        M::Punpckhwd => unpack(Permute::Zip2, 1),
        M::Punpckhdq | M::Unpckhps => unpack(Permute::Zip2, 2),
        M::Punpckhqdq | M::Unpckhpd => unpack(Permute::Zip2, 3),
        M::Packsswb => VecOp::Pack(Narrowing::Sqxtn, 0, true),
        M::Packssdw => VecOp::Pack(Narrowing::Sqxtn, 1, true),
        M::Packuswb => VecOp::Pack(Narrowing::Sqxtun, 0, true),
        _ => return None,
    })
}

/// A shift of every lane, and the log2 of the lane's bytes.
fn shift(op: M) -> Option<(ShiftImm, u8)> {
    Some(match op {
        M::Psllw => (ShiftImm::Shl, 1),
        M::Pslld => (ShiftImm::Shl, 2),
        M::Psllq => (ShiftImm::Shl, 3),
        M::Psrlw => (ShiftImm::Ushr, 1),
        M::Psrld => (ShiftImm::Ushr, 2),
        M::Psrlq => (ShiftImm::Ushr, 3),
        M::Psraw => (ShiftImm::Sshr, 1),
        M::Psrad => (ShiftImm::Sshr, 2),
        _ => return None,
    })
}

/// An arithmetic operation: whether it takes all lanes, and binary64 ones.
fn arithmetic(op: M) -> Option<(FpOp, bool, bool)> {
    Some(match op {
        M::Addss => (FpOp::Add, false, false),
        M::Addsd => (FpOp::Add, false, true),
        M::Addps => (FpOp::Add, true, false),
        M::Addpd => (FpOp::Add, true, true),
        M::Subss => (FpOp::Sub, false, false),
        M::Subsd => (FpOp::Sub, false, true),
        M::Subps => (FpOp::Sub, true, false),
        M::Subpd => (FpOp::Sub, true, true),
        M::Mulss => (FpOp::Mul, false, false),
        M::Mulsd => (FpOp::Mul, false, true),
        M::Mulps => (FpOp::Mul, true, false),
        M::Mulpd => (FpOp::Mul, true, true),
        M::Divss => (FpOp::Div, false, false),
        M::Divsd => (FpOp::Div, false, true),
        M::Divps => (FpOp::Div, true, false),
        M::Divpd => (FpOp::Div, true, true),
        _ => return None,
    })
}

impl Front64<'_> {
    /// The low bits as another type, over zeros where it is wider.
    pub(super) fn bits(&mut self, to: Type, value: Value) -> Value {
        self.push(Op::Bits { to, value })
    }

    fn vec(&mut self, op: VecOp, a: Value, b: Value) -> Value {
        self.push(Op::Vec(op, a, b))
    }

    fn vec_unary(&mut self, op: VecUnary, a: Value) -> Value {
        self.push(Op::VecUnary(op, a))
    }

    fn zero(&mut self) -> Value {
        self.push(Op::Constant(Type::V128, 0))
    }

    /// The low `width` bytes of a vector over zeros.
    pub(super) fn low(&mut self, width: u8, value: Value) -> Value {
        match width {
            4 => {
                let zero = self.zero();
                self.vec(VecOp::MoveLow32, zero, value)
            }
            8 => self.vec_unary(VecUnary::Low64, value),
            _ => value,
        }
    }

    fn xmm(&self, n: u32) -> Option<usize> {
        let i = &self.insns[self.index];
        let r = (i.op_kind(n) == K::Register).then(|| i.op_register(n))?;
        r.is_xmm().then(|| r.number())
    }

    /// The address of the memory operand, which a full vector may only have
    /// at a multiple of its size unless the instruction says otherwise.
    fn vector_address(&mut self, aligned: bool) -> Value {
        let i = self.insns[self.index];
        let addr = self.address(&i);
        if aligned {
            let pc = i.ip();
            self.func.push(self.block, Op::Aligned { addr, pc });
        }
        addr
    }

    /// Operand `n` as a register's whole value, or `width` bytes of memory
    /// over zeros.
    fn vector(&mut self, n: u32, width: u8, aligned: bool) -> Option<Value> {
        if let Some(r) = self.xmm(n) {
            return Some(self.state.xmm[r]);
        }
        if self.insns[self.index].op_kind(n) != K::Memory {
            return None;
        }
        let addr = self.vector_address(aligned && width == 16);
        Some(self.load(Type::V128, width, addr))
    }

    fn stored(&mut self, width: u8, aligned: bool, value: Value) -> Option<()> {
        if self.insns[self.index].op0_kind() != K::Memory {
            return None;
        }
        let addr = self.vector_address(aligned && width == 16);
        self.store(addr, width, value);
        Some(())
    }

    /// Builds the current instruction, or nothing if it has no lowering.
    pub(super) fn simd(&mut self) -> Option<()> {
        let i = self.insns[self.index];
        let op = i.mnemonic();
        // A repeated MOVSD is a string instruction, and MMX has its own state.
        if i.is_string_instruction() || (0..i.op_count()).any(|n| i.op_register(n).is_mm()) {
            return None;
        }
        match op {
            M::Movups | M::Movupd | M::Movdqu => return self.whole(false),
            M::Movaps | M::Movapd | M::Movdqa | M::Movntps | M::Movntpd | M::Movntdq => {
                return self.whole(true);
            }
            M::Movd | M::Movq => return self.quad(if op == M::Movd { 4 } else { 8 }),
            M::Movss | M::Movsd => return self.scalar(if op == M::Movss { 4 } else { 8 }),
            M::Movlps | M::Movlpd | M::Movhps | M::Movhpd => {
                return self.half(matches!(op, M::Movhps | M::Movhpd));
            }
            M::Movmskps | M::Movmskpd | M::Pmovmskb | M::Pextrw => {
                let dst = gpr(i.op0_register());
                if !i.op0_register().is_gpr() || dst.bits < 32 {
                    return None;
                }
                let src = self.state.xmm[self.xmm(1)?];
                let op = match op {
                    M::Pmovmskb => VecToInt::ByteMask(true),
                    M::Pextrw => VecToInt::ExtractWord(i.immediate8() & 7),
                    _ => VecToInt::SignMask(op == M::Movmskpd),
                };
                let value = self.push(Op::VecToInt(op, src));
                self.state.regs[dst.index] = self.unary(IntUnary::Widen, value);
                return Some(());
            }
            _ => {}
        }
        let dst = self.xmm(0)?;
        let old = self.state.xmm[dst];
        let immediate = || i.immediate8();
        self.state.xmm[dst] = if let Some(op) = binary(op) {
            let src = self.vector(1, 16, true)?;
            // Both idioms are independent of the register's old value.
            if src == old && matches!(op, VecOp::Xor(_) | VecOp::Same(Same::Sub, ..)) {
                self.zero()
            } else {
                self.vec(op, old, src)
            }
        } else if let Some((op, log2)) = shift(op) {
            if i.op1_kind() == K::Immediate8 {
                self.vec_unary(VecUnary::ShiftImm(op, log2, immediate(), true), old)
            } else {
                let count = self.vector(1, 16, true)?;
                self.vec(VecOp::Shift(op, log2, true), old, count)
            }
        } else if let Some((op, packed, double)) = arithmetic(op) {
            let width = if packed { 16 } else { 4 << u8::from(double) };
            let src = self.vector(1, width, true)?;
            self.arithmetic(op, packed, double, old, src)
        } else {
            match op {
                M::Pslldq | M::Psrldq => {
                    self.vec_unary(VecUnary::ShiftBytes(op == M::Pslldq, immediate()), old)
                }
                M::Movhlps | M::Movlhps => {
                    let high = op == M::Movlhps;
                    let src = self.state.xmm[self.xmm(1)?];
                    self.vec(VecOp::Insert64(high, !high), old, src)
                }
                M::Pinsrw => {
                    // The register form reads the low word of a dword.
                    let word = if i.op1_kind() == K::Memory {
                        let addr = self.address(&i);
                        self.load(Type::I32, 2, addr)
                    } else {
                        let whole = self.state.regs[gpr(i.op1_register()).index];
                        self.unary(IntUnary::Low32, whole)
                    };
                    let word = self.bits(Type::V128, word);
                    self.vec(VecOp::InsertWord(immediate() & 7, true), old, word)
                }
                M::Pshufd | M::Pshufhw | M::Pshuflw => {
                    let src = self.vector(1, 16, true)?;
                    let op = match op {
                        M::Pshufd => VecUnary::Shuffle(2, immediate(), true),
                        _ => VecUnary::ShuffleWords(op == M::Pshufhw, immediate()),
                    };
                    self.vec_unary(op, src)
                }
                M::Shufps | M::Shufpd => {
                    let src = self.vector(1, 16, true)?;
                    let op = if op == M::Shufps {
                        VecOp::Shufps(immediate())
                    } else {
                        VecOp::Shufpd(immediate())
                    };
                    self.vec(op, old, src)
                }
                _ => return None,
            }
        };
        Some(())
    }

    /// A move of a whole vector.
    fn whole(&mut self, aligned: bool) -> Option<()> {
        if let Some(dst) = self.xmm(0) {
            self.state.xmm[dst] = self.vector(1, 16, aligned)?;
            return Some(());
        }
        let value = self.state.xmm[self.xmm(1)?];
        self.stored(16, aligned, value)
    }

    /// MOVD and MOVQ, which clear the rest of an XMM register.
    fn quad(&mut self, width: u8) -> Option<()> {
        let i = self.insns[self.index];
        let ty = super::word(width);
        if let Some(dst) = self.xmm(0) {
            self.state.xmm[dst] = if i.op1_register().is_gpr() {
                let whole = self.state.regs[gpr(i.op1_register()).index];
                let value = if width == 4 {
                    self.unary(IntUnary::Low32, whole)
                } else {
                    whole
                };
                self.bits(Type::V128, value)
            } else {
                let value = self.vector(1, width, false)?;
                if i.op1_kind() == K::Memory {
                    value
                } else {
                    self.low(width, value)
                }
            };
            return Some(());
        }
        let value = self.state.xmm[self.xmm(1)?];
        if !i.op0_register().is_gpr() {
            return self.stored(width, false, value);
        }
        let mut value = self.bits(ty, value);
        if width == 4 {
            value = self.unary(IntUnary::Widen, value);
        }
        self.state.regs[gpr(i.op0_register()).index] = value;
        Some(())
    }

    /// MOVSS and MOVSD. Only a load clears the other lanes.
    fn scalar(&mut self, width: u8) -> Option<()> {
        let Some(dst) = self.xmm(0) else {
            let value = self.state.xmm[self.xmm(1)?];
            return self.stored(width, false, value);
        };
        let src = self.vector(1, width, false)?;
        self.state.xmm[dst] = if self.xmm(1).is_none() {
            src
        } else {
            self.lane(width, self.state.xmm[dst], src)
        };
        Some(())
    }

    /// MOVLPS, MOVHPS and their binary64 names, always with memory.
    fn half(&mut self, high: bool) -> Option<()> {
        let Some(dst) = self.xmm(0) else {
            let mut value = self.state.xmm[self.xmm(1)?];
            if high {
                value = self.vec_unary(VecUnary::High64, value);
            }
            return self.stored(8, false, value);
        };
        if self.insns[self.index].op1_kind() != K::Memory {
            return None;
        }
        let src = self.vector(1, 8, false)?;
        self.state.xmm[dst] = self.vec(VecOp::Insert64(high, false), self.state.xmm[dst], src);
        Some(())
    }

    /// `old` with the low lane of `value`.
    fn lane(&mut self, width: u8, old: Value, value: Value) -> Value {
        let op = if width == 4 {
            VecOp::MoveLow32
        } else {
            VecOp::Insert64(false, false)
        };
        self.vec(op, old, value)
    }

    fn arithmetic(&mut self, op: FpOp, packed: bool, double: bool, a: Value, b: Value) -> Value {
        if packed {
            return self.push(Op::SsePackedFp {
                op,
                double,
                a,
                b,
                proved: false,
            });
        }
        if !double {
            let result = self.push(Op::Fp32(op, a, b));
            return self.lane(4, a, result);
        }
        let (x, y) = (self.bits(Type::F64, a), self.bits(Type::F64, b));
        let result = self.push(Op::SseFp64(op, x, y));
        let result = self.bits(Type::V128, result);
        self.lane(8, a, result)
    }
}
