//! The memory commit precedes all register and flag effects of a locked op.
//! Private memory has a single writer. Sparse locked stores use checked word atomics.
use super::{
    abi::{
        ADJUST, CARRY, EA, FLAGS, OVERFLOW, PARITY, PTR, ZERO, accept_flags, imm, pinned,
        publish_flags, r,
    },
    lower::{Lower, NZCV, nibble},
};
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::{Asr, Lsl, Lsr},
        Size::{W, X},
    },
    translate::front::amd64::{Gpr, Instruction, K, M, RflagsBits as F, gpr, width},
};

pub(super) fn low(index: usize, bits: u32) -> Gpr {
    Gpr {
        index,
        bits,
        shift: 0,
    }
}

impl Lower<'_> {
    // Only the guest owner can mutate memory. The wide form stages both
    // halves and the comparison until its write cycle has completed.
    pub fn compare_pair(&mut self, i: &Instruction) {
        self.address(i);
        if i.mnemonic() == M::Cmpxchg8b {
            self.memory(r(0), 8, false, self.proven(i, 8));
            self.a.emit_all(&[
                a::mov(W, r(1), pinned(0)),
                a::bfi(X, r(1), pinned(2), 32, 32),
                a::mov(W, r(2), pinned(3)),
                a::bfi(X, r(2), pinned(1), 32, 32),
                a::cmp(X, r(0), r(1), Lsl, 0),
                a::cset(W, r(4), Cond::Eq),
                a::csel(X, r(2), r(2), r(0), Cond::Eq),
            ]);
            self.memory(r(2), 8, true, self.proven(i, 8));
            let equal = self.a.label();
            self.a.cbz(W, true, r(4), equal);
            self.a.emit_all(&[
                a::mov(W, pinned(0), r(0)),
                a::lsr_imm(X, pinned(2), r(0), 32),
            ]);
            self.a.bind(equal);
        } else {
            self.a.emit(a::and_imm(X, r(6), EA, 15));
            self.a.cbz(X, true, r(6), self.slow);
            self.transfer(
                a::ldp(X, a::Index::Offset, r(0), r(1), PTR, 0),
                16,
                false,
                self.proven(i, 16),
            );
            self.a.emit_all(&[
                a::cmp(X, r(0), pinned(0), Lsl, 0),
                a::ccmp(X, r(1), pinned(2), 0, Cond::Eq),
                a::cset(W, r(4), Cond::Eq),
                a::csel(X, r(2), pinned(3), r(0), Cond::Eq),
                a::csel(X, r(3), pinned(1), r(1), Cond::Eq),
            ]);
            self.transfer(
                a::stp(X, a::Index::Offset, r(2), r(3), PTR, 0),
                16,
                true,
                self.proven(i, 16),
            );
            self.a
                .emit_all(&[a::mov(X, pinned(0), r(0)), a::mov(X, pinned(2), r(1))]);
        }
        self.a.emit(a::bfi(X, FLAGS, r(4), ZERO, 1));
    }

    pub fn atomic(&mut self, i: &Instruction) {
        let bits = width(i);
        let bytes = bits / 8;
        let op = i.mnemonic();
        let src = gpr(i.op1_register());
        self.address(i);
        self.read(src, r(1));
        if op == M::Cmpxchg {
            self.read(low(0, bits), r(3));
        }
        self.memory(r(0), bytes, false, self.proven(i, bytes));
        match op {
            M::Cmpxchg => self.a.emit_all(&[
                a::cmp(X, r(0), r(3), Lsl, 0),
                a::csel(X, r(2), r(1), r(0), Cond::Eq),
            ]),
            M::Xadd => self.a.emit(a::add(X, r(2), r(0), r(1), Lsl, 0)),
            _ => self.a.emit(a::mov(X, r(2), r(1))),
        }
        self.memory(r(2), bytes, true, self.proven(i, bytes));
        if op == M::Cmpxchg {
            let equal = self.a.label();
            self.a.emit(a::cmp(X, r(0), r(3), Lsl, 0));
            self.a.b_cond(Cond::Eq, equal);
            self.write(low(0, bits), r(0));
            self.a.bind(equal);
            self.a
                .emit_all(&[a::mov(X, r(1), r(0)), a::mov(X, r(0), r(3))]);
            self.alu(M::Cmp, bits);
        } else {
            self.write(src, r(0));
            if op == M::Xadd {
                self.alu(M::Add, bits)
            }
        }
    }

    pub fn shift(&mut self, i: &Instruction) {
        let bits = width(i);
        let op = i.mnemonic();
        if self.want == 0
            && bits >= 32
            && matches!(op, M::Shl | M::Shr | M::Sar)
            && i.op0_kind() == K::Register
        {
            let size = if bits == 64 { X } else { W };
            let dst = pinned(gpr(i.op0_register()).index);
            if !matches!(i.op1_kind(), K::Register | K::Memory) {
                let count = (i.immediate(1) as u32) & (bits - 1);
                self.keep_result(dst);
                let word = match op {
                    M::Shl => a::lsl_imm(size, dst, dst, count),
                    M::Sar => a::asr_imm(size, dst, dst, count),
                    _ => a::lsr_imm(size, dst, dst, count),
                };
                self.a.emit(word);
            } else {
                let shift = match op {
                    M::Shl => Lsl,
                    M::Sar => Asr,
                    _ => Lsr,
                };
                let count = if i.op1_kind() == K::Register {
                    let c = gpr(i.op1_register());
                    debug_assert_eq!(c.shift, 0);
                    pinned(c.index)
                } else {
                    self.source(i, 1, r(1));
                    r(1)
                };
                self.a.emit(a::shiftv(size, shift, dst, dst, count));
            }
            return;
        }
        if matches!(op, M::Shl | M::Shr | M::Sar)
            && !matches!(i.op1_kind(), K::Register | K::Memory)
            && let count = i.immediate(1) as u32 & if bits == 64 { 63 } else { 31 }
            && (1..bits).contains(&count)
        {
            return self.constant_shift(i, bits, count);
        }
        if matches!(op, M::Shl | M::Shr | M::Sar) && bits >= 32 && i.op0_kind() == K::Register {
            return self.variable_shift(i, bits);
        }
        self.source(i, 0, r(0));
        // The count comes from CL or an immediate. Only its low bits matter.
        let count = self.alu_input(i, 1, false);
        self.stage_flags(i);
        let a = &mut self.a;
        let finish = a.label();
        let many = a.label();
        a.emit_all(&[
            a::mov(X, r(2), r(0)),
            a::and_imm(X, r(1), count, if bits == 64 { 63 } else { 31 }),
        ]);
        a.cbz(X, false, r(1), finish);
        if matches!(op, M::Rcl | M::Rcr) {
            let again = a.label();
            // Nothing in the loop changes NZCV.
            a.emit(a::cmp_imm(X, r(1), 1, false));
            a.bind(again);
            if op == M::Rcl {
                a.emit_all(&[
                    a::lsr_imm(X, r(3), r(2), bits - 1),
                    a::lsl_imm(X, r(2), r(2), 1),
                    a::bfxil(X, r(2), FLAGS, CARRY, 1),
                ]);
            } else {
                a.emit_all(&[
                    a::ubfx(X, r(4), FLAGS, CARRY, 1),
                    a::mov(X, r(3), r(2)),
                    a::lsr_imm(X, r(2), r(2), 1),
                    a::bfi(X, r(2), r(4), bits - 1, 1),
                ]);
            }
            a.emit_all(&[
                a::bfi(X, FLAGS, r(3), CARRY, 1),
                a::sub_imm(X, r(1), r(1), 1, false),
            ]);
            a.cbz(X, true, r(1), again);
            a.b_cond(Cond::Ne, finish);
            a.emit_all(&[
                a::eor(X, r(3), r(0), r(2), Lsl, 0),
                a::lsr_imm(X, r(3), r(3), bits - 1),
                a::bfi(X, FLAGS, r(3), OVERFLOW, 1),
            ]);
            a.bind(finish);
            self.commit_result(i);
            return;
        }
        let rotate = matches!(op, M::Rol | M::Ror);
        if rotate {
            // Repeat the narrow lane so RORV wraps at its logical width.
            let mut lane = bits;
            while lane < 64 {
                a.emit(a::orr(X, r(0), r(0), r(0), Lsl, lane));
                lane *= 2;
            }
            if op == M::Rol {
                a.emit(a::sub(X, r(3), Reg::ZR, r(1), Lsl, 0))
            }
            a.emit(a::rorv(
                X,
                r(2),
                r(0),
                if op == M::Rol { r(3) } else { r(1) },
            ));
            a.emit(a::lsr_imm(
                X,
                r(3),
                r(2),
                if op == M::Rol { 0 } else { bits - 1 },
            ));
        } else {
            let shift = match op {
                M::Shl => Lsl,
                M::Sar => Asr,
                _ => Lsr,
            };
            if op == M::Sar && bits < 64 {
                a.emit(a::sbfx(X, r(0), r(0), 0, bits))
            }
            a.emit_all(&[
                a::sub_imm(X, r(3), r(1), 1, false),
                a::shiftv(X, shift, r(3), r(0), r(3)),
                a::shiftv(X, shift, r(2), r(0), r(1)),
            ]);
            if op == M::Shl {
                a.emit(a::lsr_imm(X, r(3), r(3), bits - 1))
            }
        }
        a.emit_all(&[
            a::bfi(X, FLAGS, r(3), CARRY, 1),
            a::cmp_imm(X, r(1), 1, false),
        ]);
        a.b_cond(Cond::Ne, many);
        let mut overflow = r(4);
        match op {
            M::Sar => overflow = Reg::ZR,
            M::Shr => a.emit(a::lsr_imm(X, r(4), r(0), bits - 1)),
            M::Ror => a.emit(a::eor(X, r(4), r(3), r(2), Lsr, bits - 2)),
            _ => a.emit(a::eor(X, r(4), r(3), r(2), Lsr, bits - 1)),
        }
        a.emit(a::bfi(X, FLAGS, overflow, OVERFLOW, 1));
        a.bind(many);
        if !rotate {
            self.result_flags(bits)
        }
        self.a.bind(finish);
        self.keep_result(r(2));
        self.commit_result(i);
    }

    /// Shift a register in place. A count of zero keeps every flag, and only
    /// a count of one defines OF.
    fn variable_shift(&mut self, i: &Instruction, bits: u32) {
        let op = i.mnemonic();
        let size = if bits == 64 { X } else { W };
        let reg = gpr(i.op0_register());
        let z = pinned(reg.index);
        let count = self.alu_input(i, 1, false);
        let done = self.a.label();
        self.a.emit(a::and_imm(W, r(1), count, u64::from(bits - 1)));
        // A dword result extends even if the count is zero.
        self.read(reg, z);
        let shift = match op {
            M::Shl => Lsl,
            M::Sar => Asr,
            _ => Lsr,
        };
        self.a.cbz(W, false, r(1), done);
        // The last step leaves the carry.
        self.a.emit_all(&[
            a::sub_imm(W, r(2), r(1), 1, false),
            a::shiftv(size, shift, r(2), z, r(2)),
        ]);
        self.last_step(op, bits, r(2), z);
        let want = self.want;
        self.want &= !F::OF;
        self.insert_flags(r(3));
        self.parity(z);
        self.want = want;
        if want & F::OF != 0 {
            self.a.emit(a::sub_imm(W, r(1), r(1), 1, false));
            self.a.cbz(W, true, r(1), done);
            self.a.emit_all(&[
                a::lsr_imm(W, r(3), r(3), NZCV + OVERFLOW),
                a::bfi(X, FLAGS, r(3), OVERFLOW, 1),
            ]);
        }
        self.a.bind(done);
    }

    /// Shift `x` by one into `z`, and leave the flags of a shift by one in
    /// the NZCV layout in x3.
    fn last_step(&mut self, op: M, bits: u32, x: Reg, z: Reg) {
        let size = if bits == 64 { X } else { W };
        if op == M::Shl {
            return self
                .a
                .emit_all(&[a::adds(size, z, x, x, Lsl, 0), a::mrs_nzcv(r(3))]);
        }
        self.a.emit_all(&[
            if op == M::Sar {
                a::asr_imm(size, z, x, 1)
            } else {
                a::lsr_imm(size, z, x, 1)
            },
            a::adds(size, Reg::ZR, Reg::ZR, z, Lsl, 0),
            a::mrs_nzcv(r(3)),
            a::bfi(W, r(3), x, NZCV + CARRY, 1),
        ]);
        if op == M::Shr && self.want & F::OF != 0 {
            self.a.emit_all(&[
                a::lsr_imm(size, r(4), x, bits - 1),
                a::bfi(W, r(3), r(4), NZCV + OVERFLOW, 1),
            ]);
        }
    }

    /// The count is not zero and stays below the operand width.
    fn constant_shift(&mut self, i: &Instruction, bits: u32, count: u32) {
        let x = self.alu_input(i, 0, false);
        self.stage_flags(i);
        let op = i.mnemonic();
        if bits >= 32 && i.op0_kind() == K::Register {
            self.keep_result(x);
            return self.shift_result(op, bits, count, x, x);
        }
        self.shift_result(op, bits, count, x, r(2));
        self.keep_result(r(2));
        self.commit_result(i);
    }

    /// Shift `x` into `z` and define the wanted flags. Clobbers x1.
    pub fn shift_result(&mut self, op: M, bits: u32, count: u32, x: Reg, z: Reg) {
        let size = if bits == 64 { X } else { W };
        let result = self.want & (F::ZF | F::SF) != 0;
        if op == M::Shl {
            if result || self.want & F::OF != 0 {
                // Doubling the last step but one at the top of a word or
                // doubleword gives all of NZCV.
                let up = 32u32.saturating_sub(bits) + count - 1;
                let (last, to) = if bits < 32 {
                    (r(3), Reg::ZR)
                } else {
                    (r(1), z)
                };
                if bits < 32 {
                    self.a.emit(a::lsl_imm(W, z, x, count));
                }
                let from = if up == 0 { x } else { last };
                // A narrow destination never overlaps its source.
                if up != 0 {
                    self.a.emit(a::lsl_imm(size, last, x, up));
                }
                self.a.emit(a::adds(size, to, from, from, Lsl, 0));
                self.pack(false);
            } else {
                self.carry(x, bits - count);
                self.a.emit(a::lsl_imm(size, z, x, count));
            }
            return self.parity(z);
        }
        let signed = op == M::Sar;
        let carry = self.want & F::CF != 0;
        let alone = nibble(self.want) == 1 << CARRY;
        if alone {
            self.carry(x, count - 1);
        } else if carry {
            self.a.emit(a::ubfx(X, r(1), x, count - 1, 1));
        }
        self.a.emit(if signed {
            a::sbfx(size, z, x, count, bits - count)
        } else {
            a::ubfx(size, z, x, count, bits - count)
        });
        // Only a logical shift by one can overflow.
        let overflow = self.want & F::OF != 0 && !signed;
        if nibble(self.want) != 0 && !alone {
            let align = 32u32.saturating_sub(bits);
            self.a.emit_all(&[
                a::adds(size, Reg::ZR, Reg::ZR, z, Lsl, align),
                a::mrs_nzcv(r(3)),
            ]);
            if carry {
                self.a.emit(a::bfi(W, r(3), r(1), NZCV + CARRY, 1));
            }
            if overflow {
                // The old sign bit has moved down by one.
                self.a.emit_all(&[
                    a::ubfx(X, r(4), z, bits - 2, 1),
                    a::bfi(W, r(3), r(4), NZCV + OVERFLOW, 1),
                ]);
            }
            self.insert_flags(r(3));
        }
        self.parity(z);
    }

    /// CF is bit `at` of `from`, if anything needs it.
    fn carry(&mut self, from: Reg, at: u32) {
        if self.want & F::CF != 0 {
            self.a.emit_all(&[
                a::ubfx(X, r(3), from, at, 1),
                a::bfi(X, FLAGS, r(3), CARRY, 1),
            ]);
        }
    }

    /// A signed dword product overflows exactly when sign extension
    /// of its low half does not recover the full product in x2.
    pub fn product_flags(&mut self) {
        self.a
            .emit_all(&[a::sbfx(X, r(3), r(2), 0, 32), a::cmp(X, r(2), r(3), Lsl, 0)]);
        self.product_overflow();
    }

    /// CF and OF are equal and adjacent.
    fn product_overflow(&mut self) {
        let (at, width) = match self.want & (F::CF | F::OF) {
            0 => return,
            F::CF => (CARRY, 1),
            F::OF => (OVERFLOW, 1),
            _ => (OVERFLOW, 2),
        };
        self.a.emit_all(&[
            a::csetm(X, r(3), Cond::Ne),
            a::bfi(X, FLAGS, r(3), at, width),
        ]);
    }

    pub fn multiply(&mut self, i: &Instruction) {
        let bits = width(i);
        let signed = i.mnemonic() == M::Imul;
        let wide = i.op_count() == 1;
        if !wide && (bits == 32 || bits == 64 && self.want == 0) {
            let size = if bits == 64 { X } else { W };
            let last = i.op_count() - 1;
            let mut inputs = [r(1), r(0)];
            for (n, x) in [last, last - 1].into_iter().zip(&mut inputs) {
                if i.op_kind(n) == K::Register {
                    *x = pinned(gpr(i.op_register(n)).index);
                } else {
                    self.source(i, n, *x);
                }
            }
            let dst = pinned(gpr(i.op0_register()).index);
            if self.want == 0 && self.keep.is_none() {
                self.a.emit(a::mul(size, dst, inputs[1], inputs[0]));
            } else {
                self.a.emit(a::smull(r(2), inputs[1], inputs[0]));
                self.keep_result(r(2));
                if self.want != 0 {
                    self.product_flags();
                }
                self.a.emit(a::mov(W, dst, r(2)));
            }
            return;
        }
        if wide {
            self.source(i, 0, r(1));
            self.read(low(0, bits), r(0));
        } else {
            self.source(i, i.op_count() - 1, r(1));
            self.source(i, i.op_count() - 2, r(0));
        }
        let a = &mut self.a;
        if signed && bits < 64 {
            for x in [r(0), r(1)] {
                a.emit(a::sbfx(X, x, x, 0, bits))
            }
        }
        a.emit(a::mul(X, r(2), r(0), r(1)));
        if bits == 64 {
            a.emit(if signed {
                a::smulh(r(3), r(0), r(1))
            } else {
                a::umulh(r(3), r(0), r(1))
            });
        } else {
            a.emit(if signed {
                a::asr_imm(X, r(3), r(2), bits)
            } else {
                a::lsr_imm(X, r(3), r(2), bits)
            });
        }
        if self.want != 0 {
            if signed {
                a.emit_all(&[
                    a::sbfx(X, r(4), r(2), bits - 1, 1),
                    a::cmp(X, r(3), r(4), Lsl, 0),
                ]);
            } else {
                a.emit(a::cmp_imm(X, r(3), 0, false))
            }
            a.emit_all(&[
                a::csetm(X, r(4), Cond::Ne),
                a::bfi(X, FLAGS, r(4), OVERFLOW, 2),
            ]);
        }
        if wide {
            self.write(low(0, bits.max(16)), r(2));
            if bits != 8 {
                self.write(low(2, bits), r(3))
            }
        } else {
            self.write(gpr(i.op0_register()), r(2))
        }
    }

    pub fn extend_dividend(&mut self, i: &Instruction) {
        let size = if i.mnemonic() == M::Cqo { X } else { W };
        self.a.emit(a::asr_imm(
            size,
            r(21),
            r(19),
            if size == X { 63 } else { 31 },
        ));
    }

    pub fn divide(&mut self, i: &Instruction) {
        let bits = width(i);
        let signed = i.mnemonic() == M::Idiv;
        self.source(i, 0, r(1));
        self.read(low(0, bits.max(16)), r(0));
        let a = &mut self.a;
        a.cbz(X, false, r(1), self.slow);
        if bits < 64 {
            if bits != 8 {
                a.emit(a::bfi(X, r(0), r(21), bits, bits))
            }
            if signed {
                if bits < 32 {
                    a.emit(a::sbfx(X, r(0), r(0), 0, bits * 2))
                }
                a.emit(a::sbfx(X, r(1), r(1), 0, bits));
            }
            a.emit(if signed {
                a::sdiv(X, r(2), r(0), r(1))
            } else {
                a::udiv(X, r(2), r(0), r(1))
            });
            a.emit(if signed {
                a::sbfx(X, r(4), r(2), 0, bits)
            } else {
                a::ubfx(X, r(4), r(2), 0, bits)
            });
            a.emit(a::cmp(X, r(2), r(4), Lsl, 0));
            a.b_cond(Cond::Ne, self.slow);
            a.emit(a::msub(X, r(3), r(1), r(2), r(0)));
        } else {
            // Divide unsigned magnitudes, retaining the original dividend
            // sign for the remainder. RDX:RAX stays live through every check.
            a.emit(a::mov(X, r(3), r(21)));
            if signed {
                let positive = a.label();
                a.emit_all(&[
                    a::eor(X, r(5), r(3), r(1), Lsl, 0),
                    a::asr_imm(X, r(4), r(1), 63),
                    a::eor(X, r(1), r(1), r(4), Lsl, 0),
                    a::sub(X, r(1), r(1), r(4), Lsl, 0),
                ]);
                a.tbz(false, r(3), 63, positive);
                a.emit_all(&[
                    a::subs(X, r(0), Reg::ZR, r(0), Lsl, 0),
                    a::sbcs(X, r(3), Reg::ZR, r(3)),
                ]);
                a.bind(positive);
            }
            let wide = a.label();
            let finish = a.label();
            a.cbz(X, true, r(3), wide);
            a.emit_all(&[
                a::udiv(X, r(2), r(0), r(1)),
                a::msub(X, r(3), r(1), r(2), r(0)),
            ]);
            a.b(finish);
            a.bind(wide);
            a.emit(a::cmp(X, r(3), r(1), Lsl, 0));
            a.b_cond(Cond::Hs, self.slow);
            imm(a, r(6), 64);
            a.emit(a::mov(X, r(2), r(0)));
            let step = a.label();
            let take = a.label();
            let next = a.label();
            a.bind(step);
            a.emit_all(&[
                a::adds(X, r(2), r(2), r(2), Lsl, 0),
                a::adcs(X, r(3), r(3), r(3)),
            ]);
            a.b_cond(Cond::Hs, take);
            a.emit(a::cmp(X, r(3), r(1), Lsl, 0));
            a.b_cond(Cond::Lo, next);
            a.bind(take);
            a.emit_all(&[
                a::sub(X, r(3), r(3), r(1), Lsl, 0),
                a::add_imm(X, r(2), r(2), 1, false),
            ]);
            a.bind(next);
            a.emit(a::sub_imm(X, r(6), r(6), 1, false));
            a.cbz(X, true, r(6), step);
            a.bind(finish);
            if signed {
                imm(a, r(4), i64::MAX as u64);
                a.emit_all(&[
                    a::add(X, r(4), r(4), r(5), Lsr, 63),
                    a::cmp(X, r(2), r(4), Lsl, 0),
                ]);
                a.b_cond(Cond::Hi, self.slow);
                for (v, s) in [(r(2), r(5)), (r(3), r(21))] {
                    a.emit_all(&[
                        a::asr_imm(X, r(4), s, 63),
                        a::eor(X, v, v, r(4), Lsl, 0),
                        a::sub(X, v, v, r(4), Lsl, 0),
                    ]);
                }
            }
        }
        self.write(low(0, bits), r(2));
        self.write(
            if bits == 8 {
                gpr(crate::translate::front::amd64::R::AH)
            } else {
                low(2, bits)
            },
            r(3),
        );
    }
}

impl Lower<'_> {
    pub fn bit(&mut self, i: &Instruction) {
        let bits = width(i);
        let op = i.mnemonic();
        if op == M::Bt && i.op0_kind() == K::Register && i.op1_kind() != K::Register {
            if self.want != 0 {
                let from = pinned(gpr(i.op0_register()).index);
                self.a.emit_all(&[
                    a::ubfx(X, r(3), from, i.immediate(1) as u32 & (bits - 1), 1),
                    a::bfi(X, FLAGS, r(3), CARRY, 1),
                ]);
            }
            return;
        }
        self.source(i, 1, r(1));
        if i.op0_kind() == K::Memory {
            self.address(i);
            self.elide = false;
            if i.op1_kind() == K::Register {
                self.a.emit_all(&[
                    a::sbfx(
                        X,
                        r(4),
                        r(1),
                        bits.trailing_zeros(),
                        bits - bits.trailing_zeros(),
                    ),
                    a::add(X, EA, EA, r(4), Lsl, bits.trailing_zeros() - 3),
                ]);
            }
            self.memory(r(0), bits / 8, false, false);
        } else {
            self.read(gpr(i.op0_register()), r(0));
        }
        self.a.emit_all(&[
            a::and_imm(X, r(1), r(1), u64::from(bits - 1)),
            a::shiftv(X, Lsr, r(3), r(0), r(1)),
        ]);
        if op != M::Bt {
            let emit = match op {
                M::Bts => a::orr,
                M::Btr => a::bic,
                _ => a::eor,
            };
            self.a.emit_all(&[
                a::movz(X, r(4), 1, 0),
                a::shiftv(X, Lsl, r(4), r(4), r(1)),
                emit(X, r(2), r(0), r(4), Lsl, 0),
            ]);
            if i.op0_kind() == K::Memory {
                self.memory(r(2), bits / 8, true, false);
            } else {
                self.write(gpr(i.op0_register()), r(2));
            }
        }
        if self.want != 0 {
            self.a.emit(a::bfi(X, FLAGS, r(3), CARRY, 1));
        }
    }

    pub fn scan(&mut self, i: &Instruction) {
        let op = i.mnemonic();
        let bits = width(i);
        let size = if bits == 64 { X } else { W };
        self.source(i, 1, r(0));
        let a = &mut self.a;
        let done = a.label();
        a.emit(a::cmp_imm(X, r(0), 0, false));
        if op == M::Popcnt {
            let v = a::VReg::new(0);
            a.emit_all(&[
                a::movz(W, r(3), 1, 0),
                // The bits above the byte clear AF.
                a::bfi(X, FLAGS, r(3), PARITY, ADJUST + 8 - PARITY),
                a::cset(W, r(3), Cond::Eq),
                a::lsl_imm(W, r(3), r(3), ZERO),
                a::bfi(X, FLAGS, r(3), 0, 4),
                a::fmov_to_v(X, v, r(0)),
                0x0e20_5800, // cnt v0.8b,v0.8b
                a::uaddlv(a::Arr::B8, v, v),
                a::vumov(1, r(2), v, 0),
            ]);
        } else {
            let count = matches!(op, M::Tzcnt | M::Lzcnt);
            a.emit_all(&[
                a::cset(W, r(3), Cond::Eq),
                a::bfi(X, FLAGS, r(3), if count { CARRY } else { ZERO }, 1),
            ]);
            if !count {
                a.b_cond(Cond::Eq, done);
            }
            if matches!(op, M::Bsf | M::Tzcnt) {
                if bits == 16 {
                    a.emit(a::orr_imm(W, r(0), r(0), 1 << 16));
                }
                a.emit(a::rbit(size, r(0), r(0)));
            }
            a.emit(a::clz(size, r(2), r(0)));
            if op == M::Bsr {
                a.emit(a::eor_imm(
                    size,
                    r(2),
                    r(2),
                    if bits == 64 { 63 } else { 31 },
                ));
            }
            if op == M::Lzcnt && bits == 16 {
                a.emit(a::sub_imm(W, r(2), r(2), 16, false));
            }
            if count {
                a.emit_all(&[
                    a::cmp_imm(W, r(2), 0, false),
                    a::cset(W, r(3), Cond::Eq),
                    a::bfi(X, FLAGS, r(3), ZERO, 1),
                ]);
            }
        }
        self.write(gpr(i.op0_register()), r(2));
        self.a.bind(done);
    }

    pub fn flag_control(&mut self, i: &Instruction) {
        let a = &mut self.a;
        match i.mnemonic() {
            M::Stc => a.emit(a::orr_imm(X, FLAGS, FLAGS, 1 << CARRY)),
            M::Clc => a.emit(a::and_imm(X, FLAGS, FLAGS, !(1 << CARRY))),
            M::Cmc => a.emit(a::eor_imm(X, FLAGS, FLAGS, 1 << CARRY)),
            M::Std => a.emit(a::orr_imm(X, FLAGS, FLAGS, 1 << 10)),
            M::Cld => a.emit(a::and_imm(X, FLAGS, FLAGS, !(1 << 10))),
            M::Lahf | M::Sahf => {
                // SAHF keeps OF, so it needs the other flags in place too.
                let lahf = i.mnemonic() == M::Lahf;
                publish_flags(a, if lahf { r(0) } else { FLAGS });
                imm(a, r(1), 0xd5);
                if lahf {
                    a.emit_all(&[
                        a::and(W, r(0), r(0), r(1), Lsl, 0),
                        a::orr_imm(W, r(0), r(0), 2),
                        a::bfi(X, pinned(0), r(0), 8, 8),
                    ]);
                } else {
                    a.emit_all(&[
                        a::bic(X, FLAGS, FLAGS, r(1), Lsl, 0),
                        a::and(X, r(0), r(1), pinned(0), Lsr, 8),
                        a::orr(X, FLAGS, FLAGS, r(0), Lsl, 0),
                    ]);
                    accept_flags(a, r(0));
                }
            }
            _ => unreachable!(),
        }
    }

    pub fn exchange(&mut self, i: &Instruction) {
        let dst = gpr(i.op0_register());
        let src = gpr(i.op1_register());
        self.read(dst, r(0));
        self.read(src, r(1));
        match i.mnemonic() {
            M::Xchg => {
                self.write(dst, r(1));
                self.write(src, r(0));
            }
            M::Xadd => {
                self.alu(M::Add, dst.bits);
                self.write(src, r(0));
                self.write(dst, r(2));
            }
            _ => {
                let mismatch = self.a.label();
                let done = self.a.label();
                let acc = low(0, dst.bits);
                self.read(acc, r(3));
                self.a.emit(a::cmp(X, r(3), r(0), Lsl, 0));
                self.a.b_cond(Cond::Ne, mismatch);
                self.write(dst, r(1));
                self.a.b(done);
                self.a.bind(mismatch);
                self.write(acc, r(0));
                self.a.bind(done);
                self.a
                    .emit_all(&[a::mov(X, r(1), r(0)), a::mov(X, r(0), r(3))]);
                self.alu(M::Cmp, dst.bits);
            }
        }
    }

    pub fn double_shift(&mut self, i: &Instruction) {
        let bits = width(i);
        let left = i.mnemonic() == M::Shld;
        self.source(i, 0, r(0));
        self.source(i, 1, r(1));
        self.source(i, 2, r(4));
        self.stage_flags(i);
        let a = &mut self.a;
        let done = a.label();
        let many = a.label();
        a.emit_all(&[
            a::mov(X, r(2), r(0)),
            a::and_imm(X, r(4), r(4), if bits == 64 { 63 } else { 31 }),
        ]);
        a.cbz(X, false, r(4), done);
        if bits == 16 {
            if left {
                a.emit(a::orr(W, r(1), r(1), r(0), Lsl, 16));
            } else {
                a.emit(a::orr(W, r(1), r(0), r(1), Lsl, 16));
            }
            if left {
                a.emit(a::sub(W, r(4), Reg::ZR, r(4), Lsl, 0));
            }
            a.emit(a::rorv(W, r(2), r(1), r(4)));
            if left {
                a.emit_all(&[
                    a::mov(W, r(3), r(2)),
                    a::lsr_imm(W, r(2), r(2), 16),
                    a::sub(W, r(4), Reg::ZR, r(4), Lsl, 0),
                ]);
            } else {
                a.emit(a::lsr_imm(W, r(3), r(2), 31));
            }
        } else {
            let size = if bits == 64 { X } else { W };
            let (dir, other) = if left { (Lsl, Lsr) } else { (Lsr, Lsl) };
            a.emit_all(&[
                a::sub_imm(size, r(3), r(4), 1, false),
                a::shiftv(size, dir, r(3), r(0), r(3)),
                a::shiftv(size, dir, r(2), r(0), r(4)),
                a::sub(size, r(6), Reg::ZR, r(4), Lsl, 0),
                a::shiftv(size, other, r(1), r(1), r(6)),
                a::orr(size, r(2), r(2), r(1), Lsl, 0),
            ]);
            if left {
                a.emit(a::lsr_imm(size, r(3), r(3), bits - 1));
            }
        }
        a.emit_all(&[
            a::bfi(X, FLAGS, r(3), CARRY, 1),
            a::cmp_imm(W, r(4), 1, false),
        ]);
        a.b_cond(Cond::Ne, many);
        a.emit_all(&[
            a::eor(X, r(3), r(0), r(2), Lsl, 0),
            a::lsr_imm(X, r(3), r(3), bits - 1),
            a::bfi(X, FLAGS, r(3), OVERFLOW, 1),
        ]);
        a.bind(many);
        self.result_flags(bits);
        self.a.bind(done);
        self.commit_result(i);
    }
}

impl Lower<'_> {
    pub fn bmi(&mut self, i: &Instruction) {
        let op = i.mnemonic();
        let size = if width(i) == 64 { X } else { W };
        self.source(i, 1, r(0));
        if i.op_count() == 3 {
            self.source(i, 2, r(1));
        }
        let a = &mut self.a;
        match op {
            M::Andn => a.emit_all(&[
                a::bic(size, r(2), r(1), r(0), Lsl, 0),
                a::mov(W, r(3), Reg::ZR),
            ]),
            M::Bextr => {
                a.emit_all(&[
                    a::ubfx(W, r(3), r(1), 0, 8),
                    a::ubfx(W, r(4), r(1), 8, 8),
                    a::cmp_imm(W, r(3), 64, false),
                    a::shiftv(X, Lsr, r(2), r(0), r(3)),
                    a::csel(X, r(2), r(2), Reg::ZR, Cond::Lo),
                    a::movz(X, r(3), 1, 0),
                    a::shiftv(X, Lsl, r(3), r(3), r(4)),
                    a::cmp_imm(W, r(4), 64, false),
                    a::csel(X, r(3), r(3), Reg::ZR, Cond::Lo),
                    a::sub_imm(X, r(3), r(3), 1, false),
                    a::and(size, r(2), r(2), r(3), Lsl, 0),
                    a::mov(W, r(3), Reg::ZR),
                ]);
            }
            _ => {
                let combine = if op == M::Blsmsk { a::eor } else { a::and };
                a.emit(if op == M::Blsi {
                    a::sub(size, r(2), Reg::ZR, r(0), Lsl, 0)
                } else {
                    a::sub_imm(size, r(2), r(0), 1, false)
                });
                a.emit_all(&[
                    combine(size, r(2), r(2), r(0), Lsl, 0),
                    a::cmp_imm(size, r(0), 0, false),
                    a::cset(W, r(3), if op == M::Blsi { Cond::Ne } else { Cond::Eq }),
                ]);
            }
        }
        // N and Z describe the result, V is clear and C comes from x3.
        a.emit_all(&[
            a::cmp_imm(size, r(2), 0, false),
            a::mrs_nzcv(r(4)),
            a::lsr_imm(W, r(4), r(4), 28),
            a::bfi(W, r(4), r(3), CARRY, 1),
            a::bfi(X, FLAGS, r(4), 0, 4),
        ]);
        self.write(gpr(i.op0_register()), r(2));
    }

    pub fn crc(&mut self, i: &Instruction) {
        let bytes = if i.op1_kind() == K::Memory {
            i.memory_size().size()
        } else {
            i.op1_register().size()
        };
        self.source(i, 1, r(1));
        let dst = pinned(gpr(i.op0_register()).index);
        let a = &mut self.a;
        imm(a, r(2), 0x82f6_3b78);
        imm(a, r(3), bytes as u64);
        let byte = a.label();
        let bit = a.label();
        a.bind(byte);
        a.emit_all(&[
            a::ubfx(W, r(4), r(1), 0, 8),
            a::eor(W, dst, dst, r(4), Lsl, 0),
            a::movz(W, r(4), 8, 0),
        ]);
        a.bind(bit);
        a.emit_all(&[
            a::sbfx(W, r(0), dst, 0, 1),
            a::and(W, r(0), r(0), r(2), Lsl, 0),
            a::eor(W, dst, r(0), dst, Lsr, 1),
            a::sub_imm(W, r(4), r(4), 1, false),
        ]);
        a.cbz(W, true, r(4), bit);
        a.emit_all(&[
            a::lsr_imm(X, r(1), r(1), 8),
            a::sub_imm(W, r(3), r(3), 1, false),
        ]);
        a.cbz(W, true, r(3), byte);
    }
}
