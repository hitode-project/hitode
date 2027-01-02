//! SSE arithmetic accumulates masked exceptions in FPSR. A value exit first
//! restores the host environment, then executes the predecoded SIMD operation.
use super::{
    abi::{ADJUST, CARRY, FLAGS, PARITY, PTR, RUN, ZERO, imm, r, xmm},
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Arr, Cond, Float, Logic, Reg, Same,
        Shift::Lsl,
        ShiftImm,
        Size::{W, X},
        VReg, VSize,
    },
    translate::{
        front::amd64::{Instruction, K, M, gpr},
        lower::fp_state,
    },
};
use adv_cpu_core::{HostFeatures as H, amd64::Amd64State};
use std::mem::offset_of;

const V0: VReg = VReg::new(0);
const V1: VReg = VReg::new(1);
const V2: VReg = VReg::new(2);

#[repr(C)]
#[derive(Default)]
pub(super) struct Control {
    allowed: u32,
    desired: u32,
    pub(super) active: u32,
    pub(super) host_fpcr: u32,
    host_fpsr: u32,
    guest_fpsr: u32,
    mxcsr: u32,
}

impl Control {
    pub fn new(mxcsr: u32, features: H) -> Self {
        let afp = features.contains(H::AFP);
        Self {
            mxcsr,
            allowed: u32::from(fp_state::sse_exceptions_masked(mxcsr)),
            desired: if afp {
                fp_state::fpcr_from_mxcsr(mxcsr)
            } else {
                // ARMv8.0 has all four rounding modes. Denormal inputs and tiny
                // results are validated separately before committing.
                fp_state::fpcr_from_mxcsr(mxcsr) & (3 << 22)
            },
            ..Self::default()
        }
    }

    pub fn fold(&self, state: &mut Amd64State) {
        let f = self.guest_fpsr;
        state.mxcsr = self.mxcsr | (f & 1) | ((f & 0x1e) << 1) | ((f >> 6) & 2);
    }
}

const ACTIVE: u32 = offset_of!(Runtime, fp.active) as u32;
const ALLOWED: u32 = offset_of!(Runtime, fp.allowed) as u32;

pub(super) fn exceptions_masked(mxcsr: u32) -> bool {
    fp_state::sse_exceptions_masked(mxcsr)
}
const DESIRED: u32 = offset_of!(Runtime, fp.desired) as u32;
const FPCR: u32 = offset_of!(Runtime, fp.host_fpcr) as u32;
const FPSR: u32 = offset_of!(Runtime, fp.host_fpsr) as u32;
const GUEST: u32 = offset_of!(Runtime, fp.guest_fpsr) as u32;

pub(super) fn needs_control(i: &Instruction) -> bool {
    matches!(
        i.mnemonic(),
        M::Addss
            | M::Addsd
            | M::Addps
            | M::Addpd
            | M::Subss
            | M::Subsd
            | M::Subps
            | M::Subpd
            | M::Mulss
            | M::Mulsd
            | M::Mulps
            | M::Mulpd
            | M::Divss
            | M::Divsd
            | M::Divps
            | M::Divpd
            | M::Sqrtss
            | M::Sqrtsd
            | M::Sqrtps
            | M::Sqrtpd
            | M::Maxss
            | M::Maxsd
            | M::Maxps
            | M::Maxpd
            | M::Minss
            | M::Minsd
            | M::Minps
            | M::Minpd
            | M::Cmpss
            | M::Cmpsd
            | M::Cmpps
            | M::Cmppd
            | M::Comiss
            | M::Comisd
            | M::Ucomiss
            | M::Ucomisd
            | M::Dpps
            | M::Dppd
            | M::Haddps
            | M::Haddpd
            | M::Hsubps
            | M::Hsubpd
            | M::Rcpss
            | M::Rcpps
            | M::Rsqrtss
            | M::Rsqrtps
            | M::Roundss
            | M::Roundsd
            | M::Roundps
            | M::Roundpd
            | M::Cvtss2si
            | M::Cvttss2si
            | M::Cvtsd2si
            | M::Cvttsd2si
            | M::Cvtsi2ss
            | M::Cvtsi2sd
            | M::Cvtss2sd
            | M::Cvtsd2ss
            | M::Cvtps2pd
            | M::Cvtpd2ps
            | M::Cvtdq2ps
            | M::Cvtps2dq
            | M::Cvttps2dq
            | M::Cvtpd2dq
            | M::Cvttpd2dq
            | M::Cvtdq2pd
            | M::Cvtpi2ps
            | M::Cvtpi2pd
            | M::Cvtps2pi
            | M::Cvttps2pi
            | M::Cvtpd2pi
            | M::Cvttpd2pi
            | M::Paddsb
            | M::Paddsw
            | M::Paddusb
            | M::Paddusw
            | M::Psubsb
            | M::Psubsw
            | M::Psubusb
            | M::Psubusw
            | M::Packsswb
            | M::Packuswb
            | M::Packssdw
            | M::Packusdw
            | M::Phaddsw
            | M::Phsubsw
            | M::Pmaddubsw
    ) && !i.is_string_instruction()
}

pub(super) fn preheader(a: &mut Asm, unmasked: Option<Label>) {
    let ready = a.label();
    let same = a.label();
    // Bit zero marks an active masked environment. A checked entry can
    // also arm an unmasked one, where each operation tests ALLOWED.
    a.emit(a::ldr(W, r(4), RUN, ACTIVE));
    if let Some(stop) = unmasked {
        a.tbz(true, r(4), 0, ready);
        a.emit(a::ldr(W, r(4), RUN, ALLOWED));
        a.cbz(W, false, r(4), stop);
    } else {
        a.cbz(W, true, r(4), ready);
    }
    a.emit_all(&[
        a::mrs_fpcr(r(4)),
        a::mrs_fpsr(r(5)),
        a::str(W, r(4), RUN, FPCR),
        a::str(W, r(5), RUN, FPSR),
        a::msr_fpsr(Reg::ZR),
        a::ldr(W, r(5), RUN, DESIRED),
        a::eor(W, r(4), r(4), r(5), Lsl, 0),
    ]);
    a.cbz(W, false, r(4), same);
    a.emit(a::msr_fpcr(r(5)));
    a.bind(same);
    if unmasked.is_some() {
        a.emit(a::movz(W, r(4), 1, 0));
    } else {
        a.emit_all(&[a::ldr(W, r(4), RUN, ALLOWED), a::orr_imm(W, r(4), r(4), 2)]);
    }
    a.emit(a::str(W, r(4), RUN, ACTIVE));
    a.bind(ready);
}

pub(super) fn restore(a: &mut Asm) {
    let clean = a.label();
    a.emit(a::ldr(W, r(4), RUN, ACTIVE));
    a.cbz(W, false, r(4), clean);
    a.emit_all(&[
        a::mrs_fpsr(r(4)),
        a::str(W, r(4), RUN, GUEST),
        a::ldr(W, r(4), RUN, FPSR),
        a::msr_fpsr(r(4)),
        a::ldr(W, r(4), RUN, FPCR),
        a::msr_fpcr(r(4)),
    ]);
    a.bind(clean);
}

const MIN: VReg = VReg::new(6);
const LIMIT: VReg = VReg::new(7);

// A left shift drops the sign. Adding one exponent unit then places
// infinity/NaN, subnormals and the lowest output binade in [0, 3*unit).
fn bounds(a: &mut Asm, double: bool, limit: u64) {
    let arr = if double { Arr::D2 } else { Arr::S4 };
    let unit = 1 << if double { 53 } else { 24 };
    for (v, value) in [(MIN, unit), (LIMIT, limit * unit)] {
        imm(a, r(3), value);
        a.emit(a::vdup(arr, v, r(3)));
    }
}

pub(super) fn binary(op: M) -> Option<bool> {
    match op {
        M::Addps | M::Subps | M::Mulps => Some(false),
        M::Addpd | M::Subpd | M::Mulpd => Some(true),
        _ => None,
    }
}

pub(super) fn hoist_bounds(l: &mut Lower<'_>, insns: &[Instruction]) {
    if l.features.contains(H::AFP) {
        return;
    }
    let Some(double) = insns.iter().find_map(|i| binary(i.mnemonic())) else {
        return;
    };
    // String comparisons also use v6/v7. Other packed checks can use
    // different bounds, so only share constants in homogeneous units.
    if insns.iter().all(|i| {
        !matches!(
            i.mnemonic(),
            M::Pcmpestri | M::Pcmpestrm | M::Pcmpistri | M::Pcmpistrm
        ) && (!needs_control(i) || binary(i.mnemonic()) == Some(double))
    }) {
        bounds(&mut l.a, double, 3);
        l.fp_bounds = true;
    }
}

fn exceptional(a: &mut Asm, v: VReg, double: bool, mask: VReg, input_only: bool) {
    let arr = if double { Arr::D2 } else { Arr::S4 };
    let shifted = VReg::new(4);
    a.emit(a::vshift(ShiftImm::Shl, arr, shifted, v, 1));
    let (limit, value) = if input_only {
        (MIN, shifted)
    } else {
        a.emit(a::vsame(Same::Add, arr, mask, shifted, MIN));
        (LIMIT, mask)
    };
    // CMHI followed by AND leaves zero for either sign of zero.
    a.emit_all(&[
        0x6e20_3400 | arr.log2() << 22 | value.number() << 16 | limit.number() << 5 | mask.number(),
        a::vlogic(Logic::And, true, mask, mask, shifted),
    ]);
}

fn check_mask(a: &mut Asm, mask: VReg, exact: Label) {
    a.emit_all(&[a::umaxv(mask, mask), a::fmov_from_v(W, r(3), mask)]);
    a.cbz(W, true, r(3), exact);
}

// Admit both signs of zero. Reject subnormals and infinity/NaN lanes. On output exclude the
// smallest normal binade too, where tininess before rounding can differ.
fn normal(a: &mut Asm, v: VReg, double: bool, packed: bool, output: bool, exact: Label) {
    let (log, shift, bits) = if double { (3, 52, 11) } else { (2, 23, 8) };
    if packed {
        let mask = VReg::new(3);
        bounds(a, double, 2 + u64::from(output));
        exceptional(a, v, double, mask, false);
        check_mask(a, mask, exact);
        return;
    }
    let zero = a.label();
    let size = if double { X } else { W };
    a.emit_all(&[a::vumov(log, r(3), v, 0), a::lsl_imm(size, r(4), r(3), 1)]);
    a.cbz(size, false, r(4), zero);
    a.emit_all(&[
        a::ubfx(X, r(3), r(3), shift, bits),
        a::sub_imm(W, r(3), r(3), 1 + u32::from(output), false),
        a::cmp_imm(W, r(3), (1 << bits) - 3 - u32::from(output), false),
    ]);
    a.b_cond(Cond::Hi, exact);
    a.bind(zero);
}

impl Lower<'_> {
    pub fn mxcsr(&mut self, i: &Instruction) {
        let offset = offset_of!(Runtime, fp.mxcsr) as u32;
        let inactive = self.a.label();
        self.address(i);
        if i.mnemonic() == M::Ldmxcsr {
            self.memory(r(0), 4, false, self.proven(i, 4));
            self.a.emit(a::lsr_imm(W, r(1), r(0), 16));
            self.a.cbz(W, true, r(1), self.slow);
            self.a
                .emit_all(&[a::str(W, r(0), RUN, offset), a::ldr(W, r(1), RUN, ACTIVE)]);
            self.a.cbz(W, false, r(1), inactive);
            self.a.emit(a::msr_fpsr(Reg::ZR));
            self.a.bind(inactive);
        } else {
            self.a
                .emit_all(&[a::ldr(W, r(0), RUN, offset), a::ldr(W, r(1), RUN, ACTIVE)]);
            self.a.cbz(W, false, r(1), inactive);
            self.a.emit_all(&[
                a::mrs_fpsr(r(1)),
                a::and_imm(W, r(2), r(1), 0x1e),
                a::orr(W, r(0), r(0), r(2), Lsl, 1),
                a::and_imm(W, r(2), r(1), 1),
                a::orr(W, r(0), r(0), r(2), Lsl, 0),
                a::ubfx(W, r(2), r(1), 7, 1),
                a::orr(W, r(0), r(0), r(2), Lsl, 1),
            ]);
            self.a.bind(inactive);
            self.memory(r(0), 4, true, self.proven(i, 4));
            self.accesses.last_mut().unwrap().next = Some(i.next_ip());
        }
    }

    pub fn vector_load(&mut self, i: &Instruction, bytes: u32, aligned: bool, dst: VReg) {
        self.operand(i);
        let size = match bytes {
            2 => a::VMem::H,
            4 => a::VMem::S,
            8 => a::VMem::D,
            _ => a::VMem::Q,
        };
        let word = a::vldr(size, dst, PTR, 0);
        let proven = self.proven(i, bytes);
        if aligned {
            assert_eq!(bytes, 16);
            self.transfer_aligned(word, false, proven);
        } else {
            self.transfer(word, bytes, false, proven);
        }
    }

    pub fn vector_source(&mut self, i: &Instruction, bytes: u32, aligned: bool) -> VReg {
        if i.op1_kind() == K::Memory {
            self.vector_load(i, bytes, aligned, V1);
            V1
        } else {
            xmm(i.op1_register().number())
        }
    }

    fn compare(&mut self, dst: VReg, src: VReg, double: bool, signal: bool) {
        let a = &mut self.a;
        a.emit(match (double, signal) {
            (true, true) => a::fcmpe(dst, src),
            (false, true) => a::fcmpes(dst, src),
            (true, false) => a::fcmp(dst, src),
            (false, false) => a::fcmps(dst, src),
        });
        // Save unordered before AXFLAG folds it into C and Z. Zero has
        // even parity and the rest of the field clears AF.
        a.emit_all(&[
            a::cset(W, r(3), Cond::Vc),
            a::bfi(X, FLAGS, r(3), PARITY, ADJUST + 8 - PARITY),
        ]);
        if self.features.contains(H::FLAGM2) {
            a.emit_all(&[
                a::AXFLAG,
                a::mrs_nzcv(r(1)),
                a::bfxil(X, FLAGS, r(1), 28, 4),
                a::eor_imm(X, FLAGS, FLAGS, 1 << CARRY),
            ]);
        } else {
            a.emit_all(&[
                // Both conditions include unordered operands.
                a::cset(W, r(1), Cond::Lt),
                a::cset(W, r(2), Cond::Eq),
                a::csinc(W, r(2), r(2), Reg::ZR, Cond::Vc),
                a::lsl_imm(W, r(1), r(1), CARRY),
                a::bfi(W, r(1), r(2), ZERO, 1),
                a::bfi(X, FLAGS, r(1), 0, 4),
            ]);
        }
    }

    pub fn simd(
        &mut self,
        i: &Instruction,
        exact: Label,
        upper: crate::translate::front::amd64::Upper,
    ) {
        let op = i.mnemonic();
        let dst = xmm(i.op0_register().number());
        if self.mmx(i, exact) || self.packed(i) {
            return;
        }
        if matches!(
            op,
            M::Movups
                | M::Movupd
                | M::Movdqu
                | M::Movaps
                | M::Movapd
                | M::Movdqa
                | M::Movntps
                | M::Movntpd
                | M::Movntdq
                | M::Movntdqa
        ) {
            let aligned = matches!(
                op,
                M::Movaps
                    | M::Movapd
                    | M::Movdqa
                    | M::Movntps
                    | M::Movntpd
                    | M::Movntdq
                    | M::Movntdqa
            );
            if i.op0_kind() == K::Memory {
                self.operand(i);
                let word = a::str_v(VSize::Q, xmm(i.op1_register().number()), PTR, 0);
                let proven = self.proven(i, 16);
                if aligned {
                    self.transfer_aligned(word, true, proven);
                } else {
                    self.transfer(word, 16, true, proven);
                }
                self.accesses.last_mut().unwrap().next = Some(i.next_ip());
            } else if i.op1_kind() == K::Memory {
                self.vector_load(i, 16, aligned, dst);
            } else {
                self.a
                    .emit(a::vmov(true, dst, xmm(i.op1_register().number())));
            }
            return;
        }
        if op == M::Pcmpgtq {
            let src = self.vector_source(i, 16, true);
            self.a
                .emit(0x4ee0_3400 | src.number() << 16 | dst.number() << 5 | dst.number());
            return;
        }
        if !needs_control(i) {
            self.a.b(exact);
            return;
        }
        self.require_masked(exact);
        if self.convert(i, dst, exact) {
            return;
        }
        let afp = self.features.contains(H::AFP);
        let packed = matches!(
            op,
            M::Addps
                | M::Addpd
                | M::Subps
                | M::Subpd
                | M::Mulps
                | M::Mulpd
                | M::Divps
                | M::Divpd
                | M::Sqrtps
                | M::Sqrtpd
                | M::Minps
                | M::Minpd
                | M::Maxps
                | M::Maxpd
                | M::Cmpps
                | M::Cmppd
                | M::Haddps
                | M::Haddpd
                | M::Hsubps
                | M::Hsubpd
                | M::Dpps
                | M::Dppd
                | M::Roundps
                | M::Roundpd
                | M::Rcpps
                | M::Rsqrtps
        );
        let double = matches!(
            op,
            M::Addsd
                | M::Addpd
                | M::Subsd
                | M::Subpd
                | M::Mulsd
                | M::Mulpd
                | M::Divsd
                | M::Divpd
                | M::Sqrtsd
                | M::Sqrtpd
                | M::Minsd
                | M::Minpd
                | M::Maxsd
                | M::Maxpd
                | M::Cmpsd
                | M::Cmppd
                | M::Haddpd
                | M::Hsubpd
                | M::Dppd
                | M::Roundsd
                | M::Roundpd
                | M::Comisd
                | M::Ucomisd
        );
        let bytes = if packed {
            16
        } else if double {
            8
        } else {
            4
        };
        let src = self.vector_source(i, bytes, packed);
        let a = &mut self.a;
        if matches!(op, M::Rcpps | M::Rcpss | M::Rsqrtps | M::Rsqrtss) {
            if afp && self.features.contains(H::RPRES) {
                let root = matches!(op, M::Rsqrtps | M::Rsqrtss);
                if packed {
                    a.emit(a::vfrecpe(root, true, false, dst, src));
                } else {
                    a.emit_all(&[a::sfrecpe(root, false, V2, src), a::vins(2, dst, 0, V2, 0)]);
                }
            } else {
                a.b(exact);
            }
            return;
        }
        if matches!(op, M::Roundss | M::Roundsd | M::Roundps | M::Roundpd) {
            normal(a, src, double, packed, false, exact);
            let control = i.immediate8();
            if control & 4 == 0 {
                let rc = [0, 2, 1, 3][(control & 3) as usize];
                a.emit_all(&[
                    a::mrs_fpcr(r(4)),
                    a::movz(W, r(3), rc, 0),
                    a::bfi(X, r(4), r(3), 22, 2),
                    a::msr_fpcr(r(4)),
                ]);
            }
            a.emit(round(packed, double, control & 8 != 0, V2, src));
            if control & 4 == 0 {
                a.emit_all(&[a::ldr(W, r(4), RUN, DESIRED), a::msr_fpcr(r(4))]);
            }
            commit(a, dst, V2, double, packed);
            return;
        }
        let sqrt = matches!(op, M::Sqrtss | M::Sqrtsd | M::Sqrtps | M::Sqrtpd);
        let minmax = matches!(
            op,
            M::Minss | M::Minsd | M::Minps | M::Minpd | M::Maxss | M::Maxsd | M::Maxps | M::Maxpd
        );
        let combined = !afp && binary(op).is_some();
        if !afp && !combined || minmax {
            if !sqrt {
                normal(a, dst, double, packed, false, exact);
            }
            normal(a, src, double, packed, false, exact);
        }
        if matches!(op, M::Comiss | M::Ucomiss | M::Comisd | M::Ucomisd) {
            self.compare(dst, src, double, matches!(op, M::Comiss | M::Comisd));
            return;
        }
        if matches!(op, M::Cmpss | M::Cmpsd | M::Cmpps | M::Cmppd) {
            let pred = i.immediate8() & 7;
            match pred & 3 {
                0 => a.emit(a::vcompare(Float::Fcmeq, !packed, double, V2, dst, src)),
                1 => a.emit(a::vcompare(Float::Fcmgt, !packed, double, V2, src, dst)),
                2 => a.emit(a::vcompare(Float::Fcmge, !packed, double, V2, src, dst)),
                _ => a.emit_all(&[
                    a::vcompare(Float::Fcmeq, !packed, double, V2, dst, dst),
                    a::vcompare(Float::Fcmeq, !packed, double, V0, src, src),
                    a::vlogic(a::Logic::And, true, V2, V2, V0),
                ]),
            }
            if matches!(pred, 3..=6) {
                a.emit(a::vnot(true, V2, V2));
            }
            commit(a, dst, V2, double, packed);
            return;
        }
        if minmax {
            // Select the second operand on equal signed zeros.
            let (left, right) = if matches!(op, M::Maxss | M::Maxsd | M::Maxps | M::Maxpd) {
                (dst, src)
            } else {
                (src, dst)
            };
            a.emit_all(&[
                a::vcompare(Float::Fcmgt, !packed, double, V2, left, right),
                a::vlogic(a::Logic::Bsl, true, V2, dst, src),
            ]);
            commit(a, dst, V2, double, packed);
            return;
        }
        // An ARM scalar result clears the high lanes. When they are
        // already zero, merging it back into the old vector is redundant.
        let out = if afp && (packed || upper.scalar(i.op0_register(), double)) {
            dst
        } else {
            V2
        };
        if !afp {
            a.emit(a::mrs_fpsr(r(5)));
        }
        let discard = a.label();
        match op {
            M::Sqrtss | M::Sqrtsd | M::Sqrtps | M::Sqrtpd => {
                a.emit(a::fsqrt(!packed, double, out, src))
            }
            M::Haddps | M::Haddpd => a.emit(a::vfaddp(double, out, dst, src)),
            M::Hsubps | M::Hsubpd => {
                let arr = if double { a::Arr::D2 } else { a::Arr::S4 };
                a.emit_all(&[
                    a::vpermute(a::Permute::Uzp1, arr, V0, dst, src),
                    a::vpermute(a::Permute::Uzp2, arr, V2, dst, src),
                    if double {
                        a::vfloat_2d(Float::Fsub, out, V0, V2)
                    } else {
                        a::vfloat(Float::Fsub, true, out, V0, V2)
                    },
                ]);
            }
            M::Dpps | M::Dppd => {
                let mask = i.immediate8();
                let log = if double { 3 } else { 2 };
                let lanes = 16 >> log;
                let (x, y) = if mask >> 4 & ((1 << lanes) - 1) == (1 << lanes) - 1 {
                    (dst, src)
                } else {
                    a.emit_all(&[a::vmov(true, V0, dst), a::vmov(true, V2, src)]);
                    for lane in 0..lanes {
                        if mask & (16 << lane) == 0 {
                            a.emit_all(&[
                                a::vins_general(log, V0, lane, Reg::ZR),
                                a::vins_general(log, V2, lane, Reg::ZR),
                            ]);
                        }
                    }
                    (V0, V2)
                };
                a.emit(if double {
                    a::vfloat_2d(Float::Fmul, V2, x, y)
                } else {
                    a::vfloat(Float::Fmul, true, V2, x, y)
                });
                for _ in 0..if double { 1 } else { 2 } {
                    if !afp {
                        normal(a, V2, double, true, true, discard);
                    }
                    a.emit(a::vfaddp(double, V2, V2, V2));
                }
                if out != V2 {
                    a.emit(a::vmov(true, out, V2));
                }
                for lane in 0..lanes {
                    if mask & (1 << lane) == 0 {
                        a.emit(a::vins_general(log, out, lane, Reg::ZR));
                    }
                }
            }
            _ => {
                let f = match op {
                    M::Addss | M::Addsd | M::Addps | M::Addpd => Float::Fadd,
                    M::Subss | M::Subsd | M::Subps | M::Subpd => Float::Fsub,
                    M::Mulss | M::Mulsd | M::Mulps | M::Mulpd => Float::Fmul,
                    M::Divss | M::Divsd | M::Divps | M::Divpd => Float::Fdiv,
                    _ => unreachable!(),
                };
                a.emit(match (packed, double) {
                    (true, true) => a::vfloat_2d(f, out, dst, src),
                    (true, false) => a::vfloat(f, true, out, dst, src),
                    (false, true) => a::dfloat(f, out, dst, src),
                    (false, false) => a::sfloat(f, out, dst, src),
                });
            }
        }
        if combined {
            // A non-finite operand of ADD, SUB or MUL always produces a
            // non-finite result. Only subnormal inputs need separate tests.
            if !self.fp_bounds {
                bounds(a, double, 3);
            }
            let tmp = VReg::new(3);
            exceptional(a, dst, double, V0, true);
            exceptional(a, src, double, tmp, true);
            a.emit(a::vlogic(Logic::Orr, true, V0, V0, tmp));
            exceptional(a, out, double, tmp, false);
            a.emit(a::vlogic(Logic::Orr, true, V0, V0, tmp));
            check_mask(a, V0, discard);
            self.fp_discards.push((discard, exact));
        } else if !afp {
            normal(a, out, double, packed, true, discard);
            let ready = a.label();
            a.b(ready);
            a.bind(discard);
            a.emit(a::msr_fpsr(r(5)));
            a.b(exact);
            a.bind(ready);
        }
        if dst != out {
            commit(a, dst, out, double, packed);
        }
    }

    /// Unmasked exceptions need the exact owner.
    pub fn require_masked(&mut self, exact: Label) {
        if !self.fp_armed {
            self.a.emit(a::ldr(W, r(4), RUN, ALLOWED));
            self.a.cbz(W, false, r(4), exact);
        }
    }

    /// Round lanes to integral values that fit the target integer. Other
    /// inputs take the exact exit.
    pub fn round_to_int(
        &mut self,
        src: VReg,
        double: bool,
        trunc: bool,
        packed: bool,
        wide: bool,
        exact: Label,
    ) -> VReg {
        let a = &mut self.a;
        normal(a, src, double, packed, false, exact);
        if self.features.contains(H::FRINTTS) {
            a.emit(if packed {
                a::vfrint32(true, double, trunc, V2, src)
            } else {
                a::sfrint_ts(wide, double, trunc, V2, src)
            });
            return V2;
        }
        // ARM's saturating FCVT returns a different indefinite
        // integer. Keep any borderline exponent on the exact path.
        let (log, bits, shift, bias) = if double {
            (3, 11, 52, 1023)
        } else {
            (2, 8, 23, 127)
        };
        for n in 0..if packed { 16 >> log } else { 1 } {
            a.emit_all(&[
                a::vumov(log, r(3), src, n),
                a::ubfx(X, r(3), r(3), shift, bits),
                a::cmp_imm(W, r(3), bias + if wide { 62 } else { 30 }, false),
            ]);
            a.b_cond(Cond::Hs, exact);
        }
        if trunc {
            return src;
        }
        a.emit(round(packed, double, false, V2, src));
        V2
    }

    fn convert(&mut self, i: &Instruction, dst: VReg, exact: Label) -> bool {
        let op = i.mnemonic();
        match op {
            M::Cvtsi2ss | M::Cvtsi2sd => {
                self.source(i, 1, r(0));
                let double = op == M::Cvtsi2sd;
                let size = if i.op1_register().is_gpr64()
                    || i.op1_kind() == K::Memory && i.memory_size().size() == 8
                {
                    X
                } else {
                    W
                };
                let emit = if double { a::scvtf } else { a::scvtf_s };
                self.a.emit(emit(size, V2, r(0)));
                commit(&mut self.a, dst, V2, double, false);
            }
            M::Cvtdq2ps | M::Cvtdq2pd => {
                let double = op == M::Cvtdq2pd;
                let src = self.vector_source(i, if double { 8 } else { 16 }, !double);
                if double {
                    self.a
                        .emit_all(&[a::vsxtl_2d(V2, src), a::vfromint_2d(dst, V2)]);
                } else {
                    self.a.emit(a::vfromint(dst, src));
                }
            }
            M::Cvtss2sd | M::Cvtsd2ss | M::Cvtps2pd | M::Cvtpd2ps => {
                let double = matches!(op, M::Cvtsd2ss | M::Cvtpd2ps);
                let packed = matches!(op, M::Cvtps2pd | M::Cvtpd2ps);
                let bytes = match op {
                    M::Cvtss2sd => 4,
                    M::Cvtpd2ps => 16,
                    _ => 8,
                };
                let src = self.vector_source(i, bytes, bytes == 16);
                let a = &mut self.a;
                let check = !self.features.contains(H::AFP);
                if check {
                    normal(a, src, double, packed, false, exact);
                    if double {
                        a.emit(a::mrs_fpsr(r(5)));
                    }
                }
                a.emit(match op {
                    M::Cvtss2sd => a::unary(a::Unary::Widen, V2, src),
                    M::Cvtsd2ss => a::unary(a::Unary::Narrow, V2, src),
                    M::Cvtps2pd => a::vwiden(V2, src),
                    _ => a::vnarrow_f(V2, src),
                });
                if check && double {
                    let discard = a.label();
                    let ready = a.label();
                    normal(a, V2, false, packed, true, discard);
                    a.b(ready);
                    a.bind(discard);
                    a.emit(a::msr_fpsr(r(5)));
                    a.b(exact);
                    a.bind(ready);
                }
                commit(a, dst, V2, !double, packed);
            }
            M::Cvtps2dq
            | M::Cvttps2dq
            | M::Cvtpd2dq
            | M::Cvttpd2dq
            | M::Cvtss2si
            | M::Cvttss2si
            | M::Cvtsd2si
            | M::Cvttsd2si => {
                let double = matches!(op, M::Cvtsd2si | M::Cvttsd2si | M::Cvtpd2dq | M::Cvttpd2dq);
                let trunc = matches!(
                    op,
                    M::Cvttss2si | M::Cvttsd2si | M::Cvttps2dq | M::Cvttpd2dq
                );
                let packed = i.op0_register().is_xmm();
                let wide = i.op0_register().is_gpr64();
                let src = self.vector_source(
                    i,
                    if packed {
                        16
                    } else if double {
                        8
                    } else {
                        4
                    },
                    packed,
                );
                let rounded = self.round_to_int(src, double, trunc, packed, wide, exact);
                let a = &mut self.a;
                if packed {
                    to_int(a, dst, rounded, double);
                } else {
                    let cvt = if double {
                        a::fcvt_int_mode
                    } else {
                        a::fcvt_int_s_mode
                    };
                    a.emit(cvt(if wide { X } else { W }, 3, r(2), rounded));
                    self.write(gpr(i.op0_register()), r(2));
                }
            }
            _ => return false,
        }
        true
    }
}

/// Convert every lane to i32. Two binary64 lanes fill the low half.
pub(super) fn to_int(a: &mut Asm, dst: VReg, rounded: VReg, double: bool) {
    if double {
        a.emit_all(&[a::vfcvtzs_2d(V2, rounded), a::vxtn_2s(dst, V2)]);
    } else {
        a.emit(a::vtoint(true, true, dst, rounded));
    }
}

fn commit(a: &mut Asm, dst: VReg, src: VReg, double: bool, packed: bool) {
    if !packed {
        a.emit(a::vins(if double { 3 } else { 2 }, dst, 0, src, 0));
    } else if dst != src {
        a.emit(a::vmov(true, dst, src));
    }
}

// FRINTI suppresses inexact, FRINTX records it. Both use FPCR.RMode.
fn round(packed: bool, double: bool, suppress: bool, d: VReg, s: VReg) -> u32 {
    let base = match (packed, suppress) {
        (true, true) => 0x6ea1_9800,
        (true, false) => 0x6e21_9800,
        (false, true) => 0x1e27_c000,
        (false, false) => 0x1e27_4000,
    };
    base | u32::from(double) << 22 | s.number() << 5 | d.number()
}
