//! Block-order linear scan. Record reads extend lifetimes to every possible
//! recovery, but do not by themselves earn a register. Each value weighs its
//! definition and executed uses, eight times more per enclosing loop; without
//! a free register, the lightest value is spilled, the one that ends last
//! among equals, so values that inner loops use keep their registers.
//! Positions follow reverse postorder, which keeps side paths and exits next
//! to their branches. Integer constants come last: one takes a register
//! that stays free for its whole life, or is rebuilt at its uses. Spill
//! cells are reused once their values are dead.

use super::{
    D, E, End, F, Func, Host, Op, RecordId, Reg, T, Type, VReg, Value, VecOp, W, X, int_immediate,
    loops,
};
use crate::translate::opt::ir::IntUnary;
use std::collections::BTreeSet;

pub(super) struct Allocation {
    pub locations: Vec<Host>,
    pub regions: Vec<RecordId>,
    pub spill_cells: usize,
    /// Values spilled due to register pressure (excludes `Op::Snapshot`).
    pub spills: usize,
    /// Vector/FP (`F64`/`V128`) values spilled due to register pressure.
    pub vector_spills: usize,
    pub defs: Vec<Option<Op>>,
    /// SSA definitions in Host::Flags index order.
    pub flag_defs: Vec<usize>,
}

// spec: A64-OPT-6, A64-OPT-7
pub(super) fn allocate(
    func: &Func,
    inline: bool,
    resident: bool,
    batches: &[loops::Batch],
) -> Allocation {
    // Resident access and probation calls use LR while allocated values are live.
    let reserved = |r| {
        [9, 16, 17, 18, 28, 29].contains(&r)
            || (inline || !batches.is_empty()) && r <= 5
            || resident && matches!(r, 27 | 30)
    };
    let vectors = if inline { E.number() as u8 } else { 29 };
    allocate_with(func, &reserved, vectors, inline, resident, batches, &[])
}

/// Register-allocate an AMD64 SSA `Func` over the 16 resident GPR slots
/// (`x6..=x13`, `x19..=x26`) and vector registers `v0..=v15`, `v20..=v31`,
/// reserving `x0..=x5`, `x14..=x18`, `x27..=x30`, and `v16..=v19`.
pub(crate) fn allocate_amd64(func: &Func) -> Allocation {
    let reserved = |r| matches!(r, 0..=5 | 14..=18 | 27..=30);
    let mut pre_hints: Vec<(usize, Host)> = Vec::new();
    for (&p, &src) in func.blocks[0].params.iter().zip(&func.entry) {
        match src {
            super::super::ir::Source::Reg64(i) if i < 16 => {
                pre_hints.push((
                    p.0 as usize,
                    Host::Register(crate::translate::lower::amd64::abi::gpr_reg(i)),
                ));
            }
            super::super::ir::Source::Xmm(i) if i < 16 => {
                pre_hints.push((p.0 as usize, Host::Vector(VReg::new(i))));
            }
            _ => {}
        }
    }
    // Linked AMD64 blocks pass architectural values in fixed registers.
    // Prefer producing exit values directly there when the register is
    // free. Entry identities keep first choice and loops retain their
    // backedge preferences. Fault snapshots do not constrain this hint.
    if func.amd64_backedge_record.is_none() {
        use crate::translate::lower::amd64::abi::{gpr_reg, xmm_reg};
        use crate::translate::opt::recovery::Location;
        for block in &func.blocks {
            let End::Exit(id) = block.end else { continue };
            let record = &func.amd64_records[id.0 as usize];
            for (i, loc) in record.regs.iter().enumerate() {
                if let Some(Location::At(v)) = loc
                    && func.kept_gpr & (1 << i) == 0
                {
                    pre_hints.push((v.0 as usize, Host::Register(gpr_reg(i as u8))));
                }
            }
            for (i, loc) in record.xmm.iter().enumerate() {
                if let Some(Location::At(v)) = loc
                    && func.kept_xmm & (1 << i) == 0
                {
                    pre_hints.push((v.0 as usize, Host::Vector(xmm_reg(i as u8))));
                }
            }
        }
    }
    allocate_with(func, &reserved, 32, false, false, &[], &pre_hints)
}

fn allocate_with(
    func: &Func,
    reserved: &dyn Fn(u8) -> bool,
    mut vectors: u8,
    _inline: bool,
    resident: bool,
    batches: &[loops::Batch],
    pre_hints: &[(usize, Host)],
) -> Allocation {
    let is_amd64 = func.guest_mode == adv_cpu_core::GuestMode::Amd64;
    let n = func.types.len();
    let mut operations = vec![None; n];
    if !batches.is_empty() {
        vectors = vectors.min(16);
    }
    let mut constants = vec![None; n];
    let mut hints = vec![Vec::new(); n];
    for data in &func.blocks {
        for &(result, op) in &data.insts {
            if !is_amd64 {
                match op {
                    Op::SseInput { packed: true, .. }
                    | Op::SsePackedFp { .. }
                    | Op::SseMinMax { .. }
                    | Op::SseSqrt { .. }
                    | Op::SseConvert { .. } => vectors = vectors.min(F.number() as u8),
                    Op::FpValidate { .. } | Op::X87Arith { .. } | Op::X87RoundC1 { .. } => {
                        vectors = vectors.min(E.number() as u8);
                    }
                    Op::Vec(VecOp::LessF64 | VecOp::MulAddBytes | VecOp::MulHighRound, ..)
                    | Op::SsePackedToInt { .. }
                    | Op::VecDeintLoad { .. } => {
                        vectors = vectors.min(D.number() as u8);
                    }
                    _ => {}
                }
            }
            if let Some(v) = result {
                operations[v.0 as usize] = Some(op);
                if let Op::Constant(_, bits) = op {
                    constants[v.0 as usize] = Some(bits);
                }
                if is_amd64 {
                    match op {
                        Op::IntUnary(
                            IntUnary::Low32 | IntUnary::ZeroExtend32 | IntUnary::Widen,
                            a,
                        )
                        | Op::Int(_, a, _)
                        | Op::Vec(_, a, _)
                        | Op::VecUnary(_, a)
                        | Op::VecFp { a, .. }
                        | Op::SseConvert { a, .. }
                        | Op::SseMinMax { a, .. }
                        | Op::SseSqrt { a, .. } => {
                            hints[v.0 as usize].push(a);
                            hints[a.0 as usize].push(v);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    // Backedges get first choice, in both directions: the argument may be
    // allocated later than its parameter and can reuse its dying register.
    for backedge in [true, false] {
        for (b, data) in func.blocks.iter().enumerate() {
            for target in data
                .end
                .targets()
                .filter(|t| (t.block.0 as usize <= b) == backedge)
            {
                for (&p, &a) in func.blocks[target.block.0 as usize]
                    .params
                    .iter()
                    .zip(&target.args)
                {
                    hints[p.0 as usize].push(a);
                    hints[a.0 as usize].push(p);
                }
            }
        }
    }
    let mut regions = vec![None; func.blocks.len()];
    regions[0] = Some(func.blocks[0].head.unwrap().record);
    let mut work = vec![0];
    while let Some(b) = work.pop() {
        let data = &func.blocks[b];
        let mut region = data.head.map_or(regions[b].unwrap(), |h| h.record);
        regions[b] = Some(region);
        for (_, op) in &data.insts {
            if let Op::Store { after, .. } = op {
                region = *after;
            }
        }
        for target in data.end.targets() {
            let t = target.block.0 as usize;
            if regions[t].is_none() {
                regions[t] = Some(func.blocks[t].head.map_or(region, |h| h.record));
                work.push(t);
            }
        }
    }
    let regions: Vec<_> = regions
        .into_iter()
        .map(|r| r.unwrap_or(RecordId(0)))
        .collect();
    let depth = loop_depth(func);
    let mut weight = vec![0u64; n];
    let mut starts = vec![usize::MAX; n];
    let mut ends = vec![0; n];
    let mut hot = vec![false; n];
    let mut block_start = vec![0; func.blocks.len()];
    let mut block_end = vec![0; func.blocks.len()];
    let mut uses = vec![BTreeSet::new(); func.blocks.len()];
    let mut defs = uses.clone();
    let mut position = 0;
    for b in sequence(func) {
        let data = &func.blocks[b];
        block_start[b] = position;
        let mut region = regions[b];
        let scale = 8u64.pow(depth[b].min(6));
        for &p in &data.params {
            starts[p.0 as usize] = position;
            ends[p.0 as usize] = position;
            weight[p.0 as usize] += scale;
            defs[b].insert(p);
        }
        let mut read = |v: Value, pos: usize, warm: bool, immediate: bool| {
            let mut leaves = Vec::new();
            super::super::recovery::leaves_of(v, &operations, immediate, &mut leaves);
            for (v, immediate) in leaves {
                let i = v.0 as usize;
                ends[i] = ends[i].max(pos);
                hot[i] |= warm && !(immediate && constants[i].is_some());
                weight[i] += if warm { scale } else { 0 };
                if !defs[b].contains(&v) {
                    uses[b].insert(v);
                }
            }
        };
        if !is_amd64 {
            for v in func.records[region.0 as usize].uses() {
                read(v, position, false, false);
            }
        }
        if let Some(batch) = batches
            .iter()
            .find(|batch| batch.loop_.head.0 as usize == b)
        {
            for v in batch.inputs() {
                read(v, position, true, false);
            }
        }
        for (result, op) in &data.insts {
            position += 2;
            if !matches!(op, Op::Flags { kind, .. } if !kind.floating()) {
                for v in op.uses() {
                    // Scalar SSE cold checks still need the original inputs.
                    let position = position + usize::from(resident && matches!(op, Op::Fp32(..)));
                    let is_fp_zero_imm = constants[v.0 as usize].is_some_and(|bits| match *op {
                        Op::Flags { kind, width, b, .. } if kind.floating() && b == v => {
                            let single = kind != super::FlagKind::X87CompareFold && width == 32;
                            if single {
                                ((bits as u32) & 0x7fff_ffff) == 0
                            } else {
                                ((bits as u64) & 0x7fff_ffff_ffff_ffff) == 0
                            }
                        }
                        Op::X87Compare { b, .. } if b == v => {
                            ((bits as u64) & 0x7fff_ffff_ffff_ffff) == 0
                        }
                        _ => false,
                    });
                    read(
                        v,
                        position,
                        true,
                        is_fp_zero_imm
                            || constants[v.0 as usize].is_some_and(|bits| matches!(*op, Op::Int(kind, _, b) if b == v && int_immediate(kind, if func.ty(v) == Type::I64 { X } else { W }, T, T, bits as u64).is_some())),
                    );
                }
            }
            if op.can_fail() {
                let record = if is_amd64 {
                    match op {
                        Op::Load { pc, .. }
                        | Op::Store { pc, .. }
                        | Op::Amd64ExitIf { pc, .. }
                        | Op::Aligned { pc, .. } => {
                            func.amd64_fault_records.get(pc).copied().unwrap_or(region)
                        }
                        _ => region,
                    }
                } else {
                    match op {
                        Op::FrameDisjoint { record, .. } => *record,
                        _ => region,
                    }
                };
                if is_amd64 {
                    for v in func.amd64_records[record.0 as usize].uses() {
                        read(v, position + 1, false, false);
                    }
                } else {
                    for v in func.records[record.0 as usize].uses() {
                        read(v, position + 1, false, false);
                    }
                }
            }
            if let Op::Store { after, .. } | Op::Amd64StackGuard { after, .. } = op {
                if is_amd64 {
                    for v in func.amd64_records[after.0 as usize].uses() {
                        read(v, position + 1, false, false);
                    }
                }
                if matches!(op, Op::Store { .. }) {
                    region = *after;
                }
            }
            // Definitions are added below, after collecting the block's uses.
            if let Some(v) = result {
                starts[v.0 as usize] = position + 1;
            }
        }
        position += 2;
        for target in data.end.targets() {
            for &v in &target.args {
                read(v, position, true, false);
            }
            if is_amd64
                && target.charge > 0
                && let Some(rec) = func.amd64_backedge_record
            {
                for v in func.amd64_records[rec.0 as usize].uses() {
                    read(v, position, false, false);
                }
            }
        }
        match data.end {
            End::Branch { cond, .. } => {
                read(cond, position, true, false);
                if let Some(Op::Test { flags, .. }) = operations[cond.0 as usize] {
                    read(flags, position, true, false);
                }
            }
            End::Exit(id) => {
                if is_amd64 {
                    for v in func.amd64_records[id.0 as usize].uses() {
                        read(v, position, false, false);
                    }
                } else {
                    for v in func.records[id.0 as usize].uses() {
                        read(v, position, false, false);
                    }
                }
            }
            _ => {}
        }
        // SSA local definitions never belong to live-in, even if used later.
        defs[b].extend(data.insts.iter().filter_map(|(r, _)| *r));
        for v in data.insts.iter().filter_map(|(r, _)| *r) {
            weight[v.0 as usize] += scale;
        }
        uses[b].retain(|v| !defs[b].contains(v));
        block_end[b] = position;
        position += 1;
    }
    let mut live_in = uses.clone();
    let mut live_out = vec![BTreeSet::new(); func.blocks.len()];
    loop {
        let mut changed = false;
        for b in (0..func.blocks.len()).rev() {
            let out: BTreeSet<_> = func.blocks[b]
                .end
                .targets()
                .flat_map(|t| live_in[t.block.0 as usize].iter().copied())
                .collect();
            let incoming: BTreeSet<_> = uses[b]
                .union(&out.difference(&defs[b]).copied().collect())
                .copied()
                .collect();
            changed |= incoming != live_in[b] || out != live_out[b];
            live_in[b] = incoming;
            live_out[b] = out;
        }
        if !changed {
            break;
        }
    }
    for b in 0..func.blocks.len() {
        for &v in &live_in[b] {
            starts[v.0 as usize] = starts[v.0 as usize].min(block_start[b]);
            ends[v.0 as usize] = ends[v.0 as usize].max(block_start[b]);
        }
        for &v in &live_out[b] {
            ends[v.0 as usize] = ends[v.0 as usize].max(block_end[b]);
        }
    }
    for i in 0..n {
        if starts[i] != usize::MAX {
            ends[i] = ends[i].max(starts[i]);
        }
    }
    let mut order: Vec<_> = (0..n).collect();
    order.sort_by_key(|&i| starts[i]);
    // Registers held until an end, and spill cells free from an end on.
    let mut active: Vec<(usize, Host, usize)> = Vec::new();
    let mut aliased = vec![false; n];
    let mut alias_root: Vec<usize> = (0..n).collect();
    let mut cells: Vec<(usize, u32)> = Vec::new();
    let mut locations = vec![Host::Constant(0); n];
    let mut flag_defs = Vec::new();
    let mut slots = 0;
    let mut spills = 0usize;
    let mut vector_spills = 0usize;
    let mut spill = |i: usize, val_end: usize, cells: &mut Vec<(usize, u32)>| {
        let cell = match cells.iter().position(|&(end, _)| end < starts[i]) {
            Some(k) => cells.swap_remove(k).1,
            None => {
                slots += 1;
                slots - 1
            }
        };
        cells.push((val_end, cell));
        Host::Spill(cell, func.types[i])
    };
    // x14 already holds entry RFLAGS and is reserved until publication.
    // Keeping the incoming flags there leaves a general register available
    // for values needed by memory recovery records.
    let entry_flags = if is_amd64 {
        func.blocks[0]
            .params
            .iter()
            .zip(&func.entry)
            .find_map(|(v, src)| {
                matches!(src, super::super::ir::Source::Eflags).then_some(v.0 as usize)
            })
    } else {
        None
    };
    let mut writable_gprs = 0u32;
    if is_amd64 {
        for i in 0..16 {
            if func.kept_gpr & (1 << i) == 0 {
                let reg = crate::translate::lower::amd64::abi::gpr_reg(i);
                writable_gprs |= 1 << reg.number();
            }
        }
    }
    for i in order {
        if entry_flags == Some(i) {
            locations[i] = Host::Register(crate::translate::lower::amd64::abi::RFLAGS_REG);
            continue;
        }
        active.retain(|&(end, ..)| end >= starts[i]);
        if matches!(operations[i], Some(Op::Snapshot(_))) {
            locations[i] = spill(i, ends[i], &mut cells);
            continue;
        }
        if matches!(operations[i], Some(Op::Flags { .. })) {
            locations[i] = Host::Flags(flag_defs.len() as u32);
            flag_defs.push(i);
            continue;
        }
        if let Some(bits) = constants[i]
            && (!hot[i] || matches!(func.types[i], Type::I32 | Type::I64))
        {
            locations[i] = Host::Constant(bits);
            continue;
        }
        if is_amd64 {
            let alias_src = match operations[i] {
                Some(Op::IntUnary(IntUnary::Low32, src)) if func.types[i] == Type::I32 => Some(src),
                Some(Op::IntUnary(uop, src))
                    if func.types[src.0 as usize] == Type::I32
                        && super::amd64::redundant_extension(uop, operations[src.0 as usize]) =>
                {
                    Some(src)
                }
                _ => None,
            };
            if let Some(src) = alias_src
                && let Host::Register(r) = locations[src.0 as usize]
                && !reserved(r.number() as u8)
                && let Some(pos) = active
                    .iter()
                    .position(|&(_, held, _)| held == Host::Register(r))
                && alias_root[active[pos].2] == alias_root[src.0 as usize]
            {
                let holder = active[pos].2;
                let new_end = active[pos].0.max(ends[i]);
                active[pos].0 = new_end;
                ends[holder] = ends[holder].max(new_end);
                aliased[holder] = true;
                alias_root[i] = alias_root[src.0 as usize];
                locations[i] = Host::Register(r);
                continue;
            }
        }
        let vector = matches!(func.types[i], Type::F64 | Type::V128);
        let class = |loc: Host| matches!(loc, Host::Vector(_)) == vector;
        let pre_pref = pre_hints.iter().filter_map(|&(idx, h)| {
            if idx != i {
                return None;
            }
            match h {
                Host::Register(r) if !vector => Some(r.number() as u8),
                Host::Vector(r) if vector => Some(r.number() as u8),
                _ => None,
            }
        });
        let preferred_entry = pre_pref.clone().next();
        let preferences =
            pre_pref.chain(
                hints[i]
                    .iter()
                    .filter_map(|v| match locations[v.0 as usize] {
                        Host::Register(r) if !vector => Some(r.number() as u8),
                        Host::Vector(r) if vector => Some(r.number() as u8),
                        _ => None,
                    }),
            );
        let try_reg = |reg: u8| -> Option<Host> {
            if vector {
                if is_amd64 && matches!(reg, 16..=19) {
                    return None;
                }
                if reg >= vectors {
                    return None;
                }
            } else if reserved(reg) {
                return None;
            }
            let loc = if vector {
                Host::Vector(VReg::new(reg))
            } else {
                Host::Register(Reg::new(reg))
            };
            (!active.iter().any(|&(_, held, _)| held == loc)).then_some(loc)
        };
        let free = if vector && is_amd64 {
            // Prefer hinted architectural regs first; otherwise use scratch v20..=v31
            // before touching non-kept or kept architectural XMMs (v0..=v15).
            preferences
                .filter(|&r| Some(r) == preferred_entry || r >= 16 || func.kept_xmm & (1 << r) == 0)
                .chain(20..32u8)
                .chain((0..16u8).filter(|&r| (func.kept_xmm >> r) & 1 == 0))
                .chain((0..16u8).filter(|&r| (func.kept_xmm >> r) & 1 != 0))
                .find_map(try_reg)
        } else if is_amd64 {
            // A register the block writes needs no callee save. Only an
            // identity entry hint can use a kept register for free.
            preferences
                .filter(|&r| Some(r) == preferred_entry || writable_gprs & (1 << r) != 0)
                .chain((0..31u8).filter(|&r| writable_gprs & (1 << r) != 0))
                .chain(0..31u8)
                .find_map(try_reg)
        } else {
            preferences
                .chain(0..if vector { vectors } else { 31 })
                .find_map(try_reg)
        };
        if let Some(loc) = free {
            locations[i] = loc;
            active.push((ends[i], loc, i));
            continue;
        }
        // Without a free register, the lighter of the lightest held value
        // and this one keeps a spill cell for the rest of its life.
        let victim = active
            .iter()
            .enumerate()
            .filter(|&(_, &(_, held, h))| class(held) && !aliased[h])
            .min_by_key(|&(_, &(end, _, held))| (weight[held], std::cmp::Reverse(end)))
            .map(|(k, _)| k);
        match victim {
            Some(k) if (weight[active[k].2], ends[i]) < (weight[i], active[k].0) => {
                let (_, loc, held) = active.swap_remove(k);
                locations[held] = spill(held, ends[held], &mut cells);
                spills += 1;
                vector_spills += usize::from(vector);
                locations[i] = loc;
                active.push((ends[i], loc, i));
            }
            _ => {
                locations[i] = spill(i, ends[i], &mut cells);
                spills += 1;
                vector_spills += usize::from(vector);
            }
        }
    }
    // An integer constant takes a register only where one stays free for its
    // whole life; elsewhere it is rebuilt at its uses and never displaces a
    // variable.
    let mut held: Vec<Vec<(usize, usize)>> = vec![Vec::new(); 32];
    for (i, loc) in locations.iter().enumerate() {
        if let Host::Register(r) = loc {
            held[r.number() as usize].push((starts[i], ends[i]));
        }
    }
    let mut wanted: Vec<usize> = (0..n)
        .filter(|&i| {
            hot[i]
                && constants[i].is_some()
                && matches!(func.types[i], Type::I32 | Type::I64)
                && starts[i] <= ends[i]
        })
        .collect();
    wanted.sort_by_key(|&i| std::cmp::Reverse(weight[i]));
    for i in wanted {
        let free = (0..31u8).filter(|&r| !reserved(r)).find(|&r| {
            held[usize::from(r)]
                .iter()
                .all(|&(start, end)| end < starts[i] || ends[i] < start)
        });
        if let Some(r) = free {
            held[usize::from(r)].push((starts[i], ends[i]));
            locations[i] = Host::Register(Reg::new(r));
        }
    }
    Allocation {
        locations,
        regions,
        spill_cells: slots as usize,
        spills,
        vector_spills,
        defs: operations,
        flag_defs,
    }
}

/// Blocks in reverse postorder from block 0, the order positions follow:
/// a branch's side paths and exits come right after it, ahead of the code
/// that follows, so values they read are not held across unrelated code.
fn sequence(func: &Func) -> Vec<usize> {
    let count = func.blocks.len();
    let mut seen = vec![false; count];
    let mut post = Vec::with_capacity(count);
    let mut stack = vec![(0, false)];
    while let Some((b, done)) = stack.pop() {
        if done {
            post.push(b);
            continue;
        }
        if std::mem::replace(&mut seen[b], true) {
            continue;
        }
        stack.push((b, true));
        // The earliest target is explored first, so it finishes first and
        // comes after the others: those are the side paths and exits.
        let mut next: Vec<usize> = func.blocks[b]
            .end
            .targets()
            .map(|t| t.block.0 as usize)
            .filter(|&t| !seen[t])
            .collect();
        next.sort_unstable_by(|x, y| y.cmp(x));
        stack.extend(next.into_iter().map(|t| (t, false)));
    }
    post.reverse();
    post
}

/// How many loops enclose each block. A backedge goes to a block no later
/// in block order; its loop is what reaches the edge without passing the
/// target, unless that includes block 0, as when an appended path rejoins.
fn loop_depth(func: &Func) -> Vec<u32> {
    let count = func.blocks.len();
    let mut predecessors = vec![Vec::new(); count];
    for (b, data) in func.blocks.iter().enumerate() {
        for t in data.end.targets() {
            predecessors[t.block.0 as usize].push(b);
        }
    }
    let mut loops = std::collections::BTreeMap::<usize, Vec<bool>>::new();
    for (source, data) in func.blocks.iter().enumerate() {
        for head in data.end.targets().map(|t| t.block.0 as usize) {
            if head > source || head == 0 {
                continue;
            }
            let mut body = vec![false; count];
            body[head] = true;
            let mut work = vec![source];
            while let Some(b) = work.pop() {
                if !std::mem::replace(&mut body[b], true) {
                    work.extend(&predecessors[b]);
                }
            }
            if body[0] {
                continue;
            }
            let merged = loops.entry(head).or_insert_with(|| vec![false; count]);
            for (m, b) in merged.iter_mut().zip(body) {
                *m |= b;
            }
        }
    }
    (0..count)
        .map(|b| loops.values().filter(|body| body[b]).count() as u32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::ir::{BlockData, Head, IntOp, Source};
    use super::super::super::recovery::{IrRecord, Location};
    use super::*;

    fn empty_record(eip: u32) -> IrRecord {
        IrRecord {
            eip,
            refund: 0,
            regs: [None; 8],
            eflags: None,
            flag_groups: Vec::new(),
            x87: None,
            xmm: [None; 8],
            mmx: [None; 8],
            mmx_meta: None,
            frame: Vec::new(),
        }
    }

    // spec: A64-OPT-6, A64-OPT-7
    #[test]
    fn unused_def_spill_does_not_collide_with_evicted_live_value() {
        let mut func = Func::default();
        let entry_rec = func.record(empty_record(0x1000));
        func.blocks.push(BlockData {
            params: Vec::new(),
            insts: Vec::new(),
            end: End::Unset,
            head: Some(Head { record: entry_rec }),
            pcs: Vec::new(),
        });
        let b0 = super::super::Block(0);
        let p0 = func.param(b0, Type::I32);
        func.entry.push(Source::Reg(0));

        // Fill all 17 resident GP registers with long-lived values (weight 2: def + 1 warm use).
        let mut live = Vec::new();
        for _ in 0..17 {
            let v = func.push(b0, Op::Int(IntOp::Add, p0, p0)).unwrap();
            live.push(v);
        }

        // An unused snapshot always spills; an unused ALU result (weight 1) also spills
        // because every active register holds a weight >= 2 value.
        let dead_snap = func.push(b0, Op::Snapshot(p0)).unwrap();
        let dead_alu = func.push(b0, Op::Int(IntOp::Xor, p0, p0)).unwrap();

        // A heavier value (weight 5) forces eviction of one of the earlier-started `live` values.
        let hot = func.push(b0, Op::Int(IntOp::Add, p0, p0)).unwrap();
        let mut acc = hot;
        for _ in 0..4 {
            acc = func.push(b0, Op::Int(IntOp::Add, acc, hot)).unwrap();
        }
        // One warm use per `live` value at the end keeps their live ranges spanning `dead_*`.
        for &v in &live {
            acc = func.push(b0, Op::Int(IntOp::Add, acc, v)).unwrap();
        }

        let mut exit_rec = empty_record(0x1010);
        exit_rec.regs[0] = Some(Location::At(acc));
        for (i, &v) in live.iter().enumerate() {
            exit_rec.frame.push((i as i32 * 4, 4, Location::At(v)));
        }
        let exit_id = func.record(exit_rec);
        func.end(b0, End::Exit(exit_id));

        let alloc = allocate(&func, true, true, &[]);
        let dead_snap_loc = alloc.locations[dead_snap.0 as usize];
        let dead_alu_loc = alloc.locations[dead_alu.0 as usize];
        assert!(matches!(dead_snap_loc, Host::Spill(..)));
        assert!(matches!(dead_alu_loc, Host::Spill(..)));
        assert!(
            live.iter()
                .any(|v| matches!(alloc.locations[v.0 as usize], Host::Spill(..))),
            "expected at least one long-lived value to be evicted to a spill cell"
        );
        for &v in &live {
            let loc = alloc.locations[v.0 as usize];
            assert_ne!(
                loc, dead_snap_loc,
                "live value {v:?} must not share a spill cell with unused snapshot {dead_snap:?}"
            );
            assert_ne!(
                loc, dead_alu_loc,
                "live value {v:?} must not share a spill cell with unused def {dead_alu:?}"
            );
        }
    }

    // spec: A64-OPT-6, A64-OPT-7
    #[test]
    fn unused_def_register_does_not_collide_with_constant_register() {
        let mut func = Func::default();
        let entry_rec = func.record(empty_record(0x1000));
        func.blocks.push(BlockData {
            params: Vec::new(),
            insts: Vec::new(),
            end: End::Unset,
            head: Some(Head { record: entry_rec }),
            pcs: Vec::new(),
        });
        let b0 = super::super::Block(0);

        // A short-lived value frees its register before `c` starts, so the unused
        // definition below is the only holder of that register during `c`'s range.
        let k = func.push(b0, Op::Constant(Type::I32, 1)).unwrap();
        let early = func.push(b0, Op::Int(IntOp::Add, k, k)).unwrap();
        let _early_use = func.push(b0, Op::Int(IntOp::Add, early, k)).unwrap();

        let c = func.push(b0, Op::Constant(Type::I32, 0x1234_5678)).unwrap();
        let dead = func.push(b0, Op::Int(IntOp::Xor, k, k)).unwrap();

        // `c` stays live across `dead`, so its register must not be reused there.
        let last = func.push(b0, Op::Int(IntOp::Add, k, c)).unwrap();
        let mut exit_rec = empty_record(0x1010);
        exit_rec.regs[0] = Some(Location::At(last));
        let exit_id = func.record(exit_rec);
        func.end(b0, End::Exit(exit_id));

        let alloc = allocate(&func, true, true, &[]);
        let dead_loc = alloc.locations[dead.0 as usize];
        let const_loc = alloc.locations[c.0 as usize];
        assert!(matches!(dead_loc, Host::Register(_)));
        assert!(matches!(const_loc, Host::Register(_)));
        assert_ne!(
            const_loc, dead_loc,
            "constant {c:?} must not be assigned the register written by unused def {dead:?}"
        );
    }
}
