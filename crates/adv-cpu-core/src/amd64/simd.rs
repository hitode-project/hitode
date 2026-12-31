//! Legacy SSE forms for the AMD64 scalar execution slice.
use super::{Gpr, GuestAddressSpace, ScalarState, ScalarStepError, sign_extend_bits};
use crate::floating::{SseArithmetic, arithmetic_lane, softfloat as sf};
use iced_x86::{Code, Instruction, OpKind, Register};

#[path = "simd_isa.rs"]
mod simd_isa;

#[derive(Clone, Copy)]
pub(super) enum BitwiseOp {
    And,
    AndNot,
    Or,
    Xor,
}

#[derive(Clone, Copy)]
pub(super) enum ConvertOp {
    Ss2Sd,
    Sd2Ss,
    Si2Ss,
    Si2Sd,
    Ss2Si { trunc: bool },
    Sd2Si { trunc: bool },
}

#[derive(Clone, Copy)]
pub(super) enum PackedIntOp {
    Add,
    Sub,
    AddSatSigned,
    SubSatSigned,
    AddSatUnsigned,
    SubSatUnsigned,
    CmpEq,
    CmpGt,
    AverageUnsigned,
    MinSigned,
    MaxSigned,
    MinUnsigned,
    MaxUnsigned,
    MulLow,
    MulHighSigned,
    MulHighUnsigned,
    AbsSigned,
}

#[derive(Clone, Copy)]
pub(super) enum ShiftKind {
    LeftLogical,
    RightLogical,
    RightArith,
}

#[derive(Clone, Copy)]
pub(super) enum ShuffleOp {
    Pshufd,
    Pshuflw,
    Pshufhw,
    Shufps,
    Shufpd,
    Unpack { high: bool, width: usize },
}

#[derive(Clone, Copy)]
pub(super) enum HalfMoveOp {
    Hlps,
    Lhps,
    LowLoad,
    LowStore,
    HighLoad,
    HighStore,
}

pub(super) enum Op {
    MaskMove,
    MoveDword,
    MoveQword,
    MoveScalar {
        width: usize,
    },
    MoveAligned,
    MoveUnaligned,
    HalfMove(HalfMoveOp),
    Bitwise(BitwiseOp),
    Horizontal {
        op: SseArithmetic,
        width: usize,
    },
    Arithmetic {
        op: SseArithmetic,
        width: usize,
        packed: bool,
    },
    Recip {
        rsqrt: bool,
        packed: bool,
    },
    MinMax {
        max: bool,
        width: usize,
        packed: bool,
    },
    Compare {
        signaling: bool,
        width: usize,
    },
    PackedCompare {
        width: usize,
        packed: bool,
    },
    Convert(ConvertOp),
    PackedConvert {
        from: u8,
        to: u8,
        count: usize,
        trunc: bool,
    },
    Mxcsr {
        store: bool,
    },
    PackedInt {
        op: PackedIntOp,
        width: usize,
    },
    MulAddWords,
    MulDwordsToQwords {
        signed: bool,
    },
    SumAbsDiffBytes,
    PackedExtend {
        src_width: usize,
        dst_width: usize,
        signed: bool,
    },
    Pack {
        src_width: usize,
        signed_out: bool,
    },
    MoveMask {
        width: usize,
    },
    Shuffle(ShuffleOp),
    PackedShift {
        kind: ShiftKind,
        width: usize,
    },
    ByteShift {
        left: bool,
    },
    ExtractWord,
    InsertWord,
    Ext(simd_isa::ExtOp),
}

impl Op {
    pub(super) fn decode(code: Code) -> Option<Self> {
        Some(match code {
            Code::Maskmovdqu_rDI_xmm_xmm => Self::MaskMove,
            Code::Movd_xmm_rm32 | Code::Movd_rm32_xmm => Self::MoveDword,
            Code::Movq_xmm_rm64
            | Code::Movq_rm64_xmm
            | Code::Movq_xmm_xmmm64
            | Code::Movq_xmmm64_xmm => Self::MoveQword,
            Code::Movss_xmm_xmmm32 | Code::Movss_xmmm32_xmm => Self::MoveScalar { width: 4 },
            Code::Movsd_xmm_xmmm64 | Code::Movsd_xmmm64_xmm => Self::MoveScalar { width: 8 },
            Code::Movaps_xmm_xmmm128
            | Code::Movaps_xmmm128_xmm
            | Code::Movapd_xmm_xmmm128
            | Code::Movapd_xmmm128_xmm
            | Code::Movdqa_xmm_xmmm128
            | Code::Movdqa_xmmm128_xmm
            | Code::Movntps_m128_xmm
            | Code::Movntpd_m128_xmm
            | Code::Movntdq_m128_xmm => Self::MoveAligned,
            Code::Movups_xmm_xmmm128
            | Code::Movups_xmmm128_xmm
            | Code::Movupd_xmm_xmmm128
            | Code::Movupd_xmmm128_xmm
            | Code::Movdqu_xmm_xmmm128
            | Code::Movdqu_xmmm128_xmm => Self::MoveUnaligned,
            Code::Movhlps_xmm_xmm => Self::HalfMove(HalfMoveOp::Hlps),
            Code::Movlhps_xmm_xmm => Self::HalfMove(HalfMoveOp::Lhps),
            Code::Movlps_xmm_m64 | Code::Movlpd_xmm_m64 => Self::HalfMove(HalfMoveOp::LowLoad),
            Code::Movlps_m64_xmm | Code::Movlpd_m64_xmm => Self::HalfMove(HalfMoveOp::LowStore),
            Code::Movhps_xmm_m64 | Code::Movhpd_xmm_m64 => Self::HalfMove(HalfMoveOp::HighLoad),
            Code::Movhps_m64_xmm | Code::Movhpd_m64_xmm => Self::HalfMove(HalfMoveOp::HighStore),
            Code::Andps_xmm_xmmm128 | Code::Andpd_xmm_xmmm128 | Code::Pand_xmm_xmmm128 => {
                Self::Bitwise(BitwiseOp::And)
            }
            Code::Andnps_xmm_xmmm128 | Code::Andnpd_xmm_xmmm128 | Code::Pandn_xmm_xmmm128 => {
                Self::Bitwise(BitwiseOp::AndNot)
            }
            Code::Orps_xmm_xmmm128 | Code::Orpd_xmm_xmmm128 | Code::Por_xmm_xmmm128 => {
                Self::Bitwise(BitwiseOp::Or)
            }
            Code::Xorps_xmm_xmmm128 | Code::Xorpd_xmm_xmmm128 | Code::Pxor_xmm_xmmm128 => {
                Self::Bitwise(BitwiseOp::Xor)
            }
            Code::Addss_xmm_xmmm32 => Self::Arithmetic {
                op: SseArithmetic::Add,
                width: 4,
                packed: false,
            },
            Code::Subss_xmm_xmmm32 => Self::Arithmetic {
                op: SseArithmetic::Sub,
                width: 4,
                packed: false,
            },
            Code::Mulss_xmm_xmmm32 => Self::Arithmetic {
                op: SseArithmetic::Mul,
                width: 4,
                packed: false,
            },
            Code::Divss_xmm_xmmm32 => Self::Arithmetic {
                op: SseArithmetic::Div,
                width: 4,
                packed: false,
            },
            Code::Sqrtss_xmm_xmmm32 => Self::Arithmetic {
                op: SseArithmetic::Sqrt,
                width: 4,
                packed: false,
            },
            Code::Rcpss_xmm_xmmm32 => Self::Recip {
                rsqrt: false,
                packed: false,
            },
            Code::Rcpps_xmm_xmmm128 => Self::Recip {
                rsqrt: false,
                packed: true,
            },
            Code::Rsqrtss_xmm_xmmm32 => Self::Recip {
                rsqrt: true,
                packed: false,
            },
            Code::Rsqrtps_xmm_xmmm128 => Self::Recip {
                rsqrt: true,
                packed: true,
            },
            Code::Addsd_xmm_xmmm64 => Self::Arithmetic {
                op: SseArithmetic::Add,
                width: 8,
                packed: false,
            },
            Code::Subsd_xmm_xmmm64 => Self::Arithmetic {
                op: SseArithmetic::Sub,
                width: 8,
                packed: false,
            },
            Code::Mulsd_xmm_xmmm64 => Self::Arithmetic {
                op: SseArithmetic::Mul,
                width: 8,
                packed: false,
            },
            Code::Divsd_xmm_xmmm64 => Self::Arithmetic {
                op: SseArithmetic::Div,
                width: 8,
                packed: false,
            },
            Code::Sqrtsd_xmm_xmmm64 => Self::Arithmetic {
                op: SseArithmetic::Sqrt,
                width: 8,
                packed: false,
            },
            Code::Addps_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Add,
                width: 4,
                packed: true,
            },
            Code::Subps_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Sub,
                width: 4,
                packed: true,
            },
            Code::Mulps_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Mul,
                width: 4,
                packed: true,
            },
            Code::Divps_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Div,
                width: 4,
                packed: true,
            },
            Code::Sqrtps_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Sqrt,
                width: 4,
                packed: true,
            },
            Code::Haddpd_xmm_xmmm128 => Self::Horizontal {
                op: SseArithmetic::Add,
                width: 8,
            },
            Code::Haddps_xmm_xmmm128 => Self::Horizontal {
                op: SseArithmetic::Add,
                width: 4,
            },
            Code::Hsubpd_xmm_xmmm128 => Self::Horizontal {
                op: SseArithmetic::Sub,
                width: 8,
            },
            Code::Hsubps_xmm_xmmm128 => Self::Horizontal {
                op: SseArithmetic::Sub,
                width: 4,
            },
            Code::Addpd_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Add,
                width: 8,
                packed: true,
            },
            Code::Subpd_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Sub,
                width: 8,
                packed: true,
            },
            Code::Mulpd_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Mul,
                width: 8,
                packed: true,
            },
            Code::Divpd_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Div,
                width: 8,
                packed: true,
            },
            Code::Sqrtpd_xmm_xmmm128 => Self::Arithmetic {
                op: SseArithmetic::Sqrt,
                width: 8,
                packed: true,
            },
            Code::Minss_xmm_xmmm32 => Self::MinMax {
                max: false,
                width: 4,
                packed: false,
            },
            Code::Maxss_xmm_xmmm32 => Self::MinMax {
                max: true,
                width: 4,
                packed: false,
            },
            Code::Minsd_xmm_xmmm64 => Self::MinMax {
                max: false,
                width: 8,
                packed: false,
            },
            Code::Maxsd_xmm_xmmm64 => Self::MinMax {
                max: true,
                width: 8,
                packed: false,
            },
            Code::Minps_xmm_xmmm128 => Self::MinMax {
                max: false,
                width: 4,
                packed: true,
            },
            Code::Maxps_xmm_xmmm128 => Self::MinMax {
                max: true,
                width: 4,
                packed: true,
            },
            Code::Minpd_xmm_xmmm128 => Self::MinMax {
                max: false,
                width: 8,
                packed: true,
            },
            Code::Maxpd_xmm_xmmm128 => Self::MinMax {
                max: true,
                width: 8,
                packed: true,
            },
            Code::Ucomiss_xmm_xmmm32 => Self::Compare {
                signaling: false,
                width: 4,
            },
            Code::Comiss_xmm_xmmm32 => Self::Compare {
                signaling: true,
                width: 4,
            },
            Code::Ucomisd_xmm_xmmm64 => Self::Compare {
                signaling: false,
                width: 8,
            },
            Code::Comisd_xmm_xmmm64 => Self::Compare {
                signaling: true,
                width: 8,
            },
            Code::Cmpps_xmm_xmmm128_imm8 => Self::PackedCompare {
                width: 4,
                packed: true,
            },
            Code::Cmppd_xmm_xmmm128_imm8 => Self::PackedCompare {
                width: 8,
                packed: true,
            },
            Code::Cmpss_xmm_xmmm32_imm8 => Self::PackedCompare {
                width: 4,
                packed: false,
            },
            Code::Cmpsd_xmm_xmmm64_imm8 => Self::PackedCompare {
                width: 8,
                packed: false,
            },
            Code::Cvtss2sd_xmm_xmmm32 => Self::Convert(ConvertOp::Ss2Sd),
            Code::Cvtsd2ss_xmm_xmmm64 => Self::Convert(ConvertOp::Sd2Ss),
            Code::Cvtsi2ss_xmm_rm32 | Code::Cvtsi2ss_xmm_rm64 => Self::Convert(ConvertOp::Si2Ss),
            Code::Cvtsi2sd_xmm_rm32 | Code::Cvtsi2sd_xmm_rm64 => Self::Convert(ConvertOp::Si2Sd),
            Code::Cvtss2si_r32_xmmm32 | Code::Cvtss2si_r64_xmmm32 => {
                Self::Convert(ConvertOp::Ss2Si { trunc: false })
            }
            Code::Cvttss2si_r32_xmmm32 | Code::Cvttss2si_r64_xmmm32 => {
                Self::Convert(ConvertOp::Ss2Si { trunc: true })
            }
            Code::Cvtsd2si_r32_xmmm64 | Code::Cvtsd2si_r64_xmmm64 => {
                Self::Convert(ConvertOp::Sd2Si { trunc: false })
            }
            Code::Cvttsd2si_r32_xmmm64 | Code::Cvttsd2si_r64_xmmm64 => {
                Self::Convert(ConvertOp::Sd2Si { trunc: true })
            }
            Code::Cvtdq2ps_xmm_xmmm128 => Self::PackedConvert {
                from: 2,
                to: 0,
                count: 4,
                trunc: false,
            },
            Code::Cvtps2dq_xmm_xmmm128 => Self::PackedConvert {
                from: 0,
                to: 2,
                count: 4,
                trunc: false,
            },
            Code::Cvttps2dq_xmm_xmmm128 => Self::PackedConvert {
                from: 0,
                to: 2,
                count: 4,
                trunc: true,
            },
            Code::Cvtdq2pd_xmm_xmmm64 => Self::PackedConvert {
                from: 2,
                to: 1,
                count: 2,
                trunc: false,
            },
            Code::Cvtps2pd_xmm_xmmm64 => Self::PackedConvert {
                from: 0,
                to: 1,
                count: 2,
                trunc: false,
            },
            Code::Cvtpd2ps_xmm_xmmm128 => Self::PackedConvert {
                from: 1,
                to: 0,
                count: 2,
                trunc: false,
            },
            Code::Cvtpd2dq_xmm_xmmm128 => Self::PackedConvert {
                from: 1,
                to: 2,
                count: 2,
                trunc: false,
            },
            Code::Cvttpd2dq_xmm_xmmm128 => Self::PackedConvert {
                from: 1,
                to: 2,
                count: 2,
                trunc: true,
            },
            Code::Ldmxcsr_m32 => Self::Mxcsr { store: false },
            Code::Stmxcsr_m32 => Self::Mxcsr { store: true },
            Code::Paddb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Add,
                width: 1,
            },
            Code::Paddw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Add,
                width: 2,
            },
            Code::Paddd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Add,
                width: 4,
            },
            Code::Paddq_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Add,
                width: 8,
            },
            Code::Psubb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Sub,
                width: 1,
            },
            Code::Psubw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Sub,
                width: 2,
            },
            Code::Psubd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Sub,
                width: 4,
            },
            Code::Psubq_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::Sub,
                width: 8,
            },
            Code::Paddsb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AddSatSigned,
                width: 1,
            },
            Code::Paddsw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AddSatSigned,
                width: 2,
            },
            Code::Psubsb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::SubSatSigned,
                width: 1,
            },
            Code::Psubsw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::SubSatSigned,
                width: 2,
            },
            Code::Paddusb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AddSatUnsigned,
                width: 1,
            },
            Code::Paddusw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AddSatUnsigned,
                width: 2,
            },
            Code::Psubusb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::SubSatUnsigned,
                width: 1,
            },
            Code::Psubusw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::SubSatUnsigned,
                width: 2,
            },
            Code::Pavgb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AverageUnsigned,
                width: 1,
            },
            Code::Pavgw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AverageUnsigned,
                width: 2,
            },
            Code::Pminsb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinSigned,
                width: 1,
            },
            Code::Pminsw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinSigned,
                width: 2,
            },
            Code::Pminsd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinSigned,
                width: 4,
            },
            Code::Pmaxsb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxSigned,
                width: 1,
            },
            Code::Pmaxsw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxSigned,
                width: 2,
            },
            Code::Pmaxsd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxSigned,
                width: 4,
            },
            Code::Pminub_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinUnsigned,
                width: 1,
            },
            Code::Pminuw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinUnsigned,
                width: 2,
            },
            Code::Pminud_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MinUnsigned,
                width: 4,
            },
            Code::Pmaxub_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxUnsigned,
                width: 1,
            },
            Code::Pmaxuw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxUnsigned,
                width: 2,
            },
            Code::Pmaxud_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MaxUnsigned,
                width: 4,
            },
            Code::Pabsb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AbsSigned,
                width: 1,
            },
            Code::Pabsw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AbsSigned,
                width: 2,
            },
            Code::Pabsd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::AbsSigned,
                width: 4,
            },
            Code::Pextrw_r32_xmm_imm8 | Code::Pextrw_r64_xmm_imm8 => Self::ExtractWord,
            Code::Pinsrw_xmm_r32m16_imm8 | Code::Pinsrw_xmm_r64m16_imm8 => Self::InsertWord,
            Code::Pmullw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MulLow,
                width: 2,
            },
            Code::Pmulhw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MulHighSigned,
                width: 2,
            },
            Code::Pmulhuw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MulHighUnsigned,
                width: 2,
            },
            Code::Pmulld_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::MulLow,
                width: 4,
            },
            Code::Pmaddwd_xmm_xmmm128 => Self::MulAddWords,
            Code::Pmuludq_xmm_xmmm128 => Self::MulDwordsToQwords { signed: false },
            Code::Pmuldq_xmm_xmmm128 => Self::MulDwordsToQwords { signed: true },
            Code::Psadbw_xmm_xmmm128 => Self::SumAbsDiffBytes,
            Code::Pmovzxbw_xmm_xmmm64 => Self::PackedExtend {
                src_width: 1,
                dst_width: 2,
                signed: false,
            },
            Code::Pmovzxbd_xmm_xmmm32 => Self::PackedExtend {
                src_width: 1,
                dst_width: 4,
                signed: false,
            },
            Code::Pmovzxwd_xmm_xmmm64 => Self::PackedExtend {
                src_width: 2,
                dst_width: 4,
                signed: false,
            },
            Code::Pmovzxdq_xmm_xmmm64 => Self::PackedExtend {
                src_width: 4,
                dst_width: 8,
                signed: false,
            },
            Code::Pmovsxbw_xmm_xmmm64 => Self::PackedExtend {
                src_width: 1,
                dst_width: 2,
                signed: true,
            },
            Code::Pmovsxbd_xmm_xmmm32 => Self::PackedExtend {
                src_width: 1,
                dst_width: 4,
                signed: true,
            },
            Code::Pmovsxwd_xmm_xmmm64 => Self::PackedExtend {
                src_width: 2,
                dst_width: 4,
                signed: true,
            },
            Code::Pmovsxdq_xmm_xmmm64 => Self::PackedExtend {
                src_width: 4,
                dst_width: 8,
                signed: true,
            },
            Code::Pmovzxbq_xmm_xmmm16 => Self::PackedExtend {
                src_width: 1,
                dst_width: 8,
                signed: false,
            },
            Code::Pmovsxbq_xmm_xmmm16 => Self::PackedExtend {
                src_width: 1,
                dst_width: 8,
                signed: true,
            },
            Code::Packsswb_xmm_xmmm128 => Self::Pack {
                src_width: 2,
                signed_out: true,
            },
            Code::Packuswb_xmm_xmmm128 => Self::Pack {
                src_width: 2,
                signed_out: false,
            },
            Code::Packssdw_xmm_xmmm128 => Self::Pack {
                src_width: 4,
                signed_out: true,
            },
            Code::Packusdw_xmm_xmmm128 => Self::Pack {
                src_width: 4,
                signed_out: false,
            },
            Code::Pcmpeqb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpEq,
                width: 1,
            },
            Code::Pcmpeqw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpEq,
                width: 2,
            },
            Code::Pcmpeqd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpEq,
                width: 4,
            },
            Code::Pcmpeqq_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpEq,
                width: 8,
            },
            Code::Pcmpgtb_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpGt,
                width: 1,
            },
            Code::Pcmpgtw_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpGt,
                width: 2,
            },
            Code::Pcmpgtd_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpGt,
                width: 4,
            },
            Code::Pcmpgtq_xmm_xmmm128 => Self::PackedInt {
                op: PackedIntOp::CmpGt,
                width: 8,
            },
            Code::Pmovmskb_r32_xmm | Code::Pmovmskb_r64_xmm => Self::MoveMask { width: 1 },
            Code::Movmskps_r32_xmm | Code::Movmskps_r64_xmm => Self::MoveMask { width: 4 },
            Code::Movmskpd_r32_xmm | Code::Movmskpd_r64_xmm => Self::MoveMask { width: 8 },
            Code::Pshufd_xmm_xmmm128_imm8 => Self::Shuffle(ShuffleOp::Pshufd),
            Code::Pshuflw_xmm_xmmm128_imm8 => Self::Shuffle(ShuffleOp::Pshuflw),
            Code::Pshufhw_xmm_xmmm128_imm8 => Self::Shuffle(ShuffleOp::Pshufhw),
            Code::Shufps_xmm_xmmm128_imm8 => Self::Shuffle(ShuffleOp::Shufps),
            Code::Shufpd_xmm_xmmm128_imm8 => Self::Shuffle(ShuffleOp::Shufpd),
            Code::Punpcklbw_xmm_xmmm128 => Self::Shuffle(ShuffleOp::Unpack {
                high: false,
                width: 1,
            }),
            Code::Punpckhbw_xmm_xmmm128 => Self::Shuffle(ShuffleOp::Unpack {
                high: true,
                width: 1,
            }),
            Code::Punpcklwd_xmm_xmmm128 => Self::Shuffle(ShuffleOp::Unpack {
                high: false,
                width: 2,
            }),
            Code::Punpckhwd_xmm_xmmm128 => Self::Shuffle(ShuffleOp::Unpack {
                high: true,
                width: 2,
            }),
            Code::Punpckldq_xmm_xmmm128 | Code::Unpcklps_xmm_xmmm128 => {
                Self::Shuffle(ShuffleOp::Unpack {
                    high: false,
                    width: 4,
                })
            }
            Code::Punpckhdq_xmm_xmmm128 | Code::Unpckhps_xmm_xmmm128 => {
                Self::Shuffle(ShuffleOp::Unpack {
                    high: true,
                    width: 4,
                })
            }
            Code::Punpcklqdq_xmm_xmmm128 | Code::Unpcklpd_xmm_xmmm128 => {
                Self::Shuffle(ShuffleOp::Unpack {
                    high: false,
                    width: 8,
                })
            }
            Code::Punpckhqdq_xmm_xmmm128 | Code::Unpckhpd_xmm_xmmm128 => {
                Self::Shuffle(ShuffleOp::Unpack {
                    high: true,
                    width: 8,
                })
            }
            Code::Psllw_xmm_imm8 | Code::Psllw_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::LeftLogical,
                width: 2,
            },
            Code::Pslld_xmm_imm8 | Code::Pslld_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::LeftLogical,
                width: 4,
            },
            Code::Psllq_xmm_imm8 | Code::Psllq_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::LeftLogical,
                width: 8,
            },
            Code::Psrlw_xmm_imm8 | Code::Psrlw_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::RightLogical,
                width: 2,
            },
            Code::Psrld_xmm_imm8 | Code::Psrld_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::RightLogical,
                width: 4,
            },
            Code::Psrlq_xmm_imm8 | Code::Psrlq_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::RightLogical,
                width: 8,
            },
            Code::Psraw_xmm_imm8 | Code::Psraw_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::RightArith,
                width: 2,
            },
            Code::Psrad_xmm_imm8 | Code::Psrad_xmm_xmmm128 => Self::PackedShift {
                kind: ShiftKind::RightArith,
                width: 4,
            },
            Code::Pslldq_xmm_imm8 => Self::ByteShift { left: true },
            Code::Psrldq_xmm_imm8 => Self::ByteShift { left: false },
            other => Self::Ext(simd_isa::ExtOp::decode(other)?),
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
            Self::MaskMove => {
                let space = space.ok_or(unsupported)?;
                let data = &state.xmm[xmm(insn.op1_register()).ok_or(unsupported)?];
                let mask = &state.xmm[xmm(insn.op2_register()).ok_or(unsupported)?];
                let base = state.address(insn, 0, true)?;
                // Check only selected bytes, before committing any of them.
                let selected = (0..16).filter(|&i| mask[i] & 0x80 != 0);
                for i in selected.clone() {
                    space
                        .check(base.wrapping_add(i as u64), 1, super::Access::Write)
                        .map_err(ScalarStepError::Write)?;
                }
                for i in selected {
                    space
                        .write(base.wrapping_add(i as u64), &data[i..=i])
                        .map_err(ScalarStepError::Write)?;
                }
                Ok(())
            }
            Self::MoveDword => {
                let input = read(state, insn, 4, false, space.as_deref())?;
                write(state, insn, 4, false, true, &input, space)
            }
            Self::MoveQword => {
                let input = read(state, insn, 8, false, space.as_deref())?;
                write(state, insn, 8, false, true, &input, space)
            }
            Self::MoveScalar { width } => {
                let input = read(state, insn, width, false, space.as_deref())?;
                // MOVSS/MOVSD from memory clears upper XMM lanes; reg-to-reg preserves them.
                let zero_upper = insn.op1_kind() == OpKind::Memory;
                write(state, insn, width, false, zero_upper, &input, space)
            }
            Self::MoveAligned => {
                let input = read(state, insn, 16, true, space.as_deref())?;
                write(state, insn, 16, true, true, &input, space)
            }
            Self::MoveUnaligned => {
                let input = read(state, insn, 16, false, space.as_deref())?;
                write(state, insn, 16, false, true, &input, space)
            }
            Self::HalfMove(op) => execute_half_move(state, insn, op, space),
            Self::Bitwise(op) => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let dst = &mut state.xmm[index];
                for (a, b) in dst.iter_mut().zip(rhs) {
                    *a = match op {
                        BitwiseOp::And => *a & b,
                        BitwiseOp::AndNot => !*a & b,
                        BitwiseOp::Or => *a | b,
                        BitwiseOp::Xor => *a ^ b,
                    };
                }
                Ok(())
            }
            Self::Horizontal { op, width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0; 16];
                let (mut pre, mut post) = (0, 0);
                let (lo, hi) = out.split_at_mut(8);
                for (half, src) in [lo, hi].into_iter().zip([&state.xmm[index], &input]) {
                    for (i, dst) in half.chunks_exact_mut(width).enumerate() {
                        let offset = 2 * i * width;
                        let left = lane_at(src, offset, width);
                        let right = lane_at(src, offset + width, width);
                        let lane = arithmetic_lane(op, left, right, width, state.mxcsr);
                        pre |= lane.pre;
                        post |= lane.post;
                        dst.copy_from_slice(&lane.result.to_le_bytes()[..width]);
                    }
                }
                commit_mxcsr(state, pre, post)?;
                state.xmm[index] = out;
                Ok(())
            }
            Self::Arithmetic { op, width, packed } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = if packed {
                    read(state, insn, 16, true, space.as_deref())?
                } else {
                    read(state, insn, width, false, space.as_deref())?
                };
                let lanes = if packed { 16 / width } else { 1 };
                let mut out = state.xmm[index];
                let mut pre = 0u16;
                let mut post = 0u16;
                for lane_idx in 0..lanes {
                    let off = lane_idx * width;
                    let left = lane_at(&state.xmm[index], off, width);
                    let right = lane_at(&input, off, width);
                    let lane = arithmetic_lane(op, left, right, width, state.mxcsr);
                    pre |= lane.pre;
                    post |= lane.post;
                    out[off..off + width].copy_from_slice(&lane.result.to_le_bytes()[..width]);
                }
                commit_mxcsr(state, pre, post)?;
                state.xmm[index] = out;
                Ok(())
            }
            Self::Recip { rsqrt, packed } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = if packed {
                    read(state, insn, 16, true, space.as_deref())?
                } else {
                    read(state, insn, 4, false, space.as_deref())?
                };
                let lanes = if packed { 4 } else { 1 };
                let mut out = state.xmm[index];
                for lane_idx in 0..lanes {
                    let off = lane_idx * 4;
                    let val = f32::from_le_bytes(input[off..off + 4].try_into().unwrap());
                    let res = if rsqrt {
                        1.0f32 / val.sqrt()
                    } else {
                        1.0f32 / val
                    };
                    out[off..off + 4].copy_from_slice(&res.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::MinMax { max, width, packed } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = if packed {
                    read(state, insn, 16, true, space.as_deref())?
                } else {
                    read(state, insn, width, false, space.as_deref())?
                };
                let lanes = if packed { 16 / width } else { 1 };
                let mut out = state.xmm[index];
                let mut pre = 0u16;
                for lane_idx in 0..lanes {
                    let off = lane_idx * width;
                    let raw_a = lane_at(&state.xmm[index], off, width);
                    let raw_b = lane_at(&input, off, width);
                    let report_de = !(is_nan(raw_a, width) || is_nan(raw_b, width));
                    let (a, a_de) = input_denormal(state.mxcsr, raw_a, width, report_de);
                    let (b, b_de) = input_denormal(state.mxcsr, raw_b, width, report_de);
                    pre |= a_de | b_de;
                    if is_nan(a, width) || is_nan(b, width) {
                        pre |= 1;
                    }
                    let cmp = compare_floats(a, b, width);
                    let chosen = if (!max && cmp == 1) || (max && cmp == 2) {
                        a
                    } else {
                        b
                    };
                    out[off..off + width].copy_from_slice(&chosen.to_le_bytes()[..width]);
                }
                commit_mxcsr(state, pre, 0)?;
                state.xmm[index] = out;
                Ok(())
            }
            Self::Compare { signaling, width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = read(state, insn, width, false, space.as_deref())?;
                let raw_a = low_lane(&state.xmm[index], width);
                let raw_b = low_lane(&input, width);
                let report_de = !(is_nan(raw_a, width) || is_nan(raw_b, width));
                let (a, a_de) = input_denormal(state.mxcsr, raw_a, width, report_de);
                let (b, b_de) = input_denormal(state.mxcsr, raw_b, width, report_de);
                let mut pre = a_de | b_de;
                if is_snan(a, width)
                    || is_snan(b, width)
                    || (signaling && (is_nan(a, width) || is_nan(b, width)))
                {
                    pre |= 1;
                }
                commit_mxcsr(state, pre, 0)?;
                let c = compare_floats(a, b, width);
                state.rflags = (state.rflags & !0x8d5)
                    | match c {
                        0 => 0x40,
                        1 => 0x01,
                        3 => 0x45,
                        _ => 0,
                    };
                Ok(())
            }
            Self::PackedCompare { width, packed } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let input = if packed {
                    read(state, insn, 16, true, space.as_deref())?
                } else {
                    read(state, insn, width, false, space.as_deref())?
                };
                let predicate = insn.immediate8() & 7;
                let lanes = if packed { 16 / width } else { 1 };
                let mut out = state.xmm[index];
                let mut pre = 0u16;
                for lane_idx in 0..lanes {
                    let off = lane_idx * width;
                    let raw_a = lane_at(&state.xmm[index], off, width);
                    let raw_b = lane_at(&input, off, width);
                    let report_de = !(is_nan(raw_a, width) || is_nan(raw_b, width));
                    let (a, a_de) = input_denormal(state.mxcsr, raw_a, width, report_de);
                    let (b, b_de) = input_denormal(state.mxcsr, raw_b, width, report_de);
                    pre |= a_de | b_de;
                    let c = compare_floats(a, b, width);
                    if is_snan(a, width)
                        || is_snan(b, width)
                        || (matches!(predicate, 1 | 2 | 5 | 6) && c == 3)
                    {
                        pre |= 1;
                    }
                    let yes = match predicate {
                        0 => c == 0,
                        1 => c == 1,
                        2 => c <= 1,
                        3 => c == 3,
                        4 => c != 0,
                        5 => c != 1,
                        6 => c > 1,
                        _ => c != 3,
                    };
                    let mask = if yes { u64::MAX } else { 0 };
                    out[off..off + width].copy_from_slice(&mask.to_le_bytes()[..width]);
                }
                commit_mxcsr(state, pre, 0)?;
                state.xmm[index] = out;
                Ok(())
            }
            Self::Convert(op) => execute_convert(state, insn, op, space.as_deref()),
            Self::Pack {
                src_width,
                signed_out,
            } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let dst_width = src_width / 2;
                let (lo, hi): (i64, i64) = if signed_out {
                    match dst_width {
                        1 => (-128, 127),
                        _ => (-32768, 32767),
                    }
                } else {
                    match dst_width {
                        1 => (0, 255),
                        _ => (0, 65535),
                    }
                };
                let mut out = [0u8; 16];
                for n in 0..16 / dst_width {
                    let (source, off) = if n < 16 / src_width {
                        (state.xmm[index], n * src_width)
                    } else {
                        (rhs, (n - 16 / src_width) * src_width)
                    };
                    let raw = lane_at(&source, off, src_width);
                    let value = (sign_extend_bits(raw, src_width) as i64).clamp(lo, hi);
                    out[n * dst_width..(n + 1) * dst_width]
                        .copy_from_slice(&value.to_le_bytes()[..dst_width]);
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::PackedConvert {
                from,
                to,
                count,
                trunc,
            } => execute_packed_convert(state, insn, from, to, count, trunc, space.as_deref()),
            Self::Mxcsr { store } => execute_mxcsr(state, insn, store, space),
            Self::PackedInt { op, width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                state.xmm[index] = apply_packed_int(state.xmm[index], rhs, op, width);
                Ok(())
            }
            Self::MulAddWords => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..4 {
                    let off = i * 4;
                    let a0 = i32::from(i16::from_le_bytes([lhs[off], lhs[off + 1]]));
                    let a1 = i32::from(i16::from_le_bytes([lhs[off + 2], lhs[off + 3]]));
                    let b0 = i32::from(i16::from_le_bytes([rhs[off], rhs[off + 1]]));
                    let b1 = i32::from(i16::from_le_bytes([rhs[off + 2], rhs[off + 3]]));
                    let sum = a0.wrapping_mul(b0).wrapping_add(a1.wrapping_mul(b1));
                    out[off..off + 4].copy_from_slice(&sum.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::MulDwordsToQwords { signed } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..2 {
                    let off = i * 8;
                    let prod = if signed {
                        let a =
                            i64::from(i32::from_le_bytes(lhs[off..off + 4].try_into().unwrap()));
                        let b =
                            i64::from(i32::from_le_bytes(rhs[off..off + 4].try_into().unwrap()));
                        a.wrapping_mul(b) as u64
                    } else {
                        let a =
                            u64::from(u32::from_le_bytes(lhs[off..off + 4].try_into().unwrap()));
                        let b =
                            u64::from(u32::from_le_bytes(rhs[off..off + 4].try_into().unwrap()));
                        a.wrapping_mul(b)
                    };
                    out[off..off + 8].copy_from_slice(&prod.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::SumAbsDiffBytes => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lhs = state.xmm[index];
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let mut out = [0u8; 16];
                for lane in 0..2 {
                    let base = lane * 8;
                    let sum: u64 = (0..8)
                        .map(|i| u64::from(lhs[base + i].abs_diff(rhs[base + i])))
                        .sum();
                    out[base..base + 8].copy_from_slice(&sum.to_le_bytes());
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::PackedExtend {
                src_width,
                dst_width,
                signed,
            } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lanes = 16 / dst_width;
                let src_bytes = lanes * src_width;
                let src = read(state, insn, src_bytes, false, space.as_deref())?;
                let mut out = [0u8; 16];
                for i in 0..lanes {
                    let raw = lane_at(&src, i * src_width, src_width);
                    let ext = if signed {
                        sign_extend_bits(raw, src_width)
                    } else {
                        raw
                    };
                    out[i * dst_width..(i + 1) * dst_width]
                        .copy_from_slice(&ext.to_le_bytes()[..dst_width]);
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::MoveMask { width } => {
                let dst = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                let src = xmm(insn.op1_register()).ok_or(unsupported)?;
                let bytes = &state.xmm[src];
                let lanes = 16 / width;
                let mut bits = 0u64;
                for i in 0..lanes {
                    let sign_byte = bytes[(i + 1) * width - 1];
                    if sign_byte & 0x80 != 0 {
                        bits |= 1u64 << i;
                    }
                }
                dst.write(&mut state.regs, bits);
                Ok(())
            }
            Self::Shuffle(op) => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let rhs = read(state, insn, 16, true, space.as_deref())?;
                let imm = if insn.op_count() == 3 {
                    insn.immediate8()
                } else {
                    0
                };
                state.xmm[index] = apply_shuffle(state.xmm[index], rhs, op, imm);
                Ok(())
            }
            Self::PackedShift { kind, width } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let count = if insn.op1_kind() == OpKind::Immediate8 {
                    u64::from(insn.immediate8())
                } else {
                    let rhs = read(state, insn, 16, true, space.as_deref())?;
                    low_lane(&rhs, 8)
                };
                state.xmm[index] = apply_packed_shift(state.xmm[index], count, kind, width);
                Ok(())
            }
            Self::ExtractWord => {
                let dst = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
                let src = xmm(insn.op1_register()).ok_or(unsupported)?;
                let lane = (insn.immediate8() as usize) & 7;
                let word =
                    u16::from_le_bytes(state.xmm[src][lane * 2..lane * 2 + 2].try_into().unwrap());
                dst.write(&mut state.regs, u64::from(word));
                Ok(())
            }
            Self::InsertWord => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let lane = (insn.immediate8() as usize) & 7;
                let word = read_insert_word(state, insn, space.as_deref())?;
                state.xmm[index][lane * 2..lane * 2 + 2].copy_from_slice(&word.to_le_bytes());
                Ok(())
            }
            Self::ByteShift { left } => {
                let index = xmm(insn.op0_register()).ok_or(unsupported)?;
                let count = usize::from(insn.immediate8()).min(16);
                let src = state.xmm[index];
                let mut out = [0u8; 16];
                if count < 16 {
                    if left {
                        out[count..].copy_from_slice(&src[..16 - count]);
                    } else {
                        out[..16 - count].copy_from_slice(&src[count..]);
                    }
                }
                state.xmm[index] = out;
                Ok(())
            }
            Self::Ext(op) => op.execute(state, insn, space),
        }
    }
}

pub(super) fn lane_at(bytes: &[u8; 16], offset: usize, width: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf[..width].copy_from_slice(&bytes[offset..offset + width]);
    u64::from_le_bytes(buf)
}

fn execute_half_move(
    state: &mut ScalarState,
    insn: &Instruction,
    op: HalfMoveOp,
    space: Option<&mut GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    match op {
        HalfMoveOp::Hlps => {
            let dst = xmm(insn.op0_register()).ok_or(unsupported)?;
            let src = xmm(insn.op1_register()).ok_or(unsupported)?;
            let hi = state.xmm[src][8..16].to_vec();
            state.xmm[dst][0..8].copy_from_slice(&hi);
        }
        HalfMoveOp::Lhps => {
            let dst = xmm(insn.op0_register()).ok_or(unsupported)?;
            let src = xmm(insn.op1_register()).ok_or(unsupported)?;
            let lo = state.xmm[src][0..8].to_vec();
            state.xmm[dst][8..16].copy_from_slice(&lo);
        }
        HalfMoveOp::LowLoad => {
            let dst = xmm(insn.op0_register()).ok_or(unsupported)?;
            let input = read(state, insn, 8, false, space.as_deref())?;
            state.xmm[dst][0..8].copy_from_slice(&input[0..8]);
        }
        HalfMoveOp::HighLoad => {
            let dst = xmm(insn.op0_register()).ok_or(unsupported)?;
            let input = read(state, insn, 8, false, space.as_deref())?;
            state.xmm[dst][8..16].copy_from_slice(&input[0..8]);
        }
        HalfMoveOp::LowStore => {
            let src = xmm(insn.op1_register()).ok_or(unsupported)?;
            let bytes = state.xmm[src];
            write(state, insn, 8, false, false, &bytes, space)?;
        }
        HalfMoveOp::HighStore => {
            let src = xmm(insn.op1_register()).ok_or(unsupported)?;
            let mut buf = [0u8; 16];
            buf[0..8].copy_from_slice(&state.xmm[src][8..16]);
            write(state, insn, 8, false, false, &buf, space)?;
        }
    }
    Ok(())
}

fn apply_packed_int(lhs: [u8; 16], rhs: [u8; 16], op: PackedIntOp, width: usize) -> [u8; 16] {
    let mut out = [0u8; 16];
    let lanes = 16 / width;
    for i in 0..lanes {
        let off = i * width;
        let a = lane_at(&lhs, off, width);
        let b = lane_at(&rhs, off, width);
        let res = match (op, width) {
            (PackedIntOp::Add, 1) => u64::from((a as u8).wrapping_add(b as u8)),
            (PackedIntOp::Add, 2) => u64::from((a as u16).wrapping_add(b as u16)),
            (PackedIntOp::Add, 4) => u64::from((a as u32).wrapping_add(b as u32)),
            (PackedIntOp::Add, 8) => a.wrapping_add(b),
            (PackedIntOp::Sub, 1) => u64::from((a as u8).wrapping_sub(b as u8)),
            (PackedIntOp::Sub, 2) => u64::from((a as u16).wrapping_sub(b as u16)),
            (PackedIntOp::Sub, 4) => u64::from((a as u32).wrapping_sub(b as u32)),
            (PackedIntOp::Sub, 8) => a.wrapping_sub(b),
            (PackedIntOp::AddSatSigned, 1) => u64::from((a as i8).saturating_add(b as i8) as u8),
            (PackedIntOp::AddSatSigned, 2) => u64::from((a as i16).saturating_add(b as i16) as u16),
            (PackedIntOp::SubSatSigned, 1) => u64::from((a as i8).saturating_sub(b as i8) as u8),
            (PackedIntOp::SubSatSigned, 2) => u64::from((a as i16).saturating_sub(b as i16) as u16),
            (PackedIntOp::AddSatUnsigned, 1) => u64::from((a as u8).saturating_add(b as u8)),
            (PackedIntOp::AddSatUnsigned, 2) => u64::from((a as u16).saturating_add(b as u16)),
            (PackedIntOp::SubSatUnsigned, 1) => u64::from((a as u8).saturating_sub(b as u8)),
            (PackedIntOp::SubSatUnsigned, 2) => u64::from((a as u16).saturating_sub(b as u16)),
            (PackedIntOp::CmpEq, _) => {
                if a == b {
                    u64::MAX
                } else {
                    0
                }
            }
            (PackedIntOp::CmpGt, 1) => {
                if (a as i8) > (b as i8) {
                    u64::MAX
                } else {
                    0
                }
            }
            (PackedIntOp::CmpGt, 2) => {
                if (a as i16) > (b as i16) {
                    u64::MAX
                } else {
                    0
                }
            }
            (PackedIntOp::CmpGt, 4) => {
                if (a as i32) > (b as i32) {
                    u64::MAX
                } else {
                    0
                }
            }
            (PackedIntOp::CmpGt, 8) => {
                if (a as i64) > (b as i64) {
                    u64::MAX
                } else {
                    0
                }
            }
            (PackedIntOp::AverageUnsigned, 1 | 2) => (a + b).div_ceil(2),
            (PackedIntOp::MinSigned, 1) => u64::from((a as i8).min(b as i8) as u8),
            (PackedIntOp::MinSigned, 2) => u64::from((a as i16).min(b as i16) as u16),
            (PackedIntOp::MinSigned, 4) => u64::from((a as i32).min(b as i32) as u32),
            (PackedIntOp::MaxSigned, 1) => u64::from((a as i8).max(b as i8) as u8),
            (PackedIntOp::MaxSigned, 2) => u64::from((a as i16).max(b as i16) as u16),
            (PackedIntOp::MaxSigned, 4) => u64::from((a as i32).max(b as i32) as u32),
            (PackedIntOp::MinUnsigned, 1) => u64::from((a as u8).min(b as u8)),
            (PackedIntOp::MinUnsigned, 2) => u64::from((a as u16).min(b as u16)),
            (PackedIntOp::MinUnsigned, 4) => u64::from((a as u32).min(b as u32)),
            (PackedIntOp::MaxUnsigned, 1) => u64::from((a as u8).max(b as u8)),
            (PackedIntOp::MaxUnsigned, 2) => u64::from((a as u16).max(b as u16)),
            (PackedIntOp::MaxUnsigned, 4) => u64::from((a as u32).max(b as u32)),
            (PackedIntOp::MulLow, 2) => u64::from((a as u16).wrapping_mul(b as u16)),
            (PackedIntOp::MulLow, 4) => u64::from((a as u32).wrapping_mul(b as u32)),
            (PackedIntOp::MulHighSigned, 2) => {
                u64::from((((i32::from(a as i16) * i32::from(b as i16)) >> 16) as i16) as u16)
            }
            (PackedIntOp::MulHighUnsigned, 2) => {
                u64::from(((u32::from(a as u16) * u32::from(b as u16)) >> 16) as u16)
            }
            (PackedIntOp::AbsSigned, 1) => u64::from((b as i8).unsigned_abs()),
            (PackedIntOp::AbsSigned, 2) => u64::from((b as i16).unsigned_abs()),
            (PackedIntOp::AbsSigned, 4) => u64::from((b as i32).unsigned_abs()),
            _ => unreachable!("classified packed integer op"),
        };
        out[off..off + width].copy_from_slice(&res.to_le_bytes()[..width]);
    }
    out
}

fn apply_shuffle(dst: [u8; 16], src: [u8; 16], op: ShuffleOp, imm: u8) -> [u8; 16] {
    let mut out = [0u8; 16];
    match op {
        ShuffleOp::Pshufd => {
            for i in 0..4 {
                let sel = usize::from((imm >> (2 * i)) & 3);
                out[i * 4..i * 4 + 4].copy_from_slice(&src[sel * 4..sel * 4 + 4]);
            }
        }
        ShuffleOp::Pshuflw => {
            for i in 0..4 {
                let sel = usize::from((imm >> (2 * i)) & 3);
                out[i * 2..i * 2 + 2].copy_from_slice(&src[sel * 2..sel * 2 + 2]);
            }
            out[8..16].copy_from_slice(&src[8..16]);
        }
        ShuffleOp::Pshufhw => {
            out[0..8].copy_from_slice(&src[0..8]);
            for i in 0..4 {
                let sel = usize::from((imm >> (2 * i)) & 3);
                out[8 + i * 2..8 + i * 2 + 2].copy_from_slice(&src[8 + sel * 2..8 + sel * 2 + 2]);
            }
        }
        ShuffleOp::Shufps => {
            for i in 0..2 {
                let sel = usize::from((imm >> (2 * i)) & 3);
                out[i * 4..i * 4 + 4].copy_from_slice(&dst[sel * 4..sel * 4 + 4]);
            }
            for i in 2..4 {
                let sel = usize::from((imm >> (2 * i)) & 3);
                out[i * 4..i * 4 + 4].copy_from_slice(&src[sel * 4..sel * 4 + 4]);
            }
        }
        ShuffleOp::Shufpd => {
            let lo = usize::from(imm & 1);
            let hi = usize::from((imm >> 1) & 1);
            out[0..8].copy_from_slice(&dst[lo * 8..lo * 8 + 8]);
            out[8..16].copy_from_slice(&src[hi * 8..hi * 8 + 8]);
        }
        ShuffleOp::Unpack { high, width } => {
            let base = if high { 8 } else { 0 };
            let pairs = 8 / width;
            for i in 0..pairs {
                let src_off = base + i * width;
                let dst_off = i * 2 * width;
                out[dst_off..dst_off + width].copy_from_slice(&dst[src_off..src_off + width]);
                out[dst_off + width..dst_off + 2 * width]
                    .copy_from_slice(&src[src_off..src_off + width]);
            }
        }
    }
    out
}

fn apply_packed_shift(lhs: [u8; 16], count: u64, kind: ShiftKind, width: usize) -> [u8; 16] {
    let mut out = [0u8; 16];
    let lanes = 16 / width;
    let bits = (8 * width) as u64;
    for i in 0..lanes {
        let off = i * width;
        let v = lane_at(&lhs, off, width);
        let res = match (kind, width) {
            (ShiftKind::LeftLogical, _) if count >= bits => 0,
            (ShiftKind::RightLogical, _) if count >= bits => 0,
            (ShiftKind::LeftLogical, 2) => u64::from((v as u16) << count),
            (ShiftKind::LeftLogical, 4) => u64::from((v as u32) << count),
            (ShiftKind::LeftLogical, 8) => v << count,
            (ShiftKind::RightLogical, 2) => u64::from((v as u16) >> count),
            (ShiftKind::RightLogical, 4) => u64::from((v as u32) >> count),
            (ShiftKind::RightLogical, 8) => v >> count,
            (ShiftKind::RightArith, 2) => {
                let s = count.min(15) as u32;
                u64::from(((v as i16) >> s) as u16)
            }
            (ShiftKind::RightArith, 4) => {
                let s = count.min(31) as u32;
                u64::from(((v as i32) >> s) as u32)
            }
            _ => unreachable!("classified packed shift"),
        };
        out[off..off + width].copy_from_slice(&res.to_le_bytes()[..width]);
    }
    out
}

pub(super) fn commit_mxcsr(
    state: &mut ScalarState,
    pre: u16,
    post: u16,
) -> Result<(), ScalarStepError> {
    let masks = (state.mxcsr >> 7) as u16 & 0x3f;
    let flags = if pre & !masks != 0 { pre } else { pre | post };
    state.mxcsr |= u32::from(flags);
    if flags & !masks != 0 {
        return Err(ScalarStepError::SimdException);
    }
    Ok(())
}

fn execute_mxcsr(
    state: &mut ScalarState,
    insn: &Instruction,
    store: bool,
    space: Option<&mut GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let space = space.ok_or(unsupported)?;
    let at = state.address(insn, 0, true)?;
    if store {
        space
            .write(at, &state.mxcsr.to_le_bytes())
            .map_err(ScalarStepError::Write)
    } else {
        let mut buf = [0u8; 4];
        space.read(at, &mut buf).map_err(ScalarStepError::Read)?;
        let value = u32::from_le_bytes(buf);
        if value & !0xffff != 0 {
            return Err(ScalarStepError::GeneralProtection);
        }
        state.mxcsr = value;
        Ok(())
    }
}

fn execute_packed_convert(
    state: &mut ScalarState,
    insn: &Instruction,
    from: u8,
    to: u8,
    count: usize,
    trunc: bool,
    space: Option<&GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let index = xmm(insn.op0_register()).ok_or(unsupported)?;
    let source_width = if from == 1 { 8 } else { 4 };
    let target_width = if to == 1 { 8 } else { 4 };
    let aligned = insn.op1_kind() == OpKind::Memory && count * source_width == 16;
    let source = read(state, insn, count * source_width, aligned, space)?;
    let mxcsr = state.mxcsr;
    let rc = if trunc {
        1
    } else {
        sf::rounding(u16::from(((mxcsr >> 13) & 3) as u8))
    };
    let mut out = [0u8; 16];
    let mut pre = 0u16;
    let mut post = 0u16;
    for lane in 0..count {
        let raw = lane_at(&source, lane * source_width, source_width);
        let mut a = raw;
        if from != 2 {
            if to == 2 {
                if is_denormal(a, source_width) && mxcsr & 0x40 != 0 {
                    a &= if source_width == 4 { 1 << 31 } else { 1 << 63 };
                }
            } else {
                let (converted, de) =
                    input_denormal(mxcsr, a, source_width, !is_nan(a, source_width));
                a = converted;
                pre |= de;
            }
        }
        sf::configure_sse(mxcsr);
        let mut result = sf::sse_convert(a, from, to, rc);
        let flags = sf::flags();
        pre |= flags & 0x07;
        post |= flags & 0x38;
        if to != 2 && mxcsr & 0x8000 != 0 && is_denormal(result, target_width) {
            post |= 0x30;
            result &= if target_width == 4 { 1 << 31 } else { 1 << 63 };
        }
        out[lane * target_width..lane * target_width + target_width]
            .copy_from_slice(&result.to_le_bytes()[..target_width]);
    }
    commit_mxcsr(state, pre, post)?;
    state.xmm[index] = out;
    Ok(())
}

fn execute_convert(
    state: &mut ScalarState,
    insn: &Instruction,
    op: ConvertOp,
    space: Option<&GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    let mxcsr = state.mxcsr;
    let rc_bits = ((mxcsr >> 13) & 3) as u8;
    match op {
        ConvertOp::Ss2Sd | ConvertOp::Sd2Ss => {
            let index = xmm(insn.op0_register()).ok_or(unsupported)?;
            let (from, to, src_w, dst_w) = if matches!(op, ConvertOp::Ss2Sd) {
                (0u8, 1u8, 4usize, 8usize)
            } else {
                (1u8, 0u8, 8usize, 4usize)
            };
            let input = read(state, insn, src_w, false, space)?;
            let raw = low_lane(&input, src_w);
            let (a, de) = input_denormal(mxcsr, raw, src_w, !is_nan(raw, src_w));
            sf::configure_sse(mxcsr);
            let mut result = sf::sse_convert(a, from, to, sf::rounding(u16::from(rc_bits)));
            let mut flags = sf::flags();
            if mxcsr & 0x8000 != 0 && is_denormal(result, dst_w) {
                flags |= 0x30;
                result &= if dst_w == 4 { 1 << 31 } else { 1 << 63 };
            }
            commit_mxcsr(state, de | (flags & 0x07), flags & 0x38)?;
            state.xmm[index][..dst_w].copy_from_slice(&result.to_le_bytes()[..dst_w]);
            Ok(())
        }
        ConvertOp::Si2Ss | ConvertOp::Si2Sd => {
            let index = xmm(insn.op0_register()).ok_or(unsupported)?;
            let src_w = if insn.op1_kind() == OpKind::Memory {
                insn.memory_size().size()
            } else {
                Gpr::decode(insn.op1_register()).ok_or(unsupported)?.width
            };
            let dst_w = if matches!(op, ConvertOp::Si2Ss) { 4 } else { 8 };
            let input = read(state, insn, src_w, false, space)?;
            let raw = low_lane(&input, src_w);
            let (result, post) = if src_w == 4 {
                sf::configure_sse(mxcsr);
                let to = if dst_w == 4 { 0 } else { 1 };
                let res = sf::sse_convert(raw, 2, to, sf::rounding(u16::from(rc_bits)));
                (res, sf::flags())
            } else {
                i64_to_float(raw as i64, dst_w, rc_bits)
            };
            commit_mxcsr(state, 0, post)?;
            state.xmm[index][..dst_w].copy_from_slice(&result.to_le_bytes()[..dst_w]);
            Ok(())
        }
        ConvertOp::Ss2Si { trunc } | ConvertOp::Sd2Si { trunc } => {
            let dst = Gpr::decode(insn.op0_register()).ok_or(unsupported)?;
            if !matches!(dst.width, 4 | 8) {
                return Err(unsupported);
            }
            let src_w = if matches!(op, ConvertOp::Ss2Si { .. }) {
                4
            } else {
                8
            };
            let input = read(state, insn, src_w, false, space)?;
            let mut a = low_lane(&input, src_w);
            // Intel SDM: float-to-int flushes denormals when DAZ=1, never raises DE.
            if is_denormal(a, src_w) && mxcsr & 0x40 != 0 {
                a &= if src_w == 4 { 1 << 31 } else { 1 << 63 };
            }
            let (result, pre, post) = if dst.width == 4 {
                sf::configure_sse(mxcsr);
                let from = if src_w == 4 { 0 } else { 1 };
                let rc = if trunc {
                    1
                } else {
                    sf::rounding(u16::from(rc_bits))
                };
                let res = sf::sse_convert(a, from, 2, rc);
                let flags = sf::flags();
                (res, flags & 0x07, flags & 0x38)
            } else {
                float_to_i64(a, src_w, if trunc { 3 } else { rc_bits })
            };
            commit_mxcsr(state, pre, post)?;
            dst.write(&mut state.regs, result);
            Ok(())
        }
    }
}

fn i64_to_float(value: i64, dst_width: usize, rc_bits: u8) -> (u64, u16) {
    if value == 0 {
        return (0, 0);
    }
    let neg = value < 0;
    let mag = value.unsigned_abs();
    let msb = 63 - mag.leading_zeros();
    let (prec, bias, total_bits): (u32, u32, u32) = if dst_width == 4 {
        (24, 127, 32)
    } else {
        (53, 1023, 64)
    };
    let mut exp = msb;
    let (sig, inexact) = if msb < prec {
        (mag << (prec - 1 - msb), false)
    } else {
        let shift = msb - (prec - 1);
        let mut quot = mag >> shift;
        let rem = mag & ((1u64 << shift) - 1);
        let inexact = rem != 0;
        if inexact {
            let half = 1u64 << (shift - 1);
            let round_up = match rc_bits {
                0 => rem > half || (rem == half && (quot & 1) != 0),
                1 => neg,
                2 => !neg,
                _ => false,
            };
            if round_up {
                quot += 1;
                if quot == (1u64 << prec) {
                    quot >>= 1;
                    exp += 1;
                }
            }
        }
        (quot, inexact)
    };
    let frac_mask = (1u64 << (prec - 1)) - 1;
    let bits = (u64::from(neg) << (total_bits - 1))
        | (u64::from(exp + bias) << (prec - 1))
        | (sig & frac_mask);
    (bits, if inexact { 0x20 } else { 0 })
}

fn float_to_i64(bits: u64, src_width: usize, rc_bits: u8) -> (u64, u16, u16) {
    const INDEFINITE: u64 = i64::MIN as u64;
    if is_nan(bits, src_width) {
        return (INDEFINITE, 1, 0);
    }
    let x = if src_width == 4 {
        f64::from(f32::from_bits(bits as u32))
    } else {
        f64::from_bits(bits)
    };
    if !x.is_finite() {
        return (INDEFINITE, 1, 0);
    }
    let rounded = match rc_bits {
        0 => x.round_ties_even(),
        1 => x.floor(),
        2 => x.ceil(),
        _ => x.trunc(),
    };
    const MIN_F64: f64 = -9223372036854775808.0; // -2^63, exact in f64
    const LIMIT_F64: f64 = 9223372036854775808.0; // +2^63, exact in f64
    if !(MIN_F64..LIMIT_F64).contains(&rounded) {
        return (INDEFINITE, 1, 0);
    }
    let post = if rounded != x { 0x20 } else { 0 };
    (rounded as i64 as u64, 0, post)
}

pub(super) fn is_nan(a: u64, width: usize) -> bool {
    if width == 4 {
        a & 0x7f80_0000 == 0x7f80_0000 && a & 0x7fffff != 0
    } else {
        a & 0x7ff0_0000_0000_0000 == 0x7ff0_0000_0000_0000 && a & 0x000f_ffff_ffff_ffff != 0
    }
}

pub(super) fn is_snan(a: u64, width: usize) -> bool {
    is_nan(a, width) && a & if width == 4 { 1 << 22 } else { 1 << 51 } == 0
}

fn is_denormal(a: u64, width: usize) -> bool {
    if width == 4 {
        a & 0x7f80_0000 == 0 && a & 0x7fffff != 0
    } else {
        a & 0x7ff0_0000_0000_0000 == 0 && a & 0x000f_ffff_ffff_ffff != 0
    }
}

fn input_denormal(mxcsr: u32, mut a: u64, width: usize, report_de: bool) -> (u64, u16) {
    if is_denormal(a, width) {
        if mxcsr & 0x40 != 0 {
            a &= if width == 4 { 1 << 31 } else { 1 << 63 };
        } else if report_de {
            return (a, 2);
        }
    }
    (a, 0)
}

fn compare_floats(a: u64, b: u64, width: usize) -> u8 {
    if is_nan(a, width) || is_nan(b, width) {
        3
    } else if width == 4 {
        let (a, b) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
        if a == b {
            0
        } else if a < b {
            1
        } else {
            2
        }
    } else {
        let (a, b) = (f64::from_bits(a), f64::from_bits(b));
        if a == b {
            0
        } else if a < b {
            1
        } else {
            2
        }
    }
}

/// MMX aliases the physical x87 slots, independent of TOP. Commit the
/// tag and TOP changes only after a possibly faulting load or store.
pub(super) fn execute_mmx(
    state: &mut ScalarState,
    insn: &Instruction,
    space: Option<&mut GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    use iced_x86::Mnemonic as M;
    let m = insn.mnemonic();
    let dest = insn.op0_register();
    let src = insn.op1_register();
    let width = match m {
        M::Movd | M::Punpcklbw | M::Punpcklwd | M::Punpckldq => 4,
        _ => 8,
    };
    let mut rhs = [0u8; 16];
    if src.is_mm() {
        rhs[..8].copy_from_slice(&state.x87_regs[src.number()].significand().to_le_bytes());
    } else if insn.op1_kind() == OpKind::Immediate8 {
        rhs[0] = insn.immediate8();
    } else {
        rhs = read(state, insn, width, false, space.as_deref())?;
    }
    if dest.is_mm() {
        let mut lhs = [0u8; 16];
        lhs[..8].copy_from_slice(&state.x87_regs[dest.number()].significand().to_le_bytes());
        let mut out = [0u8; 16];
        match m {
            M::Movd | M::Movq | M::Movdq2q => out = rhs,
            M::Pmaddubsw => out = simd_isa::madd_bytes(lhs, rhs),
            M::Packuswb => {
                for (byte, &word) in out.iter_mut().zip(
                    lhs[..8]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .chain(rhs[..8].as_chunks::<2>().0.iter()),
                ) {
                    *byte = i16::from_le_bytes(word).clamp(0, 255) as u8;
                }
            }
            M::Punpcklbw
            | M::Punpcklwd
            | M::Punpckldq
            | M::Punpckhbw
            | M::Punpckhwd
            | M::Punpckhdq => {
                let size = match m {
                    M::Punpcklbw | M::Punpckhbw => 1,
                    M::Punpcklwd | M::Punpckhwd => 2,
                    _ => 4,
                };
                let start = width - 4;
                for n in 0..4 {
                    let dst = n + n / size * size;
                    out[dst] = lhs[start + n];
                    out[dst + size] = rhs[start + n];
                }
            }
            _ => {
                let kernel = crate::floating::packed::kernel(m)
                    .ok_or(ScalarStepError::Unsupported(insn.code()))?;
                out = kernel(lhs, rhs);
            }
        }
        state.x87_regs[dest.number()] = crate::X87Register::from_parts(low_lane(&out, 8), 0xffff);
    } else if matches!(m, M::Movd | M::Movq | M::Movq2dq) {
        write(state, insn, width, false, true, &rhs, space)?;
    } else {
        return Err(ScalarStepError::Unsupported(insn.code()));
    }
    state.x87_status &= !(7 << 11);
    state.x87_tag = 0;
    Ok(())
}

pub(super) fn xmm(reg: Register) -> Option<usize> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number())
}

pub(super) fn low_lane(bytes: &[u8; 16], width: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf[..width].copy_from_slice(&bytes[..width]);
    u64::from_le_bytes(buf)
}

fn address(
    state: &ScalarState,
    insn: &Instruction,
    operand: u32,
    aligned: bool,
) -> Result<u64, ScalarStepError> {
    let at = state.address(insn, operand, true)?;
    if aligned && at & 15 != 0 {
        return Err(ScalarStepError::MisalignedSimd(at));
    }
    Ok(at)
}

fn read_insert_word(
    state: &ScalarState,
    insn: &Instruction,
    space: Option<&GuestAddressSpace>,
) -> Result<u16, ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    match insn.op1_kind() {
        OpKind::Memory => {
            let mut bytes = [0u8; 2];
            space
                .ok_or(unsupported)?
                .read(address(state, insn, 1, false)?, &mut bytes)
                .map_err(ScalarStepError::Read)?;
            Ok(u16::from_le_bytes(bytes))
        }
        OpKind::Register => {
            let gpr = Gpr::decode(insn.op1_register()).ok_or(unsupported)?;
            Ok(gpr.read(&state.regs) as u16)
        }
        _ => Err(unsupported),
    }
}

pub(super) fn read(
    state: &ScalarState,
    insn: &Instruction,
    width: usize,
    aligned: bool,
    space: Option<&GuestAddressSpace>,
) -> Result<[u8; 16], ScalarStepError> {
    let mut bytes = [0; 16];
    let unsupported = ScalarStepError::Unsupported(insn.code());
    match insn.op1_kind() {
        OpKind::Memory => space
            .ok_or(unsupported)?
            .read(address(state, insn, 1, aligned)?, &mut bytes[..width])
            .map_err(ScalarStepError::Read)?,
        OpKind::Register => {
            let reg = insn.op1_register();
            if let Some(index) = xmm(reg) {
                bytes[..width].copy_from_slice(&state.xmm[index][..width]);
            } else if let Some(gpr) = Gpr::decode(reg).filter(|reg| reg.width == width) {
                bytes[..width].copy_from_slice(&gpr.read(&state.regs).to_le_bytes()[..width]);
            } else {
                return Err(unsupported);
            }
        }
        _ => return Err(unsupported),
    }
    Ok(bytes)
}

pub(super) fn write(
    state: &mut ScalarState,
    insn: &Instruction,
    width: usize,
    aligned: bool,
    zero_upper: bool,
    bytes: &[u8; 16],
    space: Option<&mut GuestAddressSpace>,
) -> Result<(), ScalarStepError> {
    let unsupported = ScalarStepError::Unsupported(insn.code());
    match insn.op0_kind() {
        OpKind::Memory => space
            .ok_or(unsupported)?
            .write(address(state, insn, 0, aligned)?, &bytes[..width])
            .map_err(ScalarStepError::Write),
        OpKind::Register => {
            let reg = insn.op0_register();
            if let Some(index) = xmm(reg) {
                if zero_upper {
                    state.xmm[index] = *bytes;
                } else {
                    state.xmm[index][..width].copy_from_slice(&bytes[..width]);
                }
            } else if let Some(gpr) = Gpr::decode(reg).filter(|reg| reg.width == width) {
                gpr.write(&mut state.regs, low_lane(bytes, width));
            } else {
                return Err(unsupported);
            }
            Ok(())
        }
        _ => Err(unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::{PAGE_SIZE, Permissions, ScalarStep};

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_uses_physical_x87_slots_and_preserves_other_state() {
        let mut s = ScalarState::new(0x1000);
        s.x87_status = 0x2820;
        s.regs[0] = u64::MAX;
        s.xmm[1] = [0x7f; 16];
        let before = s.clone();
        s.step_scalar(&[0x0f, 0x6e, 0xc0]).unwrap(); // movd mm0,eax
        assert_eq!(
            s.x87_regs[0],
            crate::X87Register::from_parts(0xffff_ffff, 0xffff)
        );
        assert_eq!((s.x87_tag, s.x87_status), (0, 0x20));
        s.step_scalar(&[0xf2, 0x0f, 0xd6, 0xd1]).unwrap(); // movdq2q mm2,xmm1
        s.step_scalar(&[0x0f, 0x38, 0x04, 0xc2]).unwrap(); // pmaddubsw mm0,mm2
        assert_eq!(s.x87_regs[0].significand(), 0x7fff_7fff);
        s.step_scalar(&[0x0f, 0xed, 0xc0]).unwrap(); // paddsw mm0,mm0
        s.step_scalar(&[0x0f, 0x67, 0xc0]).unwrap(); // packuswb mm0,mm0
        assert_eq!(s.x87_regs[0].significand(), 0x0000_ffff_0000_ffff);
        s.step_scalar(&[0x0f, 0x77]).unwrap();
        assert_eq!(s.x87_tag, 0xffff);
        assert_eq!(s.xmm, before.xmm);
        assert_eq!(s.rflags, before.rflags);
    }

    // spec: EXEC-AMD64-62
    #[test]
    fn mmx_transfers_check_the_exact_memory_width_before_committing() {
        let page = PAGE_SIZE as u64;
        let mut mem = GuestAddressSpace::new(1);
        mem.map_zeroed(
            page,
            page,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let mut s = ScalarState::new(0x1000);
        s.regs[0] = page * 2 - 4;
        s.x87_status = 0x3800;
        mem.write(s.regs[0], &[1, 2, 3, 4]).unwrap();
        for code in [0x6f, 0x7f] {
            let before = s.clone();
            let i = super::super::decode(s.rip, &[0x0f, code, 0x00]).unwrap();
            assert!(matches!(
                s.execute(&i, Some(&mut mem)),
                Err(ScalarStepError::Read(_) | ScalarStepError::Write(_))
            ));
            assert_eq!(s, before);
        }
        let i = super::super::decode(s.rip, &[0x0f, 0x60, 0x00]).unwrap(); // punpcklbw mm0,[rax]
        s.execute(&i, Some(&mut mem)).unwrap();
        assert_eq!(s.x87_regs[0].significand(), 0x0400_0300_0200_0100);
        s.step_scalar(&[0x0f, 0x69, 0xc0]).unwrap(); // punpckhwd mm0,mm0
        assert_eq!(s.x87_regs[0].significand(), 0x0400_0400_0300_0300);
    }

    // spec: EXEC-AMD64-21
    #[test]
    fn maskmovdqu_checks_only_selected_bytes_before_writing() {
        let page = PAGE_SIZE as u64;
        let mut space = GuestAddressSpace::new(1);
        space
            .map_zeroed(
                page,
                page,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let insn = iced_x86::Decoder::new(
            64,
            &[0x66, 0x0f, 0xf7, 0xc1],
            iced_x86::DecoderOptions::NONE,
        )
        .decode();
        let mut state = ScalarState::new(0);
        let base = page * 2 - 3;
        state.regs[7] = base;
        state.xmm[0] = [0xab; 16];
        state.xmm[1][..4].copy_from_slice(&[0x80, 0x7f, 0xff, 0x80]);
        let op = Op::decode(insn.code()).unwrap();
        assert!(matches!(
            op.execute(&mut state, &insn, Some(&mut space)),
            Err(ScalarStepError::Write(_))
        ));
        let mut bytes = [0; 3];
        space.read(base, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 3]);
        state.xmm[1][3] = 0;
        Op::decode(insn.code())
            .unwrap()
            .execute(&mut state, &insn, Some(&mut space))
            .unwrap();
        space.read(base, &mut bytes).unwrap();
        assert_eq!(bytes, [0xab, 0, 0xab]);
        assert_eq!(state.regs[7], base);
    }

    // spec: EXEC-AMD64-10
    #[test]
    fn legacy_vector_moves_use_high_xmm_registers_and_require_alignment() {
        let code = 0x1_7000_0000_u64;
        let stack = 0x2_7000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(2);
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(stack, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x44, 0x0f, 0x29, 0x34, 0x24, // movaps [rsp], xmm14
                    0x44, 0x0f, 0x28, 0x3c, 0x24, // movaps xmm15, [rsp]
                    0xf3, 0x44, 0x0f, 0x7e, 0x3c, 0x24, // movq xmm15, [rsp]
                    0x66, 0x4c, 0x0f, 0x7e, 0xf8, // movq rax, xmm15
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut state = ScalarState::new(code);
        state.regs[4] = stack + 1;
        state.xmm[14] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let before = state.clone();
        assert_eq!(
            state.step(&mut space),
            Err(ScalarStepError::MisalignedSimd(stack + 1))
        );
        assert_eq!(state, before);
        let mut bytes = [255; 16];
        space.read(stack, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 16]);

        state.regs[4] = stack;
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!(state.xmm[15], state.xmm[14]);
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!(state.xmm[15][..8], state.xmm[14][..8]);
        assert_eq!(state.xmm[15][8..], [0; 8]);
        assert_eq!(state.step(&mut space), Ok(ScalarStep::Advanced));
        assert_eq!(state.regs[0], 0x0807_0605_0403_0201);
    }

    // spec: EXEC-AMD64-24
    #[test]
    fn horizontal_arithmetic_pairs_each_operand_and_commits_atomically() {
        let mut s = ScalarState::new(0);
        let singles = |values: [f32; 4]| {
            values
                .map(f32::to_le_bytes)
                .as_flattened()
                .try_into()
                .unwrap()
        };
        s.xmm[0] = singles([5., 3., 4., 8.]);
        s.xmm[1] = singles([9., 2., 1., 6.]);
        s.step_scalar(&[0xf2, 0x0f, 0x7d, 0xc1]).unwrap(); // hsubps
        assert_eq!(s.xmm[0], singles([2., -4., 7., -5.]));
        s.step_scalar(&[0xf2, 0x0f, 0x7c, 0xc0]).unwrap(); // haddps, aliased
        assert_eq!(s.xmm[0], singles([-2., 2., -2., 2.]));

        s.xmm[0][..8].copy_from_slice(&1f64.to_le_bytes());
        s.xmm[0][8..].copy_from_slice(&0x3ca0_0000_0000_0000_u64.to_le_bytes());
        s.xmm[1][..8].copy_from_slice(&f64::INFINITY.to_le_bytes());
        s.xmm[1][8..].copy_from_slice(&f64::INFINITY.to_le_bytes());
        s.mxcsr = 0x5f80;
        s.step_scalar(&[0x66, 0x0f, 0x7c, 0xc1]).unwrap(); // haddpd, round up
        assert_eq!(low_lane(&s.xmm[0], 8), 1f64.to_bits() + 1);
        assert_eq!(lane_at(&s.xmm[0], 8, 8), f64::INFINITY.to_bits());
        assert_eq!(s.mxcsr, 0x5fa0);
        s.mxcsr = 0x1f00; // unmask invalid operation in the second pair
        let mut expected = s.clone();
        expected.mxcsr |= 1;
        assert_eq!(
            s.step_scalar(&[0x66, 0x0f, 0x7d, 0xc1]),
            Err(ScalarStepError::SimdException)
        );
        assert_eq!(s, expected);
    }

    // spec: EXEC-AMD64-11 EXEC-CORE-9
    #[test]
    fn scalar_double_rounding_and_unmasked_exception_use_mxcsr() {
        let mut state = ScalarState::new(0x1_7000_0000);
        let add = [0xf2, 0x0f, 0x58, 0xc6]; // addsd xmm0, xmm6
        state.xmm[0] = [0xba; 16];
        state.xmm[0][..8].copy_from_slice(&1f64.to_le_bytes());
        // Positive 2^-53 is exactly half an ulp at 1.0.
        state.xmm[6][..8].copy_from_slice(&0x3ca0_0000_0000_0000_u64.to_le_bytes());
        state.step_scalar(&add).unwrap();
        assert_eq!(low_lane(&state.xmm[0], 8), 1f64.to_bits());
        assert_eq!(state.xmm[0][8..], [0xba; 8]);
        assert_eq!(state.mxcsr, 0x1fa0);

        state.mxcsr = 0x5f80; // round toward +infinity
        state.step_scalar(&add).unwrap();
        assert_eq!(low_lane(&state.xmm[0], 8), 1f64.to_bits() + 1);
        assert_eq!(state.xmm[0][8..], [0xba; 8]);
        assert_eq!(state.mxcsr, 0x5fa0);

        state.mxcsr = 0x1d80; // unmask divide by zero
        let mut expected = state.clone();
        expected.mxcsr |= 4;
        assert_eq!(
            state.step_scalar(&[0xf2, 0x0f, 0x5e, 0xc1]), // divsd xmm0, xmm1 (+0)
            Err(ScalarStepError::SimdException)
        );
        assert_eq!(state, expected);
    }

    // spec: EXEC-AMD64-21
    #[test]
    fn extended_sse_moves_bitwise_scalar_ops_comparisons_and_conversions() {
        let code = 0x1_7000_0000_u64;
        let data = 0x2_7000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(2);
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(data, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x0f, 0x11, 0x01, // movups [rcx], xmm0 (unaligned allowed)
                    0x0f, 0x10, 0x09, // movups xmm1, [rcx]
                    0x0f, 0x57, 0xc9, // xorps xmm1, xmm1
                    0x66, 0x0f, 0x6e, 0xc8, // movd xmm1, eax
                    0xf3, 0x0f, 0x10, 0x01, // movss xmm0, [rcx] (zeroes upper 96)
                    0xf3, 0x0f, 0x58, 0xc1, // addss xmm0, xmm1
                    0xf3, 0x0f, 0x51, 0xc0, // sqrtss xmm0, xmm0
                    0x0f, 0x2e, 0xc1, // ucomiss xmm0, xmm1
                    0xf3, 0x0f, 0x5a, 0xd0, // cvtss2sd xmm2, xmm0
                    0xf2, 0x48, 0x0f, 0x2c, 0xc2, // cvttsd2si rax, xmm2
                    0xf2, 0x48, 0x0f, 0x2a, 0xd8, // cvtsi2sd xmm3, rax
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data + 3; // intentionally unaligned
        s.xmm[0] = [0xaa; 16];
        s.xmm[0][..4].copy_from_slice(&6.0f32.to_le_bytes());
        s.regs[0] = u64::from(3.0f32.to_bits());

        s.step(&mut space).unwrap(); // movups [rcx], xmm0
        s.step(&mut space).unwrap(); // movups xmm1, [rcx]
        assert_eq!(s.xmm[1], s.xmm[0]);
        s.step(&mut space).unwrap(); // xorps xmm1, xmm1
        assert_eq!(s.xmm[1], [0; 16]);
        s.step(&mut space).unwrap(); // movd xmm1, eax (3.0f32)
        assert_eq!(low_lane(&s.xmm[1], 4), u64::from(3.0f32.to_bits()));
        assert_eq!(s.xmm[1][4..], [0; 12]);
        s.step(&mut space).unwrap(); // movss xmm0, [rcx] (6.0f32, zeroes upper 96)
        assert_eq!(low_lane(&s.xmm[0], 4), u64::from(6.0f32.to_bits()));
        assert_eq!(s.xmm[0][4..], [0; 12]);
        s.xmm[0][4..].fill(0x55);
        s.step(&mut space).unwrap(); // addss xmm0, xmm1 -> 9.0f32, preserves upper 96
        assert_eq!(low_lane(&s.xmm[0], 4), u64::from(9.0f32.to_bits()));
        assert_eq!(s.xmm[0][4..], [0x55; 12]);
        s.step(&mut space).unwrap(); // sqrtss xmm0, xmm0 -> 3.0f32
        assert_eq!(low_lane(&s.xmm[0], 4), u64::from(3.0f32.to_bits()));
        s.step(&mut space).unwrap(); // ucomiss xmm0, xmm1 (3.0 == 3.0 -> ZF=1)
        assert_eq!(s.rflags & 0x8d5, 0x40);
        s.xmm[2] = [0x77; 16];
        s.step(&mut space).unwrap(); // cvtss2sd xmm2, xmm0 -> 3.0f64, preserves upper 64
        assert_eq!(low_lane(&s.xmm[2], 8), 3.0f64.to_bits());
        assert_eq!(s.xmm[2][8..], [0x77; 8]);
        s.step(&mut space).unwrap(); // cvttsd2si rax, xmm2 -> 3
        assert_eq!(s.regs[0], 3);
        s.regs[0] = (-1_000_000_000_000_i64) as u64;
        s.step(&mut space).unwrap(); // cvtsi2sd xmm3, rax
        assert_eq!(low_lane(&s.xmm[3], 8), (-1_000_000_000_000.0f64).to_bits());
    }

    // spec: EXEC-AMD64-77
    #[test]
    fn packed_and_scalar_cmpps_family_write_predicate_masks() {
        let code = 0x1_8000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(1);
        space.map_zeroed(code, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x0f, 0xc2, 0xc1, 0x01, // cmpps xmm0, xmm1, 1 (LT)
                    0x66, 0x0f, 0xc2, 0xc1, 0x02, // cmppd xmm0, xmm1, 2 (LE)
                    0xf3, 0x0f, 0xc2, 0xc1, 0x00, // cmpss xmm0, xmm1, 0 (EQ)
                    0xf2, 0x0f, 0xc2, 0xc1, 0x01, // cmpsd xmm0, xmm1, 1 (LT)
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        for (i, v) in [1.0f32, 2.0, 3.0, 4.0].into_iter().enumerate() {
            s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&2.0f32.to_le_bytes());
        }
        s.step(&mut space).unwrap(); // cmpps LT: only lane 0 below 2.0
        assert_eq!(s.xmm[0][0..4], [0xff; 4]);
        assert_eq!(s.xmm[0][4..], [0; 12]);
        assert_eq!(s.mxcsr & 0x3f, 0);

        s.xmm[0][..8].copy_from_slice(&1.0f64.to_le_bytes());
        s.xmm[0][8..].copy_from_slice(&3.0f64.to_le_bytes());
        s.xmm[1][..8].copy_from_slice(&2.0f64.to_le_bytes());
        s.xmm[1][8..].copy_from_slice(&2.0f64.to_le_bytes());
        s.step(&mut space).unwrap(); // cmppd LE: lane 0 only
        assert_eq!(s.xmm[0][..8], [0xff; 8]);
        assert_eq!(s.xmm[0][8..], [0; 8]);

        // Scalar EQ against a quiet NaN: false mask, upper lanes kept, no IE.
        s.xmm[0] = [0xaa; 16];
        s.xmm[0][..4].copy_from_slice(&1.0f32.to_le_bytes());
        s.xmm[1][..4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        s.step(&mut space).unwrap();
        assert_eq!(s.xmm[0][..4], [0; 4]);
        assert_eq!(s.xmm[0][4..], [0xaa; 12]);
        assert_eq!(s.mxcsr & 1, 0);

        // Scalar LT against a quiet NaN is an ordered predicate: IE rises.
        s.xmm[0] = [0xbb; 16];
        s.xmm[0][..8].copy_from_slice(&1.0f64.to_le_bytes());
        s.xmm[1][..8].copy_from_slice(&f64::NAN.to_bits().to_le_bytes());
        s.step(&mut space).unwrap();
        assert_eq!(s.xmm[0][..8], [0; 8]);
        assert_eq!(s.xmm[0][8..], [0xbb; 8]);
        assert_eq!(s.mxcsr & 1, 1);
    }

    // spec: EXEC-AMD64-77, EXEC-AMD64-24
    #[test]
    fn cmpps_unordered_masks_and_unmasked_invalid_preserve_fault_state() {
        for predicate in 0..8 {
            let insn = [0x0f, 0xc2, 0xc1, 0xf8 | predicate]; // cmpps xmm0, xmm1, imm8
            let mut s = ScalarState::new(0x1000);
            s.xmm[1][12..].copy_from_slice(&f32::NAN.to_le_bytes());
            s.step_scalar(&insn).unwrap();
            let unordered = matches!(predicate, 3..=6);
            assert_eq!(s.xmm[0][12..], [if unordered { 0xff } else { 0 }; 4]);
            assert_eq!(s.mxcsr & 1 != 0, matches!(predicate, 1 | 2 | 5 | 6));

            let mut s = ScalarState::new(0x1000);
            s.mxcsr &= !(1 << 7);
            s.xmm[1][12..].copy_from_slice(&0x7f80_0001u32.to_le_bytes()); // signaling NaN
            let before = s.xmm;
            assert_eq!(s.step_scalar(&insn), Err(ScalarStepError::SimdException));
            assert_eq!(s.mxcsr & 1, 1);
            assert_eq!(s.xmm, before);
            assert_eq!(s.rip, 0x1000);
        }
    }

    // spec: EXEC-AMD64-24
    #[test]
    fn pmullw_and_pmulld_keep_only_low_lanes() {
        let code = 0x1_9000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(1);
        space.map_zeroed(code, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x66, 0x0f, 0xd5, 0xc1, // pmullw xmm0, xmm1
                    0x66, 0x0f, 0x38, 0x40, 0xd3, // pmulld xmm2, xmm3
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        for (i, v) in [1000u16, 0xfffd, 0x8000, 0x7fff, 0, 0, 0, 0]
            .into_iter()
            .enumerate()
        {
            s.xmm[0][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [1000u16, 0xfff9, 3, 2, 0, 0, 0, 0].into_iter().enumerate() {
            s.xmm[1][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [0x0001_0000u32, 0xffff_ffff, 12345, 0x8000_0000]
            .into_iter()
            .enumerate()
        {
            s.xmm[2][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            s.xmm[3][i * 4..i * 4 + 4].copy_from_slice(&0x0002_0001u32.to_le_bytes());
        }
        s.step(&mut space).unwrap();
        let expect_w: Vec<u16> = [1000u16, 0xfffd, 0x8000, 0x7fff]
            .into_iter()
            .zip([1000u16, 0xfff9, 3, 2])
            .map(|(a, b)| a.wrapping_mul(b))
            .collect();
        for (i, v) in expect_w.into_iter().enumerate() {
            assert_eq!(
                u16::from_le_bytes(s.xmm[0][i * 2..i * 2 + 2].try_into().unwrap()),
                v
            );
        }
        s.step(&mut space).unwrap();
        for (i, v) in [0x0001_0000u32, 0xffff_ffff, 12345, 0x8000_0000]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                u32::from_le_bytes(s.xmm[2][i * 4..i * 4 + 4].try_into().unwrap()),
                v.wrapping_mul(0x0002_0001)
            );
        }
    }

    // spec: EXEC-AMD64-24
    #[test]
    fn pack_saturates_signed_and_unsigned_in_dst_then_src_order() {
        let code = 0x1_a000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(1);
        space.map_zeroed(code, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x66, 0x0f, 0x67, 0xc1, // packuswb xmm0, xmm1
                    0x66, 0x0f, 0x6b, 0xc1, // packssdw xmm0, xmm1
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        // packuswb: dst words saturate to [0, 255], then src words likewise.
        let dst_w: [i16; 8] = [-5, 0, 12, 255, 256, 1000, -1000, 127];
        let src_w: [i16; 8] = [300, -1, 42, 0, 9999, -9999, 128, 7];
        for (i, v) in dst_w.into_iter().enumerate() {
            s.xmm[0][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in src_w.into_iter().enumerate() {
            s.xmm[1][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        s.step(&mut space).unwrap();
        assert_eq!(
            s.xmm[0],
            [
                0, 0, 12, 255, 255, 255, 0, 127, 255, 0, 42, 0, 255, 0, 128, 7
            ]
        );

        // packssdw: dst dwords saturate to i16 range, then src dwords.
        let dst_d: [i32; 4] = [-40000, 0, 32767, 100000];
        let src_d: [i32; 4] = [40000, -32768, 5, -1];
        for (i, v) in dst_d.into_iter().enumerate() {
            s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in src_d.into_iter().enumerate() {
            s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        s.step(&mut space).unwrap();
        let got: Vec<i16> = s.xmm[0]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect();
        assert_eq!(got, vec![-32768, 0, 32767, 32767, 32767, -32768, 5, -1]);
    }

    // spec: EXEC-AMD64-24
    #[test]
    fn packed_sse2_int_mask_shuffle_shift_and_packed_float_honor_alignment_and_mxcsr() {
        let code = 0x1_7000_0000_u64;
        let data = 0x2_7000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(2);
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(data, page, rw).unwrap();
        space
            .write(
                code,
                &[
                    0x66, 0x0f, 0x74, 0xc1, // pcmpeqb xmm0, xmm1
                    0x66, 0x0f, 0xd7, 0xc0, // pmovmskb eax, xmm0
                    0x66, 0x0f, 0x70, 0xd2, 0x1b, // pshufd xmm2, xmm2, 0x1b (reverse dwords)
                    0x66, 0x0f, 0x73, 0xdb, 0x04, // psrldq xmm3, 4
                    0x66, 0x0f, 0x72, 0xe4, 0x01, // psrad xmm4, 1
                    0x0f, 0x58, 0x29, // addps xmm5, [rcx]
                    0x66, 0x0f, 0x5e, 0xf7, // divpd xmm6, xmm7
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        // CRT strlen pattern: find NUL byte at index 5 in 16-byte chunk.
        s.xmm[0] = *b"hello\0world12345";
        s.xmm[1] = [0; 16];
        s.step(&mut space).unwrap(); // pcmpeqb xmm0, xmm1
        s.step(&mut space).unwrap(); // pmovmskb eax, xmm0
        assert_eq!(s.regs[0], 1 << 5);

        // pshufd reverse 4 dwords
        for i in 0..4u32 {
            s.xmm[2][i as usize * 4..(i as usize + 1) * 4].copy_from_slice(&(i + 1).to_le_bytes());
        }
        s.step(&mut space).unwrap();
        assert_eq!(
            [
                lane_at(&s.xmm[2], 0, 4),
                lane_at(&s.xmm[2], 4, 4),
                lane_at(&s.xmm[2], 8, 4),
                lane_at(&s.xmm[2], 12, 4),
            ],
            [4, 3, 2, 1]
        );

        // psrldq xmm3, 4
        s.xmm[3] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        s.step(&mut space).unwrap();
        assert_eq!(
            s.xmm[3],
            [5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0]
        );

        // psrad xmm4, 1 (arithmetic sign-preserving shift)
        s.xmm[4][0..4].copy_from_slice(&(-4_i32).to_le_bytes());
        s.step(&mut space).unwrap();
        assert_eq!(lane_at(&s.xmm[4], 0, 4) as i32, -2);

        // addps with misaligned memory operand fails without committing.
        s.regs[1] = data + 4;
        let before = s.clone();
        assert_eq!(
            s.step(&mut space),
            Err(ScalarStepError::MisalignedSimd(data + 4))
        );
        assert_eq!(s, before);

        // Aligned addps succeeds across all 4 f32 lanes.
        s.regs[1] = data;
        let mut rhs_ps = [0u8; 16];
        for i in 0..4 {
            s.xmm[5][i * 4..(i + 1) * 4].copy_from_slice(&((i + 1) as f32).to_le_bytes());
            rhs_ps[i * 4..(i + 1) * 4].copy_from_slice(&(10.0f32).to_le_bytes());
        }
        space.write(data, &rhs_ps).unwrap();
        s.step(&mut space).unwrap();
        for i in 0..4 {
            assert_eq!(
                f32::from_bits(lane_at(&s.xmm[5], i * 4, 4) as u32),
                (i + 1) as f32 + 10.0
            );
        }

        // Unmasked divide-by-zero in upper lane of divpd commits MXCSR ZE only, not xmm6 or RIP.
        s.xmm[6][0..8].copy_from_slice(&10.0f64.to_le_bytes());
        s.xmm[6][8..16].copy_from_slice(&20.0f64.to_le_bytes());
        s.xmm[7][0..8].copy_from_slice(&2.0f64.to_le_bytes());
        s.xmm[7][8..16].copy_from_slice(&0.0f64.to_le_bytes());
        s.mxcsr = 0x1d80; // unmask ZE
        let mut expected = s.clone();
        expected.mxcsr |= 4;
        assert_eq!(s.step(&mut space), Err(ScalarStepError::SimdException));
        assert_eq!(s, expected);

        space
            .protect(
                code,
                page,
                Permissions {
                    write: true,
                    execute: false,
                    ..rw
                },
            )
            .unwrap();
        space
            .write(
                code,
                &[
                    0x66, 0x0f, 0xc5, 0xc0, 0x05, // pextrw eax, xmm0, 5
                    0x66, 0x0f, 0xc4, 0xc9, 0x02, // pinsrw xmm1, ecx, 2
                    0x66, 0x0f, 0xea, 0xc2, // pminsw xmm0, xmm2
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();
        s.rip = code;
        s.mxcsr = 0x1f80;
        s.xmm[0] = [0; 16];
        s.xmm[0][10] = 0x34;
        s.xmm[0][11] = 0x12;
        s.step(&mut space).unwrap();
        assert_eq!(s.regs[0], 0x1234);
        s.regs[1] = 0xaabb_ccdd;
        s.xmm[1] = [0xff; 16];
        s.step(&mut space).unwrap();
        assert_eq!(&s.xmm[1][4..6], &[0xdd, 0xcc]);
        s.xmm[0][0..2].copy_from_slice(&(-3_i16).to_le_bytes());
        s.xmm[2][0..2].copy_from_slice(&4_i16.to_le_bytes());
        s.step(&mut space).unwrap();
        assert_eq!(i16::from_le_bytes(s.xmm[0][0..2].try_into().unwrap()), -3);
    }

    // spec: EXEC-AMD64-21 EXEC-AMD64-24
    #[test]
    fn mxcsr_load_store_and_packed_converts_follow_rounding_and_reserved_bits() {
        let code = 0x1_7000_0000_u64;
        let data = 0x2_7000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(2);
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(data, page, rw).unwrap();
        space.write(data, &0x1f80u32.to_le_bytes()).unwrap();
        space
            .write(
                code,
                &[
                    0x0f, 0xae, 0x11, // ldmxcsr [rcx]
                    0x0f, 0xae, 0x19, // stmxcsr [rcx]
                    0x0f, 0x5b, 0xc1, // cvtdq2ps xmm0, xmm1
                    0x66, 0x0f, 0x5b, 0xd3, // cvtps2dq xmm2, xmm3
                    0xf3, 0x0f, 0x5b, 0xe5, // cvttps2dq xmm4, xmm5
                    0xf3, 0x0f, 0xe6, 0xf7, // cvtdq2pd xmm6, xmm7
                    0x0f, 0x5a, 0xc1, // cvtps2pd xmm0, xmm1
                    0x66, 0x0f, 0x5a, 0xd3, // cvtpd2ps xmm2, xmm3
                    0xf2, 0x0f, 0xe6, 0xe5, // cvtpd2dq xmm4, xmm5
                    0x66, 0x0f, 0xe6, 0xf7, // cvttpd2dq xmm6, xmm7
                ],
            )
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data;
        s.mxcsr = 0x1f80;
        s.step(&mut space).unwrap();
        assert_eq!(s.mxcsr, 0x1f80);
        s.mxcsr = 0x1d80;
        s.step(&mut space).unwrap();
        let mut stored = [0u8; 4];
        space.read(data, &mut stored).unwrap();
        assert_eq!(u32::from_le_bytes(stored), 0x1d80);

        space.write(data, &0x0001_1f80u32.to_le_bytes()).unwrap();
        s.rip = code;
        let before = s.clone();
        assert_eq!(s.step(&mut space), Err(ScalarStepError::GeneralProtection));
        assert_eq!(s, before);

        s.rip = code + 6;
        s.mxcsr = 0x1f80;
        for (lane, value) in [1i32, -2, 3, -4].into_iter().enumerate() {
            s.xmm[1][lane * 4..lane * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        s.step(&mut space).unwrap(); // cvtdq2ps
        for (lane, value) in [1.0f32, -2.0, 3.0, -4.0].into_iter().enumerate() {
            assert_eq!(
                f32::from_bits(lane_at(&s.xmm[0], lane * 4, 4) as u32),
                value
            );
        }
        for (lane, value) in [1.25f32, -2.5, 3.75, -4.0].into_iter().enumerate() {
            s.xmm[3][lane * 4..lane * 4 + 4].copy_from_slice(&value.to_le_bytes());
            s.xmm[5][lane * 4..lane * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        s.step(&mut space).unwrap(); // cvtps2dq nearest
        assert_eq!(lane_at(&s.xmm[2], 0, 4) as i32, 1);
        assert_eq!(lane_at(&s.xmm[2], 4, 4) as i32, -2);
        s.step(&mut space).unwrap(); // cvttps2dq
        assert_eq!(lane_at(&s.xmm[4], 0, 4) as i32, 1);
        assert_eq!(lane_at(&s.xmm[4], 4, 4) as i32, -2);

        s.xmm[7][..4].copy_from_slice(&5i32.to_le_bytes());
        s.xmm[7][4..8].copy_from_slice(&(-6i32).to_le_bytes());
        s.step(&mut space).unwrap(); // cvtdq2pd
        assert_eq!(f64::from_bits(lane_at(&s.xmm[6], 0, 8)), 5.0);
        assert_eq!(f64::from_bits(lane_at(&s.xmm[6], 8, 8)), -6.0);

        s.xmm[1][..4].copy_from_slice(&1.5f32.to_le_bytes());
        s.xmm[1][4..8].copy_from_slice(&(-2.5f32).to_le_bytes());
        s.step(&mut space).unwrap(); // cvtps2pd
        assert_eq!(f64::from_bits(lane_at(&s.xmm[0], 0, 8)), 1.5);
        assert_eq!(f64::from_bits(lane_at(&s.xmm[0], 8, 8)), -2.5);

        s.xmm[3][..8].copy_from_slice(&3.5f64.to_le_bytes());
        s.xmm[3][8..].copy_from_slice(&(-4.5f64).to_le_bytes());
        s.step(&mut space).unwrap(); // cvtpd2ps
        assert_eq!(f32::from_bits(lane_at(&s.xmm[2], 0, 4) as u32), 3.5);
        assert_eq!(f32::from_bits(lane_at(&s.xmm[2], 4, 4) as u32), -4.5);
        assert_eq!(&s.xmm[2][8..], &[0; 8]);

        s.xmm[5][..8].copy_from_slice(&1.6f64.to_le_bytes());
        s.xmm[5][8..].copy_from_slice(&(-1.6f64).to_le_bytes());
        s.step(&mut space).unwrap(); // cvtpd2dq
        assert_eq!(lane_at(&s.xmm[4], 0, 4) as i32, 2);
        assert_eq!(lane_at(&s.xmm[4], 4, 4) as i32, -2);
        s.xmm[7][..8].copy_from_slice(&1.6f64.to_le_bytes());
        s.xmm[7][8..].copy_from_slice(&(-1.6f64).to_le_bytes());
        s.step(&mut space).unwrap(); // cvttpd2dq
        assert_eq!(lane_at(&s.xmm[6], 0, 4) as i32, 1);
        assert_eq!(lane_at(&s.xmm[6], 4, 4) as i32, -1);
    }

    #[test]
    fn reciprocal_and_non_temporal_stores() {
        let code = 0x1000u64;
        let data = 0x2000u64;
        let page = PAGE_SIZE as u64;
        let mut space = GuestAddressSpace::new(4);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(data, page, rw).unwrap();
        let bytes: Vec<u8> = [
            // rcpss xmm0, xmm1
            &[0xf3, 0x0f, 0x53, 0xc1][..],
            // rcpps xmm2, xmm1
            &[0x0f, 0x53, 0xd1][..],
            // rsqrtss xmm3, xmm1
            &[0xf3, 0x0f, 0x52, 0xd9][..],
            // rsqrtps xmm4, xmm1
            &[0x0f, 0x52, 0xe1][..],
            // movntps [rcx], xmm1
            &[0x0f, 0x2b, 0x09][..],
            // movntdq [rcx+16], xmm1
            &[0x66, 0x0f, 0xe7, 0x49, 0x10][..],
        ]
        .concat();
        space.write(code, &bytes).unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        s.regs[1] = data;
        for (lane, value) in [4.0f32, 16.0, 0.25, 1.0].into_iter().enumerate() {
            s.xmm[1][lane * 4..lane * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        s.step(&mut space).unwrap(); // rcpss
        assert_eq!(f32::from_bits(lane_at(&s.xmm[0], 0, 4) as u32), 0.25);
        s.step(&mut space).unwrap(); // rcpps
        assert_eq!(f32::from_bits(lane_at(&s.xmm[2], 4, 4) as u32), 0.0625);
        s.step(&mut space).unwrap(); // rsqrtss
        assert_eq!(f32::from_bits(lane_at(&s.xmm[3], 0, 4) as u32), 0.5);
        s.step(&mut space).unwrap(); // rsqrtps
        assert_eq!(f32::from_bits(lane_at(&s.xmm[4], 4, 4) as u32), 0.25);
        s.step(&mut space).unwrap(); // movntps
        s.step(&mut space).unwrap(); // movntdq
        let mut buf = [0u8; 32];
        space.read(data, &mut buf).unwrap();
        assert_eq!(&buf[0..16], &s.xmm[1]);
        assert_eq!(&buf[16..32], &s.xmm[1]);
    }

    // spec: EXEC-AMD64-24
    #[test]
    fn pmuludq_pmuldq_psadbw_and_emms_compute_expected_lanes_and_tag_word() {
        let code = 0x1_c000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(1);
        space.map_zeroed(code, page, rw).unwrap();
        let bytes = [
            &[0x66, 0x0f, 0xf4, 0xc1][..],       // pmuludq xmm0, xmm1
            &[0x66, 0x0f, 0x38, 0x28, 0xd3][..], // pmuldq xmm2, xmm3
            &[0x66, 0x0f, 0xf6, 0xe5][..],       // psadbw xmm4, xmm5
            &[0x0f, 0x77][..],                   // emms
        ]
        .concat();
        space.write(code, &bytes).unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();

        let mut s = ScalarState::new(code);
        // pmuludq: unsigned low dwords of each qword.
        s.xmm[0][0..4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        s.xmm[0][8..12].copy_from_slice(&1000u32.to_le_bytes());
        s.xmm[1][0..4].copy_from_slice(&2u32.to_le_bytes());
        s.xmm[1][8..12].copy_from_slice(&3000u32.to_le_bytes());
        // pmuldq: signed low dwords of each qword.
        s.xmm[2][0..4].copy_from_slice(&(-7i32).to_le_bytes());
        s.xmm[2][8..12].copy_from_slice(&(-100_000i32).to_le_bytes());
        s.xmm[3][0..4].copy_from_slice(&9i32.to_le_bytes());
        s.xmm[3][8..12].copy_from_slice(&(-4i32).to_le_bytes());
        // psadbw: sum of abs diffs per 8-byte half.
        s.xmm[4] = [10, 20, 30, 40, 50, 60, 70, 80, 255, 0, 1, 2, 3, 4, 5, 6];
        s.xmm[5] = [15, 10, 30, 35, 55, 60, 65, 90, 0, 255, 1, 2, 3, 4, 5, 6];
        s.x87_tag = 0x1234;

        s.step(&mut space).unwrap(); // pmuludq
        assert_eq!(
            u64::from_le_bytes(s.xmm[0][0..8].try_into().unwrap()),
            0xffff_ffffu64 * 2
        );
        assert_eq!(
            u64::from_le_bytes(s.xmm[0][8..16].try_into().unwrap()),
            3_000_000
        );

        s.step(&mut space).unwrap(); // pmuldq
        assert_eq!(i64::from_le_bytes(s.xmm[2][0..8].try_into().unwrap()), -63);
        assert_eq!(
            i64::from_le_bytes(s.xmm[2][8..16].try_into().unwrap()),
            400_000
        );

        s.step(&mut space).unwrap(); // psadbw
        assert_eq!(u64::from_le_bytes(s.xmm[4][0..8].try_into().unwrap()), 40);
        assert_eq!(u64::from_le_bytes(s.xmm[4][8..16].try_into().unwrap()), 510);

        s.step(&mut space).unwrap(); // emms
        assert_eq!(s.x87_tag, 0xffff);
    }

    // spec: EXEC-AMD64-79
    #[test]
    fn ssse3_sse41_high_frequency_forms() {
        let mut s = ScalarState::new(0);
        // PSHUFB: control selects bytes; high bit zeroes the lane.
        s.xmm[0] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        s.xmm[1] = [3, 0x80, 1, 0, 15, 14, 0x8f, 2, 4, 5, 6, 7, 8, 9, 10, 11];
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x00, 0xc1]).unwrap(); // pshufb xmm0, xmm1
        assert_eq!(s.xmm[0][0], 3);
        assert_eq!(s.xmm[0][1], 0);
        assert_eq!(s.xmm[0][2], 1);
        assert_eq!(s.xmm[0][3], 0);
        assert_eq!(s.xmm[0][4], 15);
        assert_eq!(s.xmm[0][6], 0);

        // PALIGNR imm8=5: right-shift the 32-byte concatenation by 5.
        s.xmm[0] = [0x10; 16];
        s.xmm[1] = [0x20; 16];
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x05])
            .unwrap();
        assert_eq!(&s.xmm[0][..11], &[0x20; 11]);
        assert_eq!(&s.xmm[0][11..], &[0x10; 5]);

        // PBLENDVB uses XMM0 as the mask.
        s.xmm[0] = [0x80, 0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        s.xmm[2] = [1; 16];
        s.xmm[3] = [9; 16];
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x10, 0xd3]).unwrap(); // pblendvb xmm2, xmm3
        assert_eq!(s.xmm[2][0], 9);
        assert_eq!(s.xmm[2][1], 1);
        assert_eq!(s.xmm[2][2], 9);

        // PTEST: ZF from AND, CF from ANDN.
        s.xmm[4] = [0xff; 16];
        s.xmm[5] = [0; 16];
        s.rflags = 0x8d5;
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x17, 0xe5]).unwrap(); // ptest xmm4, xmm5
        // Zero rhs makes both AND and ANDN empty, so ZF and CF are set.
        assert_eq!(s.rflags & 0x8d5, 0x41);

        // PCMPEQQ
        s.xmm[6] = [0; 16];
        s.xmm[6][0] = 1;
        s.xmm[7] = [0; 16];
        s.xmm[7][0] = 1;
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x29, 0xf7]).unwrap(); // pcmpeqq xmm6, xmm7
        assert_eq!(&s.xmm[6][..8], &[0xff; 8]);
        assert_eq!(&s.xmm[6][8..], &[0xff; 8]);

        // PINSRB / PEXTRD
        s.regs[0] = 0xaa;
        s.xmm[0] = [0; 16];
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x20, 0xc0, 0x03])
            .unwrap(); // pinsrb xmm0, eax, 3
        assert_eq!(s.xmm[0][3], 0xaa);
        s.regs[1] = 0;
        s.xmm[0][4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x16, 0xc1, 0x01])
            .unwrap(); // pextrd ecx, xmm0, 1
        assert_eq!(s.regs[1] as u32, 0x1122_3344);
    }

    // spec: EXEC-AMD64-79
    #[test]
    fn ssse3_sse4_adversarial_sdm_edge_cases() {
        // PMULHRSW: (-32768)*(-32768) yields 0x8000, not saturated 0x7FFF.
        let mut s = ScalarState::new(0);
        s.xmm[0] = [0; 16];
        s.xmm[1] = [0; 16];
        s.xmm[0][0..2].copy_from_slice(&(-32768i16).to_le_bytes());
        s.xmm[1][0..2].copy_from_slice(&(-32768i16).to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x0b, 0xc1]).unwrap(); // pmulhrsw xmm0, xmm1
        assert_eq!(
            i16::from_le_bytes(s.xmm[0][0..2].try_into().unwrap()),
            -32768
        );

        // PTEST asymmetric vectors.
        s.xmm[2] = [0; 16];
        s.xmm[3] = [0xff; 16];
        s.rflags = 0x8d5;
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x17, 0xd3]).unwrap(); // ptest xmm2, xmm3
        assert_eq!(s.rflags & 0x8d5, 0x40); // ZF only (AND empty, ANDN nonempty)
        s.xmm[2] = [0xff; 16];
        s.xmm[3] = [0; 16];
        s.rflags = 0x8d5;
        s.step_scalar(&[0x66, 0x0f, 0x38, 0x17, 0xd3]).unwrap();
        assert_eq!(s.rflags & 0x8d5, 0x41); // ZF|CF

        // SSE4.1 PEXTRW (66 0F 3A 15) to register and memory.
        s.xmm[4] = [0; 16];
        s.xmm[4][2..4].copy_from_slice(&0xa5c3u16.to_le_bytes());
        s.regs[0] = u64::MAX;
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x15, 0xe0, 0x01])
            .unwrap(); // pextrw eax, xmm4, 1
        assert_eq!(s.regs[0], 0xa5c3);

        let code = 0x1_7000_0000_u64;
        let data = 0x2_7000_0000_u64;
        let page = PAGE_SIZE as u64;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut space = GuestAddressSpace::new(2);
        space.map_zeroed(code, page, rw).unwrap();
        space.map_zeroed(data, page, rw).unwrap();
        space
            .write(code, &[0x66, 0x0f, 0x3a, 0x15, 0x3f, 0x03]) // pextrw word [rdi], xmm7, 3
            .unwrap();
        space
            .protect(
                code,
                page,
                Permissions {
                    write: false,
                    execute: true,
                    ..rw
                },
            )
            .unwrap();
        space.write(data, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        s.xmm[7][6..8].copy_from_slice(&0xbeefu16.to_le_bytes());
        s.regs[7] = data;
        s.rip = code;
        s.step(&mut space).unwrap();
        let mut bytes = [0u8; 4];
        space.read(data, &mut bytes).unwrap();
        assert_eq!(bytes, [0xef, 0xbe, 0x33, 0x44]);

        // PCMPESTRI REX.W=1: RAX = 0x1_0000_0000 saturates to max elems (16).
        s = ScalarState::new(0);
        s.xmm[0] = [0x41; 16];
        s.xmm[1] = [0x41; 16];
        s.regs[0] = 0x0000_0001_0000_0000;
        s.regs[2] = 0x0000_0001_0000_0000;
        // pcmpestri xmm0, xmm1, 0x00 (equal any, ubyte) with REX.W
        s.step_scalar(&[0x66, 0x48, 0x0f, 0x3a, 0x61, 0xc1, 0x00])
            .unwrap();
        assert_eq!(s.regs[1] as u32, 0); // first match at index 0

        // Absolute value of i32::MIN / i64::MIN saturates to max.
        s.regs[0] = i32::MIN as u32 as u64;
        s.regs[2] = i32::MIN as u32 as u64;
        s.regs[1] = 0xdead;
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x61, 0xc1, 0x00])
            .unwrap();
        assert_eq!(s.regs[1] as u32, 0);

        s.regs[0] = i64::MIN as u64;
        s.regs[2] = i64::MIN as u64;
        s.regs[1] = 0xdead;
        s.step_scalar(&[0x66, 0x48, 0x0f, 0x3a, 0x61, 0xc1, 0x00])
            .unwrap();
        assert_eq!(s.regs[1] as u32, 0);

        // Equal Ordered with len_a == 0 and len_b < max: all IntRes1 bits set.
        s.xmm[0] = [0; 16];
        s.xmm[1] = [1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        s.regs[0] = 0; // LengthA = 0
        s.regs[2] = 3; // LengthB = 3
        // pcmpestrm xmm0, xmm1, 0x0c (equal ordered, ubyte) → bit mask in xmm0
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x60, 0xc1, 0x0c])
            .unwrap();
        let bits = u16::from_le_bytes(s.xmm[0][0..2].try_into().unwrap());
        // Needle already ended: every j matches (SDM Table 4-4).
        assert_eq!(bits, 0xffff);

        // Equal Ordered substring: a="AB" (len 2) in b="ABC" (len 3) matches at j=0.
        s.xmm[0] = [0; 16];
        s.xmm[1] = [0; 16];
        s.xmm[0][0..2].copy_from_slice(b"AB");
        s.xmm[1][0..3].copy_from_slice(b"ABC");
        s.regs[0] = 2;
        s.regs[2] = 3;
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x60, 0xc1, 0x0c])
            .unwrap();
        let bits = u16::from_le_bytes(s.xmm[0][0..2].try_into().unwrap());
        assert_eq!(bits & 1, 1); // j=0 matches

        // ROUNDSS: imm8 bit2 uses MXCSR.RC; upper lanes preserved; -0.0 / NaN.
        s.xmm[6] = [0xaa; 16];
        s.xmm[6][..4].copy_from_slice(&1.5f32.to_le_bytes());
        s.xmm[7][..4].copy_from_slice(&1.5f32.to_le_bytes());
        s.mxcsr = 0x1f80; // round nearest (default)
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x0a, 0xf7, 0x04])
            .unwrap(); // roundss xmm6, xmm7, 0x04 (use MXCSR)
        assert_eq!(f32::from_le_bytes(s.xmm[6][..4].try_into().unwrap()), 2.0);
        assert_eq!(&s.xmm[6][4..], &[0xaa; 12]);

        s.xmm[6] = [0xbb; 16];
        s.xmm[7][..4].copy_from_slice(&(-0.0f32).to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x0a, 0xf7, 0x03])
            .unwrap(); // truncate
        assert_eq!(
            f32::from_le_bytes(s.xmm[6][..4].try_into().unwrap()).to_bits(),
            (-0.0f32).to_bits()
        );
        assert_eq!(&s.xmm[6][4..], &[0xbb; 12]);

        s.xmm[6] = [0xcc; 16];
        s.xmm[7][..4].copy_from_slice(&f32::NAN.to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x0a, 0xf7, 0x00])
            .unwrap();
        assert!(f32::from_le_bytes(s.xmm[6][..4].try_into().unwrap()).is_nan());
        assert_eq!(&s.xmm[6][4..], &[0xcc; 12]);

        // ROUNDPS/PD/SD smoke with MXCSR override bit.
        s.mxcsr = 0x3f80; // round toward -inf
        s.xmm[0] = [0; 16];
        for (i, v) in [1.5f32, -1.5, 2.5, -2.5].into_iter().enumerate() {
            s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x08, 0xc0, 0x04])
            .unwrap(); // roundps xmm0, xmm0, MXCSR
        assert_eq!(f32::from_le_bytes(s.xmm[0][0..4].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(s.xmm[0][4..8].try_into().unwrap()), -2.0);

        s.xmm[1] = [0; 16];
        s.xmm[1][..8].copy_from_slice(&1.5f64.to_le_bytes());
        s.xmm[1][8..].copy_from_slice(&(-1.5f64).to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x09, 0xc9, 0x04])
            .unwrap(); // roundpd xmm1, xmm1, MXCSR
        assert_eq!(f64::from_le_bytes(s.xmm[1][..8].try_into().unwrap()), 1.0);
        assert_eq!(f64::from_le_bytes(s.xmm[1][8..].try_into().unwrap()), -2.0);

        s.xmm[2] = [0xdd; 16];
        s.xmm[3][..8].copy_from_slice(&1.5f64.to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x0b, 0xd3, 0x04])
            .unwrap(); // roundsd xmm2, xmm3, MXCSR
        assert_eq!(f64::from_le_bytes(s.xmm[2][..8].try_into().unwrap()), 1.0);
        assert_eq!(&s.xmm[2][8..], &[0xdd; 8]);

        // ROUND must leave ±Inf and already-integral large floats unchanged.
        s.mxcsr = 0x1f80;
        s.xmm[4] = [0; 16];
        s.xmm[4][..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
        s.xmm[4][4..8].copy_from_slice(&f32::NEG_INFINITY.to_le_bytes());
        s.xmm[4][8..12].copy_from_slice(&1e10f32.to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x08, 0xe4, 0x00])
            .unwrap(); // roundps xmm4, xmm4, nearest
        assert_eq!(
            f32::from_le_bytes(s.xmm[4][..4].try_into().unwrap()),
            f32::INFINITY
        );
        assert_eq!(
            f32::from_le_bytes(s.xmm[4][4..8].try_into().unwrap()),
            f32::NEG_INFINITY
        );
        assert_eq!(
            f32::from_le_bytes(s.xmm[4][8..12].try_into().unwrap()),
            1e10f32
        );

        s.xmm[5] = [0; 16];
        s.xmm[5][..8].copy_from_slice(&1e20f64.to_le_bytes());
        s.xmm[5][8..].copy_from_slice(&(-1e20f64).to_le_bytes());
        s.step_scalar(&[0x66, 0x0f, 0x3a, 0x09, 0xed, 0x00])
            .unwrap(); // roundpd xmm5, xmm5, nearest
        assert_eq!(f64::from_le_bytes(s.xmm[5][..8].try_into().unwrap()), 1e20);
        assert_eq!(f64::from_le_bytes(s.xmm[5][8..].try_into().unwrap()), -1e20);
    }
}
