//! What a loop does to its registers from one iteration to the next, and
//! whether the scalar iteration after a strip can compute the rest again.

use super::{
    Defs, End, FpOp, Func, IntOp, IntUnary, Loop, Op, Paths, Stream, Tree, Type, Value, ops, sums,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

/// Statically proved exact-integer floating-point reduction (`acc += term`)
/// eligible for bit-exact vector reassociation.
#[derive(Clone, Copy)]
pub(super) struct FpReduction {
    pub param: Value,
    pub next: Value,
    pub term: Value,
    pub single: bool,
    pub max_term: u128,
}

/// The original scalar iteration can reconstitute an overwritten value if
/// none of its new bits depends on bits changed by earlier iterations.
pub(super) struct Values<'a> {
    pub func: &'a Func,
    pub defs: &'a Defs,
    pub loop_: &'a Loop,
    pub paths: &'a Paths,
    pub stable: BTreeMap<Value, u32>,
    /// Registers that some iterations leave alone, with what each iteration
    /// leaves in them. A strip leaves them exact.
    pub retained: BTreeMap<Value, Tree<Value>>,
    /// Registers that add up a value from each iteration, left exact too.
    pub sums: BTreeMap<Value, sums::Sum>,
    /// What an iteration makes of such a register, with the register.
    pub totals: BTreeMap<Value, Value>,
    /// Reads of what earlier iterations of the strip store.
    pub echoes: BTreeMap<Value, sums::Echo>,
    pub reduction: Option<FpReduction>,
    pub known: Known,
}

/// How many pairs of a value and a mask a loop may take to vectorize.
pub(super) const MASKED: usize = 1024;

/// What `Values` has found. Definitions share operands, so a walk without
/// this could visit one many times.
#[derive(Default)]
pub(super) struct Known {
    may_set: RefCell<BTreeMap<Value, u32>>,
    unchanged: RefCell<BTreeMap<(Value, Value), u32>>,
    independent: RefCell<BTreeMap<(Value, u32), bool>>,
}

fn remember<K: Ord + Copy, T: Copy>(
    known: &RefCell<BTreeMap<K, T>>,
    key: K,
    find: impl FnOnce() -> T,
) -> T {
    if let Some(&found) = known.borrow().get(&key) {
        return found;
    }
    let found = find();
    known.borrow_mut().insert(key, found);
    found
}

impl<'a> Values<'a> {
    pub fn new(
        func: &'a Func,
        loop_: &'a Loop,
        defs: &'a Defs,
        paths: &'a Paths,
        groups: &[Vec<(usize, Stream)>],
    ) -> Option<Self> {
        let mut values = Self {
            func,
            defs,
            loop_,
            paths,
            stable: BTreeMap::new(),
            retained: BTreeMap::new(),
            sums: BTreeMap::new(),
            totals: BTreeMap::new(),
            echoes: BTreeMap::new(),
            reduction: None,
            known: Known::default(),
        };
        let mut exact_int_facts: Option<Vec<Option<(u128, bool)>>> = None;
        for &(p, a) in &loop_.carried {
            let mask = if p == a {
                u32::MAX
            } else if func.ty(p) == Type::F64 {
                // Count loop-body uses of `p`. A loop-carried F64 with zero
                // loop-body uses (e.g. a saved C1 operand for the exit record)
                // has no loop-carried data dependence and is refreshed by the
                // scalar tail iteration before loop exit.
                let mut body_uses = 0usize;
                for &b in &loop_.blocks {
                    for &(_, op) in &func.blocks[b.0 as usize].insts {
                        for u in op.uses() {
                            if u == p {
                                body_uses += 1;
                            }
                        }
                    }
                }
                if body_uses == 0 {
                    continue;
                }
                // Only admit a single loop-carried FP addition whose term is
                // statically proved to be a non-negative-zero exact integer;
                // general floating-point reductions are NEVER reassociated.
                if values.reduction.is_some() || body_uses != 1 {
                    return None;
                }
                let (term, single) = match defs.op(a)? {
                    Op::Fp(FpOp::Add, lhs, rhs, _) if lhs == p && rhs != p => (rhs, false),
                    Op::Fp(FpOp::Add, lhs, rhs, _) if rhs == p && lhs != p => (lhs, false),
                    Op::X87Single(FpOp::Add, lhs, rhs, _) if lhs == p && rhs != p => (rhs, true),
                    Op::X87Single(FpOp::Add, lhs, rhs, _) if rhs == p && lhs != p => (lhs, true),
                    _ => return None,
                };
                let facts = exact_int_facts.get_or_insert_with(|| {
                    crate::translate::opt::front::passes::exact_integer_facts(func)
                });
                let (max_term, f32_exact) = (*facts.get(term.0 as usize)?)?;
                if max_term == 0 {
                    return None;
                }
                if single && (!f32_exact || max_term > (1u128 << 20)) {
                    return None;
                }
                if !single && max_term > (1u128 << 48) {
                    return None;
                }
                values.reduction = Some(FpReduction {
                    param: p,
                    next: a,
                    term,
                    single,
                    max_term,
                });
                continue;
            } else if loop_.ivs.iter().any(|iv| iv.base == p) {
                continue;
            } else {
                let mask = values.unchanged(p, a);
                if let Some(sum) = values.sum(p, a).filter(|_| func.resident) {
                    values.totals.extend(sum.totals.iter().map(|&v| (v, p)));
                    values.sums.insert(p, sum);
                } else if mask != u32::MAX && func.ty(p) == Type::I32 && values.passes(p, a) {
                    if !func.resident {
                        return None;
                    }
                    let left = values.expand(p, a, &Cell::new(256))?;
                    values.retained.insert(p, left);
                }
                mask
            };
            values.stable.insert(p, mask);
        }

        for &b in &loop_.blocks {
            let data = &func.blocks[b.0 as usize];
            if data.pcs.iter().any(|pc| func.calls.contains(pc)) {
                return None;
            }
            for &(_, op) in &data.insts {
                if !ops::replaces(func, defs, op) {
                    return None;
                }
            }
        }
        let End::Branch { taken, fall, .. } = &func.blocks[loop_.latch.0 as usize].end else {
            unreachable!()
        };
        let exit = if loop_.latch_taken { fall } else { taken };
        let mut observed = loop_.carried.iter().map(|&(_, a)| a).collect::<Vec<_>>();
        observed.extend(
            loop_
                .flag_carried
                .iter()
                .filter_map(|&(p, a)| (p != a).then_some(a)),
        );
        // The latch's fall path may be a direct record or the remainder of
        // the form. Every edge argument on that path is a scalar result.
        observed.extend(&exit.args);
        let mut pending = vec![exit.block];
        let mut seen = vec![false; func.blocks.len()];
        while let Some(b) = pending.pop() {
            let i = b.0 as usize;
            if loop_.blocks.contains(&b) || std::mem::replace(&mut seen[i], true) {
                continue;
            }
            let data = &func.blocks[i];
            for (_, op) in &data.insts {
                observed.extend(op.uses());
            }
            if let Some(head) = data.head {
                observed.extend(func.records[head.record.0 as usize].uses());
            }
            match data.end {
                End::Exit(id) => observed.extend(func.records[id.0 as usize].uses()),
                End::Branch { cond, .. } => observed.push(cond),
                _ => {}
            }
            for edge in data.end.targets() {
                observed.extend(&edge.args);
                pending.push(edge.block);
            }
        }
        for v in observed {
            if let Some(red) = values.reduction
                && (v == red.next || v == red.param)
            {
                if !values.independent(red.term, u32::MAX) {
                    return None;
                }
                continue;
            }
            if !values.independent(v, u32::MAX) {
                return None;
            }
        }
        if loop_.streams.iter().any(|s| s.write()) {
            values.find_echoes(groups);
        }
        Some(values)
    }

    /// Whether some lanes choose `p` for `v`.
    fn passes(&self, p: Value, v: Value) -> bool {
        let mut seen = BTreeSet::new();
        let mut next = vec![v];
        while let Some(v) = next.pop() {
            if v == p {
                return true;
            }
            if seen.insert(v)
                && let Some(tree) = self.paths.selects.get(&v)
            {
                next.extend(tree.leaves());
            }
        }
        false
    }

    /// The value `v` as a choice between `p` and other values, if that takes
    /// no more than `budget` steps.
    fn expand(&self, p: Value, v: Value, budget: &Cell<u32>) -> Option<Tree<Value>> {
        budget.set(budget.get().checked_sub(1)?);
        if v == p || !self.passes(p, v) {
            return Some(Tree::Leaf(v));
        }
        self.paths.selects[&v].graft(&|&v| self.expand(p, v, budget))
    }

    /// The bits of `p` that `a` always has.
    pub fn unchanged(&self, p: Value, a: Value) -> u32 {
        remember(&self.known.unchanged, (p, a), || self.find_unchanged(p, a))
    }

    fn find_unchanged(&self, p: Value, a: Value) -> u32 {
        if p == a {
            return u32::MAX;
        }
        if let Some(tree) = self.paths.selects.get(&a) {
            return tree.fold(&|&v| self.unchanged(p, v), &|a, b| a & b);
        }
        let Some(Op::Int(IntOp::Or, l, r)) = self.defs.op(a) else {
            return 0;
        };
        for (old, fresh) in [(l, r), (r, l)] {
            if let Some(Op::Int(IntOp::And, x, mask)) = self.defs.op(old)
                && let Some(mask) = self.defs.constant(mask)
            {
                let retained = self.unchanged(p, x) & mask as u32 & !self.may_set(fresh);
                if retained != 0 {
                    return retained;
                }
            }
        }
        self.defs
            .constant(r)
            .map_or(0, |set| self.unchanged(p, l) & !(set as u32))
    }

    /// The bits of `v` that can be ones, and any below them.
    pub fn may_set(&self, v: Value) -> u32 {
        remember(&self.known.may_set, v, || self.find_may_set(v))
    }

    fn find_may_set(&self, v: Value) -> u32 {
        if let Some(tree) = self.paths.selects.get(&v) {
            return tree.fold(&|&v| self.may_set(v), &|a, b| a | b);
        }
        match self.defs.op(v) {
            Some(Op::Constant(_, n)) => n as u32,
            Some(Op::Load { width: 1, .. } | Op::IntUnary(IntUnary::ZeroExtend8, _)) => 255,
            Some(Op::Load { width: 2, .. } | Op::IntUnary(IntUnary::ZeroExtend16, _)) => 65535,
            Some(Op::Int(IntOp::And, a, b)) => self.may_set(a) & self.may_set(b),
            Some(Op::Int(IntOp::Or | IntOp::Xor, a, b)) => self.may_set(a) | self.may_set(b),
            Some(Op::Int(op @ (IntOp::Add | IntOp::Mul), a, b)) => {
                let (a, b) = (self.may_set(a), self.may_set(b));
                let most = if op == IntOp::Add {
                    a.checked_add(b)
                } else {
                    a.checked_mul(b)
                };
                most.map_or(u32::MAX, |n| u32::MAX.unbounded_shr(n.leading_zeros()))
            }
            Some(Op::Int(op @ (IntOp::Shl | IntOp::Shr), a, b)) => {
                self.defs.constant(b).map_or(u32::MAX, |n| {
                    if op == IntOp::Shl {
                        self.may_set(a).wrapping_shl(n as u32)
                    } else {
                        self.may_set(a).wrapping_shr(n as u32)
                    }
                })
            }
            _ => u32::MAX,
        }
    }

    fn independent(&self, v: Value, bits: u32) -> bool {
        if self.known.independent.borrow().len() > MASKED {
            return false;
        }
        let find = || self.find_independent(v, bits);
        remember(&self.known.independent, (v, bits), find)
    }

    fn find_independent(&self, v: Value, bits: u32) -> bool {
        if bits == 0
            || self.defs.invariant(&self.loop_.blocks, v)
            || self.retained.contains_key(&v)
            || self.sums.contains_key(&v)
        {
            return true;
        }
        if let Some(&stable) = self.stable.get(&v) {
            return bits & !stable == 0;
        }
        if self.loop_.ivs.iter().any(|iv| iv.base == v) {
            return true;
        }
        if let Some(tree) = self.paths.selects.get(&v) {
            return tree.all(&|&v| self.independent(v, bits), &|cond| {
                self.independent(cond, u32::MAX)
            });
        }
        match self.defs.op(v) {
            Some(Op::Load { .. }) => true,
            Some(Op::Int(IntOp::And, a, b)) => {
                self.independent(a, bits & self.may_set(b))
                    && self.independent(b, bits & self.may_set(a))
            }
            Some(Op::Int(IntOp::Xor, a, b)) => {
                self.independent(a, bits) && self.independent(b, bits)
            }
            Some(Op::Int(IntOp::Or, a, b)) => {
                // The scalar tail sets constant bits regardless of skipped iterations.
                let set = self.defs.constant(b).unwrap_or(0) as u32;
                self.independent(a, bits & !set) && self.independent(b, bits)
            }
            Some(Op::Int(IntOp::Shl, a, b)) if self.defs.constant(b).is_some() => {
                self.independent(a, bits >> (self.defs.constant(b).unwrap() as u32 & 31))
            }
            Some(Op::Int(IntOp::Shr | IntOp::Sar, a, b)) if self.defs.constant(b).is_some() => {
                let n = self.defs.constant(b).unwrap() as u32 & 31;
                let high = if matches!(self.defs.op(v), Some(Op::Int(IntOp::Sar, ..)))
                    && bits.leading_zeros() < n
                {
                    1 << 31
                } else {
                    0
                };
                self.independent(a, (bits << n) | high)
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::SignExtend8, a)) => {
                self.independent(a, bits & 255 | (u32::from(bits > 255) * 128))
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend16 | IntUnary::SignExtend16, a)) => {
                self.independent(a, bits & 65535 | (u32::from(bits > 65535) * 32768))
            }
            Some(op) => op.uses().all(|v| self.independent(v, u32::MAX)),
            None => false,
        }
    }
}
