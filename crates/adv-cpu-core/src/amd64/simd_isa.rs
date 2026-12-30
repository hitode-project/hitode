//! SSSE3 / SSE4.1 / SSE4.2 packed helpers for the AMD64 scalar SSE slice.
use super::super::{Gpr, GuestAddressSpace, ScalarState, ScalarStepError, sign_extend_bits};
use super::{commit_mxcsr, lane_at, read, xmm};
use crate::floating::{SseArithmetic, arithmetic_lane, softfloat as sf};
use iced_x86::{Code, Instruction, OpKind, Register};

const CF: u64 = 1;
const PF: u64 = 1 << 2;
const AF: u64 = 1 << 4;
const ZF: u64 = 1 << 6;
const SF: u64 = 1 << 7;
const OF: u64 = 1 << 11;

#[derive(Clone, Copy)]
pub(in crate::amd64) enum ExtOp {
    Pshufb,
    Palignr,
    Phadd {
        width: usize,
        saturate: bool,
    },
    Phsub {
        width: usize,
        saturate: bool,
    },
    Pmaddubsw,
    Pmulhrsw,
    Psign {
        width: usize,
    },
    Pblendvb,
    Pblendw,
    Blendps,
    Blendpd,
    Blendvps,
    Blendvpd,
    Round {
        width: usize,
        packed: bool,
    },
    Ptest,
    Extract {
        width: usize,
    },
    Insert {
        width: usize,
    },
    Insertps,
    Dpps,
    Dppd,
    Movntdqa,
    Mpsadbw,
    Phminposuw,
    StringCmp {
        explicit: bool,
        index: bool,
        /// `REX.W=1` forms take signed 64-bit lengths in RAX/RDX.
        wide_len: bool,
    },
}

impl ExtOp {
    pub(super) fn decode(code: Code) -> Option<Self> {
        Some(match code {
            Code::Pshufb_xmm_xmmm128 => Self::Pshufb,
            Code::Palignr_xmm_xmmm128_imm8 => Self::Palignr,
            Code::Phaddw_xmm_xmmm128 => Self::Phadd {
                width: 2,
                saturate: false,
            },
            Code::Phaddd_xmm_xmmm128 => Self::Phadd {
                width: 4,
                saturate: false,
            },
            Code::Phaddsw_xmm_xmmm128 => Self::Phadd {
                width: 2,
                saturate: true,
            },
            Code::Phsubw_xmm_xmmm128 => Self::Phsub {
                width: 2,
                saturate: false,
            },
            Code::Phsubd_xmm_xmmm128 => Self::Phsub {
                width: 4,
                saturate: false,
            },
            Code::Phsubsw_xmm_xmmm128 => Self::Phsub {
                width: 2,
                saturate: true,
            },
            Code::Pmaddubsw_xmm_xmmm128 => Self::Pmaddubsw,
            Code::Pmulhrsw_xmm_xmmm128 => Self::Pmulhrsw,
            Code::Psignb_xmm_xmmm128 => Self::Psign { width: 1 },
            Code::Psignw_xmm_xmmm128 => Self::Psign { width: 2 },
            Code::Psignd_xmm_xmmm128 => Self::Psign { width: 4 },
            Code::Pblendvb_xmm_xmmm128 => Self::Pblendvb,
            Code::Pblendw_xmm_xmmm128_imm8 => Self::Pblendw,
            Code::Blendps_xmm_xmmm128_imm8 => Self::Blendps,
            Code::Blendpd_xmm_xmmm128_imm8 => Self::Blendpd,
            Code::Blendvps_xmm_xmmm128 => Self::Blendvps,
            Code::Blendvpd_xmm_xmmm128 => Self::Blendvpd,
            Code::Roundps_xmm_xmmm128_imm8 => Self::Round {
                width: 4,
                packed: true,
            },
            Code::Roundpd_xmm_xmmm128_imm8 => Self::Round {
                width: 8,
                packed: true,
            },
            Code::Roundss_xmm_xmmm32_imm8 => Self::Round {
                width: 4,
                packed: false,
            },
            Code::Roundsd_xmm_xmmm64_imm8 => Self::Round {
                width: 8,
                packed: false,
            },
            Code::Ptest_xmm_xmmm128 => Self::Ptest,
            Code::Pextrb_r32m8_xmm_imm8 | Code::Pextrb_r64m8_xmm_imm8 => Self::Extract { width: 1 },
            // SSE4.1 66 0F 3A 15: word extract to r/m16 (memory stores 2 bytes).
            Code::Pextrw_r32m16_xmm_imm8 | Code::Pextrw_r64m16_xmm_imm8 => {
                Self::Extract { width: 2 }
            }
            Code::Pextrd_rm32_xmm_imm8 => Self::Extract { width: 4 },
            Code::Pextrq_rm64_xmm_imm8 => Self::Extract { width: 8 },
            Code::Extractps_rm32_xmm_imm8 | Code::Extractps_r64m32_xmm_imm8 => {
                Self::Extract { width: 4 }
            }
            Code::Pinsrb_xmm_r32m8_imm8 | Code::Pinsrb_xmm_r64m8_imm8 => Self::Insert { width: 1 },
            Code::Pinsrd_xmm_rm32_imm8 => Self::Insert { width: 4 },
            Code::Pinsrq_xmm_rm64_imm8 => Self::Insert { width: 8 },
            Code::Insertps_xmm_xmmm32_imm8 => Self::Insertps,
            Code::Dpps_xmm_xmmm128_imm8 => Self::Dpps,
            Code::Dppd_xmm_xmmm128_imm8 => Self::Dppd,
            Code::Movntdqa_xmm_m128 => Self::Movntdqa,
            Code::Mpsadbw_xmm_xmmm128_imm8 => Self::Mpsadbw,
            Code::Phminposuw_xmm_xmmm128 => Self::Phminposuw,
            Code::Pcmpestrm_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: true,
                index: false,
                wide_len: false,
            },
            Code::Pcmpestrm64_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: true,
                index: false,
                wide_len: true,
            },
            Code::Pcmpestri_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: true,
                index: true,
                wide_len: false,
            },
            Code::Pcmpestri64_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: true,
                index: true,
                wide_len: true,
            },
            Code::Pcmpistrm_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: false,
                index: false,
                wide_len: false,
            },
            Code::Pcmpistri_xmm_xmmm128_imm8 => Self::StringCmp {
                explicit: false,
                index: true,
                wide_len: false,
            },
            _ => return None,
        })
    }

    pub(super) fn execute(
        self,
        state: &mut ScalarState,
        insn: &Instruction,
        space: Option<&mut GuestAddressSpace>,
    ) -> Result<(), ScalarStepError> {
        let unsupported = ScalarStepError::Unsupported(insn.code());
        match self {
            Self::Pshufb => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let control = read(state, insn, 16, true, space.as_deref())?;
                let src = state.xmm[index];
                let mut out = [0u8; 16];
                for i in 0..16 {
                    if control[i] & 0x80 != 0 {
                        out[i] = 0;
                    } else {
                        out[i] = src[usize::from(control[i] & 0x0f)];
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Palignr => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = usize::from(insn.immediate8());
                let mut concat = [0u8; 32];
                concat[..16].copy_from_slice(&rhs);
                concat[16..].copy_from_slice(&state.xmm[index]);
                let mut out = [0u8; 16];
                if imm < 32 {
                    let end = (imm + 16).min(32);
                    out[..end - imm].copy_from_slice(&concat[imm..end]);
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Phadd { width, saturate } | Self::Phsub { width, saturate } => {
                let sub = matches!(self, Self::Phsub { .. });
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let lhs = state.xmm[index];
                let mut out = [0u8; 16];
                for (half, src) in [(0, &lhs), (1, &rhs)] {
                    for i in 0..(8 / width) {
                        let a = lane_at(src, 2 * i * width, width);
                        let b = lane_at(src, 2 * i * width + width, width);
                        let res = horizontal_lane(a, b, width, sub, saturate);
                        let off = half * 8 + i * width;
                        out[off..off + width].copy_from_slice(&res.to_le_bytes()[..width]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Pmaddubsw => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..8 {
                    let off = i * 2;
                    let a0 = i32::from(lhs[off]);
                    let a1 = i32::from(lhs[off + 1]);
                    let b0 = i32::from(rhs[off] as i8);
                    let b1 = i32::from(rhs[off + 1] as i8);
                    let sum = a0 * b0 + a1 * b1;
                    let sat = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                    out[off..off + 2].copy_from_slice(&sat.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Pmulhrsw => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..8 {
                    let off = i * 2;
                    let a = i32::from(i16::from_le_bytes([lhs[off], lhs[off + 1]]));
                    let b = i32::from(i16::from_le_bytes([rhs[off], rhs[off + 1]]));
                    // SDM: TEMP = (a*b >> 14) + 1; DEST = TEMP[16:1] (truncate, no sat).
                    let temp = (a.wrapping_mul(b) >> 14).wrapping_add(1);
                    let word = (temp >> 1) as i16;
                    out[off..off + 2].copy_from_slice(&word.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Psign { width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..(16 / width) {
                    let off = i * width;
                    let a = sign_extend_bits(lane_at(&lhs, off, width), width) as i64;
                    let b = sign_extend_bits(lane_at(&rhs, off, width), width) as i64;
                    let res = if b < 0 {
                        a.wrapping_neg()
                    } else if b == 0 {
                        0
                    } else {
                        a
                    } as u64;
                    out[off..off + width].copy_from_slice(&res.to_le_bytes()[..width]);
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Pblendvb => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mask = state.xmm[0];
                let mut out = state.xmm[index];
                for i in 0..16 {
                    if mask[i] & 0x80 != 0 {
                        out[i] = rhs[i];
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Pblendw => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = insn.immediate8();
                let mut out = state.xmm[index];
                for i in 0..8 {
                    if imm & (1 << i) != 0 {
                        out[i * 2..i * 2 + 2].copy_from_slice(&rhs[i * 2..i * 2 + 2]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Blendps => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = insn.immediate8();
                let mut out = state.xmm[index];
                for i in 0..4 {
                    if imm & (1 << i) != 0 {
                        out[i * 4..i * 4 + 4].copy_from_slice(&rhs[i * 4..i * 4 + 4]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Blendpd => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = insn.immediate8();
                let mut out = state.xmm[index];
                for i in 0..2 {
                    if imm & (1 << i) != 0 {
                        out[i * 8..i * 8 + 8].copy_from_slice(&rhs[i * 8..i * 8 + 8]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Blendvps | Self::Blendvpd => {
                let width = if matches!(self, Self::Blendvps) { 4 } else { 8 };
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mask = state.xmm[0];
                let mut out = state.xmm[index];
                for i in 0..(16 / width) {
                    let off = i * width;
                    if mask[off + width - 1] & 0x80 != 0 {
                        out[off..off + width].copy_from_slice(&rhs[off..off + width]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Round { width, packed } => {
                execute_round(state, insn, width, packed, space.as_deref())
            }
            Self::Ptest => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let lhs = state.xmm[index];
                let mut and = 0u8;
                let mut andn = 0u8;
                for i in 0..16 {
                    and |= lhs[i] & rhs[i];
                    andn |= !lhs[i] & rhs[i];
                }
                let mut flags = 0;
                if and == 0 {
                    flags |= ZF;
                }
                if andn == 0 {
                    flags |= CF;
                }
                state.rflags = (state.rflags & !(OF | SF | AF | ZF | PF | CF)) | flags;
                Ok(())
            }
            Self::Extract { width } => {
                let src = xmm(insn.op1_register()).ok_or(unsupported)?;
                let lanes = 16 / width;
                let lane = usize::from(insn.immediate8()) & (lanes - 1);
                let mut bytes = [0u8; 8];
                bytes[..width].copy_from_slice(&state.xmm[src][lane * width..lane * width + width]);
                let value = u64::from_le_bytes(bytes);
                match insn.op0_kind() {
                    OpKind::Register => {
                        let dst = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                        dst.write(&mut state.regs, value);
                    }
                    OpKind::Memory => {
                        let space = space.ok_or(unsupported)?;
                        let at = state.address(insn, 0, true)?;
                        space
                            .write(at, &value.to_le_bytes()[..width])
                            .map_err(ScalarStepError::Write)?;
                    }
                    _ => return Err(unsupported),
                }
                Ok(())
            }
            Self::Insert { width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lanes = 16 / width;
                let lane = usize::from(insn.immediate8()) & (lanes - 1);
                let value = read_insert_value(state, insn, width, space.as_deref())?;
                state.xmm[index][lane * width..lane * width + width]
                    .copy_from_slice(&value.to_le_bytes()[..width]);
                Ok(())
            }
            Self::Insertps => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let imm = insn.immediate8();
                let count_s = usize::from((imm >> 6) & 3);
                let count_d = usize::from((imm >> 4) & 3);
                let zmask = imm & 0x0f;
                let src = if insn.op1_kind() == OpKind::Memory {
                    read(state, insn, 4, false, space.as_deref())?
                } else {
                    let src_i = xmm(insn.op1_register()).ok_or(unsupported)?;
                    state.xmm[src_i]
                };
                let src_lane = if insn.op1_kind() == OpKind::Memory {
                    0
                } else {
                    count_s
                };
                let mut out = state.xmm[index];
                out[count_d * 4..count_d * 4 + 4]
                    .copy_from_slice(&src[src_lane * 4..src_lane * 4 + 4]);
                for i in 0..4 {
                    if zmask & (1 << i) != 0 {
                        out[i * 4..i * 4 + 4].fill(0);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Dpps => execute_dp(state, insn, 4, space.as_deref()),
            Self::Dppd => execute_dp(state, insn, 8, space.as_deref()),
            Self::Movntdqa => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = read(state, insn, 16, true, space.as_deref())?;
                state.xmm[index] = input;
                Ok(())
            }
            Self::Mpsadbw => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = insn.immediate8();
                let src1_block = usize::from((imm >> 2) & 1) * 4;
                let src2_block = usize::from(imm & 3) * 4;
                let lhs = state.xmm[index];
                let mut out = [0u8; 16];
                for i in 0..8 {
                    let mut sum = 0u16;
                    for j in 0..4 {
                        let a = lhs[src1_block + i + j];
                        let b = rhs[src2_block + j];
                        sum += u16::from(a.abs_diff(b));
                    }
                    out[i * 2..i * 2 + 2].copy_from_slice(&sum.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Phminposuw => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let src = read(state, insn, 16, true, space.as_deref())?;
                let mut min = u16::MAX;
                let mut min_idx = 0u16;
                for i in 0..8 {
                    let v = u16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
                    if v < min {
                        min = v;
                        min_idx = i as u16;
                    }
                }
                let mut out = [0u8; 16];
                out[0..2].copy_from_slice(&min.to_le_bytes());
                out[2..4].copy_from_slice(&min_idx.to_le_bytes());
                state.xmm[index] = out;
                Ok(())
            }
            Self::StringCmp {
                explicit,
                index,
                wide_len,
            } => execute_string_cmp(state, insn, explicit, index, wide_len, space.as_deref()),
        }
    }
}

fn horizontal_lane(a: u64, b: u64, width: usize, sub: bool, saturate: bool) -> u64 {
    match (width, saturate, sub) {
        (2, false, false) => u64::from((a as u16).wrapping_add(b as u16)),
        (2, false, true) => u64::from((a as u16).wrapping_sub(b as u16)),
        (4, false, false) => u64::from((a as u32).wrapping_add(b as u32)),
        (4, false, true) => u64::from((a as u32).wrapping_sub(b as u32)),
        (2, true, false) => u64::from((a as i16).saturating_add(b as i16) as u16),
        (2, true, true) => u64::from((a as i16).saturating_sub(b as i16) as u16),
        _ => unreachable!("horizontal lane shape"),
    }
}

fn execute_round(
    state: &mut ScalarState,
    insn: &Instruction,
    width: usize,
    packed: bool,
    space: Option<&GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let index = xmm(insn.op0_register()).ok_or(unsupported)?;
    let imm = insn.immediate8();
    let suppress_pe = imm & 8 != 0;
    let rc = if imm & 4 != 0 {
        sf::rounding(((state.mxcsr >> 13) & 3) as u16)
    } else {
        // Imm8[1:0]: 00 nearest, 01 down, 10 up, 11 truncate — SoftFloat order differs.
        sf::rounding(u16::from(imm & 3))
    };
    let input = if packed {
        read(state, insn, 16, true, space)?
    } else {
        read(state, insn, width, false, space)?
    };
    let lanes = if packed { 16 / width } else { 1 };
    let mut out = state.xmm[index];
    let mut pre = 0u16;
    let mut post = 0u16;
    let from = if width == 4 { 0u8 } else { 1u8 };
    let sign = if width == 4 { 1u64 << 31 } else { 1u64 << 63 };
    let qnan_bit = if width == 4 { 1u64 << 22 } else { 1u64 << 51 };
    for lane in 0..lanes {
        let off = lane * width;
        let raw = lane_at(&input, off, width);
        // Finite values with |x| >= 2^p (p = mantissa width) are already integers;
        // ±Inf shares the all-ones exponent. Both must bypass the i64 round-trip.
        let exact_int_exp = if width == 4 { 150u32 } else { 1075 };
        let (rounded, flags) = if raw & !sign == 0 {
            // ±0 round to themselves.
            (raw, 0u16)
        } else if super::is_nan(raw, width) {
            // Preserve NaN payload; quiet signaling NaNs.
            let quieted = if super::is_snan(raw, width) {
                raw | qnan_bit
            } else {
                raw
            };
            let inv = u16::from(super::is_snan(raw, width));
            (quieted, inv)
        } else if float_biased_exp(raw, width) >= exact_int_exp {
            (raw, 0u16)
        } else {
            sf::configure_sse(state.mxcsr);
            let as_int = sf::sse_convert(raw, from, 2, rc);
            let flags1 = sf::flags();
            sf::configure_sse(state.mxcsr);
            let mut result = sf::sse_convert(as_int, 2, from, rc);
            let flags2 = sf::flags();
            // Keep the source sign when the rounded magnitude is zero.
            if result & !sign == 0 {
                result = (result & !sign) | (raw & sign);
            }
            (result, flags1 | flags2)
        };
        let mut flags = flags;
        if suppress_pe {
            flags &= !0x20;
        }
        pre |= flags & 0x07;
        post |= flags & 0x38;
        out[off..off + width].copy_from_slice(&rounded.to_le_bytes()[..width]);
    }
    commit_mxcsr(state, pre, post)?;
    state.xmm[index] = out;
    Ok(())
}

fn execute_dp(
    state: &mut ScalarState,
    insn: &Instruction,
    width: usize,
    space: Option<&GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let index = xmm(insn.op0_register()).ok_or(unsupported)?;
    let rhs = read(state, insn, 16, true, space)?;
    let imm = insn.immediate8();
    let lanes = 16 / width;
    let mut pre = 0u16;
    let mut post = 0u16;
    let mut sum = 0u64;
    let mut sum_init = false;
    for i in 0..lanes {
        if imm & (1 << (4 + i)) == 0 {
            continue;
        }
        let off = i * width;
        let left = lane_at(&state.xmm[index], off, width);
        let right = lane_at(&rhs, off, width);
        let lane = arithmetic_lane(SseArithmetic::Mul, left, right, width, state.mxcsr);
        pre |= lane.pre;
        post |= lane.post;
        if !sum_init {
            sum = lane.result;
            sum_init = true;
        } else {
            let add = arithmetic_lane(SseArithmetic::Add, sum, lane.result, width, state.mxcsr);
            pre |= add.pre;
            post |= add.post;
            sum = add.result;
        }
    }
    let mut out = [0u8; 16];
    if sum_init {
        for i in 0..lanes {
            if imm & (1 << i) != 0 {
                out[i * width..i * width + width].copy_from_slice(&sum.to_le_bytes()[..width]);
            }
        }
    }
    commit_mxcsr(state, pre, post)?;
    state.xmm[index] = out;
    Ok(())
}

fn read_insert_value(
    state: &ScalarState,
    insn: &Instruction,
    width: usize,
    space: Option<&GuestAddressSpace>,
) -> Result<u64, ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    match insn.op1_kind() {
        OpKind::Memory => {
            let mut bytes = [0u8; 8];
            space
                .ok_or(unsupported)?
                .read(state.address(insn, 1, true)?, &mut bytes[..width])
                .map_err(ScalarStepError::Read)?;
            Ok(u64::from_le_bytes(bytes))
        }
        OpKind::Register => {
            let gpr = Gpr::decode(insn.op1_register()).ok_or(unsupported)?;
            Ok(gpr.read(&state.regs))
        }
        _ => Err(unsupported),
    }
}

fn execute_string_cmp(
    state: &mut ScalarState,
    insn: &Instruction,
    explicit: bool,
    index_out: bool,
    wide_len: bool,
    space: Option<&GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let dst = xmm(insn.op0_register()).ok_or(unsupported)?;
    let src = read(state, insn, 16, true, space)?;
    let a = state.xmm[dst];
    let imm = insn.immediate8();
    let element = match imm & 3 {
        0 | 2 => 1usize, // byte
        _ => 2usize,     // word
    };
    let signed = imm & 2 != 0;
    let aggregation = (imm >> 2) & 3;
    let polarity = (imm >> 4) & 3;
    let output_mode = (imm >> 6) & 1;

    let max_len = 16 / element;
    let (len_a, len_b) = if explicit {
        let la = truncate_len(state.regs[0], max_len, wide_len); // EAX/RAX
        let lb = truncate_len(state.regs[2], max_len, wide_len); // EDX/RDX
        (la, lb)
    } else {
        (
            implicit_len(&a, element, max_len),
            implicit_len(&src, element, max_len),
        )
    };

    let mut int_res1 = [false; 16];
    match aggregation {
        0 => {
            // Equal any: each b[j] compared against all a[i]
            for (j, hit) in int_res1[..len_b].iter_mut().enumerate() {
                for i in 0..len_a {
                    if elements_equal(&a, &src, i, j, element, signed) {
                        *hit = true;
                        break;
                    }
                }
            }
        }
        1 => {
            // Ranges: pairs (a[i], a[i+1]) define inclusive ranges for each b[j]
            for (j, hit) in int_res1[..len_b].iter_mut().enumerate() {
                let mut i = 0;
                while i + 1 < len_a {
                    let lo = element_signed(&a, i, element, signed);
                    let hi = element_signed(&a, i + 1, element, signed);
                    let v = element_signed(&src, j, element, signed);
                    if v >= lo.min(hi) && v <= lo.max(hi) {
                        *hit = true;
                        break;
                    }
                    i += 2;
                }
            }
        }
        2 => {
            // Equal each: compare a[i] with b[i]
            for (i, hit) in int_res1[..max_len].iter_mut().enumerate() {
                *hit = bool_res(&a, &src, i, i, (len_a, len_b), element, signed);
            }
        }
        _ => {
            // Equal ordered: IntRes1[j] = AND_i BoolRes[i, j+i] (SDM Table 4-4).
            for (j, hit) in int_res1[..max_len].iter_mut().enumerate() {
                let mut ok = true;
                for i in 0..(max_len - j) {
                    if !bool_res_ordered(&a, &src, i, j + i, (len_a, len_b), element, signed) {
                        ok = false;
                        break;
                    }
                }
                *hit = ok;
            }
        }
    }

    let int_res2 = &mut int_res1[..max_len];
    for (i, bit) in int_res2.iter_mut().enumerate() {
        *bit = match polarity {
            0 => *bit,
            1 => !*bit,
            2 => i < len_b && *bit,
            _ => i < len_b && !*bit,
        };
    }

    if index_out {
        let index = if output_mode == 0 {
            int_res2.iter().position(|&hit| hit)
        } else {
            int_res2.iter().rposition(|&hit| hit)
        };
        Gpr::decode(Register::ECX)
            .ok_or(unsupported)?
            .write(&mut state.regs, index.unwrap_or(max_len) as u64);
    } else {
        let mut out = [0u8; 16];
        if output_mode == 0 {
            let mut bits = 0u16;
            for (i, &hit) in int_res2.iter().enumerate() {
                bits |= u16::from(hit) << i;
            }
            out[..2].copy_from_slice(&bits.to_le_bytes());
        } else {
            for (lane, &hit) in out.chunks_exact_mut(element).zip(int_res2.iter()) {
                if hit {
                    lane.fill(0xff);
                }
            }
        }
        state.xmm[0] = out;
    }

    let cf = int_res2.contains(&true);
    let zf = len_b < max_len;
    let sf = len_a < max_len;
    let of = int_res2[0];
    let flags = flag(cf, CF) | flag(zf, ZF) | flag(sf, SF) | flag(of, OF);
    state.rflags = (state.rflags & !(OF | SF | AF | ZF | PF | CF)) | flags;
    Ok(())
}

fn truncate_len(raw: u64, max: usize, wide: bool) -> usize {
    // SDM: take the absolute value of EAX/RAX (or EDX/RDX), then saturate to MaxSize.
    // unsigned_abs avoids overflow on i32::MIN / i64::MIN.
    let abs = if wide {
        (raw as i64).unsigned_abs()
    } else {
        u64::from((raw as i32).unsigned_abs())
    };
    usize::try_from(abs).unwrap_or(usize::MAX).min(max)
}

fn bool_res(
    a: &[u8; 16],
    b: &[u8; 16],
    ia: usize,
    ib: usize,
    (len_a, len_b): (usize, usize),
    element: usize,
    signed: bool,
) -> bool {
    // Equal Each (SDM Table 4-4): both invalid → true; mixed validity → false.
    match (ia < len_a, ib < len_b) {
        (true, true) => elements_equal(a, b, ia, ib, element, signed),
        (false, false) => true,
        _ => false,
    }
}

fn bool_res_ordered(
    a: &[u8; 16],
    b: &[u8; 16],
    ia: usize,
    ib: usize,
    (len_a, len_b): (usize, usize),
    element: usize,
    signed: bool,
) -> bool {
    // Equal Ordered (SDM Table 4-4): once the needle ends, remaining haystack
    // bytes do not fail the match; a valid needle past the haystack fails.
    match (ia < len_a, ib < len_b) {
        (true, true) => elements_equal(a, b, ia, ib, element, signed),
        (false, _) => true,
        (true, false) => false,
    }
}

fn float_biased_exp(raw: u64, width: usize) -> u32 {
    if width == 4 {
        ((raw as u32) >> 23) & 0xff
    } else {
        ((raw >> 52) & 0x7ff) as u32
    }
}

fn implicit_len(bytes: &[u8; 16], element: usize, max: usize) -> usize {
    for i in 0..max {
        if element_raw(bytes, i, element) == 0 {
            return i;
        }
    }
    max
}

fn element_raw(bytes: &[u8; 16], idx: usize, element: usize) -> u64 {
    lane_at(bytes, idx * element, element)
}

fn element_signed(bytes: &[u8; 16], idx: usize, element: usize, signed: bool) -> i64 {
    let raw = element_raw(bytes, idx, element);
    if signed {
        sign_extend_bits(raw, element) as i64
    } else {
        raw as i64
    }
}

fn elements_equal(
    a: &[u8; 16],
    b: &[u8; 16],
    ia: usize,
    ib: usize,
    element: usize,
    signed: bool,
) -> bool {
    element_signed(a, ia, element, signed) == element_signed(b, ib, element, signed)
}

fn flag(condition: bool, bit: u64) -> u64 {
    if condition { bit } else { 0 }
}
