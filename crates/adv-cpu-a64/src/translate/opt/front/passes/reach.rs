//! How far addresses move from their values at entry. A form that comes back
//! to its entry each slice retires a bounded number of instructions, so a
//! pointer that advances by constants stays within a range known when the form
//! is compiled. One comparison at entry then keeps all accesses of a loop
//! apart from the frame, or its stores apart from what it reads every time.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::btree_map::{BTreeMap, Entry};

use super::super::super::ir::{
    Block, DomainGuardKind, Func, Head, Held, IntOp, MAX_DOMAIN_GUARDS, Op, RecordId, SliceCheck,
    Source, Type, Value,
};
use super::{ESP, definitions, entry_register};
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

/// Whether a slice can also end at another head than the form's own.
fn nested(func: &Func) -> bool {
    let eip = |head: Head| func.records[head.record.0 as usize].eip;
    let mut heads = func.blocks.iter().filter_map(|b| b.head).map(eip);
    let own = heads.next();
    heads.any(|eip| Some(eip) != own)
}

/// Where a head finds the current value of what `v` is at entry.
fn held(func: &Func, v: Value) -> Option<Held> {
    let entry = &func.blocks[0];
    let op = |v| {
        entry
            .insts
            .iter()
            .find(|&&(r, _)| r == Some(v))
            .map(|i| i.1)
    };
    let source = entry.params.iter().position(|&p| p == v);
    let offset = match (source.map(|i| func.entry[i]), op(v)) {
        (Some(Source::Reg(r)), _) => return Some(Held::Reg(r)),
        (Some(Source::Frame { offset, width: 4 }), _) => offset,
        (_, Some(Op::FrameLoad { base, offset, .. }))
            if func.ty(v) == Type::I32 && Some(base) == entry_register(func, ESP) =>
        {
            offset
        }
        _ => return None,
    };
    (offset.unsigned_abs() < 4096).then_some(Held::Cell(offset))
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
        Self::over(func, 1 + i64::from(nested(func)))
    }

    /// As `new`, for arrivals at the entry at most `slices` slices apart.
    fn over(func: &'a Func, slices: i64) -> Self {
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
            // A slice ends at the first charged edge past it.
            retired: (i64::from(COMPUTATION_SLICE) + instructions as i64) * slices,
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

    /// What accesses of `width` bytes at `addr` can touch.
    fn bytes(&mut self, addr: Value, width: u8) -> Option<Span> {
        let linear = self.linear(addr)?;
        let mut reach = self.resolve(&linear)?;
        reach.hi = reach.hi.saturating_add(i64::from(width));
        Some(reach)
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
            } else if held(self.func, v).is_some() {
                Reach {
                    terms: Terms::from([(v, 1)]),
                    lo: 0,
                    hi: 0,
                }
            } else {
                let last = super::byte_offset(&self.defs, v, times)?;
                sum.hi = sum.hi.saturating_add(i64::from(last));
                continue;
            };
            sum.add(&term, times);
        }
        Some(sum)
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

/// Bytes from `lo` to `hi` past `terms`.
type Span = Reach;

/// Adds the bytes to a span of the same values, or as a span of their own.
fn include(spans: &mut Vec<Span>, bytes: &Span) {
    let near = |span: &&mut Span| {
        span.terms == bytes.terms
            && (!span.terms.is_empty() || bytes.lo <= span.hi + NEAR && span.lo <= bytes.hi + NEAR)
    };
    match spans.iter_mut().find(near) {
        Some(span) => {
            span.lo = span.lo.min(bytes.lo);
            span.hi = span.hi.max(bytes.hi);
        }
        None => spans.push(bytes.clone()),
    }
}

/// `terms` plus `offset` is at most `max` where two spans are apart.
struct Check {
    /// Values at entry, shifted, and whether they are subtracted.
    terms: Vec<(Value, u8, bool)>,
    offset: u32,
    max: u32,
}

/// The checks at entry that keep all of `spans` off `fixed`. Nothing if some
/// span meets it, or may be so long that no check can tell.
fn checks(fixed: &Span, spans: &[Span]) -> Option<Vec<Check>> {
    let mut checks = Vec::new();
    for span in spans {
        // From the end of `fixed` to the first byte of the span.
        let mut distance = span.clone();
        distance.add(fixed, u32::MAX);
        let covered = (span.hi.saturating_sub(span.lo)).saturating_add(fixed.hi - fixed.lo);
        let term = |(v, n): (Value, u32)| {
            let size = (n as i32).unsigned_abs();
            let shift = size.trailing_zeros() as u8;
            size.is_power_of_two().then_some((v, shift, (n as i32) < 0))
        };
        let check = Check {
            terms: distance
                .terms
                .into_iter()
                .map(term)
                .collect::<Option<_>>()?,
            offset: span.lo.wrapping_sub(fixed.hi) as u32,
            max: u32::try_from((1i64 << 32) - covered.min(1 << 32)).ok()?,
        };
        if covered >= 1 << 31 || check.terms.is_empty() && check.offset > check.max {
            return None;
        }
        if !check.terms.is_empty() {
            checks.push(check);
        }
    }
    Some(checks)
}

/// Makes `checks` the entry guard `id`, and the form leave when the slice they
/// hold for ends.
fn guard(func: &mut Func, checks: Vec<Check>, id: u32) {
    // What holds without a check holds only for one slice too.
    let again = checks.iter().map(|check| SliceCheck {
        terms: (check.terms.iter())
            .map(|&(v, shift, minus)| (held(func, v).unwrap(), shift, minus))
            .collect(),
        offset: check.offset,
        max: check.max,
    });
    let again: Vec<_> = again.collect();
    let nested = nested(func);
    let slice = func.slice.get_or_insert_default();
    slice.checks.extend(again);
    slice.nested = nested;
    if checks.is_empty() {
        return;
    }
    let ordinal = func.domain_guards.len() as u8;
    func.domain_guards.push(id);
    // Known once both forms are finished.
    func.domain_saved_per_iter.push(0);
    let constant = |func: &mut Func, n: u32| {
        func.push(Block(0), Op::Constant(Type::I32, u128::from(n)))
            .unwrap()
    };
    for Check { terms, offset, max } in checks {
        let mut sum = constant(func, offset);
        for (mut v, shift, minus) in terms {
            if shift != 0 {
                let shift = constant(func, shift.into());
                v = func.push(Block(0), Op::Int(IntOp::Shl, v, shift)).unwrap();
            }
            let op = if minus { IntOp::Sub } else { IntOp::Add };
            sum = func.push(Block(0), Op::Int(op, sum, v)).unwrap();
        }
        let kind = DomainGuardKind::U32Le { value: sum, max };
        func.push(Block(0), Op::DomainGuard { kind, ordinal });
    }
}

/// Numbers the guards of this module after those of floating-point ranges.
pub(super) fn number_last(func: &mut Func, ids: &[u32]) {
    let first = func.domain_guards.iter().take_while(|id| ids.contains(id));
    let (first, all) = (first.count(), func.domain_guards.len());
    if first == 0 || first == all {
        return;
    }
    func.domain_guards.rotate_left(first);
    func.domain_saved_per_iter.rotate_left(first);
    for (_, op) in &mut func.blocks[0].insts {
        if let Op::DomainGuard { ordinal, .. } = op {
            *ordinal = ((usize::from(*ordinal) + all - first) % all) as u8;
        }
    }
}

/// The frame, from `lo` to `hi` past `esp`.
fn frame_span(esp: Value, (lo, hi): (i32, i32)) -> Span {
    Span {
        terms: Terms::from([(esp, 1)]),
        lo: lo.into(),
        hi: hi.into(),
    }
}

/// Whether `keep_off_frame` could succeed if slices ended at the form's own
/// head alone, without the stores `own`, which write the frame through. A
/// longer slice or a span of several accesses only covers more bytes.
pub(super) fn may_keep_off_frame(func: &Func, frame: Option<(i32, i32)>, own: &[RecordId]) -> bool {
    let Some((esp, frame)) = entry_register(func, ESP).zip(frame) else {
        return false;
    };
    let frame = frame_span(esp, frame);
    let mut reaches = Reaches::over(func, 1);
    let mut insts = func.blocks[1..].iter().flat_map(|b| &b.insts);
    insts.all(|&(_, op)| match op {
        Op::Store { after, .. } if own.binary_search(&after).is_ok() => true,
        Op::Load { addr, width, .. } | Op::Store { addr, width, .. } => reaches
            .bytes(addr, width)
            .is_some_and(|bytes| checks(&frame, &[bytes]).is_some()),
        _ => true,
    })
}

/// Guards the entry so that no access of the form can touch the frame, from
/// `lo` to `hi` past `esp`. Fails if an access may move too far to tell.
pub(super) fn keep_off_frame(func: &mut Func, esp: Value, frame: (i32, i32), id: u32) -> bool {
    let mut spans = Vec::new();
    let mut reaches = Reaches::new(func);
    for block in &func.blocks[1..] {
        for &(_, op) in &block.insts {
            if let Op::Load { addr, width, .. } | Op::Store { addr, width, .. } = op {
                let Some(bytes) = reaches.bytes(addr, width) else {
                    return false;
                };
                include(&mut spans, &bytes);
            }
        }
    }
    match checks(&frame_span(esp, frame), &spans) {
        Some(checks) if checks.len() <= MAX_DOMAIN_GUARDS => {
            guard(func, checks, id);
            true
        }
        _ => false,
    }
}

/// A load that every iteration makes from the same address, with the address
/// and width of each store that may write what it reads.
pub(super) struct Repeated {
    pub load: Value,
    pub addr: Value,
    pub width: u8,
    pub stores: Vec<(Value, u8)>,
}

/// Loads from one object and the stores to keep off it.
struct Object {
    bytes: Span,
    stores: Vec<Span>,
}

/// Whether `keep_off_reads` would return any load.
pub(super) fn keeps_off_reads(func: &Func, repeated: &[Repeated]) -> bool {
    !objects(func, repeated).0.is_empty()
}

/// The loads a guard can keep all stores of the form off, and what they read.
fn objects(func: &Func, repeated: &[Repeated]) -> (std::collections::BTreeSet<Value>, Vec<Object>) {
    let mut kept = std::collections::BTreeSet::new();
    let mut objects = Vec::<Object>::new();
    if repeated.is_empty() {
        return (kept, objects);
    }
    let mut reaches = Reaches::new(func);
    for read in repeated {
        let Some(bytes) = reaches.bytes(read.addr, read.width) else {
            continue;
        };
        let stores = read.stores.iter();
        let Some(stores) = stores
            .map(|&(addr, width)| reaches.bytes(addr, width))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let known = objects.iter().position(|o| o.bytes.terms == bytes.terms);
        let mut object = match known {
            Some(i) => Object {
                bytes: objects[i].bytes.clone(),
                stores: objects[i].stores.clone(),
            },
            None => Object {
                bytes: bytes.clone(),
                stores: Vec::new(),
            },
        };
        object.bytes.lo = object.bytes.lo.min(bytes.lo);
        object.bytes.hi = object.bytes.hi.max(bytes.hi);
        for store in &stores {
            include(&mut object.stores, store);
        }
        let others = objects
            .iter()
            .enumerate()
            .filter(|&(i, _)| Some(i) != known);
        let others: usize = others
            .map(|(_, o)| checks(&o.bytes, &o.stores).map_or(0, |checks| checks.len()))
            .sum();
        let fits = checks(&object.bytes, &object.stores)
            .is_some_and(|checks| others + checks.len() <= MAX_DOMAIN_GUARDS);
        if fits {
            kept.insert(read.load);
            match known {
                Some(i) => objects[i] = object,
                None => objects.push(object),
            }
        }
    }
    (kept, objects)
}

/// Guards the entry so that no store of the form can write what the loads it
/// returns read.
pub(super) fn keep_off_reads(
    func: &mut Func,
    repeated: &[Repeated],
    id: u32,
) -> std::collections::BTreeSet<Value> {
    let (kept, objects) = objects(func, repeated);
    if !kept.is_empty() {
        let checks = objects
            .iter()
            .flat_map(|o| checks(&o.bytes, &o.stores).unwrap())
            .collect();
        guard(func, checks, id);
    }
    kept
}
