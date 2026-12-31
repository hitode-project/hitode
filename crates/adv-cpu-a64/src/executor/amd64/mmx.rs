//! MMX values stay in the canonical x87 image, so x87 value exits, FXSAVE
//! and fault recovery need no second copy. Lane operations run at XMM width
//! on zero-extended operands.
use super::{
    A, B, absolute, horizontal, integer, madd_bytes, mask_bits, packed_shift, shuffle,
    shuffle_bytes, sign_lanes, sum_abs_diff,
};
use crate::{
    asm::Label,
    encode::{
        self as a,
        Arr::{self, *},
        Logic, Narrowing, Permute, Reg, Same,
        Size::{W, X},
        VMem, VReg,
    },
    executor::amd64::{
        abi::{pinned, r, xmm},
        fp::to_int,
        lower::Lower,
    },
    translate::front::amd64::{Instruction, K, M, gpr},
};
use adv_cpu_core::amd64::Amd64State;
use std::mem::offset_of;

// The memory source arrives in v1, the packed helpers use v0 and v2-v4, and
// a unit can hold floating-point bounds in v6-v7.
const S: VReg = VReg::new(1);
const D: VReg = VReg::new(5);
// Address and transfer sequences preserve x2-x4.
const REGS: Reg = r(2);
const STATUS: Reg = r(3);
const STATE: Reg = r(4);

const SLOTS: u32 = offset_of!(Amd64State, x87_regs) as u32;
const STATUS_WORD: u32 = offset_of!(Amd64State, x87_status) as u32;
const TAG_WORD: u32 = offset_of!(Amd64State, x87_tag) as u32;

/// Address the x87 image. The entry frame keeps the state pointer at the
/// stack top.
const IMAGE: [u32; 3] = [
    a::ldr(X, STATE, Reg::ZR, 0),
    a::ldrh(STATUS, STATE, STATUS_WORD),
    a::add_imm(X, REGS, STATE, SLOTS, false),
];
/// Clear TOP and mark every tag valid.
const ENTER: [u32; 3] = [
    a::bfi(W, STATUS, Reg::ZR, 11, 3),
    a::strh(STATUS, STATE, STATUS_WORD),
    a::strh(Reg::ZR, STATE, TAG_WORD),
];

const fn slot(n: usize) -> i32 {
    (n * size_of::<adv_cpu_core::X87Register>()) as i32
}

fn converts(op: M) -> bool {
    matches!(
        op,
        M::Cvtpi2ps | M::Cvtpi2pd | M::Cvtps2pi | M::Cvttps2pi | M::Cvtpd2pi | M::Cvttpd2pi
    )
}

fn selected(i: &Instruction) -> bool {
    i.mnemonic() == M::Emms
        || converts(i.mnemonic())
        || i.op0_register().is_mm()
        || i.op1_register().is_mm()
}

impl Lower<'_> {
    /// Memory faults leave through the ordinary replay edge before any store
    /// to the x87 image. A pending x87 exception takes the exact exit first.
    pub fn mmx(&mut self, i: &Instruction, exact: Label) -> bool {
        if !selected(i) {
            return false;
        }
        let op = i.mnemonic();
        if op == M::Maskmovq {
            // Each selected byte has its own permission check, and all of
            // them precede the first write. The checked owner does both.
            self.a.b(exact);
            return true;
        }
        if converts(op) {
            self.mmx_convert(i, exact);
            return true;
        }
        self.a.emit_all(&IMAGE);
        self.pending(exact);
        if op == M::Emms {
            self.a
                .emit_all(&[a::movz(W, r(0), 0xffff, 0), a::strh(r(0), STATE, TAG_WORD)]);
            return true;
        }
        let (dest, source) = (i.op0_register(), i.op1_register());
        if dest.is_mm() {
            self.mmx_result(i, exact);
            self.write_slot(dest.number());
        } else {
            let from = slot(source.number());
            let size = if op == M::Movd { W } else { X };
            if i.op0_kind() == K::Memory {
                let bytes = if op == M::Movd { 4 } else { 8 };
                self.a.emit(a::ldur(size, r(1), REGS, from));
                self.address(i);
                self.memory(r(1), bytes, true, self.proven(i, bytes));
                let access = self.accesses.last_mut().unwrap();
                access.next = Some(i.next_ip());
                access.commit = Some(ENTER);
            } else if matches!(op, M::Pextrw | M::Pmovmskb) {
                let dst = pinned(gpr(dest).index);
                self.a.emit(a::vldur(VMem::D, D, REGS, from));
                if op == M::Pextrw {
                    let lane = u32::from(i.immediate8() & 3);
                    self.a.emit(a::vumov(1, dst, D, lane));
                } else {
                    mask_bits(&mut self.a, D, false, dst);
                }
            } else if dest.is_xmm() {
                self.a
                    .emit(a::vldur(VMem::D, xmm(dest.number()), REGS, from));
            } else {
                self.a
                    .emit(a::ldur(size, pinned(gpr(dest).index), REGS, from));
            }
        }
        self.a.emit_all(&ENTER);
        true
    }

    fn pending(&mut self, exact: Label) {
        self.a.emit(a::and_imm(W, r(5), STATUS, 0x80));
        self.a.cbz(W, true, r(5), exact);
    }

    fn write_slot(&mut self, n: usize) {
        self.a.emit_all(&[
            a::vstur(VMem::D, D, REGS, slot(n)),
            a::movz(W, r(0), 0xffff, 0),
            a::sturh(r(0), REGS, slot(n) + 8),
        ]);
    }

    /// The range checks use x3-x5, so the x87 image is addressed again once
    /// the result is ready. Nothing can leave the unit after that.
    fn mmx_convert(&mut self, i: &Instruction, exact: Label) {
        let op = i.mnemonic();
        let (dest, source) = (i.op0_register(), i.op1_register());
        // CVTPI2PS and CVTPI2PD from memory name no MMX register, so they
        // leave the x87 state alone.
        let enters = dest.is_mm() || source.is_mm();
        self.require_masked(exact);
        if enters {
            self.a.emit_all(&IMAGE);
            self.pending(exact);
        }
        if dest.is_mm() {
            let double = matches!(op, M::Cvtpd2pi | M::Cvttpd2pi);
            let trunc = matches!(op, M::Cvttps2pi | M::Cvttpd2pi);
            let mut s = self.vector_source(i, if double { 16 } else { 8 }, double);
            if !double && source.is_xmm() {
                // The high lanes are not operands and must not raise anything.
                self.a.emit(a::vmov(false, S, s));
                s = S;
            }
            let rounded = self.round_to_int(s, double, trunc, true, false, exact);
            to_int(&mut self.a, D, rounded, double);
        } else {
            let s = if source.is_mm() {
                self.a
                    .emit(a::vldur(VMem::D, S, REGS, slot(source.number())));
                S
            } else {
                self.vector_source(i, 8, false)
            };
            let dst = xmm(dest.number());
            // The high half of the source is zero, which converts exactly.
            self.a.emit_all(&if op == M::Cvtpi2ps {
                [a::vfromint(A, s), a::vins(3, dst, 0, A, 0)]
            } else {
                [a::vsxtl_2d(A, s), a::vfromint_2d(dst, A)]
            });
        }
        if enters {
            self.a.emit_all(&IMAGE);
            if dest.is_mm() {
                self.write_slot(dest.number());
            }
            self.a.emit_all(&ENTER);
        }
    }

    /// Leave the new significand in the low half of `D`.
    fn mmx_result(&mut self, i: &Instruction, exact: Label) {
        let op = i.mnemonic();
        let source = i.op1_register();
        let into = a::vldur(VMem::D, D, REGS, slot(i.op0_register().number()));
        let control = u32::from(i.immediate8());
        if op == M::Pinsrw {
            self.source(i, 1, r(0));
            self.a
                .emit_all(&[into, a::vins_general(1, D, control & 3, r(0))]);
            return;
        }
        let count = (i.op1_kind() == K::Immediate8).then_some(control);
        let s = if source.is_mm() {
            self.a
                .emit(a::vldur(VMem::D, S, REGS, slot(source.number())));
            S
        } else if source.is_gpr() {
            let size = if op == M::Movd { W } else { X };
            self.a
                .emit(a::fmov_to_v(size, S, pinned(gpr(source).index)));
            S
        } else if count.is_some() {
            A
        } else {
            self.vector_source(
                i,
                if source.is_xmm() {
                    8
                } else {
                    i.memory_size().size() as u32
                },
                false,
            )
        };
        if matches!(op, M::Movd | M::Movq | M::Movdq2q) {
            self.a.emit(a::vmov(false, D, s));
            return;
        }
        let a = &mut self.a;
        a.emit(into);
        if matches!(op, M::Phaddw | M::Phaddd) {
            let arr = if op == M::Phaddw { H4 } else { S2 };
            a.emit(a::vsame(Same::Addp, arr, D, D, s));
            return;
        }
        if let Some((op, arr)) = integer(op) {
            a.emit(a::vsame(op, arr, D, D, s));
            return;
        }
        match op {
            M::Psllw
            | M::Pslld
            | M::Psllq
            | M::Psrlw
            | M::Psrld
            | M::Psrlq
            | M::Psraw
            | M::Psrad => packed_shift(a, op, D, s, count),
            M::Pand => a.emit(a::vlogic(Logic::And, false, D, D, s)),
            M::Pandn => a.emit(a::vlogic(Logic::Bic, false, D, s, D)),
            M::Por => a.emit(a::vlogic(Logic::Orr, false, D, D, s)),
            M::Pxor => a.emit(a::vlogic(Logic::Eor, false, D, D, s)),
            M::Pmulhw | M::Pmulhuw => a.emit_all(&[
                a::vmull(op == M::Pmulhw, H4, A, D, s),
                a::vshrn(H4, D, A, 16),
            ]),
            M::Pmaddubsw => madd_bytes(a, D, s),
            M::Pmulhrsw => a.emit_all(&[
                a::vmull(true, H4, A, D, s),
                a::vshrn(H4, D, A, 15) | 1 << 11, // rshrn
            ]),
            M::Pmaddwd => a.emit_all(&[
                a::vmull(true, H4, A, D, s),
                a::vsame(Same::Addp, S4, D, A, A),
            ]),
            M::Pmuludq => a.emit(a::vmull(false, S2, D, D, s)),
            M::Packsswb | M::Packssdw | M::Packuswb => {
                let (narrow, arr) = match op {
                    M::Packsswb => (Narrowing::Sqxtn, B8),
                    M::Packssdw => (Narrowing::Sqxtn, H4),
                    _ => (Narrowing::Sqxtun, B8),
                };
                a.emit_all(&[a::vins(3, D, 1, s, 0), a::vnarrow(narrow, arr, D, D)]);
            }
            M::Psadbw => sum_abs_diff(a, D, s),
            M::Pshufw => shuffle(a, M::Pshuflw, D, s, control),
            M::Pshufb => shuffle_bytes(a, 0x87, D, s),
            M::Palignr if control >= 16 => a.emit(a::vzero(true, D)),
            M::Palignr => a.emit_all(&[
                a::vmov(false, A, s),
                a::vins(3, A, 1, D, 0),
                a::vzero(true, B),
                a::vext(D, A, B, control),
            ]),
            M::Pabsb | M::Pabsw | M::Pabsd => a.emit(absolute(op, D, s)),
            M::Psignb | M::Psignw | M::Psignd => sign_lanes(a, op, D, s),
            M::Phaddsw | M::Phsubw | M::Phsubd | M::Phsubsw => horizontal(a, op, false, D, s),
            M::Punpcklbw | M::Punpckhbw => a.emit(interleave(op == M::Punpckhbw, B8, s)),
            M::Punpcklwd | M::Punpckhwd => a.emit(interleave(op == M::Punpckhwd, H4, s)),
            M::Punpckldq | M::Punpckhdq => a.emit(interleave(op == M::Punpckhdq, S2, s)),
            // Decoding admits no other form.
            _ => a.b(exact),
        }
    }
}

fn interleave(high: bool, arr: Arr, s: VReg) -> u32 {
    let op = if high { Permute::Zip2 } else { Permute::Zip1 };
    a::vpermute(op, arr, D, D, s)
}
