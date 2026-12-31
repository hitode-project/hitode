//! Checks a `Func` before emission: SSA dominance, operand types, recovery
//! records, and the effect-point invariant of A64-OPT-5. A failure is a bug in
//! the front end or a pass, so translation asserts success.

use super::ir::{
    Arch, Block, DomainGuardKind, End, FlagKind, Func, Fused, IntUnary, MAX_DOMAIN_GUARDS,
    MAX_PLAIN_FACTS, Op, RecordId, Source, Type, Value,
};
use super::recovery::{IrRecord, Location, Recipe};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    /// Block 0 is not a head, an edge that adjusts the countdown reaches a
    /// block that is not, or a block has no end.
    Shape(Block),
    /// A use the definition does not dominate.
    Undominated(Value),
    /// An operand of the wrong type, a jump with the wrong arguments, or a
    /// `Flags` parameter outside block 0: flags reach a head only as the
    /// numeric operands and a recovery selector (A64-FLAG-3).
    Type(Block),
    /// An effect point reached with an unvalidated floating-point result.
    Pending(Block),
    /// Arrivals at a block disagree on the region start.
    Region(Block),
    /// A frame commit followed by an operation that can fail, or in a
    /// block that does not end by jumping to heads.
    Commit(Block),
    /// A record activated twice, reading a value not available where it
    /// is activated, incomplete at an exit, without EFLAGS at the head of a
    /// charged arrival, or holding state its architecture does not have.
    Record(RecordId),
}

/// A position in a block: parameters are at 0, instruction `i` at `i + 1`,
/// and the end after the last instruction.
type Position = (usize, usize);

pub(crate) fn verify(func: &Func) -> Result<(), Error> {
    let blocks = &func.blocks;
    if blocks.first().is_none_or(|b| b.head.is_none()) {
        return Err(Error::Shape(Block(0)));
    }
    if let Some(b) = blocks.iter().position(|b| b.end == End::Unset) {
        return Err(Error::Shape(Block(b as u32)));
    }
    if !func.entry.iter().all(|&source| names(func.arch, source)) {
        return Err(Error::Type(Block(0)));
    }
    if let Some(id) = func.records.iter().position(|r| !recovers(func, r)) {
        return Err(Error::Record(RecordId(id as u32)));
    }
    let sources = func.entry.iter().map(|s| s.ty_for(func.arch));
    if !sources.eq(blocks[0].params.iter().map(|&p| func.ty(p))) {
        return Err(Error::Type(Block(0)));
    }
    if let Some(b) = blocks[1..]
        .iter()
        .position(|b| b.params.iter().any(|&p| func.ty(p) == Type::Flags))
    {
        return Err(Error::Type(Block(b as u32 + 1)));
    }
    let dom = dominators(func);
    let mut defs = vec![None; func.types.len()];
    for (b, block) in blocks.iter().enumerate() {
        for &p in &block.params {
            defs[p.0 as usize] = Some((b, 0));
        }
        for (i, (result, _)) in block.insts.iter().enumerate() {
            if let Some(r) = result {
                defs[r.0 as usize] = Some((b, i + 1));
            }
        }
    }
    let available = |value: Value, (b, pos): Position| {
        defs[value.0 as usize].is_some_and(|(db, dpos)| {
            if db == b {
                dpos < pos
            } else {
                dominates(&dom, db, b)
            }
        })
    };
    let mut activated = vec![false; func.records.len()];
    let mut activate = |id: RecordId, at: Position, complete: bool| {
        let record = &func.records[id.0 as usize];
        let seen = std::mem::replace(&mut activated[id.0 as usize], true);
        if seen
            || complete && !record.complete(func.kept)
            || !record.uses().all(|v| available(v, at))
        {
            return Err(Error::Record(id));
        }
        Ok(())
    };
    let mut charged = vec![false; blocks.len()];
    // Such a head leaves to canonical state at an exhausted budget.
    let leaves = func.resident || func.arch == Arch::Amd64;
    charged[0] = leaves;
    for target in blocks.iter().flat_map(|b| b.end.targets()) {
        charged[target.block.0 as usize] |= leaves && target.charge > 0;
    }
    let mut register_only = vec![false; func.types.len()];
    for (&p, source) in blocks[0].params.iter().zip(&func.entry) {
        register_only[p.0 as usize] =
            matches!(source, Source::Reg(_) | Source::FsBase | Source::GsBase);
    }
    if !func.domain_guards.is_empty()
        && blocks
            .iter()
            .flat_map(|b| b.end.targets())
            .any(|t| t.block == Block(0))
    {
        return Err(Error::Shape(Block(0)));
    }
    let mut fact_prefix = true;
    let mut plain_count = 0;
    let mut seen_entry_effect = false;
    for (b, block) in blocks.iter().enumerate() {
        if let Some(head) = block.head {
            activate(head.record, (b, 1), charged[b])?;
        }
        for (i, (result, op)) in block.insts.iter().enumerate() {
            if let Some(v) = op.uses().find(|&v| !available(v, (b, i + 1))) {
                return Err(Error::Undominated(v));
            }
            if !typed(func, op) {
                return Err(Error::Type(Block(b as u32)));
            }
            if b == 0 {
                let only = op.pure() && op.uses().all(|v| register_only[v.0 as usize]);
                if let Some(result) = *result {
                    register_only[result.0 as usize] = only;
                }
                fact_prefix &= !op.effect() && only || matches!(op, Op::PlainPage { .. });
            }
            match *op {
                Op::PlainPage { addr, .. } => {
                    plain_count += 1;
                    if b != 0
                        || !fact_prefix
                        || plain_count > MAX_PLAIN_FACTS
                        || !register_only[addr.0 as usize]
                    {
                        return Err(Error::Shape(Block(b as u32)));
                    }
                }
                Op::DomainGuard { ordinal, .. } => {
                    if b != 0
                        || seen_entry_effect
                        || usize::from(ordinal) >= func.domain_guards.len()
                        || func.domain_guards.len() > MAX_DOMAIN_GUARDS
                    {
                        return Err(Error::Shape(Block(b as u32)));
                    }
                }
                Op::Store { after, .. } => {
                    if b == 0 {
                        seen_entry_effect = true;
                    }
                    activate(after, (b, i + 2), false)?;
                }
                Op::FrameStore { .. } | Op::ScopeWritten(_) => {
                    if b == 0 {
                        seen_entry_effect = true;
                    }
                }
                Op::PageCross { addr, width, .. } | Op::FrameDisjoint { addr, width, .. } => {
                    let mut next = i + 1;
                    if matches!(op, Op::FrameDisjoint { .. })
                        && matches!(block.insts.get(next), Some((_, Op::PageCross { .. })))
                    {
                        next += 1;
                    }
                    if !matches!(block.insts.get(next),
                        Some((_, Op::Store { addr: a, width: w, .. })) if (addr, width) == (*a, *w))
                    {
                        return Err(Error::Shape(Block(b as u32)));
                    }
                }
                _ => {}
            }
        }
        let end = (b, block.insts.len() + 1);
        let mut uses: Vec<Value> = block.end.targets().flat_map(|t| t.args.clone()).collect();
        match block.end {
            End::Branch { cond, .. } => {
                if func.ty(cond) != Type::I32 {
                    return Err(Error::Type(Block(b as u32)));
                }
                uses.push(cond);
            }
            End::Exit(id) => activate(id, end, true)?,
            _ => {}
        }
        if let Some(&v) = uses.iter().find(|&&v| !available(v, end)) {
            return Err(Error::Undominated(v));
        }
        for target in block.end.targets() {
            let params = &blocks[target.block.0 as usize].params;
            let types = |list: &[Value]| list.iter().map(|&v| func.ty(v)).collect::<Vec<_>>();
            if types(params) != types(&target.args) {
                return Err(Error::Type(Block(b as u32)));
            }
            if target.charge != 0 {
                let Some(head) = blocks[target.block.0 as usize].head else {
                    return Err(Error::Shape(target.block));
                };
                if target.charge > 0 && func.records[head.record.0 as usize].eflags.is_none() {
                    return Err(Error::Record(head.record));
                }
            }
        }
    }
    effects(func)
}

/// Whether the architecture has the entry source.
fn names(arch: Arch, source: Source) -> bool {
    match (arch, source) {
        (Arch::I386, Source::Reg(i) | Source::Xmm(i)) => i < 8,
        (Arch::I386, source) => source != Source::GsBase,
        (Arch::Amd64, Source::Reg(i) | Source::Xmm(i)) => i < 16,
        (Arch::Amd64, source) => matches!(
            source,
            Source::Eflags | Source::FsBase | Source::GsBase | Source::Mxcsr | Source::Frame { .. }
        ),
    }
}

/// Whether a record holds only state of its architecture, at the types an
/// AMD64 exit writes back.
fn recovers(func: &Func, record: &IrRecord) -> bool {
    let banks = match (func.arch, record.banks()) {
        (Arch::I386, None) => return true,
        (Arch::Amd64, Some(banks)) => banks,
        _ => return false,
    };
    let holds = |loc: &Option<Location<Value>>, ty: Type| match loc {
        None | Some(Location::Constant(_)) => true,
        Some(Location::At(v)) => func.ty(*v) == ty,
        Some(Location::Recipe(_)) => false,
    };
    let [regs, xmm] = &banks;
    regs.iter().all(|loc| holds(loc, Type::I64))
        && xmm.iter().all(|loc| holds(loc, Type::V128))
        && match record.eflags {
            None | Some(Location::Constant(_)) => true,
            Some(Location::Recipe(Recipe::Eflags(v))) => func.ty(v) == Type::Flags,
            Some(Location::At(v)) => func.ty(v) == Type::I32,
            Some(Location::Recipe(_)) => false,
        }
        && record.x87.is_none()
        && record.mmx_meta.is_none()
        && record.mmx.iter().all(Option::is_none)
        && record.frame.iter().all(|&(_, width, loc)| match loc {
            Location::Constant(_) => matches!(width, 1 | 2 | 4 | 8),
            Location::At(v) => stores(func.ty(v), width),
            Location::Recipe(_) => false,
        })
}

/// Whether a value of the type has `width` bytes to store.
fn stores(ty: Type, width: u8) -> bool {
    match ty {
        Type::I32 => matches!(width, 1 | 2 | 4),
        Type::I64 => matches!(width, 1 | 2 | 4 | 8),
        Type::F64 => width == 8,
        Type::V128 => matches!(width, 4 | 8 | 16),
        Type::Flags => false,
    }
}

fn typed(func: &Func, op: &Op) -> bool {
    typed_operands(func, op) && (func.arch == Arch::I386 || typed_widths(func, op))
}

/// The widths an AMD64 form adds to the operand types: every producer names
/// the bytes it reads, because an I32 and an I64 both occur.
fn typed_widths(func: &Func, op: &Op) -> bool {
    let ty = |v: Value| func.ty(v);
    match *op {
        Op::Load { ty, width, .. } => stores(ty, width),
        Op::Store { width, value, .. } => stores(ty(value), width),
        Op::IntUnary(IntUnary::Low32 | IntUnary::High32, a) => ty(a) == Type::I64,
        Op::IntUnary(
            IntUnary::Widen
            | IntUnary::SignWiden
            | IntUnary::SignExtend8
            | IntUnary::SignExtend16
            | IntUnary::ByteSwap
            | IntUnary::ReverseBits
            | IntUnary::LeadingZeros,
            a,
        ) => ty(a) == Type::I32,
        Op::Flags {
            kind, width, a, b, ..
        } if !kind.floating() => {
            // A shift reads the low byte of its count.
            let count = matches!(
                kind,
                FlagKind::Shl | FlagKind::Shr | FlagKind::Sar | FlagKind::Rol | FlagKind::Ror
            );
            let reads = |v: Value, width: u8| stores(ty(v), width) && ty(v) != Type::V128;
            reads(a, width) && (!kind.reads_b() || reads(b, if count { 1 } else { width }))
        }
        _ => true,
    }
}

fn typed_operands(func: &Func, op: &Op) -> bool {
    let address = func.arch.word();
    let is = |v: Value, ty: Type| func.ty(v) == ty;
    let int_ty = |ty: Type| matches!(ty, Type::I32 | Type::I64);
    let int = |v: Value| matches!(func.ty(v), Type::I32 | Type::I64);
    match *op {
        Op::Int(_, a, b) => int(a) && func.ty(a) == func.ty(b),
        Op::IntUnary(_, a) | Op::FromInt(a) => int(a),
        Op::Snapshot(v) => is(v, Type::I32),
        Op::Div {
            dividend, divisor, ..
        } => is(dividend, Type::I64) && is(divisor, Type::I32),
        Op::Remainder {
            quotient,
            dividend,
            divisor,
        } => is(quotient, Type::I32) && is(dividend, Type::I64) && is(divisor, Type::I32),
        Op::Flags {
            kind,
            width,
            a,
            b,
            prior,
        } => {
            let ok_operands = if kind.floating() {
                if kind == super::ir::FlagKind::X87CompareFold {
                    is(a, Type::F64) && is(b, Type::F64)
                } else if width == 32 {
                    is(a, Type::V128) && is(b, Type::V128)
                } else {
                    is(a, Type::F64) && is(b, Type::F64)
                }
            } else {
                int(a)
            };
            ok_operands && prior.is_none_or(|p| is(p, Type::Flags))
        }
        Op::Test { flags, .. } => is(flags, Type::Flags),
        Op::Select { cond, a, b } => is(cond, Type::I32) && func.ty(a) == func.ty(b),
        Op::Fused(fused) => match fused {
            Fused::Shifted { a, b, .. } => int(a) && func.ty(a) == func.ty(b),
            Fused::Extract { value, .. } => is(value, Type::I32),
            Fused::Product { a, b, c, .. } => {
                int(a) && func.ty(a) == func.ty(b) && func.ty(a) == func.ty(c)
            }
            Fused::Choose { flags, a, b, .. } => is(flags, Type::Flags) && func.ty(a) == func.ty(b),
        },
        Op::Fp32(_, a, b) | Op::SsePackedFp { a, b, .. } | Op::SseMinMax { a, b, .. } => {
            is(a, Type::V128) && is(b, Type::V128)
        }
        Op::Fp(_, a, b, _)
        | Op::X87Single(_, a, b, _)
        | Op::X87Arith { a, b, .. }
        | Op::X87Compare { a, b, .. }
        | Op::X87RoundC1 { a, b, .. }
        | Op::X87SqrtC1 {
            input: a,
            result: b,
        }
        | Op::SseFp64(_, a, b) => is(a, Type::F64) && is(b, Type::F64),
        Op::Fma { a, b, c, .. } => is(a, Type::F64) && is(b, Type::F64) && is(c, Type::F64),
        Op::FpUnary(_, a)
        | Op::ToInt { value: a, .. }
        | Op::X87Store { value: a, .. }
        | Op::X87Sqrt { value: a, .. }
        | Op::X87Round { value: a, .. }
        | Op::X87Exam(a) => is(a, Type::F64),
        Op::X87StoreC1 { value, stored, .. } => is(value, Type::F64) && int(stored),
        Op::Vec(_, a, b) | Op::VecFp { a, b, .. } | Op::VecFpMulElem { a, b, .. } => {
            is(a, Type::V128) && is(b, Type::V128)
        }
        Op::VecDeintLoad {
            addr,
            channels,
            channel,
            ..
        } => is(addr, address) && (2..=4).contains(&channels) && channel < channels,
        Op::VecLoadBcast { addr, .. } => is(addr, address),
        Op::VecFma { a, b, c, .. } => is(a, Type::V128) && is(b, Type::V128) && is(c, Type::V128),
        Op::VecUnary(_, a)
        | Op::VecToInt(_, a)
        | Op::VecFpToInt { value: a, .. }
        | Op::SsePackedToInt { value: a, .. }
        | Op::SseScalarToInt { value: a, .. }
        | Op::SseSqrt { a, .. }
        | Op::SseConvert { a, .. } => is(a, Type::V128),
        Op::FpValidate { values, .. } => values.into_iter().flatten().all(|v| is(v, Type::F64)),
        Op::Load { addr, .. }
        | Op::Store { addr, .. }
        | Op::Host(addr)
        | Op::Aligned { addr, .. }
        | Op::Private { addr, .. } => is(addr, address),
        Op::Expect { value, .. } => is(value, Type::I32),
        Op::FrameLoad { ty, base, .. } => (int_ty(ty) || ty == Type::F64) && is(base, Type::I64),
        Op::FrameStore { base, value, .. } => {
            (int(value) || is(value, Type::F64)) && is(base, Type::I64)
        }
        Op::X87Load { bits, single, .. } => is(bits, if single { Type::I32 } else { Type::I64 }),
        Op::SseInput { a, b, .. } => is(a, Type::V128) && b.is_none_or(|b| is(b, Type::V128)),
        Op::Constant(..) | Op::Bits { .. } | Op::Validate | Op::ScopeWritten(_) => true,
        Op::PlainPage { addr, .. } | Op::PageCross { addr, .. } => is(addr, address),
        Op::DomainGuard { kind, .. } => match kind {
            DomainGuardKind::FpWindow {
                value,
                min_exp,
                max_exp,
                ..
            } => is(value, Type::F64) && min_exp >= -1022 && max_exp <= 1023 && min_exp <= max_exp,
            DomainGuardKind::SameSign { a, b } => is(a, Type::F64) && is(b, Type::F64),
            DomainGuardKind::FpLe { value, .. } | DomainGuardKind::ExactF32 { value } => {
                is(value, Type::F64)
            }
            DomainGuardKind::U32Le { value, .. } => is(value, Type::I32),
        },
        Op::FrameDisjoint {
            addr, base, lo, hi, ..
        } => is(addr, address) && is(base, address) && lo < hi,
    }
}

/// Forward dataflow over (pending, region): whether a floating-point result
/// is unvalidated, and which region start failures return to.
fn effects(func: &Func) -> Result<(), Error> {
    let blocks = &func.blocks;
    let mut state: Vec<Option<(bool, RecordId)>> = vec![None; blocks.len()];
    let first = blocks[0].head.expect("checked").record;
    state[0] = Some((false, first));
    let mut work = vec![0usize];
    while let Some(b) = work.pop() {
        let block = &blocks[b];
        let (mut pending, mut region) = state[b].expect("queued with a state");
        if let Some(head) = block.head {
            region = head.record;
        }
        // Frame memory may change only when no failure can still return to
        // the region start: after validation, and with nothing that can
        // fail before the heads the block jumps to (A64-OPT-3).
        let mut committed = false;
        for (_, op) in &block.insts {
            if let Some(record) = op.region_guard() {
                if record != region {
                    return Err(Error::Record(record));
                }
                if pending {
                    return Err(Error::Pending(Block(b as u32)));
                }
            }
            if let Op::Store { after, .. } = *op {
                if pending {
                    return Err(Error::Pending(Block(b as u32)));
                }
                region = after;
            }
            if matches!(op, Op::FrameStore { .. }) {
                if pending {
                    return Err(Error::Pending(Block(b as u32)));
                }
                committed = true;
            } else if committed && op.can_fail() {
                return Err(Error::Commit(Block(b as u32)));
            }
            pending = match op {
                Op::Validate | Op::FpValidate { .. } => false,
                // An AMD64 form masks every exception, so nothing fails later.
                op => pending || op.floating() && func.arch == Arch::I386,
            };
        }
        if pending && matches!(block.end, End::Exit(_)) {
            return Err(Error::Pending(Block(b as u32)));
        }
        let ends_at_heads = match block.end {
            End::Jump(_) | End::Branch { .. } => block
                .end
                .targets()
                .all(|t| blocks[t.block.0 as usize].head.is_some()),
            End::Exit(_) | End::Unset => false,
        };
        if committed && !ends_at_heads {
            return Err(Error::Commit(Block(b as u32)));
        }
        for target in block.end.targets() {
            let t = target.block.0 as usize;
            if blocks[t].head.is_some() && pending {
                return Err(Error::Pending(Block(b as u32)));
            }
            let arrival = (pending, region);
            let next = match state[t] {
                None => arrival,
                Some((p, r)) if blocks[t].head.is_some() || r == region => (p || pending, r),
                Some(_) => return Err(Error::Region(target.block)),
            };
            if state[t] != Some(next) {
                state[t] = Some(next);
                work.push(t);
            }
        }
    }
    Ok(())
}

/// Immediate dominators by the iterative algorithm of Cooper, Harvey and
/// Kennedy over reverse postorder. Unreachable blocks have none.
pub(super) fn dominators(func: &Func) -> Vec<Option<usize>> {
    let n = func.blocks.len();
    let succ = |b: usize| func.blocks[b].end.targets().map(|t| t.block.0 as usize);
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack = vec![(0usize, false)];
    while let Some((b, done)) = stack.pop() {
        if done {
            order.push(b);
            continue;
        }
        if std::mem::replace(&mut seen[b], true) {
            continue;
        }
        stack.push((b, true));
        stack.extend(succ(b).filter(|&s| !seen[s]).map(|s| (s, false)));
    }
    order.reverse();
    let mut rank = vec![usize::MAX; n];
    for (i, &b) in order.iter().enumerate() {
        rank[b] = i;
    }
    let mut preds = vec![Vec::new(); n];
    for &b in &order {
        for s in succ(b) {
            preds[s].push(b);
        }
    }
    let mut idom: Vec<Option<usize>> = vec![None; n];
    idom[0] = Some(0);
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order[1..] {
            let mut new: Option<usize> = None;
            for &p in &preds[b] {
                if idom[p].is_none() {
                    continue;
                }
                new = Some(match new {
                    None => p,
                    Some(mut a) => {
                        let mut p = p;
                        while a != p {
                            while rank[a] > rank[p] {
                                a = idom[a].expect("processed");
                            }
                            while rank[p] > rank[a] {
                                p = idom[p].expect("processed");
                            }
                        }
                        a
                    }
                });
            }
            if new.is_some() && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    idom
}

pub(super) fn dominates(idom: &[Option<usize>], a: usize, mut b: usize) -> bool {
    loop {
        if a == b {
            return true;
        }
        match idom[b] {
            Some(up) if up != b => b = up,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ir::{FpOp, Head, IntOp, Op, Source, Target};
    use super::super::recovery::{IrRecord, Location, UpperBank, X87};
    use super::*;

    fn record(regs: [Option<Value>; 8]) -> IrRecord {
        IrRecord {
            eip: 0x1000,
            refund: 0,
            regs: regs.map(|r| r.map(Location::At)),
            eflags: Some(Location::Constant(0)),
            flag_groups: Vec::new(),
            x87: Some(X87 {
                top: 0,
                valid: 0,
                control: 0x27f,
                stack: [None; 8],
                c1: Some(Location::Constant(0)),
                ip: Some(Location::Constant(0)),
                opcode: Some(Location::Constant(0)),
            }),
            xmm: [Some(Location::Constant(0)); 8],
            mmx: [Some(Location::Constant(0)); 8],
            mmx_meta: None,
            upper: None,
            frame: Vec::new(),
        }
    }

    /// A head with one I32 parameter in EAX and an F64 parameter, falling
    /// into `body`, which the test fills and ends.
    fn skeleton() -> (Func, Block, Value, Value) {
        let mut f = Func::default();
        let head = f.block(None);
        let eax = f.param(head, Type::I32);
        let x = f.param(head, Type::F64);
        f.entry = vec![Source::Reg(0), Source::X87(0)];
        let entry = f.record(record([Some(eax); 8]));
        f.blocks[0].head = Some(Head { record: entry });
        let body = f.block(None);
        f.end(
            head,
            End::Jump(Target {
                block: body,
                args: Vec::new(),
                charge: 0,
            }),
        );
        (f, body, eax, x)
    }

    fn store_product(validate: bool) -> Func {
        let (mut f, body, eax, x) = skeleton();
        let product = f.push(body, Op::Fp(FpOp::Mul, x, x, false)).unwrap();
        let bits = f
            .push(
                body,
                Op::Bits {
                    to: Type::I64,
                    value: product,
                },
            )
            .unwrap();
        if validate {
            f.push(body, Op::Validate);
        }
        let after = f.record(record([Some(eax); 8]));
        f.push(
            body,
            Op::Store {
                scope: None,
                width: 8,
                addr: eax,
                value: bits,
                after,
                checked: false,
                pc: 0,
            },
        );
        let exit = f.record(record([Some(eax); 8]));
        f.end(body, End::Exit(exit));
        f
    }

    // spec: A64-OPT-5
    #[test]
    fn a_store_needs_validation_after_floating_point() {
        assert_eq!(verify(&store_product(false)), Err(Error::Pending(Block(1))));
        assert_eq!(verify(&store_product(true)), Ok(()));
    }

    // spec: A64-OPT-5
    #[test]
    fn a_pending_result_on_one_arrival_reaches_the_merge() {
        let (mut f, body, eax, x) = skeleton();
        let left = f.block(None);
        let right = f.block(None);
        let join = f.block(None);
        let to = |block| Target {
            block,
            args: Vec::new(),
            charge: 0,
        };
        f.end(
            body,
            End::Branch {
                cond: eax,
                taken: to(left),
                fall: to(right),
            },
        );
        f.push(left, Op::Fp(FpOp::Add, x, x, false));
        f.end(left, End::Jump(to(join)));
        f.end(right, End::Jump(to(join)));
        let after = f.record(record([Some(eax); 8]));
        f.push(
            join,
            Op::Store {
                scope: None,
                width: 4,
                addr: eax,
                value: eax,
                after,
                checked: false,
                pc: 0,
            },
        );
        let exit = f.record(record([Some(eax); 8]));
        f.end(join, End::Exit(exit));
        assert_eq!(verify(&f), Err(Error::Pending(join)));
    }

    // spec: A64-OPT-5
    #[test]
    fn a_backedge_is_an_effect_point() {
        let (mut f, body, _, x) = skeleton();
        let sum = f.push(body, Op::Fp(FpOp::Add, x, x, false)).unwrap();
        let eax = f.blocks[0].params[0];
        let back = Target {
            block: Block(0),
            args: vec![eax, sum],
            charge: 2,
        };
        f.end(body, End::Jump(back.clone()));
        assert_eq!(verify(&f), Err(Error::Pending(body)));
        f.blocks[body.0 as usize].insts.push((None, Op::Validate));
        assert_eq!(verify(&f), Ok(()));
    }

    // spec: A64-OPT-6
    #[test]
    fn a_charged_edge_reaches_a_head_with_exact_flags() {
        let (mut f, body, eax, _) = skeleton();
        let tail = f.block(None);
        let exit = f.record(record([Some(eax); 8]));
        f.end(tail, End::Exit(exit));
        for charge in [-1, 1] {
            f.end(
                body,
                End::Jump(Target {
                    block: tail,
                    args: Vec::new(),
                    charge,
                }),
            );
            assert_eq!(verify(&f), Err(Error::Shape(tail)));
        }
        let mut partial = record([Some(eax); 8]);
        partial.eflags = None;
        let start = f.record(partial);
        f.blocks[tail.0 as usize].head = Some(Head { record: start });
        assert_eq!(verify(&f), Err(Error::Record(start)));
        // A register no execution from there reads may be absent.
        let mut dead = record([Some(eax); 8]);
        dead.regs[5] = None;
        f.records[start.0 as usize] = dead;
        assert_eq!(verify(&f), Ok(()));
    }

    // spec: A64-OPT-6
    #[test]
    fn records_read_only_available_values_and_exits_are_complete() {
        let (mut f, body, eax, _) = skeleton();
        let sum = f
            .push(body, Op::Int(super::super::ir::IntOp::Add, eax, eax))
            .unwrap();
        let early = f.record(record([Some(sum); 8]));
        f.blocks[body.0 as usize].insts.insert(
            0,
            (
                None,
                Op::Store {
                    scope: None,
                    width: 4,
                    addr: eax,
                    value: eax,
                    after: early,
                    checked: false,
                    pc: 0,
                },
            ),
        );
        let mut partial = record([Some(eax); 8]);
        partial.regs[3] = None;
        let exit = f.record(partial);
        f.end(body, End::Exit(exit));
        assert_eq!(verify(&f), Err(Error::Record(early)));
        f.records[early.0 as usize] = record([Some(eax); 8]);
        assert_eq!(verify(&f), Err(Error::Record(exit)));
        // A register the form never writes keeps its entry value.
        f.kept = 1 << 3;
        assert_eq!(verify(&f), Ok(()));
    }

    #[test]
    fn uses_must_be_dominated() {
        let (mut f, body, eax, x) = skeleton();
        let side = f.block(None);
        let join = f.block(None);
        let to = |block| Target {
            block,
            args: Vec::new(),
            charge: 0,
        };
        f.end(
            body,
            End::Branch {
                cond: eax,
                taken: to(side),
                fall: to(join),
            },
        );
        let product = f.push(side, Op::Fp(FpOp::Mul, x, x, false)).unwrap();
        f.push(side, Op::Validate);
        f.end(side, End::Jump(to(join)));
        f.push(join, Op::Fp(FpOp::Add, product, x, false));
        f.push(join, Op::Validate);
        let exit = f.record(record([Some(eax); 8]));
        f.end(join, End::Exit(exit));
        assert_eq!(verify(&f), Err(Error::Undominated(product)));
    }

    /// An AMD64 head that enters every register and exits with `body`'s
    /// changes to its record.
    fn wide(body: impl FnOnce(&mut Func, &[Value], &mut IrRecord)) -> Func {
        let mut f = Func {
            arch: Arch::Amd64,
            ..Func::default()
        };
        let head = f.block(None);
        f.entry = (0..16)
            .map(Source::Reg)
            .chain((0..16).map(Source::Xmm))
            .chain([Source::Eflags, Source::GsBase])
            .collect();
        let params: Vec<Value> = f
            .entry
            .clone()
            .into_iter()
            .map(|source| f.param(head, source.ty_for(Arch::Amd64)))
            .collect();
        let at = |i: usize| Some(Location::At(params[i]));
        let mut state = record([None; 8]);
        state.eip = 0x1_4000_1000;
        state.x87 = None;
        state.mmx = [None; 8];
        state.eflags = Some(Location::Recipe(Recipe::Eflags(params[32])));
        state.regs = std::array::from_fn(at);
        state.xmm = std::array::from_fn(|r| at(16 + r));
        state.upper = Some(Box::new(UpperBank {
            regs: std::array::from_fn(|r| at(8 + r)),
            xmm: std::array::from_fn(|r| at(24 + r)),
        }));
        let entry = f.record(state.clone());
        f.blocks[0].head = Some(Head { record: entry });
        body(&mut f, &params, &mut state);
        let exit = f.record(state);
        f.end(head, End::Exit(exit));
        f
    }

    // spec: A64-OPT-6
    #[test]
    fn a_wide_record_recovers_both_register_banks() {
        assert_eq!(verify(&wide(|_, _, _| {})), Ok(()));
        for bit in [3, 8 + 3, 16 + 3, 24 + 3] {
            let mut f = wide(|_, _, state| {
                let upper = state.upper.as_mut().unwrap();
                match bit / 8 {
                    0 => state.regs[3] = None,
                    1 => upper.regs[3] = None,
                    2 => state.xmm[3] = None,
                    _ => upper.xmm[3] = None,
                }
            });
            let exit = RecordId(1);
            assert_eq!(verify(&f), Err(Error::Record(exit)));
            f.kept = 1 << bit;
            assert_eq!(verify(&f), Ok(()));
            // The entry leaves with full state too, at an exhausted budget.
            f.kept = 0;
            f.records.swap(0, 1);
            assert_eq!(verify(&f), Err(Error::Record(RecordId(0))));
        }
        // The upper bank's values are uses like any other.
        let late = wide(|f, params, state| {
            let sum = f.push(Block(0), Op::Int(IntOp::Add, params[8], params[9]));
            state.upper.as_mut().unwrap().regs[0] = sum.map(Location::At);
            f.records[0].upper.as_mut().unwrap().regs[0] = sum.map(Location::At);
        });
        assert_eq!(verify(&late), Err(Error::Record(RecordId(0))));
    }

    // spec: A64-OPT-6
    #[test]
    fn a_record_holds_the_state_of_its_architecture() {
        let exit = Err(Error::Record(RecordId(1)));
        assert_eq!(verify(&wide(|_, _, state| state.upper = None)), exit);
        let x87 = record([None; 8]).x87;
        assert_eq!(verify(&wide(|_, _, state| state.x87 = x87)), exit);
        let mmx = Some(Location::Constant(0));
        assert_eq!(verify(&wide(|_, _, state| state.mmx[0] = mmx)), exit);
        let narrow = |f: &mut Func, params: &[Value], state: &mut IrRecord| {
            let low = f.push(Block(0), Op::IntUnary(IntUnary::Low32, params[0]));
            state.regs[0] = low.map(Location::At);
        };
        assert_eq!(verify(&wide(narrow)), exit);

        let mut f = wide(|_, _, _| {});
        f.arch = Arch::I386;
        assert_eq!(verify(&f), Err(Error::Type(Block(0))));
        let (mut f, body, eax, _) = skeleton();
        let mut state = record([Some(eax); 8]);
        state.upper = f.records[0].upper.clone().or(Some(Box::new(UpperBank {
            regs: [None; 8],
            xmm: [None; 8],
        })));
        let exit = f.record(state);
        f.end(body, End::Exit(exit));
        assert_eq!(verify(&f), Err(Error::Record(exit)));
    }

    #[test]
    fn a_wide_form_types_addresses_and_flag_widths() {
        let load = |width, ty, addr| Op::Load {
            ty,
            width,
            addr,
            checked: false,
            pc: 0x1_4000_1000,
            scope: None,
            clock: false,
        };
        let flags = |kind, width, a, b| Op::Flags {
            kind,
            width,
            a,
            b,
            prior: None,
        };
        let check = |op: &dyn Fn(&mut Func, &[Value]) -> Op| {
            verify(&wide(|f, params, _| {
                let op = op(f, params);
                f.push(Block(0), op);
            }))
        };
        let low =
            |f: &mut Func, v: Value| f.push(Block(0), Op::IntUnary(IntUnary::Low32, v)).unwrap();
        let bad = Err(Error::Type(Block(0)));
        assert_eq!(check(&|_, p| load(8, Type::I64, p[15])), Ok(()));
        assert_eq!(check(&|_, p| load(8, Type::I32, p[15])), bad);
        assert_eq!(check(&|f, p| load(4, Type::I32, low(f, p[15]))), bad);
        assert_eq!(check(&|_, p| flags(FlagKind::Add, 8, p[8], p[9])), Ok(()));
        assert_eq!(check(&|_, p| flags(FlagKind::Add, 4, p[8], p[9])), Ok(()));
        assert_eq!(
            check(&|f, p| flags(FlagKind::Add, 8, p[8], low(f, p[9]))),
            bad
        );
        assert_eq!(
            check(&|f, p| flags(FlagKind::Shl, 8, p[8], low(f, p[1]))),
            Ok(())
        );
        assert_eq!(
            check(&|f, p| flags(FlagKind::Logic, 8, low(f, p[8]), p[8])),
            bad
        );
        assert_eq!(check(&|_, p| Op::Snapshot(p[0])), bad);
        for op in [IntUnary::SignExtend8, IntUnary::ByteSwap] {
            assert_eq!(check(&|_, p| Op::IntUnary(op, p[0])), bad);
            assert_eq!(check(&|f, p| Op::IntUnary(op, low(f, p[0]))), Ok(()));
        }
        // No operation divides 128 bits by 64.
        let divide = |dividend, divisor| Op::Div {
            signed: false,
            dividend,
            divisor,
            proved: false,
        };
        assert_eq!(check(&|_, p| divide(p[0], p[1])), bad);
        assert_eq!(check(&|f, p| divide(p[0], low(f, p[1]))), Ok(()));
    }
}
