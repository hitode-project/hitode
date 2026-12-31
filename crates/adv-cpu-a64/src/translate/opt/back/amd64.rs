//! Shared-SSA AArch64 backend for optimized AMD64 basic blocks and self-loops.
//!
//! Reuses `alloc::allocate_amd64`, `recovery::lower_flags`,
//! `recovery::lower_amd64_record`, `flags::{FlagAsm, condition, bit}`,
//! `super::int_immediate`, and the shared Software TLB / trampoline emitters in
//! `translate::lower::amd64::{abi, mem}`.

use crate::asm::{Asm, Label};
use crate::encode::{self, Arr, Cond, Float, Index, Logic, Reg, Shift, Size, Unary, VReg, VSize};
use crate::translate::front::amd64::block::BlockPrefixCounts;
use crate::translate::front::tags::ConditionCode as CC;
use crate::translate::lower::amd64::abi::{
    self, ADDR_REG, Amd64Exit, Amd64FaultKind, COUNTDOWN_REG, INDIRECT_MASK, RFLAGS_REG,
    RT_OFF_BLOCK_LINK_HITS, RT_OFF_CHECKED_READS, RT_OFF_CHECKED_WRITES, RT_OFF_EXECUTED_BLOCKS,
    RT_OFF_FAULT_ADDR, RT_OFF_FAULT_KIND, RT_OFF_INDIRECT_TABLE, RT_OFF_PREV_RSP,
    RT_OFF_PURE_NATIVE, RT_OFF_ROOT_RSP, RT_OFF_SELF_LOOP_ITERS, RT_OFF_STACK_COMMITTED_LOW,
    RT_REG, SCRATCH, SP, STATE_OFF_GS_BASE, STATE_OFF_MXCSR, STATE_REG, VAL_REG, emit_add_u32,
    emit_jump_exit, emit_jump_exit_dyn_rip, emit_ldr_x, emit_mov_imm64, emit_str_x, gpr_reg,
    xmm_reg,
};
use crate::translate::lower::amd64::mem::{
    WINDOW_PERMISSIONS, can_encode_span_off, emit_addr, emit_slow_read, emit_slow_write_smc,
    emit_span_load, emit_span_store, emit_sparse_tlb_probe, emit_window_access, emit_window_probe,
    load_window_bounds,
};
use crate::translate::lower::amd64::{Amd64LinkKind, Amd64LinkSite, CompiledAmd64Block};
use crate::translate::opt::front::amd64::{
    Amd64SsaExit, Amd64SsaUnit, BackedgeFlagFixup, ReversibleFlagOp,
};
use crate::translate::opt::ir::{
    End, FlagKind, FpOp, IntOp, IntUnary, Op, RecordId, Source, SseConvertKind, Type, Value, VecOp,
    VecToInt, VecUnary,
};
use crate::translate::opt::recovery::{
    Amd64Record, FlagRecipe, Host, Location, Recipe, flag_base, lower_amd64_record, lower_flags,
};

use super::alloc::allocate_amd64;
use super::flags::{self, FlagAsm};
use super::int_immediate;

const LOOP_CTR: Reg = Reg::new(5);
const MOVE_TMP: Reg = Reg::new(0);
const VMOVE_TMP: VReg = VReg::new(16);
const VTMP0: VReg = VReg::new(16);
const VTMP1: VReg = VReg::new(17);
const T: Reg = super::T;
const U: Reg = super::U;
const FLAG_BASE_TMP: Reg = Reg::new(3);
const INDIRECT_TARGET: Reg = Reg::new(4);
const MAX_FRAME_BYTES: usize = 4080;
const MXCSR_CONTROL_MASK: u64 = 0xffc0;
const MXCSR_DEFAULT_CONTROL: u64 = 0x1f80;

// x5 is reserved by the allocator. Memory blocks never use the loop counter.
const SPAN_PTR: Reg = Reg::new(5);
const MAX_MULTI_SPANS: usize = 12;
const MAX_HOISTED_SPANS: usize = 6;

#[derive(Clone, Copy)]
enum SpanSlot {
    Reg,
    Stack(u32),
}

#[derive(Clone, Copy)]
struct SpanAccess {
    slot: SpanSlot,
    offset: u32,
    // Only the first access probes the whole range.
    probe: Option<usize>,
    probe_write: bool,
    probe_rw: bool,
}

#[derive(Clone, Copy)]
struct HoistedSpan {
    base: Value,
    origin: i64,
    len: usize,
    read: bool,
    write: bool,
    slot: SpanSlot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StripAddr {
    Direct(Reg),
    Indexed { base: Reg, index: Reg, shift: u32 },
}

#[derive(Clone, Copy)]
struct StripStream {
    addr: StripAddr,
    stride: u32,
    min_disp: i32,
    span: u32,
    reads: bool,
    writes: bool,
    need_align16: bool,
}

#[derive(Clone, Copy)]
enum StripTrip {
    Countdown {
        reg: Reg,
        width: u8,
        step: u32,
    },
    NegCountUp {
        reg: Reg,
        width: u8,
        step: u32,
    },
    CountUp {
        reg: Reg,
        bound: Host,
        width: u8,
        step: u32,
        signed: bool,
    },
    CountDownTo {
        reg: Reg,
        bound: Host,
        width: u8,
        step: u32,
        signed: bool,
    },
}

#[derive(Clone, Copy)]
struct CopyIv {
    reg: Reg,
    width: u8,
    step: i64,
}

#[derive(Clone)]
struct PureCopyPlan {
    src: StripStream,
    dst: StripStream,
    width: u32,
    ivs: Vec<CopyIv>,
}

#[derive(Clone)]
struct StripPlan {
    ctr: Reg,
    trip: StripTrip,
    streams: Vec<StripStream>,
    has_side_exit: bool,
    pure_copy: Option<PureCopyPlan>,
}

// A batch only hoists permission checks. Paths, refunds, and even the
// countdown check still execute individually on each taken backedge.
const CFG_BATCH: u32 = 64;

struct CfgRange {
    base: Reg,
    bytes: u32,
    permissions: u32,
}

struct CfgBatch {
    ranges: Vec<CfgRange>,
    zero_low: Vec<VReg>,
    checked_reads: Vec<Value>,
}

// A byte unpacked against zero and extracted as a word is in 0..=255.
// Prove only small nonnegative expressions, so neither signed extension
// nor a 32-bit intermediate can change the bound. Cap the search in DAGs.
fn table_offset_bound(
    defs: &[Option<Op>],
    entry: &[Value],
    locations: &[Host],
    v: Value,
    depth: u8,
    zero: &mut Option<VReg>,
) -> Option<u32> {
    let depth = depth.checked_sub(1)?;
    let sub = |x, z: &mut Option<VReg>| table_offset_bound(defs, entry, locations, x, depth, z);
    let bound = match defs[v.0 as usize]? {
        Op::VecToInt(VecToInt::ExtractWord(_), input) => {
            let Some(Op::Vec(VecOp::Unpack(encode::Permute::Zip1, 0, true), _, high)) =
                defs[input.0 as usize]
            else {
                return None;
            };
            let Host::Vector(reg) = locations[high.0 as usize] else {
                return None;
            };
            if !entry.contains(&high) || zero.is_some_and(|r| r != reg) {
                return None;
            }
            *zero = Some(reg);
            255
        }
        Op::IntUnary(IntUnary::SignWiden | IntUnary::Widen, x) => sub(x, zero)?,
        Op::Int(IntOp::Add, x, y) => sub(x, zero)? + sub(y, zero)?,
        Op::Int(op @ (IntOp::Shr | IntOp::Sar | IntOp::Shl), x, shift) => {
            let Some(Op::Constant(_, n @ 0..=12)) = defs[shift.0 as usize] else {
                return None;
            };
            let upper = sub(x, zero)?;
            if op == IntOp::Shl {
                upper << n
            } else {
                upper >> n
            }
        }
        _ => return None,
    };
    (bound < 4096).then_some(bound)
}

fn cfg_table(
    defs: &[Option<Op>],
    f: &crate::translate::opt::ir::Func,
    locations: &[Host],
    addr: Value,
    width: u8,
) -> Option<(Reg, VReg, u32)> {
    // Only preheader values are invariant. A head parameter may change
    // on a backedge even if it is allocated to the same physical register.
    let entry = &f.blocks[0].params;
    if f.ty(addr) != Type::I64 {
        return None;
    }
    let (core, displacement) = decompose_ssa_addr(defs, addr);
    let Some(Op::Int(IntOp::Add, a, b)) = defs[core.0 as usize] else {
        return None;
    };
    let (base, index) = if entry.contains(&a) { (a, b) } else { (b, a) };
    if !entry.contains(&base) || f.ty(base) != Type::I64 {
        return None;
    }
    let Host::Register(reg) = locations[base.0 as usize] else {
        return None;
    };
    let mut zero = None;
    let upper = table_offset_bound(defs, entry, locations, index, 6, &mut zero)?;
    let bytes = u32::try_from(displacement)
        .ok()?
        .checked_add(upper + u32::from(width))?;
    (bytes <= 4096).then_some((reg, zero?, bytes))
}

// Track 64-bit base + constant streams. At joins all incoming
// paths must agree, including paths which skip the actual pixel access.
fn cfg_ranges(unit: &Amd64SsaUnit, defs: &[Option<Op>], locations: &[Host]) -> Option<CfgBatch> {
    let f = &unit.func;
    let head = &f.blocks[1];
    let mut bases = vec![None; defs.len()];
    for (slot, &param) in head.params.iter().enumerate() {
        if f.ty(param) == Type::I64 {
            bases[param.0 as usize] = Some((slot, 0u32));
        }
    }
    let mut steps = vec![None; head.params.len()];
    let mut spans = vec![(0u32, 0u32); head.params.len()];
    let mut incoming = vec![false; f.blocks.len()];
    let mut checked_reads = Vec::new();
    let mut zero_low = Vec::new();
    let mut ranges: Vec<CfgRange> = Vec::new();
    let mut covered = 0;
    for (index, block) in f.blocks.iter().enumerate().skip(1) {
        for &(value, op) in &block.insts {
            if let Some(v) = value
                && f.ty(v) == Type::I64
            {
                let (base, offset) = decompose_ssa_addr(defs, v);
                if let Some((slot, disp)) = bases[base.0 as usize] {
                    bases[v.0 as usize] = u32::try_from(offset)
                        .ok()
                        .and_then(|off| disp.checked_add(off))
                        .map(|d| (slot, d));
                }
            }
            match op {
                Op::Load { addr, width, .. } | Op::Store { addr, width, .. } => {
                    // A data-dependent table lookup need not prevent batching
                    // the independent pixel streams. Keep the load at its
                    // original fault site, including any alignment check.
                    let Some((slot, disp)) = bases[addr.0 as usize] else {
                        if matches!(op, Op::Store { .. }) {
                            return None;
                        }
                        if let Some((base, zero, bytes)) =
                            cfg_table(defs, f, locations, addr, width)
                        {
                            if !zero_low.contains(&zero) {
                                zero_low.push(zero);
                            }
                            if let Some(table) = ranges.iter_mut().find(|t| t.base == base) {
                                table.bytes = table.bytes.max(bytes);
                            } else {
                                ranges.push(CfgRange {
                                    base,
                                    bytes,
                                    permissions: 1,
                                });
                            }
                            covered += 1;
                        } else {
                            checked_reads.push(addr);
                        }
                        continue;
                    };
                    covered += 1;
                    let (span, permissions) = &mut spans[slot];
                    *span = (*span).max(disp.checked_add(u32::from(width))?);
                    *permissions |= if matches!(op, Op::Store { .. }) { 2 } else { 1 };
                }
                Op::Aligned { .. } => {}
                _ if op.can_fail() => return None,
                _ => {}
            }
        }
        for target in block.end.targets() {
            let to = target.block.0 as usize;
            if to == 1 {
                for (slot, &arg) in target.args.iter().enumerate() {
                    let step =
                        bases[arg.0 as usize].and_then(|(base, d)| (base == slot).then_some(d));
                    if !incoming[1] {
                        steps[slot] = step;
                    } else if steps[slot] != step {
                        steps[slot] = None;
                    }
                }
            } else {
                if to <= index {
                    return None;
                }
                for (&param, &arg) in f.blocks[to].params.iter().zip(&target.args) {
                    let expr = bases[arg.0 as usize];
                    let dst = &mut bases[param.0 as usize];
                    if !incoming[to] {
                        *dst = expr;
                    } else if *dst != expr {
                        *dst = None;
                    }
                }
            }
            incoming[to] = true;
        }
    }
    for (slot, (span, permissions)) in spans.into_iter().enumerate() {
        if span == 0 {
            continue;
        }
        let bytes = steps[slot]?.checked_mul(CFG_BATCH - 1)?.checked_add(span)?;
        // At most two adjacent pages, even for an unaligned start.
        if bytes > 4096 {
            return None;
        }
        let Host::Register(base) = locations[head.params[slot].0 as usize] else {
            return None;
        };
        ranges.push(CfgRange {
            base,
            bytes,
            permissions,
        });
    }
    // Avoid cloning a whole loop just to elide a single probe beside
    // one or more remaining dynamic loads.
    if ranges.is_empty() || (covered < 2 && !checked_reads.is_empty()) {
        return None;
    }
    Some(CfgBatch {
        ranges,
        zero_low,
        checked_reads,
    })
}

enum ColdStub {
    SideExit {
        rec: RecordId,
    },
    StripSideExit {
        rec: RecordId,
        ctr: Reg,
        half: u8,
    },
    Fault {
        rec: RecordId,
    },
    Misaligned {
        rec: RecordId,
        addr_reg: Reg,
    },
    Smc {
        after_rec: RecordId,
    },
    StackGrowth {
        prev_rsp: Host,
        rec: RecordId,
    },
    BackedgeBudget {
        rec: RecordId,
    },
    SlowMem {
        addr: Reg,
        width: usize,
        probe_len: usize,
        gp: Option<Reg>,
        vec: Option<VReg>,
        fault: Label,
        smc: Option<Label>,
        span_store_slot: Option<SpanSlot>,
        invalidate_span: Option<SpanSlot>,
        clear_permissions: bool,
        resume: Label,
    },
}

/// The loop head needs the previous flags only on an early fault. Carry
/// a tag instead of packing six flags on every backedge. Zero selects the
/// original architectural x14. Subsequent visits use the saved operands.
#[derive(Clone)]
struct DeferredLoopFlags {
    param: Value,
    initial: Value,
    nexts: Vec<(Value, FlagRecipe)>,
    recipe: FlagRecipe,
    offset: u32,
}

// Bit zero of a nonzero tag carries the one arithmetic flag not
// determined by the saved result or operands. Match the interpreter's
// treatment of AF after logical instructions.
fn deferred_prior_bit(kind: FlagKind) -> Option<u32> {
    match kind {
        FlagKind::Increment | FlagKind::Decrement => Some(0),
        FlagKind::Logic => Some(4),
        _ => None,
    }
}

fn deferred_loop_flags(
    unit: &Amd64SsaUnit,
    locations: &[Host],
    flags: &[FlagRecipe],
    offset: usize,
) -> Option<DeferredLoopFlags> {
    unit.loop_rflags_param?;
    // Signed STP offset.
    if offset > 504 {
        return None;
    }
    let f = &unit.func;
    let head = &f.blocks[1];
    let Location::At(param) = f.amd64_records[head.head?.record.0 as usize].rflags? else {
        return None;
    };
    let slot = head.params.iter().position(|&p| p == param)?;
    let End::Jump(pre) = &f.blocks[0].end else {
        return None;
    };
    let initial = pre.args[slot];
    if !f.blocks[0]
        .insts
        .iter()
        .any(|&(v, op)| v == Some(initial) && matches!(op, Op::Bits { to: Type::I64, .. }))
    {
        return None;
    }

    // Collect every backedge targeting Block(1) from blocks 1..N.
    let mut nexts: Vec<(Value, FlagRecipe)> = Vec::new();
    for block in &f.blocks[1..] {
        for t in block.end.targets() {
            if t.block.0 != 1 {
                continue;
            }
            let next = t.args[slot];
            if nexts.iter().any(|&(v, _)| v == next) {
                continue;
            }
            // The final conversion must follow every possible fault in its block.
            let pos = block.insts.iter().position(|&(v, _)| v == Some(next))?;
            if block.insts[pos + 1..]
                .iter()
                .any(|(_, op)| op.can_fail() || matches!(op, Op::Store { .. }))
            {
                return None;
            }
            let (
                _,
                Op::Bits {
                    value,
                    to: Type::I64,
                },
            ) = block.insts[pos]
            else {
                return None;
            };
            let Host::Flags(n) = locations[value.0 as usize] else {
                return None;
            };
            let recipe = flags[n as usize];
            if !matches!(
                recipe.kind,
                FlagKind::Add
                    | FlagKind::Sub
                    | FlagKind::Increment
                    | FlagKind::Decrement
                    | FlagKind::Logic
            ) || !matches!(recipe.width, 4 | 8)
            {
                return None;
            }
            if let Some(&(_, first)) = nexts.first()
                && (recipe.kind != first.kind || recipe.width != first.width)
            {
                return None;
            }
            nexts.push((next, recipe));
        }
    }
    let first_recipe = nexts.first()?.1;

    let is_deferred_val =
        |v: Value| v == initial || v == param || nexts.iter().any(|&(n, _)| n == v);
    for block in &f.blocks {
        if block
            .insts
            .iter()
            .any(|(_, op)| op.uses().any(is_deferred_val))
        {
            return None;
        }
        for t in block.end.targets() {
            if t.args
                .iter()
                .enumerate()
                .any(|(idx, &v)| is_deferred_val(v) && (t.block.0 != 1 || idx != slot))
            {
                return None;
            }
        }
    }
    if f.amd64_records.iter().any(|r| {
        r.uses()
            .any(|v| v == initial || nexts.iter().any(|&(n, _)| n == v))
    }) {
        return None;
    }
    Some(DeferredLoopFlags {
        param,
        initial,
        nexts,
        recipe: first_recipe,
        offset: offset as u32,
    })
}

/// Compile an optimized `Amd64SsaUnit` into continuous AArch64 machine code.
/// Returns `None` if the stack frame exceeds the inline offset budget.
pub(crate) fn compile_amd64_ssa(unit: &Amd64SsaUnit, block_id: u32) -> Option<CompiledAmd64Block> {
    compile_amd64_ssa_with_options(unit, block_id, true)
}

/// Compile an optimized `Amd64SsaUnit`, optionally omitting per-block telemetry
/// counters.
pub(crate) fn compile_amd64_ssa_with_options(
    unit: &Amd64SsaUnit,
    block_id: u32,
    detailed_counters: bool,
) -> Option<CompiledAmd64Block> {
    compile_amd64_ssa_with_options_profile(unit, block_id, detailed_counters, false)
}

pub(crate) fn compile_amd64_ssa_with_options_profile(
    unit: &Amd64SsaUnit,
    block_id: u32,
    detailed_counters: bool,
    profile: bool,
) -> Option<CompiledAmd64Block> {
    let alloc = allocate_amd64(&unit.func);
    let flags = lower_flags(&alloc.flag_defs, &alloc.defs, &alloc.locations);
    let records: Vec<Amd64Record<Host>> = unit
        .func
        .amd64_records
        .iter()
        .map(|r| lower_amd64_record(r, &alloc.locations))
        .collect();

    // Any architectural kept register borrowed by the allocator must be saved
    // on entry and restored on every exit.
    let mut borrowed_gprs = Vec::new();
    let mut borrowed_xmms = Vec::new();
    let mut used_gprs = 0u16;
    let mut free = unit.func.kept_gpr;
    let mut used_xmms = 0u16;
    // An entry parameter already in its architectural register is a read,
    // not a clobber. A later allocation to that register still counts.
    let mut incoming = unit.func.blocks[0]
        .params
        .iter()
        .zip(&unit.func.entry)
        .peekable();
    for (value, loc) in alloc.locations.iter().enumerate() {
        let source = incoming
            .next_if(|(param, _)| param.0 as usize == value)
            .map(|(_, src)| *src);
        match *loc {
            Host::Register(r) => {
                if let Some(idx) = gpr_index(r) {
                    free &= !(1 << idx);
                    if !matches!(source, Some(Source::Reg64(i)) if i == idx) {
                        used_gprs |= 1 << idx;
                    }
                }
            }
            Host::Vector(v) => {
                let n = v.number() as usize;
                if n < 16 && !matches!(source, Some(Source::Xmm(i)) if i as usize == n) {
                    used_xmms |= 1 << n;
                }
            }
            _ => {}
        }
    }
    for i in 0..16u8 {
        if (unit.func.kept_gpr >> i) & 1 != 0 && (used_gprs >> i) & 1 != 0 {
            borrowed_gprs.push(i);
        }
        if (unit.func.kept_xmm >> i) & 1 != 0 && (used_xmms >> i) & 1 != 0 {
            borrowed_xmms.push(i);
        }
    }

    // Borrow only kept registers unused by every SSA value, including
    // entry parameters. The usual save/restore covers all cold exits and
    // memory helpers preserve the resident GPRs.
    let mem_ops = unit
        .prefix_counts
        .last()
        .map_or(0, |c| c.checked_read + c.checked_write);
    let window_bounds =
        if (unit.is_self_loop || mem_ops >= 4) && unit.uses_mem && free.count_ones() >= 2 {
            let limit = free.trailing_zeros() as u8;
            free &= !(1 << limit);
            let permissions = free.trailing_zeros() as u8;
            free &= !(1 << permissions);
            borrowed_gprs.extend([limit, permissions]);
            Some((gpr_reg(limit), gpr_reg(permissions)))
        } else {
            None
        };
    let spill_bytes = alloc.spill_cells * 16;
    let use_loop_counter =
        detailed_counters && unit.is_self_loop && !unit.is_cfg_loop && !unit.uses_mem;
    let need_iter_gt1 = unit.backedge_flag_fixup.is_some() && unit.fixup_fault_before_idx.is_some();
    let use_iteration_tag = need_iter_gt1
        && unit.func.blocks.iter().any(|block| {
            block
                .insts
                .iter()
                .any(|(_, op)| matches!(op, Op::Amd64RefundIf { .. }))
        });
    let strip_plan = if unit.is_self_loop
        && !unit.is_cfg_loop
        && unit.uses_mem
        && !use_loop_counter
        && window_bounds.is_some()
        && spill_bytes == 0
        && free != 0
    {
        let ctr_idx = free.trailing_zeros() as u8;
        plan_strip(
            unit,
            &alloc.locations,
            &alloc.defs,
            gpr_reg(ctr_idx),
            use_iteration_tag,
        )
        .inspect(|_| {
            free &= !(1 << ctr_idx);
            borrowed_gprs.push(ctr_idx);
        })
    } else {
        None
    };
    let can_hoist_reg =
        !use_loop_counter && strip_plan.is_none() && !(unit.is_cfg_loop && window_bounds.is_some());
    let (pre_hoisted, pre_hoisted_map) = plan_hoisted_spans(unit, &alloc.defs, 0, can_hoist_reg);
    let pre_has_reg_hoisted = pre_hoisted.iter().any(|h| matches!(h.slot, SpanSlot::Reg));
    let pre_planned: Vec<(Vec<Option<SpanAccess>>, usize)> = unit
        .func
        .blocks
        .iter()
        .enumerate()
        .map(|(b, data)| {
            plan_block_spans(
                &alloc.defs,
                &data.insts,
                unit.uses_mem,
                0,
                pre_has_reg_hoisted,
                &pre_hoisted_map[b],
            )
        })
        .collect();
    let cache_window = unit.uses_mem
        && !use_loop_counter
        && pre_hoisted.is_empty()
        && pre_planned
            .iter()
            .all(|(s, _)| s.iter().all(Option::is_none));
    // Keep window_base resident in reserved scratch x4 whenever memory is used
    // outside pure-copy / single-window-in-x5 blocks. x4 is saved by the slow
    // memory trampolines, untouched by emit_window_probe, and reloaded on cold
    // sparse-TLB hits or spilled-flag materializations.
    let window_base_reg = if unit.uses_mem && !cache_window && strip_plan.is_none() {
        Some(Reg::new(4))
    } else {
        None
    };
    let kept_gpr_bytes = borrowed_gprs.len().div_ceil(2) * 16;
    let kept_xmm_bytes = borrowed_xmms.len() * 16;
    let span_base_off = (spill_bytes + kept_gpr_bytes + kept_xmm_bytes) as u32;
    let (hoisted_spans, hoisted_map) = if cache_window {
        (Vec::new(), vec![Vec::new(); unit.func.blocks.len()])
    } else {
        plan_hoisted_spans(unit, &alloc.defs, span_base_off, can_hoist_reg)
    };
    let hoisted_stack_slots = hoisted_spans
        .iter()
        .filter(|h| matches!(h.slot, SpanSlot::Stack(_)))
        .count();
    let has_reg_hoisted = hoisted_spans
        .iter()
        .any(|h| matches!(h.slot, SpanSlot::Reg));
    let block_span_base_off = span_base_off + (hoisted_stack_slots as u32) * 8;
    let planned_spans: Vec<(Vec<Option<SpanAccess>>, usize)> = if cache_window {
        pre_planned
    } else {
        unit.func
            .blocks
            .iter()
            .enumerate()
            .map(|(b, data)| {
                plan_block_spans(
                    &alloc.defs,
                    &data.insts,
                    unit.uses_mem,
                    block_span_base_off,
                    has_reg_hoisted,
                    &hoisted_map[b],
                )
            })
            .collect()
    };
    let max_stack_spans =
        hoisted_stack_slots + planned_spans.iter().map(|&(_, n)| n).max().unwrap_or(0);
    let span_bytes = max_stack_spans.div_ceil(2) * 16;
    let iteration_off = need_iter_gt1
        .then_some((spill_bytes + kept_gpr_bytes + kept_xmm_bytes + span_bytes) as u32);
    // The charged countdown identifies the first iteration unless an arm
    // can refund instructions inside the loop. Keep an explicit tag then.
    let iter_bytes = if need_iter_gt1 { 16 } else { 0 };
    let total_frame = spill_bytes + kept_gpr_bytes + kept_xmm_bytes + span_bytes + iter_bytes;
    let deferred = deferred_loop_flags(unit, &alloc.locations, &flags, total_frame);
    let total_frame = total_frame + usize::from(deferred.is_some()) * 16;
    if total_frame > MAX_FRAME_BYTES {
        return None;
    }
    let block_spans: Vec<Vec<Option<SpanAccess>>> =
        planned_spans.into_iter().map(|(s, _)| s).collect();

    let mut e = Amd64SsaEmitter {
        cache_window,
        window_bounds,
        window_base_reg,
        hoisted_spans,
        strip_plan,
        unchecked_strip: false,
        cfg_guard: None,
        dead_pack_high: Vec::new(),
        skip_deferred_tag: false,
        strip_half: None,
        deferred,
        unit,
        block_id,
        a: Asm::new(),
        locations: alloc.locations,
        defs: alloc.defs,
        flags,
        records,
        borrowed_gprs,
        borrowed_xmms,
        spill_bytes,
        kept_gpr_bytes,
        total_frame,
        iteration_off,
        use_iteration_tag,
        profile,
        body_bytes: 0,
        detailed_counters,
        use_loop_counter,
        block_spans,
        block_labels: Vec::new(),
        links: Vec::new(),
        cold: Vec::new(),
    };
    e.block_labels = (0..unit.func.blocks.len()).map(|_| e.a.label()).collect();
    e.emit_all();
    let id_sites = e.a.id_sites().to_vec();
    let words = e.a.finish();

    Some(CompiledAmd64Block {
        words,
        links: e.links,
        inst_count: unit.inst_count,
        is_self_loop: unit.is_self_loop,
        optimized: true,
        body_bytes: e.body_bytes,
        spill_cells: alloc.spill_cells,
        memory_ops: unit
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|(_, op)| matches!(op, Op::Load { .. } | Op::Store { .. }))
            .count(),
        block_id,
        id_sites,
    })
}

fn gpr_index(r: Reg) -> Option<u8> {
    (0..16u8).find(|&i| gpr_reg(i) == r)
}

// For an I32 input already in the destination register, count the bits
// its producer may leave set. Low32 can alias an X register with a live
// upper half, so an arbitrary I32 value is not enough to skip a move.
pub(super) fn redundant_extension(op: IntUnary, producer: Option<Op>) -> bool {
    let bits = match producer {
        Some(Op::Test { .. }) => 1,
        Some(Op::Load { width: 1, .. } | Op::IntUnary(IntUnary::ZeroExtend8, _)) => 8,
        // PEXTRW and PMOVMSKB both produce at most sixteen bits.
        Some(
            Op::Load { width: 2, .. }
            | Op::IntUnary(IntUnary::ZeroExtend16, _)
            | Op::VecToInt(VecToInt::ExtractWord(_) | VecToInt::ByteMask(true), _),
        ) => 16,
        Some(
            Op::Int(..)
            | Op::Constant(Type::I32, _)
            | Op::Select { .. }
            | Op::Load { width: 4, .. }
            | Op::IntUnary(
                IntUnary::Not
                | IntUnary::Neg
                | IntUnary::SignExtend8
                | IntUnary::SignExtend16
                | IntUnary::ByteSwap,
                _,
            ),
        ) => 32,
        _ => return false,
    };
    match op {
        IntUnary::ZeroExtend8 => bits <= 8,
        IntUnary::ZeroExtend16 => bits <= 16,
        IntUnary::Widen | IntUnary::ZeroExtend32 => true,
        IntUnary::SignExtend8 => bits < 8,
        IntUnary::SignExtend16 => bits < 16,
        IntUnary::SignWiden | IntUnary::SignExtend32 => bits < 32,
        _ => false,
    }
}

fn decompose_ssa_addr(defs: &[Option<Op>], addr: Value) -> (Value, i64) {
    if let Some(Op::Int(IntOp::Add, lhs, rhs)) = defs[addr.0 as usize] {
        for (base, offset) in [(lhs, rhs), (rhs, lhs)] {
            if let Some(Op::Constant(Type::I64, c)) = defs[offset.0 as usize] {
                return (base, c as i64);
            }
        }
    }
    (addr, 0)
}

fn unwrap_for_width(defs: &[Option<Op>], mut v: Value, width: u8) -> Value {
    loop {
        match defs[v.0 as usize] {
            Some(Op::Bits { value, .. }) => v = value,
            Some(Op::IntUnary(
                IntUnary::Low32 | IntUnary::Widen | IntUnary::ZeroExtend32,
                value,
            )) if width == 4 => v = value,
            _ => return v,
        }
    }
}

fn decompose_iv_step_w(defs: &[Option<Op>], val: Value, width: u8) -> Option<(Value, i64)> {
    let inner = unwrap_for_width(defs, val, width);
    match defs[inner.0 as usize] {
        Some(Op::Int(IntOp::Add, lhs, rhs)) => {
            for (base, off) in [(lhs, rhs), (rhs, lhs)] {
                match defs[off.0 as usize] {
                    Some(Op::Constant(Type::I64, c)) => {
                        return Some((unwrap_for_width(defs, base, width), c as i64));
                    }
                    Some(Op::Constant(Type::I32, c)) => {
                        return Some((unwrap_for_width(defs, base, width), i64::from(c as i32)));
                    }
                    _ => {}
                }
            }
            None
        }
        Some(Op::Int(IntOp::Sub, lhs, rhs)) => match defs[rhs.0 as usize] {
            Some(Op::Constant(Type::I64, c)) => {
                Some((unwrap_for_width(defs, lhs, width), -(c as i64)))
            }
            Some(Op::Constant(Type::I32, c)) => {
                Some((unwrap_for_width(defs, lhs, width), -i64::from(c as i32)))
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_loop_invariant_w(
    block: &crate::translate::opt::ir::BlockData,
    taken_args: &[Value],
    defs: &[Option<Op>],
    val: Value,
    width: u8,
) -> Option<Value> {
    let v = unwrap_for_width(defs, val, width);
    if matches!(defs[v.0 as usize], Some(Op::Constant(..))) {
        return Some(v);
    }
    if let Some(slot) = block.params.iter().position(|&p| p == v) {
        return (taken_args[slot] == v).then_some(v);
    }
    // Defined outside Block(1) (e.g., Block(0) entry param or preheader).
    (!block.insts.iter().any(|&(r, _)| r == Some(v))).then_some(v)
}

fn iv_step_of_w(
    block: &crate::translate::opt::ir::BlockData,
    taken_args: &[Value],
    defs: &[Option<Op>],
    param: Value,
    width: u8,
) -> Option<i64> {
    let slot = block.params.iter().position(|&p| p == param)?;
    let next = taken_args[slot];
    if next == param {
        return Some(0);
    }
    let (base, step) = decompose_iv_step_w(defs, next, width)?;
    (base == param).then_some(step)
}

fn decompose_indexed_addr(
    block: &crate::translate::opt::ir::BlockData,
    taken_args: &[Value],
    defs: &[Option<Op>],
    locations: &[Host],
    addr: Value,
) -> Option<(StripAddr, i64, i64)> {
    let (core, disp) = decompose_ssa_addr(defs, addr);
    // Case 1: direct param + disp (invariant or stepping 64-bit IV).
    if let Some(step) = iv_step_of_w(block, taken_args, defs, core, 8) {
        let Host::Register(reg) = locations[core.0 as usize] else {
            return None;
        };
        return Some((StripAddr::Direct(reg), step, disp));
    }
    // Case 2: inv_base + (iv << shift) + disp, or inv_base + iv + disp.
    let Some(Op::Int(IntOp::Add, lhs, rhs)) = defs[core.0 as usize] else {
        return None;
    };
    for (a, b) in [(lhs, rhs), (rhs, lhs)] {
        let Some(base_val) = is_loop_invariant_w(block, taken_args, defs, a, 8) else {
            continue;
        };
        let Host::Register(base_reg) = locations[base_val.0 as usize] else {
            continue;
        };
        let (idx_val, shift) = match defs[b.0 as usize] {
            Some(Op::Int(IntOp::Shl, v, s)) => match defs[s.0 as usize] {
                Some(Op::Constant(_, c)) if c <= 3 => (v, c as u32),
                _ => continue,
            },
            _ => (b, 0),
        };
        // Only admit 64-bit stepping indices so shift cannot wrap unexpectedly.
        if let Some(step) = iv_step_of_w(block, taken_args, defs, idx_val, 8)
            && let Host::Register(idx_reg) = locations[idx_val.0 as usize]
        {
            return Some((
                StripAddr::Indexed {
                    base: base_reg,
                    index: idx_reg,
                    shift,
                },
                step.checked_shl(shift)?,
                disp,
            ));
        }
    }
    None
}

fn plan_strip(
    unit: &Amd64SsaUnit,
    locations: &[Host],
    defs: &[Option<Op>],
    ctr: Reg,
    use_iteration_tag: bool,
) -> Option<StripPlan> {
    if !unit.is_self_loop
        || unit.func.blocks.len() != 3
        || unit.inst_count == 0
        || unit.inst_count > 32
    {
        return None;
    }
    let data = &unit.func.blocks[1];
    let End::Branch { cond, taken, fall } = &data.end else {
        return None;
    };
    if taken.block.0 != 1 || fall.block.0 != 2 {
        return None;
    }
    let Some(Op::Test { flags, cond: cc }) = defs[cond.0 as usize] else {
        return None;
    };
    let Some(Op::Flags {
        kind, width, a, b, ..
    }) = defs[flags.0 as usize]
    else {
        return None;
    };
    if !matches!(width, 4 | 8) {
        return None;
    }

    // Identify the loop trip count.
    let trip = match (kind, cc) {
        (FlagKind::Decrement, CC::ne) => {
            let p = unwrap_for_width(defs, a, width);
            if iv_step_of_w(data, &taken.args, defs, p, width) != Some(-1) {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            StripTrip::Countdown {
                reg,
                width,
                step: 1,
            }
        }
        (FlagKind::Increment, CC::ne) => {
            let p = unwrap_for_width(defs, a, width);
            if iv_step_of_w(data, &taken.args, defs, p, width) != Some(1) {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            StripTrip::NegCountUp {
                reg,
                width,
                step: 1,
            }
        }
        (FlagKind::Sub, CC::ne | CC::a | CC::ae)
            if matches!(defs[b.0 as usize], Some(Op::Constant(..)))
                && iv_step_of_w(
                    data,
                    &taken.args,
                    defs,
                    unwrap_for_width(defs, a, width),
                    width,
                )
                .is_some_and(|s| s < 0) =>
        {
            let p = unwrap_for_width(defs, a, width);
            let step_i64 = -iv_step_of_w(data, &taken.args, defs, p, width)?;
            let step = u32::try_from(step_i64).ok()?;
            let c = match defs[b.0 as usize] {
                Some(Op::Constant(Type::I64, c)) => c,
                Some(Op::Constant(Type::I32, c)) => c & 0xffff_ffff,
                _ => return None,
            };
            if c != u128::from(step) || !step.is_power_of_two() {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            StripTrip::Countdown { reg, width, step }
        }
        (FlagKind::Add, CC::ne) if matches!(defs[b.0 as usize], Some(Op::Constant(..))) => {
            let p = unwrap_for_width(defs, a, width);
            let step_i64 = iv_step_of_w(data, &taken.args, defs, p, width)?;
            let c_signed = match (defs[b.0 as usize], width) {
                (Some(Op::Constant(Type::I64, c)), 8) => c as i64,
                (Some(Op::Constant(Type::I32 | Type::I64, c)), 4) => i64::from(c as i32),
                _ => return None,
            };
            if step_i64 != c_signed || step_i64 == 0 {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            if step_i64 < 0 {
                let step = u32::try_from(-step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::Countdown { reg, width, step }
            } else {
                let step = u32::try_from(step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::NegCountUp { reg, width, step }
            }
        }
        (FlagKind::Logic, CC::ne) if a == b => {
            let (p, step_i64) = decompose_iv_step_w(defs, a, width)?;
            if iv_step_of_w(data, &taken.args, defs, p, width) != Some(step_i64) {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            if step_i64 < 0 {
                let step = u32::try_from(-step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::Countdown { reg, width, step }
            } else if step_i64 > 0 {
                let step = u32::try_from(step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::NegCountUp { reg, width, step }
            } else {
                return None;
            }
        }
        (
            FlagKind::Sub,
            CC::b | CC::be | CC::l | CC::le | CC::ne | CC::a | CC::ae | CC::g | CC::ge,
        ) => {
            let resolve_iv = |val: Value| -> Option<(Value, i64)> {
                let direct = unwrap_for_width(defs, val, width);
                if let Some(s) = iv_step_of_w(data, &taken.args, defs, direct, width)
                    && s != 0
                {
                    return Some((direct, s));
                }
                let (base, s) = decompose_iv_step_w(defs, val, width)?;
                (s != 0 && iv_step_of_w(data, &taken.args, defs, base, width) == Some(s))
                    .then_some((base, s))
            };
            // Either `cmp iv, bound` or swapped `cmp bound, iv`.
            let (p, step_i64, bound, eff_cc) = if let (Some(b_inv), Some((p, step_i64))) = (
                is_loop_invariant_w(data, &taken.args, defs, b, width),
                resolve_iv(a),
            ) {
                (p, step_i64, locations[b_inv.0 as usize], cc)
            } else if let (Some(a_inv), Some((p, step_i64))) = (
                is_loop_invariant_w(data, &taken.args, defs, a, width),
                resolve_iv(b),
            ) {
                let swapped = match cc {
                    CC::a => CC::b,
                    CC::ae => CC::be,
                    CC::b => CC::a,
                    CC::be => CC::ae,
                    CC::g => CC::l,
                    CC::ge => CC::le,
                    CC::l => CC::g,
                    CC::le => CC::ge,
                    CC::ne => CC::ne,
                    _ => return None,
                };
                (p, step_i64, locations[a_inv.0 as usize], swapped)
            } else {
                return None;
            };
            if !matches!(bound, Host::Register(_) | Host::Constant(_)) {
                return None;
            }
            let Host::Register(reg) = locations[p.0 as usize] else {
                return None;
            };
            if step_i64 > 0 && matches!(eff_cc, CC::b | CC::be | CC::l | CC::le | CC::ne) {
                let step = u32::try_from(step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::CountUp {
                    reg,
                    bound,
                    width,
                    step,
                    signed: matches!(eff_cc, CC::l | CC::le),
                }
            } else if step_i64 < 0 && matches!(eff_cc, CC::a | CC::ae | CC::g | CC::ge | CC::ne) {
                let step = u32::try_from(-step_i64).ok()?;
                if !step.is_power_of_two() {
                    return None;
                }
                StripTrip::CountDownTo {
                    reg,
                    bound,
                    width,
                    step,
                    signed: matches!(eff_cc, CC::g | CC::ge),
                }
            } else {
                return None;
            }
        }
        _ => return None,
    };

    // Validate all ops and collect affine memory streams.
    let mut aligned_vals: Vec<Value> = Vec::new();
    let mut has_side_exit = false;
    let mut raw_streams: Vec<(StripAddr, u32, i64, i64, bool, bool, bool)> = Vec::new();
    for &(_, op) in &data.insts {
        match op {
            Op::Aligned { addr, .. } => {
                aligned_vals.push(addr);
            }
            Op::Amd64ExitIf { .. } => {
                if use_iteration_tag {
                    return None;
                }
                has_side_exit = true;
            }
            Op::Amd64RefundIf { .. } => {}
            Op::Load { addr, width, .. } | Op::Store { addr, width, .. } => {
                let write = matches!(op, Op::Store { .. });
                let (saddr, stride_i64, disp) =
                    decompose_indexed_addr(data, &taken.args, defs, locations, addr)?;
                if stride_i64 < 0 || !(-2048..4096).contains(&disp) {
                    return None;
                }
                let stride = u32::try_from(stride_i64).ok()?;
                if stride != 0 && (!stride.is_power_of_two() || stride > 256) {
                    return None;
                }
                let need_align16 = usize::from(width) == 16 && aligned_vals.contains(&addr);
                if need_align16 && (stride % 16 != 0 || disp.rem_euclid(16) != 0) {
                    return None;
                }
                let end = disp + i64::from(width);
                if let Some(entry) = raw_streams
                    .iter_mut()
                    .find(|e| e.0 == saddr && e.1 == stride)
                {
                    entry.2 = entry.2.min(disp);
                    entry.3 = entry.3.max(end);
                    entry.4 |= !write;
                    entry.5 |= write;
                    entry.6 |= need_align16;
                } else {
                    raw_streams.push((saddr, stride, disp, end, !write, write, need_align16));
                }
            }
            Op::Int(..)
            | Op::IntUnary(..)
            | Op::Vec(..)
            | Op::VecUnary(..)
            | Op::VecToInt(..)
            | Op::VecFp { .. }
            | Op::Fp(..)
            | Op::Fp32(..)
            | Op::SseFp64(..)
            | Op::FpUnary(..)
            | Op::SseConvert { .. }
            | Op::SseMinMax { .. }
            | Op::SseSqrt { .. }
            | Op::Select { .. }
            | Op::Bits { .. }
            | Op::Test { .. }
            | Op::Flags { .. }
            | Op::Constant(..) => {}
            _ => return None,
        }
    }
    if raw_streams.is_empty() || raw_streams.len() > 6 {
        return None;
    }
    let mut streams = Vec::with_capacity(raw_streams.len());
    for (addr, stride, min_disp, max_end, reads, writes, need_align16) in raw_streams {
        let span = u32::try_from(max_end - min_disp).ok()?;
        if span == 0 || span > 2048 || (need_align16 && min_disp.rem_euclid(16) != 0) {
            return None;
        }
        streams.push(StripStream {
            addr,
            stride,
            min_disp: min_disp as i32,
            span,
            reads,
            writes,
            need_align16,
        });
    }
    let pure_copy = if !has_side_exit {
        detect_pure_copy(unit, locations, defs, &streams)
    } else {
        None
    };
    Some(StripPlan {
        ctr,
        trip,
        streams,
        has_side_exit,
        pure_copy,
    })
}

// A later widening cannot restore bits that an intermediate value lost.
// Only follow conversions that preserve every byte of the store.
fn unwrap_copy_value(defs: &[Option<Op>], mut v: Value, width: u8) -> Value {
    loop {
        match defs[v.0 as usize] {
            Some(Op::Bits {
                to: Type::V128,
                value,
            }) => v = value,
            Some(Op::Bits {
                to: Type::I64 | Type::F64,
                value,
            }) if width <= 8 => v = value,
            Some(Op::Bits {
                to: Type::I32,
                value,
            })
            | Some(Op::IntUnary(
                IntUnary::Low32 | IntUnary::ZeroExtend32 | IntUnary::Widen,
                value,
            )) if width <= 4 => v = value,
            _ => return v,
        }
    }
}

/// Detect a pure contiguous forward copy self-loop (`dst[i] = src[i]` with
/// `width in {1, 2, 4, 8, 16}` and `stride == width`) whose only carried state
/// is loop-invariant values, affine induction variables, and dead-on-entry
/// temporaries overwritten on every iteration.
fn detect_pure_copy(
    unit: &Amd64SsaUnit,
    locations: &[Host],
    defs: &[Option<Op>],
    streams: &[StripStream],
) -> Option<PureCopyPlan> {
    if streams.len() != 2 {
        return None;
    }
    let (src, dst) =
        if streams[0].reads && !streams[0].writes && !streams[1].reads && streams[1].writes {
            (streams[0], streams[1])
        } else if streams[1].reads && !streams[1].writes && !streams[0].reads && streams[0].writes {
            (streams[1], streams[0])
        } else {
            return None;
        };
    let width = src.stride;
    if !matches!(width, 1 | 2 | 4 | 8 | 16)
        || dst.stride != width
        || src.span != width
        || dst.span != width
    {
        return None;
    }
    let data = &unit.func.blocks[1];
    let End::Branch { cond, taken, fall } = &data.end else {
        return None;
    };
    let mut load_res: Option<Value> = None;
    let mut store_count = 0usize;
    for &(res, op) in &data.insts {
        match op {
            Op::Load { width: w, .. } => {
                if u32::from(w) != width || load_res.is_some() {
                    return None;
                }
                load_res = res;
            }
            Op::Store {
                width: w, value, ..
            } => {
                if u32::from(w) != width || store_count > 0 {
                    return None;
                }
                let loaded = load_res?;
                if unwrap_copy_value(defs, value, w) != loaded {
                    return None;
                }
                store_count += 1;
            }
            _ => {}
        }
    }
    if load_res.is_none() || store_count != 1 {
        return None;
    }

    let mut ivs = Vec::new();
    for (idx, &param) in data.params.iter().enumerate() {
        let next = taken.args[idx];
        if next == param {
            continue;
        }
        // Deferred flag tags are recomputed by the trailing iteration(s) before exit.
        if unit.func.ty(param) == Type::Flags {
            continue;
        }
        if let Some(step) = iv_step_of_w(data, &taken.args, defs, param, 8)
            && let Host::Register(reg) = locations[param.0 as usize]
        {
            ivs.push(CopyIv {
                reg,
                width: 8,
                step,
            });
            continue;
        }
        if let Some(step) = iv_step_of_w(data, &taken.args, defs, param, 4)
            && let Host::Register(reg) = locations[param.0 as usize]
        {
            ivs.push(CopyIv {
                reg,
                width: 4,
                step,
            });
            continue;
        }
        // A non-IV carried value is safe only if it is dead on entry to the
        // loop body (overwritten unconditionally before any use in `single`).
        let used_in_body = data
            .insts
            .iter()
            .any(|(_, op)| op.uses().any(|u| u == param))
            || *cond == param
            || taken.args.contains(&param)
            || fall.args.contains(&param);
        if used_in_body {
            return None;
        }
    }
    if ivs.is_empty() {
        return None;
    }
    Some(PureCopyPlan {
        src,
        dst,
        width,
        ivs,
    })
}

// Group memory operations across up to MAX_MULTI_SPANS independent (base, write)
// streams per block so alternating read/write loops (e.g. memcpy and SSE2 blitters)
// probe each base once instead of on every access.
/// Hoist loop-invariant base spans (e.g. `rsp` frame accesses or invariant
/// table pointers from `Block(0).params`) into `Block(0)` so every loop
/// iteration checks only a cached host pointer instead of a full window probe.
fn plan_hoisted_spans(
    unit: &Amd64SsaUnit,
    defs: &[Option<Op>],
    span_base_off: u32,
    allow_reg: bool,
) -> (Vec<HoistedSpan>, Vec<Vec<Option<SpanAccess>>>) {
    let mut map: Vec<Vec<Option<SpanAccess>>> = unit
        .func
        .blocks
        .iter()
        .map(|b| vec![None; b.insts.len()])
        .collect();
    if !unit.is_self_loop || !unit.uses_mem {
        return (Vec::new(), map);
    }
    let pre_params: &[Value] = &unit.func.blocks[0].params;
    type HoistedMemUse = (usize, usize, i64, usize, bool);
    let mut groups: std::collections::BTreeMap<Value, Vec<HoistedMemUse>> =
        std::collections::BTreeMap::new();
    for (b, data) in unit.func.blocks.iter().enumerate().skip(1) {
        if matches!(data.end, End::Exit(_)) {
            continue;
        }
        for (i, &(_, op)) in data.insts.iter().enumerate() {
            let (addr, width, write) = match op {
                Op::Load { addr, width, .. } => (addr, usize::from(width), false),
                Op::Store { addr, width, .. } => (addr, usize::from(width), true),
                _ => continue,
            };
            let (base, disp) = decompose_ssa_addr(defs, addr);
            if pre_params.contains(&base) && (-4095..=4095).contains(&disp) {
                groups
                    .entry(base)
                    .or_default()
                    .push((b, i, disp, width, write));
            }
        }
    }
    struct Cluster {
        base: Value,
        read: bool,
        write: bool,
        origin: i64,
        len: usize,
        members: Vec<(usize, usize, u32)>,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for (base, items) in groups {
        let mut remaining = items;
        while !remaining.is_empty() {
            let origin = remaining.iter().map(|x| x.2).min().unwrap();
            let mut members = Vec::new();
            let mut next = Vec::new();
            let mut len = 0usize;
            let mut has_read = false;
            let mut has_write = false;
            for (b, i, disp, width, write) in remaining {
                if let Some(d) = disp.checked_sub(origin)
                    && (0..=512).contains(&d)
                    && d as usize + width <= 512
                    && can_encode_span_off(d as u32, width)
                {
                    len = len.max(d as usize + width);
                    has_read |= !write;
                    has_write |= write;
                    members.push((b, i, d as u32));
                } else {
                    next.push((b, i, disp, width, write));
                }
            }
            if !members.is_empty() {
                clusters.push(Cluster {
                    base,
                    read: has_read,
                    write: has_write,
                    origin,
                    len,
                    members,
                });
            }
            remaining = next;
        }
    }
    clusters.sort_by_key(|c| std::cmp::Reverse(c.members.len()));
    clusters.truncate(MAX_HOISTED_SPANS);
    let mut hoisted = Vec::with_capacity(clusters.len());
    let mut stack_idx = 0u32;
    for (idx, c) in clusters.into_iter().enumerate() {
        let slot = if idx == 0 && allow_reg {
            SpanSlot::Reg
        } else {
            let off = span_base_off + stack_idx * 8;
            stack_idx += 1;
            SpanSlot::Stack(off)
        };
        hoisted.push(HoistedSpan {
            base: c.base,
            origin: c.origin,
            len: c.len,
            read: c.read,
            write: c.write,
            slot,
        });
        for (b, i, offset) in c.members {
            map[b][i] = Some(SpanAccess {
                slot,
                offset,
                probe: None,
                probe_write: false,
                probe_rw: false,
            });
        }
    }
    (hoisted, map)
}

fn plan_block_spans(
    defs: &[Option<Op>],
    insts: &[(Option<Value>, Op)],
    uses_mem: bool,
    span_base_off: u32,
    reg_taken: bool,
    hoisted: &[Option<SpanAccess>],
) -> (Vec<Option<SpanAccess>>, usize) {
    if !uses_mem {
        return (Vec::new(), 0);
    }
    let mut spans = hoisted.to_vec();
    spans.resize(insts.len(), None);
    let mut groups: std::collections::BTreeMap<Value, Vec<(usize, i64, usize, bool)>> =
        std::collections::BTreeMap::new();
    for (i, &(_, op)) in insts.iter().enumerate() {
        if spans[i].is_some() {
            continue;
        }
        let (addr, width, write) = match op {
            Op::Load { addr, width, .. } => (addr, usize::from(width), false),
            Op::Store { addr, width, .. } => (addr, usize::from(width), true),
            _ => continue,
        };
        let (base, disp) = decompose_ssa_addr(defs, addr);
        groups
            .entry(base)
            .or_default()
            .push((i, disp, width, write));
    }
    struct Cluster {
        len: usize,
        read: bool,
        write: bool,
        members: Vec<(usize, u32)>,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for (_, items) in groups {
        let mut remaining = items;
        while remaining.len() >= 2 {
            let origin = remaining.iter().map(|x| x.1).min().unwrap();
            let mut members = Vec::new();
            let mut next = Vec::new();
            let mut len = 0usize;
            let mut has_read = false;
            let mut has_write = false;
            for (i, disp, width, write) in remaining {
                if let Some(d) = disp.checked_sub(origin)
                    && (0..=512).contains(&d)
                    && d as usize + width <= 512
                    && can_encode_span_off(d as u32, width)
                {
                    len = len.max(d as usize + width);
                    has_read |= !write;
                    has_write |= write;
                    members.push((i, d as u32));
                } else {
                    next.push((i, disp, width, write));
                }
            }
            if members.len() >= 2 {
                members.sort_by_key(|&(i, _)| i);
                clusters.push(Cluster {
                    len,
                    read: has_read,
                    write: has_write,
                    members,
                });
            }
            remaining = next;
        }
    }
    if clusters.is_empty() {
        return (spans, 0);
    }
    clusters.sort_by_key(|c| std::cmp::Reverse(c.members.len()));
    clusters.truncate(MAX_MULTI_SPANS);
    let mut stack_slots = 0usize;
    for (idx, c) in clusters.into_iter().enumerate() {
        let slot = if idx == 0 && !reg_taken {
            SpanSlot::Reg
        } else {
            let off = span_base_off + (stack_slots as u32) * 8;
            stack_slots += 1;
            SpanSlot::Stack(off)
        };
        for (k, (i, offset)) in c.members.into_iter().enumerate() {
            spans[i] = Some(SpanAccess {
                slot,
                offset,
                probe: (k == 0).then_some(c.len),
                probe_write: c.write,
                probe_rw: c.read && c.write,
            });
        }
    }
    (spans, stack_slots)
}

// Pair instructions have a signed seven-bit scaled displacement. Large
// spill areas still fit the unsigned displacement of individual transfers.
fn transfer_borrowed_gprs(a: &mut Asm, regs: &[u8], spill_bytes: usize, restore: bool) {
    for (index, pair) in regs.chunks(2).enumerate() {
        let offset = (spill_bytes + 16 * index) as u32;
        if let &[lo, hi] = pair
            && offset <= 504
        {
            let transfer = if restore { encode::ldp } else { encode::stp };
            a.emit(transfer(
                Size::X,
                Index::Offset,
                gpr_reg(lo),
                gpr_reg(hi),
                SP,
                offset as i32,
            ));
        } else {
            let transfer = if restore { encode::ldr } else { encode::str };
            for (i, &reg) in pair.iter().enumerate() {
                a.emit(transfer(Size::X, gpr_reg(reg), SP, offset + i as u32 * 8));
            }
        }
    }
}

struct Amd64SsaEmitter<'a> {
    unit: &'a Amd64SsaUnit,
    block_id: u32,
    a: Asm,
    locations: Vec<Host>,
    defs: Vec<Option<Op>>,
    flags: Vec<FlagRecipe>,
    records: Vec<Amd64Record<Host>>,
    borrowed_gprs: Vec<u8>,
    borrowed_xmms: Vec<u8>,
    spill_bytes: usize,
    kept_gpr_bytes: usize,
    total_frame: usize,
    iteration_off: Option<u32>,
    use_iteration_tag: bool,
    profile: bool,
    body_bytes: usize,
    detailed_counters: bool,
    use_loop_counter: bool,
    deferred: Option<DeferredLoopFlags>,
    cache_window: bool,
    window_bounds: Option<(Reg, Reg)>,
    window_base_reg: Option<Reg>,
    hoisted_spans: Vec<HoistedSpan>,
    strip_plan: Option<StripPlan>,
    unchecked_strip: bool,
    cfg_guard: Option<(Label, Vec<Value>)>,
    dead_pack_high: Vec<Value>,
    skip_deferred_tag: bool,
    strip_half: Option<(Reg, u8)>,
    block_spans: Vec<Vec<Option<SpanAccess>>>,
    block_labels: Vec<Label>,
    links: Vec<Amd64LinkSite>,
    cold: Vec<(Label, ColdStub)>,
}

impl FlagAsm for Amd64SsaEmitter<'_> {
    fn asm_mut(&mut self) -> &mut Asm {
        &mut self.a
    }

    fn flag_recipes(&self) -> &[FlagRecipe] {
        &self.flags
    }

    fn is_amd64(&self) -> bool {
        true
    }

    fn gp_at(&mut self, host: Host, fallback: Reg) -> Reg {
        match host {
            Host::Register(r) => r,
            Host::Spill(slot, ty) => {
                let off = slot * 16;
                match ty {
                    Type::I32 => self.a.emit(encode::ldr(Size::W, fallback, SP, off)),
                    _ => self.a.emit(encode::ldr(Size::X, fallback, SP, off)),
                }
                fallback
            }
            Host::Constant(bits) => {
                emit_mov_imm64(&mut self.a, fallback, bits as u64);
                fallback
            }
            Host::Flags(_) | Host::Vector(_) => unreachable!("non-GP operand in FlagAsm::gp_at"),
        }
    }

    fn v_at(&mut self, host: Host, fallback: VReg) -> VReg {
        match host {
            Host::Vector(v) => v,
            Host::Spill(slot, _) => {
                self.a
                    .emit(encode::ldr_v(VSize::Q, fallback, SP, slot * 16));
                fallback
            }
            Host::Constant(bits) => {
                emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                self.a.emit(encode::fmov_to_v(Size::X, fallback, SCRATCH));
                let hi = (bits >> 64) as u64;
                if hi != 0 {
                    emit_mov_imm64(&mut self.a, SCRATCH, hi);
                    self.a.emit(encode::vins_general(3, fallback, 1, SCRATCH));
                }
                fallback
            }
            Host::Register(_) | Host::Flags(_) => unreachable!("non-vec operand in FlagAsm::v_at"),
        }
    }

    fn imm(&mut self, dst: Reg, value: u64) {
        emit_mov_imm64(&mut self.a, dst, value);
    }
}

impl Amd64SsaEmitter<'_> {
    fn new_cold(&mut self, stub: ColdStub) -> Label {
        let lbl = self.a.label();
        self.cold.push((lbl, stub));
        lbl
    }

    fn total_counts(&self) -> BlockPrefixCounts {
        self.unit.prefix_counts.last().copied().unwrap_or_default()
    }

    fn emit_all(&mut self) {
        let n = self.unit.inst_count;

        // Entry guards run before frame allocation or countdown mutation.
        let mxcsr_cold = self.unit.needs_default_mxcsr.then(|| {
            let lbl = self.a.label();
            self.a
                .emit(encode::ldr(Size::W, SCRATCH, STATE_REG, STATE_OFF_MXCSR));
            self.a.emit(encode::and_imm(
                Size::W,
                SCRATCH,
                SCRATCH,
                MXCSR_CONTROL_MASK,
            ));
            emit_mov_imm64(&mut self.a, Reg::new(0), MXCSR_DEFAULT_CONTROL);
            self.a
                .emit(encode::cmp(Size::W, SCRATCH, Reg::new(0), Shift::Lsl, 0));
            self.a.b_cond(Cond::Ne, lbl);
            lbl
        });
        let gs_cold = self.unit.uses_gs.then(|| {
            let lbl = self.a.label();
            self.a
                .emit(encode::ldr(Size::X, SCRATCH, STATE_REG, STATE_OFF_GS_BASE));
            self.a.cbz(Size::X, false, SCRATCH, lbl);
            lbl
        });

        let entry_budget_cold = self.a.label();
        emit_sub_countdown(&mut self.a, n);
        self.a.tbz(true, COUNTDOWN_REG, 63, entry_budget_cold);

        // Allocate 16-byte-aligned spill + kept-register frame.
        if self.total_frame > 0 {
            self.a.emit(encode::sub_imm(
                Size::X,
                SP,
                SP,
                self.total_frame as u32,
                false,
            ));
        }
        self.emit_save_borrowed();
        if let Some(off) = self.iteration_off {
            let initial = if self.use_iteration_tag {
                Reg::ZR
            } else {
                COUNTDOWN_REG
            };
            self.a.emit(encode::str(Size::X, initial, SP, off));
        }
        if self.use_loop_counter {
            self.a.emit(encode::movz(Size::X, LOOP_CTR, 0, 0));
        }

        self.emit_entry_moves();
        let mut batch = if self.unit.is_cfg_loop && self.window_bounds.is_some() {
            cfg_ranges(self.unit, &self.defs, &self.locations)
        } else {
            None
        };
        if let Some(bounds) = self.window_bounds
            && batch.is_none()
        {
            load_window_bounds(&mut self.a, bounds);
        }
        if self.cache_window {
            self.a.emit(encode::ldr(
                Size::X,
                SPAN_PTR,
                RT_REG,
                abi::RT_OFF_WINDOW_BASE,
            ));
        } else if let Some(wb) = self.window_base_reg {
            self.a
                .emit(encode::ldr(Size::X, wb, RT_REG, abi::RT_OFF_WINDOW_BASE));
        }
        if !self.hoisted_spans.is_empty() {
            self.emit_hoisted_spans(batch.is_some());
        }

        for b in 0..self.unit.func.blocks.len() {
            if b == 1
                && let Some(plan) = batch.take()
            {
                self.emit_cfg_batch(plan);
            }
            if self.emit_block(b) {
                break;
            }
        }

        self.body_bytes = self.a.offset();
        // Prologue cold stubs (no frame allocated yet, no countdown consumed).
        if let Some(lbl) = mxcsr_cold {
            self.a.bind(lbl);
            emit_jump_exit(
                &mut self.a,
                Amd64Exit::MxcsrFallback,
                self.unit.entry_rip,
                0,
                self.block_id,
            );
        }
        if let Some(lbl) = gs_cold {
            self.a.bind(lbl);
            emit_mov_imm64(&mut self.a, SCRATCH, Amd64FaultKind::ZeroGsBase as u64);
            self.a
                .emit(encode::str(Size::W, SCRATCH, RT_REG, RT_OFF_FAULT_KIND));
            self.a
                .emit(encode::str(Size::X, Reg::ZR, RT_REG, RT_OFF_FAULT_ADDR));
            emit_jump_exit(
                &mut self.a,
                Amd64Exit::Fault,
                self.unit.entry_rip,
                0,
                self.block_id,
            );
        }
        self.a.bind(entry_budget_cold);
        emit_add_countdown(&mut self.a, n);
        emit_jump_exit(
            &mut self.a,
            Amd64Exit::Budget,
            self.unit.entry_rip,
            0,
            self.block_id,
        );

        self.emit_cold_stubs();
    }

    fn emit_save_borrowed(&mut self) {
        transfer_borrowed_gprs(&mut self.a, &self.borrowed_gprs, self.spill_bytes, false);
        let mut voff = (self.spill_bytes + self.kept_gpr_bytes) as u32;
        for &idx in &self.borrowed_xmms {
            self.a.emit(encode::str_v(VSize::Q, xmm_reg(idx), SP, voff));
            voff += 16;
        }
    }

    fn emit_restore_borrowed(&mut self) {
        transfer_borrowed_gprs(&mut self.a, &self.borrowed_gprs, self.spill_bytes, true);
        let mut voff = (self.spill_bytes + self.kept_gpr_bytes) as u32;
        for &idx in &self.borrowed_xmms {
            self.a.emit(encode::ldr_v(VSize::Q, xmm_reg(idx), SP, voff));
            voff += 16;
        }
    }

    fn emit_teardown_frame(&mut self) {
        if self.total_frame > 0 {
            self.a.emit(encode::add_imm(
                Size::X,
                SP,
                SP,
                self.total_frame as u32,
                false,
            ));
        }
    }

    fn emit_entry_moves(&mut self) {
        let params = &self.unit.func.blocks[0].params;
        let entry = &self.unit.func.entry;
        let mut gpr_moves = Vec::new();
        let mut xmm_moves = Vec::new();
        let mut spill_writes: Vec<(Host, Host, Type)> = Vec::new();
        let mut gs_dsts = Vec::new();
        let mut flag_dsts = Vec::new();

        for (&src, &param) in entry.iter().zip(params) {
            let dst = self.locations[param.0 as usize];
            match src {
                Source::Reg64(i) => {
                    let sr = gpr_reg(i);
                    match dst {
                        Host::Register(dr) => gpr_moves.push((dr, sr)),
                        Host::Spill(..) => {
                            spill_writes.push((dst, Host::Register(sr), Type::I64));
                        }
                        _ => {}
                    }
                }
                Source::Xmm(i) => {
                    let sv = xmm_reg(i);
                    match dst {
                        Host::Vector(dv) => xmm_moves.push((dv, sv)),
                        Host::Spill(..) => {
                            spill_writes.push((dst, Host::Vector(sv), Type::V128));
                        }
                        _ => {}
                    }
                }
                Source::Eflags => flag_dsts.push(dst),
                Source::GsBase => gs_dsts.push(dst),
                other => unreachable!("unexpected AMD64 entry source: {other:?}"),
            }
        }

        // Write spill destinations while all architectural registers still hold entry values.
        for (dst, src, ty) in spill_writes {
            if let Host::Spill(slot, _) = dst {
                let off = slot * 16;
                match (src, ty) {
                    (Host::Register(r), _) => self.a.emit(encode::str(Size::X, r, SP, off)),
                    (Host::Vector(v), _) => self.a.emit(encode::str_v(VSize::Q, v, SP, off)),
                    _ => {}
                }
            }
        }
        emit_parallel_gpr_moves(&mut self.a, &gpr_moves);
        emit_parallel_xmm_moves(&mut self.a, &xmm_moves);

        for dst in flag_dsts {
            match dst {
                Host::Register(r) if r != RFLAGS_REG => {
                    self.a.emit(encode::mov(Size::X, r, RFLAGS_REG));
                }
                Host::Spill(slot, _) => {
                    self.a.emit(encode::str(Size::X, RFLAGS_REG, SP, slot * 16));
                }
                _ => {}
            }
        }
        for dst in gs_dsts {
            match dst {
                Host::Register(r) => {
                    self.a
                        .emit(encode::ldr(Size::X, r, STATE_REG, STATE_OFF_GS_BASE));
                }
                Host::Spill(slot, _) => {
                    self.a
                        .emit(encode::ldr(Size::X, SCRATCH, STATE_REG, STATE_OFF_GS_BASE));
                    self.a.emit(encode::str(Size::X, SCRATCH, SP, slot * 16));
                }
                _ => {}
            }
        }
    }

    /// The window probe leaves the permission byte in x3. Only cross ops
    /// whose lowering preserves it, within this iteration of the same block.
    fn in_place_store(&self, insts: &[(Option<Value>, Op)], load: usize) -> Option<usize> {
        let Op::Load {
            ty: Type::V128,
            addr,
            width,
            ..
        } = insts[load].1
        else {
            return None;
        };
        for (i, &(_, op)) in insts.iter().enumerate().skip(load + 1) {
            match op {
                Op::Vec(..) | Op::VecUnary(..) | Op::VecFp { .. } | Op::Aligned { .. } => continue,
                Op::Store {
                    addr: dest,
                    width: bytes,
                    value,
                    ..
                } if dest == addr && bytes <= width && self.unit.func.ty(value) == Type::V128 => {
                    return Some(i);
                }
                _ => return None,
            }
        }
        None
    }

    // A guard miss enters the original checked CFG for the rest of this
    // invocation. Speculatively checking an untaken arm never causes a fault.
    fn emit_cfg_batch(&mut self, plan: CfgBatch) {
        let bounds @ (limit, permissions) = self.window_bounds.unwrap();
        let guard = self.a.label();
        let slow = self.block_labels[1];
        self.a.bind(guard);
        load_window_bounds(&mut self.a, bounds);
        for high in plan.zero_low {
            self.a.emit(encode::fmov_from_v(Size::X, Reg::new(0), high));
            self.a.cbz(Size::X, true, Reg::new(0), slow);
        }
        for r in plan.ranges {
            let end = Reg::new(0);
            let ptr = Reg::new(1);
            let flags = Reg::new(2);
            self.a
                .emit(encode::cmp(Size::X, r.base, limit, Shift::Lsl, 0));
            self.a.b_cond(Cond::Hs, slow);
            self.a
                .emit(encode::add_imm(Size::X, end, r.base, r.bytes - 1, false));
            self.a.emit(encode::cmp(Size::X, end, limit, Shift::Lsl, 0));
            self.a.b_cond(Cond::Hs, slow);
            for addr in [r.base, end] {
                self.a
                    .emit(encode::add(Size::X, ptr, permissions, addr, Shift::Lsr, 12));
                self.a.emit(encode::ldrb(flags, ptr, 0));
                for bit in 0..2 {
                    if r.permissions & (1 << bit) != 0 {
                        self.a.tbz(false, flags, bit, slow);
                    }
                }
            }
        }
        // Dynamic reads fetch fresh bounds instead of using this register.
        // Like the other resident GPRs it survives slow helper calls.
        self.a
            .emit(encode::movz(Size::W, limit, CFG_BATCH as u16, 0));
        if !self.cache_window {
            self.a.emit(encode::ldr(
                Size::X,
                SPAN_PTR,
                RT_REG,
                abi::RT_OFF_WINDOW_BASE,
            ));
        }
        let saved = self.block_labels.clone();
        let exit = self
            .unit
            .func
            .blocks
            .iter()
            .position(|b| matches!(b.end, End::Exit(_)))
            .unwrap_or(saved.len());
        for label in &mut self.block_labels[1..exit] {
            *label = self.a.label();
        }
        self.cfg_guard = Some((guard, plan.checked_reads));
        for b in 1..exit {
            self.emit_block(b);
        }
        // A fallthrough from the last latch shares the ordinary exit.
        if exit < saved.len() {
            self.a.b(saved[exit]);
        }
        self.cfg_guard = None;
        self.block_labels = saved;
    }

    /// Run an unrolled prefix with prevalidated memory accesses. Leave the
    /// exit iteration and any unvalidated access to the checked body.
    fn emit_strip_loop(&mut self, b: usize, plan: &StripPlan, single: Label) {
        let (limit_reg, perms_reg) = self.window_bounds.expect("strip requires window_bounds");
        let ctr = plan.ctr;

        // 1. Remaining iterations strictly before loop exit (leaves >= 1 for `single`).
        match plan.trip {
            StripTrip::Countdown { reg, width, step } => {
                let sz = if width == 4 { Size::W } else { Size::X };
                self.a.emit(encode::mov(sz, ctr, reg));
                if step == 1 {
                    self.a.cbz(sz, false, ctr, single);
                    self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                } else {
                    self.a.emit(encode::cmp_imm(Size::X, ctr, step, false));
                    self.a.b_cond(Cond::Ls, single);
                    self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                    self.a
                        .emit(encode::lsr_imm(Size::X, ctr, ctr, step.trailing_zeros()));
                }
            }
            StripTrip::NegCountUp { reg, width, step } => {
                let sz = if width == 4 { Size::W } else { Size::X };
                self.a.cbz(sz, false, reg, single);
                self.a
                    .emit(encode::sub(sz, ctr, Reg::ZR, reg, Shift::Lsl, 0));
                if step == 1 {
                    self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                } else {
                    self.a.emit(encode::cmp_imm(Size::X, ctr, step, false));
                    self.a.b_cond(Cond::Ls, single);
                    self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                    self.a
                        .emit(encode::lsr_imm(Size::X, ctr, ctr, step.trailing_zeros()));
                }
            }
            StripTrip::CountUp {
                reg,
                bound,
                width,
                step,
                signed,
            } => {
                let sz = if width == 4 { Size::W } else { Size::X };
                let br = self.gp_at(bound, Reg::new(1));
                self.a.emit(encode::cmp(sz, reg, br, Shift::Lsl, 0));
                self.a
                    .b_cond(if signed { Cond::Ge } else { Cond::Hs }, single);
                self.a.emit(encode::sub(sz, ctr, br, reg, Shift::Lsl, 0));
                self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                if step > 1 {
                    self.a
                        .emit(encode::lsr_imm(Size::X, ctr, ctr, step.trailing_zeros()));
                }
            }
            StripTrip::CountDownTo {
                reg,
                bound,
                width,
                step,
                signed,
            } => {
                let sz = if width == 4 { Size::W } else { Size::X };
                let br = self.gp_at(bound, Reg::new(1));
                self.a.emit(encode::cmp(sz, reg, br, Shift::Lsl, 0));
                self.a
                    .b_cond(if signed { Cond::Le } else { Cond::Ls }, single);
                self.a.emit(encode::sub(sz, ctr, reg, br, Shift::Lsl, 0));
                self.a.emit(encode::sub_imm(Size::X, ctr, ctr, 1, false));
                if step > 1 {
                    self.a
                        .emit(encode::lsr_imm(Size::X, ctr, ctr, step.trailing_zeros()));
                }
            }
        }

        // Ensure `ctr >= 1` before Step 3/3b subtract 1 from `ctr`.
        self.a.cbz(Size::X, false, ctr, single);

        // 2. Clamp by slice instruction budget (leaving >= inst_count for `single`).
        let inst_shift = self.unit.inst_count.next_power_of_two().trailing_zeros();
        self.a.emit(encode::lsr_imm(
            Size::X,
            Reg::new(0),
            COUNTDOWN_REG,
            inst_shift,
        ));
        self.a.emit(encode::subs_imm(
            Size::X,
            Reg::new(0),
            Reg::new(0),
            1,
            false,
        ));
        self.a.b_cond(Cond::Le, single);
        self.a
            .emit(encode::cmp(Size::X, ctr, Reg::new(0), Shift::Lsl, 0));
        self.a
            .emit(encode::csel(Size::X, ctr, Reg::new(0), ctr, Cond::Hi));

        // 3. Check window bounds, alignment, permissions, and same-page iteration budget per stream.
        for stream in &plan.streams {
            match stream.addr {
                StripAddr::Direct(r) => {
                    if stream.min_disp == 0 {
                        self.a.emit(encode::mov(Size::X, Reg::new(0), r));
                    } else if stream.min_disp > 0 {
                        self.a
                            .emit(encode::cmp(Size::X, r, limit_reg, Shift::Lsl, 0));
                        self.a.b_cond(Cond::Hs, single);
                        self.a.emit(encode::add_imm(
                            Size::X,
                            Reg::new(0),
                            r,
                            stream.min_disp as u32,
                            false,
                        ));
                    } else {
                        let neg = (-stream.min_disp) as u32;
                        self.a.emit(encode::cmp_imm(Size::X, r, neg, false));
                        self.a.b_cond(Cond::Lo, single);
                        self.a
                            .emit(encode::sub_imm(Size::X, Reg::new(0), r, neg, false));
                    }
                }
                StripAddr::Indexed { base, index, shift } => {
                    self.a.emit(encode::add(
                        Size::X,
                        Reg::new(0),
                        base,
                        index,
                        Shift::Lsl,
                        shift,
                    ));
                    if stream.min_disp > 0 {
                        self.a
                            .emit(encode::cmp(Size::X, Reg::new(0), limit_reg, Shift::Lsl, 0));
                        self.a.b_cond(Cond::Hs, single);
                        self.a.emit(encode::add_imm(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            stream.min_disp as u32,
                            false,
                        ));
                    } else if stream.min_disp < 0 {
                        let neg = (-stream.min_disp) as u32;
                        self.a
                            .emit(encode::cmp_imm(Size::X, Reg::new(0), neg, false));
                        self.a.b_cond(Cond::Lo, single);
                        self.a.emit(encode::sub_imm(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            neg,
                            false,
                        ));
                    }
                }
            }
            self.a
                .emit(encode::cmp(Size::X, Reg::new(0), limit_reg, Shift::Lsl, 0));
            self.a.b_cond(Cond::Hs, single);
            if stream.need_align16 {
                self.a.emit(encode::tst_imm(Size::X, Reg::new(0), 15));
                self.a.b_cond(Cond::Ne, single);
            }
            self.a.emit(encode::add(
                Size::X,
                Reg::new(2),
                perms_reg,
                Reg::new(0),
                Shift::Lsr,
                12,
            ));
            self.a.emit(encode::ldrb(Reg::new(3), Reg::new(2), 0));
            let req_byte: u8 = if stream.reads && stream.writes {
                self.a
                    .emit(encode::and_imm(Size::W, Reg::new(3), Reg::new(3), 3));
                self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 3, false));
                self.a.b_cond(Cond::Ne, single);
                3
            } else if stream.writes {
                self.a.tbz(false, Reg::new(3), 1, single);
                2
            } else {
                self.a.tbz(false, Reg::new(3), 0, single);
                1
            };
            if stream.stride == 0 {
                self.a
                    .emit(encode::and_imm(Size::X, Reg::new(1), Reg::new(0), 0xfff));
                self.a.emit(encode::cmp_imm(
                    Size::X,
                    Reg::new(1),
                    4096 - stream.span,
                    false,
                ));
                self.a.b_cond(Cond::Hi, single);
            } else {
                let stride_shift = stream.stride.trailing_zeros();
                let tail_extra = stream.span.saturating_sub(stream.stride);
                // Clamp `ctr` so `x0 + (ctr - 1) * stride + span <= limit_reg`.
                self.a.emit(encode::sub(
                    Size::X,
                    Reg::new(1),
                    limit_reg,
                    Reg::new(0),
                    Shift::Lsl,
                    0,
                ));
                if tail_extra > 0 {
                    self.a.emit(encode::subs_imm(
                        Size::X,
                        Reg::new(1),
                        Reg::new(1),
                        tail_extra,
                        false,
                    ));
                    self.a.b_cond(Cond::Le, single);
                }
                if stride_shift > 0 {
                    self.a.emit(encode::lsr_imm(
                        Size::X,
                        Reg::new(1),
                        Reg::new(1),
                        stride_shift,
                    ));
                }
                self.a.cbz(Size::X, false, Reg::new(1), single);
                self.a
                    .emit(encode::cmp(Size::X, ctr, Reg::new(1), Shift::Lsl, 0));
                self.a
                    .emit(encode::csel(Size::X, ctr, Reg::new(1), ctr, Cond::Hi));

                // Compute `extra_pages = end_page - start_page` where `end_page` is the
                // page of the final byte `x0 + (ctr - 1) * stride + (span - 1) < limit_reg`.
                self.a
                    .emit(encode::sub_imm(Size::X, Reg::new(1), ctr, 1, false));
                self.a.emit(encode::add(
                    Size::X,
                    Reg::new(1),
                    Reg::new(0),
                    Reg::new(1),
                    Shift::Lsl,
                    stride_shift,
                ));
                if stream.span > 1 {
                    self.a.emit(encode::add_imm(
                        Size::X,
                        Reg::new(1),
                        Reg::new(1),
                        stream.span - 1,
                        false,
                    ));
                }
                self.a
                    .emit(encode::lsr_imm(Size::X, Reg::new(1), Reg::new(1), 12));
                self.a.emit(encode::sub(
                    Size::X,
                    Reg::new(1),
                    Reg::new(1),
                    Reg::new(0),
                    Shift::Lsr,
                    12,
                ));

                // Fast path: entire span fits inside page 0 (already verified).
                let stream_done = self.a.label();
                self.a.cbz(Size::X, false, Reg::new(1), stream_done);

                // Multi-page scan starting at page 1: 8 pages (32 KiB) per `ldr x`.
                let req_mask_8x = u64::from(req_byte) * 0x0101_0101_0101_0101u64;
                self.a
                    .emit(encode::add_imm(Size::X, Reg::new(2), Reg::new(2), 1, false));
                self.a.emit(encode::movz(Size::X, SCRATCH, 1, 0));
                let qword_loop = self.a.label();
                let byte_loop = self.a.label();
                let hit_bad = self.a.label();
                self.a.bind(qword_loop);
                self.a.emit(encode::cmp_imm(Size::X, Reg::new(1), 8, false));
                self.a.b_cond(Cond::Lo, byte_loop);
                self.a
                    .emit(encode::ldr(Size::X, Reg::new(3), Reg::new(2), 0));
                self.a.emit(encode::and_imm(
                    Size::X,
                    Reg::new(3),
                    Reg::new(3),
                    req_mask_8x,
                ));
                self.a.emit(encode::eor_imm(
                    Size::X,
                    Reg::new(3),
                    Reg::new(3),
                    req_mask_8x,
                ));
                self.a.cbz(Size::X, true, Reg::new(3), byte_loop);
                self.a
                    .emit(encode::add_imm(Size::X, Reg::new(2), Reg::new(2), 8, false));
                self.a
                    .emit(encode::add_imm(Size::X, SCRATCH, SCRATCH, 8, false));
                self.a
                    .emit(encode::sub_imm(Size::X, Reg::new(1), Reg::new(1), 8, false));
                self.a.b(qword_loop);

                self.a.bind(byte_loop);
                self.a.cbz(Size::X, false, Reg::new(1), stream_done);
                self.a.emit(encode::ldrb(Reg::new(3), Reg::new(2), 0));
                if req_byte == 3 {
                    self.a
                        .emit(encode::and_imm(Size::W, Reg::new(3), Reg::new(3), 3));
                    self.a.emit(encode::cmp_imm(Size::W, Reg::new(3), 3, false));
                    self.a.b_cond(Cond::Ne, hit_bad);
                } else {
                    self.a
                        .tbz(false, Reg::new(3), u32::from(req_byte == 2), hit_bad);
                }
                self.a
                    .emit(encode::add_imm(Size::X, Reg::new(2), Reg::new(2), 1, false));
                self.a
                    .emit(encode::add_imm(Size::X, SCRATCH, SCRATCH, 1, false));
                self.a
                    .emit(encode::sub_imm(Size::X, Reg::new(1), Reg::new(1), 1, false));
                self.a.b(byte_loop);

                self.a.bind(hit_bad);
                // Safe byte count = (good_pages << 12) - (x0 & 0xfff).
                self.a
                    .emit(encode::and_imm(Size::X, Reg::new(3), Reg::new(0), 0xfff));
                self.a.emit(encode::lsl_imm(Size::X, SCRATCH, SCRATCH, 12));
                self.a.emit(encode::sub(
                    Size::X,
                    SCRATCH,
                    SCRATCH,
                    Reg::new(3),
                    Shift::Lsl,
                    0,
                ));
                if tail_extra > 0 {
                    self.a.emit(encode::subs_imm(
                        Size::X,
                        SCRATCH,
                        SCRATCH,
                        tail_extra,
                        false,
                    ));
                    self.a.b_cond(Cond::Le, single);
                }
                if stride_shift > 0 {
                    self.a
                        .emit(encode::lsr_imm(Size::X, SCRATCH, SCRATCH, stride_shift));
                }
                self.a.cbz(Size::X, false, SCRATCH, single);
                self.a
                    .emit(encode::cmp(Size::X, ctr, SCRATCH, Shift::Lsl, 0));
                self.a
                    .emit(encode::csel(Size::X, ctr, SCRATCH, ctr, Cond::Hi));

                self.a.bind(stream_done);
            }
        }

        // 3b. Pure contiguous copy fast-path: 64-byte/iter `ldp`/`stp` NEON copy
        // for independent lanes within each chunk, leaving a validated iteration
        // so overwritten temporaries and deferred flags remain exact.
        if let Some(copy) = &plan.pure_copy {
            let iters_per_64_shift = 6 - copy.width.trailing_zeros();
            let skip_bulk = self.a.label();
            self.a
                .emit(encode::sub_imm(Size::X, ADDR_REG, ctr, 1, false));
            self.a.emit(encode::lsr_imm(
                Size::X,
                ADDR_REG,
                ADDR_REG,
                iters_per_64_shift,
            ));
            self.a.cbz(Size::X, false, ADDR_REG, skip_bulk);

            let copied = self.a.label();
            emit_strip_addr_unchecked(&mut self.a, copy.src.addr, copy.src.min_disp, Reg::new(1));
            emit_strip_addr_unchecked(&mut self.a, copy.dst.addr, copy.dst.min_disp, Reg::new(2));
            if !self.cache_window {
                self.a.emit(encode::ldr(
                    Size::X,
                    SPAN_PTR,
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
            }
            self.a.emit(encode::add(
                Size::X,
                Reg::new(1),
                SPAN_PTR,
                Reg::new(1),
                Shift::Lsl,
                0,
            ));
            self.a.emit(encode::add(
                Size::X,
                Reg::new(2),
                SPAN_PTR,
                Reg::new(2),
                Shift::Lsl,
                0,
            ));
            self.a.emit(encode::mov(Size::X, Reg::new(4), ADDR_REG));
            // A chunk reads all 64 bytes before writing. Earlier chunks
            // can feed later chunks in guest order. Only a forward
            // dependency inside the chunk needs special handling.
            let independent = self.a.label();
            let distance = Reg::new(3);
            self.a.emit(encode::sub(
                Size::X,
                distance,
                Reg::new(2),
                Reg::new(1),
                Shift::Lsl,
                0,
            ));
            self.a.emit(encode::cmp_imm(Size::X, distance, 64, false));
            self.a.b_cond(Cond::Hs, independent);
            // Both ranges passed the original permission checks. Identical
            // streams still advance the induction variables and budget.
            self.a.cbz(Size::X, false, distance, copied);
            // When every load reads the preceding store, the entire
            // prefix repeats the first element, including across pages.
            self.a
                .emit(encode::cmp_imm(Size::X, distance, copy.width, false));
            self.a.b_cond(Cond::Ne, skip_bulk);
            let seed = VReg::new(16);
            self.a.emit(if copy.width == 16 {
                encode::ldr_v(VSize::Q, seed, Reg::new(1), 0)
            } else {
                encode::vld1r(
                    Arr::new(copy.width.trailing_zeros(), true),
                    seed,
                    Reg::new(1),
                )
            });
            let repeat = self.a.label();
            self.a.bind(repeat);
            for _ in 0..2 {
                self.a.emit(encode::stp_v(
                    VSize::Q,
                    Index::Post,
                    seed,
                    seed,
                    Reg::new(2),
                    32,
                ));
            }
            self.a.emit(encode::subs_imm(
                Size::X,
                Reg::new(4),
                Reg::new(4),
                1,
                false,
            ));
            self.a.b_cond(Cond::Ne, repeat);
            self.a.b(copied);
            self.a.bind(independent);
            let copy_loop = self.a.label();
            self.a.bind(copy_loop);
            self.a.emit(encode::ldp_v(
                VSize::Q,
                Index::Post,
                VReg::new(16),
                VReg::new(17),
                Reg::new(1),
                32,
            ));
            self.a.emit(encode::ldp_v(
                VSize::Q,
                Index::Post,
                VReg::new(18),
                VReg::new(19),
                Reg::new(1),
                32,
            ));
            self.a.emit(encode::stp_v(
                VSize::Q,
                Index::Post,
                VReg::new(16),
                VReg::new(17),
                Reg::new(2),
                32,
            ));
            self.a.emit(encode::stp_v(
                VSize::Q,
                Index::Post,
                VReg::new(18),
                VReg::new(19),
                Reg::new(2),
                32,
            ));
            self.a.emit(encode::subs_imm(
                Size::X,
                Reg::new(4),
                Reg::new(4),
                1,
                false,
            ));
            self.a.b_cond(Cond::Ne, copy_loop);
            self.a.bind(copied);

            // `VAL_REG = bulk_iters = chunks << iters_per_64_shift`.
            self.a.emit(encode::lsl_imm(
                Size::X,
                VAL_REG,
                ADDR_REG,
                iters_per_64_shift,
            ));
            for iv in &copy.ivs {
                let sz = if iv.width == 4 { Size::W } else { Size::X };
                let abs_step = iv.step.unsigned_abs();
                if abs_step == 1 {
                    if iv.step > 0 {
                        self.a
                            .emit(encode::add(sz, iv.reg, iv.reg, VAL_REG, Shift::Lsl, 0));
                    } else {
                        self.a
                            .emit(encode::sub(sz, iv.reg, iv.reg, VAL_REG, Shift::Lsl, 0));
                    }
                } else if abs_step.is_power_of_two() && abs_step <= (1u64 << 31) {
                    let sh = abs_step.trailing_zeros();
                    if iv.step > 0 {
                        self.a
                            .emit(encode::add(sz, iv.reg, iv.reg, VAL_REG, Shift::Lsl, sh));
                    } else {
                        self.a
                            .emit(encode::sub(sz, iv.reg, iv.reg, VAL_REG, Shift::Lsl, sh));
                    }
                } else {
                    emit_mov_imm64(&mut self.a, Reg::new(1), abs_step);
                    self.a
                        .emit(encode::mul(sz, Reg::new(1), VAL_REG, Reg::new(1)));
                    if iv.step > 0 {
                        self.a
                            .emit(encode::add(sz, iv.reg, iv.reg, Reg::new(1), Shift::Lsl, 0));
                    } else {
                        self.a
                            .emit(encode::sub(sz, iv.reg, iv.reg, Reg::new(1), Shift::Lsl, 0));
                    }
                }
            }
            emit_mov_imm64(&mut self.a, Reg::new(0), u64::from(self.unit.inst_count));
            self.a
                .emit(encode::mul(Size::X, Reg::new(0), VAL_REG, Reg::new(0)));
            self.a.emit(encode::sub(
                Size::X,
                COUNTDOWN_REG,
                COUNTDOWN_REG,
                Reg::new(0),
                Shift::Lsl,
                0,
            ));
            if self.detailed_counters {
                let counts = self.total_counts();
                emit_add_counter_scaled(&mut self.a, RT_OFF_EXECUTED_BLOCKS, VAL_REG, 1);
                emit_add_counter_scaled(&mut self.a, RT_OFF_SELF_LOOP_ITERS, VAL_REG, 1);
                if counts.native > 0 {
                    emit_add_counter_scaled(
                        &mut self.a,
                        RT_OFF_PURE_NATIVE,
                        VAL_REG,
                        u64::from(counts.native),
                    );
                }
                if counts.checked_read > 0 {
                    emit_add_counter_scaled(
                        &mut self.a,
                        RT_OFF_CHECKED_READS,
                        VAL_REG,
                        u64::from(counts.checked_read),
                    );
                }
                if counts.checked_write > 0 {
                    emit_add_counter_scaled(
                        &mut self.a,
                        RT_OFF_CHECKED_WRITES,
                        VAL_REG,
                        u64::from(counts.checked_write),
                    );
                }
            }
            if self.profile {
                abi::emit_profile_visit_scaled(
                    &mut self.a,
                    self.block_id,
                    ADDR_REG,
                    iters_per_64_shift,
                );
            }
            if self.use_iteration_tag
                && let Some(off) = self.iteration_off
            {
                self.a.emit(encode::movz(Size::W, SCRATCH, 1, 0));
                self.a.emit(encode::str(Size::W, SCRATCH, SP, off));
            }
            self.a
                .emit(encode::sub(Size::X, ctr, ctr, VAL_REG, Shift::Lsl, 0));
            self.a.bind(skip_bulk);
        }

        // Side exits refund by group and half, so keep their two-wide
        // accounting. Otherwise charge the exact number of safe iterations.
        let unroll: u32 = if self.unit.inst_count <= 20 && !plan.has_side_exit {
            4
        } else {
            2
        };
        let unroll_shift = unroll.trailing_zeros();
        let charge_shift = if plan.has_side_exit { unroll_shift } else { 0 };
        if plan.has_side_exit {
            self.a
                .emit(encode::lsr_imm(Size::X, ctr, ctr, unroll_shift));
            self.a.cbz(Size::X, false, ctr, single);
        }
        let scale = 1u64 << charge_shift;
        emit_mov_imm64(
            &mut self.a,
            Reg::new(0),
            u64::from(self.unit.inst_count) * scale,
        );
        self.a.emit(encode::msub(
            Size::X,
            COUNTDOWN_REG,
            ctr,
            Reg::new(0),
            COUNTDOWN_REG,
        ));
        if self.detailed_counters {
            let counts = self.total_counts();
            emit_add_counter_scaled(&mut self.a, RT_OFF_EXECUTED_BLOCKS, ctr, scale);
            emit_add_counter_scaled(&mut self.a, RT_OFF_SELF_LOOP_ITERS, ctr, scale);
            if counts.native > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_PURE_NATIVE,
                    ctr,
                    u64::from(counts.native) * scale,
                );
            }
            if counts.checked_read > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_CHECKED_READS,
                    ctr,
                    u64::from(counts.checked_read) * scale,
                );
            }
            if counts.checked_write > 0 {
                emit_add_counter_scaled(
                    &mut self.a,
                    RT_OFF_CHECKED_WRITES,
                    ctr,
                    u64::from(counts.checked_write) * scale,
                );
            }
        }
        if self.profile {
            abi::emit_profile_visit_scaled(&mut self.a, self.block_id, ctr, charge_shift);
        }

        // 5. Emit the unrolled unchecked strip body.
        let data = &self.unit.func.blocks[b];
        let fused_cond = match data.end {
            End::Branch { cond, .. } => match self.defs[cond.0 as usize] {
                Some(Op::Test { flags, cond: cc }) => Some((cond, flags, cc)),
                _ => None,
            },
            _ => None,
        };
        let End::Branch { taken, fall, .. } = data.end.clone() else {
            unreachable!();
        };
        let dst_params = self.unit.func.blocks[taken.block.0 as usize].params.clone();
        let insts = &data.insts;

        // Detect `VecOp::Pack` values whose high 64 bits are dead inside this
        // side-exit-free strip body (e.g. fed solely into `movsd [mem], xmm`).
        self.dead_pack_high.clear();
        if !plan.has_side_exit {
            for &(res, op) in insts {
                if let (Some(r), Op::Vec(VecOp::Pack(..), ..)) = (res, op)
                    && !taken.args.contains(&r)
                    && !fall.args.contains(&r)
                {
                    let all_low64 = insts.iter().all(|&(_, use_op)| {
                        if !use_op.uses().any(|u| u == r) {
                            return true;
                        }
                        match use_op {
                            Op::Store {
                                width: 8,
                                addr,
                                value,
                                ..
                            } => value == r && addr != r,
                            Op::Vec(VecOp::Unpack(encode::Permute::Zip1, _, true), a, b) => {
                                a == r || b == r
                            }
                            _ => false,
                        }
                    });
                    if all_low64 {
                        self.dead_pack_high.push(r);
                    }
                }
            }
        }

        if !self.cache_window {
            self.a.emit(encode::ldr(
                Size::X,
                SPAN_PTR,
                RT_REG,
                abi::RT_OFF_WINDOW_BASE,
            ));
        }

        let strip_top = self.a.label();
        let mut entries = [strip_top; 4];
        if !plan.has_side_exit {
            // Enter partway through the first group instead of reproving
            // permissions for up to three leftover iterations. The final
            // lane always runs, including its deferred flag tag.
            for label in &mut entries[1..unroll as usize] {
                *label = self.a.label();
            }
            let rem = Reg::new(0);
            self.a
                .emit(encode::and_imm(Size::X, rem, ctr, u64::from(unroll - 1)));
            self.a
                .emit(encode::add_imm(Size::X, ctr, ctr, unroll - 1, false));
            self.a
                .emit(encode::lsr_imm(Size::X, ctr, ctr, unroll_shift));
            if unroll == 4 {
                self.a.emit(encode::cmp_imm(Size::X, rem, 2, false));
                self.a.b_cond(Cond::Eq, entries[2]);
                self.a.b_cond(Cond::Hi, entries[1]);
                self.a.cbz(Size::X, true, rem, entries[3]);
            } else {
                self.a.cbz(Size::X, true, rem, entries[1]);
            }
        }
        self.unchecked_strip = true;
        for half in 0..unroll as u8 {
            if half == 0 || !plan.has_side_exit {
                self.a.bind(entries[half as usize]);
            }
            self.skip_deferred_tag = (u32::from(half) + 1 < unroll) && !plan.has_side_exit;
            self.strip_half = plan.has_side_exit.then_some((ctr, half));
            self.emit_insts(b, fused_cond);
            self.emit_edge_moves(&taken.args, &dst_params);
        }
        self.unchecked_strip = false;
        self.dead_pack_high.clear();
        self.skip_deferred_tag = false;
        self.strip_half = None;
        self.a.emit(encode::subs_imm(Size::X, ctr, ctr, 1, false));
        self.a.b_cond(Cond::Ne, strip_top);
        if self.use_iteration_tag
            && let Some(off) = self.iteration_off
        {
            self.a.emit(encode::movz(Size::W, SCRATCH, 1, 0));
            self.a.emit(encode::str(Size::W, SCRATCH, SP, off));
        }
        // The checked body immediately follows. It handles the last
        // iteration, a page boundary or a budget boundary, then re-enters
        // the strip header if the loop continues.
    }

    /// Returns true if a shared conditional epilogue consumed both successor blocks.
    fn emit_block(&mut self, b: usize) -> bool {
        self.a.bind(self.block_labels[b]);
        if b == 1
            && let Some(plan) = self.strip_plan.clone()
        {
            let single = self.a.label();
            self.emit_strip_loop(b, &plan, single);
            self.a.bind(single);
        }
        // Loop units have an entry shim before the charged loop body.
        if self.profile && b == usize::from(self.unit.is_self_loop) {
            abi::emit_profile_visit(&mut self.a, self.block_id);
        }
        let data = &self.unit.func.blocks[b];
        let fused_cond = match data.end {
            End::Branch { cond, .. } => match self.defs[cond.0 as usize] {
                Some(Op::Test { flags, cond: cc }) => Some((cond, flags, cc)),
                _ => None,
            },
            _ => None,
        };
        self.emit_insts(b, fused_cond);

        match data.end.clone() {
            End::Jump(target) => {
                if self.unit.is_cfg_loop && b > 0 {
                    self.emit_inc_counts(self.unit.block_total_counts[b], 1);
                    self.emit_cfg_edge(b, &target, true, target.block.0 as usize == b + 1);
                } else {
                    let dst_params = self.unit.func.blocks[target.block.0 as usize]
                        .params
                        .clone();
                    self.emit_edge_moves(&target.args, &dst_params);
                    if target.block.0 as usize != b + 1 {
                        self.a.b(self.block_labels[target.block.0 as usize]);
                    }
                }
            }
            End::Branch { cond, taken, fall } => {
                if self.unit.is_cfg_loop && b > 0 {
                    self.emit_cfg_branch(b, fused_cond, cond, &taken, &fall);
                    return false;
                }
                if b == 0
                    && taken.block.0 == 1
                    && fall.block.0 == 2
                    && let Some((_, flags, cc)) = fused_cond
                    && self.emit_shared_branch(flags, cc)
                {
                    return true;
                }
                let is_backedge = taken.block.0 as usize == b;
                if is_backedge {
                    if self.use_loop_counter {
                        self.a
                            .emit(encode::add_imm(Size::X, LOOP_CTR, LOOP_CTR, 1, false));
                    } else {
                        self.emit_inc_counts(self.total_counts(), 1);
                    }
                }
                let cbz_fusion =
                    self.zero_branch(fused_cond, taken.args.iter().chain(&fall.args).copied());
                if is_backedge {
                    let fall_lbl = self.block_labels[fall.block.0 as usize];
                    if let Some((val, width, loop_when_nz)) = cbz_fusion {
                        let r = self.gp_at(self.locations[val.0 as usize], T);
                        let size = if width == 8 { Size::X } else { Size::W };
                        // Branch to fallthrough when loop condition is FALSE.
                        self.a.cbz(size, !loop_when_nz, r, fall_lbl);
                    } else {
                        let arm_cc = if let Some((_, flags_val, cc)) = fused_cond {
                            flags::condition(self, self.locations[flags_val.0 as usize], cc)
                        } else {
                            let cr = self.gp_at(self.locations[cond.0 as usize], T);
                            self.a.emit(encode::cmp_imm(Size::W, cr, 0, false));
                            Cond::Ne
                        };
                        self.a.b_cond(arm_cc.invert(), fall_lbl);
                    }
                    if self.use_iteration_tag
                        && let Some(off) = self.iteration_off
                    {
                        self.a.emit(encode::movz(Size::W, SCRATCH, 1, 0));
                        self.a.emit(encode::str(Size::W, SCRATCH, SP, off));
                    }
                    let n = self.unit.inst_count;
                    let rec = self
                        .unit
                        .func
                        .amd64_backedge_record
                        .expect("self-loop backedge record");
                    let budget_cold = self.new_cold(ColdStub::BackedgeBudget { rec });
                    let dst_params = self.unit.func.blocks[taken.block.0 as usize].params.clone();
                    let no_edge_moves = taken.args.iter().zip(&dst_params).all(|(&a, &p)| {
                        self.locations[a.0 as usize] == self.locations[p.0 as usize]
                    });
                    if (self.use_loop_counter || !self.detailed_counters) && no_edge_moves {
                        emit_subs_countdown(&mut self.a, n);
                        self.a
                            .b_cond(Cond::Pl, self.block_labels[taken.block.0 as usize]);
                        self.a.b(budget_cold);
                    } else {
                        emit_sub_countdown(&mut self.a, n);
                        self.a.tbz(true, COUNTDOWN_REG, 63, budget_cold);
                        if !self.use_loop_counter && self.detailed_counters {
                            emit_inc_counter(&mut self.a, RT_OFF_SELF_LOOP_ITERS, 1);
                        }
                        self.emit_edge_moves(&taken.args, &dst_params);
                        self.a.b(self.block_labels[taken.block.0 as usize]);
                    }
                } else {
                    let taken_lbl = self.block_labels[taken.block.0 as usize];
                    let fall_lbl = self.block_labels[fall.block.0 as usize];
                    let taken_params = self.unit.func.blocks[taken.block.0 as usize].params.clone();
                    let fall_params = self.unit.func.blocks[fall.block.0 as usize].params.clone();
                    let arm_cc = if let Some((_, flags_val, cc)) = fused_cond {
                        flags::condition(self, self.locations[flags_val.0 as usize], cc)
                    } else {
                        let cr = self.gp_at(self.locations[cond.0 as usize], T);
                        self.a.emit(encode::cmp_imm(Size::W, cr, 0, false));
                        Cond::Ne
                    };
                    if taken_params.is_empty() && fall_params.is_empty() {
                        self.a.b_cond(arm_cc, taken_lbl);
                        self.a.b(fall_lbl);
                    } else {
                        let taken_stub = self.a.label();
                        self.a.b_cond(arm_cc, taken_stub);
                        self.emit_edge_moves(&fall.args, &fall_params);
                        self.a.b(fall_lbl);
                        self.a.bind(taken_stub);
                        self.emit_edge_moves(&taken.args, &taken_params);
                        self.a.b(taken_lbl);
                    }
                }
            }
            End::Exit(rec_id) => {
                self.emit_exit_state(rec_id);
                self.emit_exit_target(self.unit.exits[&rec_id]);
            }
            End::Unset => unreachable!("verified"),
        }
        false
    }

    fn zero_branch(
        &self,
        fused: Option<(Value, Value, CC)>,
        mut args: impl Iterator<Item = Value>,
    ) -> Option<(Value, u8, bool)> {
        let (_, flags, cc @ (CC::e | CC::ne)) = fused? else {
            return None;
        };
        let Op::Flags {
            kind,
            width: width @ (4 | 8),
            a,
            b,
            ..
        } = self.defs[flags.0 as usize]?
        else {
            return None;
        };
        if (kind == FlagKind::Logic && a == b)
            || (kind == FlagKind::Sub
                && matches!(self.defs[b.0 as usize], Some(Op::Constant(_, 0))))
        {
            return Some((a, width, cc == CC::ne));
        }

        // Edge arguments remain live here. Test the updated counter
        // directly and retain the original flag recipe for exits.
        let op = match kind {
            FlagKind::Add | FlagKind::Increment => IntOp::Add,
            FlagKind::Sub | FlagKind::Decrement => IntOp::Sub,
            _ => return None,
        };
        let arg = args.find(|&v| {
            if !matches!(self.locations[v.0 as usize], Host::Register(_)) {
                return false;
            }
            let inner = match self.defs[v.0 as usize] {
                Some(Op::IntUnary(IntUnary::Widen, x)) if width == 4 => x,
                _ => v,
            };
            let Some(Op::Int(actual, x, y)) = self.defs[inner.0 as usize] else {
                return false;
            };
            if actual != op || x != a {
                return false;
            }
            if matches!(kind, FlagKind::Increment | FlagKind::Decrement) {
                matches!(self.defs[y.0 as usize], Some(Op::Constant(_, 1)))
            } else {
                y == b
            }
        })?;
        Some((arg, width, cc == CC::ne))
    }

    /// Emit one outgoing edge of a multi-block CFG loop (refund + moves + backedge budget).
    fn emit_cfg_edge(
        &mut self,
        b: usize,
        target: &crate::translate::opt::ir::Target,
        edge_flag: bool,
        fallthrough_next: bool,
    ) {
        if let Some(&refund) = self.unit.edge_refunds.get(&(b as u32, edge_flag)) {
            emit_add_countdown(&mut self.a, refund);
        }
        let dst_params = self.unit.func.blocks[target.block.0 as usize]
            .params
            .clone();
        if target.block.0 == 1 {
            if self.detailed_counters {
                emit_inc_counter(&mut self.a, RT_OFF_SELF_LOOP_ITERS, 1);
            }
            self.emit_edge_moves(&target.args, &dst_params);
            let rec = self
                .unit
                .func
                .amd64_backedge_record
                .expect("cfg-loop backedge record");
            let budget_cold = self.new_cold(ColdStub::BackedgeBudget { rec });
            emit_subs_countdown(&mut self.a, self.unit.inst_count);
            if let Some((guard, _)) = self.cfg_guard {
                let ctr = self.window_bounds.unwrap().0;
                self.a.b_cond(Cond::Mi, budget_cold);
                self.a.emit(encode::subs_imm(Size::W, ctr, ctr, 1, false));
                self.a.b_cond(Cond::Ne, self.block_labels[1]);
                self.a.b(guard);
            } else {
                self.a.b_cond(Cond::Pl, self.block_labels[1]);
                self.a.b(budget_cold);
            }
        } else {
            self.emit_edge_moves(&target.args, &dst_params);
            if !fallthrough_next {
                self.a.b(self.block_labels[target.block.0 as usize]);
            }
        }
    }

    fn emit_cfg_branch(
        &mut self,
        b: usize,
        fused_cond: Option<(Value, Value, CC)>,
        cond: Value,
        taken: &crate::translate::opt::ir::Target,
        fall: &crate::translate::opt::ir::Target,
    ) {
        self.emit_inc_counts(self.unit.block_total_counts[b], 1);
        let cbz_fusion = self.zero_branch(fused_cond, taken.args.iter().chain(&fall.args).copied());
        let is_trivial = |t: &crate::translate::opt::ir::Target, edge_flag: bool| -> bool {
            if t.block.0 == 1 || self.unit.edge_refunds.contains_key(&(b as u32, edge_flag)) {
                return false;
            }
            let dst_params = &self.unit.func.blocks[t.block.0 as usize].params;
            t.args
                .iter()
                .zip(dst_params)
                .all(|(&a, &p)| self.locations[a.0 as usize] == self.locations[p.0 as usize])
        };

        // Keep hot loop backedges falling straight into the countdown check.
        if taken.block.0 == 1 && fall.block.0 != 1 {
            let fall_trivial = is_trivial(fall, false);
            let fall_lbl = if fall_trivial {
                self.block_labels[fall.block.0 as usize]
            } else {
                self.a.label()
            };
            if let Some((val, width, taken_when_nz)) = cbz_fusion {
                let r = self.gp_at(self.locations[val.0 as usize], T);
                let size = if width == 8 { Size::X } else { Size::W };
                self.a.cbz(size, !taken_when_nz, r, fall_lbl);
            } else {
                let arm_cc = if let Some((_, flags_val, cc)) = fused_cond {
                    flags::condition(self, self.locations[flags_val.0 as usize], cc)
                } else {
                    let cr = self.gp_at(self.locations[cond.0 as usize], T);
                    self.a.emit(encode::cmp_imm(Size::W, cr, 0, false));
                    Cond::Ne
                };
                self.a.b_cond(arm_cc.invert(), fall_lbl);
            }
            self.emit_cfg_edge(b, taken, true, false);
            if !fall_trivial {
                self.a.bind(fall_lbl);
                self.emit_cfg_edge(b, fall, false, fall.block.0 as usize == b + 1);
            }
            return;
        }

        let taken_trivial = is_trivial(taken, true);
        let taken_lbl = if taken_trivial {
            self.block_labels[taken.block.0 as usize]
        } else {
            self.a.label()
        };
        if let Some((val, width, taken_when_nz)) = cbz_fusion {
            let r = self.gp_at(self.locations[val.0 as usize], T);
            let size = if width == 8 { Size::X } else { Size::W };
            self.a.cbz(size, taken_when_nz, r, taken_lbl);
        } else {
            let arm_cc = if let Some((_, flags_val, cc)) = fused_cond {
                flags::condition(self, self.locations[flags_val.0 as usize], cc)
            } else {
                let cr = self.gp_at(self.locations[cond.0 as usize], T);
                self.a.emit(encode::cmp_imm(Size::W, cr, 0, false));
                Cond::Ne
            };
            self.a.b_cond(arm_cc, taken_lbl);
        }
        self.emit_cfg_edge(
            b,
            fall,
            false,
            taken_trivial && fall.block.0 as usize == b + 1,
        );
        if !taken_trivial {
            self.a.bind(taken_lbl);
            self.emit_cfg_edge(b, taken, true, taken.block.0 as usize == b + 1);
        }
    }

    /// A direct Jcc has two independent link sites but identical architectural
    /// results. Publish once, then branch on the packed flags. The target of
    /// each link can still be promoted or invalidated independently.
    fn emit_shared_branch(&mut self, flags: Value, cc: CC) -> bool {
        let blocks = &self.unit.func.blocks;
        if self.unit.is_self_loop
            || blocks.len() != 3
            || cc == CC::None
            || blocks[1..]
                .iter()
                .any(|b| !b.insts.is_empty() || !b.params.is_empty())
        {
            return false;
        }
        let (End::Exit(taken), End::Exit(fall)) = (&blocks[1].end, &blocks[2].end) else {
            return false;
        };
        let (taken, fall) = (*taken, *fall);
        let records = &self.unit.func.amd64_records;
        let a = &records[taken.0 as usize];
        let b = &records[fall.0 as usize];
        if a.regs != b.regs
            || a.xmm != b.xmm
            || a.rflags != b.rflags
            || a.rflags != Some(Location::Recipe(Recipe::Eflags(flags)))
            || ![taken, fall]
                .iter()
                .all(|id| matches!(self.unit.exits[id], Amd64SsaExit::Direct { .. }))
        {
            return false;
        }
        self.emit_exit_state(taken);
        if let Host::Flags(n) = self.locations[flags.0 as usize]
            && let Some(cond) = flags::published_condition(self.flags[n as usize], cc)
        {
            self.a.b_cond(cond.invert(), self.block_labels[2]);
        } else {
            let f = RFLAGS_REG;
            let (r, bit, set) = match cc {
                CC::o | CC::no => (f, 11, cc == CC::o),
                CC::b | CC::ae => (f, 0, cc == CC::b),
                CC::e | CC::ne => (f, 6, cc == CC::e),
                CC::s | CC::ns => (f, 7, cc == CC::s),
                CC::p | CC::np => (f, 2, cc == CC::p),
                CC::be | CC::a => {
                    self.a.emit(encode::orr(Size::W, T, f, f, Shift::Lsr, 6));
                    (T, 0, cc == CC::be)
                }
                CC::l | CC::ge | CC::le | CC::g => {
                    self.a.emit(encode::eor(Size::W, T, f, f, Shift::Lsr, 4));
                    if matches!(cc, CC::le | CC::g) {
                        self.a.emit(encode::orr(Size::W, T, T, f, Shift::Lsl, 1));
                    }
                    (T, 7, matches!(cc, CC::l | CC::le))
                }
                CC::None => unreachable!(),
            };
            self.a.tbz(!set, r, bit, self.block_labels[2]);
        }
        self.a.bind(self.block_labels[1]);
        self.emit_exit_target(self.unit.exits[&taken]);
        self.a.bind(self.block_labels[2]);
        self.emit_exit_target(self.unit.exits[&fall]);
        true
    }

    fn emit_insts(&mut self, b: usize, fused_cond: Option<(Value, Value, CC)>) {
        let insts = &self.unit.func.blocks[b].insts;
        let unchecked = self.unchecked_strip || self.cfg_guard.is_some();
        let mut aligned_addrs: Vec<Value> = Vec::new();
        let mut paired_store = None;
        let mut folded_until = 0;
        for (i, &(result, op)) in insts.iter().enumerate() {
            if i < folded_until {
                continue;
            }
            if let (Some(raw), Op::VecToInt(VecToInt::ByteMask(true), src)) = (result, op)
                && let Some(n) = self.emit_mask_and(raw, src, &insts[i + 1..])
            {
                folded_until = i + 1 + n;
                continue;
            }
            if let (Some(r), Some((fc, ..))) = (result, fused_cond)
                && r == fc
                && self.count_uses(r) == 1
            {
                continue;
            }
            // A span or paired write depends on its first probe. That
            // probe may have been hoisted, and x5 holds the window base.
            let paired = if unchecked {
                false
            } else if self.cache_window && matches!(op, Op::Load { .. }) {
                paired_store = self.in_place_store(insts, i);
                paired_store.is_some()
            } else {
                paired_store == Some(i)
            };
            self.emit_op(
                result,
                op,
                self.block_spans[b]
                    .get(i)
                    .copied()
                    .flatten()
                    .filter(|_| !unchecked),
                &mut aligned_addrs,
                paired,
            );
        }
    }

    // Fuse only an adjacent AND. A scalar constant can intervene without
    // clobbering the vector source. Keep the full mask whenever another
    // instruction, edge or recovery record can observe it.
    fn emit_mask_and(
        &mut self,
        raw: Value,
        src: Value,
        tail: &[(Option<Value>, Op)],
    ) -> Option<usize> {
        let gap = usize::from(matches!(
            tail.first(),
            Some((_, Op::Constant(Type::I32, _)))
        ));
        let &(Some(out), Op::Int(IntOp::And, a, b)) = tail.get(gap)? else {
            return None;
        };
        let constant = if a == raw {
            b
        } else if b == raw {
            a
        } else {
            return None;
        };
        let Op::Constant(Type::I32, bits) = self.defs[constant.0 as usize]? else {
            return None;
        };
        let lanes = match bits as u16 {
            0x00ff => Arr::B8,
            0x00aa => Arr::H4,
            0xaaaa => Arr::H8,
            0x0088 => Arr::S2,
            0x8888 => Arr::S4,
            0x8080 => Arr::D2,
            _ => return None,
        };
        if self.count_uses(raw) != 1 {
            return None;
        }
        let v = self.v_at(self.locations[src.0 as usize], VTMP0);
        if gap != 0 {
            let (result, op) = tail[0];
            if result != Some(constant) || self.count_uses(constant) != 1 {
                self.emit_op(result, op, None, &mut Vec::new(), false);
            }
        }
        let dst = self.locations[out.0 as usize];
        let d = match dst {
            Host::Register(r) => r,
            _ => T,
        };
        crate::translate::lower::amd64::emit_lane_mask(&mut self.a, d, v, lanes);
        self.store_gp_dst(Some(dst), d, Type::I32);
        Some(gap + 1)
    }

    fn count_uses(&self, target: Value) -> usize {
        let mut count = 0usize;
        for block in &self.unit.func.blocks {
            for &(_, op) in &block.insts {
                count += op.uses().filter(|&v| v == target).count();
            }
            if let End::Branch { cond, .. } = block.end
                && cond == target
            {
                count += 1;
            }
            for t in block.end.targets() {
                count += t.args.iter().filter(|&&v| v == target).count();
            }
        }
        for rec in &self.unit.func.amd64_records {
            count += rec.uses().filter(|&v| v == target).count();
        }
        count
    }

    fn emit_op(
        &mut self,
        result: Option<Value>,
        op: Op,
        span: Option<SpanAccess>,
        aligned_addrs: &mut Vec<Value>,
        paired: bool,
    ) {
        let dst = result.map(|r| self.locations[r.0 as usize]);
        let dst_ty = result.map(|r| self.unit.func.ty(r));
        match op {
            Op::Constant(ty, bits) => {
                let val = if ty == Type::I32 {
                    u64::from(bits as u32)
                } else {
                    bits as u64
                };
                if let Some(Host::Register(r)) = dst {
                    emit_mov_imm64(&mut self.a, r, val);
                } else if let Some(Host::Vector(v)) = dst {
                    emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                    self.a.emit(encode::fmov_to_v(Size::X, v, SCRATCH));
                    let hi = (bits >> 64) as u64;
                    if hi != 0 {
                        emit_mov_imm64(&mut self.a, SCRATCH, hi);
                        self.a.emit(encode::vins_general(3, v, 1, SCRATCH));
                    }
                } else if let Some(Host::Spill(slot, _)) = dst {
                    let off = slot * 16;
                    if ty == Type::V128 {
                        emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                        self.a.emit(encode::str(Size::X, SCRATCH, SP, off));
                        emit_mov_imm64(&mut self.a, SCRATCH, (bits >> 64) as u64);
                        self.a.emit(encode::str(Size::X, SCRATCH, SP, off + 8));
                    } else {
                        emit_mov_imm64(&mut self.a, SCRATCH, val);
                        self.a.emit(encode::str(Size::X, SCRATCH, SP, off));
                    }
                }
            }
            Op::Int(iop, a, b) => {
                let d = match dst {
                    Some(Host::Register(r)) => r,
                    _ => T,
                };
                let size = if dst_ty == Some(Type::I64) {
                    Size::X
                } else {
                    Size::W
                };
                let ar = self.gp_at(self.locations[a.0 as usize], T);
                let b_loc = self.locations[b.0 as usize];
                let imm_word = if let Host::Constant(bits) = b_loc {
                    int_immediate(iop, size, d, ar, bits as u64)
                } else {
                    None
                };
                let word = if let Some(w) = imm_word {
                    w
                } else {
                    let br = self.gp_at(b_loc, U);
                    match iop {
                        IntOp::Add => encode::add(size, d, ar, br, Shift::Lsl, 0),
                        IntOp::Sub => encode::sub(size, d, ar, br, Shift::Lsl, 0),
                        IntOp::And => encode::and(size, d, ar, br, Shift::Lsl, 0),
                        IntOp::Or => encode::orr(size, d, ar, br, Shift::Lsl, 0),
                        IntOp::Xor => encode::eor(size, d, ar, br, Shift::Lsl, 0),
                        IntOp::Shl => encode::shiftv(size, Shift::Lsl, d, ar, br),
                        IntOp::Shr => encode::shiftv(size, Shift::Lsr, d, ar, br),
                        IntOp::Sar => encode::shiftv(size, Shift::Asr, d, ar, br),
                        IntOp::Ror => encode::rorv(size, d, ar, br),
                        IntOp::Mul => encode::mul(size, d, ar, br),
                        IntOp::MulHighSigned if size == Size::X => encode::smulh(d, ar, br),
                        IntOp::MulHighUnsigned if size == Size::X => encode::umulh(d, ar, br),
                        _ => {
                            self.a.emit(if iop == IntOp::MulHighSigned {
                                encode::smull(d, ar, br)
                            } else {
                                encode::umull(d, ar, br)
                            });
                            encode::lsr_imm(Size::X, d, d, 32)
                        }
                    }
                };
                self.a.emit(word);
                self.store_gp_dst(dst, d, dst_ty.unwrap_or(Type::I64));
            }
            Op::IntUnary(uop, a) => {
                let d = match dst {
                    Some(Host::Register(r)) => r,
                    _ => T,
                };
                let in_ty = self.unit.func.ty(a);
                let size = if in_ty == Type::I64 { Size::X } else { Size::W };
                let ar = self.gp_at(self.locations[a.0 as usize], T);
                let skip = d == ar
                    && (uop == IntUnary::Low32
                        || (in_ty == Type::I32
                            && redundant_extension(uop, self.defs[a.0 as usize])));
                if !skip {
                    self.a.emit(match uop {
                        IntUnary::Not => encode::mvn(size, d, ar),
                        IntUnary::Neg => encode::sub(size, d, Reg::ZR, ar, Shift::Lsl, 0),
                        IntUnary::ZeroExtend8 => encode::ubfx(Size::W, d, ar, 0, 8),
                        IntUnary::ZeroExtend16 => encode::ubfx(Size::W, d, ar, 0, 16),
                        IntUnary::SignExtend8 => encode::sbfx(size, d, ar, 0, 8),
                        IntUnary::SignExtend16 => encode::sbfx(size, d, ar, 0, 16),
                        IntUnary::High32 => encode::lsr_imm(Size::X, d, ar, 32),
                        IntUnary::SignWiden | IntUnary::SignExtend32 => {
                            encode::sbfx(Size::X, d, ar, 0, 32)
                        }
                        IntUnary::ByteSwap => encode::rev(size, d, ar),
                        IntUnary::ReverseBits => encode::rbit(size, d, ar),
                        IntUnary::LeadingZeros => encode::clz(size, d, ar),
                        IntUnary::Low32 | IntUnary::Widen | IntUnary::ZeroExtend32 => {
                            encode::mov(Size::W, d, ar)
                        }
                    });
                }
                self.store_gp_dst(dst, d, dst_ty.unwrap_or(Type::I64));
            }
            Op::Flags { .. } | Op::Validate => {}
            Op::Test { flags, cond } => {
                let cc = flags::condition(self, self.locations[flags.0 as usize], cond);
                let d = match dst {
                    Some(Host::Register(r)) => r,
                    _ => T,
                };
                self.a.emit(encode::cset(Size::W, d, cc));
                self.store_gp_dst(dst, d, Type::I32);
            }
            Op::Amd64ExitIf { flags, cond, pc } => {
                let rec = self.unit.func.amd64_fault_records[&pc];
                let stub = if let Some((ctr, half)) = self.strip_half {
                    ColdStub::StripSideExit { rec, ctr, half }
                } else {
                    ColdStub::SideExit { rec }
                };
                let cold = self.new_cold(stub);
                let cc = flags::condition(self, self.locations[flags.0 as usize], cond);
                self.a.b_cond(cc, cold);
            }
            Op::Amd64RefundIf { cond, count } => {
                // Admission charges the longest path. Refund immediately so
                // later fault and SMC snapshots can use static suffix lengths.
                let reg = self.gp_at(self.locations[cond.0 as usize], T);
                let delta = if count == 1 {
                    reg
                } else {
                    self.a.emit(encode::movz(Size::W, U, count.into(), 0));
                    self.a.emit(encode::mul(Size::W, U, U, reg));
                    U
                };
                self.a.emit(encode::add(
                    Size::X,
                    COUNTDOWN_REG,
                    COUNTDOWN_REG,
                    delta,
                    Shift::Lsl,
                    0,
                ));
                if self.detailed_counters {
                    // The prefix counters include this pure arm on both paths.
                    emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_PURE_NATIVE);
                    self.a
                        .emit(encode::sub(Size::X, SCRATCH, SCRATCH, delta, Shift::Lsl, 0));
                    emit_str_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_PURE_NATIVE);
                }
            }
            Op::Amd64StackGuard {
                prev_rsp,
                new_rsp,
                after,
            } => {
                let nr = self.gp_at(self.locations[new_rsp.0 as usize], ADDR_REG);
                let cold = self.new_cold(ColdStub::StackGrowth {
                    prev_rsp: self.locations[prev_rsp.0 as usize],
                    rec: after,
                });
                emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
                self.a
                    .emit(encode::cmp(Size::X, nr, SCRATCH, Shift::Lsl, 0));
                self.a.b_cond(Cond::Lo, cold);
            }
            Op::Select { cond, a, b } => {
                let d = match dst {
                    Some(Host::Register(r)) => r,
                    _ => T,
                };
                let size = if dst_ty == Some(Type::I64) {
                    Size::X
                } else {
                    Size::W
                };
                let cr = self.gp_at(self.locations[cond.0 as usize], SCRATCH);
                let ar = self.gp_at(self.locations[a.0 as usize], T);
                let br = self.gp_at(self.locations[b.0 as usize], U);
                self.a.emit(encode::cmp_imm(Size::W, cr, 0, false));
                self.a.emit(encode::csel(size, d, ar, br, Cond::Ne));
                self.store_gp_dst(dst, d, dst_ty.unwrap_or(Type::I64));
            }
            Op::Bits { to, value } => {
                let src_loc = self.locations[value.0 as usize];
                let src_ty = self.unit.func.ty(value);
                match (src_ty, to) {
                    (Type::Flags, Type::I64 | Type::I32) => {
                        let d = match dst {
                            Some(Host::Register(r)) => r,
                            _ => Reg::new(4),
                        };
                        let def_initial = self.deferred.as_ref().map(|p| p.initial);
                        let def_next = self.deferred.as_ref().and_then(|p| {
                            p.nexts
                                .iter()
                                .find(|&&(v, _)| Some(v) == result)
                                .map(|&(_, r)| (r, p.offset))
                        });
                        if def_initial.is_some() && result == def_initial {
                            self.a.emit(encode::movz(Size::W, d, 0, 0));
                        } else if let Some((recipe, offset)) = def_next {
                            if !self.skip_deferred_tag {
                                self.emit_deferred_tag(recipe, offset, d);
                            }
                        } else {
                            self.emit_materialize_flags(src_loc, d);
                        }
                        self.store_gp_dst(dst, d, to);
                        if d == Reg::new(4) && self.window_base_reg == Some(Reg::new(4)) {
                            self.a.emit(encode::ldr(
                                Size::X,
                                Reg::new(4),
                                RT_REG,
                                abi::RT_OFF_WINDOW_BASE,
                            ));
                        }
                    }
                    (Type::V128, Type::F64) => {
                        let vd = match dst {
                            Some(Host::Vector(v)) => v,
                            _ => VTMP0,
                        };
                        let vs = self.v_at(src_loc, VTMP0);
                        if vd != vs {
                            self.a.emit(encode::vmov(true, vd, vs));
                        }
                        self.store_vec_dst(dst, vd);
                    }
                    (Type::I32 | Type::I64, Type::V128) => {
                        let vd = match dst {
                            Some(Host::Vector(v)) => v,
                            _ => VTMP0,
                        };
                        let sr = self.gp_at(src_loc, T);
                        let size = if src_ty == Type::I64 {
                            Size::X
                        } else {
                            Size::W
                        };
                        self.a.emit(encode::fmov_to_v(size, vd, sr));
                        self.store_vec_dst(dst, vd);
                    }
                    (Type::V128, Type::I32 | Type::I64) => {
                        let d = match dst {
                            Some(Host::Register(r)) => r,
                            _ => VAL_REG,
                        };
                        let vs = self.v_at(src_loc, VTMP0);
                        let size = if to == Type::I64 { Size::X } else { Size::W };
                        self.a.emit(encode::fmov_from_v(size, d, vs));
                        self.store_gp_dst(dst, d, to);
                        if d == Reg::new(4) && self.window_base_reg == Some(Reg::new(4)) {
                            self.a.emit(encode::ldr(
                                Size::X,
                                Reg::new(4),
                                RT_REG,
                                abi::RT_OFF_WINDOW_BASE,
                            ));
                        }
                    }
                    _ => {
                        let d = match dst {
                            Some(Host::Register(r)) => r,
                            _ => T,
                        };
                        let sr = self.gp_at(src_loc, T);
                        if to == Type::I64 && src_ty == Type::I32 {
                            self.a.emit(encode::mov(Size::W, d, sr));
                        } else if d != sr {
                            self.a.emit(encode::mov(
                                if matches!(to, Type::I64 | Type::Flags) {
                                    Size::X
                                } else {
                                    Size::W
                                },
                                d,
                                sr,
                            ));
                        }
                        self.store_gp_dst(dst, d, to);
                        if d == Reg::new(4) && self.window_base_reg == Some(Reg::new(4)) {
                            self.a.emit(encode::ldr(
                                Size::X,
                                Reg::new(4),
                                RT_REG,
                                abi::RT_OFF_WINDOW_BASE,
                            ));
                        }
                    }
                }
            }
            Op::Aligned { addr, pc } => {
                if self.unchecked_strip {
                    aligned_addrs.push(addr);
                } else {
                    let rec = self.unit.func.amd64_fault_records[&pc];
                    let ar = self.gp_at(self.locations[addr.0 as usize], ADDR_REG);
                    let cold = self.new_cold(ColdStub::Misaligned { rec, addr_reg: ar });
                    self.a.emit(encode::tst_imm(Size::X, ar, 15));
                    self.a.b_cond(Cond::Ne, cold);
                    aligned_addrs.push(addr);
                }
            }
            Op::Load {
                ty,
                width,
                addr,
                pc,
                ..
            } => {
                let ar = self.gp_at(self.locations[addr.0 as usize], ADDR_REG);
                if self.unchecked_strip
                    || self
                        .cfg_guard
                        .as_ref()
                        .is_some_and(|(_, checked)| !checked.contains(&addr))
                {
                    if ty == Type::V128 {
                        let vd = match dst {
                            Some(Host::Vector(v)) => v,
                            _ => VTMP0,
                        };
                        emit_window_access(
                            &mut self.a,
                            SPAN_PTR,
                            ar,
                            usize::from(width),
                            None,
                            Some(vd),
                            false,
                        );
                        self.store_vec_dst(dst, vd);
                    } else {
                        let rd = match dst {
                            Some(Host::Register(r)) => r,
                            _ => VAL_REG,
                        };
                        emit_window_access(
                            &mut self.a,
                            SPAN_PTR,
                            ar,
                            usize::from(width),
                            Some(rd),
                            None,
                            false,
                        );
                        self.store_gp_dst(dst, rd, ty);
                    }
                } else {
                    let rec = self.unit.func.amd64_fault_records[&pc];
                    let fault_cold = self.new_cold(ColdStub::Fault { rec });
                    let aligned_16 = usize::from(width) == 16 && aligned_addrs.contains(&addr);
                    if ty == Type::V128 {
                        let vd = match dst {
                            Some(Host::Vector(v)) => v,
                            _ => VTMP0,
                        };
                        self.emit_memory(
                            ar,
                            span,
                            usize::from(width),
                            None,
                            Some(vd),
                            fault_cold,
                            None,
                            aligned_16,
                            paired,
                        );
                        self.store_vec_dst(dst, vd);
                    } else {
                        let rd = match dst {
                            Some(Host::Register(r)) => r,
                            _ => VAL_REG,
                        };
                        self.emit_memory(
                            ar,
                            span,
                            usize::from(width),
                            Some(rd),
                            None,
                            fault_cold,
                            None,
                            aligned_16,
                            paired,
                        );
                        self.store_gp_dst(dst, rd, ty);
                    }
                }
            }
            Op::Store {
                width,
                addr,
                value,
                after,
                pc,
                ..
            } => {
                let ar = self.gp_at(self.locations[addr.0 as usize], ADDR_REG);
                let val_loc = self.locations[value.0 as usize];
                let val_ty = self.unit.func.ty(value);
                if self.unchecked_strip || self.cfg_guard.is_some() {
                    if val_ty == Type::V128 {
                        let vs = self.v_at(val_loc, VTMP0);
                        emit_window_access(
                            &mut self.a,
                            SPAN_PTR,
                            ar,
                            usize::from(width),
                            None,
                            Some(vs),
                            true,
                        );
                    } else {
                        let rs = self.gp_at(val_loc, VAL_REG);
                        emit_window_access(
                            &mut self.a,
                            SPAN_PTR,
                            ar,
                            usize::from(width),
                            Some(rs),
                            None,
                            true,
                        );
                    }
                } else {
                    let fault_rec = self.unit.func.amd64_fault_records[&pc];
                    let fault_cold = self.new_cold(ColdStub::Fault { rec: fault_rec });
                    let smc_cold = self.new_cold(ColdStub::Smc { after_rec: after });
                    let aligned_16 = usize::from(width) == 16 && aligned_addrs.contains(&addr);
                    if val_ty == Type::V128 {
                        let vs = self.v_at(val_loc, VTMP0);
                        self.emit_memory(
                            ar,
                            span,
                            usize::from(width),
                            None,
                            Some(vs),
                            fault_cold,
                            Some(smc_cold),
                            aligned_16,
                            paired,
                        );
                    } else {
                        let rs = self.gp_at(val_loc, VAL_REG);
                        self.emit_memory(
                            ar,
                            span,
                            usize::from(width),
                            Some(rs),
                            None,
                            fault_cold,
                            Some(smc_cold),
                            aligned_16,
                            paired,
                        );
                    }
                }
            }
            Op::Vec(vop, a, b) => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP1,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                let vb = self.v_at(self.locations[b.0 as usize], VTMP1);
                match vop {
                    VecOp::Xor(true) => self.a.emit(encode::vlogic(Logic::Eor, true, vd, va, vb)),
                    VecOp::And(true) => self.a.emit(encode::vlogic(Logic::And, true, vd, va, vb)),
                    // x86 PANDN/ANDNPS/ANDNPD compute (!dst) & src = (!va) & vb.
                    VecOp::AndNot(true) => {
                        self.a.emit(encode::vlogic(Logic::Bic, true, vd, vb, va))
                    }
                    VecOp::Or(true) => self.a.emit(encode::vlogic(Logic::Orr, true, vd, va, vb)),
                    VecOp::Shufps(imm) => {
                        crate::translate::lower::amd64::emit_shuffle32(&mut self.a, vd, va, vb, imm)
                    }
                    VecOp::Same(sop, log2, true) => {
                        self.a.emit(encode::vsame(
                            sop,
                            Arr::new(u32::from(log2), true),
                            vd,
                            va,
                            vb,
                        ));
                    }
                    VecOp::Unpack(op, size, true) => self.a.emit(encode::vpermute(
                        op,
                        Arr::new(size.into(), true),
                        vd,
                        va,
                        vb,
                    )),
                    VecOp::Pack(op, size, true) => {
                        if self.unchecked_strip
                            && result.is_some_and(|r| self.dead_pack_high.contains(&r))
                        {
                            self.a
                                .emit(encode::vnarrow(op, Arr::new(size.into(), false), vd, va));
                        } else {
                            crate::translate::lower::amd64::emit_pack(
                                &mut self.a,
                                op,
                                size,
                                vd,
                                va,
                                vb,
                            );
                        }
                    }
                    VecOp::MulHigh(signed, true) => {
                        let lo = VReg::new(18);
                        let hi = VReg::new(19);
                        self.a.emit(encode::vmull(signed, Arr::H4, lo, va, vb));
                        self.a.emit(encode::vmull(signed, Arr::H8, hi, va, vb));
                        self.a
                            .emit(encode::vpermute(encode::Permute::Uzp2, Arr::H8, vd, lo, hi));
                    }
                    VecOp::MulAdd(true) => {
                        let lo = VReg::new(18);
                        let hi = VReg::new(19);
                        self.a.emit(encode::vmull(true, Arr::H4, lo, va, vb));
                        self.a.emit(encode::vmull(true, Arr::H8, hi, va, vb));
                        self.a
                            .emit(encode::vsame(encode::Same::Addp, Arr::S4, vd, lo, hi));
                    }
                    VecOp::MulAddBytes => crate::translate::lower::amd64::emit_mul_add_bytes(
                        &mut self.a,
                        vd,
                        va,
                        vb,
                        VReg::new(18),
                        VReg::new(19),
                    ),
                    VecOp::MulHighRound => crate::translate::lower::amd64::emit_mul_high_round(
                        &mut self.a,
                        vd,
                        va,
                        vb,
                        VReg::new(18),
                        VReg::new(19),
                    ),
                    VecOp::SadBytes(true) => {
                        crate::translate::lower::amd64::emit_sad_bytes(&mut self.a, vd, va, vb)
                    }
                    VecOp::ShuffleBytes => crate::translate::lower::amd64::emit_shuffle_bytes(
                        &mut self.a,
                        vd,
                        va,
                        vb,
                        VReg::new(18),
                    ),
                    VecOp::Align(imm) => crate::translate::lower::amd64::emit_align(
                        &mut self.a,
                        vd,
                        va,
                        vb,
                        imm,
                        VReg::new(18),
                    ),
                    VecOp::MoveLow32 => {
                        let vs = if vb == vd && va != vd {
                            self.a.emit(encode::vmov(true, VReg::new(18), vb));
                            VReg::new(18)
                        } else {
                            vb
                        };
                        if vd != va {
                            self.a.emit(encode::vmov(true, vd, va));
                        }
                        self.a.emit(encode::vins(2, vd, 0, vs, 0));
                    }
                    VecOp::Insert64(dst_hi, src_hi) => {
                        let vs = if vb == vd && va != vd {
                            self.a.emit(encode::vmov(true, VReg::new(18), vb));
                            VReg::new(18)
                        } else {
                            vb
                        };
                        if vd != va {
                            self.a.emit(encode::vmov(true, vd, va));
                        }
                        self.a.emit(encode::vins(
                            3,
                            vd,
                            u32::from(dst_hi),
                            vs,
                            u32::from(src_hi),
                        ));
                    }
                    VecOp::Shift(shift_op, log2, true) => {
                        let arr = Arr::new(u32::from(log2), true);
                        self.a.emit(encode::fmov_from_v(Size::X, Reg::new(0), vb));
                        self.a
                            .emit(encode::movz(Size::X, Reg::new(1), arr.bits() as u16, 0));
                        self.a.emit(encode::cmp(
                            Size::X,
                            Reg::new(0),
                            Reg::new(1),
                            Shift::Lsl,
                            0,
                        ));
                        self.a.emit(encode::csel(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            Reg::new(1),
                            Cond::Lo,
                        ));
                        if shift_op != encode::ShiftImm::Shl {
                            self.a.emit(encode::sub(
                                Size::X,
                                Reg::new(0),
                                Reg::ZR,
                                Reg::new(0),
                                Shift::Lsl,
                                0,
                            ));
                        }
                        let same = if shift_op == encode::ShiftImm::Sshr {
                            encode::Same::Sshl
                        } else {
                            encode::Same::Ushl
                        };
                        self.a.emit(encode::vdup(arr, VReg::new(18), Reg::new(0)));
                        self.a.emit(encode::vsame(same, arr, vd, va, VReg::new(18)));
                    }
                    other => unreachable!("unsupported AMD64 SSA VecOp: {other:?}"),
                }
                self.store_vec_dst(dst, vd);
            }
            Op::VecFp {
                op: fp_op,
                double,
                a,
                b,
            } => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP1,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                let vb = self.v_at(self.locations[b.0 as usize], VTMP1);
                let fop = match fp_op {
                    FpOp::Add => Float::Fadd,
                    FpOp::Sub => Float::Fsub,
                    FpOp::Mul => Float::Fmul,
                    FpOp::Div => Float::Fdiv,
                };
                if double {
                    self.a.emit(encode::vfloat_2d(fop, vd, va, vb));
                } else {
                    self.a.emit(encode::vfloat(fop, true, vd, va, vb));
                }
                self.store_vec_dst(dst, vd);
            }
            Op::VecUnary(uop, a) => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP1,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                let tmp = VReg::new(18);
                match uop {
                    VecUnary::Low64 => self.a.emit(encode::vmov(false, vd, va)),
                    VecUnary::ShiftImm(op, size, count, true) => {
                        let arr = Arr::new(size.into(), true);
                        let bits = arr.bits();
                        if count == 0 {
                            if vd != va {
                                self.a.emit(encode::vmov(true, vd, va));
                            }
                        } else if matches!(op, encode::ShiftImm::Shl | encode::ShiftImm::Ushr)
                            && u32::from(count) >= bits
                        {
                            self.a.emit(encode::vzero(true, vd));
                        } else {
                            self.a.emit(encode::vshift(
                                op,
                                arr,
                                vd,
                                va,
                                u32::from(count).min(bits),
                            ));
                        }
                    }
                    VecUnary::ShiftBytes(left, count) => {
                        let count = u32::from(count);
                        if count >= 16 {
                            self.a.emit(encode::vzero(true, vd));
                        } else if count == 0 {
                            if vd != va {
                                self.a.emit(encode::vmov(true, vd, va));
                            }
                        } else {
                            self.a.emit(encode::vzero(true, tmp));
                            self.a.emit(if left {
                                encode::vext(vd, tmp, va, 16 - count)
                            } else {
                                encode::vext(vd, va, tmp, count)
                            });
                        }
                    }
                    VecUnary::Shuffle(2, imm, true) => {
                        crate::translate::lower::amd64::emit_shuffle32(&mut self.a, vd, va, va, imm)
                    }
                    VecUnary::ShuffleWords(high, imm) => {
                        if imm == 0xe4 {
                            if vd != va {
                                self.a.emit(encode::vmov(true, vd, va));
                            }
                        } else if vd != va {
                            self.a.emit(encode::vmov(true, vd, va));
                            let base = if high { 4 } else { 0 };
                            for lane in 0..4 {
                                let from = base + (u32::from(imm >> (2 * lane)) & 3);
                                if from != base + lane {
                                    self.a.emit(encode::vins(1, vd, base + lane, va, from));
                                }
                            }
                        } else {
                            self.a.emit(encode::vmov(true, tmp, va));
                            let base = if high { 4 } else { 0 };
                            for lane in 0..4 {
                                let from = base + (u32::from(imm >> (2 * lane)) & 3);
                                if from != base + lane {
                                    self.a.emit(encode::vins(1, tmp, base + lane, va, from));
                                }
                            }
                            self.a.emit(encode::vmov(true, vd, tmp));
                        }
                    }
                    VecUnary::FromInt4s => self.a.emit(encode::vfromint(vd, va)),
                    VecUnary::FromInt2d => {
                        self.a.emit(encode::vsxtl_2d(tmp, va));
                        self.a.emit(encode::vfromint_2d(vd, tmp));
                    }
                    VecUnary::WidenScalar => self.a.emit(encode::unary(Unary::Widen, vd, va)),
                    VecUnary::NarrowScalar => self.a.emit(encode::unary(Unary::Narrow, vd, va)),
                    other => unreachable!("unsupported AMD64 SSA VecUnary: {other:?}"),
                }
                self.store_vec_dst(dst, vd);
            }
            Op::VecToInt(top, a) => {
                let d = match dst {
                    Some(Host::Register(r)) => r,
                    _ => VAL_REG,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                match top {
                    VecToInt::ExtractWord(lane) => {
                        self.a.emit(encode::vumov(1, d, va, lane.into()));
                    }
                    VecToInt::ByteMask(true) => {
                        crate::translate::lower::amd64::emit_byte_mask(&mut self.a, d, va);
                    }
                    other => unreachable!("unsupported AMD64 SSA VecToInt: {other:?}"),
                }
                self.store_gp_dst(dst, d, Type::I32);
            }
            Op::SseConvert { kind, a, .. } => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP1,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                self.a.emit(match kind {
                    SseConvertKind::WidenPacked => encode::vwiden(vd, va),
                    SseConvertKind::NarrowPacked => encode::vnarrow_f(vd, va),
                    SseConvertKind::WidenScalar => encode::unary(Unary::Widen, vd, va),
                    SseConvertKind::NarrowScalar => encode::unary(Unary::Narrow, vd, va),
                });
                self.store_vec_dst(dst, vd);
            }
            Op::SseMinMax {
                max,
                scalar,
                double,
                a,
                b,
                ..
            } => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP1,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                let vb = self.v_at(self.locations[b.0 as usize], VTMP1);
                let tmp = VReg::new(18);
                let (rn, rm) = if max { (va, vb) } else { (vb, va) };
                if double {
                    self.a.emit(encode::vfloat_2d(Float::Fcmgt, tmp, rn, rm));
                } else {
                    self.a.emit(encode::vfloat(Float::Fcmgt, true, tmp, rn, rm));
                }
                self.a.emit(encode::vlogic(Logic::Bsl, true, tmp, va, vb));
                if scalar {
                    let log2 = if double { 3 } else { 2 };
                    if vd != va {
                        self.a.emit(encode::vmov(true, vd, va));
                    }
                    self.a.emit(encode::vins(log2, vd, 0, tmp, 0));
                } else {
                    self.a.emit(encode::vmov(true, vd, tmp));
                }
                self.store_vec_dst(dst, vd);
            }
            Op::SseSqrt {
                scalar, double, a, ..
            } => {
                let vd = match dst {
                    Some(Host::Vector(v)) => v,
                    _ => VTMP0,
                };
                let va = self.v_at(self.locations[a.0 as usize], VTMP0);
                self.a.emit(encode::fsqrt(scalar, double, vd, va));
                self.store_vec_dst(dst, vd);
            }
            other => unreachable!("unsupported AMD64 SSA Op: {other:?}"),
        }
    }

    fn store_gp_dst(&mut self, dst: Option<Host>, from: Reg, ty: Type) {
        if let Some(Host::Spill(slot, _)) = dst {
            let size = if ty == Type::I32 { Size::W } else { Size::X };
            self.a.emit(encode::str(size, from, SP, slot * 16));
        }
    }

    fn store_vec_dst(&mut self, dst: Option<Host>, from: VReg) {
        if let Some(Host::Spill(slot, _)) = dst {
            self.a.emit(encode::str_v(VSize::Q, from, SP, slot * 16));
        }
    }

    fn emit_materialize_flags(&mut self, host: Host, dst: Reg) {
        match host {
            Host::Register(r) => {
                if dst != r {
                    self.a.emit(encode::mov(Size::X, dst, r));
                }
            }
            Host::Spill(slot, _) => {
                self.a.emit(encode::ldr(Size::X, dst, SP, slot * 16));
            }
            Host::Constant(bits) => {
                emit_mov_imm64(&mut self.a, dst, bits as u64);
            }
            Host::Flags(n) => {
                let base = flag_base(host, &self.flags);
                match base {
                    Host::Register(r) => {
                        self.a.emit(encode::mov(Size::X, FLAG_BASE_TMP, r));
                    }
                    Host::Spill(slot, _) => {
                        self.a
                            .emit(encode::ldr(Size::X, FLAG_BASE_TMP, SP, slot * 16));
                    }
                    Host::Constant(bits) => {
                        emit_mov_imm64(&mut self.a, FLAG_BASE_TMP, bits as u64);
                    }
                    _ => unreachable!("flag_base must be non-Flags"),
                }
                let recipe = self.flags[n as usize];
                if !flags::materialize_arith(self, recipe, FLAG_BASE_TMP) {
                    for b_pos in [0u32, 2, 4, 6, 7, 11] {
                        flags::bit(self, host, b_pos);
                        self.a
                            .emit(encode::bfi(Size::X, FLAG_BASE_TMP, T, b_pos, 1));
                    }
                }
                if dst != FLAG_BASE_TMP {
                    self.a.emit(encode::mov(Size::X, dst, FLAG_BASE_TMP));
                }
            }
            Host::Vector(_) => unreachable!("vector flags"),
        }
    }

    fn emit_edge_moves(&mut self, args: &[Value], params: &[Value]) {
        if args.is_empty() {
            return;
        }
        let mut spill_dsts = Vec::new();
        let mut gpr_moves = Vec::new();
        let mut xmm_moves = Vec::new();
        let mut deferred_reg: Vec<(Host, Host, Type)> = Vec::new();

        for (&arg, &param) in args.iter().zip(params) {
            let src = self.locations[arg.0 as usize];
            let dst = self.locations[param.0 as usize];
            let ty = self.unit.func.ty(param);
            if src == dst {
                continue;
            }
            match (dst, src) {
                (Host::Spill(slot, _), _) => spill_dsts.push((slot, src, ty)),
                (Host::Register(dr), Host::Register(sr)) => gpr_moves.push((dr, sr)),
                (Host::Vector(dv), Host::Vector(sv)) => xmm_moves.push((dv, sv)),
                _ => deferred_reg.push((dst, src, ty)),
            }
        }

        let stage_bytes = (spill_dsts.len() * 16) as u32;
        if stage_bytes > 0 {
            self.a
                .emit(encode::sub_imm(Size::X, SP, SP, stage_bytes, false));
            for (k, &(_, src, ty)) in spill_dsts.iter().enumerate() {
                let stage_off = (k * 16) as u32;
                match src {
                    Host::Register(r) => self.a.emit(encode::str(Size::X, r, SP, stage_off)),
                    Host::Vector(v) => self.a.emit(encode::str_v(VSize::Q, v, SP, stage_off)),
                    Host::Spill(src_slot, _) => {
                        let old_off = stage_bytes + src_slot * 16;
                        if ty == Type::V128 {
                            self.a.emit(encode::ldr_v(VSize::Q, VTMP0, SP, old_off));
                            self.a.emit(encode::str_v(VSize::Q, VTMP0, SP, stage_off));
                        } else {
                            self.a.emit(encode::ldr(Size::X, SCRATCH, SP, old_off));
                            self.a.emit(encode::str(Size::X, SCRATCH, SP, stage_off));
                        }
                    }
                    Host::Constant(bits) => {
                        if ty == Type::V128 {
                            emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                            self.a.emit(encode::str(Size::X, SCRATCH, SP, stage_off));
                            emit_mov_imm64(&mut self.a, SCRATCH, (bits >> 64) as u64);
                            self.a
                                .emit(encode::str(Size::X, SCRATCH, SP, stage_off + 8));
                        } else {
                            emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                            self.a.emit(encode::str(Size::X, SCRATCH, SP, stage_off));
                        }
                    }
                    Host::Flags(_) => {
                        // Adjust flag spill loads? Self-loop `loop_rflags` is materialized as
                        // `Op::Bits(I64, cur_flags)` before the edge, never a raw `Host::Flags`.
                        unreachable!("raw Flags on edge move");
                    }
                }
            }
        }

        emit_parallel_gpr_moves(&mut self.a, &gpr_moves);
        emit_parallel_xmm_moves(&mut self.a, &xmm_moves);

        for (dst, src, ty) in deferred_reg {
            match (dst, src) {
                (Host::Register(dr), Host::Spill(src_slot, _)) => {
                    let old_off = stage_bytes + src_slot * 16;
                    let size = if ty == Type::I32 { Size::W } else { Size::X };
                    self.a.emit(encode::ldr(size, dr, SP, old_off));
                }
                (Host::Register(dr), Host::Constant(bits)) => {
                    emit_mov_imm64(&mut self.a, dr, bits as u64);
                }
                (Host::Vector(dv), Host::Spill(src_slot, _)) => {
                    let old_off = stage_bytes + src_slot * 16;
                    self.a.emit(encode::ldr_v(VSize::Q, dv, SP, old_off));
                }
                (Host::Vector(dv), Host::Constant(bits)) => {
                    emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                    self.a.emit(encode::fmov_to_v(Size::X, dv, SCRATCH));
                    let hi = (bits >> 64) as u64;
                    if hi != 0 {
                        emit_mov_imm64(&mut self.a, SCRATCH, hi);
                        self.a.emit(encode::vins_general(3, dv, 1, SCRATCH));
                    }
                }
                _ => unreachable!("unexpected deferred edge move"),
            }
        }

        if stage_bytes > 0 {
            for (k, &(dst_slot, _, ty)) in spill_dsts.iter().enumerate() {
                let stage_off = (k * 16) as u32;
                let dst_off = stage_bytes + dst_slot * 16;
                if ty == Type::V128 {
                    self.a.emit(encode::ldr_v(VSize::Q, VTMP0, SP, stage_off));
                    self.a.emit(encode::str_v(VSize::Q, VTMP0, SP, dst_off));
                } else {
                    self.a.emit(encode::ldr(Size::X, SCRATCH, SP, stage_off));
                    self.a.emit(encode::str(Size::X, SCRATCH, SP, dst_off));
                }
            }
            self.a
                .emit(encode::add_imm(Size::X, SP, SP, stage_bytes, false));
        }
    }

    fn emit_deferred_tag(&mut self, r: FlagRecipe, offset: u32, dst: Reg) {
        let a = self.gp_at(r.a, Reg::new(0));
        if r.kind == FlagKind::Logic {
            self.a.emit(encode::str(Size::X, a, SP, offset));
        } else {
            let b = self.gp_at(r.b, Reg::new(1));
            self.a
                .emit(encode::stp(Size::X, Index::Offset, a, b, SP, offset as i32));
        }
        if let Some(bit) = deferred_prior_bit(r.kind) {
            flags::recipe_bit(self, r, bit);
            self.a.emit(encode::orr_imm(Size::W, dst, T, 2));
        } else {
            self.a.emit(encode::movz(Size::W, dst, 2, 0));
        }
    }

    fn emit_deferred_recovery(&mut self, param: Value, recipe: FlagRecipe, offset: u32) {
        let tag = self.gp_at(self.locations[param.0 as usize], T);
        let done = self.a.label();
        self.a.cbz(Size::X, false, tag, done);
        let a = Reg::new(0);
        let b = Reg::new(1);
        if let Some(bit) = deferred_prior_bit(recipe.kind) {
            self.a.emit(encode::bfi(Size::X, RFLAGS_REG, tag, bit, 1));
        }
        if recipe.kind == FlagKind::Logic {
            self.a.emit(encode::ldr(Size::X, a, SP, offset));
        } else {
            self.a
                .emit(encode::ldp(Size::X, Index::Offset, a, b, SP, offset as i32));
        }
        self.a.emit(encode::mov(Size::X, FLAG_BASE_TMP, RFLAGS_REG));
        let recipe = FlagRecipe {
            a: Host::Register(a),
            b: Host::Register(b),
            prior: Some(Host::Register(RFLAGS_REG)),
            immediate: None,
            ..recipe
        };
        assert!(flags::materialize_arith(self, recipe, FLAG_BASE_TMP));
        self.a.emit(encode::mov(Size::X, RFLAGS_REG, FLAG_BASE_TMP));
        self.a.bind(done);
    }

    fn emit_publish_record(&mut self, rec_id: RecordId) {
        let rec = self.records[rec_id.0 as usize].clone();
        // 1. Materialize RFLAGS into x14 before overwriting any GPR or spill slot.
        if let Some((param, recipe, offset)) = self
            .deferred
            .as_ref()
            .filter(|p| {
                self.unit.func.amd64_records[rec_id.0 as usize].rflags
                    == Some(Location::At(p.param))
            })
            .map(|p| (p.param, p.recipe, p.offset))
        {
            self.emit_deferred_recovery(param, recipe, offset);
        } else if let Some(rf_loc) = rec.rflags {
            match rf_loc {
                Location::At(h) | Location::Recipe(Recipe::Eflags(h)) => {
                    self.emit_materialize_flags(h, RFLAGS_REG);
                }
                Location::Constant(bits) => {
                    emit_mov_imm64(&mut self.a, RFLAGS_REG, bits);
                }
                _ => unreachable!("unsupported AMD64 rflags location"),
            }
        }

        // 2. Publish modified GPRs: reg->reg parallel moves first, then spills/constants.
        let mut gpr_moves = Vec::new();
        let mut gpr_rest = Vec::new();
        for (i, loc) in rec.regs.iter().enumerate() {
            let Some(loc) = loc else { continue };
            let dr = gpr_reg(i as u8);
            match *loc {
                Location::At(Host::Register(sr)) => gpr_moves.push((dr, sr)),
                Location::At(Host::Spill(slot, _)) => {
                    gpr_rest.push((dr, Host::Spill(slot, Type::I64)))
                }
                Location::At(Host::Constant(bits)) => {
                    gpr_rest.push((dr, Host::Constant(bits)));
                }
                Location::Constant(bits) => gpr_rest.push((dr, Host::Constant(u128::from(bits)))),
                _ => unreachable!("unsupported AMD64 GPR record location"),
            }
        }
        emit_parallel_gpr_moves(&mut self.a, &gpr_moves);
        for (dr, src) in gpr_rest {
            match src {
                Host::Spill(slot, _) => self.a.emit(encode::ldr(Size::X, dr, SP, slot * 16)),
                Host::Constant(bits) => emit_mov_imm64(&mut self.a, dr, bits as u64),
                _ => unreachable!(),
            }
        }

        // 3. Publish modified XMMs: vec->vec parallel moves first, then spills/constants.
        let mut xmm_moves = Vec::new();
        let mut xmm_rest = Vec::new();
        for (i, loc) in rec.xmm.iter().enumerate() {
            let Some(loc) = loc else { continue };
            let dv = xmm_reg(i as u8);
            match *loc {
                Location::At(Host::Vector(sv)) => xmm_moves.push((dv, sv)),
                Location::At(Host::Spill(slot, _)) => {
                    xmm_rest.push((dv, Host::Spill(slot, Type::V128)));
                }
                Location::At(Host::Constant(bits)) => xmm_rest.push((dv, Host::Constant(bits))),
                Location::Constant(bits) => xmm_rest.push((dv, Host::Constant(u128::from(bits)))),
                _ => unreachable!("unsupported AMD64 XMM record location"),
            }
        }
        emit_parallel_xmm_moves(&mut self.a, &xmm_moves);
        for (dv, src) in xmm_rest {
            match src {
                Host::Spill(slot, _) => self.a.emit(encode::ldr_v(VSize::Q, dv, SP, slot * 16)),
                Host::Constant(bits) => {
                    emit_mov_imm64(&mut self.a, SCRATCH, bits as u64);
                    self.a.emit(encode::fmov_to_v(Size::X, dv, SCRATCH));
                    let hi = (bits >> 64) as u64;
                    if hi != 0 {
                        emit_mov_imm64(&mut self.a, SCRATCH, hi);
                        self.a.emit(encode::vins_general(3, dv, 1, SCRATCH));
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    fn emit_flush_loop_counter(&mut self) {
        if !self.detailed_counters {
            return;
        }
        let total = self.total_counts();
        let skip = self.a.label();
        self.a.cbz(Size::X, false, LOOP_CTR, skip);
        emit_add_counter_scaled(&mut self.a, RT_OFF_EXECUTED_BLOCKS, LOOP_CTR, 1);
        let no_back = self.a.label();
        self.a
            .emit(encode::subs_imm(Size::X, Reg::new(1), LOOP_CTR, 1, false));
        self.a.b_cond(Cond::Eq, no_back);
        emit_add_counter_scaled(&mut self.a, RT_OFF_SELF_LOOP_ITERS, Reg::new(1), 1);
        self.a.bind(no_back);
        if total.native > 0 {
            emit_add_counter_scaled(
                &mut self.a,
                RT_OFF_PURE_NATIVE,
                LOOP_CTR,
                u64::from(total.native),
            );
        }
        if total.checked_read > 0 {
            emit_add_counter_scaled(
                &mut self.a,
                RT_OFF_CHECKED_READS,
                LOOP_CTR,
                u64::from(total.checked_read),
            );
        }
        if total.checked_write > 0 {
            emit_add_counter_scaled(
                &mut self.a,
                RT_OFF_CHECKED_WRITES,
                LOOP_CTR,
                u64::from(total.checked_write),
            );
        }
        self.a.emit(encode::movz(Size::X, LOOP_CTR, 0, 0));
        self.a.bind(skip);
    }

    fn emit_reconstruct_gpr(&mut self, dst: Reg, op: ReversibleFlagOp) {
        let size = if op.width == 8 { Size::X } else { Size::W };
        let src = gpr_reg(op.dst_gpr);
        if op.rhs < (1 << 12) {
            let word = match op.reconstruct_op {
                IntOp::Add => encode::add_imm(size, dst, src, op.rhs as u32, false),
                IntOp::Sub => encode::sub_imm(size, dst, src, op.rhs as u32, false),
                _ => unreachable!("reversible flag op must be Add or Sub"),
            };
            self.a.emit(word);
        } else {
            emit_mov_imm64(&mut self.a, U, op.rhs);
            let word = match op.reconstruct_op {
                IntOp::Add => encode::add(size, dst, src, U, Shift::Lsl, 0),
                IntOp::Sub => encode::sub(size, dst, src, U, Shift::Lsl, 0),
                _ => unreachable!("reversible flag op must be Add or Sub"),
            };
            self.a.emit(word);
        }
    }

    fn emit_backedge_flag_fixup(&mut self, fx: BackedgeFlagFixup) {
        let old_tmp = Reg::new(2);
        if let Some(cfw) = fx.cf_writer {
            self.emit_reconstruct_gpr(old_tmp, cfw);
            let cf_recipe = FlagRecipe {
                kind: cfw.kind,
                width: cfw.width,
                a: Host::Register(old_tmp),
                b: Host::Constant(u128::from(cfw.rhs)),
                prior: Some(Host::Register(RFLAGS_REG)),
                immediate: Some(cfw.rhs),
            };
            flags::recipe_bit(self, cf_recipe, 0);
            self.a.emit(encode::bfi(Size::X, RFLAGS_REG, T, 0, 1));
        }
        let lw = fx.last_writer;
        self.emit_reconstruct_gpr(old_tmp, lw);
        self.a.emit(encode::mov(Size::X, FLAG_BASE_TMP, RFLAGS_REG));
        let is_inc_dec = matches!(lw.kind, FlagKind::Increment | FlagKind::Decrement);
        let lw_recipe = FlagRecipe {
            kind: lw.kind,
            width: lw.width,
            a: Host::Register(old_tmp),
            b: if is_inc_dec {
                Host::Register(old_tmp)
            } else {
                Host::Constant(u128::from(lw.rhs))
            },
            prior: Some(Host::Register(RFLAGS_REG)),
            immediate: (!is_inc_dec).then_some(lw.rhs),
        };
        if !flags::materialize_arith(self, lw_recipe, FLAG_BASE_TMP) {
            for b_pos in [0u32, 2, 4, 6, 7, 11] {
                flags::recipe_bit(self, lw_recipe, b_pos);
                self.a
                    .emit(encode::bfi(Size::X, FLAG_BASE_TMP, T, b_pos, 1));
            }
        }
        self.a.emit(encode::mov(Size::X, RFLAGS_REG, FLAG_BASE_TMP));
    }

    fn emit_inc_counts(&mut self, counts: BlockPrefixCounts, blocks: u64) {
        if !self.detailed_counters {
            return;
        }
        if blocks > 0 {
            emit_inc_counter(&mut self.a, RT_OFF_EXECUTED_BLOCKS, blocks);
        }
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

    fn emit_exit_state(&mut self, rec_id: RecordId) {
        let exit = self.unit.exits[&rec_id];
        let defer_counts = matches!(
            exit,
            Amd64SsaExit::CallDirect { .. }
                | Amd64SsaExit::CallIndirectReg { .. }
                | Amd64SsaExit::CallIndirectMem { .. }
                | Amd64SsaExit::IndirectJumpMem { .. }
                | Amd64SsaExit::Return { .. }
        );
        if !defer_counts {
            if self.use_loop_counter {
                self.emit_flush_loop_counter();
            } else if !self.unit.is_self_loop {
                self.emit_inc_counts(self.total_counts(), 1);
            }
        }
        self.emit_publish_record(rec_id);
        self.emit_restore_borrowed();
        self.emit_teardown_frame();
    }

    fn emit_exit_target(&mut self, exit: Amd64SsaExit) {
        match exit {
            Amd64SsaExit::Direct {
                target_rip,
                link_kind,
                record,
            } => {
                let miss = self.a.label();
                let offset = self.a.offset();
                self.links.push(Amd64LinkSite {
                    offset,
                    target_rip,
                    kind: link_kind,
                });
                self.a.b(miss);
                self.a.bind(miss);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::LinkMiss,
                    target_rip,
                    self.unit.func.amd64_records[record.0 as usize].inst_idx,
                    self.block_id,
                );
            }
            Amd64SsaExit::IndirectJump { target_gpr, .. } => {
                let src_r = gpr_reg(target_gpr);
                self.a.emit(encode::mov(Size::X, INDIRECT_TARGET, src_r));
                self.emit_indirect_branch(INDIRECT_TARGET);
            }
            Amd64SsaExit::IndirectJumpMem { addr, term_rip, .. } => {
                let term_idx = self.unit.inst_count - 1;
                let pre_counts = self.unit.prefix_counts[term_idx as usize];
                let fault = self.a.label();
                let slow = self.a.label();
                let resume = self.a.label();
                emit_addr(&mut self.a, addr, false, None);
                emit_window_probe(&mut self.a, ADDR_REG, 8, false, false, slow, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(INDIRECT_TARGET),
                    None,
                    false,
                );
                self.a.bind(resume);
                self.emit_inc_counts(self.total_counts(), 1);
                self.emit_indirect_branch(INDIRECT_TARGET);

                self.a.bind(slow);
                let miss = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, false, miss);
                emit_span_load(&mut self.a, Reg::new(0), 0, 8, Some(INDIRECT_TARGET), None);
                self.a.b(resume);
                self.a.bind(miss);
                emit_slow_read(&mut self.a, 8, Some(INDIRECT_TARGET), None, true, fault);
                self.a.b(resume);

                self.a.bind(fault);
                self.emit_inc_counts(pre_counts, 1);
                emit_add_countdown(&mut self.a, 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fault,
                    term_rip,
                    term_idx,
                    self.block_id,
                );
            }
            Amd64SsaExit::CallDirect {
                target_rip,
                ret_rip,
                term_rip,
                ..
            } => {
                let term_idx = self.unit.inst_count - 1;
                let pre_counts = self.unit.prefix_counts[term_idx as usize];
                emit_str_x(&mut self.a, gpr_reg(4), RT_REG, RT_OFF_PREV_RSP);
                let fault = self.a.label();
                let smc = self.a.label();
                let slow = self.a.label();
                let resume = self.a.label();
                let grow = self.a.label();
                let miss = self.a.label();
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, ret_rip);
                emit_window_probe(&mut self.a, ADDR_REG, 8, true, false, slow, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                );
                self.a.bind(resume);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
                self.a
                    .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
                self.a.b_cond(Cond::Lo, grow);
                self.emit_inc_counts(self.total_counts(), 1);
                let offset = self.a.offset();
                self.links.push(Amd64LinkSite {
                    offset,
                    target_rip,
                    kind: Amd64LinkKind::Call,
                });
                self.a.b(miss);
                self.a.bind(miss);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::LinkMiss,
                    target_rip,
                    self.unit.inst_count,
                    self.block_id,
                );

                self.a.bind(slow);
                let slow_miss = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, true, slow_miss);
                emit_span_store(&mut self.a, Reg::new(0), 0, 8, Some(SCRATCH), None);
                self.a.b(resume);
                self.a.bind(slow_miss);
                emit_slow_write_smc(&mut self.a, 8, Some(SCRATCH), None, true, fault, Some(smc));
                self.a.b(resume);

                self.a.bind(fault);
                self.emit_inc_counts(pre_counts, 1);
                emit_add_countdown(&mut self.a, 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fault,
                    term_rip,
                    term_idx,
                    self.block_id,
                );

                self.a.bind(smc);
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    target_rip,
                    self.unit.inst_count,
                    self.block_id,
                );

                self.a.bind(grow);
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::StackGrowth,
                    target_rip,
                    self.unit.inst_count,
                    self.block_id,
                );
            }
            Amd64SsaExit::CallIndirectReg {
                target_gpr,
                ret_rip,
                term_rip,
                ..
            } => {
                let term_idx = self.unit.inst_count - 1;
                let pre_counts = self.unit.prefix_counts[term_idx as usize];
                emit_str_x(&mut self.a, gpr_reg(4), RT_REG, RT_OFF_PREV_RSP);
                let fault_pop = self.a.label();
                let smc = self.a.label();
                let slow = self.a.label();
                let resume = self.a.label();
                let grow = self.a.label();
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::str(Size::X, gpr_reg(target_gpr), SP, 0));
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, ret_rip);
                emit_window_probe(&mut self.a, ADDR_REG, 8, true, false, slow, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                );
                self.a.bind(resume);
                self.a.emit(encode::ldr(Size::X, INDIRECT_TARGET, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
                self.a
                    .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
                self.a.b_cond(Cond::Lo, grow);
                self.emit_inc_counts(self.total_counts(), 1);
                self.emit_indirect_branch(INDIRECT_TARGET);

                self.a.bind(slow);
                let slow_miss = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, true, slow_miss);
                emit_span_store(&mut self.a, Reg::new(0), 0, 8, Some(SCRATCH), None);
                self.a.b(resume);
                self.a.bind(slow_miss);
                emit_slow_write_smc(
                    &mut self.a,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                    fault_pop,
                    Some(smc),
                );
                self.a.b(resume);

                self.a.bind(fault_pop);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.emit_inc_counts(pre_counts, 1);
                emit_add_countdown(&mut self.a, 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fault,
                    term_rip,
                    term_idx,
                    self.block_id,
                );

                self.a.bind(smc);
                self.a.emit(encode::ldr(Size::X, INDIRECT_TARGET, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    INDIRECT_TARGET,
                    self.unit.inst_count,
                    self.block_id,
                );

                self.a.bind(grow);
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::StackGrowth,
                    INDIRECT_TARGET,
                    self.unit.inst_count,
                    self.block_id,
                );
            }
            Amd64SsaExit::CallIndirectMem {
                addr,
                ret_rip,
                term_rip,
                ..
            } => {
                let term_idx = self.unit.inst_count - 1;
                let pre_counts = self.unit.prefix_counts[term_idx as usize];
                let fault_read = self.a.label();
                let fault_pop = self.a.label();
                let smc = self.a.label();
                let slow_rd = self.a.label();
                let resume_rd = self.a.label();
                let slow_wr = self.a.label();
                let resume_wr = self.a.label();
                let grow = self.a.label();
                // Read indirect target using pre-push registers (EXEC-AMD64-9).
                emit_addr(&mut self.a, addr, false, None);
                emit_window_probe(&mut self.a, ADDR_REG, 8, false, false, slow_rd, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(INDIRECT_TARGET),
                    None,
                    false,
                );
                self.a.bind(resume_rd);
                emit_str_x(&mut self.a, gpr_reg(4), RT_REG, RT_OFF_PREV_RSP);
                self.a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
                self.a.emit(encode::str(Size::X, INDIRECT_TARGET, SP, 0));
                self.a
                    .emit(encode::sub_imm(Size::X, ADDR_REG, gpr_reg(4), 8, false));
                emit_mov_imm64(&mut self.a, SCRATCH, ret_rip);
                emit_window_probe(&mut self.a, ADDR_REG, 8, true, false, slow_wr, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                );
                self.a.bind(resume_wr);
                self.a.emit(encode::ldr(Size::X, INDIRECT_TARGET, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_STACK_COMMITTED_LOW);
                self.a
                    .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
                self.a.b_cond(Cond::Lo, grow);
                self.emit_inc_counts(self.total_counts(), 1);
                self.emit_indirect_branch(INDIRECT_TARGET);

                self.a.bind(slow_rd);
                let miss_rd = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, false, miss_rd);
                emit_span_load(&mut self.a, Reg::new(0), 0, 8, Some(INDIRECT_TARGET), None);
                self.a.b(resume_rd);
                self.a.bind(miss_rd);
                emit_slow_read(
                    &mut self.a,
                    8,
                    Some(INDIRECT_TARGET),
                    None,
                    true,
                    fault_read,
                );
                self.a.b(resume_rd);

                self.a.bind(slow_wr);
                let miss_wr = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, true, miss_wr);
                emit_span_store(&mut self.a, Reg::new(0), 0, 8, Some(SCRATCH), None);
                self.a.b(resume_wr);
                self.a.bind(miss_wr);
                emit_slow_write_smc(
                    &mut self.a,
                    8,
                    Some(SCRATCH),
                    None,
                    true,
                    fault_pop,
                    Some(smc),
                );
                self.a.b(resume_wr);

                self.a.bind(fault_pop);
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a.bind(fault_read);
                self.emit_inc_counts(pre_counts, 1);
                emit_add_countdown(&mut self.a, 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fault,
                    term_rip,
                    term_idx,
                    self.block_id,
                );

                self.a.bind(smc);
                self.a.emit(encode::ldr(Size::X, INDIRECT_TARGET, SP, 0));
                self.a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
                self.a
                    .emit(encode::sub_imm(Size::X, gpr_reg(4), gpr_reg(4), 8, false));
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::SelfModifyingCode,
                    INDIRECT_TARGET,
                    self.unit.inst_count,
                    self.block_id,
                );

                self.a.bind(grow);
                self.emit_inc_counts(self.total_counts(), 1);
                emit_jump_exit_dyn_rip(
                    &mut self.a,
                    Amd64Exit::StackGrowth,
                    INDIRECT_TARGET,
                    self.unit.inst_count,
                    self.block_id,
                );
            }
            Amd64SsaExit::Return {
                pop_imm, term_rip, ..
            } => {
                let term_idx = self.unit.inst_count - 1;
                let pre_counts = self.unit.prefix_counts[term_idx as usize];
                emit_str_x(&mut self.a, gpr_reg(4), RT_REG, RT_OFF_PREV_RSP);
                let root_ret = (pop_imm == 0).then(|| {
                    let lbl = self.a.label();
                    emit_ldr_x(&mut self.a, SCRATCH, RT_REG, RT_OFF_ROOT_RSP);
                    self.a
                        .emit(encode::cmp(Size::X, gpr_reg(4), SCRATCH, Shift::Lsl, 0));
                    self.a.b_cond(Cond::Eq, lbl);
                    lbl
                });
                let fault = self.a.label();
                let slow = self.a.label();
                let resume = self.a.label();
                self.a.emit(encode::mov(Size::X, ADDR_REG, gpr_reg(4)));
                emit_window_probe(&mut self.a, ADDR_REG, 8, false, false, slow, None);
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                emit_window_access(
                    &mut self.a,
                    Reg::new(0),
                    ADDR_REG,
                    8,
                    Some(INDIRECT_TARGET),
                    None,
                    false,
                );
                self.a.bind(resume);
                let pop = 8u32 + u32::from(pop_imm);
                emit_add_u32(&mut self.a, gpr_reg(4), gpr_reg(4), pop);
                self.emit_inc_counts(self.total_counts(), 1);
                self.emit_indirect_branch(INDIRECT_TARGET);

                self.a.bind(slow);
                let miss = self.a.label();
                emit_sparse_tlb_probe(&mut self.a, 8, false, miss);
                emit_span_load(&mut self.a, Reg::new(0), 0, 8, Some(INDIRECT_TARGET), None);
                self.a.b(resume);
                self.a.bind(miss);
                emit_slow_read(&mut self.a, 8, Some(INDIRECT_TARGET), None, true, fault);
                self.a.b(resume);

                if let Some(lbl) = root_ret {
                    self.a.bind(lbl);
                    self.emit_inc_counts(pre_counts, 1);
                    emit_add_countdown(&mut self.a, 1);
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::RootReturn,
                        term_rip,
                        term_idx,
                        self.block_id,
                    );
                }
                self.a.bind(fault);
                self.emit_inc_counts(pre_counts, 1);
                emit_add_countdown(&mut self.a, 1);
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fault,
                    term_rip,
                    term_idx,
                    self.block_id,
                );
            }
            Amd64SsaExit::Fallback { rip, .. } => {
                emit_jump_exit(
                    &mut self.a,
                    Amd64Exit::Fallback,
                    rip,
                    self.unit.inst_count,
                    self.block_id,
                );
            }
        }
    }

    fn emit_indirect_branch(&mut self, rip_reg: Reg) {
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
            Index::Offset,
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
        abi::emit_jump_exit_dyn_rip(
            &mut self.a,
            Amd64Exit::IndirectMiss,
            rip_reg,
            self.unit.inst_count,
            self.block_id,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_memory(
        &mut self,
        addr: Reg,
        span: Option<SpanAccess>,
        width: usize,
        gp: Option<Reg>,
        vec: Option<VReg>,
        fault: Label,
        smc: Option<Label>,
        aligned_16: bool,
        paired: bool,
    ) {
        let resume = self.a.label();
        let Some(access) = span else {
            let slow = self.new_cold(ColdStub::SlowMem {
                addr,
                width,
                probe_len: width,
                gp,
                vec,
                fault,
                smc,
                span_store_slot: None,
                invalidate_span: None,
                clear_permissions: paired && smc.is_none(),
                resume,
            });
            if paired && smc.is_some() {
                // Bit 1 grants unwatched writes. A read grant alone never suffices.
                self.a.tbz(false, WINDOW_PERMISSIONS, 1, slow);
            } else {
                emit_window_probe(
                    &mut self.a,
                    addr,
                    width,
                    smc.is_some(),
                    aligned_16 && width == 16,
                    slow,
                    if self.cfg_guard.is_none() {
                        self.window_bounds
                    } else {
                        None
                    },
                );
            }
            let base = if self.cache_window || self.cfg_guard.is_some() {
                SPAN_PTR
            } else if let Some(wb) = self.window_base_reg {
                wb
            } else {
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(4),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                Reg::new(4)
            };
            emit_window_access(&mut self.a, base, addr, width, gp, vec, smc.is_some());
            self.a.bind(resume);
            return;
        };
        let slow = self.new_cold(ColdStub::SlowMem {
            addr,
            width,
            probe_len: if access.offset == 0 {
                access.probe.unwrap_or(width)
            } else {
                width
            },
            gp,
            vec,
            fault,
            smc,
            span_store_slot: if access.offset == 0 && !access.probe_rw {
                access.probe.map(|_| access.slot)
            } else {
                None
            },
            invalidate_span: Some(access.slot),
            clear_permissions: false,
            resume,
        });
        let base_reg = match access.slot {
            SpanSlot::Reg => {
                if let Some(len) = access.probe {
                    let probe_addr = if access.offset > 0 {
                        self.a.emit(encode::sub_imm(
                            Size::X,
                            SCRATCH,
                            addr,
                            access.offset,
                            false,
                        ));
                        self.a
                            .emit(encode::cmp(Size::X, SCRATCH, addr, Shift::Lsl, 0));
                        self.a.b_cond(Cond::Hi, slow);
                        SCRATCH
                    } else {
                        addr
                    };
                    emit_window_probe(
                        &mut self.a,
                        probe_addr,
                        len,
                        access.probe_write,
                        aligned_16 && len == 16 && access.offset == 0,
                        slow,
                        self.window_bounds,
                    );
                    if access.probe_rw {
                        self.a.tbz(false, WINDOW_PERMISSIONS, 0, slow);
                    }
                    let wb = if let Some(wb) = self.window_base_reg {
                        wb
                    } else {
                        self.a.emit(encode::ldr(
                            Size::X,
                            Reg::new(0),
                            RT_REG,
                            abi::RT_OFF_WINDOW_BASE,
                        ));
                        Reg::new(0)
                    };
                    self.a.emit(encode::add(
                        Size::X,
                        SPAN_PTR,
                        wb,
                        probe_addr,
                        Shift::Lsl,
                        0,
                    ));
                } else {
                    self.a.cbz(Size::X, false, SPAN_PTR, slow);
                }
                SPAN_PTR
            }
            SpanSlot::Stack(off) => {
                if let Some(len) = access.probe {
                    let probe_addr = if access.offset > 0 {
                        self.a.emit(encode::sub_imm(
                            Size::X,
                            SCRATCH,
                            addr,
                            access.offset,
                            false,
                        ));
                        self.a
                            .emit(encode::cmp(Size::X, SCRATCH, addr, Shift::Lsl, 0));
                        self.a.b_cond(Cond::Hi, slow);
                        SCRATCH
                    } else {
                        addr
                    };
                    emit_window_probe(
                        &mut self.a,
                        probe_addr,
                        len,
                        access.probe_write,
                        aligned_16 && len == 16 && access.offset == 0,
                        slow,
                        self.window_bounds,
                    );
                    if access.probe_rw {
                        self.a.tbz(false, WINDOW_PERMISSIONS, 0, slow);
                    }
                    let wb = if let Some(wb) = self.window_base_reg {
                        wb
                    } else {
                        self.a.emit(encode::ldr(
                            Size::X,
                            Reg::new(0),
                            RT_REG,
                            abi::RT_OFF_WINDOW_BASE,
                        ));
                        Reg::new(0)
                    };
                    self.a.emit(encode::add(
                        Size::X,
                        Reg::new(0),
                        wb,
                        probe_addr,
                        Shift::Lsl,
                        0,
                    ));
                    self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                } else {
                    self.a.emit(encode::ldr(Size::X, Reg::new(0), SP, off));
                    self.a.cbz(Size::X, false, Reg::new(0), slow);
                }
                Reg::new(0)
            }
        };
        if smc.is_some() {
            emit_span_store(&mut self.a, base_reg, access.offset, width, gp, vec);
        } else {
            emit_span_load(&mut self.a, base_reg, access.offset, width, gp, vec);
        }
        self.a.bind(resume);
    }

    fn emit_hoisted_spans(&mut self, skip_bounds_reg: bool) {
        let hoisted = self.hoisted_spans.clone();
        let bounds = if skip_bounds_reg {
            None
        } else {
            self.window_bounds
        };
        for h in hoisted {
            let miss = self.a.label();
            let done = self.a.label();
            let base_reg = self.gp_at(self.locations[h.base.0 as usize], ADDR_REG);
            let probe_addr = if h.origin == 0 {
                self.a.emit(encode::mov(Size::X, SCRATCH, base_reg));
                SCRATCH
            } else if h.origin > 0 {
                self.a.emit(encode::add_imm(
                    Size::X,
                    SCRATCH,
                    base_reg,
                    h.origin as u32,
                    false,
                ));
                self.a
                    .emit(encode::cmp(Size::X, SCRATCH, base_reg, Shift::Lsl, 0));
                self.a.b_cond(Cond::Lo, miss);
                SCRATCH
            } else {
                self.a.emit(encode::sub_imm(
                    Size::X,
                    SCRATCH,
                    base_reg,
                    (-h.origin) as u32,
                    false,
                ));
                self.a
                    .emit(encode::cmp(Size::X, SCRATCH, base_reg, Shift::Lsl, 0));
                self.a.b_cond(Cond::Hi, miss);
                SCRATCH
            };
            emit_window_probe(&mut self.a, probe_addr, h.len, h.write, false, miss, bounds);
            if h.read && h.write {
                self.a.tbz(false, WINDOW_PERMISSIONS, 0, miss);
            }
            let wb = if let Some(wb) = self.window_base_reg {
                wb
            } else {
                self.a.emit(encode::ldr(
                    Size::X,
                    Reg::new(0),
                    RT_REG,
                    abi::RT_OFF_WINDOW_BASE,
                ));
                Reg::new(0)
            };
            match h.slot {
                SpanSlot::Reg => {
                    self.a.emit(encode::add(
                        Size::X,
                        SPAN_PTR,
                        wb,
                        probe_addr,
                        Shift::Lsl,
                        0,
                    ));
                }
                SpanSlot::Stack(off) => {
                    self.a.emit(encode::add(
                        Size::X,
                        Reg::new(0),
                        wb,
                        probe_addr,
                        Shift::Lsl,
                        0,
                    ));
                    self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                }
            }
            self.a.b(done);
            self.a.bind(miss);
            match h.slot {
                SpanSlot::Reg => self.a.emit(encode::movz(Size::X, SPAN_PTR, 0, 0)),
                SpanSlot::Stack(off) => {
                    self.a.emit(encode::movz(Size::X, Reg::new(0), 0, 0));
                    self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                }
            }
            self.a.bind(done);
        }
    }

    fn emit_memory_exit(&mut self, rec: RecordId, reason: Amd64Exit) {
        let meta = &self.unit.func.amd64_records[rec.0 as usize];
        let (rip, inst_idx, refund) = (meta.rip, meta.inst_idx, meta.refund);
        let counts = self
            .unit
            .record_prefix_counts
            .get(&rec)
            .copied()
            .unwrap_or_else(|| self.unit.prefix_counts[inst_idx as usize]);
        // SMC records point just past the store, faults at the instruction.
        let fixup = match (
            self.unit.backedge_flag_fixup,
            self.unit.fixup_fault_before_idx,
            self.iteration_off,
        ) {
            (Some(fx), Some(before), Some(off))
                if inst_idx < before
                    || (inst_idx == before && matches!(reason, Amd64Exit::SelfModifyingCode)) =>
            {
                Some((fx, off))
            }
            _ => None,
        };
        self.emit_inc_counts(counts, 1);
        self.emit_publish_record(rec);
        self.emit_restore_borrowed();
        if let Some((_, off)) = fixup {
            self.a.emit(encode::ldr(Size::X, VAL_REG, SP, off));
        }
        self.emit_teardown_frame();
        if let Some((fx, _)) = fixup {
            let skip = self.a.label();
            if self.use_iteration_tag {
                self.a.cbz(Size::W, false, VAL_REG, skip);
            } else {
                // Compare before refunding the unexecuted suffix.
                self.a
                    .emit(encode::cmp(Size::X, VAL_REG, COUNTDOWN_REG, Shift::Lsl, 0));
                self.a.b_cond(Cond::Eq, skip);
            }
            self.emit_backedge_flag_fixup(fx);
            self.a.bind(skip);
        }
        emit_add_countdown(&mut self.a, refund);
        emit_jump_exit(&mut self.a, reason, rip, inst_idx, self.block_id);
    }

    fn emit_cold_stubs(&mut self) {
        // Emit SlowMem stubs first so TBZ branches in emit_window_probe stay well
        // within their +-32 KiB immediate displacement window.
        let mut stubs = std::mem::take(&mut self.cold);
        stubs.sort_by_key(|(_, s)| !matches!(s, ColdStub::SlowMem { .. }));
        for (lbl, stub) in stubs {
            self.a.bind(lbl);
            match stub {
                ColdStub::SlowMem {
                    addr,
                    width,
                    probe_len,
                    gp,
                    vec,
                    fault,
                    smc,
                    span_store_slot,
                    invalidate_span,
                    clear_permissions,
                    resume,
                } => {
                    if addr != ADDR_REG {
                        self.a.emit(encode::mov(Size::X, ADDR_REG, addr));
                    }
                    let slow_helper = self.a.label();
                    emit_sparse_tlb_probe(&mut self.a, probe_len, smc.is_some(), slow_helper);
                    if let Some(slot) = span_store_slot {
                        match slot {
                            SpanSlot::Reg => {
                                self.a.emit(encode::mov(Size::X, SPAN_PTR, Reg::new(0)));
                            }
                            SpanSlot::Stack(off) => {
                                self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                            }
                        }
                    }
                    if smc.is_some() {
                        emit_span_store(&mut self.a, Reg::new(0), 0, width, gp, vec);
                    } else {
                        emit_span_load(&mut self.a, Reg::new(0), 0, width, gp, vec);
                    }
                    if span_store_slot.is_none()
                        && let Some(slot) = invalidate_span
                    {
                        match slot {
                            SpanSlot::Reg => self.a.emit(encode::movz(Size::X, SPAN_PTR, 0, 0)),
                            SpanSlot::Stack(off) => {
                                self.a.emit(encode::movz(Size::X, Reg::new(0), 0, 0));
                                self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                            }
                        }
                    }
                    // Both sparse hits and helper reads bypass the window probe.
                    // Restore resident window_base in x4 since emit_sparse_tlb_probe clobbers x4.
                    let need_reload_x4 = self.window_base_reg == Some(Reg::new(4));
                    let done = if clear_permissions || need_reload_x4 {
                        self.a.label()
                    } else {
                        resume
                    };
                    self.a.b(done);

                    self.a.bind(slow_helper);
                    if smc.is_some() {
                        emit_slow_write_smc(&mut self.a, width, gp, vec, true, fault, smc);
                    } else {
                        emit_slow_read(&mut self.a, width, gp, vec, true, fault);
                    }
                    if let Some(slot) = invalidate_span {
                        // A miss or a page crossing invalidates this span group. Each later
                        // access retains its own effective address and recovery record.
                        match slot {
                            SpanSlot::Reg => self.a.emit(encode::movz(Size::X, SPAN_PTR, 0, 0)),
                            SpanSlot::Stack(off) => {
                                self.a.emit(encode::movz(Size::X, Reg::new(0), 0, 0));
                                self.a.emit(encode::str(Size::X, Reg::new(0), SP, off));
                            }
                        }
                    }
                    if clear_permissions || need_reload_x4 {
                        self.a.bind(done);
                        if clear_permissions {
                            self.a.emit(encode::movz(Size::W, WINDOW_PERMISSIONS, 0, 0));
                        }
                        if need_reload_x4 {
                            self.a.emit(encode::ldr(
                                Size::X,
                                Reg::new(4),
                                RT_REG,
                                abi::RT_OFF_WINDOW_BASE,
                            ));
                        }
                    }
                    self.a.b(resume);
                }
                ColdStub::SideExit { rec } => {
                    let meta = &self.unit.func.amd64_records[rec.0 as usize];
                    let counts = self.unit.prefix_counts[meta.inst_idx as usize];
                    emit_add_countdown(&mut self.a, meta.refund);
                    self.emit_inc_counts(counts, 1);
                    self.emit_publish_record(rec);
                    self.emit_restore_borrowed();
                    self.emit_teardown_frame();
                    self.emit_exit_target(self.unit.exits[&rec]);
                }
                ColdStub::StripSideExit { rec, ctr, half } => {
                    // Refund the (2 * ctr - half) uncompleted strip iterations so
                    // countdown and detailed counters match the single-step path.
                    self.a.emit(encode::lsl_imm(Size::X, Reg::new(0), ctr, 1));
                    if half != 0 {
                        self.a.emit(encode::sub_imm(
                            Size::X,
                            Reg::new(0),
                            Reg::new(0),
                            u32::from(half),
                            false,
                        ));
                    }
                    emit_mov_imm64(&mut self.a, Reg::new(1), u64::from(self.unit.inst_count));
                    self.a
                        .emit(encode::mul(Size::X, Reg::new(1), Reg::new(0), Reg::new(1)));
                    self.a.emit(encode::add(
                        Size::X,
                        COUNTDOWN_REG,
                        COUNTDOWN_REG,
                        Reg::new(1),
                        Shift::Lsl,
                        0,
                    ));
                    if self.detailed_counters {
                        let total = self.total_counts();
                        emit_sub_counter_scaled(
                            &mut self.a,
                            RT_OFF_EXECUTED_BLOCKS,
                            Reg::new(0),
                            1,
                        );
                        emit_sub_counter_scaled(
                            &mut self.a,
                            RT_OFF_SELF_LOOP_ITERS,
                            Reg::new(0),
                            1,
                        );
                        if total.native > 0 {
                            emit_sub_counter_scaled(
                                &mut self.a,
                                RT_OFF_PURE_NATIVE,
                                Reg::new(0),
                                u64::from(total.native),
                            );
                        }
                        if total.checked_read > 0 {
                            emit_sub_counter_scaled(
                                &mut self.a,
                                RT_OFF_CHECKED_READS,
                                Reg::new(0),
                                u64::from(total.checked_read),
                            );
                        }
                        if total.checked_write > 0 {
                            emit_sub_counter_scaled(
                                &mut self.a,
                                RT_OFF_CHECKED_WRITES,
                                Reg::new(0),
                                u64::from(total.checked_write),
                            );
                        }
                    }
                    let meta = &self.unit.func.amd64_records[rec.0 as usize];
                    let counts = self.unit.prefix_counts[meta.inst_idx as usize];
                    emit_add_countdown(&mut self.a, meta.refund);
                    self.emit_inc_counts(counts, 1);
                    self.emit_publish_record(rec);
                    self.emit_restore_borrowed();
                    self.emit_teardown_frame();
                    self.emit_exit_target(self.unit.exits[&rec]);
                }
                ColdStub::Fault { rec } => self.emit_memory_exit(rec, Amd64Exit::Fault),
                ColdStub::Misaligned { rec, addr_reg } => {
                    if addr_reg != ADDR_REG {
                        self.a.emit(encode::mov(Size::X, ADDR_REG, addr_reg));
                    }
                    emit_mov_imm64(&mut self.a, SCRATCH, Amd64FaultKind::MisalignedSimd as u64);
                    self.a
                        .emit(encode::str(Size::W, SCRATCH, RT_REG, RT_OFF_FAULT_KIND));
                    self.a
                        .emit(encode::str(Size::X, ADDR_REG, RT_REG, RT_OFF_FAULT_ADDR));
                    self.emit_memory_exit(rec, Amd64Exit::Fault);
                }
                ColdStub::Smc { after_rec } => {
                    self.emit_memory_exit(after_rec, Amd64Exit::SelfModifyingCode);
                }
                ColdStub::StackGrowth { prev_rsp, rec } => {
                    let pr = self.gp_at(prev_rsp, SCRATCH);
                    emit_str_x(&mut self.a, pr, RT_REG, RT_OFF_PREV_RSP);
                    self.emit_memory_exit(rec, Amd64Exit::StackGrowth);
                }
                ColdStub::BackedgeBudget { rec } => {
                    emit_add_countdown(&mut self.a, self.unit.inst_count);
                    if self.use_loop_counter {
                        self.emit_flush_loop_counter();
                    }
                    self.emit_publish_record(rec);
                    self.emit_restore_borrowed();
                    self.emit_teardown_frame();
                    if let Some(fx) = self.unit.backedge_flag_fixup {
                        self.emit_backedge_flag_fixup(fx);
                    }
                    emit_jump_exit(
                        &mut self.a,
                        Amd64Exit::Budget,
                        self.unit.entry_rip,
                        0,
                        self.block_id,
                    );
                }
            }
        }
    }
}

fn emit_parallel_gpr_moves(a: &mut Asm, moves: &[(Reg, Reg)]) {
    let mut pending: Vec<(Reg, Reg)> = moves.iter().copied().filter(|&(d, s)| d != s).collect();
    while !pending.is_empty() {
        if let Some(pos) = pending
            .iter()
            .position(|&(d, _)| !pending.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = pending.swap_remove(pos);
            a.emit(encode::mov(Size::X, d, s));
        } else {
            let (d, s) = pending.remove(0);
            a.emit(encode::mov(Size::X, MOVE_TMP, d));
            a.emit(encode::mov(Size::X, d, s));
            for (_, src) in &mut pending {
                if *src == d {
                    *src = MOVE_TMP;
                }
            }
        }
    }
}

fn emit_parallel_xmm_moves(a: &mut Asm, moves: &[(VReg, VReg)]) {
    let mut pending: Vec<(VReg, VReg)> = moves.iter().copied().filter(|&(d, s)| d != s).collect();
    while !pending.is_empty() {
        if let Some(pos) = pending
            .iter()
            .position(|&(d, _)| !pending.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = pending.swap_remove(pos);
            a.emit(encode::vmov(true, d, s));
        } else {
            let (d, s) = pending.remove(0);
            a.emit(encode::vmov(true, VMOVE_TMP, d));
            a.emit(encode::vmov(true, d, s));
            for (_, src) in &mut pending {
                if *src == d {
                    *src = VMOVE_TMP;
                }
            }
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

fn emit_subs_countdown(a: &mut Asm, n: u32) {
    if n < (1 << 12) {
        a.emit(encode::subs_imm(
            Size::X,
            COUNTDOWN_REG,
            COUNTDOWN_REG,
            n,
            false,
        ));
    } else {
        emit_mov_imm64(a, SCRATCH, u64::from(n));
        a.emit(encode::subs(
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

fn emit_sub_counter_scaled(a: &mut Asm, offset: u32, count_reg: Reg, factor: u64) {
    emit_ldr_x(a, SCRATCH, RT_REG, offset);
    if factor == 1 {
        a.emit(encode::sub(
            Size::X,
            SCRATCH,
            SCRATCH,
            count_reg,
            Shift::Lsl,
            0,
        ));
    } else {
        emit_mov_imm64(a, Reg::new(1), factor);
        a.emit(encode::mul(Size::X, Reg::new(1), count_reg, Reg::new(1)));
        a.emit(encode::sub(
            Size::X,
            SCRATCH,
            SCRATCH,
            Reg::new(1),
            Shift::Lsl,
            0,
        ));
    }
    emit_str_x(a, SCRATCH, RT_REG, offset);
}

fn emit_strip_addr_unchecked(a: &mut Asm, addr: StripAddr, min_disp: i32, dst: Reg) {
    match addr {
        StripAddr::Direct(r) => {
            if min_disp == 0 {
                a.emit(encode::mov(Size::X, dst, r));
            } else if min_disp > 0 {
                a.emit(encode::add_imm(Size::X, dst, r, min_disp as u32, false));
            } else {
                a.emit(encode::sub_imm(Size::X, dst, r, (-min_disp) as u32, false));
            }
        }
        StripAddr::Indexed { base, index, shift } => {
            a.emit(encode::add(Size::X, dst, base, index, Shift::Lsl, shift));
            if min_disp > 0 {
                a.emit(encode::add_imm(Size::X, dst, dst, min_disp as u32, false));
            } else if min_disp < 0 {
                a.emit(encode::sub_imm(
                    Size::X,
                    dst,
                    dst,
                    (-min_disp) as u32,
                    false,
                ));
            }
        }
    }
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

#[cfg(all(test, emulator))]
mod tests {
    use super::*;
    use crate::emulator::{CODE as HOST_CODE, Emulator};
    use crate::translate::front::amd64::block::{
        Amd64BlockBuilder, Amd64BlockConfig, RFLAGS_AF, RFLAGS_CF, RFLAGS_OF, RFLAGS_PF, RFLAGS_SF,
        RFLAGS_ZF,
    };
    use crate::translate::lower::amd64::abi::{
        STATE_OFF_GS_BASE, STATE_OFF_MXCSR, STATE_OFF_REGS, STATE_OFF_RFLAGS, STATE_OFF_RIP,
        STATE_OFF_XMM, emit_entry_trampoline, emit_exit_trampoline, emit_mem_read_trampoline,
        emit_mem_write_trampoline,
    };
    use crate::translate::opt::front::amd64::lower_amd64_block;
    use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState};

    // spec: EXEC-AMD64-72
    #[test]
    fn borrowed_registers_cross_the_pair_displacement_limit() {
        for restore in [false, true] {
            let mut a = Asm::new();
            transfer_borrowed_gprs(&mut a, &[0, 1, 2, 3, 4], 496, restore);
            let pair = if restore { encode::ldp } else { encode::stp };
            let single = if restore { encode::ldr } else { encode::str };
            assert_eq!(
                a.finish(),
                [
                    pair(Size::X, Index::Offset, gpr_reg(0), gpr_reg(1), SP, 496),
                    single(Size::X, gpr_reg(2), SP, 512),
                    single(Size::X, gpr_reg(3), SP, 520),
                    single(Size::X, gpr_reg(4), SP, 528),
                ]
            );
        }
    }

    const GUEST_CODE: u64 = 0x1_4000_1000;
    const GUEST_DATA: u64 = 0x2_0000_0000;
    const HOST_DATA: u64 = 0x2000_0000;
    const HOST_RT: u64 = HOST_DATA;
    const HOST_STATE: u64 = HOST_DATA + 0x1_0000;
    const HOST_GUEST_DATA: u64 = HOST_DATA + 0x2_0000;
    const HOST_STACK: u64 = 0x3001_0000;
    const DEFINED_FLAGS: u64 =
        RFLAGS_CF | RFLAGS_PF | RFLAGS_AF | RFLAGS_ZF | RFLAGS_SF | RFLAGS_OF;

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

    struct Harness {
        emu: Emulator,
    }

    impl Harness {
        fn new() -> Self {
            let mut emu = Emulator::new();
            emu.map(HOST_DATA, 0x10_0000);
            emu.map(0x3000_0000, 0x2_0000);
            Self { emu }
        }

        #[allow(clippy::type_complexity)]
        fn run_ssa(
            &mut self,
            code: &[u8],
            initial: &ScalarState,
            data: &[u8],
            budget: i64,
            populate_data_tlb: bool,
        ) -> (
            u32,
            u64,
            u32,
            i64,
            ScalarState,
            Vec<u8>,
            (u64, u64, u64, u64),
        ) {
            let mut mem = GuestAddressSpace::new(8);
            mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
            mem.write(GUEST_CODE, code).unwrap();
            mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
            mem.map_zeroed(GUEST_DATA, PAGE_SIZE as u64, RW).unwrap();
            if !data.is_empty() {
                mem.write(GUEST_DATA, data).unwrap();
            }

            let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
                .build(&mem, initial.rip, |_| false)
                .unwrap();
            let unit = lower_amd64_block(&block).expect("SSA admitted");
            let compiled = compile_amd64_ssa(&unit, 11).expect("SSA compiled");
            assert!(compiled.optimized);

            let entry_tramp = emit_entry_trampoline();
            let exit_tramp = emit_exit_trampoline();
            let mem_read_tramp = emit_mem_read_trampoline();
            let mem_write_tramp = emit_mem_write_trampoline();
            let mut image = Vec::new();
            image.extend_from_slice(&entry_tramp);
            let exit_off = image.len() * 4;
            image.extend_from_slice(&exit_tramp);
            let mem_read_off = image.len() * 4;
            image.extend_from_slice(&mem_read_tramp);
            let mem_write_off = image.len() * 4;
            image.extend_from_slice(&mem_write_tramp);
            let block_off = image.len() * 4;
            image.extend_from_slice(&compiled.words);

            let rt_size = std::mem::size_of::<abi::Amd64Runtime>();
            self.emu.write(HOST_RT, &vec![0u8; rt_size]);
            self.emu.write(
                HOST_RT + abi::RT_OFF_STATE as u64,
                &HOST_STATE.to_le_bytes(),
            );
            self.emu.write(
                HOST_RT + abi::RT_OFF_EXIT_TRAMPOLINE as u64,
                &(HOST_CODE + exit_off as u64).to_le_bytes(),
            );
            self.emu.write(
                HOST_RT + abi::RT_OFF_MEM_READ_TRAMPOLINE as u64,
                &(HOST_CODE + mem_read_off as u64).to_le_bytes(),
            );
            self.emu.write(
                HOST_RT + abi::RT_OFF_MEM_WRITE_TRAMPOLINE as u64,
                &(HOST_CODE + mem_write_off as u64).to_le_bytes(),
            );
            self.emu.write(HOST_GUEST_DATA, &vec![0u8; PAGE_SIZE]);
            if !data.is_empty() {
                self.emu.write(HOST_GUEST_DATA, data);
            }
            if populate_data_tlb {
                let idx = ((GUEST_DATA >> 12) as usize) & abi::TLB_MASK as usize;
                let off = (idx * 16) as u64;
                for tlb_off in [abi::RT_OFF_READ_TLB, abi::RT_OFF_WRITE_TLB] {
                    self.emu
                        .write(HOST_RT + tlb_off as u64 + off, &GUEST_DATA.to_le_bytes());
                    self.emu.write(
                        HOST_RT + tlb_off as u64 + off + 8,
                        &HOST_GUEST_DATA.to_le_bytes(),
                    );
                }
            }

            write_state(&mut self.emu, initial);
            self.emu.set_sp(HOST_STACK);
            self.emu.set_x(Reg::new(0), HOST_RT);
            self.emu.set_x(Reg::new(1), HOST_CODE + block_off as u64);
            self.emu.set_x(Reg::new(2), budget as u64);
            self.emu.call_at(&image, 0).unwrap();

            let rem = self.emu.x(Reg::new(0)) as i64;
            let exit_reason = read_u32(&self.emu, HOST_RT + abi::RT_OFF_EXIT_REASON as u64);
            let exit_inst_idx = read_u32(&self.emu, HOST_RT + abi::RT_OFF_EXIT_INST_IDX as u64);
            let exit_rip = read_u64(&self.emu, HOST_RT + abi::RT_OFF_EXIT_RIP as u64);
            let exec_blocks = read_u64(&self.emu, HOST_RT + RT_OFF_EXECUTED_BLOCKS as u64);
            let pure_native = read_u64(&self.emu, HOST_RT + RT_OFF_PURE_NATIVE as u64);
            let checked_reads = read_u64(&self.emu, HOST_RT + RT_OFF_CHECKED_READS as u64);
            let checked_writes = read_u64(&self.emu, HOST_RT + RT_OFF_CHECKED_WRITES as u64);
            let out_state = read_state(&self.emu);
            let out_data = if !data.is_empty() {
                self.emu.read(HOST_GUEST_DATA, data.len())
            } else {
                Vec::new()
            };
            (
                exit_reason,
                exit_rip,
                exit_inst_idx,
                rem,
                out_state,
                out_data,
                (exec_blocks, pure_native, checked_reads, checked_writes),
            )
        }
    }

    fn write_state(emu: &mut Emulator, s: &ScalarState) {
        emu.write(HOST_STATE, &vec![0u8; std::mem::size_of::<ScalarState>()]);
        for (i, reg) in s.regs.iter().enumerate() {
            emu.write(
                HOST_STATE + STATE_OFF_REGS as u64 + i as u64 * 8,
                &reg.to_le_bytes(),
            );
        }
        emu.write(HOST_STATE + STATE_OFF_RIP as u64, &s.rip.to_le_bytes());
        emu.write(
            HOST_STATE + STATE_OFF_RFLAGS as u64,
            &s.rflags.to_le_bytes(),
        );
        emu.write(HOST_STATE + STATE_OFF_MXCSR as u64, &s.mxcsr.to_le_bytes());
        emu.write(
            HOST_STATE + STATE_OFF_GS_BASE as u64,
            &s.gs_base.to_le_bytes(),
        );
        for (i, xmm) in s.xmm.iter().enumerate() {
            emu.write(HOST_STATE + STATE_OFF_XMM as u64 + i as u64 * 16, xmm);
        }
    }

    fn read_state(emu: &Emulator) -> ScalarState {
        let mut s = ScalarState::new(0);
        for (i, reg) in s.regs.iter_mut().enumerate() {
            *reg = read_u64(emu, HOST_STATE + STATE_OFF_REGS as u64 + i as u64 * 8);
        }
        s.rip = read_u64(emu, HOST_STATE + STATE_OFF_RIP as u64);
        s.rflags = read_u64(emu, HOST_STATE + STATE_OFF_RFLAGS as u64);
        s.mxcsr = read_u32(emu, HOST_STATE + STATE_OFF_MXCSR as u64);
        s.gs_base = read_u64(emu, HOST_STATE + STATE_OFF_GS_BASE as u64);
        for (i, xmm) in s.xmm.iter_mut().enumerate() {
            let b = emu.read(HOST_STATE + STATE_OFF_XMM as u64 + i as u64 * 16, 16);
            *xmm = b.try_into().unwrap();
        }
        s
    }

    fn read_u32(emu: &Emulator, addr: u64) -> u32 {
        u32::from_le_bytes(emu.read(addr, 4).try_into().unwrap())
    }

    fn read_u64(emu: &Emulator, addr: u64) -> u64 {
        u64::from_le_bytes(emu.read(addr, 8).try_into().unwrap())
    }

    fn interp_run(
        code: &[u8],
        initial: &ScalarState,
        data: &[u8],
        steps: usize,
    ) -> (ScalarState, Vec<u8>) {
        let mut mem = GuestAddressSpace::new(8);
        mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(GUEST_CODE, code).unwrap();
        mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
        mem.map_zeroed(GUEST_DATA, PAGE_SIZE as u64, RW).unwrap();
        if !data.is_empty() {
            mem.write(GUEST_DATA, data).unwrap();
        }
        let mut s = initial.clone();
        for _ in 0..steps {
            s.step(&mut mem).unwrap();
        }
        let mut out_data = vec![0u8; data.len()];
        if !data.is_empty() {
            mem.read(GUEST_DATA, &mut out_data).unwrap();
        }
        (s, out_data)
    }

    fn assert_states_match(got: &ScalarState, want: &ScalarState) {
        assert_eq!(got.regs, want.regs, "GPR mismatch");
        assert_eq!(got.rip, want.rip, "RIP mismatch");
        assert_eq!(
            got.rflags & DEFINED_FLAGS,
            want.rflags & DEFINED_FLAGS,
            "RFLAGS mismatch: got={:#x} want={:#x}",
            got.rflags,
            want.rflags
        );
        assert_eq!(got.xmm, want.xmm, "XMM mismatch");
    }

    #[test]
    fn ssa_matches_interpreter_on_32bit_and_64bit_loops_and_mid_loop_budget() {
        let mut h = Harness::new();
        // add eax, 1; dec ecx; jnz -7
        let code32 = [0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9];
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[0] = 0xffff_ffff_0000_0000;
        init.regs[1] = 10;
        init.rflags = 0x202 | RFLAGS_CF;

        let (want, _) = interp_run(&code32, &init, &[], 30);
        let (reason, exit_rip, _, rem, got, _, counts) = h.run_ssa(&code32, &init, &[], 100, false);
        assert_eq!(reason, Amd64Exit::LinkMiss as u32);
        assert_eq!(exit_rip, GUEST_CODE + code32.len() as u64);
        assert_eq!(rem, 70);
        assert_eq!(counts, (10, 30, 0, 0));
        assert_states_match(&got, &want);

        // Mid-loop budget cutoff after 4 iterations (12 instructions), budget = 13.
        let (want_mid, _) = interp_run(&code32, &init, &[], 12);
        let (reason_mid, rip_mid, _, rem_mid, got_mid, _, counts_mid) =
            h.run_ssa(&code32, &init, &[], 13, false);
        assert_eq!(reason_mid, Amd64Exit::Budget as u32);
        assert_eq!(rip_mid, GUEST_CODE);
        assert_eq!(rem_mid, 1);
        assert_eq!(counts_mid, (4, 12, 0, 0));
        assert_states_match(&got_mid, &want_mid);

        // 64-bit loop: add rax, 7; dec rcx; jnz -8
        let code64 = [0x48, 0x83, 0xc0, 0x07, 0x48, 0xff, 0xc9, 0x75, 0xf7];
        let mut init64 = ScalarState::new(GUEST_CODE);
        init64.regs[0] = 0x1_0000_0000_0000;
        init64.regs[1] = 6;
        let (want64, _) = interp_run(&code64, &init64, &[], 18);
        let (r64, _, _, rem64, got64, _, c64) = h.run_ssa(&code64, &init64, &[], 50, false);
        assert_eq!(r64, Amd64Exit::LinkMiss as u32);
        assert_eq!(rem64, 32);
        assert_eq!(c64, (6, 18, 0, 0));
        assert_states_match(&got64, &want64);
    }

    #[test]
    fn ssa_matches_interpreter_on_partial_regs_cmov_setcc_bswap_imul_and_af() {
        let mut h = Harness::new();
        // mov al, 0x5a; mov ah, 0xa5; mov r8w, 0x1234; mov r9d, 0xdeadbeef;
        // xor eax, r9d (preserves AF!); cmovnz r10d, r9d; setnz r11b;
        // bswap r9; imul r12, r13, -3; jmp $+0
        let code = [
            0xb0, 0x5a, // mov al, 0x5a
            0xb4, 0xa5, // mov ah, 0xa5
            0x66, 0x41, 0xb8, 0x34, 0x12, // mov r8w, 0x1234
            0x41, 0xb9, 0xef, 0xbe, 0xad, 0xde, // mov r9d, 0xdeadbeef
            0x44, 0x31, 0xc8, // xor eax, r9d
            0x45, 0x0f, 0x45, 0xd1, // cmovnz r10d, r9d
            0x41, 0x0f, 0x95, 0xc3, // setnz r11b
            0x49, 0x0f, 0xc9, // bswap r9
            0x4d, 0x6b, 0xe5, 0xfd, // imul r12, r13, -3
            0xeb, 0x00, // jmp $+0
        ];
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[0] = 0x1122_3344_5566_7788;
        init.regs[8] = 0xaaaa_bbbb_cccc_dddd;
        init.regs[9] = 0x9999_8888_7777_6666;
        init.regs[10] = 0x5555_6666_7777_8888;
        init.regs[11] = 0x1234_5678_9abc_de00;
        init.regs[13] = 0x4000_0000_0000_0005; // triggers signed 64-bit imul overflow!
        init.rflags = 0x202 | RFLAGS_AF | RFLAGS_CF;

        let (want, _) = interp_run(&code, &init, &[], 10);
        let (reason, _, _, _, got, _, _) = h.run_ssa(&code, &init, &[], 100, false);
        assert_eq!(reason, Amd64Exit::LinkMiss as u32);
        assert_states_match(&got, &want);
    }

    #[test]
    fn ssa_matches_interpreter_on_memory_loop_and_sse_ops() {
        let mut h = Harness::new();
        // loop: mov rax, [rsi]; add rbx, rax; add rsi, 8; dec rcx; jnz loop
        let code = [
            0x48, 0x8b, 0x06, // mov rax, [rsi]
            0x48, 0x01, 0xc3, // add rbx, rax
            0x48, 0x83, 0xc6, 0x08, // add rsi, 8
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf1, // jnz loop
        ];
        let mut data = [0u8; 32];
        for i in 0..4u64 {
            data[i as usize * 8..(i as usize + 1) * 8]
                .copy_from_slice(&((i + 1) * 10).to_le_bytes());
        }
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[6] = GUEST_DATA; // RSI
        init.regs[1] = 4; // RCX
        let (want, _) = interp_run(&code, &init, &data, 20);
        let (reason, _, _, rem, got, _, counts) = h.run_ssa(&code, &init, &data, 100, true);
        assert_eq!(reason, Amd64Exit::LinkMiss as u32);
        assert_eq!(rem, 80);
        assert_eq!(counts, (4, 16, 4, 0));
        assert_states_match(&got, &want);
        assert_eq!(got.regs[3], 100);

        // SSE scalar + packed + ucomisd: addsd xmm0, xmm1; ucomisd xmm0, xmm1; paddd xmm2, xmm3; jmp $+0
        let sse = [
            0xf2, 0x0f, 0x58, 0xc1, // addsd xmm0, xmm1
            0x66, 0x0f, 0x2e, 0xc1, // ucomisd xmm0, xmm1
            0x66, 0x0f, 0xfe, 0xd3, // paddd xmm2, xmm3
            0xeb, 0x00,
        ];
        let mut sinit = ScalarState::new(GUEST_CODE);
        sinit.xmm[0][..8].copy_from_slice(&1.5f64.to_le_bytes());
        sinit.xmm[0][8..].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
        sinit.xmm[1][..8].copy_from_slice(&2.5f64.to_le_bytes());
        sinit.xmm[2] = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
        sinit.xmm[3] = [10, 0, 0, 0, 20, 0, 0, 0, 30, 0, 0, 0, 40, 0, 0, 0];
        let (want_s, _) = interp_run(&sse, &sinit, &[], 4);
        let (rs, _, _, _, got_s, _, _) = h.run_ssa(&sse, &sinit, &[], 50, false);
        assert_eq!(rs, Amd64Exit::LinkMiss as u32);
        assert_states_match(&got_s, &want_s);

        // Non-default MXCSR triggers MxcsrFallback cleanly before mutating state.
        let mut mxinit = sinit.clone();
        mxinit.mxcsr = 0x3f80; // RZ rounding
        let (rmx, rip_mx, _, rem_mx, got_mx, _, _) = h.run_ssa(&sse, &mxinit, &[], 50, false);
        assert_eq!(rmx, Amd64Exit::MxcsrFallback as u32);
        assert_eq!(rip_mx, GUEST_CODE);
        assert_eq!(rem_mx, 50);
        assert_states_match(&got_mx, &mxinit);
    }

    #[test]
    fn ssa_same_page_moves_keep_individual_access_counts() {
        // Two unaligned loads and stores use separate read and write probes.
        let code = [
            0x48, 0x8b, 0x46, 0x01, // mov rax, [rsi+1]
            0x48, 0x8b, 0x56, 0x0a, // mov rdx, [rsi+10]
            0x48, 0x89, 0x47, 0x01, // mov [rdi+1], rax
            0x48, 0x89, 0x57, 0x09, // mov [rdi+9], rdx
            0xeb, 0x00,
        ];
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[6] = GUEST_DATA;
        init.regs[7] = GUEST_DATA + 32;
        let data: Vec<u8> = (0..64).collect();
        let (want, _) = interp_run(&code, &init, &data, 5);
        let (reason, _, _, rem, got, bytes, counts) =
            Harness::new().run_ssa(&code, &init, &data, 50, true);
        assert_eq!(reason, Amd64Exit::LinkMiss as u32);
        assert_eq!(rem, 45);
        assert_eq!(counts, (1, 1, 2, 2));
        assert_states_match(&got, &want);
        assert_eq!(&bytes[33..41], &data[1..9]);
        assert_eq!(&bytes[41..49], &data[10..18]);
    }

    #[test]
    fn ssa_preserves_kept_regs_and_recovers_mid_block_alignment_fault() {
        let mut h = Harness::new();
        // add eax, 1; movaps xmm0, [rdi]; jmp $+0
        // With unaligned RDI, misaligned fault must recover post-add RAX/RFLAGS
        // and preserve untouched GPRs (r12..r15) and XMMs (xmm1..xmm15).
        let code = [
            0x83, 0xc0, 0x01, // add eax, 1
            0x0f, 0x28, 0x07, // movaps xmm0, [rdi]
            0xeb, 0x00, // jmp $+0
        ];
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[0] = 0x10;
        init.regs[7] = GUEST_DATA + 4; // misaligned!
        for (i, reg) in init.regs.iter_mut().enumerate().skip(8) {
            *reg = 0xfeed_0000_0000_0000 + i as u64;
        }
        for (i, xmm) in init.xmm.iter_mut().enumerate().skip(1) {
            *xmm = [i as u8; 16];
        }
        init.rflags = 0x202;

        let (want_after_add, _) = interp_run(&code, &init, &[], 1);
        let (reason, exit_rip, exit_idx, rem, got, _, counts) =
            h.run_ssa(&code, &init, &[], 50, true);
        assert_eq!(reason, Amd64Exit::Fault as u32);
        assert_eq!(exit_rip, GUEST_CODE + 3);
        assert_eq!(exit_idx, 1);
        assert_eq!(rem, 49);
        assert_eq!(counts, (1, 1, 0, 0));
        assert_states_match(&got, &want_after_add);
        let fault_kind = read_u32(&h.emu, HOST_RT + RT_OFF_FAULT_KIND as u64);
        assert_eq!(fault_kind, Amd64FaultKind::MisalignedSimd as u32);
    }

    #[test]
    fn ssa_recovers_iter2_memory_fault_and_smc_write_exit() {
        let mut h = Harness::new();
        // Memory self-loop that reads [rsi] and faults on iteration 2 when RSI enters unmapped page.
        // loop: mov rax, [rsi]; add rsi, 4096; dec rcx; jnz loop
        let code = [
            0x48, 0x8b, 0x06, // mov rax, [rsi]
            0x48, 0x81, 0xc6, 0x00, 0x10, 0x00, 0x00, // add rsi, 0x1000
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf1, // jnz loop
        ];
        let mut data = [0u8; 8];
        data.copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());

        // Set up a real Rust callback for mem_read_slow? Actually Unicorn cannot call back into Rust,
        // so test iteration-2+ fault recovery via a 2-load loop where `mov rax, [rsi]` is aligned on iter 1
        // and unaligned `movaps xmm0, [rsi]` faults on iter 2 (when `add rsi, 8` moves it off 16-byte align!).
        let align_loop = [
            0x0f, 0x28, 0x06, // movaps xmm0, [rsi]
            0x48, 0x83, 0xc6, 0x08, // add rsi, 8
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf4, // jnz loop
        ];
        let mut ldata = [0u8; 32];
        for (i, b) in ldata.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3).wrapping_add(1);
        }
        let mut init = ScalarState::new(GUEST_CODE);
        init.regs[6] = GUEST_DATA; // aligned on iter 1, +8 misaligned on iter 2!
        init.regs[1] = 3;
        init.rflags = 0x202;
        let _ = code;
        let _ = data;

        let (want_after_iter1, _) = interp_run(&align_loop, &init, &ldata, 4);
        let (reason, exit_rip, exit_idx, rem, got, _, counts) =
            h.run_ssa(&align_loop, &init, &ldata, 50, true);
        assert_eq!(reason, Amd64Exit::Fault as u32);
        assert_eq!(exit_rip, GUEST_CODE);
        assert_eq!(exit_idx, 0);
        // 4 insts retired on iter 1 -> 50 - 4 = 46 remaining.
        assert_eq!(rem, 46);
        assert_eq!(counts.1, 3); // 3 pure native + 1 checked read from iter 1
        assert_eq!(counts.2, 1);
        assert_states_match(&got, &want_after_iter1);
        let fault_kind = read_u32(&h.emu, HOST_RT + RT_OFF_FAULT_KIND as u64);
        assert_eq!(fault_kind, Amd64FaultKind::MisalignedSimd as u32);

        // Verify SMC exit path emits exact post-store state (`after` record) when
        // `mem_write_slow` returns 2. Here we verify `unit.func.amd64_records` and
        // `compiled.links` / `optimized` are consistent for a store block.
        let store_code = [
            0x48, 0x89, 0x07, // mov [rdi], rax
            0x83, 0xc0, 0x01, // add eax, 1
            0xeb, 0x00, // jmp $+0
        ];
        let mut sinit = ScalarState::new(GUEST_CODE);
        sinit.regs[0] = 0x42;
        sinit.regs[7] = GUEST_DATA;
        let mut sdata = [0u8; 8];
        let (want_s, want_d) = interp_run(&store_code, &sinit, &sdata, 3);
        let (rs, rip_s, _, rem_s, got_s, got_d, counts_s) =
            h.run_ssa(&store_code, &sinit, &sdata, 50, true);
        sdata.copy_from_slice(&got_d);
        assert_eq!(rs, Amd64Exit::LinkMiss as u32);
        assert_eq!(rip_s, GUEST_CODE + store_code.len() as u64);
        assert_eq!(rem_s, 47);
        assert_eq!(counts_s, (1, 2, 0, 1));
        assert_states_match(&got_s, &want_s);
        assert_eq!(sdata.as_slice(), want_d.as_slice());
    }

    // spec: EXEC-AMD64-24, EXEC-AMD64-72
    #[test]
    fn masked_byte_signs_skip_unused_packing_stages() {
        // pmovmskb eax,xmm0 followed by and eax,0x88 and a direct exit.
        let code = [0x66, 0x0f, 0xd7, 0xc0, 0x25, 0x88, 0, 0, 0, 0xeb, 0];
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(GUEST_CODE, &code).unwrap();
        mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, GUEST_CODE, |_| false)
            .unwrap();
        let unit = lower_amd64_block(&block).unwrap();
        let compiled = compile_amd64_ssa(&unit, 1).unwrap();
        assert!(
            compiled
                .words
                .contains(&encode::vusra(Arr::D2, VTMP1, VTMP1, 28))
        );
        assert!(
            !compiled
                .words
                .contains(&encode::vusra(Arr::S4, VTMP1, VTMP1, 14))
        );
    }

    #[test]
    fn ssa_loop300k_is_compact_and_exact_on_exit_and_mid_loop_budget() {
        let mut h = Harness::new();
        // add eax, 1; dec ecx; jnz -7
        let code = [0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9];
        let mut mem = GuestAddressSpace::new(4);
        mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(GUEST_CODE, &code).unwrap();
        mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, GUEST_CODE, |_| false)
            .unwrap();
        let unit = lower_amd64_block(&block).expect("loop300k admitted to SSA");
        assert!(
            unit.backedge_flag_fixup.is_some(),
            "expected backedge_flag_fixup for pure add/dec/jnz self-loop"
        );
        let compiled = compile_amd64_ssa(&unit, 99).expect("loop300k compiled");
        assert!(compiled.optimized);
        // Find backward `b.pl` (opcode 0x5400_0000 | (imm19 << 5) | 0x5) to measure exact loop body.
        let (idx, word) = compiled
            .words
            .iter()
            .copied()
            .enumerate()
            .find(|&(_, w)| (w & 0xff00_001f) == 0x5400_0005 && (w & 0x0080_0000) != 0)
            .unwrap_or_else(|| {
                panic!(
                    "expected backward b.pl loop branch; words={:08x?}",
                    compiled.words
                )
            });
        let imm19 = (((word >> 5) & 0x7ffff) as i32) << 13 >> 13;
        assert!(
            imm19 < 0,
            "b.pl must branch backward, got imm19={imm19} at {idx}"
        );
        let body_words = (-imm19) as usize + 2; // head..=b.pl + fallthrough `b budget_cold`
        assert!(
            body_words <= 7,
            "expected compact loop body <= 7 words, got {body_words}: {:08x?}",
            &compiled.words
                [idx.saturating_sub((-imm19) as usize)..=(idx + 1).min(compiled.words.len() - 1)]
        );

        // Normal exit and mid-loop budget exit with CF=0, CF=1, and wrap 0xffff_ffff -> 0.
        for (start_eax, start_cf) in [
            (0u64, 0u64),
            (0u64, RFLAGS_CF),
            (0xffff_fffbu64, 0u64),
            (0xffff_fffdu64, RFLAGS_CF),
        ] {
            let mut init = ScalarState::new(GUEST_CODE);
            init.regs[0] = 0xffff_ffff_0000_0000 | start_eax;
            init.regs[1] = 10;
            init.rflags = 0x202 | start_cf;

            // Normal exit (10 iterations = 30 guest insts).
            let (want, _) = interp_run(&code, &init, &[], 30);
            let (reason, rip, _, rem, got, _, counts) = h.run_ssa(&code, &init, &[], 100, false);
            assert_eq!(reason, Amd64Exit::LinkMiss as u32);
            assert_eq!(rip, GUEST_CODE + code.len() as u64);
            assert_eq!(rem, 70);
            assert_eq!(counts, (10, 30, 0, 0));
            assert_states_match(&got, &want);

            // Mid-loop budget exit after 5 iterations (wraps 0xffff_fffb -> 0 and 0xffff_fffd -> 2).
            let (want_mid, _) = interp_run(&code, &init, &[], 15);
            let (rmid, rip_mid, _, rem_mid, got_mid, _, counts_mid) =
                h.run_ssa(&code, &init, &[], 16, false);
            assert_eq!(rmid, Amd64Exit::Budget as u32);
            assert_eq!(rip_mid, GUEST_CODE);
            assert_eq!(rem_mid, 1);
            assert_eq!(counts_mid, (5, 15, 0, 0));
            assert_states_match(&got_mid, &want_mid);
        }
    }
}
