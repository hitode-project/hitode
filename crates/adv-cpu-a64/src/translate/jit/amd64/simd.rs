//! Scalar and packed SSE/SSE2 AArch64 lowering for AMD64 blocks.
//!
//! Guards non-default MXCSR rounding or unmasked FP exceptions back to the
//! interpreter so exact architectural MXCSR behavior is preserved.

use super::abi::{
    ADDR_REG, RFLAGS_REG, SCRATCH, STATE_OFF_MXCSR, STATE_REG, emit_mov_imm64, xmm_reg,
};
use super::mem::{emit_addr, emit_align_check, emit_tlb_read, emit_tlb_write_smc};
use crate::asm::{Asm, Label};
use crate::encode::{self, Arr, Cond, Float, Logic, Reg, Size, Unary, VReg};
use crate::translate::front::amd64::block::{
    Amd64SseArithKind, Amd64SseCmpKind, Amd64SseCvtKind, Amd64SseIntKind, Amd64SseLogicKind,
    Amd64SseMoveKind, Amd64SseOperand, RFLAGS_AF, RFLAGS_CF, RFLAGS_OF, RFLAGS_PF, RFLAGS_SF,
    RFLAGS_ZF,
};
use adv_cpu_core::OperandWidth;

/// Scratch vector registers (strictly above resident `v0..=v15`).
const VTMP0: VReg = VReg::new(16);
const VTMP1: VReg = VReg::new(17);
const VTMP2: VReg = VReg::new(18);

/// Default MXCSR control mask: RC=00 (nearest), FZ=0, DAZ=0, masks=all 1 (`0x1f80`).
pub const MXCSR_CONTROL_MASK: u64 = 0xffc0;
pub const MXCSR_DEFAULT_CONTROL: u64 = 0x1f80;

/// Guard that MXCSR uses default rounding/masks/FTZ/DAZ before FP arithmetic.
pub fn emit_mxcsr_default_guard(a: &mut Asm, fallback: Label) {
    a.emit(encode::ldr(Size::W, SCRATCH, STATE_REG, STATE_OFF_MXCSR));
    a.emit(encode::and_imm(
        Size::W,
        SCRATCH,
        SCRATCH,
        MXCSR_CONTROL_MASK,
    ));
    emit_mov_imm64(a, Reg::new(0), MXCSR_DEFAULT_CONTROL);
    a.emit(encode::cmp(
        Size::W,
        SCRATCH,
        Reg::new(0),
        encode::Shift::Lsl,
        0,
    ));
    a.b_cond(Cond::Ne, fallback);
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_move(
    a: &mut Asm,
    kind: Amd64SseMoveKind,
    dst_xmm: Option<u8>,
    src_xmm: Option<u8>,
    addr: Option<crate::translate::front::amd64::block::Amd64Addr>,
    aligned: bool,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
    smc_exit: Label,
) {
    match (dst_xmm, src_xmm, addr) {
        (Some(d), Some(s), None) => {
            let vd = xmm_reg(d);
            let vs = xmm_reg(s);
            match kind {
                Amd64SseMoveKind::Movss => {
                    // Preserve upper 96 bits of destination!
                    a.emit(encode::vins(2, vd, 0, vs, 0));
                }
                Amd64SseMoveKind::Movsd => {
                    // Preserve upper 64 bits of destination!
                    a.emit(encode::vins(3, vd, 0, vs, 0));
                }
                Amd64SseMoveKind::MovqZeroHi => {
                    // 64-bit ASIMD ORR copies low 64 bits and zeroes bits 127:64.
                    a.emit(encode::vmov(false, vd, vs));
                }
                _ => {
                    if vd != vs {
                        a.emit(encode::vmov(true, vd, vs));
                    }
                }
            }
        }
        (Some(d), None, Some(mem)) => {
            emit_addr(a, mem, false, Some(gs_fault));
            if aligned {
                emit_align_check(a, 16, misalign_fault);
            }
            match kind {
                Amd64SseMoveKind::Movlps => {
                    emit_tlb_read(a, 8, None, Some(VTMP0), true, fault_exit);
                    a.emit(encode::vins(3, xmm_reg(d), 0, VTMP0, 0));
                }
                Amd64SseMoveKind::Movhps => {
                    emit_tlb_read(a, 8, None, Some(VTMP0), true, fault_exit);
                    a.emit(encode::vins(3, xmm_reg(d), 1, VTMP0, 0));
                }
                _ => {
                    let width = match kind {
                        Amd64SseMoveKind::Movss => 4,
                        Amd64SseMoveKind::Movsd => 8,
                        _ => 16,
                    };
                    // Scalar loads from memory zero the upper lanes automatically with ldr S/D!
                    emit_tlb_read(a, width, None, Some(xmm_reg(d)), true, fault_exit);
                }
            }
        }
        (None, Some(s), Some(mem)) => {
            emit_addr(a, mem, false, Some(gs_fault));
            if aligned {
                emit_align_check(a, 16, misalign_fault);
            }
            let (width, src_v) = match kind {
                Amd64SseMoveKind::Movss => (4, xmm_reg(s)),
                Amd64SseMoveKind::Movsd | Amd64SseMoveKind::Movlps => (8, xmm_reg(s)),
                Amd64SseMoveKind::Movhps => {
                    a.emit(encode::vins(3, VTMP0, 0, xmm_reg(s), 1));
                    (8, VTMP0)
                }
                _ => (16, xmm_reg(s)),
            };
            emit_tlb_write_smc(
                a,
                width,
                None,
                Some(src_v),
                true,
                fault_exit,
                Some(smc_exit),
            );
        }
        _ => unreachable!(),
    }
}

fn load_sse_src(
    a: &mut Asm,
    src: Amd64SseOperand,
    width: usize,
    aligned: bool,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) -> VReg {
    match src {
        Amd64SseOperand::Xmm(s) => xmm_reg(s),
        Amd64SseOperand::Mem(mem) => {
            emit_addr(a, mem, false, Some(gs_fault));
            if aligned && width == 16 {
                emit_align_check(a, 16, misalign_fault);
            }
            emit_tlb_read(a, width, None, Some(VTMP0), true, fault_exit);
            VTMP0
        }
        Amd64SseOperand::Gpr(_) => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_arith(
    a: &mut Asm,
    kind: Amd64SseArithKind,
    dst: u8,
    src: Amd64SseOperand,
    aligned: bool,
    mxcsr_fallback: Label,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) {
    let is_recip = matches!(
        kind,
        Amd64SseArithKind::Rcpss
            | Amd64SseArithKind::Rsqrtss
            | Amd64SseArithKind::Rcpps
            | Amd64SseArithKind::Rsqrtps
    );
    if !is_recip {
        emit_mxcsr_default_guard(a, mxcsr_fallback);
    }
    let width = match kind {
        Amd64SseArithKind::Addss
        | Amd64SseArithKind::Subss
        | Amd64SseArithKind::Mulss
        | Amd64SseArithKind::Divss
        | Amd64SseArithKind::Sqrtss
        | Amd64SseArithKind::Rcpss
        | Amd64SseArithKind::Rsqrtss
        | Amd64SseArithKind::Minss
        | Amd64SseArithKind::Maxss => 4,
        Amd64SseArithKind::Addsd
        | Amd64SseArithKind::Subsd
        | Amd64SseArithKind::Mulsd
        | Amd64SseArithKind::Divsd
        | Amd64SseArithKind::Sqrtsd
        | Amd64SseArithKind::Minsd
        | Amd64SseArithKind::Maxsd => 8,
        _ => 16,
    };
    let vs = load_sse_src(a, src, width, aligned, gs_fault, misalign_fault, fault_exit);
    let vd = xmm_reg(dst);
    match kind {
        Amd64SseArithKind::Addss => {
            a.emit(encode::sfloat(Float::Fadd, VTMP1, vd, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Subss => {
            a.emit(encode::sfloat(Float::Fsub, VTMP1, vd, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Mulss => {
            a.emit(encode::sfloat(Float::Fmul, VTMP1, vd, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Divss => {
            a.emit(encode::sfloat(Float::Fdiv, VTMP1, vd, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Sqrtss => {
            a.emit(encode::fsqrt(true, false, VTMP1, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Rcpss => {
            a.emit(encode::movz(Size::W, Reg::new(0), 0x3f80, 16));
            a.emit(encode::fmov_to_v(Size::W, VTMP2, Reg::new(0)));
            a.emit(encode::sfloat(Float::Fdiv, VTMP1, VTMP2, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Rsqrtss => {
            a.emit(encode::fsqrt(true, false, VTMP1, vs));
            a.emit(encode::movz(Size::W, Reg::new(0), 0x3f80, 16));
            a.emit(encode::fmov_to_v(Size::W, VTMP2, Reg::new(0)));
            a.emit(encode::sfloat(Float::Fdiv, VTMP1, VTMP2, VTMP1));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Minss | Amd64SseArithKind::Maxss => {
            let (rn, rm) = if kind == Amd64SseArithKind::Maxss {
                (vd, vs)
            } else {
                (vs, vd)
            };
            a.emit(encode::vfloat(Float::Fcmgt, true, VTMP1, rn, rm));
            a.emit(encode::vlogic(Logic::Bsl, true, VTMP1, vd, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Addsd => {
            a.emit(encode::dfloat(Float::Fadd, VTMP1, vd, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Subsd => {
            a.emit(encode::dfloat(Float::Fsub, VTMP1, vd, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Mulsd => {
            a.emit(encode::dfloat(Float::Fmul, VTMP1, vd, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Divsd => {
            a.emit(encode::dfloat(Float::Fdiv, VTMP1, vd, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Sqrtsd => {
            a.emit(encode::fsqrt(true, true, VTMP1, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Minsd | Amd64SseArithKind::Maxsd => {
            let (rn, rm) = if kind == Amd64SseArithKind::Maxsd {
                (vd, vs)
            } else {
                (vs, vd)
            };
            a.emit(encode::vfloat_2d(Float::Fcmgt, VTMP1, rn, rm));
            a.emit(encode::vlogic(Logic::Bsl, true, VTMP1, vd, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseArithKind::Addps => a.emit(encode::vfloat(Float::Fadd, true, vd, vd, vs)),
        Amd64SseArithKind::Subps => a.emit(encode::vfloat(Float::Fsub, true, vd, vd, vs)),
        Amd64SseArithKind::Mulps => a.emit(encode::vfloat(Float::Fmul, true, vd, vd, vs)),
        Amd64SseArithKind::Divps => a.emit(encode::vfloat(Float::Fdiv, true, vd, vd, vs)),
        Amd64SseArithKind::Sqrtps => a.emit(encode::fsqrt(false, false, vd, vs)),
        Amd64SseArithKind::Rcpps => {
            a.emit(encode::movz(Size::W, Reg::new(0), 0x3f80, 16));
            a.emit(encode::vdup(Arr::S4, VTMP2, Reg::new(0)));
            a.emit(encode::vfloat(Float::Fdiv, true, vd, VTMP2, vs));
        }
        Amd64SseArithKind::Rsqrtps => {
            a.emit(encode::fsqrt(false, false, VTMP1, vs));
            a.emit(encode::movz(Size::W, Reg::new(0), 0x3f80, 16));
            a.emit(encode::vdup(Arr::S4, VTMP2, Reg::new(0)));
            a.emit(encode::vfloat(Float::Fdiv, true, vd, VTMP2, VTMP1));
        }
        Amd64SseArithKind::Addpd => a.emit(encode::vfloat_2d(Float::Fadd, vd, vd, vs)),
        Amd64SseArithKind::Subpd => a.emit(encode::vfloat_2d(Float::Fsub, vd, vd, vs)),
        Amd64SseArithKind::Mulpd => a.emit(encode::vfloat_2d(Float::Fmul, vd, vd, vs)),
        Amd64SseArithKind::Divpd => a.emit(encode::vfloat_2d(Float::Fdiv, vd, vd, vs)),
        Amd64SseArithKind::Sqrtpd => a.emit(encode::fsqrt(false, true, vd, vs)),
        Amd64SseArithKind::Minps | Amd64SseArithKind::Maxps => {
            let (rn, rm) = if kind == Amd64SseArithKind::Maxps {
                (vd, vs)
            } else {
                (vs, vd)
            };
            a.emit(encode::vfloat(Float::Fcmgt, true, VTMP1, rn, rm));
            a.emit(encode::vlogic(Logic::Bsl, true, VTMP1, vd, vs));
            a.emit(encode::vmov(true, vd, VTMP1));
        }
        Amd64SseArithKind::Minpd | Amd64SseArithKind::Maxpd => {
            let (rn, rm) = if kind == Amd64SseArithKind::Maxpd {
                (vd, vs)
            } else {
                (vs, vd)
            };
            a.emit(encode::vfloat_2d(Float::Fcmgt, VTMP1, rn, rm));
            a.emit(encode::vlogic(Logic::Bsl, true, VTMP1, vd, vs));
            a.emit(encode::vmov(true, vd, VTMP1));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_logic(
    a: &mut Asm,
    kind: Amd64SseLogicKind,
    dst: u8,
    src: Amd64SseOperand,
    aligned: bool,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) {
    let vs = load_sse_src(a, src, 16, aligned, gs_fault, misalign_fault, fault_exit);
    let vd = xmm_reg(dst);
    match kind {
        Amd64SseLogicKind::Andnps | Amd64SseLogicKind::Andnpd | Amd64SseLogicKind::Pandn => {
            // x86 PANDN/ANDNPS/ANDNPD computes (!dst) & src = BIC(src, dst).
            a.emit(encode::vlogic(Logic::Bic, true, vd, vs, vd));
        }
        _ => {
            let op = match kind {
                Amd64SseLogicKind::Xorps | Amd64SseLogicKind::Xorpd | Amd64SseLogicKind::Pxor => {
                    Logic::Eor
                }
                Amd64SseLogicKind::Andps | Amd64SseLogicKind::Andpd | Amd64SseLogicKind::Pand => {
                    Logic::And
                }
                Amd64SseLogicKind::Orps | Amd64SseLogicKind::Orpd | Amd64SseLogicKind::Por => {
                    Logic::Orr
                }
                _ => unreachable!(),
            };
            a.emit(encode::vlogic(op, true, vd, vd, vs));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_int_arith(
    a: &mut Asm,
    kind: Amd64SseIntKind,
    dst: u8,
    src: Amd64SseOperand,
    aligned: bool,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) {
    let vs = load_sse_src(a, src, 16, aligned, gs_fault, misalign_fault, fault_exit);
    let vd = xmm_reg(dst);
    match kind {
        Amd64SseIntKind::Same(op, size) => {
            a.emit(encode::vsame(op, Arr::new(size.into(), true), vd, vd, vs))
        }
        Amd64SseIntKind::Unpack(op, size) => a.emit(encode::vpermute(
            op,
            Arr::new(size.into(), true),
            vd,
            vd,
            vs,
        )),
        Amd64SseIntKind::Movhlps => {
            a.emit(encode::vpermute(encode::Permute::Zip2, Arr::D2, vd, vs, vd))
        }
        Amd64SseIntKind::Pack(op, size) => {
            crate::translate::lower::amd64::emit_pack(a, op, size, vd, vd, vs)
        }
        Amd64SseIntKind::MulHigh(signed) => {
            a.emit(encode::vmull(signed, Arr::H4, VTMP1, vd, vs));
            a.emit(encode::vmull(signed, Arr::H8, VTMP2, vd, vs));
            a.emit(encode::vpermute(
                encode::Permute::Uzp2,
                Arr::H8,
                vd,
                VTMP1,
                VTMP2,
            ));
        }
        Amd64SseIntKind::MulAdd => {
            a.emit(encode::vmull(true, Arr::H4, VTMP1, vd, vs));
            a.emit(encode::vmull(true, Arr::H8, VTMP2, vd, vs));
            a.emit(encode::vsame(encode::Same::Addp, Arr::S4, vd, VTMP1, VTMP2));
        }
        Amd64SseIntKind::MulAddBytes => {
            crate::translate::lower::amd64::emit_mul_add_bytes(a, vd, vd, vs, VTMP1, VTMP2)
        }
        Amd64SseIntKind::MulHighRound => {
            crate::translate::lower::amd64::emit_mul_high_round(a, vd, vd, vs, VTMP1, VTMP2)
        }
        Amd64SseIntKind::SadBytes => crate::translate::lower::amd64::emit_sad_bytes(a, vd, vd, vs),
        Amd64SseIntKind::ShuffleBytes => {
            crate::translate::lower::amd64::emit_shuffle_bytes(a, vd, vd, vs, VTMP1)
        }
        Amd64SseIntKind::Align(imm) => {
            crate::translate::lower::amd64::emit_align(a, vd, vd, vs, imm, VTMP1)
        }
        Amd64SseIntKind::Shufps(imm) => {
            crate::translate::lower::amd64::emit_shuffle32(a, vd, vd, vs, imm)
        }
        Amd64SseIntKind::Pshufd(imm) => {
            crate::translate::lower::amd64::emit_shuffle32(a, vd, vs, vs, imm)
        }
        Amd64SseIntKind::Pshuflw(imm) => {
            a.emit(encode::vmov(true, VTMP1, vs));
            for lane in 0..4 {
                let from = u32::from(imm >> (2 * lane)) & 3;
                a.emit(encode::vins(1, VTMP1, lane, vs, from));
            }
            a.emit(encode::vmov(true, vd, VTMP1));
        }
        Amd64SseIntKind::Pshufhw(imm) => {
            a.emit(encode::vmov(true, VTMP1, vs));
            for lane in 0..4 {
                let from = 4 + (u32::from(imm >> (2 * lane)) & 3);
                a.emit(encode::vins(1, VTMP1, 4 + lane, vs, from));
            }
            a.emit(encode::vmov(true, vd, VTMP1));
        }
        Amd64SseIntKind::Shift(op, size, count) => {
            let arr = Arr::new(size.into(), true);
            if count != 0 {
                let bits = arr.bits();
                if matches!(op, encode::ShiftImm::Shl | encode::ShiftImm::Ushr)
                    && u32::from(count) >= bits
                {
                    a.emit(encode::vzero(true, vd));
                } else {
                    a.emit(encode::vshift(op, arr, vd, vd, u32::from(count).min(bits)));
                }
            }
        }
        Amd64SseIntKind::ShiftBy(op, size) => {
            let arr = Arr::new(size.into(), true);
            a.emit(encode::fmov_from_v(Size::X, Reg::new(0), vs));
            a.emit(encode::movz(Size::X, Reg::new(1), arr.bits() as u16, 0));
            a.emit(encode::cmp(
                Size::X,
                Reg::new(0),
                Reg::new(1),
                encode::Shift::Lsl,
                0,
            ));
            a.emit(encode::csel(
                Size::X,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                Cond::Lo,
            ));
            if op != encode::ShiftImm::Shl {
                a.emit(encode::sub(
                    Size::X,
                    Reg::new(0),
                    Reg::ZR,
                    Reg::new(0),
                    encode::Shift::Lsl,
                    0,
                ));
            }
            let same = if op == encode::ShiftImm::Sshr {
                encode::Same::Sshl
            } else {
                encode::Same::Ushl
            };
            a.emit(encode::vdup(arr, VTMP1, Reg::new(0)));
            a.emit(encode::vsame(same, arr, vd, vd, VTMP1));
        }
        Amd64SseIntKind::ShiftBytes(left, count) => {
            let count = u32::from(count);
            if count >= 16 {
                a.emit(encode::vzero(true, vd));
            } else if count != 0 {
                a.emit(encode::vzero(true, VTMP1));
                a.emit(if left {
                    encode::vext(vd, VTMP1, vd, 16 - count)
                } else {
                    encode::vext(vd, vd, VTMP1, count)
                });
            }
        }
    }
}

/// Emit `UCOMISS`/`UCOMISD`/`COMISS`/`COMISD`, writing exact `ZF`, `PF`, `CF`
/// and clearing `OF`, `SF`, `AF` in `RFLAGS_REG` (`x14`).
pub fn emit_sse_cmp(
    a: &mut Asm,
    kind: Amd64SseCmpKind,
    dst: u8,
    src: Amd64SseOperand,
    gs_fault: Label,
    fault_exit: Label,
) {
    let width = match kind {
        Amd64SseCmpKind::Ucomiss | Amd64SseCmpKind::Comiss => 4,
        Amd64SseCmpKind::Ucomisd | Amd64SseCmpKind::Comisd => 8,
    };
    let vs = load_sse_src(a, src, width, false, gs_fault, fault_exit, fault_exit);
    let vd = xmm_reg(dst);
    match kind {
        Amd64SseCmpKind::Ucomiss => a.emit(encode::fcmps(vd, vs)),
        Amd64SseCmpKind::Comiss => a.emit(encode::fcmpes(vd, vs)),
        Amd64SseCmpKind::Ucomisd => a.emit(encode::fcmp(vd, vs)),
        Amd64SseCmpKind::Comisd => a.emit(encode::fcmpe(vd, vs)),
    }
    // AArch64 fcmp sets NZCV:
    // - Greater:   0010 (GT)  -> ZF=0, PF=0, CF=0
    // - Less:      1000 (MI)  -> ZF=0, PF=0, CF=1
    // - Equal:     0110 (EQ)  -> ZF=1, PF=0, CF=0
    // - Unordered: 0011 (VS)  -> ZF=1, PF=1, CF=1
    let clear_mask = !(RFLAGS_CF | RFLAGS_PF | RFLAGS_AF | RFLAGS_ZF | RFLAGS_SF | RFLAGS_OF);
    emit_mov_imm64(a, SCRATCH, clear_mask);
    a.emit(encode::and(
        Size::X,
        RFLAGS_REG,
        RFLAGS_REG,
        SCRATCH,
        encode::Shift::Lsl,
        0,
    ));
    // CF = (N==1 || V==1) -> Lo (C==0) covers both Less (1000) and Wait: Unordered is 0011 (C=1, V=1)!
    // Specifically:
    //   ZF = (Z==1 || V==1)
    //   PF = (V==1)
    //   CF = (N==1 || V==1)
    let is_unord = a.label();
    let is_eq = a.label();
    let is_lt = a.label();
    let cmp_done = a.label();
    a.b_cond(Cond::Vs, is_unord);
    a.b_cond(Cond::Eq, is_eq);
    a.b_cond(Cond::Mi, is_lt);
    a.b(cmp_done);

    a.bind(is_unord);
    emit_mov_imm64(a, SCRATCH, RFLAGS_ZF | RFLAGS_PF | RFLAGS_CF);
    a.emit(encode::orr(
        Size::X,
        RFLAGS_REG,
        RFLAGS_REG,
        SCRATCH,
        encode::Shift::Lsl,
        0,
    ));
    a.b(cmp_done);

    a.bind(is_eq);
    a.emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_ZF));
    a.b(cmp_done);

    a.bind(is_lt);
    a.emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_CF));
    a.bind(cmp_done);
}

pub fn emit_insert_word(
    a: &mut Asm,
    dst: u8,
    src: Amd64SseOperand,
    lane: u8,
    gs_fault: Label,
    fault_exit: Label,
) {
    let word = match src {
        Amd64SseOperand::Gpr(reg) => super::abi::gpr_reg(reg.index),
        Amd64SseOperand::Mem(mem) => {
            emit_addr(a, mem, false, Some(gs_fault));
            emit_tlb_read(a, 2, Some(Reg::new(0)), None, true, fault_exit);
            Reg::new(0)
        }
        Amd64SseOperand::Xmm(_) => unreachable!(),
    };
    a.emit(encode::vins_general(1, xmm_reg(dst), lane.into(), word));
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_packed_cmp(
    a: &mut Asm,
    pred: u8,
    double: bool,
    packed: bool,
    dst: u8,
    src: Amd64SseOperand,
    mxcsr_fallback: Label,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) {
    emit_mxcsr_default_guard(a, mxcsr_fallback);
    let width = if packed {
        16
    } else if double {
        8
    } else {
        4
    };
    let vs = load_sse_src(a, src, width, packed, gs_fault, misalign_fault, fault_exit);
    let vd = xmm_reg(dst);
    let fcmp = |op: Float, rd: VReg, rn: VReg, rm: VReg| -> u32 {
        if double {
            encode::vfloat_2d(op, rd, rn, rm)
        } else {
            encode::vfloat(op, true, rd, rn, rm)
        }
    };
    let out = if packed { vd } else { VTMP1 };
    match pred & 7 {
        0 => a.emit(fcmp(Float::Fcmeq, out, vd, vs)), // EQ
        1 => a.emit(fcmp(Float::Fcmgt, out, vs, vd)), // LT: b > a
        2 => a.emit(fcmp(Float::Fcmge, out, vs, vd)), // LE: b >= a
        3 => {
            // UNORD: !(a == a && b == b)
            a.emit(fcmp(Float::Fcmeq, VTMP1, vd, vd));
            a.emit(fcmp(Float::Fcmeq, VTMP2, vs, vs));
            a.emit(encode::vlogic(Logic::And, true, out, VTMP1, VTMP2));
            a.emit(encode::vnot(true, out, out));
        }
        4 => {
            // NEQ: !(a == b)
            a.emit(fcmp(Float::Fcmeq, out, vd, vs));
            a.emit(encode::vnot(true, out, out));
        }
        5 => {
            // NLT: !(b > a)
            a.emit(fcmp(Float::Fcmgt, out, vs, vd));
            a.emit(encode::vnot(true, out, out));
        }
        6 => {
            // NLE: !(b >= a)
            a.emit(fcmp(Float::Fcmge, out, vs, vd));
            a.emit(encode::vnot(true, out, out));
        }
        _ => {
            // ORD: (a == a) && (b == b)
            a.emit(fcmp(Float::Fcmeq, VTMP1, vd, vd));
            a.emit(fcmp(Float::Fcmeq, VTMP2, vs, vs));
            a.emit(encode::vlogic(Logic::And, true, out, VTMP1, VTMP2));
        }
    }
    if !packed {
        let log2 = if double { 3 } else { 2 };
        a.emit(encode::vins(log2, vd, 0, VTMP1, 0));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn emit_sse_cvt(
    a: &mut Asm,
    kind: Amd64SseCvtKind,
    dst: Amd64SseOperand,
    src: Amd64SseOperand,
    mxcsr_fallback: Label,
    gs_fault: Label,
    misalign_fault: Label,
    fault_exit: Label,
) {
    emit_mxcsr_default_guard(a, mxcsr_fallback);
    match kind {
        Amd64SseCvtKind::Cvtsi2ss | Amd64SseCvtKind::Cvtsi2sd => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vd = xmm_reg(d);
            let is_double = kind == Amd64SseCvtKind::Cvtsi2sd;
            match src {
                Amd64SseOperand::Gpr(g) => {
                    let size = if g.width == OperandWidth::Bits64 {
                        Size::X
                    } else {
                        Size::W
                    };
                    let rs = super::abi::gpr_reg(g.index);
                    if is_double {
                        a.emit(encode::scvtf(size, VTMP1, rs));
                        a.emit(encode::vins(3, vd, 0, VTMP1, 0));
                    } else {
                        a.emit(encode::scvtf_s(size, VTMP1, rs));
                        a.emit(encode::vins(2, vd, 0, VTMP1, 0));
                    }
                }
                Amd64SseOperand::Mem(mem) => {
                    emit_addr(a, mem, false, Some(gs_fault));
                    emit_tlb_read(a, 4, Some(Reg::new(0)), None, true, fault_exit);
                    if is_double {
                        a.emit(encode::scvtf(Size::W, VTMP1, Reg::new(0)));
                        a.emit(encode::vins(3, vd, 0, VTMP1, 0));
                    } else {
                        a.emit(encode::scvtf_s(Size::W, VTMP1, Reg::new(0)));
                        a.emit(encode::vins(2, vd, 0, VTMP1, 0));
                    }
                }
                _ => unreachable!(),
            }
        }
        Amd64SseCvtKind::Cvttss2si | Amd64SseCvtKind::Cvttsd2si => {
            let Amd64SseOperand::Gpr(g) = dst else {
                unreachable!()
            };
            let size = if g.width == OperandWidth::Bits64 {
                Size::X
            } else {
                Size::W
            };
            let width = if kind == Amd64SseCvtKind::Cvttsd2si {
                8
            } else {
                4
            };
            let vs = load_sse_src(a, src, width, false, gs_fault, fault_exit, fault_exit);
            let rd = super::abi::gpr_reg(g.index);
            if width == 8 {
                a.emit(encode::fcvt_int_mode(size, 3, rd, vs));
            } else {
                a.emit(encode::fcvt_int_s_mode(size, 3, rd, vs));
            }
        }
        Amd64SseCvtKind::Cvtss2sd => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vd = xmm_reg(d);
            let vs = load_sse_src(a, src, 4, false, gs_fault, fault_exit, fault_exit);
            a.emit(encode::unary(Unary::Widen, VTMP1, vs));
            a.emit(encode::vins(3, vd, 0, VTMP1, 0));
        }
        Amd64SseCvtKind::Cvtsd2ss => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vd = xmm_reg(d);
            let vs = load_sse_src(a, src, 8, false, gs_fault, fault_exit, fault_exit);
            a.emit(encode::unary(Unary::Narrow, VTMP1, vs));
            a.emit(encode::vins(2, vd, 0, VTMP1, 0));
        }
        Amd64SseCvtKind::Cvtdq2ps => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 16, true, gs_fault, misalign_fault, fault_exit);
            a.emit(encode::vfromint(xmm_reg(d), vs));
        }
        Amd64SseCvtKind::Cvttps2dq | Amd64SseCvtKind::Cvtps2dq => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 16, true, gs_fault, misalign_fault, fault_exit);
            let rounding = if kind == Amd64SseCvtKind::Cvttps2dq {
                3
            } else {
                0
            };
            // If any lane is NaN, Inf, or outside [-2^31, 2^31), AArch64 sets
            // FPSR.IOC (bit 0); bail before writing vd so the interpreter emits
            // x86's 0x8000_0000 indefinite integer value.
            a.emit(encode::msr_fpsr(Reg::ZR));
            a.emit(encode::vfcvt_int_mode(false, rounding, VTMP1, vs));
            a.emit(encode::mrs_fpsr(Reg::new(0)));
            a.tbz(true, Reg::new(0), 0, mxcsr_fallback);
            a.emit(encode::vmov(true, xmm_reg(d), VTMP1));
        }
        Amd64SseCvtKind::Cvttpd2dq | Amd64SseCvtKind::Cvtpd2dq => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 16, true, gs_fault, misalign_fault, fault_exit);
            // Convert 2x f64 -> 2x i64, then verify both lanes fit in i32 and
            // FPSR.IOC == 0; otherwise bail to interpreter for x86 0x8000_0000.
            a.emit(encode::msr_fpsr(Reg::ZR));
            if kind == Amd64SseCvtKind::Cvttpd2dq {
                a.emit(encode::vfcvtzs_2d(VTMP1, vs));
            } else {
                a.emit(encode::vfcvtns_2d(VTMP1, vs));
            }
            a.emit(encode::mrs_fpsr(Reg::new(0)));
            a.tbz(true, Reg::new(0), 0, mxcsr_fallback);
            a.emit(encode::vxtn_2s(VTMP2, VTMP1));
            a.emit(encode::vsxtl_2d(VTMP0, VTMP2));
            a.emit(encode::vlogic(Logic::Eor, true, VTMP0, VTMP0, VTMP1));
            a.emit(encode::vumov(3, Reg::new(0), VTMP0, 0));
            a.emit(encode::vumov(3, Reg::new(1), VTMP0, 1));
            a.emit(encode::orr(
                Size::X,
                Reg::new(0),
                Reg::new(0),
                Reg::new(1),
                encode::Shift::Lsl,
                0,
            ));
            a.cbz(Size::X, true, Reg::new(0), mxcsr_fallback);
            a.emit(encode::vmov(true, xmm_reg(d), VTMP2));
        }
        Amd64SseCvtKind::Cvtps2pd => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 8, false, gs_fault, fault_exit, fault_exit);
            a.emit(encode::vwiden(xmm_reg(d), vs));
        }
        Amd64SseCvtKind::Cvtpd2ps => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 16, true, gs_fault, misalign_fault, fault_exit);
            a.emit(encode::vnarrow_f(xmm_reg(d), vs));
        }
        Amd64SseCvtKind::Cvtdq2pd => {
            let Amd64SseOperand::Xmm(d) = dst else {
                unreachable!()
            };
            let vs = load_sse_src(a, src, 8, false, gs_fault, fault_exit, fault_exit);
            a.emit(encode::vsxtl_2d(VTMP1, vs));
            a.emit(encode::vfromint_2d(xmm_reg(d), VTMP1));
        }
    }
    let _ = ADDR_REG;
}
