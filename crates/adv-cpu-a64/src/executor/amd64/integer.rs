//! The memory commit precedes all register and flag effects of a locked op.
//! The exclusive and LSE paths both leave the old memory value in x0.
use super::{
    abi::{EA, FLAGS, PTR, imm, r},
    lower::Lower,
};
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::{Asr, Lsl, Lsr},
        Size::{W, X},
    },
    translate::front::amd64::{Gpr, Instruction, M, gpr, width},
};
use adv_cpu_core::HostFeatures;

fn low(index: usize, bits: u32) -> Gpr {
    Gpr {
        index,
        bits,
        shift: 0,
    }
}

impl Lower<'_> {
    // Single owner, private pages only. LSE2 guarantees single-copy aligned
    // pair transfers. Shared mappings always route to the checked owner.
    pub fn compare_pair(&mut self, i: &Instruction) {
        if !self.features.contains(HostFeatures::LSE2) {
            self.a.b(self.slow);
            return;
        }
        self.address(i);
        self.a.emit(a::and_imm(X, r(6), EA, 15));
        self.a.cbz(X, true, r(6), self.slow);
        self.guard(16, true, self.proven(i, 16));
        self.read(low(3, 64), r(2));
        self.access(a::ldp(X, a::Index::Offset, r(0), r(1), PTR, 0), 16);
        self.a.emit_all(&[
            a::cmp(X, r(0), r(19), Lsl, 0),
            a::ccmp(X, r(1), r(21), 0, Cond::Eq),
            a::csel(X, r(2), r(2), r(0), Cond::Eq),
            a::csel(X, r(3), r(20), r(1), Cond::Eq),
        ]);
        self.access(a::stp(X, a::Index::Offset, r(2), r(3), PTR, 0), 16);
        self.a.emit_all(&[
            a::mov(X, r(19), r(0)),
            a::mov(X, r(21), r(1)),
            a::cset(W, r(2), Cond::Eq),
            a::bfi(X, FLAGS, r(2), 6, 1),
        ]);
    }

    pub fn atomic(&mut self, i: &Instruction) {
        let bits = width(i);
        let bytes = bits / 8;
        let op = i.mnemonic();
        let src = gpr(i.op1_register());
        self.address(i);
        self.guard(bytes, true, self.proven(i, bytes));
        if bytes > 1 {
            self.a.emit(a::and_imm(X, r(6), EA, (bytes - 1).into()));
            self.a.cbz(X, true, r(6), self.slow);
        }
        self.read(src, r(1));
        if op == M::Cmpxchg {
            self.read(low(0, bits), r(3))
        }
        let fields = bytes.trailing_zeros() << 30 | PTR.number() << 5;
        if self.features.contains(HostFeatures::LSE) {
            let word = match op {
                M::Cmpxchg => {
                    self.a.emit(a::mov(X, r(0), r(3)));
                    0x08e0_fc01
                } // casal x0,x1
                M::Xadd => 0x38e1_0000, // ldaddal x1,x0
                _ => 0x38e1_8000,       // swpal x1,x0
            };
            self.access(fields | word, bytes);
        } else {
            let retry = self.a.label();
            self.a.bind(retry);
            self.access(fields | 0x085f_fc00, bytes); // ldaxr x0
            match op {
                M::Cmpxchg => self.a.emit_all(&[
                    a::cmp(X, r(0), r(3), Lsl, 0),
                    a::csel(X, r(2), r(1), r(0), Cond::Eq),
                ]),
                M::Xadd => self.a.emit(a::add(X, r(2), r(0), r(1), Lsl, 0)),
                _ => self.a.emit(a::mov(X, r(2), r(1))),
            }
            self.access(fields | 0x0806_fc02, bytes); // stlxr w6,x2
            self.a.cbz(W, true, r(6), retry);
        }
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
        let dst = gpr(i.op0_register());
        self.read(dst, r(0));
        self.source(i, 1, r(1));
        let a = &mut self.a;
        let finish = a.label();
        let many = a.label();
        a.emit_all(&[
            a::mov(X, r(2), r(0)),
            a::and_imm(X, r(1), r(1), if bits == 64 { 63 } else { 31 }),
        ]);
        a.cbz(X, false, r(1), finish);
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
        a.emit_all(&[a::bfi(X, FLAGS, r(3), 0, 1), a::cmp_imm(X, r(1), 1, false)]);
        a.b_cond(Cond::Ne, many);
        match op {
            M::Sar => a.emit(a::mov(X, r(4), Reg::ZR)),
            M::Shr => a.emit(a::lsr_imm(X, r(4), r(0), bits - 1)),
            M::Ror => a.emit(a::eor(X, r(4), r(3), r(2), Lsr, bits - 2)),
            _ => a.emit(a::eor(X, r(4), r(3), r(2), Lsr, bits - 1)),
        }
        a.emit(a::bfi(X, FLAGS, r(4), 11, 1));
        a.bind(many);
        if !rotate {
            self.result_flags(bits)
        }
        self.a.bind(finish);
        self.write(dst, r(2));
    }

    pub fn multiply(&mut self, i: &Instruction) {
        let bits = width(i);
        let signed = i.mnemonic() == M::Imul;
        let wide = i.op_count() == 1;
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
        if signed {
            a.emit_all(&[
                a::sbfx(X, r(4), r(2), bits - 1, 1),
                a::cmp(X, r(3), r(4), Lsl, 0),
            ]);
        } else {
            a.emit(a::cmp_imm(X, r(3), 0, false))
        }
        a.emit_all(&[
            a::cset(W, r(4), Cond::Ne),
            a::bfi(X, FLAGS, r(4), 0, 1),
            a::bfi(X, FLAGS, r(4), 11, 1),
        ]);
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
