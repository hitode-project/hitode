//! How far addresses move from their values at entry. A form that comes back
//! to its entry each slice retires a bounded number of instructions, so a
//! pointer that advances by constants stays within a range known when the form
//! is compiled. One comparison at entry then keeps all accesses of a loop
//! apart from the frame.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::btree_map::{BTreeMap, Entry};

use super::super::super::ir::{
    Block, DomainGuardKind, Func, IntOp, MAX_DOMAIN_GUARDS, Op, Type, Value,
};
use super::definitions;
use crate::policy::worker::COMPUTATION_SLICE;

/// Constant addresses this close share a guard.
const NEAR: i64 = 1 << 20;

/// A sum of multiples of values, modulo 2^32.
type Terms = BTreeMap<Value, u32>;

/// `terms` plus something from `lo` to `hi`.
#[derive(Clone, Debug, PartialEq)]
struct Reach {
    terms: Terms,
    lo: i64,
    hi: i64,
}

impl Reach {
    fn add(&mut self, other: &Self, times: u32) {
        for (&v, &n) in &other.terms {
            let sum = self.terms.entry(v).or_default();
            *sum = sum.wrapping_add(n.wrapping_mul(times));
            if *sum == 0 {
                self.terms.remove(&v);
            }
        }
        let times = i64::from(times as i32);
        let ends = [
            other.lo.saturating_mul(times),
            other.hi.saturating_mul(times),
        ];
        self.lo = self.lo.saturating_add(ends[0].min(ends[1]));
        self.hi = self.hi.saturating_add(ends[0].max(ends[1]));
    }

    /// Covers both, if they move from the same values.
    fn join(self, other: Self) -> Option<Self> {
        (self.terms == other.terms).then(|| Self {
            lo: self.lo.min(other.lo),
            hi: self.hi.max(other.hi),
            ..self
        })
    }
}

/// An edge that gives a parameter its value.
#[derive(Clone, Copy)]
struct Arrival {
    from: usize,
    value: Value,
}

struct Reaches<'a> {
    func: &'a Func,
    defs: Vec<Option<Op>>,
    /// The block and the arrivals of each parameter outside the entry.
    params: BTreeMap<Value, (usize, Vec<Arrival>)>,
    /// What is known of each parameter. Nothing while that is being found.
    known: BTreeMap<Value, Option<Reach>>,
    /// The most instructions between two arrivals at the entry.
    retired: i64,
}

impl<'a> Reaches<'a> {
    fn new(func: &'a Func) -> Self {
        let mut params = BTreeMap::new();
        for (b, block) in func.blocks.iter().enumerate().skip(1) {
            for &p in &block.params {
                params.insert(p, (b, Vec::new()));
            }
        }
        for (from, block) in func.blocks.iter().enumerate() {
            for t in block.end.targets() {
                for (p, &value) in func.blocks[t.block.0 as usize].params.iter().zip(&t.args) {
                    if let Some((_, arrivals)) = params.get_mut(p) {
                        arrivals.push(Arrival { from, value });
                    }
                }
            }
        }
        let instructions: usize = func.blocks.iter().map(|b| b.pcs.len()).sum();
        Self {
            func,
            defs: definitions(func),
            params,
            known: BTreeMap::new(),
            // The slice ends at the first charged edge past it.
            retired: i64::from(COMPUTATION_SLICE) + instructions as i64,
        }
    }

    /// `v` as a sum of parameters and entry values.
    fn linear(&self, v: Value) -> Option<Reach> {
        let mut sum = Reach {
            terms: Terms::new(),
            lo: 0,
            hi: 0,
        };
        self.add_linear(v, 1, &mut sum, &mut 32)?;
        Some(sum)
    }

    fn add_linear(&self, v: Value, times: u32, sum: &mut Reach, budget: &mut u32) -> Option<()> {
        *budget = budget.checked_sub(1)?;
        let constant = |v: Value| match self.defs[v.0 as usize] {
            Some(Op::Constant(_, n)) => Some(n as u32),
            _ => None,
        };
        match self.defs[v.0 as usize] {
            Some(Op::Constant(_, n)) => {
                let n = i64::from((n as u32).wrapping_mul(times) as i32);
                sum.lo += n;
                sum.hi += n;
            }
            Some(Op::Int(op @ (IntOp::Add | IntOp::Sub), a, b)) => {
                self.add_linear(a, times, sum, budget)?;
                let times = if op == IntOp::Sub {
                    times.wrapping_neg()
                } else {
                    times
                };
                self.add_linear(b, times, sum, budget)?;
            }
            Some(Op::Int(IntOp::Mul, a, b)) if constant(b).is_some() => {
                self.add_linear(a, times.wrapping_mul(constant(b)?), sum, budget)?;
            }
            Some(Op::Int(IntOp::Shl, a, b)) if constant(b).is_some() => {
                self.add_linear(a, times.wrapping_shl(constant(b)?), sum, budget)?;
            }
            _ => {
                let term = Reach {
                    terms: Terms::from([(v, 1)]),
                    lo: 0,
                    hi: 0,
                };
                sum.add(&term, times);
            }
        }
        Some(())
    }

    fn reach(&mut self, v: Value) -> Option<Reach> {
        let linear = self.linear(v)?;
        self.resolve(&linear)
    }

    /// Replaces parameters by what is known of them.
    fn resolve(&mut self, linear: &Reach) -> Option<Reach> {
        let mut sum = Reach {
            terms: Terms::new(),
            ..*linear
        };
        for (&v, &times) in &linear.terms {
            let term = if self.params.contains_key(&v) {
                self.param(v)?
            } else if self.at_entry(v) {
                Reach {
                    terms: Terms::from([(v, 1)]),
                    lo: 0,
                    hi: 0,
                }
            } else {
                return None;
            };
            sum.add(&term, times);
        }
        Some(sum)
    }

    fn at_entry(&self, v: Value) -> bool {
        let entry = &self.func.blocks[0];
        entry.params.contains(&v) || entry.insts.iter().any(|&(r, _)| r == Some(v))
    }

    /// The parameters that `p` can come from and go to, with `p`.
    fn cycle(&self, p: Value) -> Option<Vec<Value>> {
        let sources = |p: Value| -> Option<Vec<Value>> {
            let mut all = Vec::new();
            for arrival in &self.params[&p].1 {
                let linear = self.linear(arrival.value)?;
                all.extend(
                    linear
                        .terms
                        .into_keys()
                        .filter(|v| self.params.contains_key(v)),
                );
            }
            Some(all)
        };
        let mut from = BTreeMap::from([(p, sources(p)?)]);
        let mut work = from[&p].clone();
        while let Some(v) = work.pop() {
            if let Entry::Vacant(entry) = from.entry(v) {
                let sources = sources(v)?;
                work.extend(&sources);
                entry.insert(sources);
            }
        }
        let mut cycle = vec![p];
        loop {
            let next = from.iter().find(|(v, sources)| {
                !cycle.contains(v) && sources.iter().any(|v| cycle.contains(v))
            });
            match next {
                Some((&v, _)) => cycle.push(v),
                None => return Some(cycle),
            }
        }
    }

    fn param(&mut self, p: Value) -> Option<Reach> {
        if let Some(known) = self.known.get(&p) {
            return known.clone();
        }
        self.known.insert(p, None);
        if self.func.ty(p) != Type::I32 {
            return None;
        }
        // Only what `p` also leads to can keep moving it.
        let cycle = self.cycle(p)?;
        let mut whole = None::<Reach>;
        let (mut down, mut up) = (0i64, 0i64);
        for &v in &cycle {
            let (block, arrivals) = self.params[&v].clone();
            for arrival in arrivals {
                let linear = self.linear(arrival.value)?;
                if !linear.terms.keys().any(|v| cycle.contains(v)) {
                    let reach = self.resolve(&linear)?;
                    whole = Some(match whole {
                        Some(whole) => whole.join(reach)?,
                        None => reach,
                    });
                    continue;
                }
                if linear.terms.len() != 1 || linear.terms.values().any(|&n| n != 1) {
                    return None;
                }
                let step = linear.lo;
                if step != 0 {
                    let moved = step.saturating_mul(self.times(arrival.from, block));
                    down = down.saturating_add(moved.min(0));
                    up = up.saturating_add(moved.max(0));
                }
            }
        }
        let mut whole = whole?;
        whole.lo = whole.lo.saturating_add(down);
        whole.hi = whole.hi.saturating_add(up);
        self.known.insert(p, Some(whole.clone()));
        Some(whole)
    }

    /// How often an edge can be taken before the slice ends.
    fn times(&self, from: usize, to: usize) -> i64 {
        // The fewest instructions from `to` to the end of `from`.
        let length = |b: usize| self.func.blocks[b].pcs.len() as i64;
        let mut best = BTreeMap::new();
        let mut work = BinaryHeap::from([(Reverse(length(to)), to)]);
        while let Some((Reverse(far), b)) = work.pop() {
            if best.contains_key(&b) {
                continue;
            }
            best.insert(b, far);
            if b == from {
                return self.retired / far.max(1) + 1;
            }
            for t in self.func.blocks[b].end.targets() {
                let t = t.block.0 as usize;
                work.push((Reverse(far + length(t)), t));
            }
        }
        1
    }
}

/// The bytes from `lo` to `hi` past `terms`.
struct Span(Reach);

impl Span {
    fn merge(&mut self, other: &Reach) -> bool {
        let near = other.lo <= self.0.hi + NEAR && self.0.lo <= other.hi + NEAR;
        if self.0.terms != other.terms || other.terms.is_empty() && !near {
            return false;
        }
        self.0.lo = self.0.lo.min(other.lo);
        self.0.hi = self.0.hi.max(other.hi);
        true
    }
}

/// Numbers the guard of `keep_off_frame` after those of floating-point ranges.
pub(super) fn number_last(func: &mut Func, id: u32) {
    if func.domain_guards.first() != Some(&id) {
        return;
    }
    func.domain_guards.rotate_left(1);
    func.domain_saved_per_iter.rotate_left(1);
    let last = func.domain_guards.len() as u8 - 1;
    for (_, op) in &mut func.blocks[0].insts {
        if let Op::DomainGuard { ordinal, .. } = op {
            *ordinal = ordinal.checked_sub(1).unwrap_or(last);
        }
    }
}

/// Guards the entry so that no access of the form can touch the frame, from
/// `lo` to `hi` past `esp`, and no longer lets it start a slice elsewhere.
/// Fails if an access may move too far to tell.
pub(super) fn keep_off_frame(func: &mut Func, esp: Value, (lo, hi): (i32, i32), id: u32) -> bool {
    let mut spans = Vec::<Span>::new();
    let mut reaches = Reaches::new(func);
    for block in &func.blocks[1..] {
        for &(_, op) in &block.insts {
            let (Op::Load { addr, width, .. } | Op::Store { addr, width, .. }) = op else {
                continue;
            };
            let Some(mut reach) = reaches.reach(addr) else {
                return false;
            };
            reach.hi = reach.hi.saturating_add(i64::from(width));
            if !spans.iter_mut().any(|span| span.merge(&reach)) {
                spans.push(Span(reach));
            }
        }
    }
    let frame = i64::from(hi) - i64::from(lo);
    let mut guards = Vec::new();
    for Span(Reach {
        mut terms,
        lo: from,
        hi: to,
    }) in spans
    {
        // The distance from the end of the frame to the first byte.
        let sum = terms.entry(esp).or_default();
        *sum = sum.wrapping_sub(1);
        if *sum == 0 {
            terms.remove(&esp);
        }
        let covered = to.saturating_sub(from).saturating_add(frame);
        let Ok(max) = u32::try_from((1i64 << 32) - covered.max(0)) else {
            return false;
        };
        if covered >= 1 << 31 {
            return false;
        }
        let offset = (from - i64::from(hi)) as u32;
        if !terms.is_empty() {
            guards.push((terms, offset, max));
        } else if offset > max {
            return false;
        }
    }
    // What holds without a guard holds only for one slice too.
    func.bounded = true;
    if guards.is_empty() {
        return true;
    }
    if guards.len() > MAX_DOMAIN_GUARDS || func.domain_guards.len() == MAX_DOMAIN_GUARDS {
        return false;
    }
    let ordinal = func.domain_guards.len() as u8;
    func.domain_guards.push(id);
    // Known once both forms are finished.
    func.domain_saved_per_iter.push(0);
    for (terms, offset, max) in guards {
        let mut sum = func
            .push(Block(0), Op::Constant(Type::I32, u128::from(offset)))
            .unwrap();
        for (v, times) in terms {
            let op = if times == u32::MAX {
                sum = func.push(Block(0), Op::Int(IntOp::Sub, sum, v)).unwrap();
                continue;
            } else if times == 1 {
                v
            } else {
                let times = func
                    .push(Block(0), Op::Constant(Type::I32, u128::from(times)))
                    .unwrap();
                func.push(Block(0), Op::Int(IntOp::Mul, v, times)).unwrap()
            };
            sum = func.push(Block(0), Op::Int(IntOp::Add, sum, op)).unwrap();
        }
        let kind = DomainGuardKind::U32Le { value: sum, max };
        func.push(Block(0), Op::DomainGuard { kind, ordinal });
    }
    true
}
