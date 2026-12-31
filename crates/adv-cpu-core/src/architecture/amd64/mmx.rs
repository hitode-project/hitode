//! MMX forms of the AMD64 execution slice. The registers are the
//! significands of the physical x87 slots, independent of TOP.
use super::{
    PackedIntOp, apply_packed_int, convert_lanes, low_lane, madd_words, read, read_insert_word,
    simd_isa::{horizontal, madd_bytes, mul_round_words, sign_lanes},
    sum_abs_diff, write,
};
use crate::{
    X87Register,
    amd64::{Access, Gpr, GuestAddressSpace, ScalarState, ScalarStepError, sign_extend_bits},
    floating::packed::{Kernel, kernel},
};
use iced_x86::{Code, Instruction, OpKind};

#[derive(Clone, Copy)]
pub(in crate::amd64) enum MmxOp {
    Emms,
    Move {
        width: usize,
    },
    Unpack {
        high: bool,
        width: usize,
    },
    ShuffleWords,
    Align,
    InsertWord,
    ExtractWord,
    MoveMask,
    /// MASKMOVQ writes selected bytes at the implicit address in RDI.
    MaskMove,
    /// Two lanes between i32 and a float format, as `convert_lanes` has them.
    Convert {
        from: u8,
        to: u8,
        trunc: bool,
    },
    Lanes(Kernel),
}

impl MmxOp {
    pub(super) fn decode(code: Code) -> Option<Self> {
        use Code::*;
        let unpack = |high, width| Self::Unpack { high, width };
        let convert = |from, to, trunc| Self::Convert { from, to, trunc };
        Some(match code {
            Emms => Self::Emms,
            Movd_mm_rm32 | Movd_rm32_mm => Self::Move { width: 4 },
            Movq_mm_rm64 | Movq_rm64_mm | Movq_mm_mmm64 | Movq_mmm64_mm | Movdq2q_mm_xmm
            | Movq2dq_xmm_mm | Movntq_m64_mm => Self::Move { width: 8 },
            Punpcklbw_mm_mmm32 => unpack(false, 1),
            Punpcklwd_mm_mmm32 => unpack(false, 2),
            Punpckldq_mm_mmm32 => unpack(false, 4),
            Punpckhbw_mm_mmm64 => unpack(true, 1),
            Punpckhwd_mm_mmm64 => unpack(true, 2),
            Punpckhdq_mm_mmm64 => unpack(true, 4),
            Pshufw_mm_mmm64_imm8 => Self::ShuffleWords,
            Palignr_mm_mmm64_imm8 => Self::Align,
            Pinsrw_mm_r32m16_imm8 | Pinsrw_mm_r64m16_imm8 => Self::InsertWord,
            Pextrw_r32_mm_imm8 | Pextrw_r64_mm_imm8 => Self::ExtractWord,
            Pmovmskb_r32_mm | Pmovmskb_r64_mm => Self::MoveMask,
            Maskmovq_rDI_mm_mm => Self::MaskMove,
            Cvtpi2ps_xmm_mmm64 => convert(2, 0, false),
            Cvtpi2pd_xmm_mmm64 => convert(2, 1, false),
            Cvtps2pi_mm_xmmm64 => convert(0, 2, false),
            Cvttps2pi_mm_xmmm64 => convert(0, 2, true),
            Cvtpd2pi_mm_xmmm128 => convert(1, 2, false),
            Cvttpd2pi_mm_xmmm128 => convert(1, 2, true),
            Packsswb_mm_mmm64 => Self::Lanes(|a, b| pack(a, b, 2, -128, 127)),
            Packssdw_mm_mmm64 => Self::Lanes(|a, b| pack(a, b, 4, -32768, 32767)),
            Packuswb_mm_mmm64 => Self::Lanes(|a, b| pack(a, b, 2, 0, 255)),
            Pmaddwd_mm_mmm64 => Self::Lanes(madd_words),
            Pmaddubsw_mm_mmm64 => Self::Lanes(madd_bytes),
            Pmulhrsw_mm_mmm64 => Self::Lanes(mul_round_words),
            Pmuludq_mm_mmm64 => {
                Self::Lanes(|a, b| u128::from(low_lane(&a, 4) * low_lane(&b, 4)).to_le_bytes())
            }
            Psadbw_mm_mmm64 => Self::Lanes(sum_abs_diff),
            Pshufb_mm_mmm64 => Self::Lanes(shuffle_bytes),
            Pabsb_mm_mmm64 => Self::Lanes(|a, b| apply_packed_int(a, b, PackedIntOp::AbsSigned, 1)),
            Pabsw_mm_mmm64 => Self::Lanes(|a, b| apply_packed_int(a, b, PackedIntOp::AbsSigned, 2)),
            Pabsd_mm_mmm64 => Self::Lanes(|a, b| apply_packed_int(a, b, PackedIntOp::AbsSigned, 4)),
            Psignb_mm_mmm64 => Self::Lanes(|a, b| sign_lanes(a, b, 1)),
            Psignw_mm_mmm64 => Self::Lanes(|a, b| sign_lanes(a, b, 2)),
            Psignd_mm_mmm64 => Self::Lanes(|a, b| sign_lanes(a, b, 4)),
            Phaddw_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 2, false, false)),
            Phaddd_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 4, false, false)),
            Phaddsw_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 2, false, true)),
            Phsubw_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 2, true, false)),
            Phsubd_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 4, true, false)),
            Phsubsw_mm_mmm64 => Self::Lanes(|a, b| horizontal(a, b, 4, 2, true, true)),
            Paddb_mm_mmm64 | Paddw_mm_mmm64 | Paddd_mm_mmm64 | Paddq_mm_mmm64 | Paddsb_mm_mmm64
            | Paddsw_mm_mmm64 | Paddusb_mm_mmm64 | Paddusw_mm_mmm64 | Psubb_mm_mmm64
            | Psubw_mm_mmm64 | Psubd_mm_mmm64 | Psubq_mm_mmm64 | Psubsb_mm_mmm64
            | Psubsw_mm_mmm64 | Psubusb_mm_mmm64 | Psubusw_mm_mmm64 | Pavgb_mm_mmm64
            | Pavgw_mm_mmm64 | Pcmpeqb_mm_mmm64 | Pcmpeqw_mm_mmm64 | Pcmpeqd_mm_mmm64
            | Pcmpgtb_mm_mmm64 | Pcmpgtw_mm_mmm64 | Pcmpgtd_mm_mmm64 | Pmullw_mm_mmm64
            | Pmulhw_mm_mmm64 | Pmulhuw_mm_mmm64 | Pminub_mm_mmm64 | Pmaxub_mm_mmm64
            | Pminsw_mm_mmm64 | Pmaxsw_mm_mmm64 | Pand_mm_mmm64 | Pandn_mm_mmm64 | Por_mm_mmm64
            | Pxor_mm_mmm64 | Psllw_mm_mmm64 | Psllw_mm_imm8 | Pslld_mm_mmm64 | Pslld_mm_imm8
            | Psllq_mm_mmm64 | Psllq_mm_imm8 | Psrlw_mm_mmm64 | Psrlw_mm_imm8 | Psrld_mm_mmm64
            | Psrld_mm_imm8 | Psrlq_mm_mmm64 | Psrlq_mm_imm8 | Psraw_mm_mmm64 | Psraw_mm_imm8
            | Psrad_mm_mmm64 | Psrad_mm_imm8 => Self::Lanes(kernel(code.mnemonic())?),
            _ => return None,
        })
    }

    /// A pending x87 exception precedes the operand access. Registers, TOP
    /// and tags change only after a possibly faulting load or store.
    pub(super) fn execute(
        self,
        state: &mut ScalarState,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<(), ScalarStepError> {
        // CVTPI2PS and CVTPI2PD from memory name no MMX register, so they
        // leave the x87 state alone.
        if matches!(self, Self::Convert { from: 2, .. }) && insn.op1_kind() == OpKind::Memory {
            return self.transfer(state, insn, space);
        }
        if state.x87_status & 0x80 != 0 {
            return Err(ScalarStepError::X87Exception);
        }
        if matches!(self, Self::Emms) {
            state.x87_tag = 0xffff;
            return Ok(());
        }
        match self {
            Self::MaskMove => mask_move(state, insn, space)?,
            Self::ExtractWord | Self::MoveMask => {
                let unsupported = ScalarStepError::Unsupported(insn.code());
                let dest = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                let value = state.x87_regs[insn.op1_register().number()].significand();
                let bits = if matches!(self, Self::ExtractWord) {
                    value >> (u32::from(insn.immediate8() & 3) * 16) & 0xffff
                } else {
                    (0..8).map(|n| (value >> (n * 8 + 7) & 1) << n).sum()
                };
                dest.write(&mut state.regs, bits);
            }
            _ => self.transfer(state, insn, space)?,
        }
        state.x87_status &= !(7 << 11);
        state.x87_tag = 0;
        Ok(())
    }

    /// Forms with one operand to read and one destination to write.
    fn transfer(
        self,
        state: &mut ScalarState,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<(), ScalarStepError> {
        let width = match self {
            Self::Move { width } => width,
            Self::Unpack { high: false, .. } => 4,
            Self::Convert { from: 1, .. } => 16,
            _ => 8,
        };
        let (dest, source) = (insn.op0_register(), insn.op1_register());
        let mut rhs = if source.is_mm() {
            significand(state, source.number())
        } else if insn.op1_kind() == OpKind::Immediate8 {
            u128::from(insn.immediate8()).to_le_bytes()
        } else if matches!(self, Self::InsertWord) {
            u128::from(read_insert_word(state, insn, space.as_deref())?).to_le_bytes()
        } else {
            read(state, insn, width, width == 16, space.as_deref())?
        };
        if let Self::Convert { from, to, trunc } = self {
            rhs = convert_lanes(state, &rhs, from, to, 2, trunc)?;
            // CVTPI2PS keeps the high half of its destination.
            if to != 2 {
                return write(state, insn, 8 << to, false, to == 1, &rhs, space);
            }
        }
        if !dest.is_mm() {
            return write(state, insn, width, false, true, &rhs, space);
        }
        let lhs = significand(state, dest.number());
        let out = match self {
            Self::Unpack { high, width } => unpack(lhs, rhs, high, width),
            Self::ShuffleWords => {
                let lane = |n: usize| usize::from(insn.immediate8() >> (2 * n) & 3) * 2;
                std::array::from_fn(|at| {
                    if at < 8 {
                        rhs[lane(at / 2) + at % 2]
                    } else {
                        0
                    }
                })
            }
            Self::Align => {
                let joined = u128::from_le_bytes(lhs) << 64 | u128::from_le_bytes(rhs);
                let shifted = joined.checked_shr(u32::from(insn.immediate8()) * 8);
                shifted.unwrap_or(0).to_le_bytes()
            }
            Self::InsertWord => {
                let at = usize::from(insn.immediate8() & 3) * 2;
                let mut out = lhs;
                out[at..at + 2].copy_from_slice(&rhs[..2]);
                out
            }
            Self::Lanes(kernel) => kernel(lhs, rhs),
            _ => rhs,
        };
        state.x87_regs[dest.number()] = X87Register::from_parts(low_lane(&out, 8), 0xffff);
        Ok(())
    }
}

/// Only selected bytes are accessed. All are checked before any is written.
fn mask_move(
    state: &ScalarState,
    insn: &Instruction,
    space: Option<&mut GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let space = space.ok_or(ScalarStepError::Unsupported(insn.code()))?;
    let data = significand(state, insn.op1_register().number());
    let mask = significand(state, insn.op2_register().number());
    let base = state.address(insn, 0, true)?;
    let selected = (0..8).filter(|&n| mask[n] & 0x80 != 0);
    for n in selected.clone() {
        space
            .check(base.wrapping_add(n as u64), 1, Access::Write)
            .map_err(ScalarStepError::Write)?;
    }
    for n in selected {
        space
            .write(base.wrapping_add(n as u64), &data[n..=n])
            .map_err(ScalarStepError::Write)?;
    }
    Ok(())
}

/// Zero-extended, so lane kernels can run at their XMM width.
fn significand(state: &ScalarState, slot: usize) -> [u8; 16] {
    u128::from(state.x87_regs[slot].significand()).to_le_bytes()
}

fn unpack(lhs: [u8; 16], rhs: [u8; 16], high: bool, width: usize) -> [u8; 16] {
    let start = if high { 4 } else { 0 };
    let mut out = [0; 16];
    for n in 0..4 {
        let at = n + n / width * width;
        out[at] = lhs[start + n];
        out[at + width] = rhs[start + n];
    }
    out
}

/// Narrow signed `width`-byte lanes, the destination's first.
fn pack(lhs: [u8; 16], rhs: [u8; 16], width: usize, min: i64, max: i64) -> [u8; 16] {
    let mut out = [0; 16];
    let sources = lhs[..8].chunks(width).chain(rhs[..8].chunks(width));
    for (to, from) in out.chunks_mut(width / 2).zip(sources) {
        let mut lane = [0; 8];
        lane[..width].copy_from_slice(from);
        let value = sign_extend_bits(u64::from_le_bytes(lane), width) as i64;
        to.copy_from_slice(&value.clamp(min, max).to_le_bytes()[..width / 2]);
    }
    out
}

fn shuffle_bytes(lhs: [u8; 16], control: [u8; 16]) -> [u8; 16] {
    control.map(|byte| {
        if byte & 0x80 != 0 {
            0
        } else {
            lhs[usize::from(byte & 7)]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::{PAGE_SIZE, Permissions};

    fn step(state: &mut ScalarState, code: &[u8]) {
        state.step_scalar(code).unwrap();
    }

    fn data_page() -> (GuestAddressSpace, u64) {
        let page = PAGE_SIZE as u64;
        let mut space = GuestAddressSpace::new(1);
        let permissions = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        space.map_zeroed(page, page, permissions).unwrap();
        (space, page * 2)
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_uses_physical_x87_slots_and_preserves_other_state() {
        let mut s = ScalarState::new(0x1000);
        s.x87_status = 0x2820;
        s.regs[0] = u64::MAX;
        s.xmm[1] = [0x7f; 16];
        let before = s.clone();
        step(&mut s, &[0x0f, 0x6e, 0xc0]); // movd mm0,eax
        assert_eq!(s.x87_regs[0], X87Register::from_parts(0xffff_ffff, 0xffff));
        assert_eq!(s.x87_regs[1..], before.x87_regs[1..]);
        assert_eq!((s.x87_tag, s.x87_status), (0, 0x20));
        step(&mut s, &[0xf2, 0x0f, 0xd6, 0xd1]); // movdq2q mm2,xmm1
        step(&mut s, &[0x0f, 0x38, 0x04, 0xc2]); // pmaddubsw mm0,mm2
        assert_eq!(s.x87_regs[0].significand(), 0x7fff_7fff);
        step(&mut s, &[0x0f, 0xed, 0xc0]); // paddsw mm0,mm0
        step(&mut s, &[0x0f, 0x67, 0xc0]); // packuswb mm0,mm0
        assert_eq!(s.x87_regs[0].significand(), 0x0000_ffff_0000_ffff);
        step(&mut s, &[0x0f, 0x77]); // emms
        assert_eq!(s.x87_tag, 0xffff);
        assert_eq!(s.x87_regs[0].significand(), 0x0000_ffff_0000_ffff);
        assert_eq!(s.xmm, before.xmm);
        assert_eq!(s.regs, before.regs);
        assert_eq!(s.rflags, before.rflags);
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_register_exports_enter_mmx_state_and_zero_upper_bits() {
        for (code, gpr) in [
            (&[0x0f, 0xc5, 0xc3, 0x06][..], 0x4567),   // pextrw eax,mm3,6
            (&[0x48, 0x0f, 0xc5, 0xc3, 0x03], 0x0123), // pextrw rax,mm3,3
            (&[0x0f, 0xd7, 0xc3], 0x0f),               // pmovmskb eax,mm3
            (&[0x0f, 0x7e, 0xd8], 0x89ab_cdef),        // movd eax,mm3
            (&[0x48, 0x0f, 0x7e, 0xd8], 0x0123_4567_89ab_cdef), // movq rax,mm3
            (&[0xf3, 0x0f, 0xd6, 0xc3], u64::MAX),     // movq2dq xmm0,mm3
        ] {
            let mut s = ScalarState::new(0x1000);
            s.regs[0] = u64::MAX;
            s.xmm[0] = [0xff; 16];
            s.x87_status = 0x3800;
            s.x87_regs[3] = X87Register::from_parts(0x0123_4567_89ab_cdef, 0x3fff);
            let registers = s.x87_regs;
            step(&mut s, code);
            assert_eq!(s.regs[0], gpr);
            if gpr == u64::MAX {
                assert_eq!(u128::from_le_bytes(s.xmm[0]), 0x0123_4567_89ab_cdef);
            }
            // Reading a register leaves its high 16 bits alone.
            assert_eq!(s.x87_regs, registers);
            assert_eq!((s.x87_tag, s.x87_status), (0, 0));
        }
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_transfers_check_the_exact_memory_width_before_committing() {
        let (mut mem, end) = data_page();
        let mut s = ScalarState::new(0x1000);
        s.regs[0] = end - 4;
        s.x87_status = 0x3800;
        mem.write(s.regs[0], &[1, 2, 3, 4]).unwrap();
        // movq mm0,[rax]; movq [rax],mm0; paddb mm0,[rax]; punpckhbw mm0,[rax]
        for code in [0x6f, 0x7f, 0xfc, 0x68] {
            let before = s.clone();
            let i = crate::amd64::decode(s.rip, &[0x0f, code, 0x00]).unwrap();
            assert!(matches!(
                s.execute(&i, Some(&mut mem)),
                Err(ScalarStepError::Read(_) | ScalarStepError::Write(_))
            ));
            assert_eq!(s, before);
        }
        let i = crate::amd64::decode(s.rip, &[0x0f, 0x60, 0x00]).unwrap(); // punpcklbw mm0,[rax]
        s.execute(&i, Some(&mut mem)).unwrap();
        assert_eq!(s.x87_regs[0].significand(), 0x0400_0300_0200_0100);
        step(&mut s, &[0x0f, 0x69, 0xc0]); // punpckhwd mm0,mm0
        assert_eq!(s.x87_regs[0].significand(), 0x0400_0400_0300_0300);
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn pending_x87_exception_precedes_mmx_operand_access() {
        let (mut mem, end) = data_page();
        let mut s = ScalarState::new(0x1000);
        s.regs[0] = end;
        s.x87_status = 0x3881;
        // movq mm0,[rax]; movq [rax],mm0; paddb mm0,mm0; emms
        for code in [
            &[0x0f, 0x6f, 0][..],
            &[0x0f, 0x7f, 0],
            &[0x0f, 0xfc, 0xc0],
            &[0x0f, 0x77],
        ] {
            let before = s.clone();
            let i = crate::amd64::decode(s.rip, code).unwrap();
            assert_eq!(
                s.execute(&i, Some(&mut mem)),
                Err(ScalarStepError::X87Exception)
            );
            assert_eq!(s, before);
        }
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_extension_lanes_follow_the_64_bit_forms() {
        const WORDS: u64 = 0x4444_3333_2222_1111;
        const BYTES: u64 = 0x0706_0504_0302_0100;
        const NEXT: u64 = 0x0f0e_0d0c_0b0a_0908;
        const PAIRS: u64 = 0x0004_0003_0002_0001;
        const CARRY: u64 = 0x7fff_0001_ffff_0001;
        // OP mm0,mm1 (or mm0,ecx for PINSRW), mm0, mm1, result
        for (code, left, right, expected) in [
            (
                &[0x0f, 0x63, 0xc1][..],
                0x7fff_8000_007f_ff80,
                0x0080_ff7f_0001_ffff,
                0x7f80_01ff_7f80_7f80,
            ), // packsswb
            (
                &[0x0f, 0x6b, 0xc1],
                0x0000_8000_ffff_7fff,
                0x7fff_ffff_8000_0000,
                0x7fff_8000_7fff_8000,
            ), // packssdw
            (
                &[0x0f, 0xf5, 0xc1],
                0x8000_8000_8000_8000,
                0x8000_8000_8000_8000,
                0x8000_0000_8000_0000,
            ), // pmaddwd
            (
                &[0x0f, 0xf4, 0xc1],
                0x1234_5678_ffff_ffff,
                0x9abc_def0_ffff_ffff,
                0xffff_fffe_0000_0001,
            ), // pmuludq
            (
                &[0x0f, 0xf6, 0xc1],
                0xff00_ff00_ff00_ff00,
                0x00ff_00ff_00ff_00ff,
                0x7f8,
            ), // psadbw
            (&[0x0f, 0x70, 0xc1, 0x1b], 0, WORDS, 0x1111_2222_3333_4444), // pshufw
            (
                &[0x0f, 0xc4, 0xc1, 0x06],
                WORDS,
                0xffff_abcd,
                0x4444_abcd_2222_1111,
            ), // pinsrw
            (
                &[0x0f, 0x38, 0x00, 0xc1],
                BYTES,
                0x800f_0807_0001_ff03,
                0x0007_0007_0001_0003,
            ), // pshufb
            (&[0x0f, 0x3a, 0x0f, 0xc1, 0], NEXT, BYTES, BYTES),           // palignr
            (
                &[0x0f, 0x3a, 0x0f, 0xc1, 3],
                NEXT,
                BYTES,
                0x0a09_0807_0605_0403,
            ),
            (
                &[0x0f, 0x3a, 0x0f, 0xc1, 9],
                NEXT,
                BYTES,
                0x000f_0e0d_0c0b_0a09,
            ),
            (&[0x0f, 0x3a, 0x0f, 0xc1, 16], NEXT, BYTES, 0),
            (
                &[0x0f, 0x38, 0x1c, 0xc1],
                0,
                0x80ff_7f01_0081_8283,
                0x8001_7f01_007f_7e7d,
            ), // pabsb
            (
                &[0x0f, 0x38, 0x1d, 0xc1],
                0,
                0x8000_ffff_7fff_8001,
                0x8000_0001_7fff_7fff,
            ), // pabsw
            (
                &[0x0f, 0x38, 0x1e, 0xc1],
                0,
                0x8000_0000_ffff_fffe,
                0x8000_0000_0000_0002,
            ), // pabsd
            (
                &[0x0f, 0x38, 0x08, 0xc1],
                0x8001_0203_0405_0607,
                0xff00_01ff_0100_80ff,
                0x8000_02fd_0400_faf9,
            ), // psignb
            (
                &[0x0f, 0x38, 0x09, 0xc1],
                0x8000_0001_7fff_0005,
                0xffff_0000_0001_8000,
                0x8000_0000_7fff_fffb,
            ), // psignw
            (
                &[0x0f, 0x38, 0x0a, 0xc1],
                0x8000_0000_0000_0001,
                0x8000_0000_ffff_ffff,
                0x8000_0000_ffff_ffff,
            ), // psignd
            (
                &[0x0f, 0x38, 0x01, 0xc1],
                PAIRS,
                CARRY,
                0x8000_0000_0007_0003,
            ), // phaddw
            (
                &[0x0f, 0x38, 0x03, 0xc1],
                PAIRS,
                CARRY,
                0x7fff_0000_0007_0003,
            ), // phaddsw
            (
                &[0x0f, 0x38, 0x05, 0xc1],
                PAIRS,
                CARRY,
                0x8002_0002_ffff_ffff,
            ), // phsubw
            (
                &[0x0f, 0x38, 0x07, 0xc1],
                0x0001_8000_ffff_7fff,
                0,
                0x8000_7fff,
            ), // phsubsw
            (
                &[0x0f, 0x38, 0x02, 0xc1],
                0x0000_0002_0000_0001,
                0x0000_0001_7fff_ffff,
                0x8000_0000_0000_0003,
            ), // phaddd
            (
                &[0x0f, 0x38, 0x06, 0xc1],
                0x0000_0002_0000_0001,
                0x0000_0001_7fff_ffff,
                0x7fff_fffe_ffff_ffff,
            ), // phsubd
            (
                &[0x0f, 0x38, 0x0b, 0xc1],
                0x8000_4000_0001_ffff,
                0x8000_4000_4000_4000,
                0x8000_2000_0001_0000,
            ), // pmulhrsw
        ] {
            let mut s = ScalarState::new(0x1000);
            s.regs[1] = right;
            s.x87_status = 0x3800;
            s.x87_regs[0] = X87Register::from_parts(left, 0x3fff);
            s.x87_regs[1] = X87Register::from_parts(right, 0x3fff);
            step(&mut s, code);
            assert_eq!(
                s.x87_regs[0],
                X87Register::from_parts(expected, 0xffff),
                "{code:x?}"
            );
            assert_eq!(
                s.x87_regs[1],
                X87Register::from_parts(right, 0x3fff),
                "{code:x?}"
            );
            assert_eq!((s.x87_status, s.x87_tag), (0, 0), "{code:x?}");
        }
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn maskmovq_checks_only_selected_bytes_before_writing() {
        let (mut mem, end) = data_page();
        let mut s = ScalarState::new(0x1000);
        s.regs[7] = end - 4;
        s.x87_status = 0x3800;
        s.x87_regs[1] = X87Register::from_parts(0x8877_6655_4433_2211, 0x3fff);
        let i = crate::amd64::decode(s.rip, &[0x0f, 0xf7, 0xca]).unwrap(); // maskmovq mm1,mm2
        s.x87_regs[2] = X87Register::from_parts(0x0000_0080_8000_ff7f, 0x3fff);
        let before = s.clone();
        assert!(matches!(
            s.execute(&i, Some(&mut mem)),
            Err(ScalarStepError::Write(_))
        ));
        assert_eq!(s, before);
        let mut bytes = [0; 4];
        mem.read(end - 4, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 4]);
        s.x87_regs[2] = X87Register::from_parts(0x7f00_7f00_8000_ff7f, 0x3fff);
        let registers = s.x87_regs;
        s.execute(&i, Some(&mut mem)).unwrap();
        mem.read(end - 4, &mut bytes).unwrap();
        assert_eq!(bytes, [0, 0x22, 0, 0x44]);
        assert_eq!(s.x87_regs, registers);
        assert_eq!((s.x87_status, s.x87_tag), (0, 0));
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_float_conversions_round_and_report_through_mxcsr() {
        let singles = |a: f32, b: f32| u64::from(b.to_bits()) << 32 | u64::from(a.to_bits());
        let lanes = |a: i32, b: i32| u64::from(b as u32) << 32 | u64::from(a as u32);
        let indefinite = i32::MIN;
        // cvtps2pi mm1,xmm0 or cvttps2pi mm1,xmm0; RC, source, lanes, flags
        for (opcode, rc, source, expected, flags) in [
            (0x2d, 0, singles(2.5, -2.5), lanes(2, -2), 0x20),
            (0x2d, 1, singles(2.5, -2.5), lanes(2, -3), 0x20),
            (0x2d, 2, singles(2.5, -2.5), lanes(3, -2), 0x20),
            (0x2d, 3, singles(2.5, -2.5), lanes(2, -2), 0x20),
            (0x2c, 2, singles(2.5, -2.5), lanes(2, -2), 0x20),
            (
                0x2d,
                0,
                singles(7.0, i32::MIN as f32),
                lanes(7, i32::MIN),
                0,
            ),
            (
                0x2d,
                0,
                singles(f32::NAN, 2147483648.0),
                lanes(indefinite, indefinite),
                1,
            ),
            (
                0x2c,
                0,
                singles(f32::NEG_INFINITY, 1.5),
                lanes(indefinite, 1),
                0x21,
            ),
        ] {
            let mut s = ScalarState::new(0x1000);
            s.mxcsr = 0x1f80 | rc << 13;
            s.x87_status = 0x3800;
            // The high half is no operand, so its signaling NaNs stay silent.
            s.xmm[0] = [0xa5; 16];
            s.xmm[0][8..].copy_from_slice(&0x7f80_0001_7f80_0001u64.to_le_bytes());
            s.xmm[0][..8].copy_from_slice(&source.to_le_bytes());
            let xmm = s.xmm;
            step(&mut s, &[0x0f, opcode, 0xc8]);
            assert_eq!(s.x87_regs[1], X87Register::from_parts(expected, 0xffff));
            assert_eq!((s.x87_status, s.x87_tag), (0, 0));
            assert_eq!(s.mxcsr & 0x3f, flags);
            assert_eq!(s.xmm, xmm);
        }
        // cvtpd2pi mm1,xmm0 and cvttpd2pi mm1,xmm0
        for (opcode, expected) in [(0x2d, lanes(i32::MAX, -2)), (0x2c, lanes(i32::MAX, -1))] {
            let mut s = ScalarState::new(0x1000);
            s.xmm[0][..8].copy_from_slice(&2147483647.0f64.to_le_bytes());
            s.xmm[0][8..].copy_from_slice(&(-1.75f64).to_le_bytes());
            step(&mut s, &[0x66, 0x0f, opcode, 0xc8]);
            assert_eq!(s.x87_regs[1], X87Register::from_parts(expected, 0xffff));
            assert_eq!(s.mxcsr & 0x3f, 0x20);
        }
        let mut s = ScalarState::new(0x1000);
        s.x87_status = 0x3800;
        s.x87_regs[1] = X87Register::from_parts(lanes(-3, 16_777_217), 0x3fff);
        s.xmm[0] = [0xa5; 16];
        step(&mut s, &[0x0f, 0x2a, 0xc1]); // cvtpi2ps xmm0,mm1
        assert_eq!(s.xmm[0][..8], singles(-3.0, 16_777_216.0).to_le_bytes());
        assert_eq!(s.xmm[0][8..], [0xa5; 8]);
        assert_eq!((s.x87_status, s.x87_tag, s.mxcsr & 0x3f), (0, 0, 0x20));
        s.mxcsr = 0x1f80;
        step(&mut s, &[0x66, 0x0f, 0x2a, 0xc1]); // cvtpi2pd xmm0,mm1
        assert_eq!(s.xmm[0][..8], (-3.0f64).to_le_bytes());
        assert_eq!(s.xmm[0][8..], 16_777_217.0f64.to_le_bytes());
        assert_eq!(s.mxcsr & 0x3f, 0);
        assert_eq!(s.x87_regs[1].sign_exponent(), 0x3fff);
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_float_conversions_commit_nothing_on_an_unmasked_exception() {
        let mut s = ScalarState::new(0x1000);
        s.x87_status = 0x3800;
        s.mxcsr = 0x1f00; // invalid operation unmasked
        s.xmm[0][..4].copy_from_slice(&f32::NAN.to_le_bytes());
        let mut expected = s.clone();
        expected.mxcsr |= 1;
        let i = crate::amd64::decode(s.rip, &[0x0f, 0x2d, 0xc8]).unwrap(); // cvtps2pi mm1,xmm0
        assert_eq!(s.execute(&i, None), Err(ScalarStepError::SimdException));
        assert_eq!(s, expected);
        // A memory source names no MMX register: no x87 check and no entry.
        let (mut mem, end) = data_page();
        mem.write(end - 8, &[1, 0, 0, 0, 2, 0, 0, 0]).unwrap();
        s.regs[0] = end - 8;
        s.x87_status = 0x3881;
        let before = s.clone();
        for code in [&[0x0f, 0x2a, 0x00][..], &[0x66, 0x0f, 0x2a, 0x00]] {
            let i = crate::amd64::decode(s.rip, code).unwrap();
            s.execute(&i, Some(&mut mem)).unwrap();
            assert_eq!(s.x87_regs, before.x87_regs);
            assert_eq!((s.x87_status, s.x87_tag), (0x3881, before.x87_tag));
        }
        assert_eq!(s.xmm[0][8..], 2.0f64.to_le_bytes());
    }
}
