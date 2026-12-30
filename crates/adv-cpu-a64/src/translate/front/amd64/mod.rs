//! Decode the bounded AMD64 native console slice.
#![cfg_attr(not(native), allow(dead_code))]
pub(crate) mod block;
use iced_x86::{Code, Decoder, DecoderOptions, Mnemonic, OpKind, Register};

#[derive(Clone, Copy)]
pub(crate) enum RegisterArithmetic {
    Add,
    Add32,
    Adc,
    Adc32,
    Sub,
    Sub32,
    Sbb,
    Sbb32,
    Cmp,
    Cmp32,
}

impl RegisterArithmetic {
    pub(crate) const fn is_dword(self) -> bool {
        matches!(
            self,
            Self::Add32 | Self::Adc32 | Self::Sub32 | Self::Sbb32 | Self::Cmp32
        )
    }

    pub(crate) const fn carry_in(self) -> bool {
        matches!(self, Self::Adc | Self::Adc32 | Self::Sbb | Self::Sbb32)
    }

    pub(crate) const fn writes_destination(self) -> bool {
        !matches!(self, Self::Cmp | Self::Cmp32)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AluSource {
    Register(usize),
    Immediate(u64),
}

#[derive(Clone, Copy)]
pub(crate) enum UnaryOp {
    Inc,
    Dec,
    Not,
    Neg,
}

#[derive(Clone, Copy)]
pub(crate) enum ShiftOp {
    Shl,
    Shr,
    Sar,
    Rol,
    Ror,
}

#[derive(Clone, Copy)]
pub(crate) enum ShiftCount {
    One,
    Immediate(u8),
    Cl,
}

#[derive(Clone, Copy)]
pub(crate) enum ExtendOp {
    Zero8,
    Zero16,
    Sign8,
    Sign16,
    Sign32,
}

#[derive(Clone, Copy)]
pub(crate) enum RegisterLogic {
    Test,
    Xor,
    Test32,
    Xor32,
    Or,
    And,
    And32,
    Or32,
}

impl RegisterLogic {
    pub(crate) const LEAF_COUNT: usize = 6;

    pub(crate) const fn is_dword(self) -> bool {
        matches!(self, Self::Test32 | Self::Xor32 | Self::And32 | Self::Or32)
    }

    /// Cache slot for the generated leaf. AND shares the TEST leaf at each width.
    pub(crate) const fn leaf_slot(self) -> usize {
        match self {
            Self::Test | Self::And => 0,
            Self::Xor => 1,
            Self::Test32 | Self::And32 => 2,
            Self::Xor32 => 3,
            Self::Or => 4,
            Self::Or32 => 5,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PackedLogic {
    Xor,
    And,
    Or,
    AndNot,
}

pub(crate) enum RegisterOperand {
    Lea {
        address: GuestAddress,
        wide: bool,
    },
    Immediate(u64),
    Immediate32(u64),
    Copy32(usize),
    Copy64(usize),
    ZeroExtend8(usize),
    Extend {
        op: ExtendOp,
        source: usize,
        dword: bool,
    },
    Arithmetic(RegisterArithmetic, AluSource),
    Logic(RegisterLogic, AluSource),
    Unary(UnaryOp, bool),
    Shift {
        op: ShiftOp,
        count: ShiftCount,
        dword: bool,
    },
    Multiply {
        source: usize,
        immediate: Option<u64>,
        dword: bool,
    },
    Exchange {
        source: usize,
        dword: bool,
    },
    ByteSwap {
        dword: bool,
    },
    Convert(ConvertOp),
    BitTest {
        set: Option<bool>,
        toggle: bool,
        source: AluSource,
    },
    BitScan {
        source: usize,
        reverse: bool,
    },
    NarrowCopy {
        source: usize,
    },
    SetCondition {
        condition: Condition,
    },
    MoveCondition {
        source: usize,
        condition: Condition,
        dword: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum ConvertOp {
    Cbw,
    Cwde,
    Cdqe,
    Cwd,
    Cdq,
    Cqo,
}

#[derive(Clone, Copy)]
pub(crate) enum FlagOp {
    ClearCarry,
    SetCarry,
    ComplementCarry,
    ClearDirection,
    SetDirection,
}

pub(crate) struct RegisterStep {
    pub dst: usize,
    pub operand: RegisterOperand,
    pub width: u8,
    pub next_rip: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum ConditionFlag {
    Zero,
    Carry,
    Sign,
    Overflow,
    Parity,
}

pub(crate) enum QwordTransfer {
    Read(usize),
    Write(usize),
}

#[derive(Clone, Copy)]
pub(crate) enum Condition {
    Flag {
        flag: ConditionFlag,
        invert: bool,
    },
    /// Above when `invert` is false, and below-or-equal when it is true.
    Above {
        invert: bool,
    },
    /// Less when `invert` is false, and greater-or-equal when it is true.
    Less {
        invert: bool,
    },
    /// Greater when `invert` is false, and less-or-equal when it is true.
    Greater {
        invert: bool,
    },
}

pub(crate) fn condition_from_nibble(nibble: u8) -> Option<Condition> {
    Some(match nibble {
        0x0 => Condition::Flag {
            flag: ConditionFlag::Overflow,
            invert: false,
        },
        0x1 => Condition::Flag {
            flag: ConditionFlag::Overflow,
            invert: true,
        },
        0x2 => Condition::Flag {
            flag: ConditionFlag::Carry,
            invert: false,
        },
        0x3 => Condition::Flag {
            flag: ConditionFlag::Carry,
            invert: true,
        },
        0x4 => Condition::Flag {
            flag: ConditionFlag::Zero,
            invert: false,
        },
        0x5 => Condition::Flag {
            flag: ConditionFlag::Zero,
            invert: true,
        },
        0x6 => Condition::Above { invert: true },
        0x7 => Condition::Above { invert: false },
        0x8 => Condition::Flag {
            flag: ConditionFlag::Sign,
            invert: false,
        },
        0x9 => Condition::Flag {
            flag: ConditionFlag::Sign,
            invert: true,
        },
        0xa => Condition::Flag {
            flag: ConditionFlag::Parity,
            invert: false,
        },
        0xb => Condition::Flag {
            flag: ConditionFlag::Parity,
            invert: true,
        },
        0xc => Condition::Less { invert: false },
        0xd => Condition::Less { invert: true },
        0xe => Condition::Greater { invert: true },
        0xf => Condition::Greater { invert: false },
        _ => return None,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum AddressBase {
    Register(usize),
    Rip(u64),
    Absolute,
}

#[derive(Clone, Copy)]
pub(crate) struct GuestAddress {
    pub base: AddressBase,
    pub index: Option<usize>,
    pub shift: u8,
    pub displacement: i64,
    pub gs: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum MemoryOp {
    Load {
        dst: usize,
    },
    Store {
        src: usize,
    },
    Alu {
        arithmetic: Option<RegisterArithmetic>,
        logic: Option<RegisterLogic>,
        source: AluSource,
        memory_dest: bool,
        reg: usize,
    },
    Unary(UnaryOp),
    Shift {
        op: ShiftOp,
        count: ShiftCount,
    },
    Extend {
        op: ExtendOp,
        dst: usize,
        dword: bool,
    },
    Cmov {
        dst: usize,
        condition: Condition,
        dword: bool,
    },
    Bit {
        set: Option<bool>,
        toggle: bool,
        bit: u64,
        relative: bool,
    },
    StoreImm {
        value: u64,
    },
    SetCondition {
        condition: Condition,
    },
    Exchange {
        reg: usize,
    },
    Multiply {
        dst: usize,
    },
    ImulImmediate {
        dst: usize,
        immediate: u64,
    },
    BitScan {
        dst: usize,
        reverse: bool,
    },
    Jump,
    Call,
    Push,
    Pop,
    Wide {
        kind: WideKind,
    },
    Xadd {
        reg: usize,
    },
    Cmpxchg {
        reg: usize,
    },
    Cmpxchg8b,
}

#[derive(Clone, Copy)]
pub(crate) enum WideKind {
    Mul,
    Imul,
    Div,
    Idiv,
}

#[derive(Clone, Copy)]
pub(crate) enum StringKind {
    Movs,
    Stos,
    Cmps,
    Scas,
    Lods,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StringRepeat {
    Once,
    Rep,
    Repne,
}

#[derive(Clone, Copy)]
pub(crate) struct StringStep {
    pub kind: StringKind,
    pub width: u8,
    pub repeat: StringRepeat,
    pub gs: bool,
    pub next_rip: u64,
}

pub(crate) struct MemoryStep {
    pub address: GuestAddress,
    pub width: u8,
    pub op: MemoryOp,
    pub next_rip: u64,
}

pub(crate) enum DecodedStep {
    Register(RegisterStep),
    Memory(MemoryStep),
    MoveSingle {
        dst: usize,
        source: usize,
        next_rip: u64,
    },
    PackedBitwise {
        operation: PackedLogic,
        dst: usize,
        source: usize,
        next_rip: u64,
    },
    StackQword {
        transfer: QwordTransfer,
        next_rip: u64,
    },
    CallRelative {
        displacement: i64,
        next_rip: u64,
    },
    Return {
        extra: u64,
    },
    CallRegister {
        target: usize,
        next_rip: u64,
    },
    JumpRegister {
        target: usize,
    },
    Leave {
        next_rip: u64,
    },
    PushImmediate {
        value: u64,
        next_rip: u64,
    },
    Flags {
        op: FlagOp,
        next_rip: u64,
    },
    JumpRelative {
        displacement: i64,
        next_rip: u64,
    },
    JumpCondition {
        condition: Condition,
        target: u64,
        next_rip: u64,
    },
    Cpuid,
    Rdtsc,
    Nop {
        next_rip: u64,
    },
    Wide {
        kind: WideKind,
        width: u8,
        source: usize,
        next_rip: u64,
    },
    String(StringStep),
    Xadd {
        dst: usize,
        src: usize,
        width: u8,
        next_rip: u64,
    },
    Cmpxchg {
        dst: usize,
        src: usize,
        width: u8,
        next_rip: u64,
    },
    Scalar,
    PushFlags {
        next_rip: u64,
    },
    PopFlags {
        next_rip: u64,
    },
}

pub(crate) fn decode_step(rip: u64, bytes: &[u8]) -> Option<DecodedStep> {
    let insn = Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE).decode();
    // F3 is the mandatory MOVSS prefix, not a repeat mode for this exact form.
    if insn.code() == Code::Movss_xmm_xmmm32
        && matches!(
            bytes.get(..insn.len())?,
            [0xf3, 0x0f, 0x10, 0xc0..=0xff] | [0xf3, 0x41 | 0x44 | 0x45, 0x0f, 0x10, 0xc0..=0xff]
        )
    {
        return Some(DecodedStep::MoveSingle {
            dst: xmm_index(insn.op0_register())?,
            source: xmm_index(insn.op1_register())?,
            next_rip: insn.next_ip(),
        });
    }
    let packed = match (insn.code(), bytes.get(..insn.len())?) {
        (
            Code::Pxor_xmm_xmmm128,
            [0x66, 0x0f, 0xef, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0xef, 0xc0..=0xff],
        )
        | (
            Code::Xorps_xmm_xmmm128,
            [0x0f, 0x57, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x0f, 0x57, 0xc0..=0xff],
        )
        | (
            Code::Xorpd_xmm_xmmm128,
            [0x66, 0x0f, 0x57, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0x57, 0xc0..=0xff],
        ) => Some(PackedLogic::Xor),
        (
            Code::Pand_xmm_xmmm128,
            [0x66, 0x0f, 0xdb, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0xdb, 0xc0..=0xff],
        )
        | (
            Code::Andps_xmm_xmmm128,
            [0x0f, 0x54, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x0f, 0x54, 0xc0..=0xff],
        )
        | (
            Code::Andpd_xmm_xmmm128,
            [0x66, 0x0f, 0x54, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0x54, 0xc0..=0xff],
        ) => Some(PackedLogic::And),
        (
            Code::Por_xmm_xmmm128,
            [0x66, 0x0f, 0xeb, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0xeb, 0xc0..=0xff],
        )
        | (
            Code::Orps_xmm_xmmm128,
            [0x0f, 0x56, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x0f, 0x56, 0xc0..=0xff],
        )
        | (
            Code::Orpd_xmm_xmmm128,
            [0x66, 0x0f, 0x56, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0x56, 0xc0..=0xff],
        ) => Some(PackedLogic::Or),
        (
            Code::Pandn_xmm_xmmm128,
            [0x66, 0x0f, 0xdf, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0xdf, 0xc0..=0xff],
        )
        | (
            Code::Andnps_xmm_xmmm128,
            [0x0f, 0x55, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x0f, 0x55, 0xc0..=0xff],
        )
        | (
            Code::Andnpd_xmm_xmmm128,
            [0x66, 0x0f, 0x55, 0xc0..=0xff] | [0x66, 0x41 | 0x44 | 0x45, 0x0f, 0x55, 0xc0..=0xff],
        ) => Some(PackedLogic::AndNot),
        _ => None,
    };
    if let Some(operation) = packed {
        return Some(DecodedStep::PackedBitwise {
            operation,
            dst: xmm_index(insn.op0_register())?,
            source: xmm_index(insn.op1_register())?,
            next_rip: insn.next_ip(),
        });
    }
    if let Some(step) = decode_string(&insn, bytes.get(..insn.len()).unwrap_or(&[])) {
        return Some(DecodedStep::String(step));
    }
    if !matches!(insn.segment_prefix(), Register::None | Register::GS)
        || insn.has_lock_prefix()
        || insn.has_rep_prefix()
        || insn.has_repne_prefix()
    {
        return None;
    }
    if insn.len() == 2 {
        match bytes.get(..2) {
            Some([0x0f, 0xa2]) if insn.code() == Code::Cpuid => return Some(DecodedStep::Cpuid),
            Some([0x0f, 0x31]) if insn.code() == Code::Rdtsc => return Some(DecodedStep::Rdtsc),
            _ => {}
        }
    }
    if let Some(step) = decode_narrow_register(&insn, bytes.get(..insn.len()).unwrap_or(&[])) {
        return Some(DecodedStep::Register(step));
    }
    if let Some(step) = decode_narrow_shift(&insn, bytes.get(..insn.len()).unwrap_or(&[])) {
        return Some(DecodedStep::Register(step));
    }
    if let Some(step) = decode_narrow_move(&insn, bytes.get(..insn.len()).unwrap_or(&[])) {
        return Some(DecodedStep::Register(step));
    }
    if let Some(step) = decode_flag_or_stack(&insn, bytes.get(..insn.len()).unwrap_or(&[])) {
        return Some(step);
    }
    if matches!(
        insn.code(),
        Code::Nopw
            | Code::Nopd
            | Code::Nopq
            | Code::Nop_rm16
            | Code::Nop_rm32
            | Code::Nop_rm64
            | Code::Pause
            | Code::Mfence
            | Code::Lfence
            | Code::Sfence
            | Code::Endbr64
            | Code::Endbr32
            | Code::Prefetcht0_m8
            | Code::Prefetcht1_m8
            | Code::Prefetcht2_m8
            | Code::Prefetchw_m8
            | Code::Prefetchnta_m8
    ) {
        return Some(DecodedStep::Nop {
            next_rip: insn.next_ip(),
        });
    }
    if matches!(insn.code(), Code::Lahf | Code::Sahf) && insn.op_count() == 0 {
        return Some(DecodedStep::Scalar);
    }
    if matches!(insn.mnemonic(), Mnemonic::Rcl | Mnemonic::Rcr)
        && insn.op_count() == 2
        && insn.op0_kind() == OpKind::Register
        && matches!(insn.op1_kind(), OpKind::Immediate8 | OpKind::Register)
    {
        return Some(DecodedStep::Scalar);
    }
    if matches!(insn.mnemonic(), Mnemonic::Shld | Mnemonic::Shrd)
        && insn.op_count() == 3
        && insn.op0_kind() == OpKind::Register
        && insn.op1_kind() == OpKind::Register
        && matches!(insn.op2_kind(), OpKind::Immediate8 | OpKind::Register)
    {
        return Some(DecodedStep::Scalar);
    }
    if insn.code() == Code::Pushfq {
        return Some(DecodedStep::PushFlags {
            next_rip: insn.next_ip(),
        });
    }
    if insn.code() == Code::Popfq {
        return Some(DecodedStep::PopFlags {
            next_rip: insn.next_ip(),
        });
    }
    let operand = match insn.code() {
        Code::Lea_r32_m | Code::Lea_r64_m => {
            let wide = insn.code() == Code::Lea_r64_m;
            let dst = if wide {
                gpr_index(insn.op0_register())?
            } else {
                dword_gpr_index(insn.op0_register())?
            };
            let address =
                decode_guest_address(&insn, bytes.get(..insn.len())?, wide, Some(dst), false)?;
            return Some(DecodedStep::Register(RegisterStep {
                dst,
                operand: RegisterOperand::Lea { address, wide },
                width: if wide { 8 } else { 4 },
                next_rip: insn.next_ip(),
            }));
        }
        Code::Mov_r64_imm64 => RegisterOperand::Immediate(insn.immediate64()),
        Code::Mov_r32_imm32
            if matches!(
                bytes.get(..insn.len())?,
                [0xb8..=0xbf, _, _, _, _] | [0x41, 0xb8..=0xbf, _, _, _, _]
            ) =>
        {
            RegisterOperand::Immediate32(u64::from(insn.immediate32()))
        }
        Code::Mov_rm32_r32
            if matches!(
                bytes.get(..insn.len())?,
                [0x89, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x89, 0xc0..=0xff]
            ) =>
        {
            RegisterOperand::Copy32(dword_gpr_index(insn.op1_register())?)
        }
        Code::Movzx_r32_rm8 if canonical_movzx8(bytes.get(..insn.len())?) => {
            RegisterOperand::ZeroExtend8(low_gpr_index(insn.op1_register())?)
        }
        Code::Mov_rm64_r64
            if matches!(
                bytes.get(..insn.len())?,
                [0x48 | 0x49 | 0x4c | 0x4d, 0x89, 0xc0..=0xff]
            ) =>
        {
            let source = insn.op1_register();
            let dest = insn.op0_register();
            let source = if frame_pointer_copy(source, dest) {
                any_gpr64(source)?
            } else {
                gpr_index(source)?
            };
            RegisterOperand::Copy64(source)
        }
        Code::Add_rm32_r32 | Code::Sub_rm32_r32 | Code::Cmp_rm32_r32
            if matches!(
                bytes.get(..insn.len())?,
                [0x01 | 0x29 | 0x39, 0xc0..=0xff]
                    | [0x41 | 0x44 | 0x45, 0x01 | 0x29 | 0x39, 0xc0..=0xff]
            ) =>
        {
            let operation = match insn.code() {
                Code::Add_rm32_r32 => RegisterArithmetic::Add32,
                Code::Sub_rm32_r32 => RegisterArithmetic::Sub32,
                _ => RegisterArithmetic::Cmp32,
            };
            RegisterOperand::Arithmetic(
                operation,
                AluSource::Register(dword_gpr_index(insn.op1_register())?),
            )
        }
        // One REX.W, opcode and register ModRM; no redundant legacy prefixes.
        Code::Add_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register =>
        {
            RegisterOperand::Arithmetic(
                RegisterArithmetic::Add,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Sub_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register =>
        {
            RegisterOperand::Arithmetic(
                RegisterArithmetic::Sub,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Cmp_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register =>
        {
            RegisterOperand::Arithmetic(
                RegisterArithmetic::Cmp,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Adc_rm32_r32 | Code::Sbb_rm32_r32
            if matches!(
                bytes.get(..insn.len())?,
                [0x11 | 0x19, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x11 | 0x19, 0xc0..=0xff]
            ) =>
        {
            let operation = if insn.code() == Code::Adc_rm32_r32 {
                RegisterArithmetic::Adc32
            } else {
                RegisterArithmetic::Sbb32
            };
            RegisterOperand::Arithmetic(
                operation,
                AluSource::Register(dword_gpr_index(insn.op1_register())?),
            )
        }
        Code::Adc_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register =>
        {
            RegisterOperand::Arithmetic(
                RegisterArithmetic::Adc,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Sbb_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register =>
        {
            RegisterOperand::Arithmetic(
                RegisterArithmetic::Sbb,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Test_rm32_r32 | Code::Xor_rm32_r32 | Code::And_rm32_r32 | Code::Or_rm32_r32
            if matches!(
                bytes.get(..insn.len())?,
                [0x85 | 0x31 | 0x21 | 0x09, 0xc0..=0xff]
                    | [0x41 | 0x44 | 0x45, 0x85 | 0x31 | 0x21 | 0x09, 0xc0..=0xff]
            ) =>
        {
            let operation = match insn.code() {
                Code::Test_rm32_r32 => RegisterLogic::Test32,
                Code::Xor_rm32_r32 => RegisterLogic::Xor32,
                Code::And_rm32_r32 => RegisterLogic::And32,
                _ => RegisterLogic::Or32,
            };
            RegisterOperand::Logic(
                operation,
                AluSource::Register(dword_gpr_index(insn.op1_register())?),
            )
        }
        Code::Test_rm64_r64 | Code::Xor_rm64_r64 | Code::And_rm64_r64 | Code::Or_rm64_r64
            if insn.len() == 3
                && insn.op0_kind() == OpKind::Register
                && insn.op1_kind() == OpKind::Register
                && matches!(bytes.first().copied(), Some(0x48 | 0x49 | 0x4c | 0x4d)) =>
        {
            let operation = match insn.code() {
                Code::Test_rm64_r64 => RegisterLogic::Test,
                Code::Xor_rm64_r64 => RegisterLogic::Xor,
                Code::And_rm64_r64 => RegisterLogic::And,
                _ => RegisterLogic::Or,
            };
            RegisterOperand::Logic(
                operation,
                AluSource::Register(gpr_index(insn.op1_register())?),
            )
        }
        Code::Cmovo_r64_rm64
        | Code::Cmovno_r64_rm64
        | Code::Cmovb_r64_rm64
        | Code::Cmovae_r64_rm64
        | Code::Cmove_r64_rm64
        | Code::Cmovne_r64_rm64
        | Code::Cmovbe_r64_rm64
        | Code::Cmova_r64_rm64
        | Code::Cmovs_r64_rm64
        | Code::Cmovns_r64_rm64
        | Code::Cmovp_r64_rm64
        | Code::Cmovnp_r64_rm64
        | Code::Cmovl_r64_rm64
        | Code::Cmovge_r64_rm64
        | Code::Cmovle_r64_rm64
        | Code::Cmovg_r64_rm64
            if insn.len() == 4
                && insn.op1_kind() == OpKind::Register
                && matches!(bytes.first().copied(), Some(0x48 | 0x49 | 0x4c | 0x4d)) =>
        {
            let [_, 0x0f, opcode @ 0x40..=0x4f, _] = bytes.get(..insn.len())? else {
                return None;
            };
            RegisterOperand::MoveCondition {
                source: gpr_index(insn.op1_register())?,
                condition: condition_from_nibble(opcode & 0x0f)?,
                dword: false,
            }
        }
        Code::Cmovo_r32_rm32
        | Code::Cmovno_r32_rm32
        | Code::Cmovb_r32_rm32
        | Code::Cmovae_r32_rm32
        | Code::Cmove_r32_rm32
        | Code::Cmovne_r32_rm32
        | Code::Cmovbe_r32_rm32
        | Code::Cmova_r32_rm32
        | Code::Cmovs_r32_rm32
        | Code::Cmovns_r32_rm32
        | Code::Cmovp_r32_rm32
        | Code::Cmovnp_r32_rm32
        | Code::Cmovl_r32_rm32
        | Code::Cmovge_r32_rm32
        | Code::Cmovle_r32_rm32
        | Code::Cmovg_r32_rm32
            if matches!(
                bytes.get(..insn.len())?,
                [0x0f, 0x40..=0x4f, 0xc0..=0xff]
                    | [0x41 | 0x44 | 0x45, 0x0f, 0x40..=0x4f, 0xc0..=0xff]
            ) =>
        {
            let opcode = bytes[insn.len() - 2];
            RegisterOperand::MoveCondition {
                source: dword_gpr_index(insn.op1_register())?,
                condition: condition_from_nibble(opcode & 0x0f)?,
                dword: true,
            }
        }
        Code::Push_r64 | Code::Pop_r64 => {
            let register = gpr_index(insn.op0_register())?;
            let transfer = match bytes.get(..insn.len())? {
                [0x50..=0x57] | [0x41, 0x50..=0x57] => QwordTransfer::Write(register),
                [0x58..=0x5f] | [0x41, 0x58..=0x5f] => QwordTransfer::Read(register),
                _ => return None,
            };
            return Some(DecodedStep::StackQword {
                transfer,
                next_rip: insn.next_ip(),
            });
        }
        Code::Call_rel32_64 => {
            let [0xe8, a, b, c, d] = bytes.get(..insn.len())? else {
                return None;
            };
            return Some(DecodedStep::CallRelative {
                displacement: i64::from(i32::from_le_bytes([*a, *b, *c, *d])),
                next_rip: insn.next_ip(),
            });
        }
        Code::Retnq if matches!(bytes.get(..insn.len())?, [0xc3]) => {
            return Some(DecodedStep::Return { extra: 0 });
        }
        Code::Retnq_imm16 => {
            let [0xc2, lo, hi] = bytes.get(..insn.len())? else {
                return None;
            };
            return Some(DecodedStep::Return {
                extra: u64::from(u16::from_le_bytes([*lo, *hi])),
            });
        }
        Code::Jmp_rm64 if insn.op0_kind() == OpKind::Register => {
            match bytes.get(..insn.len())? {
                [0xff, 0xe0..=0xe7] | [0x41, 0xff, 0xe0..=0xe7] => {}
                _ => return None,
            }
            return Some(DecodedStep::JumpRegister {
                target: any_gpr64(insn.op0_register())?,
            });
        }
        Code::Call_rm64 if insn.op0_kind() == OpKind::Register => {
            match bytes.get(..insn.len())? {
                [0xff, 0xd0..=0xd7] | [0x41, 0xff, 0xd0..=0xd7] => {}
                _ => return None,
            }
            return Some(DecodedStep::CallRegister {
                target: any_gpr64(insn.op0_register())?,
                next_rip: insn.next_ip(),
            });
        }
        Code::Leaveq if matches!(bytes.get(..insn.len())?, [0xc9]) => {
            return Some(DecodedStep::Leave {
                next_rip: insn.next_ip(),
            });
        }
        Code::Jmp_rel8_64 | Code::Jmp_rel32_64 => {
            let displacement = match bytes.get(..insn.len())? {
                [0xeb, disp] => i64::from(*disp as i8),
                [0xe9, a, b, c, d] => i64::from(i32::from_le_bytes([*a, *b, *c, *d])),
                _ => return None,
            };
            return Some(DecodedStep::JumpRelative {
                displacement,
                next_rip: insn.next_ip(),
            });
        }
        Code::Jo_rel8_64
        | Code::Jno_rel8_64
        | Code::Jb_rel8_64
        | Code::Jae_rel8_64
        | Code::Je_rel8_64
        | Code::Jne_rel8_64
        | Code::Jbe_rel8_64
        | Code::Ja_rel8_64
        | Code::Js_rel8_64
        | Code::Jns_rel8_64
        | Code::Jp_rel8_64
        | Code::Jnp_rel8_64
        | Code::Jl_rel8_64
        | Code::Jge_rel8_64
        | Code::Jle_rel8_64
        | Code::Jg_rel8_64
        | Code::Jo_rel32_64
        | Code::Jno_rel32_64
        | Code::Jb_rel32_64
        | Code::Jae_rel32_64
        | Code::Je_rel32_64
        | Code::Jne_rel32_64
        | Code::Jbe_rel32_64
        | Code::Ja_rel32_64
        | Code::Js_rel32_64
        | Code::Jns_rel32_64
        | Code::Jp_rel32_64
        | Code::Jnp_rel32_64
        | Code::Jl_rel32_64
        | Code::Jge_rel32_64
        | Code::Jle_rel32_64
        | Code::Jg_rel32_64 => {
            let nibble = match bytes.get(..insn.len())? {
                [opcode @ 0x70..=0x7f, _] => opcode & 0x0f,
                [0x0f, opcode @ 0x80..=0x8f, _, _, _, _] => opcode & 0x0f,
                _ => return None,
            };
            return Some(DecodedStep::JumpCondition {
                condition: condition_from_nibble(nibble)?,
                target: insn.near_branch_target(),
                next_rip: insn.next_ip(),
            });
        }
        Code::Seto_rm8
        | Code::Setno_rm8
        | Code::Setb_rm8
        | Code::Setae_rm8
        | Code::Sete_rm8
        | Code::Setne_rm8
        | Code::Setbe_rm8
        | Code::Seta_rm8
        | Code::Sets_rm8
        | Code::Setns_rm8
        | Code::Setp_rm8
        | Code::Setnp_rm8
        | Code::Setl_rm8
        | Code::Setge_rm8
        | Code::Setle_rm8
        | Code::Setg_rm8 => {
            if let Some(condition) = canonical_setcc(bytes.get(..insn.len())?) {
                RegisterOperand::SetCondition { condition }
            } else {
                let step = decode_memory_step(&insn, bytes.get(..insn.len())?)?;
                return Some(DecodedStep::Memory(step));
            }
        }
        _ if let Some(decoded) = decode_register_bit(&insn, bytes.get(..insn.len())?) => decoded,
        _ if let Some(decoded) = decode_register_scan(&insn, bytes.get(..insn.len())?) => decoded,
        _ if let Some(decoded) = decode_register_integer(&insn, bytes.get(..insn.len())?) => {
            decoded
        }
        _ if let Some(step) = decode_wide_register(&insn, bytes.get(..insn.len())?) => {
            return Some(step);
        }
        _ if let Some(step) = decode_xadd_or_cmpxchg(&insn, bytes.get(..insn.len())?) => {
            return Some(step);
        }
        _ if let Some(step) = decode_memory_step(&insn, bytes.get(..insn.len())?) => {
            return Some(DecodedStep::Memory(step));
        }
        _ => return None,
    };
    let dst = match &operand {
        RegisterOperand::SetCondition { .. } => low_gpr_index(insn.op0_register())?,
        RegisterOperand::BitTest { .. } | RegisterOperand::BitScan { .. } => {
            let width = match insn.op0_register() {
                reg if reg.is_gpr16() => 2,
                reg if reg.is_gpr32() => 4,
                _ => 8,
            };
            memory_reg_index(insn.op0_register(), width)?
        }
        RegisterOperand::Shift { .. } if insn.op0_register().is_gpr8() => {
            low_gpr_index(insn.op0_register())?
        }
        RegisterOperand::Shift { .. } if insn.op0_register().is_gpr16() => {
            memory_reg_index(insn.op0_register(), 2)?
        }
        RegisterOperand::Convert(
            ConvertOp::Cbw
            | ConvertOp::Cwde
            | ConvertOp::Cdqe
            | ConvertOp::Cwd
            | ConvertOp::Cdq
            | ConvertOp::Cqo,
        ) => 0,
        RegisterOperand::Copy32(_)
        | RegisterOperand::ZeroExtend8(_)
        | RegisterOperand::Immediate32(_)
        | RegisterOperand::Extend { dword: true, .. }
        | RegisterOperand::Shift { dword: true, .. }
        | RegisterOperand::Multiply { dword: true, .. }
        | RegisterOperand::ByteSwap { dword: true }
        | RegisterOperand::Unary(_, true)
        | RegisterOperand::Exchange { dword: true, .. }
        | RegisterOperand::MoveCondition { dword: true, .. } => {
            dword_gpr_index(insn.op0_register())?
        }
        RegisterOperand::Arithmetic(operation, _) if operation.is_dword() => {
            dword_gpr_index(insn.op0_register())?
        }
        RegisterOperand::Logic(operation, _) if operation.is_dword() => {
            dword_gpr_index(insn.op0_register())?
        }
        RegisterOperand::Arithmetic(
            RegisterArithmetic::Add | RegisterArithmetic::Sub,
            AluSource::Immediate(_),
        ) if insn.op0_register() == Register::RSP => 4,
        RegisterOperand::Copy64(source)
            if frame_pointer_copy_index(*source, insn.op0_register()) =>
        {
            insn.op0_register().number()
        }
        _ => gpr_index(insn.op0_register())?,
    };
    Some(DecodedStep::Register(RegisterStep {
        dst,
        width: match &operand {
            RegisterOperand::Arithmetic(operation, _) if operation.is_dword() => 4,
            RegisterOperand::Logic(operation, _) if operation.is_dword() => 4,
            RegisterOperand::Unary(_, true)
            | RegisterOperand::Shift { dword: true, .. }
            | RegisterOperand::Copy32(_)
            | RegisterOperand::Immediate32(_)
            | RegisterOperand::Extend { dword: true, .. }
            | RegisterOperand::Multiply { dword: true, .. }
            | RegisterOperand::ByteSwap { dword: true }
            | RegisterOperand::Exchange { dword: true, .. }
            | RegisterOperand::MoveCondition { dword: true, .. } => 4,
            RegisterOperand::SetCondition { .. } | RegisterOperand::ZeroExtend8(_) => 8,
            RegisterOperand::BitTest { .. } | RegisterOperand::BitScan { .. } => {
                match insn.op0_register() {
                    reg if reg.is_gpr16() => 2,
                    reg if reg.is_gpr32() => 4,
                    _ => 8,
                }
            }
            RegisterOperand::Shift { .. } if insn.op0_register().is_gpr16() => 2,
            RegisterOperand::Shift { .. } if insn.op0_register().is_gpr8() => 1,
            _ => 8,
        },
        operand,
        next_rip: insn.next_ip(),
    }))
}

fn decode_register_integer(insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    if let Some(operand) = decode_immediate_alu(insn, bytes) {
        return Some(operand);
    }
    if let Some(operand) = decode_unary(insn, bytes) {
        return Some(operand);
    }
    if let Some(operand) = decode_shift(insn, bytes) {
        return Some(operand);
    }
    if let Some(operand) = decode_extend(insn, bytes) {
        return Some(operand);
    }
    if let Some(operand) = decode_multiply(insn, bytes) {
        return Some(operand);
    }
    if let Some(operand) = decode_exchange_or_swap(insn, bytes) {
        return Some(operand);
    }
    match (insn.code(), bytes) {
        (Code::Cbw, [0x66, 0x98]) => Some(RegisterOperand::Convert(ConvertOp::Cbw)),
        (Code::Cwde, [0x98]) => Some(RegisterOperand::Convert(ConvertOp::Cwde)),
        (Code::Cdqe, [0x48, 0x98]) => Some(RegisterOperand::Convert(ConvertOp::Cdqe)),
        (Code::Cwd, [0x66, 0x99]) => Some(RegisterOperand::Convert(ConvertOp::Cwd)),
        (Code::Cdq, [0x99]) => Some(RegisterOperand::Convert(ConvertOp::Cdq)),
        (Code::Cqo, [0x48, 0x99]) => Some(RegisterOperand::Convert(ConvertOp::Cqo)),
        _ => None,
    }
}

fn decode_immediate_alu(insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    let (wide, body) = group_body(bytes)?;
    let (group, imm, imm_len) = match body {
        [0x83, modrm @ 0xc0..=0xff, imm] => (*modrm, i64::from(*imm as i8) as u64, 1),
        [0x81, modrm @ 0xc0..=0xff, a, b, c, d] => {
            (*modrm, u64::from(u32::from_le_bytes([*a, *b, *c, *d])), 4)
        }
        [
            opcode @ (0x05 | 0x0d | 0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0xa9),
            rest @ ..,
        ] if rest.len() == 4 => {
            let imm = u64::from(u32::from_le_bytes(rest.try_into().ok()?));
            let group = match opcode {
                0x05 => 0,
                0x0d => 1,
                0x15 => 2,
                0x1d => 3,
                0x25 => 4,
                0x2d => 5,
                0x35 => 6,
                0x3d => 7,
                _ => 8,
            };
            let imm = if wide {
                i64::from(imm as u32 as i32) as u64
            } else {
                imm
            };
            let rm = immediate_destination(group, wide, insn)?;
            return immediate_group(group, rm as u8, imm, wide, insn);
        }
        [0xf7, modrm @ 0xc0..=0xff, a, b, c, d] if modrm & 0x38 == 0 => {
            let imm = u64::from(u32::from_le_bytes([*a, *b, *c, *d]));
            let imm = if wide {
                i64::from(imm as u32 as i32) as u64
            } else {
                imm
            };
            return immediate_group(8, modrm & 7, imm, wide, insn);
        }
        _ => return None,
    };
    if body.len() != 2 + imm_len {
        return None;
    }
    let imm = if wide && imm_len == 4 {
        i64::from(imm as u32 as i32) as u64
    } else if !wide && imm_len == 1 {
        u64::from(imm as u8 as i8 as i32 as u32)
    } else {
        imm
    };
    immediate_group((group >> 3) & 7, group & 7, imm, wide, insn)
}

fn immediate_group(
    group: u8,
    rm: u8,
    imm: u64,
    wide: bool,
    insn: &iced_x86::Instruction,
) -> Option<RegisterOperand> {
    let dst = immediate_destination(group, wide, insn)?;
    if dst & 7 != usize::from(rm & 7) {
        return None;
    }
    Some(match (group, wide) {
        (0, false) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Add32, AluSource::Immediate(imm))
        }
        (0, true) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Add, AluSource::Immediate(imm))
        }
        (1, false) => RegisterOperand::Logic(RegisterLogic::Or32, AluSource::Immediate(imm)),
        (1, true) => RegisterOperand::Logic(RegisterLogic::Or, AluSource::Immediate(imm)),
        (2, false) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Adc32, AluSource::Immediate(imm))
        }
        (2, true) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Adc, AluSource::Immediate(imm))
        }
        (3, false) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Sbb32, AluSource::Immediate(imm))
        }
        (3, true) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Sbb, AluSource::Immediate(imm))
        }
        (4, false) => RegisterOperand::Logic(RegisterLogic::And32, AluSource::Immediate(imm)),
        (4, true) => RegisterOperand::Logic(RegisterLogic::And, AluSource::Immediate(imm)),
        (5, false) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Sub32, AluSource::Immediate(imm))
        }
        (5, true) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Sub, AluSource::Immediate(imm))
        }
        (6, false) => RegisterOperand::Logic(RegisterLogic::Xor32, AluSource::Immediate(imm)),
        (6, true) => RegisterOperand::Logic(RegisterLogic::Xor, AluSource::Immediate(imm)),
        (7, false) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Cmp32, AluSource::Immediate(imm))
        }
        (7, true) => {
            RegisterOperand::Arithmetic(RegisterArithmetic::Cmp, AluSource::Immediate(imm))
        }
        (8, false) => RegisterOperand::Logic(RegisterLogic::Test32, AluSource::Immediate(imm)),
        (8, true) => RegisterOperand::Logic(RegisterLogic::Test, AluSource::Immediate(imm)),
        _ => return None,
    })
}

fn decode_unary(_insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    let (wide, body) = group_body(bytes)?;
    let op = match body {
        [0xff, modrm] if modrm & 0xf8 == 0xc0 => UnaryOp::Inc,
        [0xff, modrm] if modrm & 0xf8 == 0xc8 => UnaryOp::Dec,
        [0xf7, modrm] if modrm & 0xf8 == 0xd0 => UnaryOp::Not,
        [0xf7, modrm] if modrm & 0xf8 == 0xd8 => UnaryOp::Neg,
        _ => return None,
    };
    Some(RegisterOperand::Unary(op, !wide))
}

fn decode_shift(_insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    // Group 2 uses ModRM.reg as an opcode extension, so REX.R is never required.
    let (wide, body) = group_body(bytes)?;
    let (modrm, count) = match body {
        [0xd1, modrm @ 0xc0..=0xff] => (*modrm, ShiftCount::One),
        [0xc1, modrm @ 0xc0..=0xff, imm] => (*modrm, ShiftCount::Immediate(*imm)),
        [0xd3, modrm @ 0xc0..=0xff] => (*modrm, ShiftCount::Cl),
        _ => return None,
    };
    let op = match (modrm >> 3) & 7 {
        0 => ShiftOp::Rol,
        1 => ShiftOp::Ror,
        4 => ShiftOp::Shl,
        5 => ShiftOp::Shr,
        7 => ShiftOp::Sar,
        _ => return None,
    };
    Some(RegisterOperand::Shift {
        op,
        count,
        dword: !wide,
    })
}

fn decode_extend(insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    let (wide, body) = match bytes {
        [0x48 | 0x49 | 0x4c | 0x4d, rest @ ..] => (true, rest),
        [0x0f, ..] => (false, bytes),
        [0x40 | 0x41 | 0x44 | 0x45, 0x0f, ..] => (false, &bytes[1..]),
        _ => return None,
    };
    if let [0x63, modrm] = body
        && wide
        && *modrm >= 0xc0
        && insn.code() == Code::Movsxd_r64_rm32
    {
        let source = dword_gpr_index(insn.op1_register())?;
        return Some(RegisterOperand::Extend {
            op: ExtendOp::Sign32,
            source,
            dword: false,
        });
    }
    let [0x0f, opcode, modrm] = body else {
        return None;
    };
    if *modrm < 0xc0 {
        return None;
    }
    let op = match *opcode {
        0xb6 => ExtendOp::Zero8,
        0xb7 => ExtendOp::Zero16,
        0xbe => ExtendOp::Sign8,
        0xbf => ExtendOp::Sign16,
        _ => return None,
    };
    // The original MOVZX r32,r8 path keeps its own leaf.
    if !wide && matches!(op, ExtendOp::Zero8) {
        return None;
    }
    if matches!(op, ExtendOp::Zero8 | ExtendOp::Sign8) {
        canonical_byte_source(bytes)?;
    }
    let source = if matches!(op, ExtendOp::Zero16 | ExtendOp::Sign16) {
        word_gpr_index(insn.op1_register())?
    } else {
        low_gpr_index(insn.op1_register())?
    };
    Some(RegisterOperand::Extend {
        op,
        source,
        dword: !wide,
    })
}

fn decode_multiply(insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    let (wide, body) = operand_body(bytes)?;
    match body {
        [0x0f, 0xaf, modrm] if *modrm >= 0xc0 => Some(RegisterOperand::Multiply {
            source: if wide {
                gpr_index(insn.op1_register())?
            } else {
                dword_gpr_index(insn.op1_register())?
            },
            immediate: None,
            dword: !wide,
        }),
        [0x6b, modrm, imm] if *modrm >= 0xc0 => Some(RegisterOperand::Multiply {
            source: if wide {
                gpr_index(insn.op1_register())?
            } else {
                dword_gpr_index(insn.op1_register())?
            },
            immediate: Some(i64::from(*imm as i8) as u64),
            dword: !wide,
        }),
        [0x69, modrm, a, b, c, d] if *modrm >= 0xc0 => {
            let imm = u32::from_le_bytes([*a, *b, *c, *d]);
            Some(RegisterOperand::Multiply {
                source: if wide {
                    gpr_index(insn.op1_register())?
                } else {
                    dword_gpr_index(insn.op1_register())?
                },
                immediate: Some(if wide {
                    i64::from(imm as i32) as u64
                } else {
                    u64::from(imm)
                }),
                dword: !wide,
            })
        }
        _ => None,
    }
}

fn decode_exchange_or_swap(insn: &iced_x86::Instruction, bytes: &[u8]) -> Option<RegisterOperand> {
    if matches!(
        bytes,
        [0x0f, 0xc8..=0xcf] | [0x41, 0x0f, 0xc8..=0xcf] | [0x48 | 0x49, 0x0f, 0xc8..=0xcf]
    ) {
        let wide = matches!(bytes.first(), Some(0x48 | 0x49));
        return Some(RegisterOperand::ByteSwap { dword: !wide });
    }
    let (wide, body) = operand_body(bytes)?;
    match body {
        [0x87, modrm] if *modrm >= 0xc0 => {
            let source = if wide {
                gpr_index(insn.op1_register())?
            } else {
                dword_gpr_index(insn.op1_register())?
            };
            Some(RegisterOperand::Exchange {
                source,
                dword: !wide,
            })
        }
        [0x90..=0x97] if insn.code() != Code::Nopw && insn.code() != Code::Nopd => {
            let source = if wide {
                gpr_index(insn.op1_register())?
            } else {
                dword_gpr_index(insn.op1_register())?
            };
            Some(RegisterOperand::Exchange {
                source,
                dword: !wide,
            })
        }
        _ => None,
    }
}

fn group_body(bytes: &[u8]) -> Option<(bool, &[u8])> {
    match bytes {
        [0x48 | 0x49, rest @ ..] => Some((true, rest)),
        [0x41, rest @ ..] => Some((false, rest)),
        [first, ..] if *first < 0x40 || *first > 0x4f => Some((false, bytes)),
        _ => None,
    }
}

fn operand_body(bytes: &[u8]) -> Option<(bool, &[u8])> {
    match bytes {
        [0x48 | 0x49 | 0x4c | 0x4d, rest @ ..] => Some((true, rest)),
        [0x41 | 0x44 | 0x45, rest @ ..] => Some((false, rest)),
        [first, ..] if *first != 0x40 && (*first < 0x40 || *first > 0x4f) => Some((false, bytes)),
        _ => None,
    }
}

fn canonical_byte_source(bytes: &[u8]) -> Option<()> {
    let modrm = *bytes.last()?;
    let rex = bytes
        .iter()
        .copied()
        .find(|byte| (0x40..=0x4f).contains(byte));
    if rex.is_some_and(|byte| byte & 0x2 != 0) {
        return None;
    }
    match (rex, modrm & 7) {
        (None, 4..=7) => None,                        // AH/CH/DH/BH
        (Some(0x40 | 0x44), 0..=3) => None,           // redundant REX on AL/CL/DL/BL
        (Some(rex), 4..=7) if rex & 0x1 != 0 => None, // SPL or high source with REX.B
        _ => Some(()),
    }
}

fn word_gpr_index(register: Register) -> Option<usize> {
    if !register.is_gpr16() || register == Register::SP {
        return None;
    }
    gpr_index(register.full_register())
}

fn canonical_movzx8(bytes: &[u8]) -> bool {
    match bytes {
        [0x0f, 0xb6, 0xc0..=0xff] | [0x41 | 0x44 | 0x45, 0x0f, 0xb6, 0xc0..=0xff] => true,
        [0x40, 0x0f, 0xb6, modrm @ 0xc0..=0xff] => modrm & 7 >= 5, // BPL/SIL/DIL
        _ => false,
    }
}

fn canonical_setcc(bytes: &[u8]) -> Option<Condition> {
    // Register ModRM /0, with only the REX bit(s) required by the byte register.
    let opcode = match bytes {
        [0x0f, opcode @ 0x90..=0x9f, 0xc0..=0xc7]
        | [0x40, 0x0f, opcode @ 0x90..=0x9f, 0xc4..=0xc7]
        | [0x41, 0x0f, opcode @ 0x90..=0x9f, 0xc0..=0xc7] => *opcode,
        _ => return None,
    };
    condition_from_nibble(opcode & 0x0f)
}

fn low_gpr_index(register: Register) -> Option<usize> {
    if !register.is_gpr8()
        || matches!(
            register,
            Register::AH | Register::CH | Register::DH | Register::BH
        )
    {
        return None;
    }
    gpr_index(register.full_register())
}

fn xmm_index(register: Register) -> Option<usize> {
    (Register::XMM0..=Register::XMM15)
        .contains(&register)
        .then(|| register.number())
}

fn dword_gpr_index(register: Register) -> Option<usize> {
    if !register.is_gpr32() {
        return None;
    }
    gpr_index(register.full_register())
}

fn gpr_index(register: Register) -> Option<usize> {
    (register.is_gpr64() && register != Register::RSP).then(|| register.number())
}

fn any_gpr64(register: Register) -> Option<usize> {
    register.is_gpr64().then(|| register.number())
}

fn frame_pointer_copy(source: Register, dest: Register) -> bool {
    matches!(
        (source, dest),
        (Register::RSP, Register::RBP) | (Register::RBP, Register::RSP)
    )
}

fn frame_pointer_copy_index(source: usize, dest: Register) -> bool {
    (source == 4 && dest == Register::RBP) || (source == 5 && dest == Register::RSP)
}

fn immediate_destination(group: u8, wide: bool, insn: &iced_x86::Instruction) -> Option<usize> {
    if wide && matches!(group, 0 | 5) {
        any_gpr64(insn.op0_register())
    } else if wide {
        gpr_index(insn.op0_register())
    } else {
        dword_gpr_index(insn.op0_register())
    }
}

fn any_gpr32(register: Register) -> Option<usize> {
    register
        .is_gpr32()
        .then(|| register.full_register().number())
}

fn decode_guest_address(
    insn: &iced_x86::Instruction,
    raw: &[u8],
    wide: bool,
    reg: Option<usize>,
    byte_operand: bool,
) -> Option<GuestAddress> {
    if raw.len() != insn.len() || insn.op_count() == 0 {
        return None;
    }
    if !raw.iter().any(|_| true) {
        return None;
    }
    let gs = raw.first() == Some(&0x65);
    let raw = if gs { &raw[1..] } else { raw };
    let body = if raw.first() == Some(&0x66) {
        if insn.memory_size().size() != 2 {
            return None;
        }
        &raw[1..]
    } else if insn.memory_size().size() == 2
        && !matches!(
            insn.code(),
            Code::Movzx_r32_rm16
                | Code::Movzx_r64_rm16
                | Code::Movsx_r32_rm16
                | Code::Movsx_r64_rm16
        )
    {
        return None;
    } else {
        raw
    };
    let rex = match body.first().copied() {
        Some(byte @ 0x40..=0x4f) => Some(byte),
        Some(0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65) => {
            return None;
        }
        _ => None,
    };
    if rex.is_some() && body.get(1).is_some_and(|byte| (0x40..=0x4f).contains(byte)) {
        return None;
    }
    let memory_at = if insn.op0_kind() == OpKind::Memory {
        0
    } else if insn.op_count() > 1 && insn.op1_kind() == OpKind::Memory {
        1
    } else {
        return None;
    };
    let _ = memory_at;
    let rip = insn.is_ip_rel_memory_operand();
    let base = if rip {
        AddressBase::Rip(insn.next_ip())
    } else if insn.memory_base() == Register::None {
        AddressBase::Absolute
    } else {
        AddressBase::Register(any_gpr64(insn.memory_base())?)
    };
    let displacement = if rip {
        insn.ip_rel_memory_address().wrapping_sub(insn.next_ip()) as i64
    } else {
        insn.memory_displacement64() as i64
    };
    let index = match insn.memory_index() {
        Register::None => None,
        index if index.is_gpr64() && index != Register::RSP => Some(index.number()),
        _ => return None,
    };
    let scale = insn.memory_index_scale();
    if !matches!(scale, 1 | 2 | 4 | 8) {
        return None;
    }
    let mut need = 0x40;
    if wide {
        need |= 0x08;
    }
    if reg.is_some_and(|value| value >= 8) {
        need |= 0x04;
    }
    if index.is_some_and(|value| value >= 8) {
        need |= 0x02;
    }
    if let AddressBase::Register(value) = base
        && value >= 8
    {
        need |= 0x01;
    }
    // SPL, BPL, SIL and DIL need a REX prefix even when no REX bit is otherwise set.
    let byte_needs_rex = byte_operand && reg.is_some_and(|value| (4..=7).contains(&value));
    match rex {
        None if need == 0x40 && !byte_needs_rex => {}
        Some(byte) if byte == need && (need != 0x40 || byte_needs_rex) => {}
        _ => return None,
    }
    Some(GuestAddress {
        base,
        index,
        shift: scale.trailing_zeros() as u8,
        displacement,
        gs,
    })
}

fn decode_memory_step(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<MemoryStep> {
    let width = insn.memory_size().size();
    if !matches!(width, 1 | 2 | 4 | 8) {
        return None;
    }
    let wide = width == 8
        || insn.op0_register().is_gpr64()
        || (insn.op_count() > 1 && insn.op1_register().is_gpr64());
    let (op, reg) = match insn.code() {
        Code::Mov_r8_rm8 | Code::Mov_r16_rm16 | Code::Mov_r32_rm32 | Code::Mov_r64_rm64 => {
            let dst = memory_reg_index(insn.op0_register(), width)?;
            (MemoryOp::Load { dst }, Some(dst))
        }
        Code::Mov_rm8_r8
        | Code::Mov_rm16_r16
        | Code::Mov_rm32_r32
        | Code::Mov_rm64_r64
        // MOVNTI differs from MOV only in the cache hint, which has no
        // guest-visible effect beyond the stored bytes.
        | Code::Movnti_m32_r32
        | Code::Movnti_m64_r64 => {
            let src = memory_reg_index(insn.op1_register(), width)?;
            (MemoryOp::Store { src }, Some(src))
        }
        Code::Add_r32_rm32
        | Code::Add_r64_rm64
        | Code::Adc_r32_rm32
        | Code::Adc_r64_rm64
        | Code::Sub_r32_rm32
        | Code::Sub_r64_rm64
        | Code::Sbb_r32_rm32
        | Code::Sbb_r64_rm64
        | Code::Cmp_r32_rm32
        | Code::Cmp_r64_rm64
        | Code::And_r32_rm32
        | Code::And_r64_rm64
        | Code::Or_r32_rm32
        | Code::Or_r64_rm64
        | Code::Xor_r32_rm32
        | Code::Xor_r64_rm64
        | Code::Add_r8_rm8
        | Code::Add_r16_rm16
        | Code::Adc_r8_rm8
        | Code::Adc_r16_rm16
        | Code::Sub_r8_rm8
        | Code::Sub_r16_rm16
        | Code::Sbb_r8_rm8
        | Code::Sbb_r16_rm16
        | Code::Cmp_r8_rm8
        | Code::Cmp_r16_rm16
        | Code::And_r8_rm8
        | Code::And_r16_rm16
        | Code::Or_r8_rm8
        | Code::Or_r16_rm16
        | Code::Xor_r8_rm8
        | Code::Xor_r16_rm16
        | Code::Add_rm8_r8
        | Code::Add_rm16_r16
        | Code::Adc_rm8_r8
        | Code::Adc_rm16_r16
        | Code::Sub_rm8_r8
        | Code::Sub_rm16_r16
        | Code::Sbb_rm8_r8
        | Code::Sbb_rm16_r16
        | Code::Cmp_rm8_r8
        | Code::Cmp_rm16_r16
        | Code::And_rm8_r8
        | Code::And_rm16_r16
        | Code::Or_rm8_r8
        | Code::Or_rm16_r16
        | Code::Xor_rm8_r8
        | Code::Xor_rm16_r16
        | Code::Test_rm8_r8
        | Code::Test_rm16_r16
        | Code::Add_rm32_r32
        | Code::Add_rm64_r64
        | Code::Adc_rm32_r32
        | Code::Adc_rm64_r64
        | Code::Sub_rm32_r32
        | Code::Sub_rm64_r64
        | Code::Sbb_rm32_r32
        | Code::Sbb_rm64_r64
        | Code::Cmp_rm32_r32
        | Code::Cmp_rm64_r64
        | Code::And_rm32_r32
        | Code::And_rm64_r64
        | Code::Or_rm32_r32
        | Code::Or_rm64_r64
        | Code::Xor_rm32_r32
        | Code::Xor_rm64_r64
        | Code::Test_rm32_r32
        | Code::Test_rm64_r64 => {
            let memory_dest = insn.op0_kind() == OpKind::Memory;
            let reg = memory_reg_index(
                if memory_dest {
                    insn.op1_register()
                } else {
                    insn.op0_register()
                },
                width,
            )?;
            let (arithmetic, logic) = memory_alu_kind(insn.code())?;
            (
                MemoryOp::Alu {
                    arithmetic,
                    logic,
                    source: AluSource::Register(reg),
                    memory_dest,
                    reg,
                },
                Some(reg),
            )
        }
        Code::Add_rm32_imm8
        | Code::Add_rm64_imm8
        | Code::Add_rm32_imm32
        | Code::Add_rm64_imm32
        | Code::Or_rm32_imm8
        | Code::Or_rm64_imm8
        | Code::Or_rm32_imm32
        | Code::Or_rm64_imm32
        | Code::Adc_rm32_imm8
        | Code::Adc_rm64_imm8
        | Code::Adc_rm32_imm32
        | Code::Adc_rm64_imm32
        | Code::Sbb_rm32_imm8
        | Code::Sbb_rm64_imm8
        | Code::Sbb_rm32_imm32
        | Code::Sbb_rm64_imm32
        | Code::And_rm32_imm8
        | Code::And_rm64_imm8
        | Code::And_rm32_imm32
        | Code::And_rm64_imm32
        | Code::Sub_rm32_imm8
        | Code::Sub_rm64_imm8
        | Code::Sub_rm32_imm32
        | Code::Sub_rm64_imm32
        | Code::Xor_rm32_imm8
        | Code::Xor_rm64_imm8
        | Code::Xor_rm32_imm32
        | Code::Xor_rm64_imm32
        | Code::Cmp_rm32_imm8
        | Code::Cmp_rm64_imm8
        | Code::Cmp_rm32_imm32
        | Code::Cmp_rm64_imm32
        | Code::Test_rm32_imm32
        | Code::Test_rm64_imm32
        | Code::Add_rm8_imm8
        | Code::Add_rm16_imm8
        | Code::Add_rm16_imm16
        | Code::Or_rm8_imm8
        | Code::Or_rm16_imm8
        | Code::Or_rm16_imm16
        | Code::Adc_rm8_imm8
        | Code::Adc_rm16_imm8
        | Code::Adc_rm16_imm16
        | Code::Sbb_rm8_imm8
        | Code::Sbb_rm16_imm8
        | Code::Sbb_rm16_imm16
        | Code::And_rm8_imm8
        | Code::And_rm16_imm8
        | Code::And_rm16_imm16
        | Code::Sub_rm8_imm8
        | Code::Sub_rm16_imm8
        | Code::Sub_rm16_imm16
        | Code::Xor_rm8_imm8
        | Code::Xor_rm16_imm8
        | Code::Xor_rm16_imm16
        | Code::Cmp_rm8_imm8
        | Code::Cmp_rm16_imm8
        | Code::Cmp_rm16_imm16
        | Code::Test_rm8_imm8
        | Code::Test_rm16_imm16 => {
            if insn.op0_kind() != OpKind::Memory {
                return None;
            }
            let (arithmetic, logic) = memory_alu_kind(insn.code())?;
            let imm = memory_immediate(insn, width)?;
            (
                MemoryOp::Alu {
                    arithmetic,
                    logic,
                    source: AluSource::Immediate(imm),
                    memory_dest: true,
                    reg: 0,
                },
                None,
            )
        }
        Code::Mov_rm8_imm8 | Code::Mov_rm16_imm16 | Code::Mov_rm32_imm32 | Code::Mov_rm64_imm32 => {
            let value = if insn.code() == Code::Mov_rm64_imm32 {
                i64::from(insn.immediate32() as i32) as u64
            } else {
                insn.immediate(1)
            };
            (MemoryOp::StoreImm { value }, None)
        }
        Code::Seto_rm8
        | Code::Setno_rm8
        | Code::Setb_rm8
        | Code::Setae_rm8
        | Code::Sete_rm8
        | Code::Setne_rm8
        | Code::Setbe_rm8
        | Code::Seta_rm8
        | Code::Sets_rm8
        | Code::Setns_rm8
        | Code::Setp_rm8
        | Code::Setnp_rm8
        | Code::Setl_rm8
        | Code::Setge_rm8
        | Code::Setle_rm8
        | Code::Setg_rm8
            if insn.op0_kind() == OpKind::Memory =>
        {
            let nibble = match raw {
                [0x0f, opcode @ 0x90..=0x9f, ..]
                | [0x40..=0x4f, 0x0f, opcode @ 0x90..=0x9f, ..] => opcode & 0x0f,
                _ => return None,
            };
            (
                MemoryOp::SetCondition {
                    condition: condition_from_nibble(nibble)?,
                },
                None,
            )
        }
        Code::Xchg_rm8_r8 | Code::Xchg_rm16_r16 | Code::Xchg_rm32_r32 | Code::Xchg_rm64_r64 => {
            let reg = memory_reg_index(
                if insn.op0_kind() == OpKind::Memory {
                    insn.op1_register()
                } else {
                    insn.op0_register()
                },
                width,
            )?;
            (MemoryOp::Exchange { reg }, Some(reg))
        }
        Code::Imul_r16_rm16 | Code::Imul_r32_rm32 | Code::Imul_r64_rm64
            if insn.op1_kind() == OpKind::Memory =>
        {
            let dst = memory_reg_index(insn.op0_register(), width)?;
            (MemoryOp::Multiply { dst }, Some(dst))
        }
        Code::Imul_r16_rm16_imm8
        | Code::Imul_r32_rm32_imm8
        | Code::Imul_r64_rm64_imm8
        | Code::Imul_r16_rm16_imm16
        | Code::Imul_r32_rm32_imm32
        | Code::Imul_r64_rm64_imm32
            if insn.op1_kind() == OpKind::Memory =>
        {
            let dst = memory_reg_index(insn.op0_register(), width)?;
            (
                MemoryOp::ImulImmediate {
                    dst,
                    immediate: imul_immediate(insn, width)?,
                },
                Some(dst),
            )
        }
        Code::Bsf_r16_rm16
        | Code::Bsf_r32_rm32
        | Code::Bsf_r64_rm64
        | Code::Bsr_r16_rm16
        | Code::Bsr_r32_rm32
        | Code::Bsr_r64_rm64
            if insn.op1_kind() == OpKind::Memory =>
        {
            let dst = memory_reg_index(insn.op0_register(), width)?;
            let reverse = matches!(
                insn.code(),
                Code::Bsr_r16_rm16 | Code::Bsr_r32_rm32 | Code::Bsr_r64_rm64
            );
            (MemoryOp::BitScan { dst, reverse }, Some(dst))
        }
        Code::Jmp_rm64 if insn.op0_kind() == OpKind::Memory => (MemoryOp::Jump, None),
        Code::Call_rm64 if insn.op0_kind() == OpKind::Memory => (MemoryOp::Call, None),
        Code::Push_rm64 if insn.op0_kind() == OpKind::Memory => (MemoryOp::Push, None),
        Code::Pop_rm64 if insn.op0_kind() == OpKind::Memory => (MemoryOp::Pop, None),
        Code::Mul_rm8 | Code::Mul_rm16 | Code::Mul_rm32 | Code::Mul_rm64
            if insn.op0_kind() == OpKind::Memory =>
        {
            (
                MemoryOp::Wide {
                    kind: WideKind::Mul,
                },
                None,
            )
        }
        Code::Imul_rm8 | Code::Imul_rm16 | Code::Imul_rm32 | Code::Imul_rm64
            if insn.op0_kind() == OpKind::Memory =>
        {
            (
                MemoryOp::Wide {
                    kind: WideKind::Imul,
                },
                None,
            )
        }
        Code::Div_rm8 | Code::Div_rm16 | Code::Div_rm32 | Code::Div_rm64
            if insn.op0_kind() == OpKind::Memory =>
        {
            (
                MemoryOp::Wide {
                    kind: WideKind::Div,
                },
                None,
            )
        }
        Code::Idiv_rm8 | Code::Idiv_rm16 | Code::Idiv_rm32 | Code::Idiv_rm64
            if insn.op0_kind() == OpKind::Memory =>
        {
            (
                MemoryOp::Wide {
                    kind: WideKind::Idiv,
                },
                None,
            )
        }
        Code::Xadd_rm8_r8 | Code::Xadd_rm16_r16 | Code::Xadd_rm32_r32 | Code::Xadd_rm64_r64
            if insn.op0_kind() == OpKind::Memory =>
        {
            let reg = memory_reg_index(insn.op1_register(), width)?;
            (MemoryOp::Xadd { reg }, Some(reg))
        }
        Code::Cmpxchg_rm8_r8
        | Code::Cmpxchg_rm16_r16
        | Code::Cmpxchg_rm32_r32
        | Code::Cmpxchg_rm64_r64
            if insn.op0_kind() == OpKind::Memory =>
        {
            let reg = memory_reg_index(insn.op1_register(), width)?;
            (MemoryOp::Cmpxchg { reg }, Some(reg))
        }
        Code::Cmpxchg8b_m64 if insn.op0_kind() == OpKind::Memory => (MemoryOp::Cmpxchg8b, None),
        Code::Inc_rm8 | Code::Inc_rm16 | Code::Inc_rm32 | Code::Inc_rm64 => {
            (MemoryOp::Unary(UnaryOp::Inc), None)
        }
        Code::Dec_rm8 | Code::Dec_rm16 | Code::Dec_rm32 | Code::Dec_rm64 => {
            (MemoryOp::Unary(UnaryOp::Dec), None)
        }
        Code::Not_rm8 | Code::Not_rm16 | Code::Not_rm32 | Code::Not_rm64 => {
            (MemoryOp::Unary(UnaryOp::Not), None)
        }
        Code::Neg_rm8 | Code::Neg_rm16 | Code::Neg_rm32 | Code::Neg_rm64 => {
            (MemoryOp::Unary(UnaryOp::Neg), None)
        }
        _ if let Some(extra) = decode_memory_extra(insn, raw, width) => extra,
        _ => return None,
    };
    if matches!(
        op,
        MemoryOp::Shift { .. } | MemoryOp::Extend { .. } | MemoryOp::Cmov { .. }
    ) && !matches!(width, 1 | 2 | 4 | 8)
    {
        return None;
    }
    // Group encodings use ModRM.reg as an opcode extension, so REX.R is redundant.
    let reg = if matches!(
        op,
        MemoryOp::Unary(_)
            | MemoryOp::Alu {
                source: AluSource::Immediate(_),
                ..
            }
            | MemoryOp::StoreImm { .. }
            | MemoryOp::SetCondition { .. }
            | MemoryOp::Jump
            | MemoryOp::Call
            | MemoryOp::Push
            | MemoryOp::Pop
            | MemoryOp::Wide { .. }
            | MemoryOp::Cmpxchg8b
            | MemoryOp::Shift { .. }
    ) {
        None
    } else {
        reg
    };
    // Near jumps, calls and stack moves are 64-bit without REX.W.
    let wide = wide
        && !matches!(
            op,
            MemoryOp::Jump | MemoryOp::Call | MemoryOp::Push | MemoryOp::Pop | MemoryOp::Cmpxchg8b
        );
    let address = decode_guest_address(insn, raw, wide, reg, width == 1 && reg.is_some())?;
    Some(MemoryStep {
        address,
        width: width as u8,
        op,
        next_rip: insn.next_ip(),
    })
}

fn memory_alu_kind(code: Code) -> Option<(Option<RegisterArithmetic>, Option<RegisterLogic>)> {
    Some(match code {
        Code::Add_r8_rm8
        | Code::Add_rm8_r8
        | Code::Add_rm8_imm8
        | Code::Add_r16_rm16
        | Code::Add_rm16_r16
        | Code::Add_rm16_imm8
        | Code::Add_rm16_imm16
        | Code::Add_r32_rm32
        | Code::Add_rm32_r32
        | Code::Add_rm32_imm8
        | Code::Add_rm32_imm32 => (Some(RegisterArithmetic::Add32), None),
        Code::Add_r64_rm64 | Code::Add_rm64_r64 | Code::Add_rm64_imm8 | Code::Add_rm64_imm32 => {
            (Some(RegisterArithmetic::Add), None)
        }
        Code::Adc_r8_rm8
        | Code::Adc_rm8_r8
        | Code::Adc_rm8_imm8
        | Code::Adc_r16_rm16
        | Code::Adc_rm16_r16
        | Code::Adc_rm16_imm8
        | Code::Adc_rm16_imm16
        | Code::Adc_r32_rm32
        | Code::Adc_rm32_r32
        | Code::Adc_rm32_imm8
        | Code::Adc_rm32_imm32 => (Some(RegisterArithmetic::Adc32), None),
        Code::Adc_r64_rm64 | Code::Adc_rm64_r64 | Code::Adc_rm64_imm8 | Code::Adc_rm64_imm32 => {
            (Some(RegisterArithmetic::Adc), None)
        }
        Code::Sub_r8_rm8
        | Code::Sub_rm8_r8
        | Code::Sub_rm8_imm8
        | Code::Sub_r16_rm16
        | Code::Sub_rm16_r16
        | Code::Sub_rm16_imm8
        | Code::Sub_rm16_imm16
        | Code::Sub_r32_rm32
        | Code::Sub_rm32_r32
        | Code::Sub_rm32_imm8
        | Code::Sub_rm32_imm32 => (Some(RegisterArithmetic::Sub32), None),
        Code::Sub_r64_rm64 | Code::Sub_rm64_r64 | Code::Sub_rm64_imm8 | Code::Sub_rm64_imm32 => {
            (Some(RegisterArithmetic::Sub), None)
        }
        Code::Sbb_r8_rm8
        | Code::Sbb_rm8_r8
        | Code::Sbb_rm8_imm8
        | Code::Sbb_r16_rm16
        | Code::Sbb_rm16_r16
        | Code::Sbb_rm16_imm8
        | Code::Sbb_rm16_imm16
        | Code::Sbb_r32_rm32
        | Code::Sbb_rm32_r32
        | Code::Sbb_rm32_imm8
        | Code::Sbb_rm32_imm32 => (Some(RegisterArithmetic::Sbb32), None),
        Code::Sbb_r64_rm64 | Code::Sbb_rm64_r64 | Code::Sbb_rm64_imm8 | Code::Sbb_rm64_imm32 => {
            (Some(RegisterArithmetic::Sbb), None)
        }
        Code::Cmp_r8_rm8
        | Code::Cmp_rm8_r8
        | Code::Cmp_rm8_imm8
        | Code::Cmp_r16_rm16
        | Code::Cmp_rm16_r16
        | Code::Cmp_rm16_imm8
        | Code::Cmp_rm16_imm16
        | Code::Cmp_r32_rm32
        | Code::Cmp_rm32_r32
        | Code::Cmp_rm32_imm8
        | Code::Cmp_rm32_imm32 => (Some(RegisterArithmetic::Cmp32), None),
        Code::Cmp_r64_rm64 | Code::Cmp_rm64_r64 | Code::Cmp_rm64_imm8 | Code::Cmp_rm64_imm32 => {
            (Some(RegisterArithmetic::Cmp), None)
        }
        Code::And_r8_rm8
        | Code::And_rm8_r8
        | Code::And_rm8_imm8
        | Code::And_r16_rm16
        | Code::And_rm16_r16
        | Code::And_rm16_imm8
        | Code::And_rm16_imm16
        | Code::And_r32_rm32
        | Code::And_rm32_r32
        | Code::And_rm32_imm8
        | Code::And_rm32_imm32 => (None, Some(RegisterLogic::And32)),
        Code::And_r64_rm64 | Code::And_rm64_r64 | Code::And_rm64_imm8 | Code::And_rm64_imm32 => {
            (None, Some(RegisterLogic::And))
        }
        Code::Or_r8_rm8
        | Code::Or_rm8_r8
        | Code::Or_rm8_imm8
        | Code::Or_r16_rm16
        | Code::Or_rm16_r16
        | Code::Or_rm16_imm8
        | Code::Or_rm16_imm16
        | Code::Or_r32_rm32
        | Code::Or_rm32_r32
        | Code::Or_rm32_imm8
        | Code::Or_rm32_imm32 => (None, Some(RegisterLogic::Or32)),
        Code::Or_r64_rm64 | Code::Or_rm64_r64 | Code::Or_rm64_imm8 | Code::Or_rm64_imm32 => {
            (None, Some(RegisterLogic::Or))
        }
        Code::Xor_r8_rm8
        | Code::Xor_rm8_r8
        | Code::Xor_rm8_imm8
        | Code::Xor_r16_rm16
        | Code::Xor_rm16_r16
        | Code::Xor_rm16_imm8
        | Code::Xor_rm16_imm16
        | Code::Xor_r32_rm32
        | Code::Xor_rm32_r32
        | Code::Xor_rm32_imm8
        | Code::Xor_rm32_imm32 => (None, Some(RegisterLogic::Xor32)),
        Code::Xor_r64_rm64 | Code::Xor_rm64_r64 | Code::Xor_rm64_imm8 | Code::Xor_rm64_imm32 => {
            (None, Some(RegisterLogic::Xor))
        }
        Code::Test_rm8_r8
        | Code::Test_rm8_imm8
        | Code::Test_rm16_r16
        | Code::Test_rm16_imm16
        | Code::Test_rm32_r32
        | Code::Test_rm32_imm32 => (None, Some(RegisterLogic::Test32)),
        Code::Test_rm64_r64 | Code::Test_rm64_imm32 => (None, Some(RegisterLogic::Test)),
        _ => return None,
    })
}

fn decode_narrow_register(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<RegisterStep> {
    if raw.len() != insn.len() || insn.op0_kind() != OpKind::Register {
        return None;
    }
    let width = match insn.op0_register() {
        reg if reg.is_gpr8() => 1,
        reg if reg.is_gpr16() => 2,
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if width == 1 && raw.first() == Some(&0x66) {
        return None;
    }
    if insn.op_count() > 1 && insn.op1_kind() == OpKind::Memory {
        return None;
    }
    let dst = memory_reg_index(insn.op0_register(), width)?;
    let operand = if let Some((arithmetic, logic)) = memory_alu_kind(insn.code()) {
        let source = if insn.op_count() > 1 && insn.op1_kind() == OpKind::Register {
            AluSource::Register(memory_reg_index(insn.op1_register(), width)?)
        } else if insn.op_count() > 1 {
            AluSource::Immediate(memory_immediate(insn, width)?)
        } else {
            return None;
        };
        if let Some(operation) = arithmetic {
            RegisterOperand::Arithmetic(operation, source)
        } else {
            RegisterOperand::Logic(logic?, source)
        }
    } else {
        let unary = match insn.mnemonic() {
            iced_x86::Mnemonic::Inc => UnaryOp::Inc,
            iced_x86::Mnemonic::Dec => UnaryOp::Dec,
            iced_x86::Mnemonic::Not => UnaryOp::Not,
            iced_x86::Mnemonic::Neg => UnaryOp::Neg,
            _ => return None,
        };
        RegisterOperand::Unary(unary, true)
    };
    Some(RegisterStep {
        dst,
        operand,
        width: width as u8,
        next_rip: insn.next_ip(),
    })
}

fn memory_reg_index(register: Register, width: usize) -> Option<usize> {
    match width {
        1 => low_gpr_index(register),
        2 if register.is_gpr16() => Some(register.full_register().number()),
        4 => any_gpr32(register),
        8 => any_gpr64(register),
        _ => None,
    }
}

fn decode_memory_extra(
    insn: &iced_x86::Instruction,
    raw: &[u8],
    width: usize,
) -> Option<(MemoryOp, Option<usize>)> {
    use iced_x86::Mnemonic;
    if insn.op0_kind() == OpKind::Memory
        && matches!(
            insn.mnemonic(),
            Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc
        )
        && matches!(width, 2 | 4 | 8)
    {
        let (set, toggle) = match insn.mnemonic() {
            Mnemonic::Bt => (None, false),
            Mnemonic::Bts => (Some(true), false),
            Mnemonic::Btr => (Some(false), false),
            _ => (None, true),
        };
        let (bit, relative) = if insn.op1_kind() == OpKind::Immediate8 {
            (u64::from(insn.immediate8()), false)
        } else if insn.op1_kind() == OpKind::Register {
            (memory_reg_index(insn.op1_register(), width)? as u64, true)
        } else {
            return None;
        };
        return Some((
            MemoryOp::Bit {
                set,
                toggle,
                bit,
                relative,
            },
            relative.then_some(bit as usize),
        ));
    }
    if insn.op0_kind() == OpKind::Memory
        && matches!(
            insn.mnemonic(),
            Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar | Mnemonic::Rol | Mnemonic::Ror
        )
        && matches!(width, 1 | 2 | 4 | 8)
    {
        let op = match insn.mnemonic() {
            Mnemonic::Shl => ShiftOp::Shl,
            Mnemonic::Shr => ShiftOp::Shr,
            Mnemonic::Sar => ShiftOp::Sar,
            Mnemonic::Rol => ShiftOp::Rol,
            _ => ShiftOp::Ror,
        };
        let count = match insn.op1_kind() {
            OpKind::Immediate8 if insn.immediate8() == 1 && insn.code() as u32 != 0 => {
                // D1 encodes count 1; C1 encodes an immediate, including the value 1.
                if matches!(
                    insn.code(),
                    Code::Shl_rm32_imm8
                        | Code::Shl_rm64_imm8
                        | Code::Shr_rm32_imm8
                        | Code::Shr_rm64_imm8
                        | Code::Sar_rm32_imm8
                        | Code::Sar_rm64_imm8
                        | Code::Rol_rm32_imm8
                        | Code::Rol_rm64_imm8
                        | Code::Ror_rm32_imm8
                        | Code::Ror_rm64_imm8
                ) {
                    ShiftCount::Immediate(1)
                } else {
                    ShiftCount::One
                }
            }
            OpKind::Immediate8 => ShiftCount::Immediate(insn.immediate8()),
            OpKind::Register if insn.op1_register() == Register::CL => ShiftCount::Cl,
            _ => return None,
        };
        return Some((MemoryOp::Shift { op, count }, None));
    }
    if matches!(
        insn.code(),
        Code::Movzx_r32_rm8
            | Code::Movzx_r64_rm8
            | Code::Movzx_r32_rm16
            | Code::Movzx_r64_rm16
            | Code::Movsx_r32_rm8
            | Code::Movsx_r64_rm8
            | Code::Movsx_r32_rm16
            | Code::Movsx_r64_rm16
            | Code::Movsxd_r64_rm32
    ) {
        let dword = insn.op0_register().is_gpr32();
        let dst = if dword {
            dword_gpr_index(insn.op0_register())?
        } else {
            gpr_index(insn.op0_register())?
        };
        let op = match insn.code() {
            Code::Movzx_r32_rm8 | Code::Movzx_r64_rm8 => ExtendOp::Zero8,
            Code::Movzx_r32_rm16 | Code::Movzx_r64_rm16 => ExtendOp::Zero16,
            Code::Movsx_r32_rm8 | Code::Movsx_r64_rm8 => ExtendOp::Sign8,
            Code::Movsx_r32_rm16 | Code::Movsx_r64_rm16 => ExtendOp::Sign16,
            _ => ExtendOp::Sign32,
        };
        return Some((MemoryOp::Extend { op, dst, dword }, Some(dst)));
    }
    if insn.mnemonic() == Mnemonic::Cmovo
        || matches!(
            insn.code(),
            Code::Cmovo_r32_rm32
                | Code::Cmovno_r32_rm32
                | Code::Cmovb_r32_rm32
                | Code::Cmovae_r32_rm32
                | Code::Cmove_r32_rm32
                | Code::Cmovne_r32_rm32
                | Code::Cmovbe_r32_rm32
                | Code::Cmova_r32_rm32
                | Code::Cmovs_r32_rm32
                | Code::Cmovns_r32_rm32
                | Code::Cmovp_r32_rm32
                | Code::Cmovnp_r32_rm32
                | Code::Cmovl_r32_rm32
                | Code::Cmovge_r32_rm32
                | Code::Cmovle_r32_rm32
                | Code::Cmovg_r32_rm32
                | Code::Cmovo_r64_rm64
                | Code::Cmovno_r64_rm64
                | Code::Cmovb_r64_rm64
                | Code::Cmovae_r64_rm64
                | Code::Cmove_r64_rm64
                | Code::Cmovne_r64_rm64
                | Code::Cmovbe_r64_rm64
                | Code::Cmova_r64_rm64
                | Code::Cmovs_r64_rm64
                | Code::Cmovns_r64_rm64
                | Code::Cmovp_r64_rm64
                | Code::Cmovnp_r64_rm64
                | Code::Cmovl_r64_rm64
                | Code::Cmovge_r64_rm64
                | Code::Cmovle_r64_rm64
                | Code::Cmovg_r64_rm64
        )
    {
        if insn.op1_kind() != OpKind::Memory || !matches!(width, 4 | 8) {
            return None;
        }
        let dword = width == 4;
        let dst = memory_reg_index(insn.op0_register(), width)?;
        // iced-x86 interleaves 16-, 32- and 64-bit CMOV codes, so the opcode
        // nibble is the condition. Subtracting Code values is not.
        let nibble = match raw {
            [0x0f, opcode @ 0x40..=0x4f, ..] | [0x40..=0x4f, 0x0f, opcode @ 0x40..=0x4f, ..] => {
                opcode & 0x0f
            }
            _ => return None,
        };
        return Some((
            MemoryOp::Cmov {
                dst,
                condition: condition_from_nibble(nibble)?,
                dword,
            },
            Some(dst),
        ));
    }
    None
}

fn decode_flag_or_stack(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<DecodedStep> {
    let next_rip = insn.next_ip();
    Some(match (insn.code(), raw) {
        (Code::Clc, [0xf8]) => DecodedStep::Flags {
            op: FlagOp::ClearCarry,
            next_rip,
        },
        (Code::Stc, [0xf9]) => DecodedStep::Flags {
            op: FlagOp::SetCarry,
            next_rip,
        },
        (Code::Cmc, [0xf5]) => DecodedStep::Flags {
            op: FlagOp::ComplementCarry,
            next_rip,
        },
        (Code::Cld, [0xfc]) => DecodedStep::Flags {
            op: FlagOp::ClearDirection,
            next_rip,
        },
        (Code::Std, [0xfd]) => DecodedStep::Flags {
            op: FlagOp::SetDirection,
            next_rip,
        },
        (Code::Pushq_imm8, [0x6a, imm]) => DecodedStep::PushImmediate {
            value: i64::from(*imm as i8) as u64,
            next_rip,
        },
        (Code::Pushq_imm32, [0x68, a, b, c, d]) => DecodedStep::PushImmediate {
            value: i64::from(i32::from_le_bytes([*a, *b, *c, *d])) as u64,
            next_rip,
        },
        _ => return None,
    })
}

fn decode_narrow_move(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<RegisterStep> {
    let width = match insn.code() {
        Code::Mov_r8_rm8 | Code::Mov_rm8_r8 | Code::Mov_r8_imm8 => 1,
        Code::Mov_r16_rm16 | Code::Mov_rm16_r16 | Code::Mov_r16_imm16 => 2,
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if insn.op0_kind() != OpKind::Register {
        return None;
    }
    let dst = memory_reg_index(insn.op0_register(), width)?;
    let operand = if matches!(insn.code(), Code::Mov_r8_imm8 | Code::Mov_r16_imm16) {
        RegisterOperand::Immediate(insn.immediate(1))
    } else {
        let source = if insn.op1_kind() == OpKind::Register {
            insn.op1_register()
        } else {
            return None;
        };
        if insn.op1_kind() == OpKind::Memory {
            return None;
        }
        RegisterOperand::NarrowCopy {
            source: memory_reg_index(source, width)?,
        }
    };
    Some(RegisterStep {
        dst,
        operand,
        width: width as u8,
        next_rip: insn.next_ip(),
    })
}

fn decode_narrow_shift(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<RegisterStep> {
    let width = match insn.op0_register() {
        reg if reg.is_gpr8() => 1,
        reg if reg.is_gpr16() => 2,
        _ => return None,
    };
    if insn.op0_kind() != OpKind::Register || insn.op1_kind() == OpKind::Memory {
        return None;
    }
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    let body = if width == 2 { &raw[1..] } else { raw };
    let body = match body {
        [0x40..=0x4f, rest @ ..] if width == 1 => rest,
        [0x40..=0x4f, ..] => return None,
        _ => body,
    };
    let (op, count) = match body {
        [0xd0 | 0xd1, modrm] if *modrm >= 0xc0 => {
            let op = shift_group(*modrm)?;
            (op, ShiftCount::One)
        }
        [0xc0 | 0xc1, modrm, imm] if *modrm >= 0xc0 => {
            (shift_group(*modrm)?, ShiftCount::Immediate(*imm))
        }
        [0xd2 | 0xd3, modrm] if *modrm >= 0xc0 => (shift_group(*modrm)?, ShiftCount::Cl),
        _ => return None,
    };
    let dst = memory_reg_index(insn.op0_register(), width)?;
    Some(RegisterStep {
        dst,
        operand: RegisterOperand::Shift {
            op,
            count,
            dword: true,
        },
        width: width as u8,
        next_rip: insn.next_ip(),
    })
}

fn shift_group(modrm: u8) -> Option<ShiftOp> {
    Some(match (modrm >> 3) & 7 {
        0 => ShiftOp::Rol,
        1 => ShiftOp::Ror,
        4 => ShiftOp::Shl,
        5 => ShiftOp::Shr,
        7 => ShiftOp::Sar,
        _ => return None,
    })
}

fn decode_register_bit(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<RegisterOperand> {
    use iced_x86::Mnemonic;
    if insn.op0_kind() != OpKind::Register
        || !matches!(
            insn.mnemonic(),
            Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc
        )
    {
        return None;
    }
    let width = match insn.op0_register() {
        reg if reg.is_gpr16() => 2,
        reg if reg.is_gpr32() => 4,
        reg if reg.is_gpr64() => 8,
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if width != 2 && raw.first() == Some(&0x66) {
        return None;
    }
    let (set, toggle) = match insn.mnemonic() {
        Mnemonic::Bt => (None, false),
        Mnemonic::Bts => (Some(true), false),
        Mnemonic::Btr => (Some(false), false),
        _ => (None, true),
    };
    let source = if insn.op1_kind() == OpKind::Immediate8 {
        AluSource::Immediate(u64::from(insn.immediate8()))
    } else if insn.op1_kind() == OpKind::Register {
        AluSource::Register(memory_reg_index(insn.op1_register(), width)?)
    } else {
        return None;
    };
    let _ = raw;
    Some(RegisterOperand::BitTest {
        set,
        toggle,
        source,
    })
}

fn decode_register_scan(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<RegisterOperand> {
    if insn.op0_kind() != OpKind::Register || insn.op1_kind() != OpKind::Register {
        return None;
    }
    let reverse = match insn.code() {
        Code::Bsf_r16_rm16 | Code::Bsf_r32_rm32 | Code::Bsf_r64_rm64 => false,
        Code::Bsr_r16_rm16 | Code::Bsr_r32_rm32 | Code::Bsr_r64_rm64 => true,
        _ => return None,
    };
    let width = match insn.op0_register() {
        reg if reg.is_gpr16() => 2,
        reg if reg.is_gpr32() => 4,
        reg if reg.is_gpr64() => 8,
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if width != 2 && raw.contains(&0x66) {
        return None;
    }
    Some(RegisterOperand::BitScan {
        source: memory_reg_index(insn.op1_register(), width)?,
        reverse,
    })
}

fn memory_immediate(insn: &iced_x86::Instruction, width: usize) -> Option<u64> {
    let imm = insn.immediate(1);
    Some(match width {
        1 => imm & 0xff,
        2 => imm & 0xffff,
        4 => u64::from(imm as u32),
        _ => imm,
    })
}

fn imul_immediate(insn: &iced_x86::Instruction, _width: usize) -> Option<u64> {
    Some(match insn.code() {
        Code::Imul_r16_rm16_imm8 | Code::Imul_r32_rm32_imm8 | Code::Imul_r64_rm64_imm8 => {
            i64::from(insn.immediate8() as i8) as u64
        }
        Code::Imul_r16_rm16_imm16 => i64::from(insn.immediate16() as i16) as u64,
        Code::Imul_r32_rm32_imm32 => u64::from(insn.immediate32()),
        Code::Imul_r64_rm64_imm32 => i64::from(insn.immediate32() as i32) as u64,
        _ => return None,
    })
}

fn decode_wide_register(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<DecodedStep> {
    if raw.len() != insn.len() || insn.op0_kind() != OpKind::Register {
        return None;
    }
    let (kind, width) = match insn.code() {
        Code::Mul_rm8 => (WideKind::Mul, 1),
        Code::Mul_rm16 => (WideKind::Mul, 2),
        Code::Mul_rm32 => (WideKind::Mul, 4),
        Code::Mul_rm64 => (WideKind::Mul, 8),
        Code::Imul_rm8 => (WideKind::Imul, 1),
        Code::Imul_rm16 => (WideKind::Imul, 2),
        Code::Imul_rm32 => (WideKind::Imul, 4),
        Code::Imul_rm64 => (WideKind::Imul, 8),
        Code::Div_rm8 => (WideKind::Div, 1),
        Code::Div_rm16 => (WideKind::Div, 2),
        Code::Div_rm32 => (WideKind::Div, 4),
        Code::Div_rm64 => (WideKind::Div, 8),
        Code::Idiv_rm8 => (WideKind::Idiv, 1),
        Code::Idiv_rm16 => (WideKind::Idiv, 2),
        Code::Idiv_rm32 => (WideKind::Idiv, 4),
        Code::Idiv_rm64 => (WideKind::Idiv, 8),
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if width != 2 && raw.contains(&0x66) {
        return None;
    }
    let source = memory_reg_index(insn.op0_register(), width)?;
    let body = if width == 2 { &raw[1..] } else { raw };
    let rex = match body.first().copied() {
        Some(byte @ 0x40..=0x4f) => Some(byte),
        _ => None,
    };
    let mut need = 0x40;
    if width == 8 {
        need |= 0x08;
    }
    if source >= 8 {
        need |= 0x01;
    }
    let byte_needs_rex = width == 1 && (4..=7).contains(&source);
    match rex {
        None if need == 0x40 && !byte_needs_rex => {}
        Some(byte) if byte == need && (need != 0x40 || byte_needs_rex) => {}
        _ => return None,
    }
    let opcode = if rex.is_some() {
        body.get(1)
    } else {
        body.first()
    }?;
    let modrm = if rex.is_some() {
        body.get(2)
    } else {
        body.get(1)
    }?;
    let group = (modrm >> 3) & 7;
    let expect = match kind {
        WideKind::Mul => 4,
        WideKind::Imul => 5,
        WideKind::Div => 6,
        WideKind::Idiv => 7,
    };
    let opcode_ok = if width == 1 {
        *opcode == 0xf6
    } else {
        *opcode == 0xf7
    };
    if !opcode_ok
        || *modrm < 0xc0
        || group != expect
        || body.len() != if rex.is_some() { 3 } else { 2 }
    {
        return None;
    }
    Some(DecodedStep::Wide {
        kind,
        width: width as u8,
        source,
        next_rip: insn.next_ip(),
    })
}

fn decode_xadd_or_cmpxchg(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<DecodedStep> {
    if raw.len() != insn.len() || insn.op0_kind() != OpKind::Register {
        return None;
    }
    let (xadd, width) = match insn.code() {
        Code::Xadd_rm8_r8 => (true, 1),
        Code::Xadd_rm16_r16 => (true, 2),
        Code::Xadd_rm32_r32 => (true, 4),
        Code::Xadd_rm64_r64 => (true, 8),
        Code::Cmpxchg_rm8_r8 => (false, 1),
        Code::Cmpxchg_rm16_r16 => (false, 2),
        Code::Cmpxchg_rm32_r32 => (false, 4),
        Code::Cmpxchg_rm64_r64 => (false, 8),
        _ => return None,
    };
    if width == 2 && raw.first() != Some(&0x66) {
        return None;
    }
    if width != 2 && raw.contains(&0x66) {
        return None;
    }
    let dst = memory_reg_index(insn.op0_register(), width)?;
    let src = memory_reg_index(insn.op1_register(), width)?;
    let body = if width == 2 { &raw[1..] } else { raw };
    let rex = matches!(body.first(), Some(0x40..=0x4f));
    let opcode_at = if rex { 1 } else { 0 };
    if body.get(opcode_at) != Some(&0x0f) {
        return None;
    }
    let expect = match (xadd, width == 1) {
        (true, true) => 0xc0,
        (true, false) => 0xc1,
        (false, true) => 0xb0,
        (false, false) => 0xb1,
    };
    if body.get(opcode_at + 1) != Some(&expect) {
        return None;
    }
    let modrm = *body.get(opcode_at + 2)?;
    if modrm < 0xc0 || body.len() != opcode_at + 3 {
        return None;
    }
    let mut need = 0x40;
    if width == 8 {
        need |= 0x08;
    }
    if src >= 8 {
        need |= 0x04;
    }
    if dst >= 8 {
        need |= 0x01;
    }
    let byte_needs_rex = width == 1 && ((4..=7).contains(&dst) || (4..=7).contains(&src));
    match body
        .first()
        .copied()
        .filter(|byte| (0x40..=0x4f).contains(byte))
    {
        None if need == 0x40 && !byte_needs_rex => {}
        Some(byte) if byte == need && (need != 0x40 || byte_needs_rex) => {}
        _ => return None,
    }
    Some(if xadd {
        DecodedStep::Xadd {
            dst,
            src,
            width: width as u8,
            next_rip: insn.next_ip(),
        }
    } else {
        DecodedStep::Cmpxchg {
            dst,
            src,
            width: width as u8,
            next_rip: insn.next_ip(),
        }
    })
}

fn decode_string(insn: &iced_x86::Instruction, raw: &[u8]) -> Option<StringStep> {
    if raw.len() != insn.len() {
        return None;
    }
    let mut rest = raw;
    let repeat = if rest.first() == Some(&0xf3) {
        rest = &rest[1..];
        StringRepeat::Rep
    } else if rest.first() == Some(&0xf2) {
        rest = &rest[1..];
        StringRepeat::Repne
    } else {
        StringRepeat::Once
    };
    let gs = if rest.first() == Some(&0x65) {
        rest = &rest[1..];
        true
    } else {
        false
    };
    let word = if rest.first() == Some(&0x66) {
        rest = &rest[1..];
        true
    } else {
        false
    };
    let wide = if rest.first() == Some(&0x48) {
        if word {
            return None;
        }
        rest = &rest[1..];
        true
    } else {
        false
    };
    let [opcode] = rest else {
        return None;
    };
    let (kind, width) = match (*opcode, word, wide) {
        (0xa4, false, false) => (StringKind::Movs, 1),
        (0xa5, true, false) => (StringKind::Movs, 2),
        (0xa5, false, false) => (StringKind::Movs, 4),
        (0xa5, false, true) => (StringKind::Movs, 8),
        (0xaa, false, false) => (StringKind::Stos, 1),
        (0xab, true, false) => (StringKind::Stos, 2),
        (0xab, false, false) => (StringKind::Stos, 4),
        (0xab, false, true) => (StringKind::Stos, 8),
        (0xa6, false, false) => (StringKind::Cmps, 1),
        (0xa7, true, false) => (StringKind::Cmps, 2),
        (0xa7, false, false) => (StringKind::Cmps, 4),
        (0xa7, false, true) => (StringKind::Cmps, 8),
        (0xae, false, false) => (StringKind::Scas, 1),
        (0xaf, true, false) => (StringKind::Scas, 2),
        (0xaf, false, false) => (StringKind::Scas, 4),
        (0xaf, false, true) => (StringKind::Scas, 8),
        (0xac, false, false) => (StringKind::Lods, 1),
        (0xad, true, false) => (StringKind::Lods, 2),
        (0xad, false, false) => (StringKind::Lods, 4),
        (0xad, false, true) => (StringKind::Lods, 8),
        _ => return None,
    };
    Some(StringStep {
        kind,
        width,
        repeat,
        gs,
        next_rip: insn.next_ip(),
    })
}
