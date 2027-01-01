//! Integer SIMD and data movement. Read register sources in place. Stage
//! only destructive permutations and operations whose inputs can alias.
use super::{
    abi::{ADJUST, CARRY, FLAGS, OVERFLOW, PARITY, PTR, SIGN, ZERO, imm, pinned, r, xmm},
    lower::Lower,
};
use crate::{
    asm::Asm,
    encode::{
        self as a,
        Arr::{self, *},
        Cond, Logic, Narrowing, Permute, Reg, Same,
        Shift::Lsl,
        ShiftImm,
        Size::{W, X},
        VReg,
    },
    translate::front::amd64::{Code, Instruction, K, M, gpr},
};

mod mmx;

const A: VReg = VReg::new(0);
const B: VReg = VReg::new(2);
const C: VReg = VReg::new(3);

fn integer(op: M) -> Option<(Same, Arr)> {
    use Same::*;
    Some(match op {
        M::Paddb => (Add, B16),
        M::Paddw => (Add, H8),
        M::Paddd => (Add, S4),
        M::Paddq => (Add, D2),
        M::Psubb => (Sub, B16),
        M::Psubw => (Sub, H8),
        M::Psubd => (Sub, S4),
        M::Psubq => (Sub, D2),
        M::Paddsb => (Sqadd, B16),
        M::Paddsw => (Sqadd, H8),
        M::Paddusb => (Uqadd, B16),
        M::Paddusw => (Uqadd, H8),
        M::Psubsb => (Sqsub, B16),
        M::Psubsw => (Sqsub, H8),
        M::Psubusb => (Uqsub, B16),
        M::Psubusw => (Uqsub, H8),
        M::Pcmpeqb => (Cmeq, B16),
        M::Pcmpeqw => (Cmeq, H8),
        M::Pcmpeqd => (Cmeq, S4),
        M::Pcmpeqq => (Cmeq, D2),
        M::Pcmpgtb => (Cmgt, B16),
        M::Pcmpgtw => (Cmgt, H8),
        M::Pcmpgtd => (Cmgt, S4),
        M::Pminsb => (Smin, B16),
        M::Pminsw => (Smin, H8),
        M::Pminsd => (Smin, S4),
        M::Pminub => (Umin, B16),
        M::Pminuw => (Umin, H8),
        M::Pminud => (Umin, S4),
        M::Pmaxsb => (Smax, B16),
        M::Pmaxsw => (Smax, H8),
        M::Pmaxsd => (Smax, S4),
        M::Pmaxub => (Umax, B16),
        M::Pmaxuw => (Umax, H8),
        M::Pmaxud => (Umax, S4),
        M::Pmullw => (Mul, H8),
        M::Pmulld => (Mul, S4),
        M::Pavgb => (Urhadd, B16),
        M::Pavgw => (Urhadd, H8),
        M::Phaddw => (Addp, H8),
        M::Phaddd => (Addp, S4),
        _ => return None,
    })
}

fn extend(op: M) -> Option<(bool, u32, u32)> {
    Some(match op {
        M::Pmovzxbw => (false, 0, 1),
        M::Pmovzxbd => (false, 0, 2),
        M::Pmovzxbq => (false, 0, 3),
        M::Pmovzxwd => (false, 1, 2),
        M::Pmovzxwq => (false, 1, 3),
        M::Pmovzxdq => (false, 2, 3),
        M::Pmovsxbw => (true, 0, 1),
        M::Pmovsxbd => (true, 0, 2),
        M::Pmovsxbq => (true, 0, 3),
        M::Pmovsxwd => (true, 1, 2),
        M::Pmovsxwq => (true, 1, 3),
        M::Pmovsxdq => (true, 2, 3),
        _ => return None,
    })
}

fn shuffle(a: &mut Asm, op: M, d: VReg, s: VReg, control: u32) {
    if op == M::Pshufd && control == (control & 3) * 0x55 {
        // Broadcast when all four selectors are identical.
        a.emit(a::vdup_lane(S4, d, s, control & 3));
        return;
    }
    match op {
        M::Shufpd => {
            a.emit_all(&[
                a::vins(3, A, 0, d, control & 1),
                a::vins(3, A, 1, s, (control >> 1) & 1),
            ]);
        }
        M::Pshuflw | M::Pshufhw => {
            let base = if op == M::Pshufhw { 4 } else { 0 };
            a.emit(a::vmov(true, A, s));
            for n in 0..4 {
                a.emit(a::vins(
                    1,
                    A,
                    base + n,
                    s,
                    base + ((control >> (2 * n)) & 3),
                ));
            }
        }
        _ => {
            for n in 0..4 {
                let src = if op == M::Shufps && n < 2 { d } else { s };
                a.emit(a::vins(2, A, n, src, (control >> (2 * n)) & 3));
            }
        }
    }
    a.emit(a::vmov(true, d, A));
}

fn packed_shift(a: &mut Asm, op: M, d: VReg, s: VReg, count: Option<u32>) {
    let arr = match op {
        M::Psllw | M::Psrlw | M::Psraw => H8,
        M::Pslld | M::Psrld | M::Psrad => S4,
        _ => D2,
    };
    let left = matches!(op, M::Psllw | M::Pslld | M::Psllq);
    let signed = matches!(op, M::Psraw | M::Psrad);
    if let Some(n) = count {
        if n == 0 {
            return;
        }
        if n >= arr.bits() && !signed {
            a.emit(a::vzero(true, d));
            return;
        }
        let shift = if left {
            ShiftImm::Shl
        } else if signed {
            ShiftImm::Sshr
        } else {
            ShiftImm::Ushr
        };
        a.emit(a::vshift(shift, arr, d, d, n.min(arr.bits())));
    } else {
        // x86 saturates a full unsigned 64-bit count. NEON reads an i8.
        a.emit_all(&[
            a::vumov(3, r(0), s, 0),
            a::movz(X, r(1), arr.bits() as u16, 0),
            a::cmp(X, r(0), r(1), Lsl, 0),
            a::csel(X, r(0), r(0), r(1), Cond::Lo),
        ]);
        if !left {
            a.emit(a::sub(X, r(0), Reg::ZR, r(0), Lsl, 0));
        }
        a.emit_all(&[
            a::vdup(arr, A, r(0)),
            a::vsame(if signed { Same::Sshl } else { Same::Ushl }, arr, d, d, A),
        ]);
    }
}

/// `mask` keeps the index bits and the zeroing bit of each control byte.
fn shuffle_bytes(a: &mut Asm, mask: u8, d: VReg, s: VReg) {
    a.emit_all(&[
        a::vmovi_bytes(A, mask),
        a::vlogic(Logic::And, true, A, A, s),
        a::vtbl(true, 1, d, d, A),
    ]);
}

fn absolute(op: M, d: VReg, s: VReg) -> u32 {
    let log = match op {
        M::Pabsb => 0,
        M::Pabsw => 1,
        _ => 2,
    };
    0x4e20_b800 | log << 22 | s.number() << 5 | d.number()
}

fn sum_abs_diff(a: &mut Asm, d: VReg, s: VReg) {
    a.emit_all(&[
        a::vsame(Same::Uabd, B16, A, d, s),
        a::vaddlp(B16, A, A),
        a::vaddlp(H8, A, A),
        a::vaddlp(S4, d, A),
    ]);
}

fn horizontal(a: &mut Asm, op: M, full: bool, d: VReg, s: VReg) {
    let arr = Arr::new(if op == M::Phsubd { 2 } else { 1 }, full);
    let f = match op {
        M::Phaddsw => Same::Sqadd,
        M::Phsubsw => Same::Sqsub,
        _ => Same::Sub,
    };
    a.emit_all(&[
        a::vpermute(Permute::Uzp1, arr, A, d, s),
        a::vpermute(Permute::Uzp2, arr, B, d, s),
        a::vsame(f, arr, d, A, B),
    ]);
}

fn sign_lanes(a: &mut Asm, op: M, d: VReg, s: VReg) {
    let arr = match op {
        M::Psignb => B16,
        M::Psignw => H8,
        _ => S4,
    };
    a.emit_all(&[
        a::vzero(true, A),
        a::vsame(Same::Cmgt, arr, B, s, A),
        a::vsame(Same::Cmgt, arr, C, A, s),
        a::vsame(Same::Sub, arr, A, C, B),
        a::vsame(Same::Mul, arr, d, d, A),
    ]);
}

fn madd_bytes(a: &mut Asm, d: VReg, s: VReg) {
    let tmp = VReg::new(4);
    // The even and odd bytes form unsigned and signed halfwords.
    a.emit_all(&[
        a::vshift(ShiftImm::Shl, H8, A, d, 8),
        a::vshift(ShiftImm::Ushr, H8, A, A, 8),
        a::vshift(ShiftImm::Ushr, H8, B, d, 8),
        a::vshift(ShiftImm::Shl, H8, C, s, 8),
        a::vshift(ShiftImm::Sshr, H8, C, C, 8),
        a::vshift(ShiftImm::Sshr, H8, tmp, s, 8),
        a::vsame(Same::Mul, H8, A, A, C),
        a::vsame(Same::Mul, H8, B, B, tmp),
        a::vsame(Same::Sqadd, H8, d, A, B),
    ]);
}

impl Lower<'_> {
    fn extract(&mut self, i: &Instruction, s: VReg, log: u32, lane: u32) {
        if i.op0_kind() == K::Memory {
            self.operand(i);
            let bytes = 1 << log;
            let proven = self.proven(i, bytes);
            if lane == 0 {
                let size = [a::VMem::B, a::VMem::H, a::VMem::S, a::VMem::D][log as usize];
                self.transfer(a::vstr(size, s, PTR, 0), bytes, true, proven);
            } else {
                self.a.emit(a::vumov(log, r(1), s, lane));
                self.memory(r(1), bytes, true, proven);
            }
            self.accesses.last_mut().unwrap().next = Some(i.next_ip());
        } else {
            self.a
                .emit(a::vumov(log, pinned(gpr(i.op0_register()).index), s, lane));
        }
    }

    pub fn packed(&mut self, i: &Instruction) -> bool {
        let op = i.mnemonic();
        let d = xmm(i.op0_register().number());
        let src = xmm(i.op1_register().number());
        let control = i.immediate8() as u32;
        if let Some((op, arr)) = integer(op) {
            let s = self.vector_source(i, 16, true);
            self.a.emit(a::vsame(op, arr, d, d, s));
            return true;
        }
        if let Some((signed, from, to)) = extend(op) {
            let mut s = self.vector_source(i, 16 >> (to - from), false);
            for log in from..to {
                self.a.emit(a::vxtl(signed, Arr::new(log, false), d, s));
                s = d;
            }
            return true;
        }
        match op {
            M::Movd
            | M::Movq
            | M::Movss
            | M::Movsd
            | M::Movhps
            | M::Movhpd
            | M::Movlps
            | M::Movlpd
            | M::Movhlps
            | M::Movlhps => {
                let log = if matches!(op, M::Movd | M::Movss) {
                    2
                } else {
                    3
                };
                let high = matches!(op, M::Movhps | M::Movhpd | M::Movlhps);
                if i.op0_kind() == K::Memory || i.op0_register().is_gpr() {
                    self.extract(i, src, log, u32::from(high));
                } else if i.op1_register().is_gpr() {
                    self.a.emit(a::fmov_to_v(
                        if log == 2 { W } else { X },
                        d,
                        pinned(gpr(i.op1_register()).index),
                    ));
                } else if i.op1_kind() == K::Memory
                    && matches!(op, M::Movd | M::Movq | M::Movss | M::Movsd)
                {
                    // A scalar ARM load clears the rest of the vector.
                    self.vector_load(i, 1 << log, false, d);
                } else {
                    let s = self.vector_source(i, 1 << log, false);
                    if matches!(op, M::Movd | M::Movq) {
                        self.a.emit(a::vmov(false, d, s));
                    } else {
                        self.a.emit(a::vins(
                            log,
                            d,
                            u32::from(high),
                            s,
                            u32::from(op == M::Movhlps),
                        ));
                    }
                }
            }
            M::Movddup | M::Movsldup | M::Movshdup => {
                let s =
                    self.vector_source(i, if op == M::Movddup { 8 } else { 16 }, op != M::Movddup);
                self.a.emit(if op == M::Movddup {
                    a::vdup_lane(D2, d, s, 0)
                } else {
                    a::vpermute(
                        if op == M::Movsldup {
                            Permute::Trn1
                        } else {
                            Permute::Trn2
                        },
                        S4,
                        d,
                        s,
                        s,
                    )
                });
            }
            M::Pextrb | M::Pextrw | M::Pextrd | M::Pextrq | M::Extractps => {
                let log = match op {
                    M::Pextrb => 0,
                    M::Pextrw => 1,
                    M::Pextrq => 3,
                    _ => 2,
                };
                self.extract(i, src, log, control & ((16 >> log) - 1));
            }
            M::Pinsrb | M::Pinsrw | M::Pinsrd | M::Pinsrq => {
                let log = match op {
                    M::Pinsrb => 0,
                    M::Pinsrw => 1,
                    M::Pinsrd => 2,
                    _ => 3,
                };
                self.source(i, 1, r(0));
                self.a
                    .emit(a::vins_general(log, d, control & ((16 >> log) - 1), r(0)));
            }
            M::Insertps => {
                let s = self.vector_source(i, 4, false);
                self.a.emit(a::vins(
                    2,
                    d,
                    (control >> 4) & 3,
                    s,
                    if i.op1_kind() == K::Memory {
                        0
                    } else {
                        control >> 6
                    },
                ));
                for n in 0..4 {
                    if control & (1 << n) != 0 {
                        self.a.emit(a::vins_general(2, d, n, Reg::ZR));
                    }
                }
            }
            M::Movmskps | M::Movmskpd | M::Pmovmskb => {
                let dst = pinned(gpr(i.op0_register()).index);
                if op == M::Pmovmskb {
                    mask_bits(&mut self.a, src, false, dst);
                } else {
                    let log = if op == M::Movmskpd { 3 } else { 2 };
                    self.a.emit(a::vshift(
                        ShiftImm::Ushr,
                        Arr::new(log, true),
                        A,
                        src,
                        (8 << log) - 1,
                    ));
                    self.a.emit(a::vumov(log, dst, A, 0));
                    for n in 1..(16 >> log) {
                        self.a.emit_all(&[
                            a::vumov(log, r(1), A, n),
                            a::orr(W, dst, dst, r(1), Lsl, n),
                        ]);
                    }
                }
            }
            M::Pslldq | M::Psrldq => {
                if control >= 16 {
                    self.a.emit(a::vzero(true, d));
                } else if control != 0 {
                    self.a.emit(a::vzero(true, A));
                    self.a.emit(if op == M::Pslldq {
                        a::vext(d, A, d, 16 - control)
                    } else {
                        a::vext(d, d, A, control)
                    });
                }
            }
            M::Psllw
            | M::Pslld
            | M::Psllq
            | M::Psrlw
            | M::Psrld
            | M::Psrlq
            | M::Psraw
            | M::Psrad => {
                let count = (i.op1_kind() == K::Immediate8).then_some(control);
                let s = if count.is_some() {
                    A
                } else {
                    self.vector_source(i, 16, true)
                };
                packed_shift(&mut self.a, op, d, s, count);
            }
            M::Xorps
            | M::Xorpd
            | M::Pxor
            | M::Andps
            | M::Andpd
            | M::Pand
            | M::Andnps
            | M::Andnpd
            | M::Pandn
            | M::Orps
            | M::Orpd
            | M::Por => {
                let s = self.vector_source(i, 16, true);
                let (logic, x, y) = match op {
                    M::Xorps | M::Xorpd | M::Pxor => (Logic::Eor, d, s),
                    M::Andps | M::Andpd | M::Pand => (Logic::And, d, s),
                    M::Andnps | M::Andnpd | M::Pandn => (Logic::Bic, s, d),
                    _ => (Logic::Orr, d, s),
                };
                self.a.emit(a::vlogic(logic, true, d, x, y));
            }
            M::Pshufd | M::Pshuflw | M::Pshufhw | M::Shufps | M::Shufpd => {
                let s = self.vector_source(i, 16, true);
                shuffle(&mut self.a, op, d, s, control);
            }
            M::Pshufb => {
                let s = self.vector_source(i, 16, true);
                shuffle_bytes(&mut self.a, 0x8f, d, s);
            }
            M::Punpcklbw
            | M::Punpckhbw
            | M::Punpcklwd
            | M::Punpckhwd
            | M::Punpckldq
            | M::Punpckhdq
            | M::Punpcklqdq
            | M::Punpckhqdq
            | M::Unpcklps
            | M::Unpckhps
            | M::Unpcklpd
            | M::Unpckhpd => {
                let arr = match op {
                    M::Punpcklbw | M::Punpckhbw => B16,
                    M::Punpcklwd | M::Punpckhwd => H8,
                    M::Punpckldq | M::Punpckhdq | M::Unpcklps | M::Unpckhps => S4,
                    _ => D2,
                };
                let hi = matches!(
                    op,
                    M::Punpckhbw
                        | M::Punpckhwd
                        | M::Punpckhdq
                        | M::Punpckhqdq
                        | M::Unpckhps
                        | M::Unpckhpd
                );
                let s = self.vector_source(i, 16, true);
                self.a.emit(a::vpermute(
                    if hi { Permute::Zip2 } else { Permute::Zip1 },
                    arr,
                    d,
                    d,
                    s,
                ));
            }
            M::Palignr => {
                let s = self.vector_source(i, 16, true);
                if control >= 32 {
                    self.a.emit(a::vzero(true, d));
                } else if control >= 16 {
                    self.a
                        .emit_all(&[a::vzero(true, A), a::vext(d, d, A, control - 16)]);
                } else {
                    self.a.emit(a::vext(d, s, d, control));
                }
            }
            M::Blendps | M::Blendpd | M::Pblendw => {
                let log = match op {
                    M::Blendps => 2,
                    M::Blendpd => 3,
                    _ => 1,
                };
                let s = self.vector_source(i, 16, true);
                for n in 0..16 >> log {
                    if control & (1 << n) != 0 {
                        self.a.emit(a::vins(log, d, n, s, n));
                    }
                }
            }
            M::Blendvps | M::Blendvpd | M::Pblendvb => {
                let arr = match op {
                    M::Blendvps => S4,
                    M::Blendvpd => D2,
                    _ => B16,
                };
                let s = self.vector_source(i, 16, true);
                self.a.emit_all(&[
                    a::vshift(ShiftImm::Sshr, arr, A, xmm(0), arr.bits()),
                    a::vlogic(Logic::Bit, true, d, s, A),
                ]);
            }
            M::Pmulhrsw => {
                let s = self.vector_source(i, 16, true);
                // RSHRN truncates the rounded product, including -32768 squared.
                self.a.emit_all(&[
                    a::vmull(true, H4, A, d, s),
                    a::vmull(true, H8, B, d, s),
                    a::vrshrn(H4, d, A, 15),
                    a::vrshrn(H8, d, B, 15),
                ]);
            }
            M::Pcmpestri | M::Pcmpestrm | M::Pcmpistri | M::Pcmpistrm => {
                let s = self.vector_source(i, 16, false);
                compare_strings(&mut self.a, i, d, s);
            }
            M::Phminposuw => {
                let s = self.vector_source(i, 16, true);
                self.a.emit_all(&[
                    0x6e71_a800 | s.number() << 5 | C.number(), // uminv h3,vN.8h
                    a::vdup_lane(H8, B, C, 0),
                    a::vsame(Same::Cmeq, H8, B, s, B),
                ]);
                mask_bits(&mut self.a, B, true, r(0));
                self.a.emit_all(&[
                    a::rbit(W, r(0), r(0)),
                    a::clz(W, r(0), r(0)),
                    a::vins_general(1, C, 1, r(0)),
                    a::vmov(true, d, C),
                ]);
            }
            M::Mpsadbw => {
                let s = self.vector_source(i, 16, true);
                for n in 0..4 {
                    self.a.emit_all(&[
                        a::vext(A, d, d, (control & 4) + n),
                        a::vdup_lane(B8, B, s, (control & 3) * 4 + n),
                        // UABDL followed by three UABALs.
                        (if n == 0 { 0x2e20_7000 } else { 0x2e20_5000 })
                            | B.number() << 16
                            | A.number() << 5
                            | C.number(),
                    ]);
                }
                self.a.emit(a::vmov(true, d, C));
            }
            M::Pmaddubsw => {
                let s = self.vector_source(i, 16, true);
                madd_bytes(&mut self.a, d, s);
            }
            M::Pmulhw | M::Pmulhuw | M::Pmaddwd => {
                let s = self.vector_source(i, 16, true);
                let signed = op != M::Pmulhuw;
                self.a
                    .emit_all(&[a::vmull(signed, H4, A, d, s), a::vmull(signed, H8, B, d, s)]);
                if op == M::Pmaddwd {
                    self.a.emit(a::vsame(Same::Addp, S4, d, A, B));
                } else {
                    self.a.emit(a::vpermute(Permute::Uzp2, H8, d, A, B));
                }
            }
            M::Pmuludq | M::Pmuldq => {
                let s = self.vector_source(i, 16, true);
                self.a.emit_all(&[
                    a::vxtn_2s(A, d),
                    a::vxtn_2s(B, s),
                    a::vmull(op == M::Pmuldq, S2, d, A, B),
                ]);
            }
            M::Pabsb | M::Pabsw | M::Pabsd => {
                let s = self.vector_source(i, 16, true);
                self.a.emit(absolute(op, d, s));
            }
            M::Packsswb | M::Packssdw | M::Packuswb | M::Packusdw => {
                let s = self.vector_source(i, 16, true);
                let log = u32::from(matches!(op, M::Packssdw | M::Packusdw));
                let narrow = if matches!(op, M::Packsswb | M::Packssdw) {
                    Narrowing::Sqxtn
                } else {
                    Narrowing::Sqxtun
                };
                self.a.emit_all(&[
                    a::vnarrow(narrow, Arr::new(log, false), A, d),
                    a::vnarrow(narrow, Arr::new(log, true), A, s),
                    a::vmov(true, d, A),
                ]);
            }
            M::Psadbw => {
                let s = self.vector_source(i, 16, true);
                sum_abs_diff(&mut self.a, d, s);
            }
            M::Ptest => {
                let s = self.vector_source(i, 16, true);
                clear_flags(&mut self.a);
                for (logic, bit) in [(Logic::And, ZERO), (Logic::Bic, CARRY)] {
                    self.a.emit_all(&[
                        a::vlogic(logic, true, A, s, d),
                        a::umaxv(B, A),
                        a::vumov(2, r(1), B, 0),
                        a::cmp_imm(W, r(1), 0, false),
                        a::cset(W, r(1), Cond::Eq),
                        a::bfi(X, FLAGS, r(1), bit, 1),
                    ]);
                }
            }
            M::Phsubw | M::Phsubd | M::Phsubsw | M::Phaddsw => {
                let s = self.vector_source(i, 16, true);
                horizontal(&mut self.a, op, true, d, s);
            }
            M::Psignb | M::Psignw | M::Psignd => {
                let s = self.vector_source(i, 16, true);
                sign_lanes(&mut self.a, op, d, s);
            }
            _ => return false,
        }
        true
    }
}

// Pack sign bits down a binary tree. Each stage places the two adjacent
// groups next to each other at the bottom of the wider lane.
fn mask_bits(a: &mut Asm, src: VReg, words: bool, dst: Reg) {
    if words {
        a.emit(a::vnarrow(Narrowing::Xtn, B8, A, src));
    }
    a.emit_all(&[
        a::vshift(ShiftImm::Ushr, B16, A, if words { A } else { src }, 7),
        a::vusra(H8, A, A, 7),
        a::vusra(S4, A, A, 14),
        a::vusra(D2, A, A, 28),
    ]);
    if !words {
        a.emit(a::vins(0, A, 1, A, 8));
    }
    a.emit(a::vumov(u32::from(!words), dst, A, 0));
}

fn clear_flags(a: &mut Asm) {
    a.emit_all(&[
        a::bfi(X, FLAGS, Reg::ZR, 0, 4),
        a::movz(W, r(0), 1, 0),
        // The bits above the byte clear AF.
        a::bfi(X, FLAGS, r(0), PARITY, ADJUST + 8 - PARITY),
    ]);
}

fn compare_strings(a: &mut Asm, i: &Instruction, x: VReg, y: VReg) {
    let ctl = i.immediate8();
    let words = ctl & 1 != 0;
    let arr = if words { H8 } else { B16 };
    let count = if words { 8 } else { 16 };
    let explicit = matches!(i.mnemonic(), M::Pcmpestri | M::Pcmpestrm);
    let wide = matches!(
        i.code(),
        Code::Pcmpestri64_xmm_xmmm128_imm8 | Code::Pcmpestrm64_xmm_xmmm128_imm8
    );
    let va = VReg::new(4);
    let vb = VReg::new(5);
    let result = VReg::new(6);
    let positions = VReg::new(7);
    clear_flags(a);
    for half in 0..2 {
        let mut v = 0;
        for n in 0..count / 2 {
            v |= u64::from(half * count / 2 + n) << (n * arr.bits());
        }
        imm(a, r(0), v);
        a.emit(a::vins_general(3, positions, half, r(0)));
    }
    // Each valid lane has all bits set. SF and ZF indicate short inputs.
    for (data, valid, len, flag) in [(x, va, pinned(0), SIGN), (y, vb, pinned(2), ZERO)] {
        if explicit {
            let size = if wide { X } else { W };
            a.emit_all(&[
                a::asr_imm(size, r(1), len, if wide { 63 } else { 31 }),
                a::eor(size, r(0), len, r(1), Lsl, 0),
                a::sub(size, r(0), r(0), r(1), Lsl, 0),
            ]);
        } else {
            a.emit_all(&[a::vzero(true, B), a::vsame(Same::Cmeq, arr, B, data, B)]);
            mask_bits(a, B, words, r(0));
            a.emit_all(&[a::rbit(W, r(0), r(0)), a::clz(W, r(0), r(0))]);
        }
        a.emit_all(&[
            a::movz(W, r(1), count as u16, 0),
            a::cmp(X, r(0), r(1), Lsl, 0),
            a::cset(W, r(3), Cond::Lo),
            a::bfi(X, FLAGS, r(3), flag, 1),
            a::csel(X, r(0), r(0), r(1), Cond::Lo),
            a::vdup(arr, valid, r(0)),
            a::vsame(Same::Cmgt, arr, valid, valid, positions),
        ]);
    }
    match (ctl >> 2) & 3 {
        mode @ (0 | 1) => {
            a.emit(a::vzero(true, result));
            for n in (u32::from(mode)..count).step_by(1 + usize::from(mode)) {
                if mode == 0 {
                    a.emit_all(&[
                        a::vdup_lane(arr, A, x, n),
                        a::vsame(Same::Cmeq, arr, A, y, A),
                    ]);
                } else {
                    let ge = |dst: VReg, l: VReg, rhs: VReg| {
                        // CMGE / CMHS for signed / unsigned ranges.
                        0x4e20_3c00
                            | u32::from(ctl & 2 == 0) << 29
                            | arr.log2() << 22
                            | rhs.number() << 16
                            | l.number() << 5
                            | dst.number()
                    };
                    a.emit_all(&[
                        a::vdup_lane(arr, A, x, n - 1),
                        a::vdup_lane(arr, B, x, n),
                        ge(A, y, A),
                        ge(B, B, y),
                        a::vlogic(Logic::And, true, A, A, B),
                    ]);
                }
                a.emit_all(&[
                    a::vdup_lane(arr, B, va, n),
                    a::vlogic(Logic::And, true, A, A, B),
                    a::vlogic(Logic::Orr, true, result, result, A),
                ]);
            }
            a.emit(a::vlogic(Logic::And, true, result, result, vb));
        }
        2 => a.emit_all(&[
            a::vsame(Same::Cmeq, arr, result, x, y),
            a::vlogic(Logic::And, true, result, result, va),
            a::vlogic(Logic::And, true, result, result, vb),
            a::vlogic(Logic::Orr, true, A, va, vb),
            a::vnot(true, A, A),
            a::vlogic(Logic::Orr, true, result, result, A),
        ]),
        _ => {
            // Ordered comparisons ignore bytes beyond the physical end,
            // but a terminator inside the register remains significant.
            a.emit_all(&[a::vsame(Same::Cmeq, arr, C, x, x), a::vmov(true, result, C)]);
            for n in 0..count {
                a.emit_all(&[
                    a::vdup_lane(arr, A, x, n),
                    a::vsame(Same::Cmeq, arr, A, A, y),
                    a::vlogic(Logic::And, true, A, A, vb),
                    a::vext(A, A, C, n << arr.log2()),
                    a::vdup_lane(arr, B, va, n),
                    a::vnot(true, B, B),
                    a::vlogic(Logic::Orr, true, A, A, B),
                    a::vlogic(Logic::And, true, result, result, A),
                ]);
            }
        }
    }
    match (ctl >> 4) & 3 {
        1 => a.emit(a::vnot(true, result, result)),
        3 => a.emit(a::vlogic(Logic::Eor, true, result, result, vb)),
        _ => {}
    }
    mask_bits(a, result, words, r(0));
    a.emit_all(&[
        a::cmp_imm(W, r(0), 0, false),
        a::cset(W, r(1), Cond::Ne),
        a::bfi(X, FLAGS, r(1), CARRY, 1),
        a::bfi(X, FLAGS, r(0), OVERFLOW, 1),
    ]);
    if matches!(i.mnemonic(), M::Pcmpestri | M::Pcmpistri) {
        if ctl & 64 == 0 {
            a.emit_all(&[
                a::orr_imm(W, r(0), r(0), 1 << count),
                a::rbit(W, r(0), r(0)),
                a::clz(W, pinned(1), r(0)),
            ]);
        } else {
            a.emit_all(&[
                a::clz(W, r(1), r(0)),
                a::eor_imm(W, r(1), r(1), 31),
                a::movz(W, r(2), count as u16, 0),
                a::csel(W, pinned(1), r(1), r(2), Cond::Ne),
            ]);
        }
    } else if ctl & 64 == 0 {
        a.emit(a::fmov_to_v(W, xmm(0), r(0)));
    } else {
        a.emit(a::vmov(true, xmm(0), result));
    }
}
