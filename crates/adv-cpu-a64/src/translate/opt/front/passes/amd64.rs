//! The passes of an AMD64 form. They share propagation and the head-flag
//! analysis with the i386 forms. Range contraction, SLP, slice guards and
//! i386 memory facts are left out: each has 32-bit or x87 reasoning in it.
//!
//! The reference defines every status flag of an AMD64 instruction, so an
//! undefined one keeps its actual producer: AF comes from before a logical
//! operation. No pass resets a prior that something observes.
use super::super::amd64::release;
use super::{
    Arch, BTreeMap, Block, End, FlagKind, FlagSet, Func, IntOp, IntUnary, IrRecord, Location, Op,
    Recipe, RecordId, Source, Type, Value, VecUnary, apply_aliases, constant, dead, definitions,
    disjoint_mod_page, head_flags, join, observed, propagate, reachable, significant,
    split_resident_checkpoints, targets_mut,
};
use crate::translate::opt::{ir::AddrWidth, verify::verify};

/// Values that hoisting may keep in registers across the loop.
const HOISTED: usize = 4;

/// Optimizes a form in place, and returns whether it is well formed. With
/// `leased` no access can fail, so only the charged heads and the exits
/// need a record.
pub(in crate::translate::opt::front) fn run_amd64(func: &mut Func, leased: bool) -> bool {
    debug_assert_eq!(func.arch, Arch::Amd64);
    settle(func);
    split_resident_checkpoints(func);
    let leased = leased && infallible(func);
    if leased {
        forget_regions(func);
        settle(func);
    }
    let demand = head_flags::prepare(func);
    if !entry_flags(func, &demand) {
        return false;
    }
    settle(func);
    join(func);
    settle(func);
    while forward(func, leased) {
        settle(func);
    }
    release(func);
    prune_priors(func);
    dead(func);
    hoist(func, false);
    dead(func);
    let checked = verify(func);
    debug_assert_eq!(checked, Ok(()));
    checked.is_ok()
}

/// Splits the charged arrivals of a form that only analysis reads.
pub(in crate::translate::opt::front) fn split_amd64(func: &mut Func) {
    settle(func);
    split_resident_checkpoints(func);
    settle(func);
}

/// Removes the loads that nothing uses and the checks of alignment, once
/// admission has their addresses.
/// Returns whether the form is still well formed.
pub(in crate::translate::opt::front) fn drop_loads(func: &mut Func) -> bool {
    loop {
        let mut used = vec![false; func.types.len()];
        let ops = func.blocks.iter().flat_map(|b| &b.insts);
        let args = func.blocks.iter().flat_map(|b| b.end.targets());
        for v in ops
            .flat_map(|(_, op)| op.uses())
            .chain(args.flat_map(|t| t.args.iter().copied()))
        {
            used[v.0 as usize] = true;
        }
        for v in func.records.iter().flat_map(IrRecord::uses) {
            used[v.0 as usize] = true;
        }
        let mut dropped = false;
        for block in &mut func.blocks {
            block.insts.retain(|&(r, op)| {
                let unused =
                    matches!(op, Op::Load { .. }) && r.is_some_and(|r| !used[r.0 as usize]);
                dropped |= unused;
                !unused && !matches!(op, Op::Aligned { .. })
            });
        }
        dead(func);
        if !dropped {
            return verify(func).is_ok();
        }
    }
}

fn settle(func: &mut Func) {
    loop {
        let mut changed = propagate(func);
        changed |= reachable(func);
        if !changed {
            return;
        }
    }
}

/// Whether nothing in the form fails once its accesses are granted.
fn infallible(func: &Func) -> bool {
    let mut ops = func.blocks.iter().flat_map(|b| &b.insts);
    ops.all(|(_, op)| match op {
        Op::Load { .. } | Op::Store { .. } | Op::Aligned { .. } => true,
        // Every exception is masked.
        op => op.floating() || !op.can_fail(),
    })
}

/// Empties the records that only a failure would read, so that they hold no
/// value live. The first head and every charged one still leave there.
fn forget_regions(func: &mut Func) {
    let mut charged = vec![false; func.blocks.len()];
    charged[0] = true;
    for t in func.blocks.iter().flat_map(|b| b.end.targets()) {
        charged[t.block.0 as usize] |= t.charge > 0;
    }
    let mut unused = Vec::new();
    for (block, charged) in func.blocks.iter().zip(charged) {
        unused.extend(block.head.filter(|_| !charged).map(|head| head.record));
        unused.extend(block.insts.iter().filter_map(|(_, op)| match *op {
            Op::Store { after, .. } => Some(after),
            _ => None,
        }));
    }
    for RecordId(id) in unused {
        let record = &mut func.records[id as usize];
        record.regs = [None; 8];
        record.xmm = [None; 8];
        record.eflags = None;
        for location in record.upper.iter_mut().flat_map(|u| u.locations_mut()) {
            *location = None;
        }
        record.frame.clear();
    }
}

/// Replaces every flags parameter by the entry's flags where each observed
/// flag comes from there on every arrival. Returns whether none is left: a
/// condition that joins two producers has no lowering.
fn entry_flags(func: &mut Func, demand: &[FlagSet]) -> bool {
    let entry = func.entry.iter().position(|&s| s == Source::Eflags);
    let base = func.blocks[0].params[entry.expect("built with one")];
    let defs = definitions(func);
    let observed = observed(func, &defs, Some(demand));
    let mut arrivals: BTreeMap<Value, Vec<Value>> = BTreeMap::new();
    for t in func.blocks.iter().flat_map(|b| b.end.targets()) {
        let params = &func.blocks[t.block.0 as usize].params;
        for (&p, &arg) in params.iter().zip(&t.args) {
            if func.ty(p) == Type::Flags {
                arrivals.entry(p).or_default().push(arg);
            }
        }
    }
    let traced = |mut v: Value, bits: FlagSet| {
        loop {
            if v == base || arrivals.contains_key(&v) || !bits.any(FlagSet::ALL) {
                return true;
            }
            let Some(Op::Flags {
                kind,
                width,
                b,
                prior: Some(prior),
                ..
            }) = defs[v.0 as usize]
            else {
                return false;
            };
            let count = constant(&defs, b);
            let (kept, _) = head_flags::dependence(Arch::Amd64, kind, width, count);
            if bits.minus(FlagSet::of_bits(kept)).any(FlagSet::ALL) {
                return false;
            }
            v = prior;
        }
    };
    // What a parameter observes, the parameters that feed it observe too, so
    // the arrivals of all of them together name the producers.
    let all = arrivals.iter().all(|(p, args)| {
        let bits = observed[p.0 as usize];
        args.iter().all(|&arg| traced(arg, bits))
    });
    if !all {
        return false;
    }
    let mut alias: Vec<Value> = (0..func.types.len() as u32).map(Value).collect();
    for &p in arrivals.keys() {
        alias[p.0 as usize] = base;
    }
    apply_aliases(func, &alias);
    for b in 1..func.blocks.len() {
        while let Some(i) = {
            let params = &func.blocks[b].params;
            params.iter().position(|&p| func.ty(p) == Type::Flags)
        } {
            func.blocks[b].params.remove(i);
            for block in &mut func.blocks {
                for t in targets_mut(&mut block.end) {
                    if t.block == Block(b as u32) {
                        t.args.remove(i);
                    }
                }
            }
        }
    }
    true
}

/// Whether constant operands of the operation fold with the reference's
/// arithmetic. The shared flag rules are those of 32-bit operands with an AF
/// that logical operations clear, and no condition reads AF.
pub(super) fn folds(op: Op) -> bool {
    !matches!(op, Op::Flags { .. } | Op::Test { .. })
}

/// The value of another type whose bits in `mask` are those of `v`, through
/// the extensions and merges that partial register writes make.
fn strip(defs: &[Option<Op>], types: &[Type], v: Value, mask: u64, want: Type) -> Option<Value> {
    let clear = |v: Value| match defs[v.0 as usize] {
        Some(Op::Int(IntOp::And, _, m)) => constant(defs, m).is_some_and(|m| m as u64 & mask == 0),
        _ => {
            let bits = significant(defs, v, 4);
            bits < 64 && mask & ((1 << bits) - 1) == 0
        }
    };
    let mut at = v;
    let mut found = None;
    loop {
        let next = match defs[at.0 as usize] {
            Some(Op::IntUnary(IntUnary::Low32 | IntUnary::Widen | IntUnary::SignWiden, a))
                if mask <= u64::from(u32::MAX) =>
            {
                a
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend8, a)) if mask <= 0xff => a,
            Some(Op::IntUnary(IntUnary::ZeroExtend16, a)) if mask <= 0xffff => a,
            Some(Op::Int(IntOp::And, a, m))
                if constant(defs, m).is_some_and(|m| mask & !(m as u64) == 0) =>
            {
                a
            }
            Some(Op::Int(IntOp::Or, a, b)) if clear(a) => b,
            Some(Op::Int(IntOp::Or, a, b)) if clear(b) => a,
            _ => return found,
        };
        if types[next.0 as usize] == want {
            found = Some(next);
        }
        at = next;
    }
}

/// An existing value that equals the result.
pub(super) fn same(op: Op, defs: &[Option<Op>], types: &[Type]) -> Option<Value> {
    match op {
        Op::IntUnary(IntUnary::Low32, a) => strip(defs, types, a, u64::from(u32::MAX), Type::I32),
        // A push and a pop return RSP to where it was.
        Op::Int(IntOp::Add | IntOp::Sub, a, _) if types[a.0 as usize] == Type::I64 => {
            let step = |op| match op {
                Op::Int(IntOp::Add, a, n) => Some((a, constant(defs, n)? as u64)),
                Op::Int(IntOp::Sub, a, n) => Some((a, (constant(defs, n)? as u64).wrapping_neg())),
                _ => None,
            };
            let (mut at, mut sum) = step(op)?;
            while sum != 0 {
                let (a, n) = step(defs[at.0 as usize]?)?;
                sum = sum.wrapping_add(n);
                at = a;
            }
            Some(at)
        }
        _ => None,
    }
}

/// The operation on an earlier value with the same relevant bits.
pub(super) fn simplify(op: Op, defs: &[Option<Op>], types: &[Type]) -> Option<Op> {
    match op {
        Op::IntUnary(kind, a) => {
            let mask = match kind {
                IntUnary::ZeroExtend8 | IntUnary::SignExtend8 => 0xff,
                IntUnary::ZeroExtend16 | IntUnary::SignExtend16 => 0xffff,
                _ => return None,
            };
            let a = strip(defs, types, a, mask, Type::I32)?;
            Some(Op::IntUnary(kind, a))
        }
        Op::Int(IntOp::And, a, m) => {
            let mask = constant(defs, m)? as u64;
            let ty = types[a.0 as usize];
            Some(Op::Int(IntOp::And, strip(defs, types, a, mask, ty)?, m))
        }
        _ => None,
    }
}

/// Forwards what a block stored to its later loads of the same bytes, and
/// under a lease what it loaded. An access between them of a possibly equal
/// address ends that. Returns whether it changed the form.
fn forward(func: &mut Func, leased: bool) -> bool {
    let defs = definitions(func);
    let mut alias: Vec<Value> = (0..func.types.len() as u32).map(Value).collect();
    let mut changed = false;
    // An address without a base is a constant one.
    let address = |v: Value| {
        let (base, offset) = AddrWidth::Bits64.affine(func, &defs, v);
        match constant(&defs, base) {
            Some(n) => (None, offset.wrapping_add(n as u64)),
            None => (Some(base), offset),
        }
    };
    let mut blocks = Vec::with_capacity(func.blocks.len());
    for block in &func.blocks {
        // Where, how many bytes, and a value that holds them low.
        let mut held: Vec<((Option<Value>, u64), u8, Value)> = Vec::new();
        let mut insts = block.insts.clone();
        for (result, op) in &mut insts {
            match *op {
                Op::Store {
                    addr, width, value, ..
                } => {
                    let at = address(addr);
                    held.retain(|&((base, offset), bytes, _)| {
                        // Two pages of the guest may show the same bytes.
                        base == at.0 && disjoint_mod_page(offset as u32, bytes, at.1 as u32, width)
                    });
                    held.push((at, width, value));
                }
                Op::Load {
                    ty, width, addr, ..
                } => {
                    let at = address(addr);
                    let known = held.iter().find(|h| h.0 == at && h.1 == width);
                    let Some(&(_, _, value)) = known else {
                        if leased {
                            held.push((at, width, result.expect("a load")));
                        }
                        continue;
                    };
                    let from = func.ty(value);
                    *op = match (width, from, ty) {
                        (1, Type::I32, Type::I32) => Op::IntUnary(IntUnary::ZeroExtend8, value),
                        (2, Type::I32, Type::I32) => Op::IntUnary(IntUnary::ZeroExtend16, value),
                        (4, Type::I32, Type::I32)
                        | (8, Type::I64, Type::I64)
                        | (16, Type::V128, Type::V128) => {
                            alias[result.expect("a load").0 as usize] = value;
                            changed = true;
                            continue;
                        }
                        (4, Type::I64, Type::I32) => Op::IntUnary(IntUnary::Low32, value),
                        // The bits above the stored half are not the load's.
                        (8, Type::V128, Type::V128) => Op::VecUnary(VecUnary::Low64, value),
                        (8, Type::V128, Type::I64)
                        | (8, Type::I64, Type::V128)
                        | (4, Type::V128, Type::I32)
                        | (4, Type::I32, Type::V128) => Op::Bits { to: ty, value },
                        _ => continue,
                    };
                    changed = true;
                }
                Op::FrameStore { .. } => held.clear(),
                _ => {}
            }
        }
        insts.retain(|(r, _)| r.is_none_or(|r| alias[r.0 as usize] == r));
        blocks.push(insts);
    }
    for (block, insts) in func.blocks.iter_mut().zip(blocks) {
        block.insts = insts;
    }
    if changed {
        apply_aliases(func, &alias);
    }
    changed
}

/// The status flags of each value that a condition, a record or a later
/// producer reads.
fn read_flags(func: &Func, defs: &[Option<Op>]) -> Vec<FlagSet> {
    let mut seen = vec![FlagSet::NONE; func.types.len()];
    let read = |seen: &mut Vec<FlagSet>, v: Value, bits: FlagSet| {
        let old = seen[v.0 as usize];
        seen[v.0 as usize] = old.or(bits);
        seen[v.0 as usize] != old
    };
    let mut record = |r: &IrRecord| {
        let covered = r.flag_groups.iter().fold(0, |all, g| all | g.mask);
        if let Some(Location::Recipe(Recipe::Eflags(v))) = r.eflags {
            read(&mut seen, v, FlagSet::ALL.minus(FlagSet::of_bits(covered)));
        }
        for v in r.flag_groups.iter().flat_map(|g| g.uses()) {
            read(&mut seen, v, FlagSet::ALL);
        }
    };
    for block in &func.blocks {
        let store = |(_, op): &(Option<Value>, Op)| match *op {
            Op::Store { after, .. } => Some(after),
            _ => None,
        };
        let exit = match block.end {
            End::Exit(id) => Some(id),
            _ => None,
        };
        let head = block.head.map(|head| head.record);
        let ids = block.insts.iter().filter_map(store).chain(exit).chain(head);
        for RecordId(id) in ids {
            record(&func.records[id as usize]);
        }
    }
    for (_, op) in func.blocks.iter().flat_map(|b| &b.insts) {
        if let Op::Test { flags, cond } = *op {
            read(&mut seen, flags, FlagSet::of(cond));
        }
    }
    // A producer follows its prior, but blocks come in no useful order.
    loop {
        let mut changed = false;
        for (v, def) in defs.iter().enumerate() {
            if let Some(Op::Flags {
                kind,
                width,
                b,
                prior: Some(prior),
                ..
            }) = *def
            {
                let count = constant(defs, b);
                let (always, wanted) = head_flags::needed(Arch::Amd64, kind, width, count);
                // ADC and SBB read their carry whenever something is read.
                let always = if seen[v].any(FlagSet::ALL) { always } else { 0 };
                let bits = seen[v].and(FlagSet::of_bits(wanted));
                changed |= read(&mut seen, prior, bits.or(FlagSet::of_bits(always)));
            }
        }
        if !changed {
            return seen;
        }
    }
}

/// Cuts each producer from flags before it that nothing reads, so that their
/// operands need no register.
fn prune_priors(func: &mut Func) {
    let defs = definitions(func);
    let seen = read_flags(func, &defs);
    let mut none = None;
    for b in 0..func.blocks.len() {
        for i in 0..func.blocks[b].insts.len() {
            let (
                Some(r),
                Op::Flags {
                    kind,
                    width,
                    b: count,
                    prior: Some(_),
                    ..
                },
            ) = func.blocks[b].insts[i]
            else {
                continue;
            };
            let count = constant(&defs, count);
            let (always, wanted) = head_flags::needed(Arch::Amd64, kind, width, count);
            let bits = seen[r.0 as usize].and(FlagSet::of_bits(wanted));
            if always != 0 && seen[r.0 as usize].any(FlagSet::ALL) || bits.any(FlagSet::ALL) {
                continue;
            }
            // Lowering takes no prior only from a producer that never has one.
            let complete = matches!(kind, FlagKind::Add | FlagKind::Sub | FlagKind::Negate);
            let cut = (!complete).then(|| *none.get_or_insert_with(|| func.value(Type::Flags)));
            if let Op::Flags { prior, .. } = &mut func.blocks[b].insts[i].1 {
                *prior = cut;
            }
        }
    }
    if let Some(none) = none {
        let entry = &mut func.blocks[0].insts;
        entry.insert(0, (Some(none), Op::Constant(Type::Flags, 0)));
    }
}

/// Loads what the loop reads at one address in the entry, unless a store
/// certainly reaches it. Admission must keep every other store away.
pub(in crate::translate::opt::front) fn hoist_loads(func: &mut Func) {
    hoist(func, true);
    dead(func);
}

/// Moves what every iteration computes again to the entry, within a bound on
/// the registers that takes: pure values, or `loads`.
fn hoist(func: &mut Func, loads: bool) {
    if func.blocks.len() < 2 {
        return;
    }
    let mut outside = vec![false; func.types.len()];
    let defs = definitions(func);
    for &p in &func.blocks[0].params {
        outside[p.0 as usize] = true;
    }
    for r in func.blocks[0].insts.iter().filter_map(|&(r, _)| r) {
        outside[r.0 as usize] = true;
    }
    let address = |v: Value| AddrWidth::Bits64.affine(func, &defs, v);
    let stores: Vec<_> = (func.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|(_, op)| match *op {
            Op::Store { addr, width, .. } => Some((address(addr), width)),
            _ => None,
        })
        .collect();
    let apart = |addr: Value, width: u8| {
        let (base, offset) = address(addr);
        stores.iter().all(|&((other, at), bytes)| {
            let bits = AddrWidth::Bits64;
            other != base || bits.disjoint(offset, width.into(), at, bytes.into())
        })
    };
    let free: Vec<Value> = (func.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|&(r, op)| match op {
            Op::Load { addr, width, .. } if apart(addr, width) => r,
            _ => None,
        })
        .collect();
    let mut constants = BTreeMap::new();
    let mut moved = 0;
    for b in 1..func.blocks.len() {
        for (result, op) in std::mem::take(&mut func.blocks[b].insts) {
            let general = result.is_some_and(|r| {
                matches!(func.ty(r), Type::I32 | Type::I64) && !matches!(op, Op::Test { .. })
            });
            let invariant = op
                .uses()
                .all(|v| outside[v.0 as usize] || constant(&defs, v).is_some());
            let movable = if loads {
                result.is_some_and(|r| free.contains(&r))
            } else {
                general && op.pure()
            };
            if moved == HOISTED || !movable || !invariant || op.uses().next().is_none() {
                func.blocks[b].insts.push((result, op));
                continue;
            }
            let mut op = op;
            let mut aliases = Vec::new();
            for v in op.uses().filter(|v| !outside[v.0 as usize]) {
                let at = *constants.entry(v).or_insert_with(|| {
                    let copy = func.value(func.ty(v));
                    let entry = &mut func.blocks[0].insts;
                    entry.push((Some(copy), defs[v.0 as usize].expect("a constant")));
                    copy
                });
                aliases.push((v, at));
            }
            if !aliases.is_empty() {
                let mut alias: Vec<Value> = (0..func.types.len() as u32).map(Value).collect();
                for (v, at) in aliases {
                    alias[v.0 as usize] = at;
                }
                super::map_op(&mut op, &alias);
            }
            outside.resize(func.types.len(), true);
            outside[result.expect("a value").0 as usize] = true;
            func.blocks[0].insts.push((result, op));
            moved += 1;
        }
    }
}
