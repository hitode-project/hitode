//! AMD64 basic-block lowering into Hitode's shared SSA IR (`translate::opt::ir`).
//!
//! Converts validated `Amd64Block` units (both straight-line blocks and
//! loops with a short register-only arm) into `Func` values with `GuestMode::Amd64`, runs the
//! shared SSA optimization pipeline (`passes::run_amd64`), and verifies SSA
//! dominance, types, effects and recovery records before and after optimization.

use std::collections::BTreeMap;

use adv_cpu_core::{GuestMode, OperandWidth};

use crate::translate::front::amd64::block::{
    ARITH_FLAGS, Amd64Addr, Amd64Alu, Amd64Block, Amd64CfgLoop, Amd64Cond, Amd64FlagOp, Amd64Inst,
    Amd64Op, Amd64Reg, Amd64Shift, Amd64SignExtend, Amd64SseArithKind, Amd64SseCmpKind,
    Amd64SseCvtKind, Amd64SseIntKind, Amd64SseLogicKind, Amd64SseMoveKind, Amd64SseOperand,
    Amd64Terminator, BlockPrefixCounts,
};
use crate::translate::front::tags::ConditionCode;
use crate::translate::lower::amd64::Amd64LinkKind;
use crate::translate::opt::front::passes;
use crate::translate::opt::ir::{
    Block, End, FlagKind, FpOp, Func, Head, IntOp, IntUnary, Op, RecordId, Source, SseConvertKind,
    Target, Type, Value, VecOp, VecToInt, VecUnary,
};
use crate::translate::opt::recovery::{Amd64IrRecord, Location, Recipe};
use crate::translate::opt::verify;

/// Exit metadata mapping an SSA `End::Exit` block back to AMD64 control flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amd64SsaExit {
    Direct {
        record: RecordId,
        target_rip: u64,
        link_kind: Amd64LinkKind,
    },
    IndirectJump {
        record: RecordId,
        target_gpr: u8,
    },
    IndirectJumpMem {
        record: RecordId,
        addr: Amd64Addr,
        term_rip: u64,
    },
    CallDirect {
        record: RecordId,
        target_rip: u64,
        ret_rip: u64,
        term_rip: u64,
    },
    CallIndirectReg {
        record: RecordId,
        target_gpr: u8,
        ret_rip: u64,
        term_rip: u64,
    },
    CallIndirectMem {
        record: RecordId,
        addr: Amd64Addr,
        ret_rip: u64,
        term_rip: u64,
    },
    Return {
        record: RecordId,
        pop_imm: u16,
        term_rip: u64,
    },
    Fallback {
        record: RecordId,
        rip: u64,
    },
}

/// Reversible description of a self-loop `INC`/`DEC`/`ADD imm`/`SUB imm`
/// whose flags can be reconstructed on exit from the post-op GPR value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReversibleFlagOp {
    pub dst_gpr: u8,
    pub reconstruct_op: IntOp,
    pub rhs: u64,
    pub kind: FlagKind,
    pub width: u8,
}

/// Cold flag reconstruction for self-loops whose loop body elides live `Op::Flags`
/// chains (keeping only `ZF` for `Jcc(E|NE)`) and rebuilds full `RFLAGS` on exits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BackedgeFlagFixup {
    pub cf_writer: Option<ReversibleFlagOp>,
    pub last_writer: ReversibleFlagOp,
}

/// Optimized SSA representation of one validated AMD64 block or self-loop.
#[derive(Clone, Debug)]
pub(crate) struct Amd64SsaUnit {
    pub func: Func,
    pub entry_rip: u64,
    pub end_rip: u64,
    pub inst_count: u32,
    pub is_self_loop: bool,
    /// True when this unit is a multi-block CFG loop (`lower_amd64_cfg_loop`).
    pub is_cfg_loop: bool,
    pub uses_mem: bool,
    pub uses_xmm: bool,
    pub uses_gs: bool,
    pub needs_default_mxcsr: bool,
    pub prefix_counts: Vec<BlockPrefixCounts>,
    /// Per-SSA-block total instruction counts for multi-block CFG loops.
    pub block_total_counts: Vec<BlockPrefixCounts>,
    /// Per-edge countdown refunds `(src_ssa_block, is_taken_or_jump) -> refund` for CFG loops.
    pub edge_refunds: BTreeMap<(u32, bool), u32>,
    /// Exact partial prefix counts per fault/SMC record for multi-block CFG loops.
    pub record_prefix_counts: BTreeMap<RecordId, BlockPrefixCounts>,
    pub exits: BTreeMap<RecordId, Amd64SsaExit>,
    /// Exact state at `entry_rip` after completing one self-loop iteration
    /// (used when the backedge countdown check runs out of budget).
    pub backedge_record: Option<RecordId>,
    /// Cold flag reconstruction for `BackedgeBudget` when loop body avoids keeping `old` live.
    pub backedge_flag_fixup: Option<BackedgeFlagFixup>,
    /// When `backedge_flag_fixup` is active on a loop with faulting ops before the first
    /// flag-writing instruction, faults with `inst_idx < before` on iteration 2+ reconstruct
    /// `RFLAGS` from `backedge_flag_fixup` instead of carrying `RFLAGS` in the loop body.
    pub fixup_fault_before_idx: Option<u32>,
    /// True when a self-loop carries `RFLAGS` as an `I64` param in `Block(1)`
    /// for precise fault recovery on iteration 2+.
    pub loop_rflags_param: Option<usize>,
    /// Guest `inst_idx` mapped from `Op::Store` `after` record IDs.
    pub store_inst_indices: BTreeMap<RecordId, u32>,
}

pub(crate) fn cond_to_cc(cc: Amd64Cond) -> ConditionCode {
    match cc {
        Amd64Cond::O => ConditionCode::o,
        Amd64Cond::NO => ConditionCode::no,
        Amd64Cond::B => ConditionCode::b,
        Amd64Cond::AE => ConditionCode::ae,
        Amd64Cond::E => ConditionCode::e,
        Amd64Cond::NE => ConditionCode::ne,
        Amd64Cond::BE => ConditionCode::be,
        Amd64Cond::A => ConditionCode::a,
        Amd64Cond::S => ConditionCode::s,
        Amd64Cond::NS => ConditionCode::ns,
        Amd64Cond::P => ConditionCode::p,
        Amd64Cond::NP => ConditionCode::np,
        Amd64Cond::L => ConditionCode::l,
        Amd64Cond::GE => ConditionCode::ge,
        Amd64Cond::LE => ConditionCode::le,
        Amd64Cond::G => ConditionCode::g,
    }
}

fn width_bytes(w: OperandWidth) -> u8 {
    match w {
        OperandWidth::Bits8 => 1,
        OperandWidth::Bits16 => 2,
        OperandWidth::Bits32 => 4,
        OperandWidth::Bits64 => 8,
    }
}

fn int_ty(w: OperandWidth) -> Type {
    if w == OperandWidth::Bits64 {
        Type::I64
    } else {
        Type::I32
    }
}

/// Returns `false` for blocks kept on Tier-1 (stack/RSP modifications,
/// calls/returns, division, helpers, or loops with loop-carried flags).
fn can_lower(block: &Amd64Block) -> bool {
    tier2_decline_reason(block).is_none()
}

pub(crate) fn tier2_decline_reason(block: &Amd64Block) -> Option<&'static str> {
    if block.insts.is_empty() {
        return Some("empty");
    }
    let last_idx = block.insts.len() - 1;
    let admitted_call_ret_term = match block.terminator {
        Amd64Terminator::CallDirect { .. } | Amd64Terminator::Return { .. } => true,
        Amd64Terminator::IndirectCall { .. } => match block.insts[last_idx].op {
            Amd64Op::CallIndR(_) => true,
            Amd64Op::CallIndM(a) if !a.gs_relative => true,
            _ => return Some("call_ind_mem"),
        },
        Amd64Terminator::IndirectJump => match block.insts[last_idx].op {
            Amd64Op::JmpIndR(_) => true,
            Amd64Op::JmpIndM(a) if !a.gs_relative => true,
            _ => return Some("jmp_ind_mem"),
        },
        _ => false,
    };
    for (idx, inst) in block.insts.iter().enumerate() {
        if admitted_call_ret_term && idx == last_idx {
            continue;
        }
        if inst.modifies_rsp && block.is_self_loop {
            return Some("modifies_rsp");
        }
        match inst.op {
            Amd64Op::Div1 { .. }
            | Amd64Op::Idiv1 { .. }
            | Amd64Op::Mul1 { .. }
            | Amd64Op::Imul1 { .. } => return Some("div_mul"),
            Amd64Op::BitTestR { .. } | Amd64Op::BitTestMImm { .. } | Amd64Op::BitScan { .. } => {
                return Some("bit_op");
            }
            Amd64Op::StringOp { .. } => return Some("string_op"),
            Amd64Op::XchgMR { .. }
            | Amd64Op::XaddRR { .. }
            | Amd64Op::XaddMR { .. }
            | Amd64Op::CmpxchgRR { .. }
            | Amd64Op::CmpxchgMR { .. } => {
                return Some("atomic");
            }
            Amd64Op::Rdtsc | Amd64Op::Cpuid => return Some("rdtsc_cpuid"),
            Amd64Op::SseMaskMove { .. } | Amd64Op::SsePackedCmp { .. } => {
                return Some("sse_mask_cmp");
            }
            Amd64Op::SseArith {
                kind:
                    Amd64SseArithKind::Rcpps
                    | Amd64SseArithKind::Rcpss
                    | Amd64SseArithKind::Rsqrtps
                    | Amd64SseArithKind::Rsqrtss,
                ..
            } => return Some("sse_rcp_rsqrt"),
            Amd64Op::SseInsertWord { .. } => return Some("sse_insert_word"),
            Amd64Op::SseCvt {
                kind:
                    Amd64SseCvtKind::Cvtsi2ss
                    | Amd64SseCvtKind::Cvtsi2sd
                    | Amd64SseCvtKind::Cvttss2si
                    | Amd64SseCvtKind::Cvttsd2si
                    | Amd64SseCvtKind::Cvttps2dq
                    | Amd64SseCvtKind::Cvtps2dq
                    | Amd64SseCvtKind::Cvttpd2dq
                    | Amd64SseCvtKind::Cvtpd2dq,
                ..
            } => return Some("sse_cvt"),
            Amd64Op::PushR(r) | Amd64Op::PopR(r) if r.width != OperandWidth::Bits64 => {
                return Some("push_pop_narrow");
            }
            Amd64Op::JmpIndM(_) => return Some("jmp_ind_mem"),
            Amd64Op::CallRel { .. }
            | Amd64Op::CallIndR(_)
            | Amd64Op::CallIndM(_)
            | Amd64Op::Ret { .. }
            | Amd64Op::PushM { .. }
            | Amd64Op::PopM { .. } => return Some("call_ret_push_pop"),
            Amd64Op::FlagOp(Amd64FlagOp::Cmc | Amd64FlagOp::Cld | Amd64FlagOp::Std) => {
                return Some("flag_op");
            }
            Amd64Op::Bswap(r)
                if !matches!(r.width, OperandWidth::Bits32 | OperandWidth::Bits64) =>
            {
                return Some("bswap_narrow");
            }
            Amd64Op::ShiftImm { op, dst, count } => {
                if matches!(op, Amd64Shift::Rol | Amd64Shift::Ror)
                    && !matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64)
                {
                    return Some("shift_rot_narrow");
                }
                let bits = width_bytes(dst.width) * 8;
                let mask = if dst.width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                if matches!(dst.width, OperandWidth::Bits8 | OperandWidth::Bits16)
                    && (count & mask) >= bits
                {
                    return Some("shift_imm_narrow");
                }
            }
            Amd64Op::ShiftCl { op, dst } => {
                if !matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64) {
                    return Some("shift_cl_narrow");
                }
                let _ = op;
            }
            Amd64Op::ShiftMImm {
                op, width, count, ..
            } => {
                if matches!(op, Amd64Shift::Rol | Amd64Shift::Ror)
                    && !matches!(width, OperandWidth::Bits32 | OperandWidth::Bits64)
                {
                    return Some("shift_rot_narrow");
                }
                let bits = width_bytes(width) * 8;
                let mask = if width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                if matches!(width, OperandWidth::Bits8 | OperandWidth::Bits16)
                    && (count & mask) >= bits
                {
                    return Some("shift_imm_narrow");
                }
            }
            Amd64Op::ShiftMCl { op, width, .. } => {
                if !matches!(width, OperandWidth::Bits32 | OperandWidth::Bits64) {
                    return Some("shift_cl_narrow");
                }
                let _ = op;
            }
            Amd64Op::AluRR { op, dst, .. }
            | Amd64Op::AluRImm { op, dst, .. }
            | Amd64Op::AluRM { op, dst, .. } => {
                let _ = (op, dst);
            }
            _ => {}
        }
    }

    if block.is_self_loop {
        let total_writes = block.insts.iter().fold(0u8, |acc, i| acc | i.writes_flags);
        // Reject self-loops with variable shifts that could write flags conditionally.
        if block
            .insts
            .iter()
            .any(|i| matches!(i.op, Amd64Op::ShiftCl { .. } | Amd64Op::ShiftMCl { .. }))
            && total_writes != 0
        {
            return Some("self_loop_shift_cl");
        }
    }
    None
}

#[derive(Default)]
struct RegUsage {
    read_gpr: u16,
    write_gpr: u16,
    read_xmm: u16,
    write_xmm: u16,
    total_writes_flags: u8,
    has_faulting_op: bool,
    needs_default_mxcsr: bool,
}

impl RegUsage {
    fn r_gpr(&mut self, idx: u8) {
        self.read_gpr |= 1 << idx;
    }
    fn w_gpr(&mut self, idx: u8) {
        self.write_gpr |= 1 << idx;
    }
    fn rw_gpr(&mut self, idx: u8) {
        self.read_gpr |= 1 << idx;
        self.write_gpr |= 1 << idx;
    }
    fn r_xmm(&mut self, idx: u8) {
        self.read_xmm |= 1 << idx;
    }
    fn w_xmm(&mut self, idx: u8) {
        self.write_xmm |= 1 << idx;
    }
    fn rw_xmm(&mut self, idx: u8) {
        self.read_xmm |= 1 << idx;
        self.write_xmm |= 1 << idx;
    }
    fn addr(&mut self, addr: Amd64Addr) {
        if !addr.rip_relative {
            if let Some(b) = addr.base {
                self.r_gpr(b);
            }
            if let Some(i) = addr.index {
                self.r_gpr(i);
            }
        }
    }
    fn sse_op(&mut self, op: Amd64SseOperand) {
        match op {
            Amd64SseOperand::Xmm(i) => self.r_xmm(i),
            Amd64SseOperand::Gpr(r) => self.r_gpr(r.index),
            Amd64SseOperand::Mem(a) => self.addr(a),
        }
    }
    fn reg_write(&mut self, reg: Amd64Reg) {
        if matches!(reg.width, OperandWidth::Bits8 | OperandWidth::Bits16) {
            self.rw_gpr(reg.index);
        } else {
            self.w_gpr(reg.index);
        }
    }
}

fn inst_can_fault_t2(inst: &Amd64Inst) -> bool {
    match inst.op {
        Amd64Op::SseArith { src, .. }
        | Amd64Op::SseCmp { src, .. }
        | Amd64Op::SseCvt { src, .. } => matches!(src, Amd64SseOperand::Mem(_)),
        _ => inst.can_fault,
    }
}

fn scan_usage(block: &Amd64Block) -> RegUsage {
    let mut u = RegUsage::default();
    for inst in &block.insts {
        u.total_writes_flags |= inst.writes_flags;
        u.has_faulting_op |= inst_can_fault_t2(inst);
        match inst.op {
            Amd64Op::MovRR { dst, src } => {
                u.r_gpr(src.index);
                u.reg_write(dst);
            }
            Amd64Op::MovRImm { dst, .. } | Amd64Op::SetccR { dst, .. } => {
                u.reg_write(dst);
            }
            Amd64Op::MovRM { dst, addr } => {
                u.addr(addr);
                u.reg_write(dst);
            }
            Amd64Op::MovMR { addr, src } => {
                u.addr(addr);
                u.r_gpr(src.index);
            }
            Amd64Op::MovMImm { addr, .. } | Amd64Op::SetccM { addr, .. } => {
                u.addr(addr);
            }
            Amd64Op::Movzx { dst, src, addr, .. } | Amd64Op::Movsx { dst, src, addr, .. } => {
                if let Some(s) = src {
                    u.r_gpr(s.index);
                }
                if let Some(a) = addr {
                    u.addr(a);
                }
                u.reg_write(dst);
            }
            Amd64Op::Lea { dst, addr } => {
                u.addr(addr);
                u.reg_write(dst);
            }
            Amd64Op::XchgRR { dst, src } => {
                u.rw_gpr(dst.index);
                u.rw_gpr(src.index);
            }
            Amd64Op::CmovRR { dst, src, .. } => {
                u.rw_gpr(dst.index);
                u.r_gpr(src.index);
            }
            Amd64Op::CmovRM { dst, addr, .. } => {
                u.rw_gpr(dst.index);
                u.addr(addr);
            }
            Amd64Op::SignExtendAcc(kind) => match kind {
                Amd64SignExtend::Cbw | Amd64SignExtend::Cwde | Amd64SignExtend::Cdqe => {
                    u.rw_gpr(0);
                }
                Amd64SignExtend::Cwd => {
                    u.r_gpr(0);
                    u.rw_gpr(2);
                }
                Amd64SignExtend::Cdq | Amd64SignExtend::Cqo => {
                    u.r_gpr(0);
                    u.w_gpr(2);
                }
            },
            Amd64Op::Bswap(dst) => u.rw_gpr(dst.index),
            Amd64Op::AluRR { op, dst, src } => {
                u.r_gpr(dst.index);
                u.r_gpr(src.index);
                if op != Amd64Alu::Cmp {
                    u.reg_write(dst);
                }
            }
            Amd64Op::AluRImm { op, dst, .. } => {
                u.r_gpr(dst.index);
                if op != Amd64Alu::Cmp {
                    u.reg_write(dst);
                }
            }
            Amd64Op::AluRM { op, dst, addr } => {
                u.r_gpr(dst.index);
                u.addr(addr);
                if op != Amd64Alu::Cmp {
                    u.reg_write(dst);
                }
            }
            Amd64Op::AluMR { addr, src, .. } => {
                u.addr(addr);
                u.r_gpr(src.index);
            }
            Amd64Op::AluMImm { addr, .. } | Amd64Op::TestMImm { addr, .. } => {
                u.addr(addr);
            }
            Amd64Op::TestRR { lhs, rhs } => {
                u.r_gpr(lhs.index);
                u.r_gpr(rhs.index);
            }
            Amd64Op::TestRM { lhs, addr } => {
                u.r_gpr(lhs.index);
                u.addr(addr);
            }
            Amd64Op::TestRImm { lhs, .. } => u.r_gpr(lhs.index),
            Amd64Op::IncR(dst) | Amd64Op::DecR(dst) | Amd64Op::NegR(dst) | Amd64Op::NotR(dst) => {
                u.rw_gpr(dst.index);
            }
            Amd64Op::IncM { addr, .. }
            | Amd64Op::DecM { addr, .. }
            | Amd64Op::NegM { addr, .. }
            | Amd64Op::NotM { addr, .. } => {
                u.addr(addr);
            }
            Amd64Op::Imul2 { dst, src } => {
                u.rw_gpr(dst.index);
                u.r_gpr(src.index);
            }
            Amd64Op::Imul2M { dst, addr } => {
                u.rw_gpr(dst.index);
                u.addr(addr);
            }
            Amd64Op::Imul3 { dst, src, .. } => {
                u.r_gpr(src.index);
                u.reg_write(dst);
            }
            Amd64Op::Imul3M { dst, addr, .. } => {
                u.addr(addr);
                u.reg_write(dst);
            }
            Amd64Op::ShiftImm { dst, .. } => u.rw_gpr(dst.index),
            Amd64Op::ShiftCl { dst, .. } => {
                u.rw_gpr(dst.index);
                u.r_gpr(1); // CL
            }
            Amd64Op::ShiftMImm { addr, .. } => u.addr(addr),
            Amd64Op::ShiftMCl { addr, .. } => {
                u.addr(addr);
                u.r_gpr(1); // CL
            }
            Amd64Op::JmpIndR(r) | Amd64Op::CallIndR(r) => u.r_gpr(r),
            Amd64Op::SseMove {
                kind,
                dst_xmm,
                src_xmm,
                addr,
                ..
            } => {
                if let Some(d) = dst_xmm {
                    if (matches!(kind, Amd64SseMoveKind::Movss | Amd64SseMoveKind::Movsd)
                        && addr.is_none())
                        || matches!(kind, Amd64SseMoveKind::Movlps | Amd64SseMoveKind::Movhps)
                    {
                        u.rw_xmm(d);
                    } else {
                        u.w_xmm(d);
                    }
                }
                if let Some(s) = src_xmm {
                    u.r_xmm(s);
                }
                if let Some(a) = addr {
                    u.addr(a);
                }
            }
            Amd64Op::SseArith { dst, src, .. } => {
                u.needs_default_mxcsr = true;
                u.rw_xmm(dst);
                u.sse_op(src);
            }
            Amd64Op::SseLogic { dst, src, .. } | Amd64Op::SseIntArith { dst, src, .. } => {
                u.rw_xmm(dst);
                u.sse_op(src);
            }
            Amd64Op::SseCmp { dst, src, .. } => {
                u.needs_default_mxcsr = true;
                u.r_xmm(dst);
                u.sse_op(src);
            }
            Amd64Op::SseMovGpr {
                to_xmm, xmm, gpr, ..
            } => {
                if to_xmm {
                    u.w_xmm(xmm);
                    u.r_gpr(gpr.index);
                } else {
                    u.reg_write(gpr);
                    u.r_xmm(xmm);
                }
            }
            Amd64Op::SseExtractWord { dst, src, .. } | Amd64Op::SseByteMask { dst, src } => {
                u.reg_write(dst);
                u.r_xmm(src);
            }
            Amd64Op::SseCvt { kind, dst, src } => {
                u.needs_default_mxcsr = true;
                if let Amd64SseOperand::Xmm(d) = dst {
                    if matches!(kind, Amd64SseCvtKind::Cvtss2sd | Amd64SseCvtKind::Cvtsd2ss) {
                        u.rw_xmm(d);
                    } else {
                        u.w_xmm(d);
                    }
                }
                u.sse_op(src);
            }
            Amd64Op::PushR(reg) => {
                u.rw_gpr(4);
                u.r_gpr(reg.index);
            }
            Amd64Op::PushImm(_) => {
                u.rw_gpr(4);
            }
            Amd64Op::PopR(reg) => {
                u.rw_gpr(4);
                u.reg_write(reg);
            }
            Amd64Op::Jcc { .. } | Amd64Op::JmpRel { .. } | Amd64Op::Nop | Amd64Op::Fence => {}
            Amd64Op::FlagOp(_) => {}
            _ => {}
        }
    }
    u
}

struct Lowerer<'a> {
    block: &'a Amd64Block,
    func: Func,
    cur_block: Block,
    regs: [Option<Value>; 16],
    xmm: [Option<Value>; 16],
    cur_flags: Value,
    entry_flags: Value,
    loop_rflags: Option<Value>,
    flags_written_in_block: bool,
    elide_flags: bool,
    gs_base: Option<Value>,
    kept_gpr: u16,
    kept_xmm: u16,
    refund_base: u32,
    fault_key_base: u32,
    record_counts_enabled: bool,
    record_prefix_counts: BTreeMap<RecordId, BlockPrefixCounts>,
    store_inst_indices: BTreeMap<RecordId, u32>,
}

impl<'a> Lowerer<'a> {
    fn push(&mut self, op: Op) -> Value {
        self.func
            .push(self.cur_block, op)
            .expect("value-producing op")
    }

    fn emit_effect(&mut self, op: Op) {
        let res = self.func.push(self.cur_block, op);
        debug_assert!(res.is_none());
    }

    fn const_i32(&mut self, v: u32) -> Value {
        self.push(Op::Constant(Type::I32, u128::from(v)))
    }

    fn const_i64(&mut self, v: u64) -> Value {
        self.push(Op::Constant(Type::I64, u128::from(v)))
    }

    fn const_int(&mut self, w: OperandWidth, v: u64) -> Value {
        match w {
            OperandWidth::Bits8 => self.const_i32((v & 0xff) as u32),
            OperandWidth::Bits16 => self.const_i32((v & 0xffff) as u32),
            OperandWidth::Bits32 => self.const_i32(v as u32),
            OperandWidth::Bits64 => self.const_i64(v),
        }
    }

    fn read_reg(&mut self, reg: Amd64Reg) -> Value {
        let base = self.regs[reg.index as usize].expect("touched GPR loaded");
        match (reg.width, reg.high_byte) {
            (OperandWidth::Bits64, _) => base,
            (OperandWidth::Bits32, _) => self.push(Op::IntUnary(IntUnary::Low32, base)),
            (OperandWidth::Bits16, _) => {
                let lo = self.push(Op::IntUnary(IntUnary::Low32, base));
                self.push(Op::IntUnary(IntUnary::ZeroExtend16, lo))
            }
            (OperandWidth::Bits8, false) => {
                let lo = self.push(Op::IntUnary(IntUnary::Low32, base));
                self.push(Op::IntUnary(IntUnary::ZeroExtend8, lo))
            }
            (OperandWidth::Bits8, true) => {
                let lo = self.push(Op::IntUnary(IntUnary::Low32, base));
                let sh = self.const_i32(8);
                let shifted = self.push(Op::Int(IntOp::Shr, lo, sh));
                self.push(Op::IntUnary(IntUnary::ZeroExtend8, shifted))
            }
        }
    }

    fn write_reg(&mut self, reg: Amd64Reg, val: Value) {
        let ty = self.func.ty(val);
        let next = match (reg.width, reg.high_byte) {
            (OperandWidth::Bits64, _) => {
                debug_assert_eq!(ty, Type::I64);
                val
            }
            (OperandWidth::Bits32, _) => {
                if ty == Type::I64 {
                    self.push(Op::IntUnary(IntUnary::ZeroExtend32, val))
                } else {
                    self.push(Op::IntUnary(IntUnary::Widen, val))
                }
            }
            (OperandWidth::Bits16, _) => {
                let old = self.regs[reg.index as usize].expect("old GPR loaded");
                let wide = if ty == Type::I64 {
                    self.push(Op::IntUnary(IntUnary::ZeroExtend32, val))
                } else {
                    self.push(Op::IntUnary(IntUnary::Widen, val))
                };
                let mask_val = self.const_i64(0xffff);
                let masked = self.push(Op::Int(IntOp::And, wide, mask_val));
                let clear_mask = self.const_i64(!0xffffu64);
                let kept = self.push(Op::Int(IntOp::And, old, clear_mask));
                self.push(Op::Int(IntOp::Or, kept, masked))
            }
            (OperandWidth::Bits8, false) => {
                let old = self.regs[reg.index as usize].expect("old GPR loaded");
                let wide = if ty == Type::I64 {
                    self.push(Op::IntUnary(IntUnary::ZeroExtend32, val))
                } else {
                    self.push(Op::IntUnary(IntUnary::Widen, val))
                };
                let mask_val = self.const_i64(0xff);
                let masked = self.push(Op::Int(IntOp::And, wide, mask_val));
                let clear_mask = self.const_i64(!0xffu64);
                let kept = self.push(Op::Int(IntOp::And, old, clear_mask));
                self.push(Op::Int(IntOp::Or, kept, masked))
            }
            (OperandWidth::Bits8, true) => {
                let old = self.regs[reg.index as usize].expect("old GPR loaded");
                let wide = if ty == Type::I64 {
                    self.push(Op::IntUnary(IntUnary::ZeroExtend32, val))
                } else {
                    self.push(Op::IntUnary(IntUnary::Widen, val))
                };
                let mask_val = self.const_i64(0xff);
                let byte = self.push(Op::Int(IntOp::And, wide, mask_val));
                let sh = self.const_i64(8);
                let shifted = self.push(Op::Int(IntOp::Shl, byte, sh));
                let clear_mask = self.const_i64(!0xff00u64);
                let kept = self.push(Op::Int(IntOp::And, old, clear_mask));
                self.push(Op::Int(IntOp::Or, kept, shifted))
            }
        };
        self.regs[reg.index as usize] = Some(next);
    }

    fn lower_addr(&mut self, addr: Amd64Addr, ignore_gs: bool) -> Value {
        let mut acc: Option<Value> = if addr.rip_relative {
            Some(self.const_i64(addr.disp as u64))
        } else {
            let mut cur: Option<Value> =
                addr.base.map(|b| self.regs[b as usize].expect("base GPR"));
            if let Some(idx) = addr.index {
                let idx_val = self.regs[idx as usize].expect("index GPR");
                let scaled = match addr.scale {
                    2 => {
                        let sh = self.const_i64(1);
                        self.push(Op::Int(IntOp::Shl, idx_val, sh))
                    }
                    4 => {
                        let sh = self.const_i64(2);
                        self.push(Op::Int(IntOp::Shl, idx_val, sh))
                    }
                    8 => {
                        let sh = self.const_i64(3);
                        self.push(Op::Int(IntOp::Shl, idx_val, sh))
                    }
                    _ => idx_val,
                };
                cur = Some(match cur {
                    Some(base) => self.push(Op::Int(IntOp::Add, base, scaled)),
                    None => scaled,
                });
            }
            if addr.disp != 0 || cur.is_none() {
                let d = self.const_i64(addr.disp as u64);
                cur = Some(match cur {
                    Some(base) => self.push(Op::Int(IntOp::Add, base, d)),
                    None => d,
                });
            }
            cur
        };
        if addr.addr32 {
            let base = acc.expect("address value");
            acc = Some(self.push(Op::IntUnary(IntUnary::ZeroExtend32, base)));
        }
        if addr.gs_relative && !ignore_gs {
            let gs = self.gs_base.expect("GsBase param");
            acc = Some(match acc {
                Some(base) => self.push(Op::Int(IntOp::Add, base, gs)),
                None => gs,
            });
        }
        acc.expect("address value")
    }

    fn load_int(&mut self, addr: Value, w: OperandWidth, inst_idx: u32) -> Value {
        self.push(Op::Load {
            ty: int_ty(w),
            width: width_bytes(w),
            addr,
            checked: true,
            pc: self.fault_key_base + inst_idx,
            scope: None,
            clock: false,
        })
    }

    fn set_flags(&mut self, kind: FlagKind, width: u8, a: Value, b: Value) {
        if self.elide_flags {
            return;
        }
        let prior = Some(
            if matches!(
                kind,
                FlagKind::Add
                    | FlagKind::Sub
                    | FlagKind::Negate
                    | FlagKind::UnorderedCompare
                    | FlagKind::OrderedCompare
            ) {
                self.entry_flags
            } else {
                self.cur_flags
            },
        );
        self.cur_flags = self.push(Op::Flags {
            kind,
            width,
            a,
            b,
            prior,
        });
        self.flags_written_in_block = true;
    }

    fn current_rflags_loc(&self) -> Location<Value> {
        if !self.flags_written_in_block
            && let Some(rflags_val) = self.loop_rflags
        {
            Location::At(rflags_val)
        } else {
            Location::Recipe(Recipe::Eflags(self.cur_flags))
        }
    }

    fn snapshot_record(&mut self, rip: u64, inst_idx: u32, refund: u32) -> RecordId {
        let mut regs = [None; 16];
        for i in 0..16 {
            if (self.kept_gpr >> i) & 1 == 0 {
                regs[i] = self.regs[i].map(Location::At);
            }
        }
        let mut xmm = [None; 16];
        for i in 0..16 {
            if (self.kept_xmm >> i) & 1 == 0 {
                xmm[i] = self.xmm[i].map(Location::At);
            }
        }
        let rflags = Some(self.current_rflags_loc());
        self.func.amd64_record(Amd64IrRecord {
            rip,
            inst_idx,
            refund,
            regs,
            rflags,
            xmm,
        })
    }

    fn store_value(&mut self, addr: Value, value: Value, width: u8, inst_idx: u32, next_rip: u64) {
        let after = self.snapshot_record(next_rip, inst_idx + 1, self.refund_base - (inst_idx + 1));
        if self.record_counts_enabled {
            self.record_prefix_counts
                .insert(after, self.block.prefix_counts[inst_idx as usize + 1]);
        }
        self.store_inst_indices.insert(after, inst_idx + 1);
        self.emit_effect(Op::Store {
            width,
            addr,
            value,
            after,
            checked: true,
            pc: self.fault_key_base + inst_idx,
            scope: None,
        });
    }

    fn coerce_to_width(&mut self, v: Value, w: OperandWidth) -> Value {
        if w == OperandWidth::Bits64 {
            if self.func.ty(v) == Type::I64 {
                v
            } else {
                self.push(Op::IntUnary(IntUnary::Widen, v))
            }
        } else if self.func.ty(v) == Type::I64 {
            self.push(Op::IntUnary(IntUnary::Low32, v))
        } else {
            v
        }
    }

    fn lower_alu_value(&mut self, op: Amd64Alu, lhs: Value, rhs: Value, w: OperandWidth) -> Value {
        let bytes = width_bytes(w);
        let lhs = self.coerce_to_width(lhs, w);
        let rhs = self.coerce_to_width(rhs, w);
        match op {
            Amd64Alu::Add => {
                let r = self.push(Op::Int(IntOp::Add, lhs, rhs));
                self.set_flags(FlagKind::Add, bytes, lhs, rhs);
                r
            }
            Amd64Alu::Sub | Amd64Alu::Cmp => {
                let r = self.push(Op::Int(IntOp::Sub, lhs, rhs));
                self.set_flags(FlagKind::Sub, bytes, lhs, rhs);
                r
            }
            Amd64Alu::Adc => {
                let cf = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: ConditionCode::b,
                });
                let cf = if w == OperandWidth::Bits64 {
                    self.push(Op::IntUnary(IntUnary::Widen, cf))
                } else {
                    cf
                };
                let sum = self.push(Op::Int(IntOp::Add, lhs, rhs));
                let r = self.push(Op::Int(IntOp::Add, sum, cf));
                self.set_flags(FlagKind::AddCarry, bytes, lhs, rhs);
                r
            }
            Amd64Alu::Sbb => {
                let cf = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: ConditionCode::b,
                });
                let cf = if w == OperandWidth::Bits64 {
                    self.push(Op::IntUnary(IntUnary::Widen, cf))
                } else {
                    cf
                };
                let diff = self.push(Op::Int(IntOp::Sub, lhs, rhs));
                let r = self.push(Op::Int(IntOp::Sub, diff, cf));
                self.set_flags(FlagKind::SubBorrow, bytes, lhs, rhs);
                r
            }
            Amd64Alu::And => {
                let r = self.push(Op::Int(IntOp::And, lhs, rhs));
                self.set_flags(FlagKind::Logic, bytes, r, r);
                r
            }
            Amd64Alu::Or => {
                let r = self.push(Op::Int(IntOp::Or, lhs, rhs));
                self.set_flags(FlagKind::Logic, bytes, r, r);
                r
            }
            Amd64Alu::Xor => {
                let r = self.push(Op::Int(IntOp::Xor, lhs, rhs));
                self.set_flags(FlagKind::Logic, bytes, r, r);
                r
            }
        }
    }

    fn lower_shift(
        &mut self,
        op: Amd64Shift,
        old_val: Value,
        count: Value,
        w: OperandWidth,
        is_const_zero: bool,
    ) -> Value {
        if is_const_zero {
            return old_val;
        }
        let bytes = width_bytes(w);
        let bits = u64::from(bytes) * 8;
        let count = self.coerce_to_width(count, w);
        let base = match (op, w) {
            (Amd64Shift::Shr, OperandWidth::Bits8) => {
                self.push(Op::IntUnary(IntUnary::ZeroExtend8, old_val))
            }
            (Amd64Shift::Shr, OperandWidth::Bits16) => {
                self.push(Op::IntUnary(IntUnary::ZeroExtend16, old_val))
            }
            (Amd64Shift::Sar, OperandWidth::Bits8) => {
                self.push(Op::IntUnary(IntUnary::SignExtend8, old_val))
            }
            (Amd64Shift::Sar, OperandWidth::Bits16) => {
                self.push(Op::IntUnary(IntUnary::SignExtend16, old_val))
            }
            _ => old_val,
        };
        match op {
            Amd64Shift::Shl => {
                let r = self.push(Op::Int(IntOp::Shl, base, count));
                self.set_flags(FlagKind::Shl, bytes, base, count);
                r
            }
            Amd64Shift::Shr => {
                let r = self.push(Op::Int(IntOp::Shr, base, count));
                self.set_flags(FlagKind::Shr, bytes, base, count);
                r
            }
            Amd64Shift::Sar => {
                let r = self.push(Op::Int(IntOp::Sar, base, count));
                self.set_flags(FlagKind::Sar, bytes, base, count);
                r
            }
            Amd64Shift::Ror => {
                let r = self.push(Op::Int(IntOp::Ror, base, count));
                self.set_flags(FlagKind::Ror, bytes, r, count);
                r
            }
            Amd64Shift::Rol => {
                let width_c = self.const_int(w, bits);
                let ror_count = self.push(Op::Int(IntOp::Sub, width_c, count));
                let r = self.push(Op::Int(IntOp::Ror, base, ror_count));
                self.set_flags(FlagKind::Rol, bytes, r, count);
                r
            }
        }
    }

    fn lower_sse_src(
        &mut self,
        src: Amd64SseOperand,
        width: u8,
        aligned: bool,
        inst_idx: u32,
    ) -> Value {
        match src {
            Amd64SseOperand::Xmm(s) => self.xmm[s as usize].expect("XMM loaded"),
            Amd64SseOperand::Mem(addr) => {
                let a = self.lower_addr(addr, false);
                if aligned && width == 16 {
                    self.emit_effect(Op::Aligned {
                        addr: a,
                        pc: self.fault_key_base + inst_idx,
                    });
                }
                self.push(Op::Load {
                    ty: Type::V128,
                    width,
                    addr: a,
                    checked: true,
                    pc: self.fault_key_base + inst_idx,
                    scope: None,
                    clock: false,
                })
            }
            Amd64SseOperand::Gpr(_) => unreachable!("SSE op with GPR src not lowered"),
        }
    }

    fn side_exit(
        &mut self,
        idx: usize,
        cc: Amd64Cond,
        target: u64,
        exits: &mut BTreeMap<RecordId, Amd64SsaExit>,
    ) {
        let n = self.block.insts.len() as u32;
        let pc = idx as u32;
        let record = self.snapshot_record(target, pc + 1, n - pc - 1);
        self.func.amd64_fault_records.insert(pc, record);
        exits.insert(
            record,
            Amd64SsaExit::Direct {
                record,
                target_rip: target,
                link_kind: Amd64LinkKind::BranchTaken,
            },
        );
        self.emit_effect(Op::Amd64ExitIf {
            flags: self.cur_flags,
            cond: cond_to_cc(cc),
            pc,
        });
    }

    fn lower_inst(&mut self, idx: usize) {
        let inst_idx = idx as u32;
        let (rip, next_rip, can_fault, modifies_rsp, op) = {
            let inst = &self.block.insts[idx];
            (
                inst.rip,
                inst.next_rip,
                inst_can_fault_t2(inst),
                inst.modifies_rsp,
                inst.op,
            )
        };
        let prev_rsp = modifies_rsp.then(|| self.regs[4].expect("RSP live when modified"));
        if can_fault {
            let f_rec = self.snapshot_record(rip, inst_idx, self.refund_base - inst_idx);
            if self.record_counts_enabled {
                self.record_prefix_counts
                    .insert(f_rec, self.block.prefix_counts[idx]);
            }
            self.func
                .amd64_fault_records
                .insert(self.fault_key_base + inst_idx, f_rec);
        }
        match op {
            Amd64Op::PushR(reg) => {
                // Read operand before decrementing RSP so `PUSH RSP` stores original RSP (EXEC-AMD64-8).
                let val = self.read_reg(reg);
                let rsp = prev_rsp.expect("PushR modifies RSP");
                let eight = self.const_i64(8);
                let new_rsp = self.push(Op::Int(IntOp::Sub, rsp, eight));
                self.regs[4] = Some(new_rsp);
                self.store_value(new_rsp, val, 8, inst_idx, next_rip);
            }
            Amd64Op::PushImm(imm) => {
                let val = self.const_i64(imm as u64);
                let rsp = prev_rsp.expect("PushImm modifies RSP");
                let eight = self.const_i64(8);
                let new_rsp = self.push(Op::Int(IntOp::Sub, rsp, eight));
                self.regs[4] = Some(new_rsp);
                self.store_value(new_rsp, val, 8, inst_idx, next_rip);
            }
            Amd64Op::PopR(reg) => {
                let rsp = prev_rsp.expect("PopR modifies RSP");
                let val = self.load_int(rsp, OperandWidth::Bits64, inst_idx);
                let eight = self.const_i64(8);
                let new_rsp = self.push(Op::Int(IntOp::Add, rsp, eight));
                self.regs[4] = Some(new_rsp);
                // `POP RSP` retains the popped value (EXEC-AMD64-8).
                self.write_reg(reg, val);
            }
            Amd64Op::MovRR { dst, src } => {
                let v = self.read_reg(src);
                self.write_reg(dst, v);
            }
            Amd64Op::MovRImm { dst, imm } => {
                let v = self.const_int(dst.width, imm);
                self.write_reg(dst, v);
            }
            Amd64Op::MovRM { dst, addr } => {
                let a = self.lower_addr(addr, false);
                let v = self.load_int(a, dst.width, inst_idx);
                self.write_reg(dst, v);
            }
            Amd64Op::MovMR { addr, src } => {
                let a = self.lower_addr(addr, false);
                let v = self.read_reg(src);
                self.store_value(a, v, width_bytes(src.width), inst_idx, next_rip);
            }
            Amd64Op::MovMImm { addr, width, imm } => {
                let a = self.lower_addr(addr, false);
                let v = self.const_int(width, imm);
                self.store_value(a, v, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::Movzx {
                dst,
                src,
                addr,
                src_width,
            } => {
                let raw = if let Some(s) = src {
                    self.read_reg(s)
                } else {
                    let a = self.lower_addr(addr.expect("movzx mem"), false);
                    self.load_int(a, src_width, inst_idx)
                };
                let zext = match src_width {
                    OperandWidth::Bits8 => self.push(Op::IntUnary(IntUnary::ZeroExtend8, raw)),
                    OperandWidth::Bits16 => self.push(Op::IntUnary(IntUnary::ZeroExtend16, raw)),
                    _ => raw,
                };
                let out = if dst.width == OperandWidth::Bits64 && self.func.ty(zext) == Type::I32 {
                    self.push(Op::IntUnary(IntUnary::Widen, zext))
                } else {
                    zext
                };
                self.write_reg(dst, out);
            }
            Amd64Op::Movsx {
                dst,
                src,
                addr,
                src_width,
            } => {
                let raw = if let Some(s) = src {
                    self.read_reg(s)
                } else {
                    let a = self.lower_addr(addr.expect("movsx mem"), false);
                    self.load_int(a, src_width, inst_idx)
                };
                let out = match (src_width, dst.width) {
                    (OperandWidth::Bits8, OperandWidth::Bits64) => {
                        let w = self.push(Op::IntUnary(IntUnary::Widen, raw));
                        self.push(Op::IntUnary(IntUnary::SignExtend8, w))
                    }
                    (OperandWidth::Bits16, OperandWidth::Bits64) => {
                        let w = self.push(Op::IntUnary(IntUnary::Widen, raw));
                        self.push(Op::IntUnary(IntUnary::SignExtend16, w))
                    }
                    (OperandWidth::Bits32, OperandWidth::Bits64) => {
                        self.push(Op::IntUnary(IntUnary::SignWiden, raw))
                    }
                    (OperandWidth::Bits8, _) => self.push(Op::IntUnary(IntUnary::SignExtend8, raw)),
                    (OperandWidth::Bits16, _) => {
                        self.push(Op::IntUnary(IntUnary::SignExtend16, raw))
                    }
                    _ => raw,
                };
                self.write_reg(dst, out);
            }
            Amd64Op::Lea { dst, addr } => {
                // LEA ignores segment bases per EXEC-AMD64-22.
                let a = self.lower_addr(addr, true);
                let val = self.coerce_to_width(a, dst.width);
                self.write_reg(dst, val);
            }
            Amd64Op::XchgRR { dst, src } => {
                let a = self.read_reg(dst);
                let b = self.read_reg(src);
                self.write_reg(dst, b);
                self.write_reg(src, a);
            }
            Amd64Op::CmovRR { cc, dst, src } => {
                let cond = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: cond_to_cc(cc),
                });
                let old = self.read_reg(dst);
                let s = self.read_reg(src);
                let chosen = self.push(Op::Select { cond, a: s, b: old });
                // 32-bit CMOVcc always clears the upper 32 bits of the destination GPR even if !cc.
                self.write_reg(dst, chosen);
            }
            Amd64Op::CmovRM { cc, dst, addr } => {
                // Architectural x86 evaluates the memory load unconditionally before checking cc.
                let a = self.lower_addr(addr, false);
                let loaded = self.load_int(a, dst.width, inst_idx);
                let cond = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: cond_to_cc(cc),
                });
                let old = self.read_reg(dst);
                let chosen = self.push(Op::Select {
                    cond,
                    a: loaded,
                    b: old,
                });
                self.write_reg(dst, chosen);
            }
            Amd64Op::SetccR { cc, dst } => {
                let cond = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: cond_to_cc(cc),
                });
                self.write_reg(dst, cond);
            }
            Amd64Op::SetccM { cc, addr } => {
                let a = self.lower_addr(addr, false);
                let cond = self.push(Op::Test {
                    flags: self.cur_flags,
                    cond: cond_to_cc(cc),
                });
                self.store_value(a, cond, 1, inst_idx, next_rip);
            }
            Amd64Op::SignExtendAcc(kind) => match kind {
                Amd64SignExtend::Cbw => {
                    let al = self.read_reg(Amd64Reg {
                        index: 0,
                        width: OperandWidth::Bits8,
                        high_byte: false,
                    });
                    let sx = self.push(Op::IntUnary(IntUnary::SignExtend8, al));
                    self.write_reg(
                        Amd64Reg {
                            index: 0,
                            width: OperandWidth::Bits16,
                            high_byte: false,
                        },
                        sx,
                    );
                }
                Amd64SignExtend::Cwde => {
                    let ax = self.read_reg(Amd64Reg {
                        index: 0,
                        width: OperandWidth::Bits16,
                        high_byte: false,
                    });
                    let sx = self.push(Op::IntUnary(IntUnary::SignExtend16, ax));
                    self.write_reg(
                        Amd64Reg {
                            index: 0,
                            width: OperandWidth::Bits32,
                            high_byte: false,
                        },
                        sx,
                    );
                }
                Amd64SignExtend::Cdqe => {
                    let eax = self.read_reg(Amd64Reg {
                        index: 0,
                        width: OperandWidth::Bits32,
                        high_byte: false,
                    });
                    let sx = self.push(Op::IntUnary(IntUnary::SignWiden, eax));
                    self.write_reg(Amd64Reg::gpr64(0), sx);
                }
                Amd64SignExtend::Cwd => {
                    let ax = self.read_reg(Amd64Reg {
                        index: 0,
                        width: OperandWidth::Bits16,
                        high_byte: false,
                    });
                    let sx = self.push(Op::IntUnary(IntUnary::SignExtend16, ax));
                    let sh = self.const_i32(15);
                    let sign = self.push(Op::Int(IntOp::Sar, sx, sh));
                    self.write_reg(
                        Amd64Reg {
                            index: 2,
                            width: OperandWidth::Bits16,
                            high_byte: false,
                        },
                        sign,
                    );
                }
                Amd64SignExtend::Cdq => {
                    let eax = self.read_reg(Amd64Reg {
                        index: 0,
                        width: OperandWidth::Bits32,
                        high_byte: false,
                    });
                    let sh = self.const_i32(31);
                    let sign = self.push(Op::Int(IntOp::Sar, eax, sh));
                    self.write_reg(
                        Amd64Reg {
                            index: 2,
                            width: OperandWidth::Bits32,
                            high_byte: false,
                        },
                        sign,
                    );
                }
                Amd64SignExtend::Cqo => {
                    let rax = self.read_reg(Amd64Reg::gpr64(0));
                    let sh = self.const_i64(63);
                    let sign = self.push(Op::Int(IntOp::Sar, rax, sh));
                    self.write_reg(Amd64Reg::gpr64(2), sign);
                }
            },
            Amd64Op::Bswap(dst) => {
                let v = self.read_reg(dst);
                let sw = self.push(Op::IntUnary(IntUnary::ByteSwap, v));
                self.write_reg(dst, sw);
            }
            Amd64Op::AluRR { op, dst, src } => {
                let l = self.read_reg(dst);
                let r = self.read_reg(src);
                let res = self.lower_alu_value(op, l, r, dst.width);
                if op != Amd64Alu::Cmp {
                    self.write_reg(dst, res);
                }
            }
            Amd64Op::AluRImm { op, dst, imm } => {
                let l = self.read_reg(dst);
                let r = self.const_int(dst.width, imm);
                let res = self.lower_alu_value(op, l, r, dst.width);
                if op != Amd64Alu::Cmp {
                    self.write_reg(dst, res);
                }
            }
            Amd64Op::AluRM { op, dst, addr } => {
                let a = self.lower_addr(addr, false);
                let r = self.load_int(a, dst.width, inst_idx);
                let l = self.read_reg(dst);
                let res = self.lower_alu_value(op, l, r, dst.width);
                if op != Amd64Alu::Cmp {
                    self.write_reg(dst, res);
                }
            }
            Amd64Op::AluMR { op, addr, src } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, src.width, inst_idx);
                let r = self.read_reg(src);
                let res = self.lower_alu_value(op, l, r, src.width);
                if op != Amd64Alu::Cmp {
                    self.store_value(a, res, width_bytes(src.width), inst_idx, next_rip);
                }
            }
            Amd64Op::AluMImm {
                op,
                addr,
                width,
                imm,
            } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let r = self.const_int(width, imm);
                let res = self.lower_alu_value(op, l, r, width);
                if op != Amd64Alu::Cmp {
                    self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
                }
            }
            Amd64Op::TestRR { lhs, rhs } => {
                let l = self.read_reg(lhs);
                let r = self.read_reg(rhs);
                let res = self.push(Op::Int(IntOp::And, l, r));
                self.set_flags(FlagKind::Logic, width_bytes(lhs.width), res, res);
            }
            Amd64Op::TestRImm { lhs, imm } => {
                let l = self.read_reg(lhs);
                let r = self.const_int(lhs.width, imm);
                let res = self.push(Op::Int(IntOp::And, l, r));
                self.set_flags(FlagKind::Logic, width_bytes(lhs.width), res, res);
            }
            Amd64Op::TestRM { lhs, addr } => {
                let a = self.lower_addr(addr, false);
                let r = self.load_int(a, lhs.width, inst_idx);
                let l = self.read_reg(lhs);
                let res = self.push(Op::Int(IntOp::And, l, r));
                self.set_flags(FlagKind::Logic, width_bytes(lhs.width), res, res);
            }
            Amd64Op::TestMImm { addr, width, imm } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let r = self.const_int(width, imm);
                let res = self.push(Op::Int(IntOp::And, l, r));
                self.set_flags(FlagKind::Logic, width_bytes(width), res, res);
            }
            Amd64Op::IncR(dst) => {
                let l = self.read_reg(dst);
                let one = self.const_int(dst.width, 1);
                let res = self.push(Op::Int(IntOp::Add, l, one));
                self.set_flags(FlagKind::Increment, width_bytes(dst.width), l, l);
                self.write_reg(dst, res);
            }
            Amd64Op::DecR(dst) => {
                let l = self.read_reg(dst);
                let one = self.const_int(dst.width, 1);
                let res = self.push(Op::Int(IntOp::Sub, l, one));
                self.set_flags(FlagKind::Decrement, width_bytes(dst.width), l, l);
                self.write_reg(dst, res);
            }
            Amd64Op::IncM { addr, width } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let one = self.const_int(width, 1);
                let res = self.push(Op::Int(IntOp::Add, l, one));
                self.set_flags(FlagKind::Increment, width_bytes(width), l, l);
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::DecM { addr, width } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let one = self.const_int(width, 1);
                let res = self.push(Op::Int(IntOp::Sub, l, one));
                self.set_flags(FlagKind::Decrement, width_bytes(width), l, l);
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::NegR(dst) => {
                let l = self.read_reg(dst);
                let res = self.push(Op::IntUnary(IntUnary::Neg, l));
                self.set_flags(FlagKind::Negate, width_bytes(dst.width), l, l);
                self.write_reg(dst, res);
            }
            Amd64Op::NegM { addr, width } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let res = self.push(Op::IntUnary(IntUnary::Neg, l));
                self.set_flags(FlagKind::Negate, width_bytes(width), l, l);
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::NotR(dst) => {
                let l = self.read_reg(dst);
                let res = self.push(Op::IntUnary(IntUnary::Not, l));
                self.write_reg(dst, res);
            }
            Amd64Op::NotM { addr, width } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let res = self.push(Op::IntUnary(IntUnary::Not, l));
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::Imul2 { dst, src } => {
                let l = self.read_reg(dst);
                let r = self.read_reg(src);
                let res = self.push(Op::Int(IntOp::Mul, l, r));
                self.set_flags(FlagKind::MulSigned, width_bytes(dst.width), l, r);
                self.write_reg(dst, res);
            }
            Amd64Op::Imul2M { dst, addr } => {
                let a = self.lower_addr(addr, false);
                let r = self.load_int(a, dst.width, inst_idx);
                let l = self.read_reg(dst);
                let res = self.push(Op::Int(IntOp::Mul, l, r));
                self.set_flags(FlagKind::MulSigned, width_bytes(dst.width), l, r);
                self.write_reg(dst, res);
            }
            Amd64Op::Imul3 { dst, src, imm } => {
                let l = self.read_reg(src);
                let r = self.const_int(dst.width, imm as u64);
                let res = self.push(Op::Int(IntOp::Mul, l, r));
                self.set_flags(FlagKind::MulSigned, width_bytes(dst.width), l, r);
                self.write_reg(dst, res);
            }
            Amd64Op::Imul3M { dst, addr, imm } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, dst.width, inst_idx);
                let r = self.const_int(dst.width, imm as u64);
                let res = self.push(Op::Int(IntOp::Mul, l, r));
                self.set_flags(FlagKind::MulSigned, width_bytes(dst.width), l, r);
                self.write_reg(dst, res);
            }
            Amd64Op::ShiftImm { op, dst, count } => {
                let mask = if dst.width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                let masked = count & mask;
                let l = self.read_reg(dst);
                let c = self.const_int(dst.width, u64::from(masked));
                let res = self.lower_shift(op, l, c, dst.width, masked == 0);
                self.write_reg(dst, res);
            }
            Amd64Op::ShiftCl { op, dst } => {
                let l = self.read_reg(dst);
                let cl = self.read_reg(Amd64Reg {
                    index: 1,
                    width: OperandWidth::Bits8,
                    high_byte: false,
                });
                let res = self.lower_shift(op, l, cl, dst.width, false);
                self.write_reg(dst, res);
            }
            Amd64Op::ShiftMImm {
                op,
                addr,
                width,
                count,
            } => {
                let mask = if width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                let masked = count & mask;
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let c = self.const_int(width, u64::from(masked));
                let res = self.lower_shift(op, l, c, width, masked == 0);
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::ShiftMCl { op, addr, width } => {
                let a = self.lower_addr(addr, false);
                let l = self.load_int(a, width, inst_idx);
                let cl = self.read_reg(Amd64Reg {
                    index: 1,
                    width: OperandWidth::Bits8,
                    high_byte: false,
                });
                let res = self.lower_shift(op, l, cl, width, false);
                self.store_value(a, res, width_bytes(width), inst_idx, next_rip);
            }
            Amd64Op::FlagOp(Amd64FlagOp::Clc) => {
                let z = self.const_i32(0);
                self.set_flags(FlagKind::CarryBit, 4, z, z);
            }
            Amd64Op::FlagOp(Amd64FlagOp::Stc) => {
                let one = self.const_i32(1);
                self.set_flags(FlagKind::CarryBit, 4, one, one);
            }
            Amd64Op::SseMove {
                kind,
                dst_xmm,
                src_xmm,
                addr,
                aligned,
            } => {
                let width = match kind {
                    Amd64SseMoveKind::Movss => 4,
                    Amd64SseMoveKind::Movsd
                    | Amd64SseMoveKind::MovqZeroHi
                    | Amd64SseMoveKind::Movlps
                    | Amd64SseMoveKind::Movhps => 8,
                    _ => 16,
                };
                match (dst_xmm, src_xmm, addr) {
                    (Some(d), Some(s), None) => {
                        let vd = self.xmm[d as usize];
                        let vs = self.xmm[s as usize].expect("XMM src");
                        let res = match kind {
                            Amd64SseMoveKind::Movss => {
                                self.push(Op::Vec(VecOp::MoveLow32, vd.expect("XMM dst"), vs))
                            }
                            Amd64SseMoveKind::Movsd => self.push(Op::Vec(
                                VecOp::Insert64(false, false),
                                vd.expect("XMM dst"),
                                vs,
                            )),
                            Amd64SseMoveKind::MovqZeroHi => {
                                self.push(Op::VecUnary(VecUnary::Low64, vs))
                            }
                            _ => vs,
                        };
                        self.xmm[d as usize] = Some(res);
                    }
                    (Some(d), None, Some(mem)) => {
                        let a = self.lower_addr(mem, false);
                        if aligned && width == 16 {
                            self.emit_effect(Op::Aligned {
                                addr: a,
                                pc: self.fault_key_base + inst_idx,
                            });
                        }
                        let loaded = self.push(Op::Load {
                            ty: Type::V128,
                            width,
                            addr: a,
                            checked: true,
                            pc: self.fault_key_base + inst_idx,
                            scope: None,
                            clock: false,
                        });
                        let res = match kind {
                            Amd64SseMoveKind::Movlps => self.push(Op::Vec(
                                VecOp::Insert64(false, false),
                                self.xmm[d as usize].expect("XMM dst"),
                                loaded,
                            )),
                            Amd64SseMoveKind::Movhps => self.push(Op::Vec(
                                VecOp::Insert64(true, false),
                                self.xmm[d as usize].expect("XMM dst"),
                                loaded,
                            )),
                            _ => loaded,
                        };
                        self.xmm[d as usize] = Some(res);
                    }
                    (None, Some(s), Some(mem)) => {
                        let a = self.lower_addr(mem, false);
                        if aligned && width == 16 {
                            self.emit_effect(Op::Aligned {
                                addr: a,
                                pc: self.fault_key_base + inst_idx,
                            });
                        }
                        let vs = self.xmm[s as usize].expect("XMM src");
                        let stored = if kind == Amd64SseMoveKind::Movhps {
                            self.push(Op::Vec(VecOp::Insert64(false, true), vs, vs))
                        } else {
                            vs
                        };
                        self.store_value(a, stored, width, inst_idx, next_rip);
                    }
                    _ => unreachable!("invalid SseMove shape"),
                }
            }
            Amd64Op::SseArith {
                kind,
                dst,
                src,
                aligned,
            } => {
                use Amd64SseArithKind::*;
                if let Some((width, max, scalar, double)) = match kind {
                    Minss => Some((4, false, true, false)),
                    Maxss => Some((4, true, true, false)),
                    Minsd => Some((8, false, true, true)),
                    Maxsd => Some((8, true, true, true)),
                    Minps => Some((16, false, false, false)),
                    Maxps => Some((16, true, false, false)),
                    Minpd => Some((16, false, false, true)),
                    Maxpd => Some((16, true, false, true)),
                    _ => None,
                } {
                    let vs = self.lower_sse_src(src, width, aligned, inst_idx);
                    let vd = self.xmm[dst as usize].expect("XMM dst");
                    let res = self.push(Op::SseMinMax {
                        max,
                        scalar,
                        double,
                        a: vd,
                        b: vs,
                        proved: true,
                    });
                    self.xmm[dst as usize] = Some(res);
                    return;
                }
                let (width, double, scalar, fp_op, is_sqrt) = match kind {
                    Addss => (4, false, true, FpOp::Add, false),
                    Subss => (4, false, true, FpOp::Sub, false),
                    Mulss => (4, false, true, FpOp::Mul, false),
                    Divss => (4, false, true, FpOp::Div, false),
                    Sqrtss => (4, false, true, FpOp::Add, true),
                    Addsd => (8, true, true, FpOp::Add, false),
                    Subsd => (8, true, true, FpOp::Sub, false),
                    Mulsd => (8, true, true, FpOp::Mul, false),
                    Divsd => (8, true, true, FpOp::Div, false),
                    Sqrtsd => (8, true, true, FpOp::Add, true),
                    Addps => (16, false, false, FpOp::Add, false),
                    Subps => (16, false, false, FpOp::Sub, false),
                    Mulps => (16, false, false, FpOp::Mul, false),
                    Divps => (16, false, false, FpOp::Div, false),
                    Sqrtps => (16, false, false, FpOp::Add, true),
                    Addpd => (16, true, false, FpOp::Add, false),
                    Subpd => (16, true, false, FpOp::Sub, false),
                    Mulpd => (16, true, false, FpOp::Mul, false),
                    Divpd => (16, true, false, FpOp::Div, false),
                    Sqrtpd => (16, true, false, FpOp::Add, true),
                    _ => unreachable!("reciprocal op stays on Tier-1"),
                };
                let vs = self.lower_sse_src(src, width, aligned, inst_idx);
                let vd = self.xmm[dst as usize].expect("XMM dst");
                let computed = if is_sqrt {
                    self.push(Op::SseSqrt {
                        scalar,
                        double,
                        a: vs,
                        proved: true,
                    })
                } else {
                    self.push(Op::VecFp {
                        op: fp_op,
                        double,
                        a: vd,
                        b: vs,
                    })
                };
                let res = if scalar {
                    if double {
                        self.push(Op::Vec(VecOp::Insert64(false, false), vd, computed))
                    } else {
                        self.push(Op::Vec(VecOp::MoveLow32, vd, computed))
                    }
                } else {
                    computed
                };
                self.xmm[dst as usize] = Some(res);
            }
            Amd64Op::SseLogic {
                kind,
                dst,
                src,
                aligned,
            } => {
                let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                let vd = self.xmm[dst as usize].expect("XMM dst");
                let vop = match kind {
                    Amd64SseLogicKind::Xorps
                    | Amd64SseLogicKind::Xorpd
                    | Amd64SseLogicKind::Pxor => VecOp::Xor(true),
                    Amd64SseLogicKind::Andps
                    | Amd64SseLogicKind::Andpd
                    | Amd64SseLogicKind::Pand => VecOp::And(true),
                    Amd64SseLogicKind::Orps | Amd64SseLogicKind::Orpd | Amd64SseLogicKind::Por => {
                        VecOp::Or(true)
                    }
                    Amd64SseLogicKind::Andnps
                    | Amd64SseLogicKind::Andnpd
                    | Amd64SseLogicKind::Pandn => VecOp::AndNot(true),
                };
                let res = self.push(Op::Vec(vop, vd, vs));
                self.xmm[dst as usize] = Some(res);
            }
            Amd64Op::SseIntArith {
                kind,
                dst,
                src,
                aligned,
            } => {
                let res = match kind {
                    Amd64SseIntKind::Shift(op, size, count) => {
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::VecUnary(VecUnary::ShiftImm(op, size, count, true), vd))
                    }
                    Amd64SseIntKind::ShiftBy(op, size) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::Shift(op, size, true), vd, vs))
                    }
                    Amd64SseIntKind::ShiftBytes(left, count) => {
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::VecUnary(VecUnary::ShiftBytes(left, count), vd))
                    }
                    Amd64SseIntKind::Pshufd(imm) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        self.push(Op::VecUnary(VecUnary::Shuffle(2, imm, true), vs))
                    }
                    Amd64SseIntKind::Pshuflw(imm) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        self.push(Op::VecUnary(VecUnary::ShuffleWords(false, imm), vs))
                    }
                    Amd64SseIntKind::Pshufhw(imm) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        self.push(Op::VecUnary(VecUnary::ShuffleWords(true, imm), vs))
                    }
                    Amd64SseIntKind::Shufps(imm) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::Shufps(imm), vd, vs))
                    }
                    Amd64SseIntKind::Same(op, size) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::Same(op, size, true), vd, vs))
                    }
                    Amd64SseIntKind::Unpack(op, size) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::Unpack(op, size, true), vd, vs))
                    }
                    Amd64SseIntKind::Movhlps => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(
                            VecOp::Unpack(crate::encode::Permute::Zip2, 3, true),
                            vs,
                            vd,
                        ))
                    }
                    Amd64SseIntKind::Pack(op, size) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::Pack(op, size, true), vd, vs))
                    }
                    Amd64SseIntKind::MulHigh(signed) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::MulHigh(signed, true), vd, vs))
                    }
                    Amd64SseIntKind::MulAdd => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::MulAdd(true), vd, vs))
                    }
                    Amd64SseIntKind::MulAddBytes => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        self.push(Op::Vec(VecOp::MulAddBytes, vd, vs))
                    }
                    Amd64SseIntKind::MulHighRound
                    | Amd64SseIntKind::SadBytes
                    | Amd64SseIntKind::ShuffleBytes
                    | Amd64SseIntKind::Align(_) => {
                        let vs = self.lower_sse_src(src, 16, aligned, inst_idx);
                        let vd = self.xmm[dst as usize].expect("XMM dst");
                        let op = match kind {
                            Amd64SseIntKind::MulHighRound => VecOp::MulHighRound,
                            Amd64SseIntKind::SadBytes => VecOp::SadBytes(true),
                            Amd64SseIntKind::ShuffleBytes => VecOp::ShuffleBytes,
                            Amd64SseIntKind::Align(imm) => VecOp::Align(imm),
                            _ => unreachable!(),
                        };
                        self.push(Op::Vec(op, vd, vs))
                    }
                };
                self.xmm[dst as usize] = Some(res);
            }
            Amd64Op::SseMovGpr {
                to_xmm,
                wide,
                xmm,
                gpr,
            } => {
                if to_xmm {
                    let val = self.read_reg(gpr);
                    let vec = self.push(Op::Bits {
                        to: Type::V128,
                        value: val,
                    });
                    self.xmm[xmm as usize] = Some(vec);
                } else {
                    let vs = self.xmm[xmm as usize].expect("XMM src");
                    let to = if wide { Type::I64 } else { Type::I32 };
                    let val = self.push(Op::Bits { to, value: vs });
                    self.write_reg(gpr, val);
                }
            }
            Amd64Op::SseExtractWord { dst, src, lane } => {
                let vs = self.xmm[src as usize].expect("XMM src");
                let extracted = self.push(Op::VecToInt(VecToInt::ExtractWord(lane), vs));
                self.write_reg(dst, extracted);
            }
            Amd64Op::SseByteMask { dst, src } => {
                let vs = self.xmm[src as usize].expect("XMM src");
                let mask = self.push(Op::VecToInt(VecToInt::ByteMask(true), vs));
                self.write_reg(dst, mask);
            }
            Amd64Op::SseCvt { kind, dst, src } => {
                let Amd64SseOperand::Xmm(d) = dst else {
                    unreachable!("unadmitted SseCvt dst");
                };
                let res = match kind {
                    Amd64SseCvtKind::Cvtdq2ps => {
                        let vs = self.lower_sse_src(src, 16, true, inst_idx);
                        self.push(Op::VecUnary(VecUnary::FromInt4s, vs))
                    }
                    Amd64SseCvtKind::Cvtdq2pd => {
                        let vs = self.lower_sse_src(src, 8, false, inst_idx);
                        self.push(Op::VecUnary(VecUnary::FromInt2d, vs))
                    }
                    Amd64SseCvtKind::Cvtps2pd | Amd64SseCvtKind::Cvtpd2ps => {
                        let widen = kind == Amd64SseCvtKind::Cvtps2pd;
                        let a =
                            self.lower_sse_src(src, if widen { 8 } else { 16 }, !widen, inst_idx);
                        self.push(Op::SseConvert {
                            kind: if widen {
                                SseConvertKind::WidenPacked
                            } else {
                                SseConvertKind::NarrowPacked
                            },
                            a,
                            proved: true,
                        })
                    }
                    Amd64SseCvtKind::Cvtss2sd => {
                        let vs = self.lower_sse_src(src, 4, false, inst_idx);
                        let vd = self.xmm[d as usize].expect("XMM dst");
                        let widened = self.push(Op::VecUnary(VecUnary::WidenScalar, vs));
                        self.push(Op::Vec(VecOp::Insert64(false, false), vd, widened))
                    }
                    Amd64SseCvtKind::Cvtsd2ss => {
                        let vs = self.lower_sse_src(src, 8, false, inst_idx);
                        let vd = self.xmm[d as usize].expect("XMM dst");
                        let narrowed = self.push(Op::VecUnary(VecUnary::NarrowScalar, vs));
                        self.push(Op::Vec(VecOp::MoveLow32, vd, narrowed))
                    }
                    other => unreachable!("unadmitted SseCvt kind: {other:?}"),
                };
                self.xmm[d as usize] = Some(res);
            }
            Amd64Op::SseCmp { kind, dst, src } => {
                let (width, fkind) = match kind {
                    Amd64SseCmpKind::Ucomiss => (32u8, FlagKind::UnorderedCompare),
                    Amd64SseCmpKind::Comiss => (32u8, FlagKind::OrderedCompare),
                    Amd64SseCmpKind::Ucomisd => (64u8, FlagKind::UnorderedCompare),
                    Amd64SseCmpKind::Comisd => (64u8, FlagKind::OrderedCompare),
                };
                let bytes = if width == 32 { 4 } else { 8 };
                let vs = self.lower_sse_src(src, bytes, false, inst_idx);
                let vd = self.xmm[dst as usize].expect("XMM dst");
                let (a, b) = if width == 64 {
                    (
                        self.push(Op::Bits {
                            to: Type::F64,
                            value: vd,
                        }),
                        self.push(Op::Bits {
                            to: Type::F64,
                            value: vs,
                        }),
                    )
                } else {
                    (vd, vs)
                };
                self.set_flags(fkind, width, a, b);
                // Clear pending FP validation flag in verify.rs:effects() since
                // Amd64 runtime checks default MXCSR on entry and uses native fcmp.
                self.emit_effect(Op::Validate);
            }
            Amd64Op::Nop | Amd64Op::Fence => {}
            Amd64Op::Jcc { .. } | Amd64Op::JmpRel { .. } | Amd64Op::JmpIndR(_) => {}
            other => unreachable!("unadmitted AMD64 op in SSA lowerer: {other:?}"),
        }
        if let Some(prev_rsp) = prev_rsp {
            let new_rsp = self.regs[4].expect("RSP live after modification");
            let after =
                self.snapshot_record(next_rip, inst_idx + 1, self.refund_base - (inst_idx + 1));
            if self.record_counts_enabled {
                self.record_prefix_counts
                    .insert(after, self.block.prefix_counts[idx + 1]);
            }
            self.emit_effect(Op::Amd64StackGuard {
                prev_rsp,
                new_rsp,
                after,
            });
        }
    }
}

// An early flag read or a partially defining arithmetic instruction
// can observe the preceding iteration. Other loops keep lazy fault recovery.
fn reads_loop_flags(block: &Amd64Block, written: u8) -> bool {
    let mut defined = 0u8;
    for inst in &block.insts {
        let mut inherited = inst.reads_flags;
        if inst.writes_flags != 0 {
            inherited |= ARITH_FLAGS & !inst.writes_flags;
        }
        if inherited & !defined & written != 0 {
            return true;
        }
        defined |= inst.writes_flags;
    }
    false
}

/// Lower a validated `Amd64Block` through the shared SSA IR and optimization
/// pipeline. Returns `None` if the block is kept on Tier-1.
pub(crate) fn lower_amd64_block(block: &Amd64Block) -> Option<Amd64SsaUnit> {
    if !can_lower(block) {
        return None;
    }
    let usage = scan_usage(block);
    let touched_gpr = usage.read_gpr | usage.write_gpr;
    let touched_xmm = usage.read_xmm | usage.write_xmm;
    let kept_gpr = !usage.write_gpr;
    let kept_xmm = !usage.write_xmm;
    let n = block.insts.len() as u32;

    let mut func = Func {
        guest_mode: GuestMode::Amd64,
        kept_gpr,
        kept_xmm,
        ..Func::default()
    };

    // Placeholder entry record; filled once entry params are created.
    let entry_rec = func.amd64_record(Amd64IrRecord {
        rip: block.entry_rip,
        inst_idx: 0,
        refund: n,
        regs: [None; 16],
        rflags: None,
        xmm: [None; 16],
    });
    let b0 = func.block(Some(Head { record: entry_rec }));

    let mut regs = [None; 16];
    let mut xmm = [None; 16];
    for i in 0..16u8 {
        if (touched_gpr >> i) & 1 != 0 {
            let v = func.param(b0, Type::I64);
            func.entry.push(Source::Reg64(i));
            regs[i as usize] = Some(v);
        }
    }
    for i in 0..16u8 {
        if (touched_xmm >> i) & 1 != 0 {
            let v = func.param(b0, Type::V128);
            func.entry.push(Source::Xmm(i));
            xmm[i as usize] = Some(v);
        }
    }
    let entry_flags = func.param(b0, Type::Flags);
    func.entry.push(Source::Eflags);
    let gs_base = if block.uses_gs {
        let v = func.param(b0, Type::I64);
        func.entry.push(Source::GsBase);
        Some(v)
    } else {
        None
    };

    {
        let rec = &mut func.amd64_records[entry_rec.0 as usize];
        for i in 0..16 {
            if (kept_gpr >> i) & 1 == 0 {
                rec.regs[i] = regs[i].map(Location::At);
            }
            if (kept_xmm >> i) & 1 == 0 {
                rec.xmm[i] = xmm[i].map(Location::At);
            }
        }
        rec.rflags = Some(Location::Recipe(Recipe::Eflags(entry_flags)));
    }

    let mut exits = BTreeMap::new();
    let mut backedge_record = None;
    let mut loop_rflags_param = None;

    let store_inst_indices = if block.is_self_loop {
        let carried_gprs: Vec<u8> = (0..16u8)
            .filter(|&i| (usage.write_gpr >> i) & 1 != 0)
            .collect();
        let carried_xmms: Vec<u8> = (0..16u8)
            .filter(|&i| (usage.write_xmm >> i) & 1 != 0)
            .collect();
        let carried_flags = reads_loop_flags(block, usage.total_writes_flags);
        let (fixup, fixup_fault_before_idx) = match detect_backedge_flag_fixup(block, &usage) {
            _ if carried_flags => (None, None),
            Some((fx, fb)) => (Some(fx), fb),
            None => (None, None),
        };
        let need_loop_rflags = fixup.is_none()
            && (usage.has_faulting_op || carried_flags)
            && usage.total_writes_flags != 0;

        let init_rflags = need_loop_rflags.then(|| {
            func.push(
                b0,
                Op::Bits {
                    to: Type::I64,
                    value: entry_flags,
                },
            )
            .expect("entry rflags bits")
        });

        let mut pre_args = Vec::with_capacity(
            carried_gprs.len() + carried_xmms.len() + usize::from(need_loop_rflags),
        );
        for &g in &carried_gprs {
            pre_args.push(regs[g as usize].expect("written GPR loaded"));
        }
        for &x in &carried_xmms {
            pre_args.push(xmm[x as usize].expect("written XMM loaded"));
        }
        if let Some(rf) = init_rflags {
            pre_args.push(rf);
        }

        let head_rec = func.amd64_record(Amd64IrRecord {
            rip: block.entry_rip,
            inst_idx: 0,
            refund: n,
            regs: [None; 16],
            rflags: None,
            xmm: [None; 16],
        });
        let b1 = func.block(Some(Head { record: head_rec }));
        let mut loop_regs = regs;
        let mut loop_xmm = xmm;
        for &g in &carried_gprs {
            loop_regs[g as usize] = Some(func.param(b1, Type::I64));
        }
        for &x in &carried_xmms {
            loop_xmm[x as usize] = Some(func.param(b1, Type::V128));
        }
        let loop_rflags = if need_loop_rflags {
            let idx = func.blocks[b1.0 as usize].params.len();
            loop_rflags_param = Some(idx);
            Some(func.param(b1, Type::I64))
        } else {
            None
        };
        {
            let rec = &mut func.amd64_records[head_rec.0 as usize];
            for i in 0..16 {
                if (kept_gpr >> i) & 1 == 0 {
                    rec.regs[i] = loop_regs[i].map(Location::At);
                }
                if (kept_xmm >> i) & 1 == 0 {
                    rec.xmm[i] = loop_xmm[i].map(Location::At);
                }
            }
            rec.rflags = Some(match loop_rflags {
                Some(rf) => Location::At(rf),
                None => Location::Recipe(Recipe::Eflags(entry_flags)),
            });
        }
        func.end(
            b0,
            End::Jump(Target {
                block: b1,
                args: pre_args,
                charge: 0,
            }),
        );

        let mut low = Lowerer {
            block,
            func,
            cur_block: b1,
            regs: loop_regs,
            xmm: loop_xmm,
            cur_flags: entry_flags,
            entry_flags,
            loop_rflags,
            flags_written_in_block: false,
            elide_flags: fixup.is_some(),
            gs_base,
            kept_gpr,
            kept_xmm,
            refund_base: n,
            fault_key_base: 0,
            record_counts_enabled: false,
            record_prefix_counts: BTreeMap::new(),
            store_inst_indices: BTreeMap::new(),
        };
        let last_idx = block.insts.len() - 1;
        if carried_flags && let Some(value) = loop_rflags {
            low.cur_flags = low.push(Op::Bits {
                to: Type::Flags,
                value,
            });
        }
        let mut idx = 0;
        while idx < last_idx {
            if let Amd64Op::Jcc { cc, target } = block.insts[idx].op {
                if target >= block.end_rip {
                    low.side_exit(idx, cc, target, &mut exits);
                    idx += 1;
                    continue;
                }
                // The decoder proved that the skipped arm has no memory,
                // flag or control effects. Merge whole 64-bit registers so
                // a skipped 32-bit write preserves the original high half.
                let join = block.insts.iter().position(|i| i.rip == target)?;
                let count = u8::try_from(join.checked_sub(idx + 1)?).ok()?;
                if count == 0 || join > last_idx {
                    return None;
                }
                let cond = low.push(Op::Test {
                    flags: low.cur_flags,
                    cond: cond_to_cc(cc),
                });
                low.emit_effect(Op::Amd64RefundIf { cond, count });
                let saved = low.regs;
                for arm in idx + 1..join {
                    low.lower_inst(arm);
                }
                for (g, before) in saved.into_iter().enumerate() {
                    if before != low.regs[g] {
                        let next = low.push(Op::Select {
                            cond,
                            a: before?,
                            b: low.regs[g]?,
                        });
                        low.regs[g] = Some(next);
                    }
                }
                idx = join;
            } else {
                low.lower_inst(idx);
                idx += 1;
            }
        }
        let Amd64Terminator::Branch {
            cc, fallthrough, ..
        } = block.terminator
        else {
            unreachable!("self-loop terminator must be Branch");
        };
        let cond = if let Some(fx) = fixup {
            let w = if fx.last_writer.width == 8 {
                OperandWidth::Bits64
            } else {
                OperandWidth::Bits32
            };
            let last_res = low.read_reg(Amd64Reg {
                index: fx.last_writer.dst_gpr,
                width: w,
                high_byte: false,
            });
            let branch_flags = low.push(Op::Flags {
                kind: FlagKind::Logic,
                width: fx.last_writer.width,
                a: last_res,
                b: last_res,
                prior: Some(entry_flags),
            });
            low.push(Op::Test {
                flags: branch_flags,
                cond: cond_to_cc(cc),
            })
        } else {
            low.push(Op::Test {
                flags: low.cur_flags,
                cond: cond_to_cc(cc),
            })
        };
        let next_rflags = need_loop_rflags.then(|| {
            let f = low.cur_flags;
            low.push(Op::Bits {
                to: Type::I64,
                value: f,
            })
        });
        let mut back_args = Vec::with_capacity(
            carried_gprs.len() + carried_xmms.len() + usize::from(need_loop_rflags),
        );
        for &g in &carried_gprs {
            back_args.push(low.regs[g as usize].expect("written GPR"));
        }
        for &x in &carried_xmms {
            back_args.push(low.xmm[x as usize].expect("written XMM"));
        }
        if let Some(rf) = next_rflags {
            back_args.push(rf);
        }

        // With `fixup`, `backedge_record` keeps `entry_flags` live for ColdStub reconstruction.
        backedge_record = Some(low.snapshot_record(block.entry_rip, 0, 0));
        let b_fall = low.func.block(None);
        let fall_rec = if let Some(fx) = fixup {
            low.cur_block = b_fall;
            low.elide_flags = false;
            let prior = if let Some(cfw) = fx.cf_writer {
                emit_reconstructed_flags(&mut low, cfw, entry_flags)
            } else {
                entry_flags
            };
            let exit_flags = emit_reconstructed_flags(&mut low, fx.last_writer, prior);
            low.cur_flags = exit_flags;
            low.flags_written_in_block = true;
            low.snapshot_record(fallthrough, n, 0)
        } else {
            low.snapshot_record(fallthrough, n, 0)
        };
        low.func.end(b_fall, End::Exit(fall_rec));
        exits.insert(
            fall_rec,
            Amd64SsaExit::Direct {
                record: fall_rec,
                target_rip: fallthrough,
                link_kind: Amd64LinkKind::Fallthrough,
            },
        );
        low.func.end(
            b1,
            End::Branch {
                cond,
                taken: Target {
                    block: b1,
                    args: back_args,
                    charge: n as i32,
                },
                fall: Target {
                    block: b_fall,
                    args: Vec::new(),
                    charge: 0,
                },
            },
        );
        func = low.func;
        (low.store_inst_indices, fixup, fixup_fault_before_idx)
    } else {
        let mut low = Lowerer {
            block,
            func,
            cur_block: b0,
            regs,
            xmm,
            cur_flags: entry_flags,
            entry_flags,
            loop_rflags: None,
            flags_written_in_block: false,
            elide_flags: false,
            gs_base,
            kept_gpr,
            kept_xmm,
            refund_base: n,
            fault_key_base: 0,
            record_counts_enabled: false,
            record_prefix_counts: BTreeMap::new(),
            store_inst_indices: BTreeMap::new(),
        };
        let is_inst_term = matches!(
            block.terminator,
            Amd64Terminator::Branch { .. }
                | Amd64Terminator::Jump { .. }
                | Amd64Terminator::IndirectJump
                | Amd64Terminator::CallDirect { .. }
                | Amd64Terminator::IndirectCall { .. }
                | Amd64Terminator::Return { .. }
        );
        let body_len = if is_inst_term {
            block.insts.len() - 1
        } else {
            block.insts.len()
        };
        for (idx, inst) in block.insts.iter().take(body_len).enumerate() {
            if let Amd64Op::Jcc { cc, target } = inst.op {
                low.side_exit(idx, cc, target, &mut exits);
            } else {
                low.lower_inst(idx);
            }
        }
        match block.terminator {
            Amd64Terminator::Branch {
                cc,
                taken,
                fallthrough,
            } => {
                let cond = low.push(Op::Test {
                    flags: low.cur_flags,
                    cond: cond_to_cc(cc),
                });
                let taken_rec = low.snapshot_record(taken, n, 0);
                let fall_rec = low.snapshot_record(fallthrough, n, 0);
                let b_taken = low.func.block(None);
                let b_fall = low.func.block(None);
                low.func.end(b_taken, End::Exit(taken_rec));
                low.func.end(b_fall, End::Exit(fall_rec));
                exits.insert(
                    taken_rec,
                    Amd64SsaExit::Direct {
                        record: taken_rec,
                        target_rip: taken,
                        link_kind: Amd64LinkKind::BranchTaken,
                    },
                );
                exits.insert(
                    fall_rec,
                    Amd64SsaExit::Direct {
                        record: fall_rec,
                        target_rip: fallthrough,
                        link_kind: Amd64LinkKind::BranchFallthrough,
                    },
                );
                low.func.end(
                    b0,
                    End::Branch {
                        cond,
                        taken: Target {
                            block: b_taken,
                            args: Vec::new(),
                            charge: 0,
                        },
                        fall: Target {
                            block: b_fall,
                            args: Vec::new(),
                            charge: 0,
                        },
                    },
                );
            }
            Amd64Terminator::Jump { target } => {
                let rec = low.snapshot_record(target, n, 0);
                low.func.end(b0, End::Exit(rec));
                exits.insert(
                    rec,
                    Amd64SsaExit::Direct {
                        record: rec,
                        target_rip: target,
                        link_kind: Amd64LinkKind::Jump,
                    },
                );
            }
            Amd64Terminator::Fallthrough { next_rip } => {
                let rec = low.snapshot_record(next_rip, n, 0);
                low.func.end(b0, End::Exit(rec));
                exits.insert(
                    rec,
                    Amd64SsaExit::Direct {
                        record: rec,
                        target_rip: next_rip,
                        link_kind: Amd64LinkKind::Fallthrough,
                    },
                );
            }
            Amd64Terminator::Fallback { rip, .. } => {
                let rec = low.snapshot_record(rip, n, 0);
                low.func.end(b0, End::Exit(rec));
                exits.insert(rec, Amd64SsaExit::Fallback { record: rec, rip });
            }
            Amd64Terminator::IndirectJump => {
                let last = block.insts.last().unwrap();
                match last.op {
                    Amd64Op::JmpIndR(target_gpr) => {
                        let rec = low.snapshot_record(block.end_rip, n, 0);
                        low.func.end(b0, End::Exit(rec));
                        exits.insert(
                            rec,
                            Amd64SsaExit::IndirectJump {
                                record: rec,
                                target_gpr,
                            },
                        );
                    }
                    Amd64Op::JmpIndM(addr) => {
                        let term_rip = last.rip;
                        let rec = low.snapshot_record(term_rip, n - 1, 1);
                        low.func.end(b0, End::Exit(rec));
                        exits.insert(
                            rec,
                            Amd64SsaExit::IndirectJumpMem {
                                record: rec,
                                addr,
                                term_rip,
                            },
                        );
                    }
                    _ => return None,
                }
            }
            Amd64Terminator::CallDirect { target, return_rip } => {
                let term_rip = block.insts.last().unwrap().rip;
                let rec = low.snapshot_record(term_rip, n - 1, 1);
                low.func.end(b0, End::Exit(rec));
                exits.insert(
                    rec,
                    Amd64SsaExit::CallDirect {
                        record: rec,
                        target_rip: target,
                        ret_rip: return_rip,
                        term_rip,
                    },
                );
            }
            Amd64Terminator::IndirectCall { return_rip } => {
                let last = block.insts.last().unwrap();
                let term_rip = last.rip;
                let rec = low.snapshot_record(term_rip, n - 1, 1);
                match last.op {
                    Amd64Op::CallIndR(target_gpr) => {
                        low.func.end(b0, End::Exit(rec));
                        exits.insert(
                            rec,
                            Amd64SsaExit::CallIndirectReg {
                                record: rec,
                                target_gpr,
                                ret_rip: return_rip,
                                term_rip,
                            },
                        );
                    }
                    Amd64Op::CallIndM(addr) => {
                        low.func.end(b0, End::Exit(rec));
                        exits.insert(
                            rec,
                            Amd64SsaExit::CallIndirectMem {
                                record: rec,
                                addr,
                                ret_rip: return_rip,
                                term_rip,
                            },
                        );
                    }
                    _ => return None,
                }
            }
            Amd64Terminator::Return { pop_imm } => {
                let term_rip = block.insts.last().unwrap().rip;
                let rec = low.snapshot_record(term_rip, n - 1, 1);
                low.func.end(b0, End::Exit(rec));
                exits.insert(
                    rec,
                    Amd64SsaExit::Return {
                        record: rec,
                        pop_imm,
                        term_rip,
                    },
                );
            }
        }
        func = low.func;
        (low.store_inst_indices, None, None)
    };
    let (store_inst_indices, backedge_flag_fixup, fixup_fault_before_idx) = store_inst_indices;

    func.amd64_backedge_record = backedge_record;
    verify::verify(&func).expect("AMD64 SSA pre-opt verify");
    passes::run_amd64(&mut func);
    verify::verify(&func).expect("AMD64 SSA post-opt verify");

    // If constant folding collapsed a self-loop's conditional backedge into an
    // unconditional jump (either 1-iteration exit or infinite loop), fall back
    // to the baseline emitter so budget checks and block counters stay exact.
    if block.is_self_loop
        && !matches!(
            func.blocks.get(1).map(|b| &b.end),
            Some(End::Branch { taken, .. }) if taken.block == Block(1)
        )
    {
        return None;
    }

    Some(Amd64SsaUnit {
        func,
        entry_rip: block.entry_rip,
        end_rip: block.end_rip,
        inst_count: n,
        is_self_loop: block.is_self_loop,
        is_cfg_loop: false,
        uses_mem: block.uses_mem,
        uses_xmm: block.uses_xmm,
        uses_gs: block.uses_gs,
        needs_default_mxcsr: usage.needs_default_mxcsr,
        prefix_counts: block.prefix_counts.clone(),
        block_total_counts: Vec::new(),
        edge_refunds: BTreeMap::new(),
        record_prefix_counts: BTreeMap::new(),
        exits,
        backedge_record,
        backedge_flag_fixup,
        fixup_fault_before_idx,
        loop_rflags_param,
        store_inst_indices,
    })
}

fn cfg_block_flag_summary(block: &Amd64Block) -> (bool, bool, bool) {
    let mut written = 0u8;
    let mut reads_before_write = false;
    let mut faults_before_write = false;
    for inst in &block.insts {
        let preserves_cf = matches!(
            inst.op,
            Amd64Op::IncR(_) | Amd64Op::DecR(_) | Amd64Op::IncM { .. } | Amd64Op::DecM { .. }
        );
        if (written & ARITH_FLAGS) != ARITH_FLAGS {
            if (inst.reads_flags & !written) != 0 || (preserves_cf && (written & 1) == 0) {
                reads_before_write = true;
            }
            if inst_can_fault_t2(inst) {
                faults_before_write = true;
            }
        }
        written |= inst.writes_flags;
    }
    (
        reads_before_write,
        faults_before_write,
        (written & ARITH_FLAGS) == ARITH_FLAGS,
    )
}

/// Lower a discovered multi-block natural CFG loop (`Amd64CfgLoop`) into a
/// single `Amd64SsaUnit` with internal branches and conservative per-iteration
/// budget accounting (edge refunds telescope to exact executed counts).
pub(crate) fn lower_amd64_cfg_loop(cfg: &Amd64CfgLoop) -> Option<Amd64SsaUnit> {
    let k = cfg.blocks.len();
    if k < 2 {
        return None;
    }
    let head = &cfg.blocks[0];
    let head_rip = head.entry_rip;

    let mut rip_to_idx: BTreeMap<u64, usize> = BTreeMap::new();
    let mut read_gpr = 0u16;
    let mut write_gpr = 0u16;
    let mut read_xmm = 0u16;
    let mut write_xmm = 0u16;
    let mut total_writes_flags = 0u8;
    let mut uses_mem = false;
    let mut uses_xmm = false;
    let mut uses_gs = false;
    let mut needs_default_mxcsr = false;

    for (i, blk) in cfg.blocks.iter().enumerate() {
        if !can_lower(blk) || blk.insts.iter().any(|i| i.modifies_rsp) {
            return None;
        }
        let body_len = match blk.terminator {
            Amd64Terminator::Branch { .. } | Amd64Terminator::Jump { .. } => blk.insts.len() - 1,
            Amd64Terminator::Fallthrough { .. } => blk.insts.len(),
            _ => return None,
        };
        if blk.insts[..body_len]
            .iter()
            .any(|inst| matches!(inst.op, Amd64Op::Jcc { .. }))
        {
            return None;
        }
        rip_to_idx.insert(blk.entry_rip, i);
        let u = scan_usage(blk);
        read_gpr |= u.read_gpr;
        write_gpr |= u.write_gpr;
        read_xmm |= u.read_xmm;
        write_xmm |= u.write_xmm;
        total_writes_flags |= u.total_writes_flags;
        uses_mem |= blk.uses_mem;
        uses_xmm |= blk.uses_xmm;
        uses_gs |= blk.uses_gs;
        needs_default_mxcsr |= u.needs_default_mxcsr;
    }

    let succs_of = |blk: &Amd64Block| -> [Option<u64>; 2] {
        match blk.terminator {
            Amd64Terminator::Branch {
                taken, fallthrough, ..
            } => [Some(taken), Some(fallthrough)],
            Amd64Terminator::Jump { target } => [Some(target), None],
            Amd64Terminator::Fallthrough { next_rip } => [Some(next_rip), None],
            _ => [None, None],
        }
    };

    // Reverse-topological max instruction count from start of block i to iteration end.
    let mut max_to_end = vec![0u32; k];
    for i in (0..k).rev() {
        let mut succ_m = 0u32;
        for succ in succs_of(&cfg.blocks[i]).into_iter().flatten() {
            if let Some(&j) = rip_to_idx.get(&succ)
                && j > 0
            {
                debug_assert!(j > i, "CFG loop blocks must be topologically sorted");
                succ_m = succ_m.max(max_to_end[j]);
            }
        }
        max_to_end[i] = cfg.blocks[i].insts.len() as u32 + succ_m;
    }

    // Count internal predecessors (excluding backedges to head) for blocks 1..k.
    let mut preds = vec![0usize; k];
    for blk in &cfg.blocks {
        for succ in succs_of(blk).into_iter().flatten() {
            if let Some(&j) = rip_to_idx.get(&succ)
                && j > 0
            {
                preds[j] += 1;
            }
        }
    }

    // Flag liveness per block: whether incoming flags may be read or snapshotted
    // before all 6 ARITH_FLAGS are overwritten.
    let summaries: Vec<(bool, bool, bool)> =
        cfg.blocks.iter().map(cfg_block_flag_summary).collect();
    let mut needs_flags_in = vec![false; k];
    let mut reads_flags_in = vec![false; k];
    for i in (0..k).rev() {
        let (reads, faults, writes_all) = summaries[i];
        let mut succ_needs = false;
        let mut succ_reads = false;
        for succ in succs_of(&cfg.blocks[i]).into_iter().flatten() {
            if let Some(&j) = rip_to_idx.get(&succ)
                && j > 0
            {
                succ_needs |= needs_flags_in[j];
                succ_reads |= reads_flags_in[j];
            } else {
                // Exit or backedge needs valid RFLAGS.
                succ_needs = true;
            }
        }
        needs_flags_in[i] = reads || faults || (!writes_all && succ_needs);
        reads_flags_in[i] = reads || (!writes_all && succ_reads);
    }

    let touched_gpr = read_gpr | write_gpr;
    let touched_xmm = read_xmm | write_xmm;
    let kept_gpr = !write_gpr;
    let kept_xmm = !write_xmm;
    let carried_gprs: Vec<u8> = (0..16u8).filter(|&i| (write_gpr >> i) & 1 != 0).collect();
    let carried_xmms: Vec<u8> = (0..16u8).filter(|&i| (write_xmm >> i) & 1 != 0).collect();
    let need_loop_rflags = total_writes_flags != 0;

    let mut func = Func {
        guest_mode: GuestMode::Amd64,
        kept_gpr,
        kept_xmm,
        ..Func::default()
    };

    let entry_rec = func.amd64_record(Amd64IrRecord {
        rip: head_rip,
        inst_idx: 0,
        refund: max_to_end[0],
        regs: [None; 16],
        rflags: None,
        xmm: [None; 16],
    });
    let b0 = func.block(Some(Head { record: entry_rec }));

    let mut regs = [None; 16];
    let mut xmm = [None; 16];
    for i in 0..16u8 {
        if (touched_gpr >> i) & 1 != 0 {
            let v = func.param(b0, Type::I64);
            func.entry.push(Source::Reg64(i));
            regs[i as usize] = Some(v);
        }
    }
    for i in 0..16u8 {
        if (touched_xmm >> i) & 1 != 0 {
            let v = func.param(b0, Type::V128);
            func.entry.push(Source::Xmm(i));
            xmm[i as usize] = Some(v);
        }
    }
    let entry_flags = func.param(b0, Type::Flags);
    func.entry.push(Source::Eflags);
    let gs_base = if uses_gs {
        let v = func.param(b0, Type::I64);
        func.entry.push(Source::GsBase);
        Some(v)
    } else {
        None
    };

    {
        let rec = &mut func.amd64_records[entry_rec.0 as usize];
        for i in 0..16 {
            if (kept_gpr >> i) & 1 == 0 {
                rec.regs[i] = regs[i].map(Location::At);
            }
            if (kept_xmm >> i) & 1 == 0 {
                rec.xmm[i] = xmm[i].map(Location::At);
            }
        }
        rec.rflags = Some(Location::Recipe(Recipe::Eflags(entry_flags)));
    }

    let init_rflags = need_loop_rflags.then(|| {
        func.push(
            b0,
            Op::Bits {
                to: Type::I64,
                value: entry_flags,
            },
        )
        .expect("entry rflags bits")
    });

    let mut pre_args =
        Vec::with_capacity(carried_gprs.len() + carried_xmms.len() + usize::from(need_loop_rflags));
    for &g in &carried_gprs {
        pre_args.push(regs[g as usize].expect("written GPR loaded"));
    }
    for &x in &carried_xmms {
        pre_args.push(xmm[x as usize].expect("written XMM loaded"));
    }
    if let Some(rf) = init_rflags {
        pre_args.push(rf);
    }

    // Create SSA blocks 1..=k corresponding to cfg.blocks[0..k].
    let head_rec = func.amd64_record(Amd64IrRecord {
        rip: head_rip,
        inst_idx: 0,
        refund: max_to_end[0],
        regs: [None; 16],
        rflags: None,
        xmm: [None; 16],
    });
    let mut ssa_blocks = Vec::with_capacity(k);
    let mut block_params_regs: Vec<[Option<Value>; 16]> = Vec::with_capacity(k);
    let mut block_params_xmm: Vec<[Option<Value>; 16]> = Vec::with_capacity(k);
    let mut block_params_rf: Vec<Option<Value>> = Vec::with_capacity(k);

    let b1 = func.block(Some(Head { record: head_rec }));
    let mut head_regs = regs;
    let mut head_xmm = xmm;
    for &g in &carried_gprs {
        head_regs[g as usize] = Some(func.param(b1, Type::I64));
    }
    for &x in &carried_xmms {
        head_xmm[x as usize] = Some(func.param(b1, Type::V128));
    }
    let loop_rflags_param = if need_loop_rflags {
        let idx = func.blocks[b1.0 as usize].params.len();
        block_params_rf.push(Some(func.param(b1, Type::I64)));
        Some(idx)
    } else {
        block_params_rf.push(None);
        None
    };
    {
        let rec = &mut func.amd64_records[head_rec.0 as usize];
        for i in 0..16 {
            if (kept_gpr >> i) & 1 == 0 {
                rec.regs[i] = head_regs[i].map(Location::At);
            }
            if (kept_xmm >> i) & 1 == 0 {
                rec.xmm[i] = head_xmm[i].map(Location::At);
            }
        }
        rec.rflags = Some(match block_params_rf[0] {
            Some(rf) => Location::At(rf),
            None => Location::Recipe(Recipe::Eflags(entry_flags)),
        });
    }
    ssa_blocks.push(b1);
    block_params_regs.push(head_regs);
    block_params_xmm.push(head_xmm);

    func.end(
        b0,
        End::Jump(Target {
            block: b1,
            args: pre_args,
            charge: 0,
        }),
    );

    for i in 1..k {
        if preds[i] >= 2 {
            // Join block gets a fresh Head record so verify::effects permits
            // differing prior Store regions on incoming arms.
            let join_rec = func.amd64_record(Amd64IrRecord {
                rip: cfg.blocks[i].entry_rip,
                inst_idx: 0,
                refund: max_to_end[i],
                regs: [None; 16],
                rflags: None,
                xmm: [None; 16],
            });
            let bi = func.block(Some(Head { record: join_rec }));
            let mut jregs = regs;
            let mut jxmm = xmm;
            for &g in &carried_gprs {
                jregs[g as usize] = Some(func.param(bi, Type::I64));
            }
            for &x in &carried_xmms {
                jxmm[x as usize] = Some(func.param(bi, Type::V128));
            }
            let jrf = (need_loop_rflags && needs_flags_in[i]).then(|| func.param(bi, Type::I64));
            ssa_blocks.push(bi);
            block_params_regs.push(jregs);
            block_params_xmm.push(jxmm);
            block_params_rf.push(jrf);
        } else {
            let bi = func.block(None);
            ssa_blocks.push(bi);
            block_params_regs.push([None; 16]);
            block_params_xmm.push([None; 16]);
            block_params_rf.push(None);
        }
    }

    let mut fault_key_bases = Vec::with_capacity(k);
    let mut key_acc = 0u32;
    for blk in &cfg.blocks {
        fault_key_bases.push(key_acc);
        key_acc += blk.insts.len() as u32;
    }

    type SingleInState = (
        [Option<Value>; 16],
        [Option<Value>; 16],
        Value,
        bool,
        Option<Value>,
    );
    let mut single_in: Vec<Option<SingleInState>> = vec![None; k];
    let mut exits = BTreeMap::new();
    let mut edge_refunds: BTreeMap<(u32, bool), u32> = BTreeMap::new();

    let mut low = Lowerer {
        block: head,
        func,
        cur_block: b1,
        regs: head_regs,
        xmm: head_xmm,
        cur_flags: entry_flags,
        entry_flags,
        loop_rflags: block_params_rf[0],
        flags_written_in_block: false,
        elide_flags: false,
        gs_base,
        kept_gpr,
        kept_xmm,
        refund_base: max_to_end[0],
        fault_key_base: fault_key_bases[0],
        record_counts_enabled: true,
        record_prefix_counts: BTreeMap::new(),
        store_inst_indices: BTreeMap::new(),
    };

    for i in 0..k {
        let blk = &cfg.blocks[i];
        let sb = ssa_blocks[i];
        low.block = blk;
        low.cur_block = sb;
        low.refund_base = max_to_end[i];
        low.fault_key_base = fault_key_bases[i];

        if i == 0 {
            low.regs = block_params_regs[0];
            low.xmm = block_params_xmm[0];
            low.loop_rflags = block_params_rf[0];
            low.flags_written_in_block = false;
            low.cur_flags = if reads_flags_in[0]
                && let Some(rf) = low.loop_rflags
            {
                low.push(Op::Bits {
                    to: Type::Flags,
                    value: rf,
                })
            } else {
                entry_flags
            };
        } else if preds[i] >= 2 {
            low.regs = block_params_regs[i];
            low.xmm = block_params_xmm[i];
            low.loop_rflags = block_params_rf[i];
            low.flags_written_in_block = false;
            low.cur_flags = if reads_flags_in[i]
                && let Some(rf) = low.loop_rflags
            {
                low.push(Op::Bits {
                    to: Type::Flags,
                    value: rf,
                })
            } else {
                entry_flags
            };
        } else {
            let (in_regs, in_xmm, in_flags, in_written, in_loop_rf) = single_in[i]?;
            low.regs = in_regs;
            low.xmm = in_xmm;
            low.cur_flags = in_flags;
            low.flags_written_in_block = in_written;
            low.loop_rflags = in_loop_rf;
        }

        let n_i = blk.insts.len() as u32;
        let body_len = match blk.terminator {
            Amd64Terminator::Branch { .. } | Amd64Terminator::Jump { .. } => blk.insts.len() - 1,
            Amd64Terminator::Fallthrough { .. } => blk.insts.len(),
            _ => return None,
        };
        for idx in 0..body_len {
            low.lower_inst(idx);
        }

        let build_args = |low: &mut Lowerer<'_>, want_rf: bool| -> Vec<Value> {
            let mut args =
                Vec::with_capacity(carried_gprs.len() + carried_xmms.len() + usize::from(want_rf));
            for &g in &carried_gprs {
                args.push(low.regs[g as usize].expect("carried GPR"));
            }
            for &x in &carried_xmms {
                args.push(low.xmm[x as usize].expect("carried XMM"));
            }
            if want_rf {
                let rf = if !low.flags_written_in_block
                    && let Some(existing) = low.loop_rflags
                {
                    existing
                } else {
                    low.push(Op::Bits {
                        to: Type::I64,
                        value: low.cur_flags,
                    })
                };
                args.push(rf);
            }
            args
        };

        let mut lower_target = |low: &mut Lowerer<'_>,
                                edge_flag: bool,
                                target_rip: u64,
                                link_kind: Amd64LinkKind|
         -> Target {
            let target_m = rip_to_idx
                .get(&target_rip)
                .filter(|&&j| j > 0)
                .map_or(0, |&j| max_to_end[j]);
            let refund = (max_to_end[i] - n_i) - target_m;
            if refund > 0 {
                edge_refunds.insert((sb.0, edge_flag), refund);
            }
            if target_rip == head_rip {
                let args = build_args(low, need_loop_rflags);
                Target {
                    block: b1,
                    args,
                    charge: 0,
                }
            } else if let Some(&j) = rip_to_idx.get(&target_rip) {
                if preds[j] >= 2 {
                    let args = build_args(low, block_params_rf[j].is_some());
                    Target {
                        block: ssa_blocks[j],
                        args,
                        charge: 0,
                    }
                } else {
                    single_in[j] = Some((
                        low.regs,
                        low.xmm,
                        low.cur_flags,
                        low.flags_written_in_block,
                        low.loop_rflags,
                    ));
                    Target {
                        block: ssa_blocks[j],
                        args: Vec::new(),
                        charge: 0,
                    }
                }
            } else {
                let rec = low.snapshot_record(target_rip, n_i, 0);
                let b_exit = low.func.block(None);
                low.func.end(b_exit, End::Exit(rec));
                exits.insert(
                    rec,
                    Amd64SsaExit::Direct {
                        record: rec,
                        target_rip,
                        link_kind,
                    },
                );
                Target {
                    block: b_exit,
                    args: Vec::new(),
                    charge: 0,
                }
            }
        };

        match blk.terminator {
            Amd64Terminator::Branch {
                cc,
                taken,
                fallthrough,
            } => {
                let cond = low.push(Op::Test {
                    flags: low.cur_flags,
                    cond: cond_to_cc(cc),
                });
                let t_target = lower_target(&mut low, true, taken, Amd64LinkKind::BranchTaken);
                let f_target = lower_target(
                    &mut low,
                    false,
                    fallthrough,
                    Amd64LinkKind::BranchFallthrough,
                );
                low.func.end(
                    sb,
                    End::Branch {
                        cond,
                        taken: t_target,
                        fall: f_target,
                    },
                );
            }
            Amd64Terminator::Jump { target } => {
                let j_target = lower_target(&mut low, true, target, Amd64LinkKind::Jump);
                low.func.end(sb, End::Jump(j_target));
            }
            Amd64Terminator::Fallthrough { next_rip } => {
                let f_target = lower_target(&mut low, true, next_rip, Amd64LinkKind::Fallthrough);
                low.func.end(sb, End::Jump(f_target));
            }
            _ => return None,
        }
    }

    let mut func = low.func;
    let store_inst_indices = low.store_inst_indices;
    let record_prefix_counts = low.record_prefix_counts;
    let expected_blocks = func.blocks.len();

    func.amd64_backedge_record = Some(head_rec);
    verify::verify(&func).ok()?;
    passes::run_amd64(&mut func);
    if func.blocks.len() != expected_blocks {
        return None;
    }
    verify::verify(&func).ok()?;

    let mut block_total_counts = vec![BlockPrefixCounts::default(); expected_blocks];
    for (i, blk) in cfg.blocks.iter().enumerate() {
        block_total_counts[i + 1] = blk.total_counts();
    }

    let end_rip = cfg
        .blocks
        .iter()
        .map(|b| b.end_rip)
        .max()
        .unwrap_or(head.end_rip);
    Some(Amd64SsaUnit {
        func,
        entry_rip: head_rip,
        end_rip,
        inst_count: max_to_end[0],
        is_self_loop: true,
        is_cfg_loop: true,
        uses_mem,
        uses_xmm,
        uses_gs,
        needs_default_mxcsr,
        prefix_counts: head.prefix_counts.clone(),
        block_total_counts,
        edge_refunds,
        record_prefix_counts,
        exits,
        backedge_record: Some(head_rec),
        backedge_flag_fixup: None,
        fixup_fault_before_idx: None,
        loop_rflags_param,
        store_inst_indices,
    })
}

fn reversible_flag_op(op: Amd64Op) -> Option<ReversibleFlagOp> {
    match op {
        Amd64Op::IncR(dst) if matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64) => {
            Some(ReversibleFlagOp {
                dst_gpr: dst.index,
                reconstruct_op: IntOp::Sub,
                rhs: 1,
                kind: FlagKind::Increment,
                width: width_bytes(dst.width),
            })
        }
        Amd64Op::DecR(dst) if matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64) => {
            Some(ReversibleFlagOp {
                dst_gpr: dst.index,
                reconstruct_op: IntOp::Add,
                rhs: 1,
                kind: FlagKind::Decrement,
                width: width_bytes(dst.width),
            })
        }
        Amd64Op::AluRImm {
            op: kind_op @ (Amd64Alu::Add | Amd64Alu::Sub),
            dst,
            imm,
        } if matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64) => {
            let rhs = if dst.width == OperandWidth::Bits64 {
                imm
            } else {
                u64::from(imm as u32)
            };
            let (kind, reconstruct_op) = if kind_op == Amd64Alu::Add {
                (FlagKind::Add, IntOp::Sub)
            } else {
                (FlagKind::Sub, IntOp::Add)
            };
            Some(ReversibleFlagOp {
                dst_gpr: dst.index,
                reconstruct_op,
                rhs,
                kind,
                width: width_bytes(dst.width),
            })
        }
        _ => None,
    }
}

fn inst_write_gpr_mask(op: Amd64Op) -> u16 {
    match op {
        Amd64Op::MovRR { dst, .. }
        | Amd64Op::MovRImm { dst, .. }
        | Amd64Op::MovRM { dst, .. }
        | Amd64Op::Movzx { dst, .. }
        | Amd64Op::Movsx { dst, .. }
        | Amd64Op::Lea { dst, .. }
        | Amd64Op::CmovRR { dst, .. }
        | Amd64Op::CmovRM { dst, .. }
        | Amd64Op::SetccR { dst, .. }
        | Amd64Op::IncR(dst)
        | Amd64Op::DecR(dst)
        | Amd64Op::NegR(dst)
        | Amd64Op::NotR(dst)
        | Amd64Op::Imul2 { dst, .. }
        | Amd64Op::Imul2M { dst, .. }
        | Amd64Op::Imul3 { dst, .. }
        | Amd64Op::Imul3M { dst, .. }
        | Amd64Op::ShiftImm { dst, .. }
        | Amd64Op::ShiftCl { dst, .. }
        | Amd64Op::Bswap(dst)
        | Amd64Op::SseExtractWord { dst, .. }
        | Amd64Op::SseByteMask { dst, .. } => 1u16 << dst.index,
        Amd64Op::AluRR { op, dst, .. }
        | Amd64Op::AluRImm { op, dst, .. }
        | Amd64Op::AluRM { op, dst, .. } => {
            if op == Amd64Alu::Cmp {
                0
            } else {
                1u16 << dst.index
            }
        }
        Amd64Op::SseMovGpr {
            to_xmm: false, gpr, ..
        } => 1u16 << gpr.index,
        Amd64Op::XchgRR { dst, src } => (1u16 << dst.index) | (1u16 << src.index),
        Amd64Op::SignExtendAcc(kind) => match kind {
            Amd64SignExtend::Cbw | Amd64SignExtend::Cwde | Amd64SignExtend::Cdqe => 1u16 << 0,
            Amd64SignExtend::Cwd | Amd64SignExtend::Cdq | Amd64SignExtend::Cqo => 1u16 << 2,
        },
        _ => 0,
    }
}

fn detect_backedge_flag_fixup(
    block: &Amd64Block,
    _usage: &RegUsage,
) -> Option<(BackedgeFlagFixup, Option<u32>)> {
    use crate::translate::front::amd64::block::{FLAG_CF, FLAG_ZF};
    if !block.is_self_loop || block.insts.len() < 2 {
        return None;
    }
    let Amd64Terminator::Branch {
        cc: Amd64Cond::E | Amd64Cond::NE,
        ..
    } = block.terminator
    else {
        return None;
    };
    let last_idx = block.insts.len() - 1;
    if block.insts[..last_idx].iter().any(|i| i.reads_flags != 0) {
        return None;
    }
    let first_flag_write_idx = block.insts[..last_idx]
        .iter()
        .position(|i| i.writes_flags != 0)?;
    let last_fault_idx = block.insts[..last_idx].iter().rposition(inst_can_fault_t2);
    if let Some(lf) = last_fault_idx
        && lf >= first_flag_write_idx
    {
        return None;
    }
    let mut written_after = 0u16;
    let mut last_writer = None;
    let mut cf_writer = None;
    for inst in block.insts[..last_idx].iter().rev() {
        if last_writer.is_none() && inst.writes_flags != 0 {
            if inst.writes_flags & FLAG_ZF == 0 {
                return None;
            }
            let rev = reversible_flag_op(inst.op)?;
            if (written_after >> rev.dst_gpr) & 1 != 0 {
                return None;
            }
            last_writer = Some(rev);
            if inst.writes_flags & FLAG_CF != 0 {
                break;
            }
        } else if last_writer.is_some() && cf_writer.is_none() && inst.writes_flags & FLAG_CF != 0 {
            let rev = reversible_flag_op(inst.op)?;
            if (written_after >> rev.dst_gpr) & 1 != 0 {
                return None;
            }
            cf_writer = Some(rev);
            break;
        }
        written_after |= inst_write_gpr_mask(inst.op);
    }
    let last_writer = last_writer?;
    if let Some(lf) = last_fault_idx {
        let mut written_before_fault = 0u16;
        for inst in &block.insts[..=lf] {
            written_before_fault |= inst_write_gpr_mask(inst.op);
        }
        if (written_before_fault >> last_writer.dst_gpr) & 1 != 0 {
            return None;
        }
        if let Some(cfw) = cf_writer
            && (written_before_fault >> cfw.dst_gpr) & 1 != 0
        {
            return None;
        }
    }
    Some((
        BackedgeFlagFixup {
            cf_writer,
            last_writer,
        },
        last_fault_idx.map(|_| first_flag_write_idx as u32),
    ))
}

fn emit_reconstructed_flags(low: &mut Lowerer<'_>, op: ReversibleFlagOp, prior: Value) -> Value {
    let w = if op.width == 8 {
        OperandWidth::Bits64
    } else {
        OperandWidth::Bits32
    };
    let post = low.read_reg(Amd64Reg {
        index: op.dst_gpr,
        width: w,
        high_byte: false,
    });
    let rhs = low.const_int(w, op.rhs);
    let old = low.push(Op::Int(op.reconstruct_op, post, rhs));
    let b = if matches!(op.kind, FlagKind::Increment | FlagKind::Decrement) {
        old
    } else {
        rhs
    };
    low.push(Op::Flags {
        kind: op.kind,
        width: op.width,
        a: old,
        b,
        prior: Some(prior),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate::front::amd64::block::{Amd64BlockBuilder, Amd64BlockConfig};
    use adv_cpu_core::amd64::{GuestAddressSpace, Permissions};

    fn build_from_bytes(code: &[u8], base: u64) -> Amd64Block {
        const RW: Permissions = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        const RX: Permissions = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(base, 0x1000, RW).unwrap();
        mem.write(base, code).unwrap();
        mem.protect(base, 0x1000, RX).unwrap();
        let builder = Amd64BlockBuilder::new(Amd64BlockConfig::default());
        builder.build(&mem, base, |_| false).unwrap()
    }

    #[test]
    fn lowers_and_verifies_loop300k_self_loop() {
        // add eax, 1; dec ecx; jnz -6
        let code = [0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9];
        let block = build_from_bytes(&code, 0x1_4000_1000);
        assert!(block.is_self_loop);
        let unit = lower_amd64_block(&block).expect("loop300k admitted");
        assert_eq!(unit.func.guest_mode, GuestMode::Amd64);
        assert!(unit.is_self_loop);
        assert!(!unit.uses_mem);
        assert_eq!(unit.func.blocks.len(), 3);
        assert!(unit.backedge_record.is_some());
        assert_eq!(unit.loop_rflags_param, None);
        // Only RAX (0) and RCX (1) are written.
        assert_eq!(unit.func.kept_gpr, !0b11u16);
        assert_eq!(unit.func.kept_xmm, u16::MAX);
    }

    #[test]
    fn constant_folds_and_eliminates_dead_intermediate_flags() {
        // mov eax, 10; add eax, 1; add eax, 31; jmp $+0
        let code = [
            0xb8, 10, 0, 0, 0, // mov eax, 10
            0x83, 0xc0, 1, // add eax, 1 (flags overwritten by next add)
            0x83, 0xc0, 31, // add eax, 31
            0xeb, 0x00, // jmp next
        ];
        let block = build_from_bytes(&code, 0x1_4000_2000);
        let unit = lower_amd64_block(&block).expect("const fold admitted");
        let has_42 = unit.func.blocks[0]
            .insts
            .iter()
            .any(|(_, op)| matches!(*op, Op::Constant(Type::I64, 42)));
        assert!(has_42, "expected constant 42 after shared SSA folding");
        // Intermediate add's Op::Flags is dead and eliminated; only final add's
        // Op::Flags remains (preserving upper RFLAGS bits from entry_flags).
        let flags_ops = unit.func.blocks[0]
            .insts
            .iter()
            .filter(|(_, op)| matches!(op, Op::Flags { .. }))
            .count();
        assert_eq!(flags_ops, 1, "expected dead intermediate Flags eliminated");
    }

    #[test]
    fn hoists_loop_invariant_pure_ops_into_preheader() {
        // loop: lea r8, [rbx + 16]; add rax, r8; dec rcx; jnz loop
        let code = [
            0x4c, 0x8d, 0x43, 0x10, // lea r8, [rbx + 16]
            0x4c, 0x01, 0xc0, // add rax, r8
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf4, // jnz loop
        ];
        let block = build_from_bytes(&code, 0x1_4000_3000);
        let unit = lower_amd64_block(&block).expect("hoist loop admitted");
        let pre_has_add = unit.func.blocks[0]
            .insts
            .iter()
            .any(|(_, op)| matches!(op, Op::Int(IntOp::Add, ..)));
        assert!(pre_has_add, "expected invariant LEA add hoisted to Block 0");
    }

    #[test]
    fn cse_merges_duplicate_pure_ops() {
        // lea r8, [rbx + 8]; lea r9, [rbx + 8]; jmp $+0
        let code = [
            0x4c, 0x8d, 0x43, 0x08, // lea r8, [rbx+8]
            0x4c, 0x8d, 0x4b, 0x08, // lea r9, [rbx+8]
            0xeb, 0x00,
        ];
        let block = build_from_bytes(&code, 0x1_4000_4000);
        let unit = lower_amd64_block(&block).expect("CSE block admitted");
        let adds = unit.func.blocks[0]
            .insts
            .iter()
            .filter(|(_, op)| matches!(op, Op::Int(IntOp::Add, ..)))
            .count();
        assert_eq!(adds, 1, "expected duplicate LEA adds merged by CSE");
    }

    #[test]
    fn lowers_64bit_partial_regs_mem_gs_and_sse() {
        // mov al, 0x5a; mov r10d, 1; mov r11, [rip+0]; mov rax, gs:[0x30];
        // addsd xmm0, xmm1; ucomisd xmm0, xmm1; xorps xmm2, xmm2; paddd xmm3, xmm4; jmp $+0
        let code = [
            0xb0, 0x5a, // mov al, 0x5a
            0x41, 0xba, 0x01, 0x00, 0x00, 0x00, // mov r10d, 1
            0x4c, 0x8b, 0x1d, 0x00, 0x00, 0x00, 0x00, // mov r11, [rip+0]
            0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, // mov rax, gs:[0x30]
            0xf2, 0x0f, 0x58, 0xc1, // addsd xmm0, xmm1
            0x66, 0x0f, 0x2e, 0xc1, // ucomisd xmm0, xmm1
            0x0f, 0x57, 0xd2, // xorps xmm2, xmm2
            0x66, 0x0f, 0xfe, 0xdc, // paddd xmm3, xmm4
            0xeb, 0x00, // jmp $+0
        ];
        let block = build_from_bytes(&code, 0x1_4000_5000);
        let unit = lower_amd64_block(&block).expect("mixed block admitted");
        assert!(unit.uses_mem);
        assert!(unit.uses_gs);
        assert!(unit.uses_xmm);
        assert!(unit.needs_default_mxcsr);
        assert!(unit.func.entry.contains(&Source::GsBase));
    }

    #[test]
    fn memory_self_loop_carries_loop_rflags_param() {
        // Reversible memory loop: mov rax, [rsi]; add rsi, 8; dec rcx; jnz loop
        // Elides live loop_rflags_param via backedge_flag_fixup + fixup_fault_before_idx.
        let code = [
            0x48, 0x8b, 0x06, // mov rax, [rsi]
            0x48, 0x83, 0xc6, 0x08, // add rsi, 8
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf4, // jnz loop
        ];
        let block = build_from_bytes(&code, 0x1_4000_6000);
        let unit = lower_amd64_block(&block).expect("mem loop admitted");
        assert!(unit.uses_mem);
        assert!(unit.backedge_flag_fixup.is_some());
        assert_eq!(unit.fixup_fault_before_idx, Some(1));
        assert!(unit.loop_rflags_param.is_none());

        // Non-reversible memory loop: mov rax, [rsi]; add rsi, rdx; dec rcx; jnz loop
        // Falls back to carrying loop_rflags_param.
        let non_rev = [
            0x48, 0x8b, 0x06, // mov rax, [rsi]
            0x48, 0x01, 0xd6, // add rsi, rdx
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf5, // jnz loop
        ];
        let block2 = build_from_bytes(&non_rev, 0x1_4000_6000);
        let unit2 = lower_amd64_block(&block2).expect("non-rev mem loop admitted");
        assert!(unit2.uses_mem);
        assert!(unit2.backedge_flag_fixup.is_none());
        assert!(unit2.fixup_fault_before_idx.is_none());
        assert!(unit2.loop_rflags_param.is_some());
    }

    #[test]
    fn admits_non_loop_push_ret_declines_stack_loop_and_div_and_carries_early_flag_inputs() {
        // Non-loop push rax; ret lowers with a stack-growth guard.
        let push_ret = build_from_bytes(&[0x50, 0xc3], 0x1_4000_7000);
        assert!(lower_amd64_block(&push_ret).is_some());

        // Self-loop push rax; dec ecx; jnz loop still declines stack mutation.
        let push_loop = build_from_bytes(&[0x50, 0xff, 0xc9, 0x75, 0xfb], 0x1_4000_c000);
        assert!(push_loop.is_self_loop);
        assert!(lower_amd64_block(&push_loop).is_none());

        // div ecx
        let div = build_from_bytes(&[0xf7, 0xf1], 0x1_4000_8000);
        assert!(lower_amd64_block(&div).is_none());

        // loop: adc eax, 1; dec ecx; jnz loop (reads CF before writing it)
        let adc_loop = build_from_bytes(&[0x83, 0xd0, 0x01, 0xff, 0xc9, 0x75, 0xf9], 0x1_4000_9000);
        assert!(adc_loop.is_self_loop);
        assert!(
            lower_amd64_block(&adc_loop)
                .unwrap()
                .loop_rflags_param
                .is_some()
        );

        // loop: xor eax, ebx; add eax, 1; dec ecx; jnz loop (xor preserves AF written by add)
        let xor_af_loop = build_from_bytes(
            &[0x31, 0xd8, 0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf7],
            0x1_4000_a000,
        );
        assert!(xor_af_loop.is_self_loop);
        assert!(
            lower_amd64_block(&xor_af_loop)
                .unwrap()
                .loop_rflags_param
                .is_some()
        );
    }

    #[test]
    fn records_exact_pre_fault_state_for_memory_op() {
        // add eax, 1; mov ebx, [rdi]; jmp $+0
        let code = [0x83, 0xc0, 0x01, 0x8b, 0x1f, 0xeb, 0x00];
        let base = 0x1_4000_b000;
        let block = build_from_bytes(&code, base);
        assert_eq!(block.insts.len(), 3);
        let unit = lower_amd64_block(&block).expect("fault record block admitted");
        let rec_id = *unit
            .func
            .amd64_fault_records
            .get(&1)
            .expect("fault record for inst 1");
        let rec = &unit.func.amd64_records[rec_id.0 as usize];
        assert_eq!(rec.rip, block.insts[1].rip);
        assert_eq!(rec.inst_idx, 1);
        assert_eq!(rec.refund, 2);
        assert!(rec.regs[0].is_some(), "RAX must hold post-add value");
        assert!(rec.rflags.is_some(), "RFLAGS must hold post-add flags");
        // Verify RAX in fault record differs from entry RAX parameter.
        let entry_rax = unit.func.blocks[0].params[unit
            .func
            .entry
            .iter()
            .position(|&s| s == Source::Reg64(0))
            .unwrap()];
        assert_ne!(rec.regs[0], Some(Location::At(entry_rax)));
    }
}
