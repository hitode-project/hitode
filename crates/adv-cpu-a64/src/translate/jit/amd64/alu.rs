//! Continuous native AArch64 block compiler for AMD64 basic blocks.
//!
//! Keeps all 16 GPRs (`x19..=x26`, `x6..=x13`), `RFLAGS` (`x14`) and all 16 XMMs
//! (`v0..=v15`) hardware-resident across instructions and linked blocks. Fuses
//! adjacent flag-producing ops with `Jcc`/`CMOVcc`/`SETcc` through live `NZCV`,
//! skips dead flag materialization using backward flag liveness, and maintains
//! exact `EXEC-AMD64-26` retirement accounting on every exit.

use super::abi::{
    ADDR_REG, Amd64Exit, COUNTDOWN_REG, INDIRECT_MASK, RFLAGS_REG, RT_OFF_BLOCK_LINK_HITS,
    RT_OFF_CHECKED_READS, RT_OFF_CHECKED_WRITES, RT_OFF_CPUID_HELPER, RT_OFF_DIV_HELPER,
    RT_OFF_EXECUTED_BLOCKS, RT_OFF_INDIRECT_TABLE, RT_OFF_PREV_RSP, RT_OFF_PURE_NATIVE,
    RT_OFF_RDTSC_HELPER, RT_OFF_ROOT_RSP, RT_OFF_SELF_LOOP_ITERS, RT_OFF_STACK_COMMITTED_LOW,
    RT_OFF_STRING_HELPER, RT_REG, SCRATCH, SP, VAL_REG, emit_add_u32, emit_jump_exit,
    emit_jump_exit_dyn_rip, emit_ldr_x, emit_mov_imm64, emit_save_and_call_helper, emit_str_x,
    gpr_reg,
};
use super::mem::{emit_addr, emit_tlb_maskmovdqu, emit_tlb_read, emit_tlb_write_smc};
use super::mem::{emit_slow_read, emit_slow_write_smc, emit_tlb_probe};
use super::simd;
use super::{Amd64LinkKind, Amd64LinkSite, CompiledAmd64Block};
use crate::asm::{Asm, Label};
use crate::encode::{self, Cond, Reg, Shift, Size};
use crate::translate::front::amd64::block::{
    Amd64Alu, Amd64BitTest, Amd64Block, Amd64Cond, Amd64FlagOp, Amd64Op, Amd64Reg, Amd64Shift,
    Amd64SignExtend, Amd64Terminator, FLAG_AF, FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF,
    RFLAGS_CF, RFLAGS_DF, RFLAGS_OF, RFLAGS_SF, RFLAGS_ZF,
};
use adv_cpu_core::OperandWidth;

#[derive(Clone, Copy, PartialEq, Eq)]
enum NzcvMode {
    None,
    /// `ADD`/`ADC`: AArch64 `C == x86_CF`.
    Add,
    /// `SUB`/`SBB`/`CMP`/`NEG`: AArch64 `C == !x86_CF`.
    Sub,
    /// `AND`/`OR`/`XOR`/`TEST`: `x86_CF == 0`, `x86_OF == 0`.
    Logic,
    /// `INC`/`DEC`: `N, Z, V` are valid; `x86_CF` stays in `RFLAGS_REG`.
    IncDec,
}

/// Compile one validated `Amd64Block` into continuous AArch64 machine code.
#[cfg(test)]
pub fn compile_block(block: &Amd64Block, block_id: u32) -> CompiledAmd64Block {
    compile_block_with_options(block, block_id, true)
}

/// Compile one validated `Amd64Block`, optionally omitting per-block telemetry
/// counters (`EXEC-AMD64-26` console execution keeps them enabled).
#[cfg(test)]
pub fn compile_block_with_options(
    block: &Amd64Block,
    block_id: u32,
    detailed_counters: bool,
) -> CompiledAmd64Block {
    compile_block_with_options_profile(block, block_id, detailed_counters, false)
}

pub(crate) fn compile_block_with_options_profile(
    block: &Amd64Block,
    block_id: u32,
    detailed_counters: bool,
    profile: bool,
) -> CompiledAmd64Block {
    let mut c = BlockCompiler {
        a: Asm::new(),
        block,
        block_id,
        nzcv: NzcvMode::None,
        pending_flags_mask: 0,
        links: Vec::new(),
        cold: Vec::new(),
        profile,
        body_bytes: 0,
        detailed_counters,
        use_loop_counter: detailed_counters && block.is_self_loop && can_use_loop_counter(block),
        loop_counter_active: false,
        loop_head: None,
        inst_count: block.insts.len() as u32,
    };
    c.emit_all();
    let id_sites = c.a.id_sites().to_vec();
    let words = c.a.finish();
    CompiledAmd64Block {
        words,
        links: c.links,
        inst_count: block.insts.len() as u32,
        is_self_loop: block.is_self_loop,
        optimized: false,
        body_bytes: c.body_bytes,
        spill_cells: 0,
        memory_ops: (block.total_counts().checked_read + block.total_counts().checked_write)
            as usize,
        block_id,
        id_sites,
    }
}

fn can_use_loop_counter(block: &Amd64Block) -> bool {
    !block.uses_mem
        && !block.uses_xmm
        && block.insts.iter().all(|i| {
            !i.modifies_rsp
                && !i.can_fault
                && !matches!(
                    i.op,
                    Amd64Op::Div1 { .. }
                        | Amd64Op::Idiv1 { .. }
                        | Amd64Op::Rdtsc
                        | Amd64Op::Cpuid
                        | Amd64Op::SseCvt { .. }
                )
        })
}

enum ColdKind {
    Budget {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    Fault {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    ZeroGs {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    Misaligned {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    DivideError {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    MxcsrFallback {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    RootReturn {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    StackGrowth {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    Fallback {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
    SelfModifyingCode {
        inst_idx: u32,
        rip: u64,
        refund: u32,
    },
}

struct BlockCompiler<'a> {
    a: Asm,
    block: &'a Amd64Block,
    block_id: u32,
    nzcv: NzcvMode,
    pending_flags_mask: u8,
    links: Vec<Amd64LinkSite>,
    cold: Vec<(Label, ColdKind)>,
    profile: bool,
    body_bytes: usize,
    detailed_counters: bool,
    use_loop_counter: bool,
    loop_counter_active: bool,
    loop_head: Option<Label>,
    inst_count: u32,
}

impl BlockCompiler<'_> {
    fn new_cold(&mut self, kind: ColdKind) -> Label {
        let lbl = self.a.label();
        self.cold.push((lbl, kind));
        lbl
    }

    fn emit_all(&mut self) {
        let n = self.inst_count;
        if n == 0 {
            if let Amd64Terminator::Fallback { rip, .. } = self.block.terminator {
                emit_jump_exit(&mut self.a, Amd64Exit::Fallback, rip, 0, self.block_id);
            } else {
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fallthrough,
                    self.block.entry_rip,
                    0,
                    self.block_id,
                );
            }
            return;
        }

        if self.use_loop_counter {
            // x5 accumulates completed iterations so pure-native self-loops
            // do zero counter memory traffic inside the loop body.
            self.a.emit(encode::movz(Size::X, Reg::new(5), 0, 0));
            self.loop_counter_active = true;
        }

        let head = self.a.label();
        self.a.bind(head);
        if self.block.is_self_loop {
            self.loop_head = Some(head);
        }

        // Charge entire block budget once at entry/loop-head (never touches NZCV!).
        let budget_exit = self.new_cold(ColdKind::Budget {
            inst_idx: 0,
            rip: self.block.entry_rip,
            refund: n,
        });
        emit_sub_countdown(&mut self.a, n);
        self.a.tbz(true, COUNTDOWN_REG, 63, budget_exit);

        if self.profile {
            super::abi::emit_profile_visit(&mut self.a, self.block_id);
        }
        let last_idx = self.block.insts.len() - 1;
        let mut cursor = 0;
        while cursor <= last_idx {
            let idx = cursor;
            if idx < last_idx && self.emit_move_pair(idx) {
                cursor += 2;
                continue;
            }
            cursor += 1;
            let inst = self.block.insts[idx].clone();
            let is_term = idx == last_idx && self.is_control_terminator(&inst.op);
            if inst.modifies_rsp {
                emit_str_x(&mut self.a, gpr_reg(4), RT_REG, RT_OFF_PREV_RSP);
            }
            if !is_term {
                self.emit_inst(
                    idx as u32,
                    &inst.op,
                    inst.rip,
                    inst.next_rip,
                    inst.live_flags_after,
                );
                if inst.modifies_rsp {
                    self.emit_stack_growth_guard(idx as u32, inst.next_rip);
                }
            } else {
                self.emit_terminator_inst(idx as u32, &inst.op, inst.rip, inst.next_rip);
            }
        }

        // Handle non-branch-instruction terminators (Fallthrough / Fallback).
        match self.block.terminator {
            Amd64Terminator::Fallthrough { next_rip } => {
                self.flush_pending_flags();
                self.emit_flush_counts();
                self.emit_direct_link(next_rip, Amd64LinkKind::Fallthrough);
            }
            Amd64Terminator::Fallback { rip, .. } => {
                self.flush_pending_flags();
                self.emit_flush_counts();
                emit_jump_exit(&mut self.a, Amd64Exit::Fallback, rip, n, self.block_id);
            }
            Amd64Terminator::Branch { .. }
            | Amd64Terminator::Jump { .. }
            | Amd64Terminator::CallDirect { .. }
            | Amd64Terminator::IndirectJump
            | Amd64Terminator::IndirectCall { .. }
            | Amd64Terminator::Return { .. } => {}
        }

        self.body_bytes = self.a.offset();
        self.emit_cold_stubs();
    }

    // Both moves must be independently valid on a single ordinary page.
    // On a miss, execute them in order with separate fault and SMC exits.
    fn emit_move_pair(&mut self, idx: usize) -> bool {
        let decode = |i: usize| {
            let inst = &self.block.insts[i];
            let (addr, reg, write) = match inst.op {
                Amd64Op::MovRM { dst, addr } => (addr, dst, false),
                Amd64Op::MovMR { src, addr } => (addr, src, true),
                _ => return None,
            };
            if inst.modifies_rsp
                || addr.gs_relative
                || addr.rip_relative
                || addr.addr32
                || addr.index.is_some()
                || addr.base.is_none()
                || !matches!(reg.width, OperandWidth::Bits32 | OperandWidth::Bits64)
            {
                return None;
            }
            Some((addr, reg, write))
        };
        let (Some((a, r, write)), Some((b, t, other_write))) = (decode(idx), decode(idx + 1))
        else {
            return false;
        };
        let width = r.width.bytes() as usize;
        if write != other_write
            || a.base != b.base
            || r.width != t.width
            || a.disp.checked_add(width as i64) != Some(b.disp)
            || (!write && (r.index == t.index || a.base == Some(r.index)))
        {
            return false;
        }
        self.flush_pending_flags();
        let slow = self.a.label();
        let done = self.a.label();
        emit_addr(&mut self.a, a, false, None);
        emit_tlb_probe(&mut self.a, width * 2, write, slow);
        let pair = if write { encode::stp } else { encode::ldp };
        self.a.emit(pair(
            if width == 8 { Size::X } else { Size::W },
            encode::Index::Offset,
            gpr_reg(r.index),
            gpr_reg(t.index),
            Reg::new(0),
            0,
        ));
        self.a.b(done);
        self.a.bind(slow);
        for (i, reg) in [(idx, r), (idx + 1, t)] {
            if i != idx {
                emit_addr(&mut self.a, b, false, None);
            }
            let inst = &self.block.insts[i];
            let inst_idx = i as u32;
            let fault = self.new_cold(ColdKind::Fault {
                inst_idx,
                rip: inst.rip,
                refund: self.inst_count - inst_idx,
            });
            let host = Some(gpr_reg(reg.index));
            if write {
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: inst_idx + 1,
                    rip: inst.next_rip,
                    refund: self.inst_count - inst_idx - 1,
                });
                emit_slow_write_smc(&mut self.a, width, host, None, true, fault, Some(smc));
            } else {
                emit_slow_read(&mut self.a, width, host, None, true, fault);
            }
        }
        self.a.bind(done);
        true
    }

    fn is_control_terminator(&self, op: &Amd64Op) -> bool {
        matches!(
            op,
            Amd64Op::Jcc { .. }
                | Amd64Op::JmpRel { .. }
                | Amd64Op::JmpIndR(_)
                | Amd64Op::JmpIndM(_)
                | Amd64Op::CallRel { .. }
                | Amd64Op::CallIndR(_)
                | Amd64Op::CallIndM(_)
                | Amd64Op::Ret { .. }
        )
    }

    fn emit_stack_growth_guard(&mut self, inst_idx: u32, next_rip: u64) {
        let grow = self.new_cold(ColdKind::StackGrowth {
            inst_idx: inst_idx + 1,
            rip: next_rip,
            refund: self.inst_count - (inst_idx + 1),
        });
        if self.nzcv != NzcvMode::None {
            self.flush_pending_flags();
        }
        emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
        self.a
            .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
        self.a.b_cond(Cond::Lo, grow);
    }

    fn emit_direct_link(&mut self, target_rip: u64, kind: Amd64LinkKind) {
        let miss = self.a.label();
        let offset = self.a.offset();
        self.links.push(Amd64LinkSite {
            offset,
            target_rip,
            kind,
        });
        self.a.b(miss);
        self.a.bind(miss);
        emit_jump_exit(
            &mut self.a,
            Amd64Exit::LinkMiss,
            target_rip,
            self.inst_count,
            self.block_id,
        );
    }

    fn emit_indirect_branch(&mut self, rip_reg: Reg) {
        // Probe indirect_table[(rip ^ (rip >> 16)) & INDIRECT_MASK].
        let miss = self.a.label();
        self.a.emit(encode::eor(
            Size::X,
            Reg::new(0),
            rip_reg,
            rip_reg,
            Shift::Lsr,
            16,
        ));
        self.a.emit(encode::and_imm(
            Size::X,
            Reg::new(0),
            Reg::new(0),
            u64::from(INDIRECT_MASK),
        ));
        emit_ldr_x(&mut self.a, Reg::new(1), RT_REG, RT_OFF_INDIRECT_TABLE);
        self.a.cbz(Size::X, false, Reg::new(1), miss);
        self.a.emit(encode::add(
            Size::X,
            Reg::new(1),
            Reg::new(1),
            Reg::new(0),
            Shift::Lsl,
            4,
        ));
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(2),
            Reg::new(3),
            Reg::new(1),
            0,
        ));
        self.a
            .emit(encode::cmp(Size::X, Reg::new(2), rip_reg, Shift::Lsl, 0));
        self.a.b_cond(Cond::Ne, miss);
        self.a.cbz(Size::X, false, Reg::new(3), miss);
        if self.detailed_counters {
            emit_inc_counter(&mut self.a, RT_OFF_BLOCK_LINK_HITS, 1);
        }
        self.a.emit(encode::br(Reg::new(3)));

        self.a.bind(miss);
        emit_jump_exit_dyn_rip(
            &mut self.a,
            Amd64Exit::IndirectMiss,
            rip_reg,
            self.inst_count,
            self.block_id,
        );
    }

    fn emit_flush_counts(&mut self) {
        if !self.detailed_counters {
            return;
        }
        let total = self.block.total_counts();
        if self.loop_counter_active {
            let skip = self.a.label();
            self.a.cbz(Size::X, false, Reg::new(5), skip);
            emit_add_counter_scaled(&mut self.a, RT_OFF_EXECUTED_BLOCKS, Reg::new(5), 1);
            let no_back = self.a.label();
            self.a.emit(encode::subs_imm(
                Size::X,
                Reg::new(1),
                Reg::new(5),
                1,
                false,
            ));
            self.a.b_cond(Cond::Eq, no_back);
            emit_add_counter_scaled(&mut self.a, RT_OFF_SELF_LOOP_ITERS, Reg::new(1), 1);
            self.a.bind(no_back);
            if total.native > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_PURE_NATIVE,
                    Reg::new(5),
                    u64::from(total.native),
                );
            }
            if total.checked_read > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_CHECKED_READS,
                    Reg::new(5),
                    u64::from(total.checked_read),
                );
            }
            if total.checked_write > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_CHECKED_WRITES,
                    Reg::new(5),
                    u64::from(total.checked_write),
                );
            }
            self.a.emit(encode::movz(Size::X, Reg::new(5), 0, 0));
            self.a.bind(skip);
        } else {
            emit_inc_counter(&mut self.a, RT_OFF_EXECUTED_BLOCKS, 1);
            if total.native > 0 {
                emit_inc_counter(&mut self.a, RT_OFF_PURE_NATIVE, u64::from(total.native));
            }
            if total.checked_read > 0 {
                emit_inc_counter(
                    &mut self.a,
                    RT_OFF_CHECKED_READS,
                    u64::from(total.checked_read),
                );
            }
            if total.checked_write > 0 {
                emit_inc_counter(
                    &mut self.a,
                    RT_OFF_CHECKED_WRITES,
                    u64::from(total.checked_write),
                );
            }
        }
    }

    fn emit_terminator_inst(&mut self, idx: u32, op: &Amd64Op, rip: u64, next_rip: u64) {
        match *op {
            Amd64Op::Jcc { cc, target } => {
                if self.block.is_self_loop && target == self.block.entry_rip {
                    if self.loop_counter_active {
                        self.a
                            .emit(encode::add_imm(Size::X, Reg::new(5), Reg::new(5), 1, false));
                        let fall_lbl = self.a.label();
                        let head = self.loop_head.unwrap();
                        if self.can_branch_from_nzcv(cc) {
                            let cond = self.cond_from_nzcv(cc).invert();
                            self.a.b_cond(cond, fall_lbl);
                        } else {
                            self.flush_pending_flags();
                            self.emit_cond_bit(cc, Reg::new(0));
                            self.a.cbz(Size::W, false, Reg::new(0), fall_lbl);
                        }
                        let saved_nzcv = self.nzcv;
                        let saved_mask = self.pending_flags_mask;
                        self.flush_pending_flags();
                        self.a.b(head);

                        self.a.bind(fall_lbl);
                        self.nzcv = saved_nzcv;
                        self.pending_flags_mask = saved_mask;
                        self.flush_pending_flags();
                        self.emit_flush_counts();
                        self.emit_direct_link(next_rip, Amd64LinkKind::BranchFallthrough);
                        return;
                    }
                    let fall_lbl = self.a.label();
                    let head = self.loop_head.unwrap();
                    if self.can_branch_from_nzcv(cc) {
                        let cond = self.cond_from_nzcv(cc).invert();
                        self.a.b_cond(cond, fall_lbl);
                    } else {
                        self.flush_pending_flags();
                        self.emit_cond_bit(cc, Reg::new(0));
                        self.a.cbz(Size::W, false, Reg::new(0), fall_lbl);
                    }
                    let saved_nzcv = self.nzcv;
                    let saved_mask = self.pending_flags_mask;
                    self.flush_pending_flags();
                    self.emit_flush_counts();
                    if self.detailed_counters {
                        emit_inc_counter(&mut self.a, RT_OFF_SELF_LOOP_ITERS, 1);
                    }
                    self.a.b(head);

                    self.a.bind(fall_lbl);
                    self.nzcv = saved_nzcv;
                    self.pending_flags_mask = saved_mask;
                    self.flush_pending_flags();
                    self.emit_flush_counts();
                    self.emit_direct_link(next_rip, Amd64LinkKind::BranchFallthrough);
                    return;
                }
                let taken_lbl = self.a.label();
                if self.can_branch_from_nzcv(cc) {
                    let cond = self.cond_from_nzcv(cc);
                    self.a.b_cond(cond, taken_lbl);
                } else {
                    self.flush_pending_flags();
                    self.emit_branch_from_rflags(cc, taken_lbl);
                }
                let saved_nzcv = self.nzcv;
                let saved_mask = self.pending_flags_mask;
                self.flush_pending_flags();
                self.emit_flush_counts();
                self.emit_direct_link(next_rip, Amd64LinkKind::BranchFallthrough);

                self.a.bind(taken_lbl);
                self.nzcv = saved_nzcv;
                self.pending_flags_mask = saved_mask;
                self.flush_pending_flags();
                self.emit_flush_counts();
                self.emit_direct_link(target, Amd64LinkKind::BranchTaken);
            }
            Amd64Op::JmpRel { target } => {
                self.flush_pending_flags();
                self.emit_flush_counts();
                self.emit_direct_link(target, Amd64LinkKind::Jump);
            }
            Amd64Op::JmpIndR(reg) => {
                self.flush_pending_flags();
                self.emit_flush_counts();
                self.a.emit(encode::mov(Size::X, VAL_REG, gpr_reg(reg)));
                self.emit_indirect_branch(VAL_REG);
            }
            Amd64Op::JmpIndM(addr) => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(&mut self.a, 8, Some(VAL_REG), None, true, fault);
                self.emit_flush_counts();
                self.emit_indirect_branch(VAL_REG);
            }
            Amd64Op::CallRel { target } => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.a.label();
                let ok = self.a.label();
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, next_rip);
                emit_tlb_write_smc(&mut self.a, 8, Some(SCRATCH), None, true, fault, Some(smc));
                self.a.b(ok);
                self.a.bind(smc);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_flush_counts();
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    target,
                    self.inst_count,
                    self.block_id,
                );
                self.a.bind(ok);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_stack_growth_guard(idx, target);
                self.emit_flush_counts();
                self.emit_direct_link(target, Amd64LinkKind::Call);
            }
            Amd64Op::CallIndR(reg) => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault_pop = self.a.label();
                let smc = self.a.label();
                let ok = self.a.label();
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, gpr_reg(reg), SP, 0));
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, next_rip);
                emit_tlb_write_smc(
                    &mut self.a,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                    fault_pop,
                    Some(smc),
                );
                self.a.b(ok);
                self.a.bind(fault_pop);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);
                self.a.bind(smc);
                self.a.emit(encode::ldr(Size::X, VAL_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_flush_counts();
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    VAL_REG,
                    self.inst_count,
                    self.block_id,
                );
                self.a.bind(ok);
                self.a.emit(encode::ldr(Size::X, VAL_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_stack_growth_guard_dyn(idx, VAL_REG);
                self.emit_flush_counts();
                self.emit_indirect_branch(VAL_REG);
            }
            Amd64Op::CallIndM(addr) => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault_pop = self.a.label();
                let smc = self.a.label();
                let ok = self.a.label();
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(&mut self.a, 8, Some(Reg::new(5)), None, true, fault);
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, Reg::new(5), SP, 0));
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, next_rip);
                emit_tlb_write_smc(
                    &mut self.a,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                    fault_pop,
                    Some(smc),
                );
                self.a.b(ok);
                self.a.bind(fault_pop);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);
                self.a.bind(smc);
                self.a.emit(encode::ldr(Size::X, VAL_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_flush_counts();
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    VAL_REG,
                    self.inst_count,
                    self.block_id,
                );
                self.a.bind(ok);
                self.a.emit(encode::ldr(Size::X, VAL_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_stack_growth_guard_dyn(idx, VAL_REG);
                self.emit_flush_counts();
                self.emit_indirect_branch(VAL_REG);
            }
            Amd64Op::Ret { pop_imm } => {
                self.flush_pending_flags();
                if pop_imm == 0 {
                    // EXEC-AMD64-26: plain RET at root_rsp falls back BEFORE popping.
                    let root_ret = self.new_cold(ColdKind::RootReturn {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_ROOT_RSP);
                    self.a
                        .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
                    self.a.b_cond(Cond::Eq, root_ret);
                }
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                self.a.emit(encode::mov(Size::X, ADDR_REG, gpr_reg(4)));
                emit_tlb_read(&mut self.a, 8, Some(VAL_REG), None, true, fault);
                let pop = 8u32 + u32::from(pop_imm);
                emit_add_u32(&mut self.a, gpr_reg(4), gpr_reg(4), pop);
                self.emit_flush_counts();
                self.emit_indirect_branch(VAL_REG);
            }
            _ => unreachable!(),
        }
    }

    fn emit_stack_growth_guard_dyn(&mut self, inst_idx: u32, rip_reg: Reg) {
        let ok = self.a.label();
        emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
        self.a
            .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
        self.a.b_cond(Cond::Hs, ok);
        self.emit_flush_counts_partial(inst_idx + 1);
        emit_add_countdown(&mut self.a, self.inst_count - (inst_idx + 1));
        emit_jump_exit_dyn_rip(
            &mut self.a,
            Amd64Exit::StackGrowth,
            rip_reg,
            inst_idx + 1,
            self.block_id,
        );
        self.a.bind(ok);
    }

    fn emit_flush_counts_partial(&mut self, retired: u32) {
        if !self.detailed_counters {
            return;
        }
        let counts = self.block.prefix_counts[retired as usize];
        if self.loop_counter_active {
            self.emit_flush_counts();
        } else {
            emit_inc_counter(&mut self.a, RT_OFF_EXECUTED_BLOCKS, 1);
            if counts.native > 0 {
                emit_inc_counter(&mut self.a, RT_OFF_PURE_NATIVE, u64::from(counts.native));
            }
            if counts.checked_read > 0 {
                emit_inc_counter(
                    &mut self.a,
                    RT_OFF_CHECKED_READS,
                    u64::from(counts.checked_read),
                );
            }
            if counts.checked_write > 0 {
                emit_inc_counter(
                    &mut self.a,
                    RT_OFF_CHECKED_WRITES,
                    u64::from(counts.checked_write),
                );
            }
        }
    }

    fn emit_cold_stubs(&mut self) {
        let stubs = std::mem::take(&mut self.cold);
        for (lbl, kind) in stubs {
            self.a.bind(lbl);
            match kind {
                ColdKind::Budget {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    if self.loop_counter_active {
                        self.emit_flush_counts();
                    }
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(&mut self.a, Amd64Exit::Budget, rip, inst_idx, self.block_id);
                }
                ColdKind::Fault {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(&mut self.a, Amd64Exit::Fault, rip, inst_idx, self.block_id);
                }
                ColdKind::ZeroGs {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_mov_imm64(
                        &mut self.a,
                        SCRATCH,
                        super::abi::Amd64FaultKind::ZeroGsBase as u64,
                    );
                    self.a.emit(encode::str(
                        Size::W,
                        SCRATCH,
                        RT_REG,
                        super::abi::RT_OFF_FAULT_KIND,
                    ));
                    self.a.emit(encode::str(
                        Size::X,
                        Reg::ZR,
                        RT_REG,
                        super::abi::RT_OFF_FAULT_ADDR,
                    ));
                    emit_jump_exit(&mut self.a, Amd64Exit::Fault, rip, inst_idx, self.block_id);
                }
                ColdKind::Misaligned {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_mov_imm64(
                        &mut self.a,
                        SCRATCH,
                        super::abi::Amd64FaultKind::MisalignedSimd as u64,
                    );
                    self.a.emit(encode::str(
                        Size::W,
                        SCRATCH,
                        RT_REG,
                        super::abi::RT_OFF_FAULT_KIND,
                    ));
                    self.a.emit(encode::str(
                        Size::X,
                        ADDR_REG,
                        RT_REG,
                        super::abi::RT_OFF_FAULT_ADDR,
                    ));
                    emit_jump_exit(&mut self.a, Amd64Exit::Fault, rip, inst_idx, self.block_id);
                }
                ColdKind::DivideError {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::DivideError,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
                ColdKind::MxcsrFallback {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::MxcsrFallback,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
                ColdKind::RootReturn {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::RootReturn,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
                ColdKind::StackGrowth {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::StackGrowth,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
                ColdKind::Fallback {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::Fallback,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
                ColdKind::SelfModifyingCode {
                    inst_idx,
                    rip,
                    refund,
                } => {
                    self.emit_flush_counts_partial(inst_idx);
                    emit_add_countdown(&mut self.a, refund);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::SelfModifyingCode,
                        rip,
                        inst_idx,
                        self.block_id,
                    );
                }
            }
        }
    }

    fn can_branch_from_nzcv(&self, cc: Amd64Cond) -> bool {
        if matches!(cc, Amd64Cond::P | Amd64Cond::NP) {
            return false;
        }
        match self.nzcv {
            NzcvMode::None => false,
            NzcvMode::Sub => true,
            NzcvMode::Add | NzcvMode::Logic => !matches!(
                cc,
                Amd64Cond::B | Amd64Cond::AE | Amd64Cond::BE | Amd64Cond::A
            ),
            NzcvMode::IncDec => !matches!(
                cc,
                Amd64Cond::B | Amd64Cond::AE | Amd64Cond::BE | Amd64Cond::A
            ),
        }
    }

    fn cond_from_nzcv(&self, cc: Amd64Cond) -> Cond {
        match cc {
            Amd64Cond::O => Cond::Vs,
            Amd64Cond::NO => Cond::Vc,
            Amd64Cond::B => Cond::Lo, // Sub sense: C==0 means CF==1
            Amd64Cond::AE => Cond::Hs,
            Amd64Cond::E => Cond::Eq,
            Amd64Cond::NE => Cond::Ne,
            Amd64Cond::BE => Cond::Ls,
            Amd64Cond::A => Cond::Hi,
            Amd64Cond::S => Cond::Mi,
            Amd64Cond::NS => Cond::Pl,
            Amd64Cond::L => Cond::Lt,
            Amd64Cond::GE => Cond::Ge,
            Amd64Cond::LE => Cond::Le,
            Amd64Cond::G => Cond::Gt,
            Amd64Cond::P | Amd64Cond::NP => unreachable!(),
        }
    }

    /// Ensure any deferred `NZCV` flags are materialized into `RFLAGS_REG` (`x14`).
    fn flush_pending_flags(&mut self) {
        let mask = self.pending_flags_mask;
        let mode = self.nzcv;
        self.pending_flags_mask = 0;
        self.nzcv = NzcvMode::None;
        if mask == 0 || mode == NzcvMode::None {
            return;
        }
        // Preserve unmasked bits of RFLAGS_REG.
        let mut clear = 0u64;
        if mask & FLAG_CF != 0 && mode != NzcvMode::IncDec {
            clear |= RFLAGS_CF;
        }
        if mask & FLAG_ZF != 0 {
            clear |= RFLAGS_ZF;
        }
        if mask & FLAG_SF != 0 {
            clear |= RFLAGS_SF;
        }
        if mask & FLAG_OF != 0 {
            clear |= RFLAGS_OF;
        }
        if clear != 0 {
            emit_mov_imm64(&mut self.a, SCRATCH, !clear);
            self.a.emit(encode::and(
                Size::X,
                RFLAGS_REG,
                RFLAGS_REG,
                SCRATCH,
                Shift::Lsl,
                0,
            ));
        }
        if mask & FLAG_CF != 0 {
            match mode {
                NzcvMode::Add => {
                    self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Hs));
                    self.a.emit(encode::orr(
                        Size::X,
                        RFLAGS_REG,
                        RFLAGS_REG,
                        SCRATCH,
                        Shift::Lsl,
                        0,
                    ));
                }
                NzcvMode::Sub => {
                    self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Lo));
                    self.a.emit(encode::orr(
                        Size::X,
                        RFLAGS_REG,
                        RFLAGS_REG,
                        SCRATCH,
                        Shift::Lsl,
                        0,
                    ));
                }
                NzcvMode::Logic | NzcvMode::IncDec | NzcvMode::None => {}
            }
        }
        if mask & FLAG_ZF != 0 {
            self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Eq));
            self.a.emit(encode::orr(
                Size::X,
                RFLAGS_REG,
                RFLAGS_REG,
                SCRATCH,
                Shift::Lsl,
                6,
            ));
        }
        if mask & FLAG_SF != 0 {
            self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Mi));
            self.a.emit(encode::orr(
                Size::X,
                RFLAGS_REG,
                RFLAGS_REG,
                SCRATCH,
                Shift::Lsl,
                7,
            ));
        }
        if mask & FLAG_OF != 0 && mode != NzcvMode::Logic {
            self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Vs));
            self.a.emit(encode::orr(
                Size::X,
                RFLAGS_REG,
                RFLAGS_REG,
                SCRATCH,
                Shift::Lsl,
                11,
            ));
        }
    }

    fn emit_pf_af(&mut self, live: u8, res_reg: Reg, lhs_reg: Option<Reg>, rhs_reg: Option<Reg>) {
        if live & FLAG_PF != 0 {
            // Even parity of low byte of res_reg -> bit 2 of RFLAGS_REG.
            self.a
                .emit(encode::and_imm(Size::W, SCRATCH, res_reg, 0xff));
            self.a.emit(encode::eor(
                Size::W,
                SCRATCH,
                SCRATCH,
                SCRATCH,
                Shift::Lsr,
                4,
            ));
            self.a.emit(encode::eor(
                Size::W,
                SCRATCH,
                SCRATCH,
                SCRATCH,
                Shift::Lsr,
                2,
            ));
            self.a.emit(encode::eor(
                Size::W,
                SCRATCH,
                SCRATCH,
                SCRATCH,
                Shift::Lsr,
                1,
            ));
            self.a.emit(encode::mvn(Size::W, SCRATCH, SCRATCH));
            self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 2, 1));
        }
        if live & FLAG_AF != 0
            && let (Some(lhs), Some(rhs)) = (lhs_reg, rhs_reg)
        {
            self.a
                .emit(encode::eor(Size::W, SCRATCH, lhs, rhs, Shift::Lsl, 0));
            self.a.emit(encode::eor(
                Size::W,
                SCRATCH,
                SCRATCH,
                res_reg,
                Shift::Lsl,
                0,
            ));
            self.a.emit(encode::ubfx(Size::W, SCRATCH, SCRATCH, 4, 1));
            self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 4, 1));
        }
    }

    fn emit_cond_bit(&mut self, cc: Amd64Cond, dst: Reg) {
        if self.can_branch_from_nzcv(cc) {
            let cond = self.cond_from_nzcv(cc);
            self.a.emit(encode::cset(Size::W, dst, cond));
            return;
        }
        self.flush_pending_flags();
        match cc {
            Amd64Cond::O => self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 11, 1)),
            Amd64Cond::NO => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 11, 1));
                self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
            }
            Amd64Cond::B => self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 0, 1)),
            Amd64Cond::AE => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 0, 1));
                self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
            }
            Amd64Cond::E => self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 6, 1)),
            Amd64Cond::NE => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 6, 1));
                self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
            }
            Amd64Cond::S => self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 7, 1)),
            Amd64Cond::NS => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 7, 1));
                self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
            }
            Amd64Cond::P => self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 2, 1)),
            Amd64Cond::NP => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 2, 1));
                self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
            }
            Amd64Cond::BE | Amd64Cond::A => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 0, 1));
                self.a
                    .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 6, 1));
                self.a
                    .emit(encode::orr(Size::W, dst, dst, SCRATCH, Shift::Lsl, 0));
                if cc == Amd64Cond::A {
                    self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
                }
            }
            Amd64Cond::L | Amd64Cond::GE => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 7, 1));
                self.a
                    .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 11, 1));
                self.a
                    .emit(encode::eor(Size::W, dst, dst, SCRATCH, Shift::Lsl, 0));
                if cc == Amd64Cond::GE {
                    self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
                }
            }
            Amd64Cond::LE | Amd64Cond::G => {
                self.a.emit(encode::ubfx(Size::X, dst, RFLAGS_REG, 7, 1));
                self.a
                    .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 11, 1));
                self.a
                    .emit(encode::eor(Size::W, dst, dst, SCRATCH, Shift::Lsl, 0));
                self.a
                    .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 6, 1));
                self.a
                    .emit(encode::orr(Size::W, dst, dst, SCRATCH, Shift::Lsl, 0));
                if cc == Amd64Cond::G {
                    self.a.emit(encode::eor_imm(Size::W, dst, dst, 1));
                }
            }
        }
    }

    fn emit_branch_from_rflags(&mut self, cc: Amd64Cond, target: Label) {
        self.emit_cond_bit(cc, Reg::new(0));
        self.a.cbz(Size::W, true, Reg::new(0), target);
    }

    fn read_reg(&mut self, reg: Amd64Reg, dst: Reg) {
        let src = gpr_reg(reg.index);
        match (reg.width, reg.high_byte) {
            (OperandWidth::Bits8, false) => self.a.emit(encode::ubfx(Size::X, dst, src, 0, 8)),
            (OperandWidth::Bits8, true) => self.a.emit(encode::ubfx(Size::X, dst, src, 8, 8)),
            (OperandWidth::Bits16, _) => self.a.emit(encode::ubfx(Size::X, dst, src, 0, 16)),
            (OperandWidth::Bits32, _) => self.a.emit(encode::mov(Size::W, dst, src)),
            (OperandWidth::Bits64, _) => {
                if dst != src {
                    self.a.emit(encode::mov(Size::X, dst, src));
                }
            }
        }
    }

    fn write_reg(&mut self, reg: Amd64Reg, val: Reg) {
        let dst = gpr_reg(reg.index);
        match (reg.width, reg.high_byte) {
            (OperandWidth::Bits8, false) => self.a.emit(encode::bfi(Size::X, dst, val, 0, 8)),
            (OperandWidth::Bits8, true) => self.a.emit(encode::bfi(Size::X, dst, val, 8, 8)),
            (OperandWidth::Bits16, _) => self.a.emit(encode::bfi(Size::X, dst, val, 0, 16)),
            (OperandWidth::Bits32, _) => self.a.emit(encode::mov(Size::W, dst, val)),
            (OperandWidth::Bits64, _) => {
                if dst != val {
                    self.a.emit(encode::mov(Size::X, dst, val));
                }
            }
        }
    }

    fn emit_inst(&mut self, idx: u32, op: &Amd64Op, rip: u64, next_rip: u64, live_after: u8) {
        match *op {
            Amd64Op::Nop | Amd64Op::Fence => {}
            Amd64Op::FlagOp(flag) => {
                self.flush_pending_flags();
                match flag {
                    Amd64FlagOp::Clc => {
                        self.a.emit(encode::bfi(Size::X, RFLAGS_REG, Reg::ZR, 0, 1));
                    }
                    Amd64FlagOp::Stc => {
                        self.a
                            .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_CF));
                    }
                    Amd64FlagOp::Cmc => {
                        self.a
                            .emit(encode::eor_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_CF));
                    }
                    Amd64FlagOp::Cld => {
                        self.a
                            .emit(encode::bfi(Size::X, RFLAGS_REG, Reg::ZR, 10, 1));
                    }
                    Amd64FlagOp::Std => {
                        self.a
                            .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_DF));
                    }
                }
            }
            Amd64Op::MovRR { dst, src } => {
                if dst.width == OperandWidth::Bits64 && src.width == OperandWidth::Bits64 {
                    self.write_reg(dst, gpr_reg(src.index));
                } else {
                    self.read_reg(src, Reg::new(0));
                    self.write_reg(dst, Reg::new(0));
                }
            }
            Amd64Op::MovRImm { dst, imm } => {
                emit_mov_imm64(&mut self.a, Reg::new(0), imm);
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::MovRM { dst, addr } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                let target = if matches!(dst.width, OperandWidth::Bits32 | OperandWidth::Bits64) {
                    gpr_reg(dst.index)
                } else {
                    Reg::new(0)
                };
                emit_tlb_read(
                    &mut self.a,
                    dst.width.bytes() as usize,
                    Some(target),
                    None,
                    true,
                    fault,
                );
                if matches!(dst.width, OperandWidth::Bits8 | OperandWidth::Bits16) {
                    self.write_reg(dst, target);
                }
            }
            Amd64Op::MovMR { addr, src } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                self.read_reg(src, Reg::new(5));
                emit_tlb_write_smc(
                    &mut self.a,
                    src.width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::MovMImm { addr, width, imm } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_mov_imm64(&mut self.a, Reg::new(5), imm);
                emit_tlb_write_smc(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::Movzx {
                dst,
                src,
                addr,
                src_width,
            } => {
                if let Some(s) = src {
                    self.read_reg(s, Reg::new(0));
                } else if let Some(mem) = addr {
                    self.flush_pending_flags();
                    let gs = self.new_cold(ColdKind::ZeroGs {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    let fault = self.new_cold(ColdKind::Fault {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    emit_addr(&mut self.a, mem, false, Some(gs));
                    emit_tlb_read(
                        &mut self.a,
                        src_width.bytes() as usize,
                        Some(Reg::new(0)),
                        None,
                        true,
                        fault,
                    );
                }
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::Movsx {
                dst,
                src,
                addr,
                src_width,
            } => {
                if let Some(s) = src {
                    self.read_reg(s, Reg::new(0));
                } else if let Some(mem) = addr {
                    self.flush_pending_flags();
                    let gs = self.new_cold(ColdKind::ZeroGs {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    let fault = self.new_cold(ColdKind::Fault {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    emit_addr(&mut self.a, mem, false, Some(gs));
                    emit_tlb_read(
                        &mut self.a,
                        src_width.bytes() as usize,
                        Some(Reg::new(0)),
                        None,
                        true,
                        fault,
                    );
                }
                match src_width {
                    OperandWidth::Bits8 => {
                        self.a
                            .emit(encode::sbfx(Size::X, Reg::new(0), Reg::new(0), 0, 8));
                    }
                    OperandWidth::Bits16 => {
                        self.a
                            .emit(encode::sbfx(Size::X, Reg::new(0), Reg::new(0), 0, 16));
                    }
                    OperandWidth::Bits32 => {
                        self.a
                            .emit(encode::sbfx(Size::X, Reg::new(0), Reg::new(0), 0, 32));
                    }
                    OperandWidth::Bits64 => {}
                }
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::Lea { dst, addr } => {
                // LEA ignores segment bases per EXEC-AMD64-22 and does not touch flags.
                emit_addr(&mut self.a, addr, true, None);
                self.write_reg(dst, ADDR_REG);
            }
            Amd64Op::XchgRR { dst, src } => {
                if dst != src {
                    self.read_reg(dst, Reg::new(0));
                    self.read_reg(src, Reg::new(1));
                    self.write_reg(dst, Reg::new(1));
                    self.write_reg(src, Reg::new(0));
                }
            }
            Amd64Op::XchgMR { addr, reg } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let smc = self.a.label();
                let done = self.a.label();
                emit_addr(&mut self.a, addr, false, Some(gs));
                // Read old memory value into x5, write register value to memory first
                // so a write fault commits no register change.
                emit_tlb_read(
                    &mut self.a,
                    reg.width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                );
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, Reg::new(5), SP, 0));
                self.read_reg(reg, Reg::new(5));
                let wfault = self.a.label();
                emit_tlb_write_smc(
                    &mut self.a,
                    reg.width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    wfault,
                    Some(smc),
                );
                self.a.emit(encode::ldr(Size::X, Reg::new(0), SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.write_reg(reg, Reg::new(0));
                self.a.b(done);
                self.a.bind(wfault);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);
                self.a.bind(smc);
                self.a.emit(encode::ldr(Size::X, Reg::new(0), SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.write_reg(reg, Reg::new(0));
                self.a.b(smc_cold);
                self.a.bind(done);
            }
            Amd64Op::XaddRR { dst, src } => {
                self.read_reg(dst, Reg::new(0));
                self.read_reg(src, Reg::new(1));
                self.emit_alu(
                    Amd64Alu::Add,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                self.write_reg(src, Reg::new(0));
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::XaddMR { addr, reg } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    reg.width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                // Preserve old RFLAGS and old memory value on stack until the write succeeds.
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::stp(
                    Size::X,
                    encode::Index::Offset,
                    RFLAGS_REG,
                    Reg::new(0),
                    SP,
                    0,
                ));
                self.read_reg(reg, Reg::new(1));
                self.emit_alu(
                    Amd64Alu::Add,
                    reg.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(5),
                    live_after,
                );
                self.flush_pending_flags();
                let wfault = self.a.label();
                let wsmc = self.a.label();
                let wdone = self.a.label();
                emit_tlb_write_smc(
                    &mut self.a,
                    reg.width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    wfault,
                    Some(wsmc),
                );
                self.a.emit(encode::ldr(Size::X, Reg::new(0), SP, 8));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.write_reg(reg, Reg::new(0));
                self.a.b(wdone);

                self.a.bind(wfault);
                self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);

                self.a.bind(wsmc);
                self.a.emit(encode::ldr(Size::X, Reg::new(0), SP, 8));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.write_reg(reg, Reg::new(0));
                self.a.b(smc_cold);

                self.a.bind(wdone);
            }
            Amd64Op::CmpxchgRR { dst, src } => {
                let acc = Amd64Reg {
                    index: 0,
                    width: dst.width,
                    high_byte: false,
                };
                self.read_reg(acc, Reg::new(0));
                self.read_reg(dst, Reg::new(1));
                self.emit_alu(
                    Amd64Alu::Cmp,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after | FLAG_ZF,
                );
                self.flush_pending_flags();
                let ne = self.a.label();
                let done = self.a.label();
                self.a.tbz(false, RFLAGS_REG, 6, ne);
                self.read_reg(src, Reg::new(0));
                self.write_reg(dst, Reg::new(0));
                self.a.b(done);
                self.a.bind(ne);
                self.write_reg(acc, Reg::new(1));
                self.a.bind(done);
            }
            Amd64Op::CmpxchgMR { addr, src } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let acc = Amd64Reg {
                    index: 0,
                    width: src.width,
                    high_byte: false,
                };
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    src.width.bytes() as usize,
                    Some(Reg::new(1)),
                    None,
                    true,
                    fault,
                );
                // Preserve old RFLAGS and loaded memory value on the stack until the
                // architectural write cycle succeeds.
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::stp(
                    Size::X,
                    encode::Index::Offset,
                    RFLAGS_REG,
                    Reg::new(1),
                    SP,
                    0,
                ));
                self.read_reg(acc, Reg::new(0));
                self.emit_alu(
                    Amd64Alu::Cmp,
                    src.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after | FLAG_ZF,
                );
                self.flush_pending_flags();
                self.a.emit(encode::ldr(Size::X, Reg::new(1), SP, 8));
                self.read_reg(src, Reg::new(0));
                // Select src when ZF==1, else write back original dst_val (architectural write cycle).
                self.a.emit(encode::tst_imm(Size::X, RFLAGS_REG, RFLAGS_ZF));
                self.a.emit(encode::csel(
                    Size::X,
                    Reg::new(5),
                    Reg::new(0),
                    Reg::new(1),
                    Cond::Ne,
                ));
                let wfault = self.a.label();
                let wsmc = self.a.label();
                let wdone = self.a.label();
                emit_tlb_write_smc(
                    &mut self.a,
                    src.width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    wfault,
                    Some(wsmc),
                );
                let eq_ok = self.a.label();
                self.a.tbz(true, RFLAGS_REG, 6, eq_ok);
                self.a.emit(encode::ldr(Size::X, Reg::new(1), SP, 8));
                self.write_reg(acc, Reg::new(1));
                self.a.bind(eq_ok);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(wdone);

                self.a.bind(wfault);
                self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);

                self.a.bind(wsmc);
                let eq_smc = self.a.label();
                self.a.tbz(true, RFLAGS_REG, 6, eq_smc);
                self.a.emit(encode::ldr(Size::X, Reg::new(1), SP, 8));
                self.write_reg(acc, Reg::new(1));
                self.a.bind(eq_smc);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(smc_cold);

                self.a.bind(wdone);
            }
            Amd64Op::CmovRR { cc, dst, src } => {
                let d = gpr_reg(dst.index);
                if self.can_branch_from_nzcv(cc) {
                    let cond = self.cond_from_nzcv(cc);
                    let size = if dst.width == OperandWidth::Bits64 {
                        Size::X
                    } else {
                        Size::W
                    };
                    self.a
                        .emit(encode::csel(size, d, gpr_reg(src.index), d, cond));
                } else {
                    self.emit_cond_bit(cc, Reg::new(0));
                    let skip = self.a.label();
                    self.a.cbz(Size::W, false, Reg::new(0), skip);
                    self.read_reg(src, Reg::new(1));
                    self.write_reg(dst, Reg::new(1));
                    self.a.bind(skip);
                    // Wait: 32-bit CMOVcc clears upper 32 bits even when FALSE (EXEC-AMD64-16)!
                    if dst.width == OperandWidth::Bits32 {
                        self.a.emit(encode::mov(Size::W, d, d));
                    }
                }
            }
            Amd64Op::CmovRM { cc, dst, addr } => {
                self.emit_cond_bit(cc, Reg::new(5));
                // The address checks overwrite NZCV. CMOV preserves guest flags,
                // including on a fault or when another condition follows.
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                // Always read memory source even when false (x86 fault semantics).
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    dst.width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                let size = if dst.width == OperandWidth::Bits64 {
                    Size::X
                } else {
                    Size::W
                };
                self.a.emit(encode::cmp_imm(Size::W, Reg::new(5), 0, false));
                let d = gpr_reg(dst.index);
                self.a.emit(encode::csel(size, d, Reg::new(0), d, Cond::Ne));
            }
            Amd64Op::SetccR { cc, dst } => {
                self.emit_cond_bit(cc, Reg::new(0));
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::SetccM { cc, addr } => {
                self.emit_cond_bit(cc, Reg::new(5));
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_write_smc(
                    &mut self.a,
                    1,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::SignExtendAcc(kind) => {
                let rax = gpr_reg(0);
                let rdx = gpr_reg(2);
                match kind {
                    Amd64SignExtend::Cbw => {
                        self.a.emit(encode::sbfx(Size::W, Reg::new(0), rax, 0, 8));
                        self.a.emit(encode::bfi(Size::X, rax, Reg::new(0), 0, 16));
                    }
                    Amd64SignExtend::Cwde => {
                        self.a.emit(encode::sbfx(Size::W, rax, rax, 0, 16));
                    }
                    Amd64SignExtend::Cdqe => {
                        self.a.emit(encode::sbfx(Size::X, rax, rax, 0, 32));
                    }
                    Amd64SignExtend::Cwd => {
                        self.a.emit(encode::sbfx(Size::W, Reg::new(0), rax, 0, 16));
                        self.a
                            .emit(encode::asr_imm(Size::W, Reg::new(0), Reg::new(0), 16));
                        self.a.emit(encode::bfi(Size::X, rdx, Reg::new(0), 0, 16));
                    }
                    Amd64SignExtend::Cdq => {
                        self.a.emit(encode::asr_imm(Size::W, rdx, rax, 31));
                    }
                    Amd64SignExtend::Cqo => {
                        self.a.emit(encode::asr_imm(Size::X, rdx, rax, 63));
                    }
                }
            }
            Amd64Op::Bswap(dst) => {
                let r = gpr_reg(dst.index);
                let size = if dst.width == OperandWidth::Bits64 {
                    Size::X
                } else {
                    Size::W
                };
                self.a.emit(encode::rev(size, r, r));
            }
            Amd64Op::AluRR { op, dst, src } => {
                self.read_reg(dst, Reg::new(0));
                self.read_reg(src, Reg::new(1));
                let write_res = self.emit_alu(
                    op,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                if write_res {
                    self.write_reg(dst, Reg::new(2));
                }
            }
            Amd64Op::AluRImm { op, dst, imm } => {
                self.read_reg(dst, Reg::new(0));
                emit_mov_imm64(&mut self.a, Reg::new(1), imm);
                let write_res = self.emit_alu(
                    op,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                if write_res {
                    self.write_reg(dst, Reg::new(2));
                }
            }
            Amd64Op::AluRM { op, dst, addr } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    dst.width.bytes() as usize,
                    Some(Reg::new(1)),
                    None,
                    true,
                    fault,
                );
                self.read_reg(dst, Reg::new(0));
                let write_res = self.emit_alu(
                    op,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                if write_res {
                    self.write_reg(dst, Reg::new(2));
                }
            }
            Amd64Op::AluMR { op, addr, src } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    src.width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                self.read_reg(src, Reg::new(1));
                let write_res = op != Amd64Alu::Cmp;
                if write_res {
                    self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                    self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                }
                self.emit_alu(
                    op,
                    src.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(5),
                    live_after,
                );
                if write_res {
                    self.flush_pending_flags();
                    let wfault = self.a.label();
                    let wsmc = self.a.label();
                    let wdone = self.a.label();
                    emit_tlb_write_smc(
                        &mut self.a,
                        src.width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        wfault,
                        Some(wsmc),
                    );
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(wdone);
                    self.a.bind(wfault);
                    self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(fault);
                    self.a.bind(wsmc);
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(smc);
                    self.a.bind(wdone);
                }
            }
            Amd64Op::AluMImm {
                op,
                addr,
                width,
                imm,
            } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                emit_mov_imm64(&mut self.a, Reg::new(1), imm);
                let write_res = op != Amd64Alu::Cmp;
                if write_res {
                    self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                    self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                }
                self.emit_alu(op, width, Reg::new(0), Reg::new(1), Reg::new(5), live_after);
                if write_res {
                    self.flush_pending_flags();
                    let wfault = self.a.label();
                    let wsmc = self.a.label();
                    let wdone = self.a.label();
                    emit_tlb_write_smc(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        wfault,
                        Some(wsmc),
                    );
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(wdone);
                    self.a.bind(wfault);
                    self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(fault);
                    self.a.bind(wsmc);
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(smc);
                    self.a.bind(wdone);
                }
            }
            Amd64Op::TestRR { lhs, rhs } => {
                self.read_reg(lhs, Reg::new(0));
                self.read_reg(rhs, Reg::new(1));
                self.emit_alu(
                    Amd64Alu::And,
                    lhs.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
            }
            Amd64Op::TestRImm { lhs, imm } => {
                self.read_reg(lhs, Reg::new(0));
                emit_mov_imm64(&mut self.a, Reg::new(1), imm);
                self.emit_alu(
                    Amd64Alu::And,
                    lhs.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
            }
            Amd64Op::TestRM { lhs, addr } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    lhs.width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                self.read_reg(lhs, Reg::new(1));
                self.emit_alu(
                    Amd64Alu::And,
                    lhs.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
            }
            Amd64Op::TestMImm { addr, width, imm } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                emit_mov_imm64(&mut self.a, Reg::new(1), imm);
                self.emit_alu(
                    Amd64Alu::And,
                    width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
            }
            Amd64Op::IncR(dst) => self.emit_inc_dec_r(dst, true, live_after),
            Amd64Op::DecR(dst) => self.emit_inc_dec_r(dst, false, live_after),
            Amd64Op::IncM { addr, width } => {
                self.emit_inc_dec_m(idx, rip, next_rip, addr, width, true, live_after)
            }
            Amd64Op::DecM { addr, width } => {
                self.emit_inc_dec_m(idx, rip, next_rip, addr, width, false, live_after)
            }
            Amd64Op::NegR(dst) => {
                self.read_reg(dst, Reg::new(1));
                self.a.emit(encode::movz(Size::X, Reg::new(0), 0, 0));
                self.emit_alu(
                    Amd64Alu::Sub,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::NegM { addr, width } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(1)),
                    None,
                    true,
                    fault,
                );
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                self.a.emit(encode::movz(Size::X, Reg::new(0), 0, 0));
                self.emit_alu(
                    Amd64Alu::Sub,
                    width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(5),
                    live_after,
                );
                self.flush_pending_flags();
                let wfault = self.a.label();
                let wsmc = self.a.label();
                let wdone = self.a.label();
                emit_tlb_write_smc(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    wfault,
                    Some(wsmc),
                );
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(wdone);
                self.a.bind(wfault);
                self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);
                self.a.bind(wsmc);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(smc);
                self.a.bind(wdone);
            }
            Amd64Op::NotR(dst) => {
                self.read_reg(dst, Reg::new(0));
                self.a.emit(encode::mvn(Size::X, Reg::new(0), Reg::new(0)));
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::NotM { addr, width } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                );
                self.a.emit(encode::mvn(Size::X, Reg::new(5), Reg::new(5)));
                emit_tlb_write_smc(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::Imul2 { dst, src } => {
                self.read_reg(dst, Reg::new(0));
                self.read_reg(src, Reg::new(1));
                self.emit_imul_signed(dst.width, Reg::new(0), Reg::new(1), Reg::new(2), live_after);
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::Imul2M { dst, addr } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    dst.width.bytes() as usize,
                    Some(Reg::new(1)),
                    None,
                    true,
                    fault,
                );
                self.read_reg(dst, Reg::new(0));
                self.emit_imul_signed(dst.width, Reg::new(0), Reg::new(1), Reg::new(2), live_after);
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::Imul3 { dst, src, imm } => {
                self.read_reg(src, Reg::new(0));
                emit_mov_imm64(&mut self.a, Reg::new(1), imm as u64);
                self.emit_imul_signed(dst.width, Reg::new(0), Reg::new(1), Reg::new(2), live_after);
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::Imul3M { dst, addr, imm } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    dst.width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                emit_mov_imm64(&mut self.a, Reg::new(1), imm as u64);
                self.emit_imul_signed(dst.width, Reg::new(0), Reg::new(1), Reg::new(2), live_after);
                self.write_reg(dst, Reg::new(2));
            }
            Amd64Op::Mul1 { src, addr, width } => {
                self.emit_mul_div_src(idx, rip, src, addr, width, Reg::new(1));
                self.read_reg(
                    Amd64Reg {
                        index: 0,
                        width,
                        high_byte: false,
                    },
                    Reg::new(0),
                );
                self.emit_mul1(width, false, Reg::new(0), Reg::new(1), live_after);
            }
            Amd64Op::Imul1 { src, addr, width } => {
                self.emit_mul_div_src(idx, rip, src, addr, width, Reg::new(1));
                self.read_reg(
                    Amd64Reg {
                        index: 0,
                        width,
                        high_byte: false,
                    },
                    Reg::new(0),
                );
                self.emit_mul1(width, true, Reg::new(0), Reg::new(1), live_after);
            }
            Amd64Op::Div1 { src, addr, width } => {
                self.emit_div(idx, rip, src, addr, width, false);
            }
            Amd64Op::Idiv1 { src, addr, width } => {
                self.emit_div(idx, rip, src, addr, width, true);
            }
            Amd64Op::ShiftImm { op, dst, count } => {
                let mask = if dst.width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                let masked = count & mask;
                if masked != 0 {
                    self.read_reg(dst, Reg::new(0));
                    emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(masked));
                    self.emit_shift(
                        op,
                        dst.width,
                        Reg::new(0),
                        Reg::new(1),
                        Reg::new(2),
                        live_after,
                    );
                    self.write_reg(dst, Reg::new(2));
                }
            }
            Amd64Op::ShiftCl { op, dst } => {
                self.flush_pending_flags();
                let mask = if dst.width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                self.a
                    .emit(encode::and_imm(Size::W, Reg::new(1), gpr_reg(1), mask));
                let skip = self.a.label();
                self.a.cbz(Size::W, false, Reg::new(1), skip);
                self.read_reg(dst, Reg::new(0));
                self.emit_shift(
                    op,
                    dst.width,
                    Reg::new(0),
                    Reg::new(1),
                    Reg::new(2),
                    live_after,
                );
                self.write_reg(dst, Reg::new(2));
                self.a.bind(skip);
            }
            Amd64Op::ShiftMImm {
                op,
                addr,
                width,
                count,
            } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                let mask = if width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                let masked = count & mask;
                if masked == 0 {
                    emit_tlb_read(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        fault,
                    );
                    emit_tlb_write_smc(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        fault,
                        Some(smc),
                    );
                } else {
                    emit_tlb_read(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(0)),
                        None,
                        true,
                        fault,
                    );
                    self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                    self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                    emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(masked));
                    self.emit_shift(op, width, Reg::new(0), Reg::new(1), Reg::new(5), live_after);
                    self.flush_pending_flags();
                    let wfault = self.a.label();
                    let wsmc = self.a.label();
                    let wdone = self.a.label();
                    emit_tlb_write_smc(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        wfault,
                        Some(wsmc),
                    );
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(wdone);
                    self.a.bind(wfault);
                    self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(fault);
                    self.a.bind(wsmc);
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(smc);
                    self.a.bind(wdone);
                }
            }
            Amd64Op::ShiftMCl { op, addr, width } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                let mask = if width == OperandWidth::Bits64 {
                    63
                } else {
                    31
                };
                self.a
                    .emit(encode::and_imm(Size::W, Reg::new(1), gpr_reg(1), mask));
                self.a.emit(encode::mov(Size::X, Reg::new(5), Reg::new(0)));
                let skip = self.a.label();
                self.a.cbz(Size::W, false, Reg::new(1), skip);
                self.emit_shift(op, width, Reg::new(0), Reg::new(1), Reg::new(5), live_after);
                self.flush_pending_flags();
                self.a.bind(skip);
                let wfault = self.a.label();
                let wsmc = self.a.label();
                let wdone = self.a.label();
                emit_tlb_write_smc(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    wfault,
                    Some(wsmc),
                );
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(wdone);
                self.a.bind(wfault);
                self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(fault);
                self.a.bind(wsmc);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.b(smc);
                self.a.bind(wdone);
            }
            Amd64Op::BitTestR {
                op,
                dst,
                bit_reg,
                bit_imm,
            } => {
                self.flush_pending_flags();
                let bit_mask = if dst.width == OperandWidth::Bits64 {
                    63
                } else if dst.width == OperandWidth::Bits32 {
                    31
                } else {
                    15
                };
                if let Some(br) = bit_reg {
                    self.a.emit(encode::and_imm(
                        Size::X,
                        Reg::new(1),
                        gpr_reg(br.index),
                        bit_mask,
                    ));
                } else if let Some(bi) = bit_imm {
                    emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(bi) & bit_mask);
                }
                self.read_reg(dst, Reg::new(0));
                self.a.emit(encode::shiftv(
                    Size::X,
                    Shift::Lsr,
                    SCRATCH,
                    Reg::new(0),
                    Reg::new(1),
                ));
                self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                if !matches!(op, Amd64BitTest::Bt) {
                    self.a.emit(encode::movz(Size::X, SCRATCH, 1, 0));
                    self.a.emit(encode::shiftv(
                        Size::X,
                        Shift::Lsl,
                        SCRATCH,
                        SCRATCH,
                        Reg::new(1),
                    ));
                    match op {
                        Amd64BitTest::Bts => self.a.emit(encode::orr(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            SCRATCH,
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Btr => self.a.emit(encode::bic(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            SCRATCH,
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Btc => self.a.emit(encode::eor(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            SCRATCH,
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Bt => unreachable!(),
                    }
                    self.write_reg(dst, Reg::new(0));
                }
            }
            Amd64Op::BitTestMImm {
                op,
                addr,
                width,
                bit_imm,
            } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    width.bytes() as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                let bit = u32::from(bit_imm) & (u32::from(width.bytes()) * 8 - 1);
                if matches!(op, Amd64BitTest::Bt) {
                    self.a
                        .emit(encode::ubfx(Size::X, SCRATCH, Reg::new(0), bit, 1));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                } else {
                    let smc = self.new_cold(ColdKind::SelfModifyingCode {
                        inst_idx: idx + 1,
                        rip: next_rip,
                        refund: self.inst_count - (idx + 1),
                    });
                    self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                    self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
                    self.a
                        .emit(encode::ubfx(Size::X, SCRATCH, Reg::new(0), bit, 1));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                    emit_mov_imm64(&mut self.a, Reg::new(1), 1u64 << bit);
                    match op {
                        Amd64BitTest::Bts => self.a.emit(encode::orr(
                            Size::X,
                            Reg::new(5),
                            Reg::new(0),
                            Reg::new(1),
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Btr => self.a.emit(encode::bic(
                            Size::X,
                            Reg::new(5),
                            Reg::new(0),
                            Reg::new(1),
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Btc => self.a.emit(encode::eor(
                            Size::X,
                            Reg::new(5),
                            Reg::new(0),
                            Reg::new(1),
                            Shift::Lsl,
                            0,
                        )),
                        Amd64BitTest::Bt => unreachable!(),
                    }
                    let wfault = self.a.label();
                    let wsmc = self.a.label();
                    let wdone = self.a.label();
                    emit_tlb_write_smc(
                        &mut self.a,
                        width.bytes() as usize,
                        Some(Reg::new(5)),
                        None,
                        true,
                        wfault,
                        Some(wsmc),
                    );
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(wdone);
                    self.a.bind(wfault);
                    self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(fault);
                    self.a.bind(wsmc);
                    self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                    self.a.b(smc);
                    self.a.bind(wdone);
                }
            }
            Amd64Op::BitScan {
                dst,
                src,
                addr,
                reverse,
                tzcnt,
                lzcnt,
            } => {
                self.flush_pending_flags();
                if let Some(src_reg) = src {
                    self.read_reg(src_reg, Reg::new(0));
                } else if let Some(mem) = addr {
                    let gs = self.new_cold(ColdKind::ZeroGs {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    let fault = self.new_cold(ColdKind::Fault {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    emit_addr(&mut self.a, mem, false, Some(gs));
                    emit_tlb_read(
                        &mut self.a,
                        dst.width.bytes() as usize,
                        Some(Reg::new(0)),
                        None,
                        true,
                        fault,
                    );
                }
                let zero = self.a.label();
                let done = self.a.label();
                let size = if dst.width == OperandWidth::Bits64 {
                    Size::X
                } else {
                    Size::W
                };
                self.a.cbz(Size::X, false, Reg::new(0), zero);
                self.a.emit(encode::bfi(Size::X, RFLAGS_REG, Reg::ZR, 6, 1));
                if tzcnt || lzcnt {
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, Reg::ZR, 0, 1));
                }
                if reverse {
                    if lzcnt && dst.width == OperandWidth::Bits16 {
                        // Align the 16-bit value to the top of a 32-bit word for CLZ.
                        self.a
                            .emit(encode::lsl_imm(Size::W, Reg::new(0), Reg::new(0), 16));
                    }
                    self.a.emit(encode::clz(size, Reg::new(1), Reg::new(0)));
                    if !lzcnt {
                        let top = if dst.width == OperandWidth::Bits64 {
                            63
                        } else {
                            31
                        };
                        emit_mov_imm64(&mut self.a, Reg::new(2), top);
                        self.a.emit(encode::sub(
                            Size::W,
                            Reg::new(1),
                            Reg::new(2),
                            Reg::new(1),
                            Shift::Lsl,
                            0,
                        ));
                    }
                } else {
                    self.a.emit(encode::rbit(size, Reg::new(1), Reg::new(0)));
                    self.a.emit(encode::clz(size, Reg::new(1), Reg::new(1)));
                }
                self.write_reg(dst, Reg::new(1));
                if tzcnt || lzcnt {
                    let nz_idx = self.a.label();
                    self.a.cbz(Size::X, true, Reg::new(1), nz_idx);
                    self.a
                        .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_ZF));
                    self.a.bind(nz_idx);
                }
                self.a.b(done);
                self.a.bind(zero);
                if tzcnt || lzcnt {
                    emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(dst.width.bytes()) * 8);
                    self.write_reg(dst, Reg::new(1));
                    self.a
                        .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_CF));
                    if tzcnt {
                        self.a
                            .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_ZF));
                    }
                } else {
                    self.a
                        .emit(encode::orr_imm(Size::X, RFLAGS_REG, RFLAGS_REG, RFLAGS_ZF));
                }
                self.a.bind(done);
            }
            Amd64Op::StringOp {
                kind,
                width,
                repeated,
            } => {
                self.flush_pending_flags();
                // Stage StringRegs (56 bytes -> 64-byte aligned stack frame).
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 64, false));
                self.a.emit(encode::stp(
                    Size::X,
                    encode::Index::Offset,
                    gpr_reg(0), // rax
                    gpr_reg(1), // rcx
                    SP,
                    0,
                ));
                self.a.emit(encode::stp(
                    Size::X,
                    encode::Index::Offset,
                    gpr_reg(6), // rsi
                    gpr_reg(7), // rdi
                    SP,
                    16,
                ));
                if repeated {
                    // Block entry already deducted 1 for this REP instruction; total
                    // available iterations in this slice = COUNTDOWN_REG + 1.
                    self.a
                        .emit(encode::add_imm(Size::X, SCRATCH, COUNTDOWN_REG, 1, false));
                } else {
                    self.a.emit(encode::movz(Size::X, SCRATCH, 1, 0));
                }
                self.a.emit(encode::stp(
                    Size::X,
                    encode::Index::Offset,
                    RFLAGS_REG,
                    SCRATCH,
                    SP,
                    32,
                ));
                self.a.emit(encode::str(Size::X, Reg::ZR, SP, 48));

                let op_code = (kind as u64) | (u64::from(width) << 4) | (u64::from(repeated) << 8);
                self.a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
                emit_mov_imm64(&mut self.a, Reg::new(1), op_code);
                self.a.emit(encode::mov_sp(Reg::new(2), SP));
                emit_save_and_call_helper(&mut self.a, RT_OFF_STRING_HELPER, true);

                // Reload updated rcx, rsi, rdi and completed count from StringRegs.
                self.a.emit(encode::ldr(Size::X, gpr_reg(1), SP, 8));
                self.a.emit(encode::ldp(
                    Size::X,
                    encode::Index::Offset,
                    gpr_reg(6),
                    gpr_reg(7),
                    SP,
                    16,
                ));
                self.a.emit(encode::ldr(Size::X, Reg::new(5), SP, 48)); // completed
                self.a.emit(encode::add_imm(Size::X, SP, SP, 64, false));

                let done = self.a.label();
                if repeated {
                    // status: 0 = ok, 1 = budget, 2 = fault, 3 = smc.
                    let not_ok = self.a.label();
                    self.a.cbz(Size::X, true, Reg::new(0), not_ok);
                    // Completed all iterations (or rcx==0 -> completed==0).
                    // Deduct extra (completed - 1) when completed > 1.
                    self.a.emit(encode::cmp_imm(Size::X, Reg::new(5), 1, false));
                    self.a.b_cond(Cond::Ls, done);
                    self.a
                        .emit(encode::sub_imm(Size::X, Reg::new(5), Reg::new(5), 1, false));
                    self.a.emit(encode::sub(
                        Size::X,
                        COUNTDOWN_REG,
                        COUNTDOWN_REG,
                        Reg::new(5),
                        Shift::Lsl,
                        0,
                    ));
                    self.a.b(done);

                    self.a.bind(not_ok);
                    let not_budget = self.a.label();
                    self.a.emit(encode::cmp_imm(Size::X, Reg::new(0), 1, false));
                    self.a.b_cond(Cond::Ne, not_budget);
                    self.a.emit(encode::movz(Size::X, COUNTDOWN_REG, 0, 0));
                    self.emit_flush_counts_partial(idx);
                    emit_jump_exit(&mut self.a, Amd64Exit::Budget, rip, idx, self.block_id);

                    self.a.bind(not_budget);
                    // Both fault (2) and SMC (3) adjust COUNTDOWN_REG = (COUNTDOWN_REG + 1) - completed.
                    self.a.emit(encode::add_imm(
                        Size::X,
                        COUNTDOWN_REG,
                        COUNTDOWN_REG,
                        1,
                        false,
                    ));
                    self.a.emit(encode::sub(
                        Size::X,
                        COUNTDOWN_REG,
                        COUNTDOWN_REG,
                        Reg::new(5),
                        Shift::Lsl,
                        0,
                    ));
                    let is_smc = self.a.label();
                    self.a.emit(encode::cmp_imm(Size::X, Reg::new(0), 3, false));
                    self.a.b_cond(Cond::Eq, is_smc);
                    self.emit_flush_counts_partial(idx);
                    emit_jump_exit(&mut self.a, Amd64Exit::Fault, rip, idx, self.block_id);

                    self.a.bind(is_smc);
                    self.emit_flush_counts_partial(idx);
                    let smc_cont = self.a.label();
                    self.a.cbz(Size::X, true, gpr_reg(1), smc_cont);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::SelfModifyingCode,
                        next_rip,
                        idx + 1,
                        self.block_id,
                    );
                    self.a.bind(smc_cont);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::SelfModifyingCode,
                        rip,
                        idx,
                        self.block_id,
                    );
                } else {
                    let fault = self.new_cold(ColdKind::Fault {
                        inst_idx: idx,
                        rip,
                        refund: self.inst_count - idx,
                    });
                    let smc = self.new_cold(ColdKind::SelfModifyingCode {
                        inst_idx: idx + 1,
                        rip: next_rip,
                        refund: self.inst_count - (idx + 1),
                    });
                    self.a.cbz(Size::X, false, Reg::new(0), done);
                    self.a.emit(encode::cmp_imm(Size::X, Reg::new(0), 3, false));
                    self.a.b_cond(Cond::Eq, smc);
                    self.a.b(fault);
                }
                self.a.bind(done);
            }
            Amd64Op::PushR(src) => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let smc = self.a.label();
                let ok = self.a.label();
                let w = src.width.bytes() as u32;
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), w, false));
                self.read_reg(src, Reg::new(5));
                emit_tlb_write_smc(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
                self.a.b(ok);
                self.a.bind(smc);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
                self.a.b(smc_cold);
                self.a.bind(ok);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
            }
            Amd64Op::PushImm(imm) => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let smc = self.a.label();
                let ok = self.a.label();
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, Reg::new(5), imm as u64);
                emit_tlb_write_smc(
                    &mut self.a,
                    8,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
                self.a.b(ok);
                self.a.bind(smc);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.a.b(smc_cold);
                self.a.bind(ok);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
            }
            Amd64Op::PushM { addr, width } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc_cold = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let smc = self.a.label();
                let ok = self.a.label();
                let w = width.bytes() as u32;
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_read(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                );
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), w, false));
                emit_tlb_write_smc(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
                self.a.b(ok);
                self.a.bind(smc);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
                self.a.b(smc_cold);
                self.a.bind(ok);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
            }
            Amd64Op::PopR(dst) => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let w = dst.width.bytes() as u32;
                self.a.emit(encode::mov(Size::X, ADDR_REG, gpr_reg(4)));
                emit_tlb_read(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(0)),
                    None,
                    true,
                    fault,
                );
                // Commit RSP before writing destination (if `pop rsp`, written value wins!).
                self.a
                    .emit(encode::add_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
                self.write_reg(dst, Reg::new(0));
            }
            Amd64Op::PopM { addr, width } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                let w = width.bytes() as u32;
                self.a.emit(encode::mov(Size::X, ADDR_REG, gpr_reg(4)));
                emit_tlb_read(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                );
                self.a
                    .emit(encode::add_imm(Size::X, gpr_reg(4), gpr_reg(4), w, false));
                emit_addr(&mut self.a, addr, false, Some(gs));
                emit_tlb_write_smc(
                    &mut self.a,
                    w as usize,
                    Some(Reg::new(5)),
                    None,
                    true,
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::Rdtsc => {
                self.flush_pending_flags();
                self.a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
                emit_save_and_call_helper(&mut self.a, RT_OFF_RDTSC_HELPER, true);
                self.a.emit(encode::mov(Size::W, gpr_reg(0), Reg::new(0)));
                self.a
                    .emit(encode::lsr_imm(Size::X, gpr_reg(2), Reg::new(0), 32));
            }
            Amd64Op::Cpuid => {
                self.flush_pending_flags();
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
                self.a.emit(encode::mov(Size::W, Reg::new(1), gpr_reg(0)));
                self.a.emit(encode::mov(Size::W, Reg::new(2), gpr_reg(1)));
                self.a.emit(encode::mov_sp(Reg::new(3), SP));
                emit_save_and_call_helper(&mut self.a, RT_OFF_CPUID_HELPER, true);
                self.a.emit(encode::ldr(Size::W, gpr_reg(0), SP, 0));
                self.a.emit(encode::ldr(Size::W, gpr_reg(3), SP, 4));
                self.a.emit(encode::ldr(Size::W, gpr_reg(1), SP, 8));
                self.a.emit(encode::ldr(Size::W, gpr_reg(2), SP, 12));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
            }
            Amd64Op::SseMove {
                kind,
                dst_xmm,
                src_xmm,
                addr,
                aligned,
            } => {
                if addr.is_some() {
                    self.flush_pending_flags();
                }
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                simd::emit_sse_move(
                    &mut self.a,
                    kind,
                    dst_xmm,
                    src_xmm,
                    addr,
                    aligned,
                    gs,
                    mis,
                    fault,
                    smc,
                );
            }
            Amd64Op::SseArith {
                kind,
                dst,
                src,
                aligned,
            } => {
                self.flush_pending_flags();
                let mx = self.new_cold(ColdKind::MxcsrFallback {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_arith(&mut self.a, kind, dst, src, aligned, mx, gs, mis, fault);
            }
            Amd64Op::SseLogic {
                kind,
                dst,
                src,
                aligned,
            } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_logic(&mut self.a, kind, dst, src, aligned, gs, mis, fault);
            }
            Amd64Op::SseIntArith {
                kind,
                dst,
                src,
                aligned,
            } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_int_arith(&mut self.a, kind, dst, src, aligned, gs, mis, fault);
            }
            Amd64Op::SseCmp { kind, dst, src } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_cmp(&mut self.a, kind, dst, src, gs, fault);
            }
            Amd64Op::SseExtractWord { dst, src, lane } => {
                self.flush_pending_flags();
                self.a.emit(encode::vumov(
                    1,
                    super::abi::gpr_reg(dst.index),
                    super::abi::xmm_reg(src),
                    lane.into(),
                ));
            }
            Amd64Op::SseByteMask { dst, src } => {
                self.flush_pending_flags();
                crate::translate::lower::amd64::emit_byte_mask(
                    &mut self.a,
                    super::abi::gpr_reg(dst.index),
                    super::abi::xmm_reg(src),
                );
            }
            Amd64Op::SseInsertWord { dst, src, lane } => {
                self.flush_pending_flags();
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_insert_word(&mut self.a, dst, src, lane, gs, fault);
            }
            Amd64Op::SseMovGpr {
                to_xmm,
                wide,
                xmm,
                gpr,
            } => {
                let size = if wide { Size::X } else { Size::W };
                let vx = super::abi::xmm_reg(xmm);
                let gr = gpr_reg(gpr.index);
                if to_xmm {
                    self.a.emit(encode::fmov_to_v(size, vx, gr));
                } else {
                    self.a.emit(encode::fmov_from_v(size, gr, vx));
                }
            }
            Amd64Op::SseMaskMove { data, mask } => {
                self.flush_pending_flags();
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let smc = self.new_cold(ColdKind::SelfModifyingCode {
                    inst_idx: idx + 1,
                    rip: next_rip,
                    refund: self.inst_count - (idx + 1),
                });
                self.a.emit(encode::mov(Size::X, ADDR_REG, gpr_reg(7)));
                emit_tlb_maskmovdqu(
                    &mut self.a,
                    encode::VReg::new(data),
                    encode::VReg::new(mask),
                    fault,
                    Some(smc),
                );
            }
            Amd64Op::SsePackedCmp {
                pred,
                double,
                packed,
                dst,
                src,
            } => {
                self.flush_pending_flags();
                let mx = self.new_cold(ColdKind::MxcsrFallback {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_packed_cmp(
                    &mut self.a,
                    pred,
                    double,
                    packed,
                    dst,
                    src,
                    mx,
                    gs,
                    mis,
                    fault,
                );
            }
            Amd64Op::SseCvt { kind, dst, src } => {
                self.flush_pending_flags();
                let mx = self.new_cold(ColdKind::MxcsrFallback {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let gs = self.new_cold(ColdKind::ZeroGs {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let mis = self.new_cold(ColdKind::Misaligned {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                let fault = self.new_cold(ColdKind::Fault {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                simd::emit_sse_cvt(&mut self.a, kind, dst, src, mx, gs, mis, fault);
            }
            Amd64Op::Jcc { .. }
            | Amd64Op::JmpRel { .. }
            | Amd64Op::JmpIndR(_)
            | Amd64Op::JmpIndM(_)
            | Amd64Op::CallRel { .. }
            | Amd64Op::CallIndR(_)
            | Amd64Op::CallIndM(_)
            | Amd64Op::Ret { .. } => {
                let fb = self.new_cold(ColdKind::Fallback {
                    inst_idx: idx,
                    rip,
                    refund: self.inst_count - idx,
                });
                self.a.b(fb);
            }
        }
    }

    fn emit_alu(
        &mut self,
        op: Amd64Alu,
        width: OperandWidth,
        lhs: Reg,
        rhs: Reg,
        dst: Reg,
        live_after: u8,
    ) -> bool {
        let write_res = op != Amd64Alu::Cmp;
        let size = match width {
            OperandWidth::Bits64 => Size::X,
            _ => Size::W,
        };
        // Narrow 8/16-bit arithmetic must shift operands to MSB of W register for exact NZCV!
        let narrow_shift = match width {
            OperandWidth::Bits8 => 24u32,
            OperandWidth::Bits16 => 16u32,
            _ => 0,
        };
        match op {
            Amd64Alu::Add | Amd64Alu::Sub | Amd64Alu::Cmp => {
                let is_add = op == Amd64Alu::Add;
                if narrow_shift > 0 && live_after != 0 {
                    self.a
                        .emit(encode::lsl_imm(Size::W, Reg::new(3), lhs, narrow_shift));
                    self.a
                        .emit(encode::lsl_imm(Size::W, Reg::new(4), rhs, narrow_shift));
                    let insn = if is_add {
                        encode::adds(
                            Size::W,
                            Reg::new(3),
                            Reg::new(3),
                            Reg::new(4),
                            Shift::Lsl,
                            0,
                        )
                    } else {
                        encode::subs(
                            Size::W,
                            Reg::new(3),
                            Reg::new(3),
                            Reg::new(4),
                            Shift::Lsl,
                            0,
                        )
                    };
                    self.a.emit(insn);
                    self.a
                        .emit(encode::lsr_imm(Size::W, dst, Reg::new(3), narrow_shift));
                } else {
                    let insn = if is_add {
                        encode::adds(size, dst, lhs, rhs, Shift::Lsl, 0)
                    } else {
                        encode::subs(size, dst, lhs, rhs, Shift::Lsl, 0)
                    };
                    self.a.emit(insn);
                }
                self.nzcv = if is_add { NzcvMode::Add } else { NzcvMode::Sub };
                self.pending_flags_mask = live_after & (FLAG_CF | FLAG_ZF | FLAG_SF | FLAG_OF);
                self.emit_pf_af(live_after, dst, Some(lhs), Some(rhs));
            }
            Amd64Alu::Adc | Amd64Alu::Sbb => {
                let is_adc = op == Amd64Alu::Adc;
                self.flush_pending_flags();
                // Load CF into AArch64 C (inverted for SBB).
                self.a
                    .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 0, 1));
                if is_adc {
                    // C = CF: `cmp SCRATCH, #1` sets C=1 when SCRATCH>=1 (CF==1), C=0 when CF==0!
                    self.a.emit(encode::cmp_imm(Size::W, SCRATCH, 1, false));
                } else {
                    // C = !CF: `cmp xzr, SCRATCH` sets C=1 when CF==0, C=0 when CF==1!
                    self.a
                        .emit(encode::cmp(Size::W, Reg::ZR, SCRATCH, Shift::Lsl, 0));
                }
                if narrow_shift > 0 {
                    self.a
                        .emit(encode::lsl_imm(Size::W, Reg::new(3), lhs, narrow_shift));
                    self.a
                        .emit(encode::lsl_imm(Size::W, Reg::new(4), rhs, narrow_shift));
                    let insn = if is_adc {
                        encode::adcs(Size::W, Reg::new(3), Reg::new(3), Reg::new(4))
                    } else {
                        encode::sbcs(Size::W, Reg::new(3), Reg::new(3), Reg::new(4))
                    };
                    self.a.emit(insn);
                    self.a
                        .emit(encode::lsr_imm(Size::W, dst, Reg::new(3), narrow_shift));
                } else {
                    let insn = if is_adc {
                        encode::adcs(size, dst, lhs, rhs)
                    } else {
                        encode::sbcs(size, dst, lhs, rhs)
                    };
                    self.a.emit(insn);
                }
                self.nzcv = if is_adc { NzcvMode::Add } else { NzcvMode::Sub };
                self.pending_flags_mask = live_after & (FLAG_CF | FLAG_ZF | FLAG_SF | FLAG_OF);
                self.emit_pf_af(live_after, dst, Some(lhs), Some(rhs));
            }
            Amd64Alu::And | Amd64Alu::Or | Amd64Alu::Xor => {
                let insn = match op {
                    Amd64Alu::And => encode::and(size, dst, lhs, rhs, Shift::Lsl, 0),
                    Amd64Alu::Or => encode::orr(size, dst, lhs, rhs, Shift::Lsl, 0),
                    Amd64Alu::Xor => encode::eor(size, dst, lhs, rhs, Shift::Lsl, 0),
                    _ => unreachable!(),
                };
                self.a.emit(insn);
                if live_after != 0 {
                    if narrow_shift > 0 {
                        self.a
                            .emit(encode::lsl_imm(Size::W, Reg::new(3), dst, narrow_shift));
                        self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 0, false));
                    } else {
                        self.a
                            .emit(encode::ands(size, Reg::ZR, dst, dst, Shift::Lsl, 0));
                    }
                    // Logic ops always clear CF, OF, AF.
                    self.nzcv = NzcvMode::Logic;
                    self.pending_flags_mask = live_after & (FLAG_CF | FLAG_ZF | FLAG_SF | FLAG_OF);
                    self.emit_pf_af(live_after, dst, None, None);
                } else {
                    self.nzcv = NzcvMode::None;
                    self.pending_flags_mask = 0;
                }
            }
        }
        write_res
    }

    fn emit_inc_dec_r(&mut self, dst: Amd64Reg, is_inc: bool, live_after: u8) {
        // INC/DEC preserve CF! Save old CF in RFLAGS_REG if CF was still deferred in NZCV.
        if self.nzcv != NzcvMode::None && (self.pending_flags_mask & FLAG_CF != 0) {
            self.flush_pending_flags();
        }
        self.read_reg(dst, Reg::new(0));
        self.a.emit(encode::movz(Size::X, Reg::new(1), 1, 0));
        let size = if dst.width == OperandWidth::Bits64 {
            Size::X
        } else {
            Size::W
        };
        let narrow_shift = match dst.width {
            OperandWidth::Bits8 => 24u32,
            OperandWidth::Bits16 => 16u32,
            _ => 0,
        };
        if narrow_shift > 0 && live_after != 0 {
            self.a.emit(encode::lsl_imm(
                Size::W,
                Reg::new(3),
                Reg::new(0),
                narrow_shift,
            ));
            self.a.emit(encode::lsl_imm(
                Size::W,
                Reg::new(4),
                Reg::new(1),
                narrow_shift,
            ));
            let insn = if is_inc {
                encode::adds(
                    Size::W,
                    Reg::new(3),
                    Reg::new(3),
                    Reg::new(4),
                    Shift::Lsl,
                    0,
                )
            } else {
                encode::subs(
                    Size::W,
                    Reg::new(3),
                    Reg::new(3),
                    Reg::new(4),
                    Shift::Lsl,
                    0,
                )
            };
            self.a.emit(insn);
            self.a.emit(encode::lsr_imm(
                Size::W,
                Reg::new(2),
                Reg::new(3),
                narrow_shift,
            ));
        } else {
            let insn = if is_inc {
                encode::adds(size, Reg::new(2), Reg::new(0), Reg::new(1), Shift::Lsl, 0)
            } else {
                encode::subs(size, Reg::new(2), Reg::new(0), Reg::new(1), Shift::Lsl, 0)
            };
            self.a.emit(insn);
        }
        self.write_reg(dst, Reg::new(2));
        // CF MUST stay untouched (NzcvMode::IncDec excludes CF!).
        self.nzcv = NzcvMode::IncDec;
        self.pending_flags_mask = live_after & (FLAG_ZF | FLAG_SF | FLAG_OF);
        self.emit_pf_af(
            live_after,
            Reg::new(2),
            Some(Reg::new(0)),
            Some(Reg::new(1)),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inc_dec_m(
        &mut self,
        idx: u32,
        rip: u64,
        next_rip: u64,
        addr: crate::translate::front::amd64::block::Amd64Addr,
        width: OperandWidth,
        is_inc: bool,
        live_after: u8,
    ) {
        self.flush_pending_flags();
        let gs = self.new_cold(ColdKind::ZeroGs {
            inst_idx: idx,
            rip,
            refund: self.inst_count - idx,
        });
        let fault = self.new_cold(ColdKind::Fault {
            inst_idx: idx,
            rip,
            refund: self.inst_count - idx,
        });
        let smc = self.new_cold(ColdKind::SelfModifyingCode {
            inst_idx: idx + 1,
            rip: next_rip,
            refund: self.inst_count - (idx + 1),
        });
        emit_addr(&mut self.a, addr, false, Some(gs));
        emit_tlb_read(
            &mut self.a,
            width.bytes() as usize,
            Some(Reg::new(0)),
            None,
            true,
            fault,
        );
        self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
        self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, 0));
        self.a.emit(encode::movz(Size::X, Reg::new(1), 1, 0));
        let size = if width == OperandWidth::Bits64 {
            Size::X
        } else {
            Size::W
        };
        let insn = if is_inc {
            encode::adds(size, Reg::new(5), Reg::new(0), Reg::new(1), Shift::Lsl, 0)
        } else {
            encode::subs(size, Reg::new(5), Reg::new(0), Reg::new(1), Shift::Lsl, 0)
        };
        self.a.emit(insn);
        self.nzcv = NzcvMode::IncDec;
        self.pending_flags_mask = live_after & (FLAG_ZF | FLAG_SF | FLAG_OF);
        self.emit_pf_af(
            live_after,
            Reg::new(5),
            Some(Reg::new(0)),
            Some(Reg::new(1)),
        );
        self.flush_pending_flags();
        let wfault = self.a.label();
        let wsmc = self.a.label();
        let wdone = self.a.label();
        emit_tlb_write_smc(
            &mut self.a,
            width.bytes() as usize,
            Some(Reg::new(5)),
            None,
            true,
            wfault,
            Some(wsmc),
        );
        self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
        self.a.b(wdone);
        self.a.bind(wfault);
        self.a.emit(encode::ldr(Size::X, RFLAGS_REG, SP, 0));
        self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
        self.a.b(fault);
        self.a.bind(wsmc);
        self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
        self.a.b(smc);
        self.a.bind(wdone);
    }

    fn emit_imul_signed(
        &mut self,
        width: OperandWidth,
        lhs: Reg,
        rhs: Reg,
        dst: Reg,
        live_after: u8,
    ) {
        match width {
            OperandWidth::Bits16 => {
                self.a.emit(encode::sbfx(Size::X, Reg::new(3), lhs, 0, 16));
                self.a.emit(encode::sbfx(Size::X, Reg::new(4), rhs, 0, 16));
                self.a
                    .emit(encode::mul(Size::X, dst, Reg::new(3), Reg::new(4)));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    self.a.emit(encode::sbfx(Size::X, Reg::new(3), dst, 0, 16));
                    self.a
                        .emit(encode::cmp(Size::X, dst, Reg::new(3), Shift::Lsl, 0));
                    self.emit_set_cf_of_from_ne();
                }
            }
            OperandWidth::Bits32 => {
                self.a.emit(encode::smull(dst, lhs, rhs));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    self.a.emit(encode::sbfx(Size::X, Reg::new(3), dst, 0, 32));
                    self.a
                        .emit(encode::cmp(Size::X, dst, Reg::new(3), Shift::Lsl, 0));
                    self.emit_set_cf_of_from_ne();
                }
                self.a.emit(encode::mov(Size::W, dst, dst));
            }
            OperandWidth::Bits64 => {
                self.a.emit(encode::smulh(Reg::new(3), lhs, rhs));
                self.a.emit(encode::mul(Size::X, dst, lhs, rhs));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    self.a.emit(encode::asr_imm(Size::X, Reg::new(4), dst, 63));
                    self.a.emit(encode::cmp(
                        Size::X,
                        Reg::new(3),
                        Reg::new(4),
                        Shift::Lsl,
                        0,
                    ));
                    self.emit_set_cf_of_from_ne();
                }
            }
            OperandWidth::Bits8 => unreachable!(),
        }
    }

    fn emit_set_cf_of_from_ne(&mut self) {
        self.a.emit(encode::cset(Size::W, SCRATCH, Cond::Ne));
        self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
        self.a
            .emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 11, 1));
        self.nzcv = NzcvMode::None;
        self.pending_flags_mask = 0;
    }

    fn emit_mul_div_src(
        &mut self,
        idx: u32,
        rip: u64,
        src: Option<Amd64Reg>,
        addr: Option<crate::translate::front::amd64::block::Amd64Addr>,
        width: OperandWidth,
        dst: Reg,
    ) {
        if let Some(s) = src {
            self.read_reg(s, dst);
        } else if let Some(mem) = addr {
            self.flush_pending_flags();
            let gs = self.new_cold(ColdKind::ZeroGs {
                inst_idx: idx,
                rip,
                refund: self.inst_count - idx,
            });
            let fault = self.new_cold(ColdKind::Fault {
                inst_idx: idx,
                rip,
                refund: self.inst_count - idx,
            });
            emit_addr(&mut self.a, mem, false, Some(gs));
            emit_tlb_read(
                &mut self.a,
                width.bytes() as usize,
                Some(dst),
                None,
                true,
                fault,
            );
        }
    }

    fn emit_mul1(&mut self, width: OperandWidth, signed: bool, lhs: Reg, rhs: Reg, live_after: u8) {
        let rax = gpr_reg(0);
        let rdx = gpr_reg(2);
        match width {
            OperandWidth::Bits8 => {
                if signed {
                    self.a.emit(encode::sbfx(Size::W, Reg::new(3), lhs, 0, 8));
                    self.a.emit(encode::sbfx(Size::W, Reg::new(4), rhs, 0, 8));
                } else {
                    self.a.emit(encode::ubfx(Size::W, Reg::new(3), lhs, 0, 8));
                    self.a.emit(encode::ubfx(Size::W, Reg::new(4), rhs, 0, 8));
                }
                self.a
                    .emit(encode::mul(Size::W, Reg::new(2), Reg::new(3), Reg::new(4)));
                self.a.emit(encode::bfi(Size::X, rax, Reg::new(2), 0, 16));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    if signed {
                        self.a
                            .emit(encode::sbfx(Size::W, Reg::new(3), Reg::new(2), 0, 8));
                        self.a
                            .emit(encode::sbfx(Size::W, Reg::new(4), Reg::new(2), 0, 16));
                        self.a.emit(encode::cmp(
                            Size::W,
                            Reg::new(3),
                            Reg::new(4),
                            Shift::Lsl,
                            0,
                        ));
                    } else {
                        self.a
                            .emit(encode::ubfx(Size::W, Reg::new(3), Reg::new(2), 8, 8));
                        self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 0, false));
                    }
                    self.emit_set_cf_of_from_ne();
                }
            }
            OperandWidth::Bits16 => {
                if signed {
                    self.a.emit(encode::sbfx(Size::W, Reg::new(3), lhs, 0, 16));
                    self.a.emit(encode::sbfx(Size::W, Reg::new(4), rhs, 0, 16));
                } else {
                    self.a.emit(encode::ubfx(Size::W, Reg::new(3), lhs, 0, 16));
                    self.a.emit(encode::ubfx(Size::W, Reg::new(4), rhs, 0, 16));
                }
                self.a
                    .emit(encode::mul(Size::W, Reg::new(2), Reg::new(3), Reg::new(4)));
                self.a.emit(encode::bfi(Size::X, rax, Reg::new(2), 0, 16));
                self.a
                    .emit(encode::lsr_imm(Size::W, Reg::new(3), Reg::new(2), 16));
                self.a.emit(encode::bfi(Size::X, rdx, Reg::new(3), 0, 16));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    if signed {
                        self.a
                            .emit(encode::sbfx(Size::W, Reg::new(3), Reg::new(2), 0, 16));
                        self.a.emit(encode::cmp(
                            Size::W,
                            Reg::new(2),
                            Reg::new(3),
                            Shift::Lsl,
                            0,
                        ));
                    } else {
                        self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 0, false));
                    }
                    self.emit_set_cf_of_from_ne();
                }
            }
            OperandWidth::Bits32 => {
                if signed {
                    self.a.emit(encode::smull(Reg::new(2), lhs, rhs));
                } else {
                    self.a.emit(encode::umull(Reg::new(2), lhs, rhs));
                }
                self.a.emit(encode::mov(Size::W, rax, Reg::new(2)));
                self.a.emit(encode::lsr_imm(Size::X, rdx, Reg::new(2), 32));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    if signed {
                        self.a
                            .emit(encode::sbfx(Size::X, Reg::new(3), Reg::new(2), 0, 32));
                        self.a.emit(encode::cmp(
                            Size::X,
                            Reg::new(2),
                            Reg::new(3),
                            Shift::Lsl,
                            0,
                        ));
                    } else {
                        self.a.emit(encode::cmp_imm(Size::X, rdx, 0, false));
                    }
                    self.emit_set_cf_of_from_ne();
                }
            }
            OperandWidth::Bits64 => {
                if signed {
                    self.a.emit(encode::smulh(Reg::new(3), lhs, rhs));
                } else {
                    self.a.emit(encode::umulh(Reg::new(3), lhs, rhs));
                }
                self.a.emit(encode::mul(Size::X, rax, lhs, rhs));
                self.a.emit(encode::mov(Size::X, rdx, Reg::new(3)));
                if live_after & (FLAG_CF | FLAG_OF) != 0 {
                    if signed {
                        self.a.emit(encode::asr_imm(Size::X, Reg::new(4), rax, 63));
                        self.a
                            .emit(encode::cmp(Size::X, rdx, Reg::new(4), Shift::Lsl, 0));
                    } else {
                        self.a.emit(encode::cmp_imm(Size::X, rdx, 0, false));
                    }
                    self.emit_set_cf_of_from_ne();
                }
            }
        }
    }

    fn emit_div(
        &mut self,
        idx: u32,
        rip: u64,
        src: Option<Amd64Reg>,
        addr: Option<crate::translate::front::amd64::block::Amd64Addr>,
        width: OperandWidth,
        signed: bool,
    ) {
        self.flush_pending_flags();
        let div_err = self.new_cold(ColdKind::DivideError {
            inst_idx: idx,
            rip,
            refund: self.inst_count - idx,
        });
        self.emit_mul_div_src(idx, rip, src, addr, width, Reg::new(5));
        // Call default_div_helper(rt, width, signed, lo, hi, divisor, &out_q_r).
        self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
        self.a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
        emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(width.bytes()));
        emit_mov_imm64(&mut self.a, Reg::new(2), u64::from(signed));
        self.a.emit(encode::mov(Size::X, Reg::new(3), gpr_reg(0))); // RAX / AX / AL
        self.a.emit(encode::mov(Size::X, Reg::new(4), gpr_reg(2))); // RDX / DX
        // `divisor` in x5, `out_q_r` in x6! Wait: x6 is R8 resident!
        // `emit_save_and_call_helper` saves x6..x13 right before blr, so pass SP via x6 after saving?
        // Easier: stage out_q_r at [sp, #0] and pass 7 args cleanly? Wait: AArch64 PCS passes
        // args 0..7 in x0..x7! Saving x6/x7 inside emit_save_and_call_helper happens BEFORE blr!
        // So set x6 = SP right before calling — wait emit_save_and_call_helper subtracts SP!
        // Instead, put `div_helper(rt, width, signed, lo, hi, divisor, out_q_r)` with a tiny
        // inline save of x6..x13, x14, x30 and out_ptr = SP + frame!
        let frame = 336u32;
        self.a.emit(encode::sub_imm(Size::X, SP, SP, frame, false));
        self.a.emit(encode::stp(
            Size::X,
            encode::Index::Offset,
            Reg::new(6),
            Reg::new(7),
            SP,
            0,
        ));
        self.a.emit(encode::stp(
            Size::X,
            encode::Index::Offset,
            Reg::new(8),
            Reg::new(9),
            SP,
            16,
        ));
        self.a.emit(encode::stp(
            Size::X,
            encode::Index::Offset,
            Reg::new(10),
            Reg::new(11),
            SP,
            32,
        ));
        self.a.emit(encode::stp(
            Size::X,
            encode::Index::Offset,
            Reg::new(12),
            Reg::new(13),
            SP,
            48,
        ));
        self.a.emit(encode::stp(
            Size::X,
            encode::Index::Offset,
            RFLAGS_REG,
            Reg::LR,
            SP,
            64,
        ));
        for i in (0..16u8).step_by(2) {
            self.a.emit(encode::stp_v(
                encode::VSize::Q,
                encode::Index::Offset,
                super::abi::xmm_reg(i),
                super::abi::xmm_reg(i + 1),
                SP,
                80 + (i as i32) * 16,
            ));
        }
        self.a
            .emit(encode::add_imm(Size::X, Reg::new(6), SP, frame, false));
        emit_ldr_x(&mut self.a, VAL_REG, RT_REG, RT_OFF_DIV_HELPER);
        self.a.emit(encode::blr(VAL_REG));
        for i in (0..16u8).step_by(2) {
            self.a.emit(encode::ldp_v(
                encode::VSize::Q,
                encode::Index::Offset,
                super::abi::xmm_reg(i),
                super::abi::xmm_reg(i + 1),
                SP,
                80 + (i as i32) * 16,
            ));
        }
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            RFLAGS_REG,
            Reg::LR,
            SP,
            64,
        ));
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(12),
            Reg::new(13),
            SP,
            48,
        ));
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(10),
            Reg::new(11),
            SP,
            32,
        ));
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(8),
            Reg::new(9),
            SP,
            16,
        ));
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(6),
            Reg::new(7),
            SP,
            0,
        ));
        self.a.emit(encode::add_imm(Size::X, SP, SP, frame, false));
        let ok = self.a.label();
        self.a.cbz(Size::X, false, Reg::new(0), ok);
        self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
        self.a.b(div_err);
        self.a.bind(ok);
        self.a.emit(encode::ldp(
            Size::X,
            encode::Index::Offset,
            Reg::new(0),
            Reg::new(1),
            SP,
            0,
        ));
        self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
        match width {
            OperandWidth::Bits8 => {
                self.a
                    .emit(encode::bfi(Size::X, gpr_reg(0), Reg::new(0), 0, 8));
                self.a
                    .emit(encode::bfi(Size::X, gpr_reg(0), Reg::new(1), 8, 8));
            }
            OperandWidth::Bits16 => {
                self.a
                    .emit(encode::bfi(Size::X, gpr_reg(0), Reg::new(0), 0, 16));
                self.a
                    .emit(encode::bfi(Size::X, gpr_reg(2), Reg::new(1), 0, 16));
            }
            OperandWidth::Bits32 => {
                self.a.emit(encode::mov(Size::W, gpr_reg(0), Reg::new(0)));
                self.a.emit(encode::mov(Size::W, gpr_reg(2), Reg::new(1)));
            }
            OperandWidth::Bits64 => {
                self.a.emit(encode::mov(Size::X, gpr_reg(0), Reg::new(0)));
                self.a.emit(encode::mov(Size::X, gpr_reg(2), Reg::new(1)));
            }
        }
    }

    fn emit_shift(
        &mut self,
        op: Amd64Shift,
        width: OperandWidth,
        val: Reg,
        cnt: Reg,
        dst: Reg,
        live_after: u8,
    ) {
        let size = if width == OperandWidth::Bits64 {
            Size::X
        } else {
            Size::W
        };
        let bits = width.bits() as u32;
        match op {
            Amd64Shift::Shl => {
                self.a.emit(encode::shiftv(size, Shift::Lsl, dst, val, cnt));
                if live_after & FLAG_CF != 0 {
                    emit_mov_imm64(&mut self.a, Reg::new(3), u64::from(bits));
                    self.a.emit(encode::sub(
                        Size::W,
                        Reg::new(3),
                        Reg::new(3),
                        cnt,
                        Shift::Lsl,
                        0,
                    ));
                    self.a
                        .emit(encode::shiftv(size, Shift::Lsr, SCRATCH, val, Reg::new(3)));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                }
            }
            Amd64Shift::Shr => {
                self.a.emit(encode::shiftv(size, Shift::Lsr, dst, val, cnt));
                if live_after & FLAG_CF != 0 {
                    self.a
                        .emit(encode::sub_imm(Size::W, Reg::new(3), cnt, 1, false));
                    self.a
                        .emit(encode::shiftv(size, Shift::Lsr, SCRATCH, val, Reg::new(3)));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                }
            }
            Amd64Shift::Sar => {
                if bits == 8 {
                    self.a.emit(encode::sbfx(Size::W, val, val, 0, 8));
                } else if bits == 16 {
                    self.a.emit(encode::sbfx(Size::W, val, val, 0, 16));
                }
                self.a.emit(encode::shiftv(size, Shift::Asr, dst, val, cnt));
                if live_after & FLAG_CF != 0 {
                    self.a
                        .emit(encode::sub_imm(Size::W, Reg::new(3), cnt, 1, false));
                    self.a
                        .emit(encode::shiftv(size, Shift::Asr, SCRATCH, val, Reg::new(3)));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                }
            }
            Amd64Shift::Ror => {
                if bits < 32 {
                    // Duplicate narrow lane across 32 bits so rorv(W) wraps at `bits`.
                    let shift = bits;
                    self.a.emit(encode::and_imm(
                        Size::W,
                        Reg::new(4),
                        val,
                        (1u64 << bits) - 1,
                    ));
                    self.a.emit(encode::orr(
                        Size::W,
                        Reg::new(4),
                        Reg::new(4),
                        Reg::new(4),
                        Shift::Lsl,
                        shift,
                    ));
                    if bits == 8 {
                        self.a.emit(encode::orr(
                            Size::W,
                            Reg::new(4),
                            Reg::new(4),
                            Reg::new(4),
                            Shift::Lsl,
                            16,
                        ));
                    }
                    self.a.emit(encode::and_imm(
                        Size::W,
                        Reg::new(3),
                        cnt,
                        u64::from(bits - 1),
                    ));
                    self.a
                        .emit(encode::rorv(Size::W, dst, Reg::new(4), Reg::new(3)));
                } else {
                    self.a.emit(encode::rorv(size, dst, val, cnt));
                }
                if live_after & FLAG_CF != 0 {
                    self.a.emit(encode::lsr_imm(size, SCRATCH, dst, bits - 1));
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 0, 1));
                }
            }
            Amd64Shift::Rol => {
                if bits < 32 {
                    self.a.emit(encode::and_imm(
                        Size::W,
                        Reg::new(4),
                        val,
                        (1u64 << bits) - 1,
                    ));
                    self.a.emit(encode::orr(
                        Size::W,
                        Reg::new(4),
                        Reg::new(4),
                        Reg::new(4),
                        Shift::Lsl,
                        bits,
                    ));
                    if bits == 8 {
                        self.a.emit(encode::orr(
                            Size::W,
                            Reg::new(4),
                            Reg::new(4),
                            Reg::new(4),
                            Shift::Lsl,
                            16,
                        ));
                    }
                    emit_mov_imm64(&mut self.a, Reg::new(3), u64::from(bits));
                    self.a.emit(encode::sub(
                        Size::W,
                        Reg::new(3),
                        Reg::new(3),
                        cnt,
                        Shift::Lsl,
                        0,
                    ));
                    self.a.emit(encode::and_imm(
                        Size::W,
                        Reg::new(3),
                        Reg::new(3),
                        u64::from(bits - 1),
                    ));
                    self.a
                        .emit(encode::rorv(Size::W, dst, Reg::new(4), Reg::new(3)));
                } else {
                    emit_mov_imm64(&mut self.a, Reg::new(3), u64::from(bits));
                    self.a.emit(encode::sub(
                        Size::W,
                        Reg::new(3),
                        Reg::new(3),
                        cnt,
                        Shift::Lsl,
                        0,
                    ));
                    self.a.emit(encode::rorv(size, dst, val, Reg::new(3)));
                }
                if live_after & FLAG_CF != 0 {
                    self.a.emit(encode::bfi(Size::X, RFLAGS_REG, dst, 0, 1));
                }
            }
        }
        if matches!(op, Amd64Shift::Shl | Amd64Shift::Shr | Amd64Shift::Sar) && live_after != 0 {
            let narrow_shift = match width {
                OperandWidth::Bits8 => 24u32,
                OperandWidth::Bits16 => 16u32,
                _ => 0,
            };
            if narrow_shift > 0 {
                self.a
                    .emit(encode::lsl_imm(Size::W, Reg::new(3), dst, narrow_shift));
                self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 0, false));
            } else {
                self.a
                    .emit(encode::ands(size, Reg::ZR, dst, dst, Shift::Lsl, 0));
            }
            self.nzcv = NzcvMode::IncDec; // keep CF in RFLAGS_REG
            self.pending_flags_mask = live_after & (FLAG_ZF | FLAG_SF);
            self.emit_pf_af(live_after, dst, None, None);
        }
        // Compute OF only for 1-bit shifts/rotates when live (matching x86 / core interpreter).
        if live_after & FLAG_OF != 0 {
            self.flush_pending_flags();
            let skip_of = self.a.label();
            self.a.emit(encode::cmp_imm(Size::W, cnt, 1, false));
            self.a.b_cond(Cond::Ne, skip_of);
            match op {
                Amd64Shift::Shl | Amd64Shift::Rol => {
                    self.a
                        .emit(encode::ubfx(Size::X, SCRATCH, RFLAGS_REG, 0, 1));
                    self.a
                        .emit(encode::lsr_imm(size, Reg::new(3), dst, bits - 1));
                    self.a.emit(encode::eor(
                        Size::W,
                        SCRATCH,
                        SCRATCH,
                        Reg::new(3),
                        Shift::Lsl,
                        0,
                    ));
                    self.a
                        .emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 11, 1));
                }
                Amd64Shift::Shr => {
                    self.a.emit(encode::lsr_imm(size, SCRATCH, val, bits - 1));
                    self.a
                        .emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 11, 1));
                }
                Amd64Shift::Sar => {
                    self.a
                        .emit(encode::bfi(Size::X, RFLAGS_REG, Reg::ZR, 11, 1));
                }
                Amd64Shift::Ror => {
                    self.a.emit(encode::lsr_imm(size, SCRATCH, dst, bits - 1));
                    self.a
                        .emit(encode::lsr_imm(size, Reg::new(3), dst, bits - 2));
                    self.a.emit(encode::eor(
                        Size::W,
                        SCRATCH,
                        SCRATCH,
                        Reg::new(3),
                        Shift::Lsl,
                        0,
                    ));
                    self.a
                        .emit(encode::bfi(Size::X, RFLAGS_REG, SCRATCH, 11, 1));
                }
            }
            self.a.bind(skip_of);
        }
    }
}

fn emit_sub_countdown(a: &mut Asm, n: u32) {
    if n < (1 << 12) {
        a.emit(encode::sub_imm(
            Size::X,
            COUNTDOWN_REG,
            COUNTDOWN_REG,
            n,
            false,
        ));
    } else {
        emit_mov_imm64(a, SCRATCH, u64::from(n));
        a.emit(encode::sub(
            Size::X,
            COUNTDOWN_REG,
            COUNTDOWN_REG,
            SCRATCH,
            Shift::Lsl,
            0,
        ));
    }
}

fn emit_add_countdown(a: &mut Asm, n: u32) {
    if n == 0 {
        return;
    }
    if n < (1 << 12) {
        a.emit(encode::add_imm(
            Size::X,
            COUNTDOWN_REG,
            COUNTDOWN_REG,
            n,
            false,
        ));
    } else {
        emit_mov_imm64(a, SCRATCH, u64::from(n));
        a.emit(encode::add(
            Size::X,
            COUNTDOWN_REG,
            COUNTDOWN_REG,
            SCRATCH,
            Shift::Lsl,
            0,
        ));
    }
}

fn emit_inc_counter(a: &mut Asm, offset: u32, amount: u64) {
    emit_ldr_x(a, SCRATCH, RT_REG, offset);
    if amount < (1 << 12) {
        a.emit(encode::add_imm(
            Size::X,
            SCRATCH,
            SCRATCH,
            amount as u32,
            false,
        ));
    } else {
        emit_mov_imm64(a, Reg::new(0), amount);
        a.emit(encode::add(
            Size::X,
            SCRATCH,
            SCRATCH,
            Reg::new(0),
            Shift::Lsl,
            0,
        ));
    }
    emit_str_x(a, SCRATCH, RT_REG, offset);
}

fn emit_add_counter_scaled(a: &mut Asm, offset: u32, count_reg: Reg, factor: u64) {
    emit_ldr_x(a, SCRATCH, RT_REG, offset);
    if factor == 1 {
        a.emit(encode::add(
            Size::X,
            SCRATCH,
            SCRATCH,
            count_reg,
            Shift::Lsl,
            0,
        ));
    } else {
        emit_mov_imm64(a, Reg::new(0), factor);
        a.emit(encode::mul(Size::X, Reg::new(0), count_reg, Reg::new(0)));
        a.emit(encode::add(
            Size::X,
            SCRATCH,
            SCRATCH,
            Reg::new(0),
            Shift::Lsl,
            0,
        ));
    }
    emit_str_x(a, SCRATCH, RT_REG, offset);
}
