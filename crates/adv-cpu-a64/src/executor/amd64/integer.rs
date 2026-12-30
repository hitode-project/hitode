//! The memory commit precedes all register and flag effects of a locked op.
//! The exclusive and LSE paths both leave the old memory value in x0.
use super::{
    abi::{EA, FLAGS, PTR, imm, pinned, r},
    lower::Lower,
};
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::{Asr, Lsl, Lsr},
        Size::{W, X},
    },
    translate::front::amd64::{Gpr, Instruction, K, M, gpr, width},
};
use adv_cpu_core::HostFeatures;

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
        self.a.emit(a::bfi(X, FLAGS, r(4), 6, 1));
    }

    pub fn atomic(&mut self, i: &Instruction) {
        let bits = width(i);
        let bytes = bits / 8;
        let op = i.mnemonic();
        let src = gpr(i.op1_register());
        self.address(i);
        let checked = self.a.label();
        let commit = self.a.label();
        self.read(src, r(1));
        if op == M::Cmpxchg {
            self.read(low(0, bits), r(3));
        }
        if !self.elide && !self.proven(i, bytes) {
            self.aperture(checked);
        }
        self.a.emit(a::add(X, PTR, super::abi::BASE, EA, Lsl, 0));
        if bytes > 1 {
            self.a.emit(a::and_imm(X, r(6), EA, (bytes - 1).into()));
            self.a.cbz(X, true, r(6), checked);
        }
        let first = self.sites.len();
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
        for site in &mut self.sites[first..] {
            site.checked = Some(checked);
        }
        self.a.b(commit);
        self.a.bind(checked);
        // A soft aperture page or unaligned access has no exclusive
        // instruction. Complete the write cycle under the single owner.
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
        self.a.bind(commit);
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
        self.source(i, 0, r(0));
        self.source(i, 1, r(1));
        self.stage_flags(i);
        let a = &mut self.a;
        let finish = a.label();
        let many = a.label();
        a.emit_all(&[
            a::mov(X, r(2), r(0)),
            a::and_imm(X, r(1), r(1), if bits == 64 { 63 } else { 31 }),
        ]);
        a.cbz(X, false, r(1), finish);
        if matches!(op, M::Rcl | M::Rcr) {
            let again = a.label();
            a.emit(a::mov(X, r(4), r(1)));
            a.bind(again);
            if op == M::Rcl {
                a.emit_all(&[
                    a::lsr_imm(X, r(3), r(2), bits - 1),
                    a::lsl_imm(X, r(2), r(2), 1),
                    a::bfi(X, r(2), FLAGS, 0, 1),
                ]);
            } else {
                a.emit_all(&[
                    a::mov(X, r(3), r(2)),
                    a::lsr_imm(X, r(2), r(2), 1),
                    a::bfi(X, r(2), FLAGS, bits - 1, 1),
                ]);
            }
            a.emit_all(&[
                a::bfi(X, FLAGS, r(3), 0, 1),
                a::sub_imm(X, r(4), r(4), 1, false),
            ]);
            a.cbz(X, true, r(4), again);
            a.emit(a::cmp_imm(X, r(1), 1, false));
            a.b_cond(Cond::Ne, finish);
            a.emit_all(&[
                a::eor(X, r(3), r(0), r(2), Lsl, 0),
                a::lsr_imm(X, r(3), r(3), bits - 1),
                a::bfi(X, FLAGS, r(3), 11, 1),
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
        self.commit_result(i);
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

impl Lower<'_> {
    pub fn bit(&mut self, i: &Instruction) {
        let bits = width(i);
        let op = i.mnemonic();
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
        self.a.emit(a::bfi(X, FLAGS, r(3), 0, 1));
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
            imm(a, r(3), 0x8d5);
            let v = a::VReg::new(0);
            a.emit_all(&[
                a::bic(X, FLAGS, FLAGS, r(3), Lsl, 0),
                a::cset(W, r(3), Cond::Eq),
                a::bfi(X, FLAGS, r(3), 6, 1),
                a::fmov_to_v(X, v, r(0)),
                0x0e20_5800, // cnt v0.8b,v0.8b
                a::uaddlv(a::Arr::B8, v, v),
                a::vumov(1, r(2), v, 0),
            ]);
        } else {
            let count = matches!(op, M::Tzcnt | M::Lzcnt);
            a.emit_all(&[
                a::cset(W, r(3), Cond::Eq),
                a::bfi(X, FLAGS, r(3), if count { 0 } else { 6 }, 1),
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
                    a::bfi(X, FLAGS, r(3), 6, 1),
                ]);
            }
        }
        self.write(gpr(i.op0_register()), r(2));
        self.a.bind(done);
    }

    pub fn flag_control(&mut self, i: &Instruction) {
        let a = &mut self.a;
        match i.mnemonic() {
            M::Stc => a.emit(a::orr_imm(X, FLAGS, FLAGS, 1)),
            M::Clc => a.emit(a::and_imm(X, FLAGS, FLAGS, !1)),
            M::Cmc => a.emit(a::eor_imm(X, FLAGS, FLAGS, 1)),
            M::Std => a.emit(a::orr_imm(X, FLAGS, FLAGS, 1 << 10)),
            M::Cld => a.emit(a::and_imm(X, FLAGS, FLAGS, !(1 << 10))),
            M::Lahf | M::Sahf => {
                imm(a, r(1), 0xd5);
                if i.mnemonic() == M::Lahf {
                    a.emit_all(&[
                        a::and(W, r(0), FLAGS, r(1), Lsl, 0),
                        a::orr_imm(W, r(0), r(0), 2),
                        a::bfi(X, pinned(0), r(0), 8, 8),
                    ]);
                } else {
                    a.emit_all(&[
                        a::bic(X, FLAGS, FLAGS, r(1), Lsl, 0),
                        a::and(X, r(0), r(1), pinned(0), Lsr, 8),
                        a::orr(X, FLAGS, FLAGS, r(0), Lsl, 0),
                    ]);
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
        a.emit_all(&[a::bfi(X, FLAGS, r(3), 0, 1), a::cmp_imm(W, r(4), 1, false)]);
        a.b_cond(Cond::Ne, many);
        a.emit_all(&[
            a::eor(X, r(3), r(0), r(2), Lsl, 0),
            a::lsr_imm(X, r(3), r(3), bits - 1),
            a::bfi(X, FLAGS, r(3), 11, 1),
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
        a.emit_all(&[
            a::bfi(X, FLAGS, r(3), 0, 1),
            a::bfi(X, FLAGS, Reg::ZR, 11, 1),
            a::cmp_imm(size, r(2), 0, false),
            a::cset(W, r(3), Cond::Eq),
            a::cset(W, r(4), Cond::Mi),
            a::bfi(X, FLAGS, r(3), 6, 1),
            a::bfi(X, FLAGS, r(4), 7, 1),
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
