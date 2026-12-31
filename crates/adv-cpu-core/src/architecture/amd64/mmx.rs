//! MMX forms of the AMD64 execution slice. The registers are the
//! significands of the physical x87 slots, independent of TOP.
use super::{low_lane, read, simd_isa::madd_bytes, write};
use crate::{
    X87Register,
    amd64::{GuestAddressSpace, ScalarState, ScalarStepError},
    floating::packed::{Kernel, kernel},
};
use iced_x86::{Code, Instruction, OpKind};

#[derive(Clone, Copy)]
pub(in crate::amd64) enum MmxOp {
    Emms,
    Move { width: usize },
    Unpack { high: bool, width: usize },
    PackUnsignedWords,
    MulAddBytes,
    Lanes(Kernel),
}

impl MmxOp {
    pub(super) fn decode(code: Code) -> Option<Self> {
        use Code::*;
        let unpack = |high, width| Self::Unpack { high, width };
        Some(match code {
            Emms => Self::Emms,
            Movd_mm_rm32 | Movd_rm32_mm => Self::Move { width: 4 },
            Movq_mm_rm64 | Movq_rm64_mm | Movq_mm_mmm64 | Movq_mmm64_mm | Movdq2q_mm_xmm
            | Movq2dq_xmm_mm => Self::Move { width: 8 },
            Punpcklbw_mm_mmm32 => unpack(false, 1),
            Punpcklwd_mm_mmm32 => unpack(false, 2),
            Punpckldq_mm_mmm32 => unpack(false, 4),
            Punpckhbw_mm_mmm64 => unpack(true, 1),
            Punpckhwd_mm_mmm64 => unpack(true, 2),
            Punpckhdq_mm_mmm64 => unpack(true, 4),
            Packuswb_mm_mmm64 => Self::PackUnsignedWords,
            Pmaddubsw_mm_mmm64 => Self::MulAddBytes,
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
        if state.x87_status & 0x80 != 0 {
            return Err(ScalarStepError::X87Exception);
        }
        if matches!(self, Self::Emms) {
            state.x87_tag = 0xffff;
            return Ok(());
        }
        let width = match self {
            Self::Move { width } => width,
            Self::Unpack { high: false, .. } => 4,
            _ => 8,
        };
        let (dest, source) = (insn.op0_register(), insn.op1_register());
        let rhs = if source.is_mm() {
            significand(state, source.number())
        } else if insn.op1_kind() == OpKind::Immediate8 {
            u128::from(insn.immediate8()).to_le_bytes()
        } else {
            read(state, insn, width, false, space.as_deref())?
        };
        if dest.is_mm() {
            let lhs = significand(state, dest.number());
            let out = match self {
                Self::Unpack { high, width } => unpack(lhs, rhs, high, width),
                Self::PackUnsignedWords => pack_unsigned_words(lhs, rhs),
                Self::MulAddBytes => madd_bytes(lhs, rhs),
                Self::Lanes(kernel) => kernel(lhs, rhs),
                Self::Move { .. } | Self::Emms => rhs,
            };
            state.x87_regs[dest.number()] = X87Register::from_parts(low_lane(&out, 8), 0xffff);
        } else {
            write(state, insn, width, false, true, &rhs, space)?;
        }
        state.x87_status &= !(7 << 11);
        state.x87_tag = 0;
        Ok(())
    }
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

fn pack_unsigned_words(lhs: [u8; 16], rhs: [u8; 16]) -> [u8; 16] {
    let words = |bytes: [u8; 16]| {
        bytes
            .into_iter()
            .step_by(2)
            .zip(bytes.into_iter().skip(1).step_by(2))
            .take(4)
    };
    let mut out = [0; 16];
    for (byte, (low, high)) in out.iter_mut().zip(words(lhs).chain(words(rhs))) {
        *byte = i16::from_le_bytes([low, high]).clamp(0, 255) as u8;
    }
    out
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
            (&[0x0f, 0x7e, 0xd8][..], 0x89ab_cdef), // movd eax,mm3
            (&[0x48, 0x0f, 0x7e, 0xd8], 0x0123_4567_89ab_cdef), // movq rax,mm3
            (&[0xf3, 0x0f, 0xd6, 0xc3], u64::MAX),  // movq2dq xmm0,mm3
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
}
