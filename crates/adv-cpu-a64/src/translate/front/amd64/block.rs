//! AMD64 basic-block decoder and control-flow validator.
//!
//! Decodes sequential guest instructions up to a basic-block terminator, page
//! or permission boundary, stop address, length limit, or unsupported form.
//! Performs backward flag liveness analysis (including a fixpoint pass on
//! internal self-loops) and records exact `EXEC-AMD64-26` accounting prefixes.

use crate::encode::{Narrowing, Permute, Same, ShiftImm};
use adv_cpu_core::{
    OperandWidth,
    amd64::{GuestAddressSpace, MemoryError},
};
use iced_x86::{
    Code, ConditionCode, Decoder, DecoderError, DecoderOptions, Instruction, Mnemonic, OpKind,
    Register,
};

pub(crate) const FLAG_CF: u8 = 1 << 0;
pub(crate) const FLAG_PF: u8 = 1 << 1;
pub(crate) const FLAG_AF: u8 = 1 << 2;
pub(crate) const FLAG_ZF: u8 = 1 << 3;
pub(crate) const FLAG_SF: u8 = 1 << 4;
pub(crate) const FLAG_OF: u8 = 1 << 5;
pub(crate) const ARITH_FLAGS: u8 = FLAG_CF | FLAG_PF | FLAG_AF | FLAG_ZF | FLAG_SF | FLAG_OF;

/// Architectural RFLAGS bit positions.
pub(crate) const RFLAGS_CF: u64 = 1 << 0;
pub(crate) const RFLAGS_PF: u64 = 1 << 2;
pub(crate) const RFLAGS_AF: u64 = 1 << 4;
pub(crate) const RFLAGS_ZF: u64 = 1 << 6;
pub(crate) const RFLAGS_SF: u64 = 1 << 7;
pub(crate) const RFLAGS_DF: u64 = 1 << 10;
pub(crate) const RFLAGS_OF: u64 = 1 << 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Amd64BlockConfig {
    pub max_instructions: usize,
}

impl Default for Amd64BlockConfig {
    fn default() -> Self {
        Self {
            max_instructions: 64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Amd64Reg {
    /// Architectural encoding index: `0..=15` (`RAX..=R15`).
    pub index: u8,
    pub width: OperandWidth,
    /// True only for `AH`, `CH`, `DH`, `BH` (bits 8..16 of `RAX..=RBX`).
    pub high_byte: bool,
}

impl Amd64Reg {
    pub(crate) const fn gpr64(index: u8) -> Self {
        Self {
            index,
            width: OperandWidth::Bits64,
            high_byte: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Amd64Addr {
    pub base: Option<u8>,
    pub index: Option<u8>,
    pub scale: u8,
    /// Displacement for base/index forms, or the resolved 64-bit guest address
    /// when `rip_relative` is true.
    pub disp: i64,
    pub rip_relative: bool,
    pub gs_relative: bool,
    pub addr32: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64Cond {
    O,
    NO,
    B,
    AE,
    E,
    NE,
    BE,
    A,
    S,
    NS,
    P,
    NP,
    L,
    GE,
    LE,
    G,
}

impl Amd64Cond {
    pub(crate) const fn from_iced(cc: ConditionCode) -> Option<Self> {
        Some(match cc {
            ConditionCode::o => Self::O,
            ConditionCode::no => Self::NO,
            ConditionCode::b => Self::B,
            ConditionCode::ae => Self::AE,
            ConditionCode::e => Self::E,
            ConditionCode::ne => Self::NE,
            ConditionCode::be => Self::BE,
            ConditionCode::a => Self::A,
            ConditionCode::s => Self::S,
            ConditionCode::ns => Self::NS,
            ConditionCode::p => Self::P,
            ConditionCode::np => Self::NP,
            ConditionCode::l => Self::L,
            ConditionCode::ge => Self::GE,
            ConditionCode::le => Self::LE,
            ConditionCode::g => Self::G,
            _ => return None,
        })
    }

    pub(crate) const fn flags_read(self) -> u8 {
        match self {
            Self::O | Self::NO => FLAG_OF,
            Self::B | Self::AE => FLAG_CF,
            Self::E | Self::NE => FLAG_ZF,
            Self::BE | Self::A => FLAG_CF | FLAG_ZF,
            Self::S | Self::NS => FLAG_SF,
            Self::P | Self::NP => FLAG_PF,
            Self::L | Self::GE => FLAG_SF | FLAG_OF,
            Self::LE | Self::G => FLAG_ZF | FLAG_SF | FLAG_OF,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64Alu {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64Shift {
    Shl,
    Shr,
    Sar,
    Rol,
    Ror,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64BitTest {
    Bt,
    Bts,
    Btr,
    Btc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SignExtend {
    Cbw,
    Cwde,
    Cdqe,
    Cwd,
    Cdq,
    Cqo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64FlagOp {
    Clc,
    Stc,
    Cmc,
    Cld,
    Std,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64StringKind {
    Stos = 0,
    Movs = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseMoveKind {
    Movss,
    Movsd,
    MovqZeroHi,
    Movlps,
    Movhps,
    Movaps,
    Movups,
    Movapd,
    Movupd,
    Movdqa,
    Movdqu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseArithKind {
    Addss,
    Subss,
    Mulss,
    Divss,
    Sqrtss,
    Rcpss,
    Rsqrtss,
    Minss,
    Maxss,
    Addsd,
    Subsd,
    Mulsd,
    Divsd,
    Sqrtsd,
    Minsd,
    Maxsd,
    Addps,
    Subps,
    Mulps,
    Divps,
    Sqrtps,
    Rcpps,
    Rsqrtps,
    Minps,
    Maxps,
    Addpd,
    Subpd,
    Mulpd,
    Divpd,
    Sqrtpd,
    Minpd,
    Maxpd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseLogicKind {
    Xorps,
    Andps,
    Andnps,
    Orps,
    Xorpd,
    Andpd,
    Andnpd,
    Orpd,
    Pxor,
    Pand,
    Pandn,
    Por,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseIntKind {
    Same(Same, u8),
    Unpack(Permute, u8),
    Movhlps,
    Pack(Narrowing, u8),
    MulHigh(bool),
    MulAdd,
    MulAddBytes,
    MulHighRound,
    SadBytes,
    ShuffleBytes,
    Align(u8),
    Shift(ShiftImm, u8, u8),
    ShiftBy(ShiftImm, u8),
    ShiftBytes(bool, u8),
    Shufps(u8),
    Pshufd(u8),
    Pshuflw(u8),
    Pshufhw(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseCmpKind {
    Ucomiss,
    Ucomisd,
    Comiss,
    Comisd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseCvtKind {
    Cvtsi2ss,
    Cvtsi2sd,
    Cvttss2si,
    Cvttsd2si,
    Cvtss2sd,
    Cvtsd2ss,
    Cvtdq2ps,
    Cvttps2dq,
    Cvtps2dq,
    Cvttpd2dq,
    Cvtpd2dq,
    Cvtps2pd,
    Cvtpd2ps,
    Cvtdq2pd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SseOperand {
    Xmm(u8),
    Gpr(Amd64Reg),
    Mem(Amd64Addr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64Op {
    MovRR {
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    MovRImm {
        dst: Amd64Reg,
        imm: u64,
    },
    MovRM {
        dst: Amd64Reg,
        addr: Amd64Addr,
    },
    MovMR {
        addr: Amd64Addr,
        src: Amd64Reg,
    },
    MovMImm {
        addr: Amd64Addr,
        width: OperandWidth,
        imm: u64,
    },
    Movzx {
        dst: Amd64Reg,
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        src_width: OperandWidth,
    },
    Movsx {
        dst: Amd64Reg,
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        src_width: OperandWidth,
    },
    Lea {
        dst: Amd64Reg,
        addr: Amd64Addr,
    },
    XchgRR {
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    XchgMR {
        addr: Amd64Addr,
        reg: Amd64Reg,
    },
    XaddRR {
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    XaddMR {
        addr: Amd64Addr,
        reg: Amd64Reg,
    },
    CmpxchgRR {
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    CmpxchgMR {
        addr: Amd64Addr,
        src: Amd64Reg,
    },
    CmovRR {
        cc: Amd64Cond,
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    CmovRM {
        cc: Amd64Cond,
        dst: Amd64Reg,
        addr: Amd64Addr,
    },
    SetccR {
        cc: Amd64Cond,
        dst: Amd64Reg,
    },
    SetccM {
        cc: Amd64Cond,
        addr: Amd64Addr,
    },
    SignExtendAcc(Amd64SignExtend),
    Bswap(Amd64Reg),

    AluRR {
        op: Amd64Alu,
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    AluRImm {
        op: Amd64Alu,
        dst: Amd64Reg,
        imm: u64,
    },
    AluRM {
        op: Amd64Alu,
        dst: Amd64Reg,
        addr: Amd64Addr,
    },
    AluMR {
        op: Amd64Alu,
        addr: Amd64Addr,
        src: Amd64Reg,
    },
    AluMImm {
        op: Amd64Alu,
        addr: Amd64Addr,
        width: OperandWidth,
        imm: u64,
    },
    TestRR {
        lhs: Amd64Reg,
        rhs: Amd64Reg,
    },
    TestRImm {
        lhs: Amd64Reg,
        imm: u64,
    },
    TestRM {
        lhs: Amd64Reg,
        addr: Amd64Addr,
    },
    TestMImm {
        addr: Amd64Addr,
        width: OperandWidth,
        imm: u64,
    },
    IncR(Amd64Reg),
    IncM {
        addr: Amd64Addr,
        width: OperandWidth,
    },
    DecR(Amd64Reg),
    DecM {
        addr: Amd64Addr,
        width: OperandWidth,
    },
    NegR(Amd64Reg),
    NegM {
        addr: Amd64Addr,
        width: OperandWidth,
    },
    NotR(Amd64Reg),
    NotM {
        addr: Amd64Addr,
        width: OperandWidth,
    },
    Imul2 {
        dst: Amd64Reg,
        src: Amd64Reg,
    },
    Imul2M {
        dst: Amd64Reg,
        addr: Amd64Addr,
    },
    Imul3 {
        dst: Amd64Reg,
        src: Amd64Reg,
        imm: i64,
    },
    Imul3M {
        dst: Amd64Reg,
        addr: Amd64Addr,
        imm: i64,
    },
    Mul1 {
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        width: OperandWidth,
    },
    Imul1 {
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        width: OperandWidth,
    },
    Div1 {
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        width: OperandWidth,
    },
    Idiv1 {
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        width: OperandWidth,
    },

    ShiftImm {
        op: Amd64Shift,
        dst: Amd64Reg,
        count: u8,
    },
    ShiftCl {
        op: Amd64Shift,
        dst: Amd64Reg,
    },
    ShiftMImm {
        op: Amd64Shift,
        addr: Amd64Addr,
        width: OperandWidth,
        count: u8,
    },
    ShiftMCl {
        op: Amd64Shift,
        addr: Amd64Addr,
        width: OperandWidth,
    },
    BitTestR {
        op: Amd64BitTest,
        dst: Amd64Reg,
        bit_reg: Option<Amd64Reg>,
        bit_imm: Option<u8>,
    },
    BitTestMImm {
        op: Amd64BitTest,
        addr: Amd64Addr,
        width: OperandWidth,
        bit_imm: u8,
    },
    BitScan {
        dst: Amd64Reg,
        src: Option<Amd64Reg>,
        addr: Option<Amd64Addr>,
        reverse: bool,
        tzcnt: bool,
        lzcnt: bool,
    },
    StringOp {
        kind: Amd64StringKind,
        width: u8,
        repeated: bool,
    },

    PushR(Amd64Reg),
    PushImm(i64),
    PushM {
        addr: Amd64Addr,
        width: OperandWidth,
    },
    PopR(Amd64Reg),
    PopM {
        addr: Amd64Addr,
        width: OperandWidth,
    },

    Jcc {
        cc: Amd64Cond,
        target: u64,
    },
    JmpRel {
        target: u64,
    },
    JmpIndR(u8),
    JmpIndM(Amd64Addr),
    CallRel {
        target: u64,
    },
    CallIndR(u8),
    CallIndM(Amd64Addr),
    Ret {
        pop_imm: u16,
    },

    Nop,
    Fence,
    FlagOp(Amd64FlagOp),
    Rdtsc,
    Cpuid,

    SseMove {
        kind: Amd64SseMoveKind,
        dst_xmm: Option<u8>,
        src_xmm: Option<u8>,
        addr: Option<Amd64Addr>,
        aligned: bool,
    },
    SseMovGpr {
        to_xmm: bool,
        wide: bool,
        xmm: u8,
        gpr: Amd64Reg,
    },
    SseMaskMove {
        data: u8,
        mask: u8,
    },
    SsePackedCmp {
        pred: u8,
        double: bool,
        packed: bool,
        dst: u8,
        src: Amd64SseOperand,
    },
    SseArith {
        kind: Amd64SseArithKind,
        dst: u8,
        src: Amd64SseOperand,
        aligned: bool,
    },
    SseLogic {
        kind: Amd64SseLogicKind,
        dst: u8,
        src: Amd64SseOperand,
        aligned: bool,
    },
    SseIntArith {
        kind: Amd64SseIntKind,
        dst: u8,
        src: Amd64SseOperand,
        aligned: bool,
    },
    SseCmp {
        kind: Amd64SseCmpKind,
        dst: u8,
        src: Amd64SseOperand,
    },
    SseExtractWord {
        dst: Amd64Reg,
        src: u8,
        lane: u8,
    },
    SseByteMask {
        dst: Amd64Reg,
        src: u8,
    },
    SseInsertWord {
        dst: u8,
        src: Amd64SseOperand,
        lane: u8,
    },
    SseCvt {
        kind: Amd64SseCvtKind,
        dst: Amd64SseOperand,
        src: Amd64SseOperand,
    },
}

/// Exact `EXEC-AMD64-26` retirement accounting category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstAccounting {
    PureNative,
    CheckedRead,
    CheckedWrite,
    CheckedReadWrite,
    Dynamic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockPrefixCounts {
    pub native: u32,
    pub checked_read: u32,
    pub checked_write: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FallbackReason {
    UnsupportedInstruction,
    FetchBoundary,
    RootReturn,
    StackGrowth,
    ThunkEntry,
    SelfModifyingCode,
    HostLimit,
    MxcsrState,
    SegmentBase,
    DivideError,
    Fault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64Terminator {
    Branch {
        cc: Amd64Cond,
        taken: u64,
        fallthrough: u64,
    },
    Jump {
        target: u64,
    },
    CallDirect {
        target: u64,
        return_rip: u64,
    },
    IndirectJump,
    IndirectCall {
        return_rip: u64,
    },
    Return {
        pop_imm: u16,
    },
    Fallthrough {
        next_rip: u64,
    },
    Fallback {
        rip: u64,
        reason: FallbackReason,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Amd64Inst {
    pub rip: u64,
    pub next_rip: u64,
    pub op: Amd64Op,
    pub accounting: InstAccounting,
    pub reads_flags: u8,
    pub writes_flags: u8,
    pub live_flags_after: u8,
    pub modifies_rsp: bool,
    pub can_fault: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Amd64Block {
    pub entry_rip: u64,
    pub end_rip: u64,
    pub insts: Vec<Amd64Inst>,
    pub terminator: Amd64Terminator,
    /// Deduplicated `(address, len)` code spans watched for SMC invalidation.
    pub spans: Vec<(u64, usize)>,
    /// Cumulative `EXEC-AMD64-26` counts after retiring `k` instructions (`len == insts.len() + 1`).
    pub prefix_counts: Vec<BlockPrefixCounts>,
    pub is_self_loop: bool,
    pub uses_xmm: bool,
    pub uses_mem: bool,
    pub uses_gs: bool,
}

impl Amd64Block {
    pub(crate) fn total_counts(&self) -> BlockPrefixCounts {
        self.prefix_counts.last().copied().unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Amd64CfgLoop {
    /// Topological order of loop blocks (`blocks[0]` is the loop header).
    pub blocks: Vec<Amd64Block>,
    /// Deduplicated watched code spans across all blocks in the loop.
    pub spans: Vec<(u64, usize)>,
}

impl Amd64CfgLoop {
    /// Synthetic summary block carrying watched spans and profile metadata.
    pub(crate) fn summary_block(&self) -> Amd64Block {
        let head = &self.blocks[0];
        let mut insts = Vec::new();
        let mut uses_xmm = false;
        let mut uses_mem = false;
        let mut uses_gs = false;
        let mut end_rip = head.end_rip;
        for blk in &self.blocks {
            insts.extend_from_slice(&blk.insts);
            uses_xmm |= blk.uses_xmm;
            uses_mem |= blk.uses_mem;
            uses_gs |= blk.uses_gs;
            end_rip = end_rip.max(blk.end_rip);
        }
        Amd64Block {
            entry_rip: head.entry_rip,
            end_rip,
            insts,
            terminator: head.terminator,
            spans: self.spans.clone(),
            prefix_counts: head.prefix_counts.clone(),
            is_self_loop: true,
            uses_xmm,
            uses_mem,
            uses_gs,
        }
    }
}

pub(crate) struct Amd64BlockBuilder {
    config: Amd64BlockConfig,
}

impl Amd64BlockBuilder {
    pub(crate) fn new(config: Amd64BlockConfig) -> Self {
        Self { config }
    }

    /// Recognize a short forward diamond whose join ends at a backedge
    /// to this header. Only the SSA front end may consume the joined form.
    pub(crate) fn loop_region(
        &self,
        memory: &GuestAddressSpace,
        head: &Amd64Block,
        stop_at: impl Fn(u64) -> bool,
    ) -> Option<Amd64Block> {
        let Amd64Terminator::Branch {
            taken, fallthrough, ..
        } = head.terminator
        else {
            return None;
        };
        if !(1..=32).contains(&taken.checked_sub(fallthrough)?) || stop_at(fallthrough) {
            return None;
        }
        let tail = self.build(memory, fallthrough, stop_at).ok()?;
        if !matches!(tail.terminator, Amd64Terminator::Branch { taken, .. } if taken == head.entry_rip)
            || head.insts.len() + tail.insts.len() > self.config.max_instructions
        {
            return None;
        }
        let join = tail.insts.iter().position(|i| i.rip == taken)?;
        if !(1..=4).contains(&join)
            || tail.insts[..join].iter().any(|i| {
                i.can_fault
                    || i.modifies_rsp
                    || !matches!(
                        i.op,
                        Amd64Op::Nop
                            | Amd64Op::MovRR { .. }
                            | Amd64Op::MovRImm { .. }
                            | Amd64Op::Lea { .. }
                            | Amd64Op::NotR(_)
                            | Amd64Op::Bswap(_)
                    )
            })
        {
            return None;
        }
        Some(Self::join(head, tail, true))
    }

    /// Follow at most two forward guards. A backedge may close the
    /// region only when all earlier taken edges leave the loop entirely.
    pub(crate) fn vector_region(
        &self,
        memory: &GuestAddressSpace,
        head: &Amd64Block,
        stop_at: impl Fn(u64) -> bool,
    ) -> Option<Amd64Block> {
        if !head.uses_xmm {
            return None;
        }
        let mut region = None;
        let mut first_exit = u64::MAX;
        for _ in 0..2 {
            let prefix = region.as_ref().unwrap_or(head);
            let Amd64Terminator::Branch {
                taken, fallthrough, ..
            } = prefix.terminator
            else {
                break;
            };
            if taken <= fallthrough || stop_at(fallthrough) {
                break;
            }
            first_exit = first_exit.min(taken);
            let Ok(tail) = self.build(memory, fallthrough, &stop_at) else {
                break;
            };
            let Amd64Terminator::Branch { taken: next, .. } = tail.terminator else {
                break;
            };
            let closes = next == head.entry_rip;
            if !tail.uses_xmm
                || tail.is_self_loop
                || prefix.insts.len() + tail.insts.len() > 96
                || prefix
                    .insts
                    .iter()
                    .chain(&tail.insts)
                    .filter(|i| i.can_fault)
                    .count()
                    > 16
                || (closes && (first_exit < tail.end_rip || !(prefix.uses_mem || tail.uses_mem)))
            {
                break;
            }
            region = Some(Self::join(prefix, tail, closes));
            if closes {
                break;
            }
        }
        region
    }

    /// Discover a small single-header natural loop (2..=6 basic blocks, DAG body
    /// with backedges to `head.entry_rip`). Handles per-pixel alpha-skip,
    /// opaque/translucent diamonds, and multi-latch loops without merging arms
    /// into a single linear block.
    pub(crate) fn cfg_loop(
        &self,
        memory: &GuestAddressSpace,
        head: &Amd64Block,
        stop_at: impl Fn(u64) -> bool,
    ) -> Option<Amd64CfgLoop> {
        use std::collections::{BTreeMap, BTreeSet, VecDeque};

        const MAX_DISCOVER: usize = 10;
        const MAX_LOOP_BLOCKS: usize = 6;
        const MAX_LOOP_INSTS: usize = 96;
        const MAX_LOOP_FAULTS: usize = 24;

        if head.is_self_loop || head.insts.is_empty() {
            return None;
        }
        let head_rip = head.entry_rip;
        let win_lo = head_rip.saturating_sub(256);
        let win_hi = head_rip.saturating_add(512);
        let succs_of = |term: Amd64Terminator| -> [Option<u64>; 2] {
            match term {
                Amd64Terminator::Branch {
                    taken, fallthrough, ..
                } => [Some(taken), Some(fallthrough)],
                Amd64Terminator::Jump { target } => [Some(target), None],
                Amd64Terminator::Fallthrough { next_rip } => [Some(next_rip), None],
                _ => [None, None],
            }
        };
        let initial_succs = succs_of(head.terminator);
        if !initial_succs
            .into_iter()
            .flatten()
            .any(|s| s != head_rip && s >= win_lo && s < win_hi)
        {
            return None;
        }

        let mut discovered: BTreeMap<u64, Amd64Block> = BTreeMap::new();
        discovered.insert(head_rip, head.clone());
        let mut queue = VecDeque::new();
        queue.push_back(head_rip);

        while let Some(rip) = queue.pop_front() {
            let term = discovered[&rip].terminator;
            // A latch already closes this loop. Following its other edge
            // can pull an enclosing row loop into the pixel loop and turn
            // the candidate into a nested cycle. Other arms can still
            // discover the same successor independently.
            if succs_of(term).contains(&Some(head_rip)) {
                continue;
            }
            for succ in succs_of(term).into_iter().flatten() {
                if succ == head_rip || discovered.contains_key(&succ) {
                    continue;
                }
                if succ < win_lo
                    || succ >= win_hi
                    || stop_at(succ)
                    || discovered.len() >= MAX_DISCOVER
                {
                    continue;
                }
                let Ok(blk) = self.build(memory, succ, &stop_at) else {
                    continue;
                };
                if blk.insts.is_empty() || blk.is_self_loop {
                    continue;
                }
                discovered.insert(succ, blk);
                queue.push_back(succ);
            }
        }

        // Reverse reachability from blocks that have a direct edge back to head_rip.
        let mut rev_preds: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        let mut back_sources = Vec::new();
        for (&rip, blk) in &discovered {
            for succ in succs_of(blk.terminator).into_iter().flatten() {
                if succ == head_rip {
                    back_sources.push(rip);
                } else if discovered.contains_key(&succ) {
                    rev_preds.entry(succ).or_default().push(rip);
                }
            }
        }
        if back_sources.is_empty() {
            return None;
        }
        let mut in_loop: BTreeSet<u64> = BTreeSet::new();
        in_loop.insert(head_rip);
        let mut rwork: Vec<u64> = back_sources;
        while let Some(node) = rwork.pop() {
            if !in_loop.insert(node) {
                continue;
            }
            if let Some(ps) = rev_preds.get(&node) {
                for &p in ps {
                    if !in_loop.contains(&p) {
                        rwork.push(p);
                    }
                }
            }
        }
        if !(2..=MAX_LOOP_BLOCKS).contains(&in_loop.len()) {
            return None;
        }

        // Topological sort of the loop body (ignoring backedges to head_rip).
        // Failing to visit all nodes means there is a nested/irreducible cycle.
        let mut indeg: BTreeMap<u64, usize> = in_loop.iter().map(|&r| (r, 0)).collect();
        for &rip in &in_loop {
            let blk = &discovered[&rip];
            let mut seen_succ = [None; 2];
            for (slot, succ) in succs_of(blk.terminator).into_iter().enumerate() {
                if let Some(s) = succ
                    && s != head_rip
                    && in_loop.contains(&s)
                    && !seen_succ[..slot].contains(&Some(s))
                {
                    seen_succ[slot] = Some(s);
                    *indeg.get_mut(&s).unwrap() += 1;
                }
            }
        }
        if indeg[&head_rip] != 0 {
            return None;
        }
        let mut ready = VecDeque::new();
        ready.push_back(head_rip);
        let mut order = Vec::with_capacity(in_loop.len());
        while let Some(rip) = ready.pop_front() {
            order.push(rip);
            let blk = &discovered[&rip];
            let mut seen_succ = [None; 2];
            for (slot, succ) in succs_of(blk.terminator).into_iter().enumerate() {
                if let Some(s) = succ
                    && s != head_rip
                    && in_loop.contains(&s)
                    && !seen_succ[..slot].contains(&Some(s))
                {
                    seen_succ[slot] = Some(s);
                    let d = indeg.get_mut(&s).unwrap();
                    *d -= 1;
                    if *d == 0 {
                        ready.push_back(s);
                    }
                }
            }
        }
        if order.len() != in_loop.len() || order[0] != head_rip {
            return None;
        }

        let mut blocks = Vec::with_capacity(order.len());
        let mut total_insts = 0usize;
        let mut total_faults = 0usize;
        let mut spans = Vec::new();
        for rip in order {
            let blk = discovered.remove(&rip).expect("in discovered");
            total_insts += blk.insts.len();
            total_faults += blk.insts.iter().filter(|i| i.can_fault).count();
            if total_insts > MAX_LOOP_INSTS || total_faults > MAX_LOOP_FAULTS {
                return None;
            }
            for &(at, len) in &blk.spans {
                push_span(&mut spans, at, len);
            }
            blocks.push(blk);
        }
        Some(Amd64CfgLoop { blocks, spans })
    }

    fn join(head: &Amd64Block, tail: Amd64Block, is_loop: bool) -> Amd64Block {
        let mut region = head.clone();
        region.insts.extend(tail.insts);
        region.terminator = tail.terminator;
        region.end_rip = tail.end_rip;
        region.is_self_loop = is_loop;
        region.uses_xmm |= tail.uses_xmm;
        region.uses_mem |= tail.uses_mem;
        region.uses_gs |= tail.uses_gs;
        for (at, len) in tail.spans {
            push_span(&mut region.spans, at, len);
        }
        let base = head.total_counts();
        for mut c in tail.prefix_counts.into_iter().skip(1) {
            c.native += base.native;
            c.checked_read += base.checked_read;
            c.checked_write += base.checked_write;
            region.prefix_counts.push(c);
        }
        compute_flag_liveness(&mut region.insts, is_loop);
        region
    }

    pub(crate) fn build(
        &self,
        memory: &GuestAddressSpace,
        entry_rip: u64,
        stop_at: impl Fn(u64) -> bool,
    ) -> Result<Amd64Block, MemoryError> {
        let max_insts = self.config.max_instructions.max(1);
        let mut insts = Vec::with_capacity(max_insts.min(16));
        let mut spans: Vec<(u64, usize)> = Vec::new();
        let mut rip = entry_rip;
        let mut terminator = Amd64Terminator::Fallthrough { next_rip: rip };
        let mut uses_xmm = false;
        let mut uses_mem = false;
        let mut uses_gs = false;

        while insts.len() < max_insts {
            if !insts.is_empty() && stop_at(rip) {
                terminator = Amd64Terminator::Fallthrough { next_rip: rip };
                break;
            }
            let fetched = memory.with_executable_bytes(rip, |bytes| {
                let mut decoder = Decoder::with_ip(64, bytes, rip, DecoderOptions::NONE);
                let insn = decoder.decode();
                if insn.is_invalid() {
                    return if decoder.last_error() == DecoderError::NoMoreBytes {
                        Err(FallbackReason::FetchBoundary)
                    } else {
                        Err(FallbackReason::UnsupportedInstruction)
                    };
                }
                let raw = &bytes[..insn.len()];
                let op = decode_op(&insn, raw).ok_or(FallbackReason::UnsupportedInstruction)?;
                Ok((insn, op))
            });
            let (insn, op) = match fetched {
                Ok(Ok(pair)) => pair,
                Ok(Err(reason)) => {
                    terminator = Amd64Terminator::Fallback { rip, reason };
                    break;
                }
                Err(err) => {
                    if insts.is_empty() {
                        return Err(err);
                    }
                    terminator = Amd64Terminator::Fallthrough { next_rip: rip };
                    break;
                }
            };

            let len = insn.len();
            let next_rip = insn.next_ip();
            push_span(&mut spans, rip, len);

            let (accounting, reads_flags, writes_flags, modifies_rsp, can_fault) = classify_op(&op);
            if matches!(
                op,
                Amd64Op::SseMove { .. }
                    | Amd64Op::SseMovGpr { .. }
                    | Amd64Op::SseMaskMove { .. }
                    | Amd64Op::SsePackedCmp { .. }
                    | Amd64Op::SseArith { .. }
                    | Amd64Op::SseLogic { .. }
                    | Amd64Op::SseIntArith { .. }
                    | Amd64Op::SseCmp { .. }
                    | Amd64Op::SseExtractWord { .. }
                    | Amd64Op::SseByteMask { .. }
                    | Amd64Op::SseInsertWord { .. }
                    | Amd64Op::SseCvt { .. }
            ) {
                uses_xmm = true;
            }
            if !matches!(accounting, InstAccounting::PureNative) {
                uses_mem = true;
            }
            if op_uses_gs(&op) {
                uses_gs = true;
            }

            let term = match op {
                Amd64Op::Jcc { cc, target } => Some(Amd64Terminator::Branch {
                    cc,
                    taken: target,
                    fallthrough: next_rip,
                }),
                Amd64Op::JmpRel { target } => Some(Amd64Terminator::Jump { target }),
                Amd64Op::JmpIndR(_) | Amd64Op::JmpIndM(_) => Some(Amd64Terminator::IndirectJump),
                Amd64Op::CallRel { target } => Some(Amd64Terminator::CallDirect {
                    target,
                    return_rip: next_rip,
                }),
                Amd64Op::CallIndR(_) | Amd64Op::CallIndM(_) => {
                    Some(Amd64Terminator::IndirectCall {
                        return_rip: next_rip,
                    })
                }
                Amd64Op::Ret { pop_imm } => Some(Amd64Terminator::Return { pop_imm }),
                Amd64Op::StringOp { repeated: true, .. } => {
                    Some(Amd64Terminator::Fallthrough { next_rip })
                }
                _ => None,
            };

            insts.push(Amd64Inst {
                rip,
                next_rip,
                op,
                accounting,
                reads_flags,
                writes_flags,
                live_flags_after: ARITH_FLAGS,
                modifies_rsp,
                can_fault,
            });
            rip = next_rip;

            if let Some(term) = term {
                terminator = term;
                break;
            }
            // Keep Rdtsc/Cpuid as normal block instructions; end only if budget reached.
            if insts.len() == max_insts {
                terminator = Amd64Terminator::Fallthrough { next_rip: rip };
            }
        }

        let is_self_loop = matches!(terminator, Amd64Terminator::Branch { taken, .. } if taken == entry_rip)
            && !insts.is_empty();
        compute_flag_liveness(&mut insts, is_self_loop);

        let mut prefix_counts = Vec::with_capacity(insts.len() + 1);
        let mut acc = BlockPrefixCounts::default();
        prefix_counts.push(acc);
        for inst in &insts {
            match inst.accounting {
                InstAccounting::PureNative => acc.native += 1,
                InstAccounting::CheckedRead => acc.checked_read += 1,
                InstAccounting::CheckedWrite => acc.checked_write += 1,
                InstAccounting::CheckedReadWrite => {
                    acc.checked_read += 1;
                    acc.checked_write += 1;
                }
                InstAccounting::Dynamic => {}
            }
            prefix_counts.push(acc);
        }

        Ok(Amd64Block {
            entry_rip,
            end_rip: rip,
            insts,
            terminator,
            spans,
            prefix_counts,
            is_self_loop,
            uses_xmm,
            uses_mem,
            uses_gs,
        })
    }
}

fn push_span(spans: &mut Vec<(u64, usize)>, rip: u64, len: usize) {
    if let Some((start, span_len)) = spans.last_mut()
        && start.checked_add(*span_len as u64) == Some(rip)
    {
        *span_len += len;
        return;
    }
    spans.push((rip, len));
}

fn compute_flag_liveness(insts: &mut [Amd64Inst], is_self_loop: bool) {
    if insts.is_empty() {
        return;
    }
    let passes = if is_self_loop { 3 } else { 1 };
    let mut loop_head_live = ARITH_FLAGS;
    for _ in 0..passes {
        let mut live = if is_self_loop {
            loop_head_live
        } else {
            ARITH_FLAGS
        };
        for inst in insts.iter_mut().rev() {
            inst.live_flags_after = live;
            if inst.can_fault {
                // Precise architectural RFLAGS must be materialized before any
                // instruction that may fault and exit via a cold stub.
                live = ARITH_FLAGS;
            } else {
                live = (live & !inst.writes_flags) | inst.reads_flags;
            }
        }
        if is_self_loop {
            // Fallthrough exit conservatively requires all arithmetic flags.
            loop_head_live = live | ARITH_FLAGS;
            if let Some(last) = insts.last_mut() {
                last.live_flags_after = ARITH_FLAGS;
            }
        }
    }
}

fn op_uses_gs(op: &Amd64Op) -> bool {
    let check = |addr: &Amd64Addr| addr.gs_relative;
    match op {
        Amd64Op::MovRM { addr, .. }
        | Amd64Op::MovMR { addr, .. }
        | Amd64Op::MovMImm { addr, .. }
        | Amd64Op::XchgMR { addr, .. }
        | Amd64Op::XaddMR { addr, .. }
        | Amd64Op::CmpxchgMR { addr, .. }
        | Amd64Op::CmovRM { addr, .. }
        | Amd64Op::SetccM { addr, .. }
        | Amd64Op::AluRM { addr, .. }
        | Amd64Op::AluMR { addr, .. }
        | Amd64Op::AluMImm { addr, .. }
        | Amd64Op::TestRM { addr, .. }
        | Amd64Op::TestMImm { addr, .. }
        | Amd64Op::IncM { addr, .. }
        | Amd64Op::DecM { addr, .. }
        | Amd64Op::NegM { addr, .. }
        | Amd64Op::NotM { addr, .. }
        | Amd64Op::Imul2M { addr, .. }
        | Amd64Op::Imul3M { addr, .. }
        | Amd64Op::ShiftMImm { addr, .. }
        | Amd64Op::ShiftMCl { addr, .. }
        | Amd64Op::BitTestMImm { addr, .. }
        | Amd64Op::PushM { addr, .. }
        | Amd64Op::PopM { addr, .. }
        | Amd64Op::JmpIndM(addr)
        | Amd64Op::CallIndM(addr) => check(addr),
        Amd64Op::Movzx { addr, .. }
        | Amd64Op::Movsx { addr, .. }
        | Amd64Op::BitScan { addr, .. }
        | Amd64Op::Mul1 { addr, .. }
        | Amd64Op::Imul1 { addr, .. }
        | Amd64Op::Div1 { addr, .. }
        | Amd64Op::Idiv1 { addr, .. }
        | Amd64Op::SseMove { addr, .. } => addr.as_ref().is_some_and(check),
        Amd64Op::SseArith { src, .. }
        | Amd64Op::SseLogic { src, .. }
        | Amd64Op::SseIntArith { src, .. }
        | Amd64Op::SseInsertWord { src, .. }
        | Amd64Op::SsePackedCmp { src, .. }
        | Amd64Op::SseCmp { src, .. } => matches!(src, Amd64SseOperand::Mem(a) if a.gs_relative),
        Amd64Op::SseCvt { dst, src, .. } => {
            matches!(dst, Amd64SseOperand::Mem(a) if a.gs_relative)
                || matches!(src, Amd64SseOperand::Mem(a) if a.gs_relative)
        }
        // LEA ignores segment bases per EXEC-AMD64-22.
        _ => false,
    }
}

fn classify_op(op: &Amd64Op) -> (InstAccounting, u8, u8, bool, bool) {
    use InstAccounting::*;
    let rsp_eq = |r: &Amd64Reg| r.index == 4;
    match op {
        Amd64Op::MovRR { dst, .. } => (PureNative, 0, 0, rsp_eq(dst), false),
        Amd64Op::MovRImm { dst, .. } => (PureNative, 0, 0, rsp_eq(dst), false),
        Amd64Op::MovRM { dst, .. } => (CheckedRead, 0, 0, rsp_eq(dst), true),
        Amd64Op::MovMR { .. } | Amd64Op::MovMImm { .. } => (CheckedWrite, 0, 0, false, true),
        Amd64Op::Movzx { dst, addr, .. } | Amd64Op::Movsx { dst, addr, .. } => (
            if addr.is_some() {
                CheckedRead
            } else {
                PureNative
            },
            0,
            0,
            rsp_eq(dst),
            addr.is_some(),
        ),
        Amd64Op::Lea { dst, .. } => (PureNative, 0, 0, rsp_eq(dst), false),
        Amd64Op::XchgRR { dst, src } => (PureNative, 0, 0, rsp_eq(dst) || rsp_eq(src), false),
        Amd64Op::XchgMR { reg, .. } => (CheckedReadWrite, 0, 0, rsp_eq(reg), true),
        Amd64Op::XaddRR { dst, src } => (
            PureNative,
            0,
            ARITH_FLAGS,
            rsp_eq(dst) || rsp_eq(src),
            false,
        ),
        Amd64Op::XaddMR { reg, .. } => (CheckedReadWrite, 0, ARITH_FLAGS, rsp_eq(reg), true),
        Amd64Op::CmpxchgRR { dst, .. } => (PureNative, 0, ARITH_FLAGS, rsp_eq(dst), false),
        Amd64Op::CmpxchgMR { .. } => (CheckedReadWrite, 0, ARITH_FLAGS, false, true),
        Amd64Op::CmovRR { cc, dst, .. } => (PureNative, cc.flags_read(), 0, rsp_eq(dst), false),
        Amd64Op::CmovRM { cc, dst, .. } => (CheckedRead, cc.flags_read(), 0, rsp_eq(dst), true),
        Amd64Op::SetccR { cc, dst } => (PureNative, cc.flags_read(), 0, rsp_eq(dst), false),
        Amd64Op::SetccM { cc, .. } => (CheckedWrite, cc.flags_read(), 0, false, true),
        Amd64Op::SignExtendAcc(_) => (PureNative, 0, 0, false, false),
        Amd64Op::Bswap(dst) => (PureNative, 0, 0, rsp_eq(dst), false),

        Amd64Op::AluRR { op, dst, .. } | Amd64Op::AluRImm { op, dst, .. } => {
            let rf = if matches!(op, Amd64Alu::Adc | Amd64Alu::Sbb) {
                FLAG_CF
            } else {
                0
            };
            let wf = if matches!(op, Amd64Alu::And | Amd64Alu::Or | Amd64Alu::Xor) {
                ARITH_FLAGS & !FLAG_AF
            } else {
                ARITH_FLAGS
            };
            let writes_dst = !matches!(op, Amd64Alu::Cmp);
            (PureNative, rf, wf, writes_dst && rsp_eq(dst), false)
        }
        Amd64Op::AluRM { op, dst, .. } => {
            let rf = if matches!(op, Amd64Alu::Adc | Amd64Alu::Sbb) {
                FLAG_CF
            } else {
                0
            };
            let wf = if matches!(op, Amd64Alu::And | Amd64Alu::Or | Amd64Alu::Xor) {
                ARITH_FLAGS & !FLAG_AF
            } else {
                ARITH_FLAGS
            };
            let writes_dst = !matches!(op, Amd64Alu::Cmp);
            (CheckedRead, rf, wf, writes_dst && rsp_eq(dst), true)
        }
        Amd64Op::AluMR { op, .. } | Amd64Op::AluMImm { op, .. } => {
            let rf = if matches!(op, Amd64Alu::Adc | Amd64Alu::Sbb) {
                FLAG_CF
            } else {
                0
            };
            let wf = if matches!(op, Amd64Alu::And | Amd64Alu::Or | Amd64Alu::Xor) {
                ARITH_FLAGS & !FLAG_AF
            } else {
                ARITH_FLAGS
            };
            let acc = if matches!(op, Amd64Alu::Cmp) {
                CheckedRead
            } else {
                CheckedReadWrite
            };
            (acc, rf, wf, false, true)
        }
        Amd64Op::TestRR { .. } | Amd64Op::TestRImm { .. } => {
            (PureNative, 0, ARITH_FLAGS & !FLAG_AF, false, false)
        }
        Amd64Op::TestRM { .. } | Amd64Op::TestMImm { .. } => {
            (CheckedRead, 0, ARITH_FLAGS & !FLAG_AF, false, true)
        }
        Amd64Op::IncR(dst) | Amd64Op::DecR(dst) => {
            (PureNative, 0, ARITH_FLAGS & !FLAG_CF, rsp_eq(dst), false)
        }
        Amd64Op::IncM { .. } | Amd64Op::DecM { .. } => {
            (CheckedReadWrite, 0, ARITH_FLAGS & !FLAG_CF, false, true)
        }
        Amd64Op::NegR(dst) => (PureNative, 0, ARITH_FLAGS, rsp_eq(dst), false),
        Amd64Op::NegM { .. } => (CheckedReadWrite, 0, ARITH_FLAGS, false, true),
        Amd64Op::NotR(dst) => (PureNative, 0, 0, rsp_eq(dst), false),
        Amd64Op::NotM { .. } => (CheckedReadWrite, 0, 0, false, true),
        Amd64Op::Imul2 { dst, .. } | Amd64Op::Imul3 { dst, .. } => {
            (PureNative, 0, FLAG_CF | FLAG_OF, rsp_eq(dst), false)
        }
        Amd64Op::Imul2M { dst, .. } | Amd64Op::Imul3M { dst, .. } => {
            (CheckedRead, 0, FLAG_CF | FLAG_OF, rsp_eq(dst), true)
        }
        Amd64Op::Mul1 { addr, .. } | Amd64Op::Imul1 { addr, .. } => (
            if addr.is_some() {
                CheckedRead
            } else {
                PureNative
            },
            0,
            FLAG_CF | FLAG_OF,
            false,
            addr.is_some(),
        ),
        Amd64Op::Div1 { addr, .. } | Amd64Op::Idiv1 { addr, .. } => (
            if addr.is_some() {
                CheckedRead
            } else {
                PureNative
            },
            0,
            0,
            false,
            true,
        ),
        Amd64Op::ShiftImm { op, dst, count } => {
            let masked = if dst.width == OperandWidth::Bits64 {
                count & 63
            } else {
                count & 31
            };
            let wf = if masked == 0 {
                0
            } else if matches!(op, Amd64Shift::Rol | Amd64Shift::Ror) {
                if masked == 1 {
                    FLAG_CF | FLAG_OF
                } else {
                    FLAG_CF
                }
            } else {
                ARITH_FLAGS
            };
            (PureNative, 0, wf, rsp_eq(dst), false)
        }
        Amd64Op::ShiftCl { dst, .. } => (PureNative, ARITH_FLAGS, 0, rsp_eq(dst), false),
        Amd64Op::ShiftMImm {
            op, width, count, ..
        } => {
            let masked = if *width == OperandWidth::Bits64 {
                count & 63
            } else {
                count & 31
            };
            let wf = if masked == 0 {
                0
            } else if matches!(op, Amd64Shift::Rol | Amd64Shift::Ror) {
                if masked == 1 {
                    FLAG_CF | FLAG_OF
                } else {
                    FLAG_CF
                }
            } else {
                ARITH_FLAGS
            };
            (CheckedReadWrite, 0, wf, false, true)
        }
        Amd64Op::ShiftMCl { .. } => (CheckedReadWrite, ARITH_FLAGS, 0, false, true),
        Amd64Op::BitTestR { op, dst, .. } => (
            PureNative,
            0,
            FLAG_CF,
            !matches!(op, Amd64BitTest::Bt) && rsp_eq(dst),
            false,
        ),
        Amd64Op::BitTestMImm { op, .. } => (
            if matches!(op, Amd64BitTest::Bt) {
                CheckedRead
            } else {
                CheckedReadWrite
            },
            0,
            FLAG_CF,
            false,
            true,
        ),
        Amd64Op::BitScan {
            dst,
            addr,
            tzcnt,
            lzcnt,
            ..
        } => (
            if addr.is_some() {
                CheckedRead
            } else {
                PureNative
            },
            0,
            if *tzcnt || *lzcnt {
                FLAG_ZF | FLAG_CF
            } else {
                FLAG_ZF
            },
            rsp_eq(dst),
            addr.is_some(),
        ),
        Amd64Op::StringOp { .. } => (Dynamic, 0, 0, false, true),
        Amd64Op::PushR(_) | Amd64Op::PushImm(_) => (CheckedWrite, 0, 0, true, true),
        Amd64Op::PushM { .. } | Amd64Op::PopM { .. } => (CheckedReadWrite, 0, 0, true, true),
        Amd64Op::PopR(_) => (CheckedRead, 0, 0, true, true),
        Amd64Op::Jcc { cc, .. } => (PureNative, cc.flags_read(), 0, false, false),
        Amd64Op::JmpRel { .. } | Amd64Op::JmpIndR(_) => (PureNative, 0, 0, false, false),
        Amd64Op::JmpIndM(_) => (CheckedRead, 0, 0, false, true),
        Amd64Op::CallRel { .. } | Amd64Op::CallIndR(_) => (CheckedWrite, 0, 0, true, true),
        Amd64Op::CallIndM(_) => (CheckedReadWrite, 0, 0, true, true),
        Amd64Op::Ret { .. } => (CheckedRead, 0, 0, true, true),
        Amd64Op::Nop | Amd64Op::Fence | Amd64Op::Rdtsc | Amd64Op::Cpuid => {
            (PureNative, 0, 0, false, false)
        }
        Amd64Op::FlagOp(flag) => match flag {
            Amd64FlagOp::Clc | Amd64FlagOp::Stc => (PureNative, 0, FLAG_CF, false, false),
            Amd64FlagOp::Cmc => (PureNative, FLAG_CF, FLAG_CF, false, false),
            Amd64FlagOp::Cld | Amd64FlagOp::Std => (PureNative, 0, 0, false, false),
        },
        Amd64Op::SseMove { dst_xmm, addr, .. } => {
            if addr.is_none() {
                (PureNative, 0, 0, false, false)
            } else if dst_xmm.is_some() {
                (CheckedRead, 0, 0, false, true)
            } else {
                (CheckedWrite, 0, 0, false, true)
            }
        }
        Amd64Op::SseMovGpr { to_xmm, gpr, .. } => (PureNative, 0, 0, !to_xmm && rsp_eq(gpr), false),
        Amd64Op::SseMaskMove { .. } => (CheckedWrite, 0, 0, false, true),
        Amd64Op::SsePackedCmp { src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            (
                if mem { CheckedRead } else { PureNative },
                0,
                0,
                false,
                true,
            )
        }
        Amd64Op::SseArith { src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            (
                if mem { CheckedRead } else { PureNative },
                0,
                0,
                false,
                true,
            )
        }
        Amd64Op::SseLogic { src, .. } | Amd64Op::SseIntArith { src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            (if mem { CheckedRead } else { PureNative }, 0, 0, false, mem)
        }
        Amd64Op::SseExtractWord { dst, .. } | Amd64Op::SseByteMask { dst, .. } => {
            (PureNative, 0, 0, rsp_eq(dst), false)
        }
        Amd64Op::SseInsertWord { src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            (if mem { CheckedRead } else { PureNative }, 0, 0, false, mem)
        }
        Amd64Op::SseCmp { src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            (
                if mem { CheckedRead } else { PureNative },
                0,
                ARITH_FLAGS,
                false,
                true,
            )
        }
        Amd64Op::SseCvt { dst, src, .. } => {
            let mem = matches!(src, Amd64SseOperand::Mem(_));
            let mod_rsp = matches!(dst, Amd64SseOperand::Gpr(r) if r.index == 4);
            (
                if mem { CheckedRead } else { PureNative },
                0,
                0,
                mod_rsp,
                true,
            )
        }
    }
}

fn gpr_info(reg: Register) -> Option<Amd64Reg> {
    let (index, width, high_byte) = match reg {
        Register::AL => (0, OperandWidth::Bits8, false),
        Register::CL => (1, OperandWidth::Bits8, false),
        Register::DL => (2, OperandWidth::Bits8, false),
        Register::BL => (3, OperandWidth::Bits8, false),
        Register::SPL => (4, OperandWidth::Bits8, false),
        Register::BPL => (5, OperandWidth::Bits8, false),
        Register::SIL => (6, OperandWidth::Bits8, false),
        Register::DIL => (7, OperandWidth::Bits8, false),
        Register::R8L => (8, OperandWidth::Bits8, false),
        Register::R9L => (9, OperandWidth::Bits8, false),
        Register::R10L => (10, OperandWidth::Bits8, false),
        Register::R11L => (11, OperandWidth::Bits8, false),
        Register::R12L => (12, OperandWidth::Bits8, false),
        Register::R13L => (13, OperandWidth::Bits8, false),
        Register::R14L => (14, OperandWidth::Bits8, false),
        Register::R15L => (15, OperandWidth::Bits8, false),
        Register::AH => (0, OperandWidth::Bits8, true),
        Register::CH => (1, OperandWidth::Bits8, true),
        Register::DH => (2, OperandWidth::Bits8, true),
        Register::BH => (3, OperandWidth::Bits8, true),

        Register::AX => (0, OperandWidth::Bits16, false),
        Register::CX => (1, OperandWidth::Bits16, false),
        Register::DX => (2, OperandWidth::Bits16, false),
        Register::BX => (3, OperandWidth::Bits16, false),
        Register::SP => (4, OperandWidth::Bits16, false),
        Register::BP => (5, OperandWidth::Bits16, false),
        Register::SI => (6, OperandWidth::Bits16, false),
        Register::DI => (7, OperandWidth::Bits16, false),
        Register::R8W => (8, OperandWidth::Bits16, false),
        Register::R9W => (9, OperandWidth::Bits16, false),
        Register::R10W => (10, OperandWidth::Bits16, false),
        Register::R11W => (11, OperandWidth::Bits16, false),
        Register::R12W => (12, OperandWidth::Bits16, false),
        Register::R13W => (13, OperandWidth::Bits16, false),
        Register::R14W => (14, OperandWidth::Bits16, false),
        Register::R15W => (15, OperandWidth::Bits16, false),

        Register::EAX => (0, OperandWidth::Bits32, false),
        Register::ECX => (1, OperandWidth::Bits32, false),
        Register::EDX => (2, OperandWidth::Bits32, false),
        Register::EBX => (3, OperandWidth::Bits32, false),
        Register::ESP => (4, OperandWidth::Bits32, false),
        Register::EBP => (5, OperandWidth::Bits32, false),
        Register::ESI => (6, OperandWidth::Bits32, false),
        Register::EDI => (7, OperandWidth::Bits32, false),
        Register::R8D => (8, OperandWidth::Bits32, false),
        Register::R9D => (9, OperandWidth::Bits32, false),
        Register::R10D => (10, OperandWidth::Bits32, false),
        Register::R11D => (11, OperandWidth::Bits32, false),
        Register::R12D => (12, OperandWidth::Bits32, false),
        Register::R13D => (13, OperandWidth::Bits32, false),
        Register::R14D => (14, OperandWidth::Bits32, false),
        Register::R15D => (15, OperandWidth::Bits32, false),

        Register::RAX => (0, OperandWidth::Bits64, false),
        Register::RCX => (1, OperandWidth::Bits64, false),
        Register::RDX => (2, OperandWidth::Bits64, false),
        Register::RBX => (3, OperandWidth::Bits64, false),
        Register::RSP => (4, OperandWidth::Bits64, false),
        Register::RBP => (5, OperandWidth::Bits64, false),
        Register::RSI => (6, OperandWidth::Bits64, false),
        Register::RDI => (7, OperandWidth::Bits64, false),
        Register::R8 => (8, OperandWidth::Bits64, false),
        Register::R9 => (9, OperandWidth::Bits64, false),
        Register::R10 => (10, OperandWidth::Bits64, false),
        Register::R11 => (11, OperandWidth::Bits64, false),
        Register::R12 => (12, OperandWidth::Bits64, false),
        Register::R13 => (13, OperandWidth::Bits64, false),
        Register::R14 => (14, OperandWidth::Bits64, false),
        Register::R15 => (15, OperandWidth::Bits64, false),
        _ => return None,
    };
    Some(Amd64Reg {
        index,
        width,
        high_byte,
    })
}

fn xmm_index(reg: Register) -> Option<u8> {
    let idx = match reg {
        Register::XMM0 => 0,
        Register::XMM1 => 1,
        Register::XMM2 => 2,
        Register::XMM3 => 3,
        Register::XMM4 => 4,
        Register::XMM5 => 5,
        Register::XMM6 => 6,
        Register::XMM7 => 7,
        Register::XMM8 => 8,
        Register::XMM9 => 9,
        Register::XMM10 => 10,
        Register::XMM11 => 11,
        Register::XMM12 => 12,
        Register::XMM13 => 13,
        Register::XMM14 => 14,
        Register::XMM15 => 15,
        _ => return None,
    };
    Some(idx)
}

fn mem_addr(insn: &Instruction, ignore_segment: bool) -> Option<Amd64Addr> {
    let seg = insn.segment_prefix();
    let gs_relative = match seg {
        Register::None => false,
        Register::GS => !ignore_segment,
        _ if ignore_segment => false,
        _ => return None,
    };
    if insn.is_ip_rel_memory_operand() {
        return Some(Amd64Addr {
            base: None,
            index: None,
            scale: 1,
            disp: insn.memory_displacement64() as i64,
            rip_relative: true,
            gs_relative,
            addr32: insn.memory_base() == Register::EIP,
        });
    }
    let mut addr32 = false;
    let mut addr64 = false;
    let base = match insn.memory_base() {
        Register::None => None,
        r => {
            let info = gpr_info(r)?;
            match info.width {
                OperandWidth::Bits64 => addr64 = true,
                OperandWidth::Bits32 => addr32 = true,
                _ => return None,
            }
            Some(info.index)
        }
    };
    let index = match insn.memory_index() {
        Register::None => None,
        r => {
            let info = gpr_info(r)?;
            match info.width {
                OperandWidth::Bits64 => addr64 = true,
                OperandWidth::Bits32 => addr32 = true,
                _ => return None,
            }
            Some(info.index)
        }
    };
    if addr32 && addr64 {
        return None;
    }
    Some(Amd64Addr {
        base,
        index,
        scale: insn.memory_index_scale() as u8,
        disp: insn.memory_displacement64() as i64,
        rip_relative: false,
        gs_relative,
        addr32,
    })
}

fn mem_width(insn: &Instruction) -> Option<OperandWidth> {
    OperandWidth::from_bytes(insn.memory_size().size() as u8)
}

fn imm_value(insn: &Instruction, op_idx: u32) -> Option<u64> {
    match insn.op_kind(op_idx) {
        OpKind::Immediate8
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => Some(insn.immediate(op_idx)),
        _ => None,
    }
}

fn packed_int_kind(insn: &Instruction) -> Option<Amd64SseIntKind> {
    use Amd64SseIntKind as K;
    use Mnemonic as M;
    Some(match insn.mnemonic() {
        M::Paddb => K::Same(Same::Add, 0),
        M::Paddw => K::Same(Same::Add, 1),
        M::Paddd => K::Same(Same::Add, 2),
        M::Paddq => K::Same(Same::Add, 3),
        M::Psubb => K::Same(Same::Sub, 0),
        M::Psubw => K::Same(Same::Sub, 1),
        M::Psubd => K::Same(Same::Sub, 2),
        M::Psubq => K::Same(Same::Sub, 3),
        M::Paddsb => K::Same(Same::Sqadd, 0),
        M::Paddsw => K::Same(Same::Sqadd, 1),
        M::Psubsb => K::Same(Same::Sqsub, 0),
        M::Psubsw => K::Same(Same::Sqsub, 1),
        M::Paddusb => K::Same(Same::Uqadd, 0),
        M::Paddusw => K::Same(Same::Uqadd, 1),
        M::Psubusb => K::Same(Same::Uqsub, 0),
        M::Psubusw => K::Same(Same::Uqsub, 1),
        M::Pavgb => K::Same(Same::Urhadd, 0),
        M::Pavgw => K::Same(Same::Urhadd, 1),
        M::Pcmpeqb => K::Same(Same::Cmeq, 0),
        M::Pcmpeqw => K::Same(Same::Cmeq, 1),
        M::Pcmpeqd => K::Same(Same::Cmeq, 2),
        M::Pcmpgtb => K::Same(Same::Cmgt, 0),
        M::Pcmpgtw => K::Same(Same::Cmgt, 1),
        M::Pcmpgtd => K::Same(Same::Cmgt, 2),
        M::Pmullw => K::Same(Same::Mul, 1),
        M::Pmulld => K::Same(Same::Mul, 2),
        M::Pmulhw => K::MulHigh(true),
        M::Pmulhuw => K::MulHigh(false),
        M::Pmaddwd => K::MulAdd,
        M::Pmaddubsw => K::MulAddBytes,
        M::Pmulhrsw => K::MulHighRound,
        M::Psadbw => K::SadBytes,
        M::Pshufb => K::ShuffleBytes,
        M::Palignr => K::Align(insn.immediate8()),
        M::Pminub => K::Same(Same::Umin, 0),
        M::Pmaxub => K::Same(Same::Umax, 0),
        M::Pminsw => K::Same(Same::Smin, 1),
        M::Pmaxsw => K::Same(Same::Smax, 1),
        M::Punpcklbw => K::Unpack(Permute::Zip1, 0),
        M::Punpcklwd => K::Unpack(Permute::Zip1, 1),
        M::Punpckldq | M::Unpcklps => K::Unpack(Permute::Zip1, 2),
        M::Punpcklqdq | M::Unpcklpd => K::Unpack(Permute::Zip1, 3),
        M::Movlhps if insn.code() == Code::Movlhps_xmm_xmm => K::Unpack(Permute::Zip1, 3),
        M::Movhlps if insn.code() == Code::Movhlps_xmm_xmm => K::Movhlps,
        M::Punpckhbw => K::Unpack(Permute::Zip2, 0),
        M::Punpckhwd => K::Unpack(Permute::Zip2, 1),
        M::Punpckhdq | M::Unpckhps => K::Unpack(Permute::Zip2, 2),
        M::Punpckhqdq | M::Unpckhpd => K::Unpack(Permute::Zip2, 3),
        M::Shufps => K::Shufps(insn.immediate8()),
        M::Pshufd => K::Pshufd(insn.immediate8()),
        M::Pshuflw => K::Pshuflw(insn.immediate8()),
        M::Pshufhw => K::Pshufhw(insn.immediate8()),
        M::Packsswb => K::Pack(Narrowing::Sqxtn, 0),
        M::Packssdw => K::Pack(Narrowing::Sqxtn, 1),
        M::Packuswb => K::Pack(Narrowing::Sqxtun, 0),
        M::Psllw if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Shl, 1, insn.immediate8())
        }
        M::Pslld if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Shl, 2, insn.immediate8())
        }
        M::Psllq if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Shl, 3, insn.immediate8())
        }
        M::Psraw if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Sshr, 1, insn.immediate8())
        }
        M::Psrad if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Sshr, 2, insn.immediate8())
        }
        M::Psrlw if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Ushr, 1, insn.immediate8())
        }
        M::Psrld if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Ushr, 2, insn.immediate8())
        }
        M::Psrlq if insn.op1_kind() == OpKind::Immediate8 => {
            K::Shift(ShiftImm::Ushr, 3, insn.immediate8())
        }
        M::Psllw => K::ShiftBy(ShiftImm::Shl, 1),
        M::Pslld => K::ShiftBy(ShiftImm::Shl, 2),
        M::Psllq => K::ShiftBy(ShiftImm::Shl, 3),
        M::Psraw => K::ShiftBy(ShiftImm::Sshr, 1),
        M::Psrad => K::ShiftBy(ShiftImm::Sshr, 2),
        M::Psrlw => K::ShiftBy(ShiftImm::Ushr, 1),
        M::Psrld => K::ShiftBy(ShiftImm::Ushr, 2),
        M::Psrlq => K::ShiftBy(ShiftImm::Ushr, 3),
        M::Pslldq if insn.op1_kind() == OpKind::Immediate8 => {
            K::ShiftBytes(true, insn.immediate8())
        }
        M::Psrldq if insn.op1_kind() == OpKind::Immediate8 => {
            K::ShiftBytes(false, insn.immediate8())
        }
        _ => return None,
    })
}

fn decode_op(insn: &Instruction, raw: &[u8]) -> Option<Amd64Op> {
    if insn.has_xacquire_prefix() || insn.has_xrelease_prefix() {
        return None;
    }
    let has_lock = insn.has_lock_prefix();
    let has_rep = insn.has_rep_prefix();
    let has_repne = insn.has_repne_prefix();
    if (has_lock && (has_rep || has_repne)) || (has_rep && has_repne) {
        return None;
    }
    if has_repne {
        match insn.mnemonic() {
            Mnemonic::Ret
            | Mnemonic::Jmp
            | Mnemonic::Call
            | Mnemonic::Jo
            | Mnemonic::Jno
            | Mnemonic::Jb
            | Mnemonic::Jae
            | Mnemonic::Je
            | Mnemonic::Jne
            | Mnemonic::Jbe
            | Mnemonic::Ja
            | Mnemonic::Js
            | Mnemonic::Jns
            | Mnemonic::Jp
            | Mnemonic::Jnp
            | Mnemonic::Jl
            | Mnemonic::Jge
            | Mnemonic::Jle
            | Mnemonic::Jg => {}
            _ => return None,
        }
    }
    if has_rep
        && !matches!(
            insn.mnemonic(),
            Mnemonic::Ret
                | Mnemonic::Stosb
                | Mnemonic::Stosw
                | Mnemonic::Stosd
                | Mnemonic::Stosq
                | Mnemonic::Movsb
                | Mnemonic::Movsw
                | Mnemonic::Movsd
                | Mnemonic::Movsq
        )
    {
        return None;
    }
    if has_lock {
        let lock_mem_ok = match insn.mnemonic() {
            Mnemonic::Add
            | Mnemonic::Or
            | Mnemonic::Adc
            | Mnemonic::Sbb
            | Mnemonic::And
            | Mnemonic::Sub
            | Mnemonic::Xor
            | Mnemonic::Inc
            | Mnemonic::Dec
            | Mnemonic::Neg
            | Mnemonic::Not
            | Mnemonic::Xadd
            | Mnemonic::Cmpxchg => insn.op0_kind() == OpKind::Memory,
            Mnemonic::Xchg => {
                insn.op0_kind() == OpKind::Memory || insn.op1_kind() == OpKind::Memory
            }
            _ => false,
        };
        if !lock_mem_ok {
            return None;
        }
    }
    // Keep standalone REX-prefixed direct call fallback behavior deterministic.
    if matches!(insn.mnemonic(), Mnemonic::Call) && raw.first() == Some(&0x40) {
        return None;
    }

    match insn.mnemonic() {
        // Cache hints do not access guest memory. Non-temporal writes below
        // retain the same permission and alignment checks as ordinary stores.
        Mnemonic::Nop
        | Mnemonic::Prefetchw
        | Mnemonic::Prefetchnta
        | Mnemonic::Prefetcht0
        | Mnemonic::Prefetcht1
        | Mnemonic::Prefetcht2 => Some(Amd64Op::Nop),
        Mnemonic::Pause | Mnemonic::Lfence | Mnemonic::Sfence | Mnemonic::Mfence => {
            Some(Amd64Op::Fence)
        }
        Mnemonic::Clc => Some(Amd64Op::FlagOp(Amd64FlagOp::Clc)),
        Mnemonic::Stc => Some(Amd64Op::FlagOp(Amd64FlagOp::Stc)),
        Mnemonic::Cmc => Some(Amd64Op::FlagOp(Amd64FlagOp::Cmc)),
        Mnemonic::Cld => Some(Amd64Op::FlagOp(Amd64FlagOp::Cld)),
        Mnemonic::Std => Some(Amd64Op::FlagOp(Amd64FlagOp::Std)),
        Mnemonic::Rdtsc => Some(Amd64Op::Rdtsc),
        Mnemonic::Cpuid => Some(Amd64Op::Cpuid),

        Mnemonic::Cbw => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cbw)),
        Mnemonic::Cwde => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cwde)),
        Mnemonic::Cdqe => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cdqe)),
        Mnemonic::Cwd => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cwd)),
        Mnemonic::Cdq => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cdq)),
        Mnemonic::Cqo => Some(Amd64Op::SignExtendAcc(Amd64SignExtend::Cqo)),

        Mnemonic::Bswap => Some(Amd64Op::Bswap(gpr_info(insn.op0_register())?)),

        Mnemonic::Mov | Mnemonic::Movnti => match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Register) => Some(Amd64Op::MovRR {
                dst: gpr_info(insn.op0_register())?,
                src: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Register, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::MovRImm {
                dst: gpr_info(insn.op0_register())?,
                imm: imm_value(insn, 1)?,
            }),
            (OpKind::Register, OpKind::Memory) => Some(Amd64Op::MovRM {
                dst: gpr_info(insn.op0_register())?,
                addr: mem_addr(insn, false)?,
            }),
            (OpKind::Memory, OpKind::Register) => Some(Amd64Op::MovMR {
                addr: mem_addr(insn, false)?,
                src: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Memory, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::MovMImm {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
                imm: imm_value(insn, 1)?,
            }),
            _ => None,
        },
        Mnemonic::Movzx => {
            let dst = gpr_info(insn.op0_register())?;
            match insn.op1_kind() {
                OpKind::Register => {
                    let src = gpr_info(insn.op1_register())?;
                    Some(Amd64Op::Movzx {
                        dst,
                        src: Some(src),
                        addr: None,
                        src_width: src.width,
                    })
                }
                OpKind::Memory => Some(Amd64Op::Movzx {
                    dst,
                    src: None,
                    addr: Some(mem_addr(insn, false)?),
                    src_width: mem_width(insn)?,
                }),
                _ => None,
            }
        }
        Mnemonic::Movsx | Mnemonic::Movsxd => {
            let dst = gpr_info(insn.op0_register())?;
            match insn.op1_kind() {
                OpKind::Register => {
                    let src = gpr_info(insn.op1_register())?;
                    Some(Amd64Op::Movsx {
                        dst,
                        src: Some(src),
                        addr: None,
                        src_width: src.width,
                    })
                }
                OpKind::Memory => Some(Amd64Op::Movsx {
                    dst,
                    src: None,
                    addr: Some(mem_addr(insn, false)?),
                    src_width: mem_width(insn)?,
                }),
                _ => None,
            }
        }
        Mnemonic::Lea => {
            let dst = gpr_info(insn.op0_register())?;
            if dst.width == OperandWidth::Bits8 {
                return None;
            }
            Some(Amd64Op::Lea {
                dst,
                addr: mem_addr(insn, true)?,
            })
        }
        Mnemonic::Xchg => match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Register) => Some(Amd64Op::XchgRR {
                dst: gpr_info(insn.op0_register())?,
                src: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Memory, OpKind::Register) => Some(Amd64Op::XchgMR {
                addr: mem_addr(insn, false)?,
                reg: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Register, OpKind::Memory) => Some(Amd64Op::XchgMR {
                addr: mem_addr(insn, false)?,
                reg: gpr_info(insn.op0_register())?,
            }),
            _ => None,
        },
        Mnemonic::Xadd => match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Register) => Some(Amd64Op::XaddRR {
                dst: gpr_info(insn.op0_register())?,
                src: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Memory, OpKind::Register) => Some(Amd64Op::XaddMR {
                addr: mem_addr(insn, false)?,
                reg: gpr_info(insn.op1_register())?,
            }),
            _ => None,
        },
        Mnemonic::Cmpxchg => match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Register) => Some(Amd64Op::CmpxchgRR {
                dst: gpr_info(insn.op0_register())?,
                src: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Memory, OpKind::Register) => Some(Amd64Op::CmpxchgMR {
                addr: mem_addr(insn, false)?,
                src: gpr_info(insn.op1_register())?,
            }),
            _ => None,
        },
        Mnemonic::Stosb
        | Mnemonic::Stosw
        | Mnemonic::Stosd
        | Mnemonic::Stosq
        | Mnemonic::Movsb
        | Mnemonic::Movsw
        | Mnemonic::Movsd
        | Mnemonic::Movsq
            if matches!(
                insn.code(),
                Code::Stosb_m8_AL
                    | Code::Stosw_m16_AX
                    | Code::Stosd_m32_EAX
                    | Code::Stosq_m64_RAX
                    | Code::Movsb_m8_m8
                    | Code::Movsw_m16_m16
                    | Code::Movsd_m32_m32
                    | Code::Movsq_m64_m64
            ) =>
        {
            let addr64 = matches!(insn.op0_kind(), OpKind::MemorySegRSI | OpKind::MemoryESRDI)
                || matches!(insn.op1_kind(), OpKind::MemorySegRSI | OpKind::MemoryESRDI);
            if !addr64 {
                return None;
            }
            let (kind, width) = match insn.code() {
                Code::Stosb_m8_AL => (Amd64StringKind::Stos, 1),
                Code::Stosw_m16_AX => (Amd64StringKind::Stos, 2),
                Code::Stosd_m32_EAX => (Amd64StringKind::Stos, 4),
                Code::Stosq_m64_RAX => (Amd64StringKind::Stos, 8),
                Code::Movsb_m8_m8 => (Amd64StringKind::Movs, 1),
                Code::Movsw_m16_m16 => (Amd64StringKind::Movs, 2),
                Code::Movsd_m32_m32 => (Amd64StringKind::Movs, 4),
                Code::Movsq_m64_m64 => (Amd64StringKind::Movs, 8),
                _ => unreachable!(),
            };
            if kind == Amd64StringKind::Movs
                && matches!(insn.memory_segment(), Register::FS | Register::GS)
            {
                return None;
            }
            Some(Amd64Op::StringOp {
                kind,
                width,
                repeated: has_rep,
            })
        }

        Mnemonic::Add
        | Mnemonic::Or
        | Mnemonic::Adc
        | Mnemonic::Sbb
        | Mnemonic::And
        | Mnemonic::Sub
        | Mnemonic::Xor
        | Mnemonic::Cmp => {
            let op = match insn.mnemonic() {
                Mnemonic::Add => Amd64Alu::Add,
                Mnemonic::Or => Amd64Alu::Or,
                Mnemonic::Adc => Amd64Alu::Adc,
                Mnemonic::Sbb => Amd64Alu::Sbb,
                Mnemonic::And => Amd64Alu::And,
                Mnemonic::Sub => Amd64Alu::Sub,
                Mnemonic::Xor => Amd64Alu::Xor,
                Mnemonic::Cmp => Amd64Alu::Cmp,
                _ => unreachable!(),
            };
            match (insn.op0_kind(), insn.op1_kind()) {
                (OpKind::Register, OpKind::Register) => Some(Amd64Op::AluRR {
                    op,
                    dst: gpr_info(insn.op0_register())?,
                    src: gpr_info(insn.op1_register())?,
                }),
                (OpKind::Register, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::AluRImm {
                    op,
                    dst: gpr_info(insn.op0_register())?,
                    imm: imm_value(insn, 1)?,
                }),
                (OpKind::Register, OpKind::Memory) => Some(Amd64Op::AluRM {
                    op,
                    dst: gpr_info(insn.op0_register())?,
                    addr: mem_addr(insn, false)?,
                }),
                (OpKind::Memory, OpKind::Register) => Some(Amd64Op::AluMR {
                    op,
                    addr: mem_addr(insn, false)?,
                    src: gpr_info(insn.op1_register())?,
                }),
                (OpKind::Memory, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::AluMImm {
                    op,
                    addr: mem_addr(insn, false)?,
                    width: mem_width(insn)?,
                    imm: imm_value(insn, 1)?,
                }),
                _ => None,
            }
        }
        Mnemonic::Test => match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Register) => Some(Amd64Op::TestRR {
                lhs: gpr_info(insn.op0_register())?,
                rhs: gpr_info(insn.op1_register())?,
            }),
            (OpKind::Register, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::TestRImm {
                lhs: gpr_info(insn.op0_register())?,
                imm: imm_value(insn, 1)?,
            }),
            (OpKind::Memory, OpKind::Register) => Some(Amd64Op::TestRM {
                lhs: gpr_info(insn.op1_register())?,
                addr: mem_addr(insn, false)?,
            }),
            (OpKind::Memory, _) if imm_value(insn, 1).is_some() => Some(Amd64Op::TestMImm {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
                imm: imm_value(insn, 1)?,
            }),
            _ => None,
        },
        Mnemonic::Inc => match insn.op0_kind() {
            OpKind::Register => Some(Amd64Op::IncR(gpr_info(insn.op0_register())?)),
            OpKind::Memory => Some(Amd64Op::IncM {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Dec => match insn.op0_kind() {
            OpKind::Register => Some(Amd64Op::DecR(gpr_info(insn.op0_register())?)),
            OpKind::Memory => Some(Amd64Op::DecM {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Neg => match insn.op0_kind() {
            OpKind::Register => Some(Amd64Op::NegR(gpr_info(insn.op0_register())?)),
            OpKind::Memory => Some(Amd64Op::NegM {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Not => match insn.op0_kind() {
            OpKind::Register => Some(Amd64Op::NotR(gpr_info(insn.op0_register())?)),
            OpKind::Memory => Some(Amd64Op::NotM {
                addr: mem_addr(insn, false)?,
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Imul => match insn.op_count() {
            1 => match insn.op0_kind() {
                OpKind::Register => {
                    let src = gpr_info(insn.op0_register())?;
                    Some(Amd64Op::Imul1 {
                        src: Some(src),
                        addr: None,
                        width: src.width,
                    })
                }
                OpKind::Memory => Some(Amd64Op::Imul1 {
                    src: None,
                    addr: Some(mem_addr(insn, false)?),
                    width: mem_width(insn)?,
                }),
                _ => None,
            },
            2 => {
                let dst = gpr_info(insn.op0_register())?;
                match insn.op1_kind() {
                    OpKind::Register => Some(Amd64Op::Imul2 {
                        dst,
                        src: gpr_info(insn.op1_register())?,
                    }),
                    OpKind::Memory => Some(Amd64Op::Imul2M {
                        dst,
                        addr: mem_addr(insn, false)?,
                    }),
                    _ => None,
                }
            }
            3 => {
                let dst = gpr_info(insn.op0_register())?;
                let imm = imm_value(insn, 2)? as i64;
                match insn.op1_kind() {
                    OpKind::Register => Some(Amd64Op::Imul3 {
                        dst,
                        src: gpr_info(insn.op1_register())?,
                        imm,
                    }),
                    OpKind::Memory => Some(Amd64Op::Imul3M {
                        dst,
                        addr: mem_addr(insn, false)?,
                        imm,
                    }),
                    _ => None,
                }
            }
            _ => None,
        },
        Mnemonic::Mul => match insn.op0_kind() {
            OpKind::Register => {
                let src = gpr_info(insn.op0_register())?;
                Some(Amd64Op::Mul1 {
                    src: Some(src),
                    addr: None,
                    width: src.width,
                })
            }
            OpKind::Memory => Some(Amd64Op::Mul1 {
                src: None,
                addr: Some(mem_addr(insn, false)?),
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Div => match insn.op0_kind() {
            OpKind::Register => {
                let src = gpr_info(insn.op0_register())?;
                Some(Amd64Op::Div1 {
                    src: Some(src),
                    addr: None,
                    width: src.width,
                })
            }
            OpKind::Memory => Some(Amd64Op::Div1 {
                src: None,
                addr: Some(mem_addr(insn, false)?),
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Idiv => match insn.op0_kind() {
            OpKind::Register => {
                let src = gpr_info(insn.op0_register())?;
                Some(Amd64Op::Idiv1 {
                    src: Some(src),
                    addr: None,
                    width: src.width,
                })
            }
            OpKind::Memory => Some(Amd64Op::Idiv1 {
                src: None,
                addr: Some(mem_addr(insn, false)?),
                width: mem_width(insn)?,
            }),
            _ => None,
        },
        Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar | Mnemonic::Rol | Mnemonic::Ror => {
            let op = match insn.mnemonic() {
                Mnemonic::Shl => Amd64Shift::Shl,
                Mnemonic::Shr => Amd64Shift::Shr,
                Mnemonic::Sar => Amd64Shift::Sar,
                Mnemonic::Rol => Amd64Shift::Rol,
                Mnemonic::Ror => Amd64Shift::Ror,
                _ => unreachable!(),
            };
            match insn.op0_kind() {
                OpKind::Register => {
                    let dst = gpr_info(insn.op0_register())?;
                    match insn.op1_kind() {
                        OpKind::Register if insn.op1_register() == Register::CL => {
                            Some(Amd64Op::ShiftCl { op, dst })
                        }
                        _ => Some(Amd64Op::ShiftImm {
                            op,
                            dst,
                            count: imm_value(insn, 1)? as u8,
                        }),
                    }
                }
                OpKind::Memory => {
                    let addr = mem_addr(insn, false)?;
                    let width = mem_width(insn)?;
                    match insn.op1_kind() {
                        OpKind::Register if insn.op1_register() == Register::CL => {
                            Some(Amd64Op::ShiftMCl { op, addr, width })
                        }
                        _ => Some(Amd64Op::ShiftMImm {
                            op,
                            addr,
                            width,
                            count: imm_value(insn, 1)? as u8,
                        }),
                    }
                }
                _ => None,
            }
        }
        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
            let op = match insn.mnemonic() {
                Mnemonic::Bt => Amd64BitTest::Bt,
                Mnemonic::Bts => Amd64BitTest::Bts,
                Mnemonic::Btr => Amd64BitTest::Btr,
                Mnemonic::Btc => Amd64BitTest::Btc,
                _ => unreachable!(),
            };
            match insn.op0_kind() {
                OpKind::Register => {
                    let dst = gpr_info(insn.op0_register())?;
                    match insn.op1_kind() {
                        OpKind::Register => Some(Amd64Op::BitTestR {
                            op,
                            dst,
                            bit_reg: Some(gpr_info(insn.op1_register())?),
                            bit_imm: None,
                        }),
                        _ => Some(Amd64Op::BitTestR {
                            op,
                            dst,
                            bit_reg: None,
                            bit_imm: Some(imm_value(insn, 1)? as u8),
                        }),
                    }
                }
                OpKind::Memory if insn.op1_kind() == OpKind::Immediate8 => {
                    let width = mem_width(insn)?;
                    if width == OperandWidth::Bits8 {
                        return None;
                    }
                    Some(Amd64Op::BitTestMImm {
                        op,
                        addr: mem_addr(insn, false)?,
                        width,
                        bit_imm: insn.immediate8(),
                    })
                }
                _ => None,
            }
        }
        Mnemonic::Bsf | Mnemonic::Bsr | Mnemonic::Tzcnt | Mnemonic::Lzcnt => {
            if insn.op0_kind() != OpKind::Register {
                return None;
            }
            let dst = gpr_info(insn.op0_register())?;
            if dst.width == OperandWidth::Bits8 {
                return None;
            }
            let reverse = matches!(insn.mnemonic(), Mnemonic::Bsr | Mnemonic::Lzcnt);
            let tzcnt = insn.mnemonic() == Mnemonic::Tzcnt;
            let lzcnt = insn.mnemonic() == Mnemonic::Lzcnt;
            match insn.op1_kind() {
                OpKind::Register => Some(Amd64Op::BitScan {
                    dst,
                    src: Some(gpr_info(insn.op1_register())?),
                    addr: None,
                    reverse,
                    tzcnt,
                    lzcnt,
                }),
                OpKind::Memory => Some(Amd64Op::BitScan {
                    dst,
                    src: None,
                    addr: Some(mem_addr(insn, false)?),
                    reverse,
                    tzcnt,
                    lzcnt,
                }),
                _ => None,
            }
        }
        Mnemonic::Push => match insn.op0_kind() {
            OpKind::Register => {
                let reg = gpr_info(insn.op0_register())?;
                if matches!(reg.width, OperandWidth::Bits16 | OperandWidth::Bits64) {
                    Some(Amd64Op::PushR(reg))
                } else {
                    None
                }
            }
            OpKind::Memory => {
                let width = mem_width(insn)?;
                if matches!(width, OperandWidth::Bits16 | OperandWidth::Bits64) {
                    Some(Amd64Op::PushM {
                        addr: mem_addr(insn, false)?,
                        width,
                    })
                } else {
                    None
                }
            }
            _ => Some(Amd64Op::PushImm(imm_value(insn, 0)? as i64)),
        },
        Mnemonic::Pop => match insn.op0_kind() {
            OpKind::Register => {
                let reg = gpr_info(insn.op0_register())?;
                if matches!(reg.width, OperandWidth::Bits16 | OperandWidth::Bits64) {
                    Some(Amd64Op::PopR(reg))
                } else {
                    None
                }
            }
            OpKind::Memory => {
                let width = mem_width(insn)?;
                if matches!(width, OperandWidth::Bits16 | OperandWidth::Bits64) {
                    Some(Amd64Op::PopM {
                        addr: mem_addr(insn, false)?,
                        width,
                    })
                } else {
                    None
                }
            }
            _ => None,
        },

        Mnemonic::Jmp => match insn.op0_kind() {
            OpKind::NearBranch64 => Some(Amd64Op::JmpRel {
                target: insn.near_branch64(),
            }),
            OpKind::Register => {
                let r = gpr_info(insn.op0_register())?;
                (r.width == OperandWidth::Bits64).then_some(Amd64Op::JmpIndR(r.index))
            }
            OpKind::Memory => Some(Amd64Op::JmpIndM(mem_addr(insn, false)?)),
            _ => None,
        },
        Mnemonic::Call => match insn.op0_kind() {
            OpKind::NearBranch64 => Some(Amd64Op::CallRel {
                target: insn.near_branch64(),
            }),
            OpKind::Register => {
                let r = gpr_info(insn.op0_register())?;
                (r.width == OperandWidth::Bits64).then_some(Amd64Op::CallIndR(r.index))
            }
            OpKind::Memory => Some(Amd64Op::CallIndM(mem_addr(insn, false)?)),
            _ => None,
        },
        Mnemonic::Ret => {
            if insn.code() == Code::Retnq {
                Some(Amd64Op::Ret { pop_imm: 0 })
            } else if insn.code() == Code::Retnq_imm16 {
                Some(Amd64Op::Ret {
                    pop_imm: insn.immediate16(),
                })
            } else {
                None
            }
        }

        m if Amd64Cond::from_iced(insn.condition_code()).is_some() => {
            let cc = Amd64Cond::from_iced(insn.condition_code())?;
            match m {
                Mnemonic::Jo
                | Mnemonic::Jno
                | Mnemonic::Jb
                | Mnemonic::Jae
                | Mnemonic::Je
                | Mnemonic::Jne
                | Mnemonic::Jbe
                | Mnemonic::Ja
                | Mnemonic::Js
                | Mnemonic::Jns
                | Mnemonic::Jp
                | Mnemonic::Jnp
                | Mnemonic::Jl
                | Mnemonic::Jge
                | Mnemonic::Jle
                | Mnemonic::Jg => {
                    if insn.op0_kind() == OpKind::NearBranch64 {
                        Some(Amd64Op::Jcc {
                            cc,
                            target: insn.near_branch64(),
                        })
                    } else {
                        None
                    }
                }
                Mnemonic::Cmovo
                | Mnemonic::Cmovno
                | Mnemonic::Cmovb
                | Mnemonic::Cmovae
                | Mnemonic::Cmove
                | Mnemonic::Cmovne
                | Mnemonic::Cmovbe
                | Mnemonic::Cmova
                | Mnemonic::Cmovs
                | Mnemonic::Cmovns
                | Mnemonic::Cmovp
                | Mnemonic::Cmovnp
                | Mnemonic::Cmovl
                | Mnemonic::Cmovge
                | Mnemonic::Cmovle
                | Mnemonic::Cmovg => {
                    let dst = gpr_info(insn.op0_register())?;
                    match insn.op1_kind() {
                        OpKind::Register => Some(Amd64Op::CmovRR {
                            cc,
                            dst,
                            src: gpr_info(insn.op1_register())?,
                        }),
                        OpKind::Memory => Some(Amd64Op::CmovRM {
                            cc,
                            dst,
                            addr: mem_addr(insn, false)?,
                        }),
                        _ => None,
                    }
                }
                Mnemonic::Seto
                | Mnemonic::Setno
                | Mnemonic::Setb
                | Mnemonic::Setae
                | Mnemonic::Sete
                | Mnemonic::Setne
                | Mnemonic::Setbe
                | Mnemonic::Seta
                | Mnemonic::Sets
                | Mnemonic::Setns
                | Mnemonic::Setp
                | Mnemonic::Setnp
                | Mnemonic::Setl
                | Mnemonic::Setge
                | Mnemonic::Setle
                | Mnemonic::Setg => match insn.op0_kind() {
                    OpKind::Register => Some(Amd64Op::SetccR {
                        cc,
                        dst: gpr_info(insn.op0_register())?,
                    }),
                    OpKind::Memory => Some(Amd64Op::SetccM {
                        cc,
                        addr: mem_addr(insn, false)?,
                    }),
                    _ => None,
                },
                _ => None,
            }
        }

        // Legacy SSE / SSE2 scalar & packed operations.
        // MOVD/Q transfer the low 32/64-bit lane between XMM, GPR, and memory,
        // zero-extending XMM destinations and 32-bit GPR destinations.
        Mnemonic::Movd | Mnemonic::Movq => {
            let wide = insn.mnemonic() == Mnemonic::Movq;
            match (insn.op0_kind(), insn.op1_kind()) {
                (OpKind::Register, OpKind::Memory) => Some(Amd64Op::SseMove {
                    kind: if wide {
                        Amd64SseMoveKind::Movsd
                    } else {
                        Amd64SseMoveKind::Movss
                    },
                    dst_xmm: Some(xmm_index(insn.op0_register())?),
                    src_xmm: None,
                    addr: Some(mem_addr(insn, false)?),
                    aligned: false,
                }),
                (OpKind::Memory, OpKind::Register) => Some(Amd64Op::SseMove {
                    kind: if wide {
                        Amd64SseMoveKind::Movsd
                    } else {
                        Amd64SseMoveKind::Movss
                    },
                    dst_xmm: None,
                    src_xmm: Some(xmm_index(insn.op1_register())?),
                    addr: Some(mem_addr(insn, false)?),
                    aligned: false,
                }),
                (OpKind::Register, OpKind::Register) => {
                    if let (Some(d), Some(s)) = (
                        xmm_index(insn.op0_register()),
                        xmm_index(insn.op1_register()),
                    ) {
                        wide.then_some(Amd64Op::SseMove {
                            kind: Amd64SseMoveKind::MovqZeroHi,
                            dst_xmm: Some(d),
                            src_xmm: Some(s),
                            addr: None,
                            aligned: false,
                        })
                    } else if let Some(xmm) = xmm_index(insn.op0_register()) {
                        let gpr = gpr_info(insn.op1_register())?;
                        let want = if wide {
                            OperandWidth::Bits64
                        } else {
                            OperandWidth::Bits32
                        };
                        (gpr.width == want).then_some(Amd64Op::SseMovGpr {
                            to_xmm: true,
                            wide,
                            xmm,
                            gpr,
                        })
                    } else if let Some(xmm) = xmm_index(insn.op1_register()) {
                        let gpr = gpr_info(insn.op0_register())?;
                        let want = if wide {
                            OperandWidth::Bits64
                        } else {
                            OperandWidth::Bits32
                        };
                        (gpr.width == want).then_some(Amd64Op::SseMovGpr {
                            to_xmm: false,
                            wide,
                            xmm,
                            gpr,
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        Mnemonic::Movlps | Mnemonic::Movlpd | Mnemonic::Movhps | Mnemonic::Movhpd => {
            let kind = match insn.mnemonic() {
                Mnemonic::Movlps | Mnemonic::Movlpd => Amd64SseMoveKind::Movlps,
                Mnemonic::Movhps | Mnemonic::Movhpd => Amd64SseMoveKind::Movhps,
                _ => unreachable!(),
            };
            match (insn.op0_kind(), insn.op1_kind()) {
                (OpKind::Register, OpKind::Memory) => Some(Amd64Op::SseMove {
                    kind,
                    dst_xmm: Some(xmm_index(insn.op0_register())?),
                    src_xmm: None,
                    addr: Some(mem_addr(insn, false)?),
                    aligned: false,
                }),
                (OpKind::Memory, OpKind::Register) => Some(Amd64Op::SseMove {
                    kind,
                    dst_xmm: None,
                    src_xmm: Some(xmm_index(insn.op1_register())?),
                    addr: Some(mem_addr(insn, false)?),
                    aligned: false,
                }),
                _ => None,
            }
        }
        Mnemonic::Movss
        | Mnemonic::Movsd
        | Mnemonic::Movaps
        | Mnemonic::Movups
        | Mnemonic::Movapd
        | Mnemonic::Movupd
        | Mnemonic::Movdqa
        | Mnemonic::Movntps
        | Mnemonic::Movntpd
        | Mnemonic::Movntdq
        | Mnemonic::Movdqu
        | Mnemonic::Lddqu => {
            let (kind, aligned) = match insn.mnemonic() {
                Mnemonic::Movss => (Amd64SseMoveKind::Movss, false),
                Mnemonic::Movsd => (Amd64SseMoveKind::Movsd, false),
                Mnemonic::Movaps | Mnemonic::Movntps => (Amd64SseMoveKind::Movaps, true),
                Mnemonic::Movups => (Amd64SseMoveKind::Movups, false),
                Mnemonic::Movapd | Mnemonic::Movntpd => (Amd64SseMoveKind::Movapd, true),
                Mnemonic::Movupd => (Amd64SseMoveKind::Movupd, false),
                Mnemonic::Movdqa | Mnemonic::Movntdq => (Amd64SseMoveKind::Movdqa, true),
                Mnemonic::Movdqu | Mnemonic::Lddqu => (Amd64SseMoveKind::Movdqu, false),
                _ => unreachable!(),
            };
            match (insn.op0_kind(), insn.op1_kind()) {
                (OpKind::Register, OpKind::Register) => Some(Amd64Op::SseMove {
                    kind,
                    dst_xmm: Some(xmm_index(insn.op0_register())?),
                    src_xmm: Some(xmm_index(insn.op1_register())?),
                    addr: None,
                    aligned,
                }),
                (OpKind::Register, OpKind::Memory) => Some(Amd64Op::SseMove {
                    kind,
                    dst_xmm: Some(xmm_index(insn.op0_register())?),
                    src_xmm: None,
                    addr: Some(mem_addr(insn, false)?),
                    aligned,
                }),
                (OpKind::Memory, OpKind::Register) => Some(Amd64Op::SseMove {
                    kind,
                    dst_xmm: None,
                    src_xmm: Some(xmm_index(insn.op1_register())?),
                    addr: Some(mem_addr(insn, false)?),
                    aligned,
                }),
                _ => None,
            }
        }
        Mnemonic::Addss
        | Mnemonic::Subss
        | Mnemonic::Mulss
        | Mnemonic::Divss
        | Mnemonic::Sqrtss
        | Mnemonic::Rcpss
        | Mnemonic::Rsqrtss
        | Mnemonic::Minss
        | Mnemonic::Maxss
        | Mnemonic::Addsd
        | Mnemonic::Subsd
        | Mnemonic::Mulsd
        | Mnemonic::Divsd
        | Mnemonic::Sqrtsd
        | Mnemonic::Minsd
        | Mnemonic::Maxsd
        | Mnemonic::Addps
        | Mnemonic::Subps
        | Mnemonic::Mulps
        | Mnemonic::Divps
        | Mnemonic::Sqrtps
        | Mnemonic::Rcpps
        | Mnemonic::Rsqrtps
        | Mnemonic::Minps
        | Mnemonic::Maxps
        | Mnemonic::Addpd
        | Mnemonic::Subpd
        | Mnemonic::Mulpd
        | Mnemonic::Divpd
        | Mnemonic::Sqrtpd
        | Mnemonic::Minpd
        | Mnemonic::Maxpd => {
            let (kind, aligned) = match insn.mnemonic() {
                Mnemonic::Addss => (Amd64SseArithKind::Addss, false),
                Mnemonic::Subss => (Amd64SseArithKind::Subss, false),
                Mnemonic::Mulss => (Amd64SseArithKind::Mulss, false),
                Mnemonic::Divss => (Amd64SseArithKind::Divss, false),
                Mnemonic::Sqrtss => (Amd64SseArithKind::Sqrtss, false),
                Mnemonic::Rcpss => (Amd64SseArithKind::Rcpss, false),
                Mnemonic::Rsqrtss => (Amd64SseArithKind::Rsqrtss, false),
                Mnemonic::Minss => (Amd64SseArithKind::Minss, false),
                Mnemonic::Maxss => (Amd64SseArithKind::Maxss, false),
                Mnemonic::Addsd => (Amd64SseArithKind::Addsd, false),
                Mnemonic::Subsd => (Amd64SseArithKind::Subsd, false),
                Mnemonic::Mulsd => (Amd64SseArithKind::Mulsd, false),
                Mnemonic::Divsd => (Amd64SseArithKind::Divsd, false),
                Mnemonic::Sqrtsd => (Amd64SseArithKind::Sqrtsd, false),
                Mnemonic::Minsd => (Amd64SseArithKind::Minsd, false),
                Mnemonic::Maxsd => (Amd64SseArithKind::Maxsd, false),
                Mnemonic::Addps => (Amd64SseArithKind::Addps, true),
                Mnemonic::Subps => (Amd64SseArithKind::Subps, true),
                Mnemonic::Mulps => (Amd64SseArithKind::Mulps, true),
                Mnemonic::Divps => (Amd64SseArithKind::Divps, true),
                Mnemonic::Sqrtps => (Amd64SseArithKind::Sqrtps, true),
                Mnemonic::Rcpps => (Amd64SseArithKind::Rcpps, true),
                Mnemonic::Rsqrtps => (Amd64SseArithKind::Rsqrtps, true),
                Mnemonic::Minps => (Amd64SseArithKind::Minps, true),
                Mnemonic::Maxps => (Amd64SseArithKind::Maxps, true),
                Mnemonic::Addpd => (Amd64SseArithKind::Addpd, true),
                Mnemonic::Subpd => (Amd64SseArithKind::Subpd, true),
                Mnemonic::Mulpd => (Amd64SseArithKind::Mulpd, true),
                Mnemonic::Divpd => (Amd64SseArithKind::Divpd, true),
                Mnemonic::Sqrtpd => (Amd64SseArithKind::Sqrtpd, true),
                Mnemonic::Minpd => (Amd64SseArithKind::Minpd, true),
                Mnemonic::Maxpd => (Amd64SseArithKind::Maxpd, true),
                _ => unreachable!(),
            };
            let dst = xmm_index(insn.op0_register())?;
            let src = match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            };
            Some(Amd64Op::SseArith {
                kind,
                dst,
                src,
                aligned,
            })
        }
        Mnemonic::Xorps
        | Mnemonic::Andps
        | Mnemonic::Andnps
        | Mnemonic::Orps
        | Mnemonic::Xorpd
        | Mnemonic::Andpd
        | Mnemonic::Andnpd
        | Mnemonic::Orpd
        | Mnemonic::Pxor
        | Mnemonic::Pand
        | Mnemonic::Pandn
        | Mnemonic::Por => {
            let kind = match insn.mnemonic() {
                Mnemonic::Xorps => Amd64SseLogicKind::Xorps,
                Mnemonic::Andps => Amd64SseLogicKind::Andps,
                Mnemonic::Andnps => Amd64SseLogicKind::Andnps,
                Mnemonic::Orps => Amd64SseLogicKind::Orps,
                Mnemonic::Xorpd => Amd64SseLogicKind::Xorpd,
                Mnemonic::Andpd => Amd64SseLogicKind::Andpd,
                Mnemonic::Andnpd => Amd64SseLogicKind::Andnpd,
                Mnemonic::Orpd => Amd64SseLogicKind::Orpd,
                Mnemonic::Pxor => Amd64SseLogicKind::Pxor,
                Mnemonic::Pand => Amd64SseLogicKind::Pand,
                Mnemonic::Pandn => Amd64SseLogicKind::Pandn,
                Mnemonic::Por => Amd64SseLogicKind::Por,
                _ => unreachable!(),
            };
            let dst = xmm_index(insn.op0_register())?;
            let src = match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            };
            Some(Amd64Op::SseLogic {
                kind,
                dst,
                src,
                aligned: true,
            })
        }
        _ if let Some(kind) = packed_int_kind(insn) => {
            let dst = xmm_index(insn.op0_register())?;
            let src = match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                OpKind::Immediate8 => Amd64SseOperand::Xmm(dst),
                _ => return None,
            };
            Some(Amd64Op::SseIntArith {
                kind,
                dst,
                src,
                aligned: true,
            })
        }
        Mnemonic::Ucomiss | Mnemonic::Ucomisd | Mnemonic::Comiss | Mnemonic::Comisd => {
            let kind = match insn.mnemonic() {
                Mnemonic::Ucomiss => Amd64SseCmpKind::Ucomiss,
                Mnemonic::Ucomisd => Amd64SseCmpKind::Ucomisd,
                Mnemonic::Comiss => Amd64SseCmpKind::Comiss,
                Mnemonic::Comisd => Amd64SseCmpKind::Comisd,
                _ => unreachable!(),
            };
            let dst = xmm_index(insn.op0_register())?;
            let src = match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            };
            Some(Amd64Op::SseCmp { kind, dst, src })
        }
        Mnemonic::Pmovmskb => Some(Amd64Op::SseByteMask {
            dst: gpr_info(insn.op0_register())?,
            src: xmm_index(insn.op1_register())?,
        }),
        Mnemonic::Pextrw
            if matches!(
                insn.code(),
                Code::Pextrw_r32_xmm_imm8 | Code::Pextrw_r64_xmm_imm8
            ) =>
        {
            Some(Amd64Op::SseExtractWord {
                dst: gpr_info(insn.op0_register())?,
                src: xmm_index(insn.op1_register())?,
                lane: insn.immediate8() & 7,
            })
        }
        Mnemonic::Pinsrw => Some(Amd64Op::SseInsertWord {
            dst: xmm_index(insn.op0_register())?,
            src: match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Gpr(gpr_info(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            },
            lane: insn.immediate8() & 7,
        }),
        Mnemonic::Cmpps | Mnemonic::Cmppd | Mnemonic::Cmpss | Mnemonic::Cmpsd => {
            let (double, packed) = match insn.mnemonic() {
                Mnemonic::Cmpps => (false, true),
                Mnemonic::Cmppd => (true, true),
                Mnemonic::Cmpss => (false, false),
                Mnemonic::Cmpsd => (true, false),
                _ => unreachable!(),
            };
            let dst = xmm_index(insn.op0_register())?;
            let src = match insn.op1_kind() {
                OpKind::Register => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                OpKind::Memory => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            };
            Some(Amd64Op::SsePackedCmp {
                pred: insn.immediate8() & 7,
                double,
                packed,
                dst,
                src,
            })
        }
        Mnemonic::Maskmovdqu if insn.code() == Code::Maskmovdqu_rDI_xmm_xmm => {
            if insn.segment_prefix() != Register::None {
                return None;
            }
            Some(Amd64Op::SseMaskMove {
                data: xmm_index(insn.op1_register())?,
                mask: xmm_index(insn.op2_register())?,
            })
        }
        Mnemonic::Cvtsi2ss
        | Mnemonic::Cvtsi2sd
        | Mnemonic::Cvttss2si
        | Mnemonic::Cvttsd2si
        | Mnemonic::Cvtss2sd
        | Mnemonic::Cvtsd2ss
        | Mnemonic::Cvtdq2ps
        | Mnemonic::Cvttps2dq
        | Mnemonic::Cvtps2dq
        | Mnemonic::Cvttpd2dq
        | Mnemonic::Cvtpd2dq
        | Mnemonic::Cvtps2pd
        | Mnemonic::Cvtpd2ps
        | Mnemonic::Cvtdq2pd => {
            let kind = match insn.mnemonic() {
                Mnemonic::Cvtsi2ss => Amd64SseCvtKind::Cvtsi2ss,
                Mnemonic::Cvtsi2sd => Amd64SseCvtKind::Cvtsi2sd,
                Mnemonic::Cvttss2si => Amd64SseCvtKind::Cvttss2si,
                Mnemonic::Cvttsd2si => Amd64SseCvtKind::Cvttsd2si,
                Mnemonic::Cvtss2sd => Amd64SseCvtKind::Cvtss2sd,
                Mnemonic::Cvtsd2ss => Amd64SseCvtKind::Cvtsd2ss,
                Mnemonic::Cvtdq2ps => Amd64SseCvtKind::Cvtdq2ps,
                Mnemonic::Cvttps2dq => Amd64SseCvtKind::Cvttps2dq,
                Mnemonic::Cvtps2dq => Amd64SseCvtKind::Cvtps2dq,
                Mnemonic::Cvttpd2dq => Amd64SseCvtKind::Cvttpd2dq,
                Mnemonic::Cvtpd2dq => Amd64SseCvtKind::Cvtpd2dq,
                Mnemonic::Cvtps2pd => Amd64SseCvtKind::Cvtps2pd,
                Mnemonic::Cvtpd2ps => Amd64SseCvtKind::Cvtpd2ps,
                Mnemonic::Cvtdq2pd => Amd64SseCvtKind::Cvtdq2pd,
                _ => unreachable!(),
            };
            let dst = match kind {
                Amd64SseCvtKind::Cvttss2si | Amd64SseCvtKind::Cvttsd2si => {
                    Amd64SseOperand::Gpr(gpr_info(insn.op0_register())?)
                }
                _ => Amd64SseOperand::Xmm(xmm_index(insn.op0_register())?),
            };
            let src = match (kind, insn.op1_kind()) {
                (Amd64SseCvtKind::Cvtsi2ss | Amd64SseCvtKind::Cvtsi2sd, OpKind::Register) => {
                    Amd64SseOperand::Gpr(gpr_info(insn.op1_register())?)
                }
                (_, OpKind::Register) => Amd64SseOperand::Xmm(xmm_index(insn.op1_register())?),
                (_, OpKind::Memory) => Amd64SseOperand::Mem(mem_addr(insn, false)?),
                _ => return None,
            };
            Some(Amd64Op::SseCvt { kind, dst, src })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu_core::{PAGE_SIZE, amd64::Permissions};

    const BASE: u64 = 0x1_4000_1000;
    const RX: Permissions = Permissions {
        read: true,
        write: false,
        execute: true,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };

    fn map_code(bytes: &[u8]) -> GuestAddressSpace {
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(BASE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(BASE, bytes).unwrap();
        mem.protect(BASE, PAGE_SIZE as u64, RX).unwrap();
        mem
    }

    // spec: A64A-AMD64-1
    #[test]
    fn inner_latch_does_not_capture_the_outer_counter() {
        let mem = map_code(&[
            0xb9, 8, 0, 0, 0, // row: mov ecx, 8
            0x85, 0xc0, 0x74, 5, // inner: test eax, eax; jz latch
            0x83, 0xc0, 1, 0xeb, 0, // add eax, 1; jmp latch
            0xff, 0xc9, 0x75, 0xf3, // latch: dec ecx; jnz inner
            0xff, 0xca, 0x75, 0xea, // dec edx; jnz row
            0xc3,
        ]);
        let builder = Amd64BlockBuilder::new(Amd64BlockConfig::default());
        let head = builder.build(&mem, BASE + 5, |_| false).unwrap();
        let cfg = builder.cfg_loop(&mem, &head, |_| false).unwrap();
        assert_eq!(cfg.blocks.len(), 3);
        assert!(
            cfg.blocks
                .iter()
                .all(|b| b.entry_rip >= BASE + 5 && b.end_rip <= BASE + 18)
        );
    }

    #[test]
    fn builds_self_loop_with_dead_flags_and_exact_prefix_counts() {
        // add eax, 1; dec ecx; jnz -7 (to BASE)
        let mem = map_code(&[0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9]);
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, BASE, |_| false)
            .unwrap();
        assert!(block.is_self_loop);
        assert_eq!(block.insts.len(), 3);
        assert_eq!(
            block.terminator,
            Amd64Terminator::Branch {
                cc: Amd64Cond::NE,
                taken: BASE,
                fallthrough: BASE + 7,
            }
        );
        // `add eax, 1` flags are clobbered by `dec ecx` before `jnz` reads ZF.
        // Note: `dec ecx` does NOT write CF, so CF stays live across `dec`!
        assert_eq!(block.insts[0].live_flags_after & FLAG_ZF, 0);
        assert_eq!(block.insts[0].live_flags_after & FLAG_SF, 0);
        assert_eq!(block.insts[0].live_flags_after & FLAG_OF, 0);
        assert_ne!(block.insts[0].live_flags_after & FLAG_CF, 0);
        assert_eq!(block.spans, vec![(BASE, 7)]);
        assert_eq!(block.total_counts().native, 3);
        assert_eq!(block.total_counts().checked_read, 0);
        assert_eq!(block.total_counts().checked_write, 0);
    }

    #[test]
    fn handles_rip_relative_high_byte_regs_and_unsupported_truncation() {
        // lea rcx, [rip+16]; mov ah, bl; syscall; ret
        let mem = map_code(&[
            0x48, 0x8d, 0x0d, 0x10, 0x00, 0x00, 0x00, 0x88, 0xdc, 0x0f, 0x05, 0xc3,
        ]);
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, BASE, |_| false)
            .unwrap();
        assert_eq!(block.insts.len(), 2);
        assert_eq!(
            block.insts[0].op,
            Amd64Op::Lea {
                dst: Amd64Reg::gpr64(1),
                addr: Amd64Addr {
                    base: None,
                    index: None,
                    scale: 1,
                    disp: (BASE + 7 + 16) as i64,
                    rip_relative: true,
                    gs_relative: false,
                    addr32: false,
                },
            }
        );
        assert_eq!(
            block.insts[1].op,
            Amd64Op::MovRR {
                dst: Amd64Reg {
                    index: 0,
                    width: OperandWidth::Bits8,
                    high_byte: true,
                },
                src: Amd64Reg {
                    index: 3,
                    width: OperandWidth::Bits8,
                    high_byte: false,
                },
            }
        );
        assert_eq!(
            block.terminator,
            Amd64Terminator::Fallback {
                rip: BASE + 9,
                reason: FallbackReason::UnsupportedInstruction,
            }
        );
    }

    #[test]
    fn stops_at_page_boundary_and_declines_pabsd() {
        let mut mem = GuestAddressSpace::new(2);
        mem.map_zeroed(BASE, PAGE_SIZE as u64, RW).unwrap();
        // nop at last byte of page, next page unmapped
        mem.write(BASE + PAGE_SIZE as u64 - 1, &[0x90]).unwrap();
        mem.protect(BASE, PAGE_SIZE as u64, RX).unwrap();
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, BASE + PAGE_SIZE as u64 - 1, |_| false)
            .unwrap();
        assert_eq!(block.insts.len(), 1);
        assert_eq!(
            block.terminator,
            Amd64Terminator::Fallthrough {
                next_rip: BASE + PAGE_SIZE as u64,
            }
        );

        // PABSD remains declined by the block builder and falls back to the interpreter.
        let declined_mem = map_code(&[0x66, 0x0f, 0x38, 0x1e, 0xc0]);
        let declined_block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&declined_mem, BASE, |_| false)
            .unwrap();
        assert!(declined_block.insts.is_empty());
        assert_eq!(
            declined_block.terminator,
            Amd64Terminator::Fallback {
                rip: BASE,
                reason: FallbackReason::UnsupportedInstruction,
            }
        );
    }

    #[test]
    fn exact_accounting_matches_exec_amd64_26_memory_sequence() {
        // mov eax, 64; push rax; mov eax, 0; add eax, [rsp]; add dword [rsp], 2; sub eax, [rsp]; pop rcx; ret
        let mem = map_code(&[
            0xb8, 0x40, 0, 0, 0, 0x50, 0xb8, 0, 0, 0, 0, 0x03, 0x04, 0x24, 0x83, 0x04, 0x24, 0x02,
            0x2b, 0x04, 0x24, 0x59, 0xc3,
        ]);
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, BASE, |_| false)
            .unwrap();
        assert_eq!(block.insts.len(), 8);
        // Before root RET (index 7): 2 native, 4 checked_read, 2 checked_write.
        let before_ret = block.prefix_counts[7];
        assert_eq!(before_ret.native, 2);
        assert_eq!(before_ret.checked_read, 4);
        assert_eq!(before_ret.checked_write, 2);
    }
}
