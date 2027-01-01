//! What the owner checks before a form may omit access checks.
//!
//! In iteration `k` of a slice an admitted address is a linear form of entry
//! values plus `k` times a constant step and an optional bounded table index.
//! [`Admission64::admit_into`] covers every possible index, without sampling the
//! table or its inputs. The fuel the owner gives covers no more
//! iterations. How many a slice has decides only how much runs, so a wrong
//! guess of the loop's own count costs time and never correctness.
use super::super::passes::byte_offset;
use crate::translate::front::tags::ConditionCode;
use crate::translate::opt::ir::*;
use adv_cpu_core::amd64::PAGE_SIZE;
use std::{collections::BTreeMap, ops::Range};

/// A quantity that is fixed when the form is entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Atom {
    Register(u8),
    FsBase,
    GsBase,
    /// A [`Fact`], by index.
    Fact(usize),
    /// A parameter of the loop head, while its own step is unknown.
    Param(Value),
}

/// `sum(atom * factor) + offset + k * step` in iteration `k`, modulo the
/// width of the value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Linear {
    terms: Vec<(Atom, u64)>,
    offset: u64,
    step: u64,
}

impl Linear {
    fn atom(atom: Atom, step: u64) -> Self {
        Self {
            terms: vec![(atom, 1)],
            offset: 0,
            step,
        }
    }

    fn scaled(mut self, by: u64) -> Self {
        for (_, factor) in &mut self.terms {
            *factor = factor.wrapping_mul(by);
        }
        self.terms.retain(|&(_, factor)| factor != 0);
        self.offset = self.offset.wrapping_mul(by);
        self.step = self.step.wrapping_mul(by);
        self
    }

    fn plus(mut self, other: Self) -> Self {
        for (atom, factor) in other.terms {
            match self.terms.binary_search_by_key(&atom, |&(a, _)| a) {
                Ok(i) => {
                    self.terms[i].1 = self.terms[i].1.wrapping_add(factor);
                    if self.terms[i].1 == 0 {
                        self.terms.remove(i);
                    }
                }
                Err(i) => self.terms.insert(i, (atom, factor)),
            }
        }
        self.offset = self.offset.wrapping_add(other.offset);
        self.step = self.step.wrapping_add(other.step);
        self
    }
}

/// A quantity that admission computes from earlier ones.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Fact {
    /// What the entry block loads.
    Loaded { at: Linear, width: u8 },
    /// A 32-bit value extended to 64 bits, which is linear while the value
    /// does not wrap.
    Extended {
        value: Linear,
        signed: bool,
        /// Whether the entry's 64-bit value must already be extended.
        whole: bool,
    },
}

/// Bytes that cover an access in every iteration, relative to its step.
#[derive(Clone, Debug)]
struct Stream64 {
    at: Linear,
    /// A bounded index may select any element, even within one frame cell.
    lookup: bool,
    width: u64,
    write: bool,
    /// Loaded once before the loop, so that no store may reach it.
    entry: bool,
    /// Whether its bytes miss every cell of the frame, or are those of one,
    /// wherever the frame is.
    settled: bool,
}

impl Stream64 {
    /// Where it always lies from `base`, if that is its only entry value.
    fn fixed(&self, base: Atom) -> Option<Range<i128>> {
        let start = i128::from(self.at.offset as i64);
        (self.at.step == 0 && self.at.terms == [(base, 1)])
            .then(|| start..start + i128::from(self.width))
    }

    /// Whether two streams that share their entry values never meet. Both
    /// lie in the window, where the difference of their offsets is exact.
    fn never_meets(&self, other: &Self) -> bool {
        let from = i128::from(other.at.offset.wrapping_sub(self.at.offset) as i64);
        self.at.step == 0
            && other.at.step == 0
            && self.at.terms == other.at.terms
            && (from >= i128::from(self.width) || -from >= i128::from(other.width))
    }
}

/// Written cells so close that no page lies between them, wherever the frame
/// is. One grant covers them, and one comparison clears most streams.
#[derive(Clone, Debug)]
struct Run64 {
    /// From RSP at entry.
    offset: i32,
    width: u64,
    /// In [`Admission64::frame`].
    cells: Range<usize>,
}

fn runs(frame: &[Frame64]) -> Vec<Run64> {
    let mut runs = Vec::<Run64>::new();
    for (i, cell) in frame.iter().enumerate() {
        if let Some(run) = runs.last_mut() {
            let from = i64::from(cell.offset) - i64::from(run.offset);
            if (from as u64).saturating_sub(run.width) < PAGE_SIZE as u64 {
                run.width = run.width.max(from as u64 + u64::from(cell.width));
                run.cells.end = i + 1;
                continue;
            }
        }
        runs.push(Run64 {
            offset: cell.offset,
            width: cell.width.into(),
            cells: i..i + 1,
        });
    }
    runs
}

/// The condition that continues the loop.
#[derive(Clone, Debug)]
struct Trip64 {
    kind: FlagKind,
    width: u8,
    a: Linear,
    b: Linear,
    cond: ConditionCode,
}

/// Frame bytes that the form writes only when it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame64 {
    /// From RSP at entry.
    pub offset: i32,
    pub width: u8,
    /// Whether a vector register holds it.
    pub vector: bool,
}

impl Frame64 {
    pub fn ty(self) -> Type {
        match self.width {
            _ if self.vector => Type::V128,
            8 => Type::I64,
            _ => Type::I32,
        }
    }
}

/// Address facts must remain linear throughout the slice. Other live
/// facts only predict its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Unused,
    Address,
    Trip,
}

/// The entry facts of a form. It is built once and never changes.
#[derive(Clone, Debug)]
pub(crate) struct Admission64 {
    /// The instructions that one iteration charges.
    count: u64,
    /// Entry registers on which the ranges or the trip count depend.
    pub inputs: u16,
    facts: Vec<(Fact, Use)>,
    streams: Vec<Stream64>,
    /// Addresses that instructions require to be multiples of 16.
    aligned: Vec<Linear>,
    trip: Option<Trip64>,
    /// In the order of their offsets.
    frame: Vec<Frame64>,
    runs: Vec<Run64>,
    /// Entry loads and the stores that could reach them, by stream. What
    /// the code alone decides is not among them.
    once: Vec<(usize, usize)>,
    /// RBP less RSP, where the form takes both to address one frame.
    frame_pointer: Option<u64>,
}

/// The guest state that admission reads.
pub(crate) struct Entry64<'a> {
    pub regs: &'a [u64; 16],
    pub fs_base: u64,
    pub gs_base: u64,
    /// The guest addresses that the direct view reaches.
    pub window: Range<u64>,
    /// Reads up to eight bytes of guest memory, zero-extended.
    pub read: &'a dyn Fn(u64, u8) -> Option<u64>,
}

/// What the owner may run: whole iterations within the granted bytes. The
/// owner keeps one to admit every visit in the same storage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Slice64 {
    pub trips: u64,
    /// The instructions that these iterations charge.
    pub fuel: u64,
    /// The bytes, and whether the form writes them.
    pub grants: Vec<(Range<u64>, bool)>,
    /// Entry loads used to derive this proof, in dependency order.
    pub reads: Vec<(u64, u8, u64)>,
    /// The values of the facts.
    facts: Vec<u64>,
}

/// Finds linear forms in a loop. Both arrivals of its head are known.
struct Finder<'a> {
    func: &'a Func,
    defs: Vec<Option<Op>>,
    /// Entry values and induction variables seed the analysis. A cached
    /// failure is distinct from a value we have not visited.
    known: BTreeMap<Value, Option<Linear>>,
    facts: Vec<Fact>,
}

/// The loop head and what its two arrivals pass to it.
struct Loop<'a> {
    params: &'a [Value],
    first: &'a [Value],
    latch: &'a [Value],
    /// The block that charges an iteration.
    charge: Block,
}

fn find_loop(func: &Func) -> Option<Loop<'_>> {
    let edges = || func.blocks.iter().flat_map(|b| b.end.targets());
    let charge = edges().find(|t| t.charge > 0)?.block;
    let End::Jump(back) = &func.blocks[charge.0 as usize].end else {
        return None;
    };
    let mut arrivals = edges().filter(|t| t.block == back.block);
    let first = arrivals.find(|t| !std::ptr::eq(*t, back))?;
    arrivals.all(|t| std::ptr::eq(t, back)).then_some(Loop {
        params: &func.blocks[back.block.0 as usize].params,
        first: &first.args,
        latch: &back.args,
        charge,
    })
}

impl<'a> Finder<'a> {
    fn new(func: &'a Func, around: Option<&Loop<'_>>) -> Self {
        let mut finder = Self {
            func,
            defs: super::super::passes::definitions(func),
            known: BTreeMap::new(),
            facts: Vec::new(),
        };
        for (&source, &param) in func.entry.iter().zip(&func.blocks[0].params) {
            let atom = match source {
                Source::Reg(r) => Atom::Register(r),
                Source::FsBase => Atom::FsBase,
                Source::GsBase => Atom::GsBase,
                _ => continue,
            };
            finder.known.insert(param, Some(Linear::atom(atom, 0)));
        }
        for &(result, op) in &func.blocks[0].insts {
            if let (Some(r), Op::Load { width, addr, .. }) = (result, op)
                && matches!(func.ty(r), Type::I32 | Type::I64)
                && let Some(at) = finder.linear(addr)
            {
                let atom = Atom::Fact(finder.facts.len());
                finder.facts.push(Fact::Loaded { at, width });
                finder.known.insert(r, Some(Linear::atom(atom, 0)));
            }
        }
        if let Some(l) = around {
            let mut symbolic = Self {
                func,
                defs: finder.defs.clone(),
                known: l
                    .params
                    .iter()
                    .map(|&p| (p, Some(Linear::atom(Atom::Param(p), 0))))
                    .collect(),
                facts: Vec::new(),
            };
            for (i, (&p, &latch)) in l.params.iter().zip(l.latch).enumerate() {
                if let Some(step) = symbolic.step(p, latch)
                    && let Some(first) = finder.linear(l.first[i])
                {
                    let at = finder.induction(first, step);
                    finder.known.insert(p, Some(at));
                }
            }
        }
        finder
    }

    /// How the head's parameter `p` advances: by a constant at its width, or
    /// as an extended 32-bit value.
    fn step(&mut self, p: Value, latch: Value) -> Option<(u64, Option<bool>)> {
        let op = self.defs[latch.0 as usize];
        let mut from = |v| {
            let at = self.linear(v)?;
            (at.terms == [(Atom::Param(p), 1)]).then_some(at.offset)
        };
        if let Some(step) = from(latch) {
            return Some((step, None));
        }
        match op? {
            Op::IntUnary(IntUnary::Widen, x) => Some((from(x)?, Some(false))),
            Op::IntUnary(IntUnary::SignWiden, x) => Some((from(x)?, Some(true))),
            _ => None,
        }
    }

    fn induction(&mut self, first: Linear, (step, extended): (u64, Option<bool>)) -> Linear {
        let value = Linear { step, ..first };
        match extended {
            None => value,
            Some(signed) => self.extend(value, signed, true),
        }
    }

    fn extend(&mut self, value: Linear, signed: bool, whole: bool) -> Linear {
        let step = value.step as i32 as i64 as u64;
        let extended = Fact::Extended {
            value,
            signed,
            whole,
        };
        let known = self.facts.iter().position(|f| *f == extended);
        let i = known.unwrap_or_else(|| {
            self.facts.push(extended);
            self.facts.len() - 1
        });
        Linear::atom(Atom::Fact(i), step)
    }

    /// The base and largest byte offset of a lookup by an unsigned byte.
    /// Only split 64-bit sums. An address-size override can wrap the whole
    /// sum before the segment base is added.
    fn lookup(&mut self, mut v: Value) -> Option<(Linear, u64)> {
        let mut base = Linear::default();
        // The whole address is non-linear, so at most one addend is linear.
        loop {
            if self.func.ty(v) != Type::I64 {
                return None;
            }
            let Some(Op::Int(IntOp::Add, a, b)) = self.defs[v.0 as usize] else {
                break;
            };
            if let Some(at) = self.linear(a) {
                base = base.plus(at);
                v = b;
            } else {
                base = base.plus(self.linear(b)?);
                v = a;
            }
        }
        let (index, shift) = match self.defs[v.0 as usize] {
            Some(Op::Int(IntOp::Shl, index, by)) => {
                let Op::Constant(_, shift @ 0..=3) = self.defs[by.0 as usize]? else {
                    return None;
                };
                (index, shift)
            }
            _ => (v, 0),
        };
        let last = byte_offset(&self.defs, index, 1 << shift)?;
        Some((base, u64::from(last)))
    }

    /// Walk the SSA graph once per analysis. A full loop can have thousands
    /// of dependencies, with both operands referring to the same subgraph.
    fn linear(&mut self, root: Value) -> Option<Linear> {
        let mut parents = Vec::new();
        let mut v = root;
        loop {
            if !self.known.contains_key(&v) {
                let mut missing = None;
                let at = self.evaluate(v, &mut missing);
                if let Some(input) = missing {
                    parents.push(v);
                    v = input;
                    continue;
                }
                self.known.insert(v, at);
            }
            let Some(parent) = parents.pop() else {
                return self.known[&root].clone();
            };
            v = parent;
        }
    }

    fn evaluate(&mut self, v: Value, missing: &mut Option<Value>) -> Option<Linear> {
        let mut input = |v| {
            self.known.get(&v).cloned().unwrap_or_else(|| {
                *missing = Some(v);
                None
            })
        };
        let constant = |defs: &[Option<Op>], v: Value| match defs[v.0 as usize] {
            Some(Op::Constant(_, n)) => Some(n as u64),
            _ => None,
        };
        Some(match self.defs[v.0 as usize]? {
            Op::Constant(Type::I32 | Type::I64, n) => Linear {
                offset: n as u64,
                ..Linear::default()
            },
            Op::Int(IntOp::Add, a, b) => input(a)?.plus(input(b)?),
            Op::Int(IntOp::Sub, a, b) => input(a)?.plus(input(b)?.scaled(u64::MAX)),
            Op::Int(IntOp::Shl, a, b) => {
                let bits = if self.func.ty(a) == Type::I64 { 63 } else { 31 };
                let by = 1 << (constant(&self.defs, b)? & bits);
                input(a)?.scaled(by)
            }
            Op::Int(IntOp::Mul, a, b) => {
                let by = constant(&self.defs, b)?;
                input(a)?.scaled(by)
            }
            Op::IntUnary(IntUnary::Low32, a) => input(a)?,
            Op::IntUnary(kind @ (IntUnary::Widen | IntUnary::SignWiden), a) => {
                let value = input(a)?;
                self.extend(value, kind == IntUnary::SignWiden, false)
            }
            _ => return None,
        })
    }
}

/// An access at a constant offset from RSP at entry, of any distance.
pub(super) struct FrameAccess {
    pub pc: u64,
    pub store: bool,
    pub offset: i64,
    pub width: u8,
    /// Whether its address comes from RBP.
    pub pointer: bool,
    /// Whether a vector register holds the bytes.
    pub vector: bool,
}

/// The accesses of a form to its frame. RBP addresses it too if it is
/// `pointer` above RSP.
pub(super) fn frame_accesses(func: &Func, pointer: Option<u64>) -> Vec<FrameAccess> {
    let around = find_loop(func);
    let mut finder = Finder::new(func, around.as_ref());
    let mut out = Vec::new();
    for &(_, op) in func.blocks.iter().flat_map(|b| &b.insts) {
        let (addr, width, pc, store, ty) = match op {
            Op::Load {
                addr,
                width,
                pc,
                ty,
                ..
            } => (addr, width, pc, false, ty),
            Op::Store {
                addr,
                width,
                pc,
                value,
                ..
            } => (addr, width, pc, true, func.ty(value)),
            _ => continue,
        };
        let Some(at) = finder.linear(addr).filter(|at| at.step == 0) else {
            continue;
        };
        let (base, through) = match at.terms[..] {
            [(Atom::Register(4), 1)] => (Some(0), false),
            [(Atom::Register(5), 1)] => (pointer, true),
            _ => (None, false),
        };
        if let Some(base) = base
            && let offset = base.wrapping_add(at.offset) as i64
            && offset.checked_add(width.into()).is_some()
        {
            out.push(FrameAccess {
                pc,
                store,
                offset,
                width,
                pointer: through,
                vector: ty == Type::V128,
            });
        }
    }
    out
}

impl Admission64 {
    /// With `leased`, record which accesses can omit their guards. This
    /// requires a form with no promoted cells or hoisted loads: an unknown
    /// address may alias anything. Otherwise every access must be proved.
    pub(super) fn new(
        func: &Func,
        count: usize,
        mut frame: Vec<Frame64>,
        frame_pointer: Option<u64>,
        mut leased: Option<&mut Vec<(Value, u8, bool)>>,
    ) -> Option<Self> {
        let around = find_loop(func);
        let mut lookups = 0;
        let mut unknown = 0;
        let mut finder = Finder::new(func, around.as_ref());
        let mut streams = Vec::<Stream64>::new();
        let mut aligned = Vec::new();
        for (b, block) in func.blocks.iter().enumerate() {
            for &(_, op) in &block.insts {
                let (addr, width, write) = match op {
                    Op::Load { addr, width, .. } => (addr, width, false),
                    Op::Store { addr, width, .. } => (addr, width, true),
                    Op::Aligned { addr, .. } if leased.is_none() => {
                        aligned.push(finder.linear(addr)?);
                        continue;
                    }
                    _ => continue,
                };
                let (at, last, lookup) = if let Some(at) = finder.linear(addr) {
                    (at, 0, false)
                } else if !write && let Some((base, last)) = finder.lookup(addr) {
                    lookups += 1;
                    (base, last, true)
                } else if leased.is_some() {
                    unknown += 1;
                    continue;
                } else {
                    return None;
                };
                if let Some(sites) = &mut leased {
                    sites.push((addr, width, write));
                }
                let stream = Stream64 {
                    at,
                    lookup,
                    width: last + u64::from(width),
                    write,
                    entry: b == 0,
                    settled: false,
                };
                add_stream(&mut streams, stream);
            }
        }
        // Pay for a recoverable form only when the lease removes more
        // checks than remain, including at least one dynamic lookup.
        if leased.is_some_and(|sites| lookups == 0 || sites.len() <= unknown) {
            return None;
        }
        let trip = around.as_ref().and_then(|l| trip(&mut finder, l.charge));
        let mut inputs = if frame_pointer.is_some() {
            (1 << 4) | (1 << 5)
        } else if !frame.is_empty() {
            1 << 4
        } else {
            0
        };
        // Walk addresses first. A dependency shared with the trip count
        // must retain the stronger no-wrap requirement.
        let mut uses = vec![Use::Unused; finder.facts.len()];
        let mut work = Vec::new();
        for kind in [Use::Address, Use::Trip] {
            if kind == Use::Address {
                work.extend(streams.iter().map(|s| &s.at).chain(&aligned));
            } else if let Some(t) = &trip {
                work.extend([&t.a, &t.b]);
            }
            while let Some(at) = work.pop() {
                for &(atom, _) in &at.terms {
                    match atom {
                        Atom::Register(r) => inputs |= 1 << r,
                        Atom::Fact(i) if uses[i] == Use::Unused => {
                            uses[i] = kind;
                            let (Fact::Loaded { at, .. } | Fact::Extended { value: at, .. }) =
                                &finder.facts[i];
                            work.push(at);
                        }
                        _ => {}
                    }
                }
            }
        }
        frame.sort_unstable_by_key(|cell| cell.offset);
        // What does not depend on the entry is decided here, once.
        let sp = Atom::Register(4);
        let cell = |c: &Frame64| c.offset.into()..i128::from(c.offset) + i128::from(c.width);
        let own = |s: &Stream64| {
            let at = s.fixed(sp).filter(|_| s.entry && !s.lookup);
            at.is_some_and(|at| frame.iter().any(|c| cell(c) == at))
        };
        for s in &mut streams {
            let clear = |at: Range<i128>| {
                let apart = |c: Range<i128>| at.end <= c.start || c.end <= at.start;
                frame.iter().map(cell).all(apart)
            };
            s.settled = own(s) || s.fixed(sp).is_some_and(clear);
        }
        let mut once = Vec::new();
        for (i, load) in streams.iter().enumerate().filter(|(_, s)| s.entry) {
            for (j, store) in streams.iter().enumerate().filter(|(_, s)| s.write) {
                // The cell of an own load is compared with the store already.
                if !(own(load) && !store.entry || load.never_meets(store)) {
                    once.push((i, j));
                }
            }
        }
        Some(Self {
            count: count as u64,
            inputs,
            facts: finder.facts.into_iter().zip(uses).collect(),
            streams,
            aligned,
            trip,
            runs: runs(&frame),
            once,
            frame,
            frame_pointer,
        })
    }

    pub(crate) fn has_lookup(&self) -> bool {
        self.streams.iter().any(|s| s.lookup)
    }

    /// Whether the loop's own condition bounds a slice.
    pub(crate) fn counted(&self) -> bool {
        self.trip.is_some()
    }

    /// [`Self::admit_into`] with storage of its own.
    #[cfg(test)]
    pub(crate) fn admit(&self, entry: &Entry64<'_>, fuel: u64, limit: u64) -> Option<Slice64> {
        let mut slice = Slice64::default();
        self.admit_into(entry, fuel, limit, &mut slice)
            .then_some(slice)
    }

    /// The largest slice of at most `limit` iterations from this state, or
    /// false if the form may not run here. Then `slice` says nothing.
    pub(crate) fn admit_into(
        &self,
        entry: &Entry64<'_>,
        fuel: u64,
        limit: u64,
        slice: &mut Slice64,
    ) -> bool {
        self.slice(entry, fuel, limit, slice).is_some()
    }

    fn slice(&self, entry: &Entry64<'_>, fuel: u64, limit: u64, out: &mut Slice64) -> Option<()> {
        let from_frame = entry.regs[5].wrapping_sub(entry.regs[4]);
        if self.frame_pointer.is_some_and(|delta| delta != from_frame) {
            return None;
        }
        let Slice64 {
            grants,
            reads,
            facts,
            ..
        } = out;
        grants.clear();
        reads.clear();
        facts.clear();
        let values = Values { entry, facts };
        let mut trips = limit.min(fuel / self.count);
        for (fact, usage) in &self.facts {
            if *usage == Use::Unused {
                values.facts.push(0);
                continue;
            }
            let (value, signed, whole) = match fact {
                Fact::Loaded { at, width } => {
                    let address = values.first(at);
                    let value = (entry.read)(address, *width)?;
                    reads.push((address, *width, value));
                    values.facts.push(value);
                    continue;
                }
                Fact::Extended {
                    value,
                    signed,
                    whole,
                } => (value, *signed, *whole),
            };
            let entry = values.first(value);
            let (first, range) = if signed {
                (i64::from(entry as i32), i32::MIN.into()..=i32::MAX.into())
            } else {
                (i64::from(entry as u32), 0..=u32::MAX.into())
            };
            if *usage == Use::Address {
                if whole && entry != first as u64 {
                    return None;
                }
                trips = trips.min(within(first.into(), (value.step as i32).into(), range));
            }
            values.facts.push(first as u64);
        }
        if let Some(trip) = &self.trip {
            trips = trips.min(trip.count(&values));
        }
        // The first address of each stream, until the trip count is known.
        let window = i128::from(entry.window.start)..=i128::from(entry.window.end);
        for s in &self.streams {
            let first = values.first(&s.at);
            let last = *window.end() - i128::from(s.width);
            let range = *window.start()..=last;
            trips = trips.min(within(first.into(), s.at.step as i64, range));
            grants.push((first..first, s.write));
        }
        if trips == 0 {
            return None;
        }
        let aligned = |at: &Linear| {
            values.first(at).is_multiple_of(16) && (trips == 1 || at.step.is_multiple_of(16))
        };
        if !self.aligned.iter().all(aligned) {
            return None;
        }
        for (s, (span, _)) in self.streams.iter().zip(&mut *grants) {
            let first = span.start;
            let last = first.wrapping_add(s.at.step.wrapping_mul(trips - 1));
            *span = first.min(last)..first.max(last) + s.width;
        }
        let apart = |a: &Range<u64>, b: &Range<u64>| a.end <= b.start || b.end <= a.start;
        // A value loaded once must stay the memory's.
        let meet = |&(load, store): &(usize, usize)| !apart(&grants[load].0, &grants[store].0);
        if self.once.iter().any(meet) {
            return None;
        }
        // Bytes the form writes late may be read only through their cells,
        // whose own first values the entry block loads.
        for run in &self.runs {
            let start = entry.regs[4].wrapping_add_signed(run.offset.into());
            let span = start..start.checked_add(run.width)?;
            if span.start < entry.window.start || span.end > entry.window.end {
                return None;
            }
            for (s, (other, _)) in self.streams.iter().zip(&*grants) {
                if s.settled || apart(&span, other) {
                    continue;
                }
                // It may still lie between two cells.
                let clear = |cell: &Frame64| {
                    let start = entry.regs[4].wrapping_add_signed(cell.offset.into());
                    apart(&(start..start + u64::from(cell.width)), other)
                };
                if !self.frame[run.cells.clone()].iter().all(clear) {
                    return None;
                }
            }
            grants.push((span, true));
        }
        out.trips = trips;
        out.fuel = trips * self.count;
        Some(())
    }
}

/// How many of `first`, `first + step`, … lie in the range before one does
/// not. No range is longer than 64 bits, so that one division does.
fn within(first: i128, step: i64, range: std::ops::RangeInclusive<i128>) -> u64 {
    if !range.contains(&first) {
        return 0;
    }
    let left = match step.signum() {
        1 => range.end() - first,
        -1 => first - range.start(),
        _ => return u64::MAX,
    };
    (left as u64 / step.unsigned_abs()).saturating_add(1)
}

struct Values<'a> {
    entry: &'a Entry64<'a>,
    facts: &'a mut Vec<u64>,
}

impl Values<'_> {
    /// The form's value in the first iteration.
    fn first(&self, at: &Linear) -> u64 {
        at.terms.iter().fold(at.offset, |sum, &(atom, factor)| {
            let value = match atom {
                Atom::Register(r) => self.entry.regs[usize::from(r)],
                Atom::FsBase => self.entry.fs_base,
                Atom::GsBase => self.entry.gs_base,
                Atom::Fact(i) => self.facts[i],
                Atom::Param(_) => unreachable!("only while steps are unknown"),
            };
            sum.wrapping_add(value.wrapping_mul(factor))
        })
    }
}

/// Adds a stream, or widens one that it touches.
fn add_stream(streams: &mut Vec<Stream64>, new: Stream64) {
    let near = streams.iter_mut().find_map(|s| {
        let same = s.at.terms == new.at.terms
            && s.at.step == new.at.step
            && s.lookup == new.lookup
            && s.entry == new.entry
            && !new.entry;
        let from = new.at.offset.wrapping_sub(s.at.offset) as i64;
        let touches = from <= s.width as i64 && from >= -(new.width as i64);
        (same && touches).then_some((s, from))
    });
    let Some((s, from)) = near else {
        streams.push(new);
        return;
    };
    let end = (s.width as i64).max(from + new.width as i64);
    let start = from.min(0);
    s.at.offset = s.at.offset.wrapping_add_signed(start);
    s.width = (end - start) as u64;
    // Direct writable pages are readable. Table streams are always reads.
    s.write |= new.write;
}

fn trip(finder: &mut Finder<'_>, charge: Block) -> Option<Trip64> {
    let func = finder.func;
    let (cond, continues) = func.blocks.iter().find_map(|b| match &b.end {
        End::Branch { cond, taken, fall } => (taken.block == charge || fall.block == charge)
            .then_some((*cond, taken.block == charge)),
        _ => None,
    })?;
    let Some(Op::Test { flags, cond }) = finder.defs[cond.0 as usize] else {
        return None;
    };
    let Some(Op::Flags {
        kind, width, a, b, ..
    }) = finder.defs[flags.0 as usize]
    else {
        return None;
    };
    if width < 4 {
        return None;
    }
    let a = finder.linear(a)?;
    let b = if kind.reads_b() {
        finder.linear(b)?
    } else {
        Linear::default()
    };
    let trip = Trip64 {
        kind,
        width,
        a,
        b,
        cond: if continues { cond } else { negated(cond) },
    };
    trip.predicate().is_some().then_some(trip)
}

fn negated(cond: ConditionCode) -> ConditionCode {
    use ConditionCode as C;
    let pairs = [
        (C::o, C::no),
        (C::b, C::ae),
        (C::e, C::ne),
        (C::be, C::a),
        (C::s, C::ns),
        (C::p, C::np),
        (C::l, C::ge),
        (C::le, C::g),
    ];
    let other = pairs.into_iter().find_map(|(x, y)| {
        if cond == x {
            Some(y)
        } else {
            (cond == y).then_some(x)
        }
    });
    other.unwrap_or(C::None)
}

/// A comparison of a number with zero.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    NotZero,
    Zero,
    Less,
    GreaterEqual,
    LessEqual,
    Greater,
}

impl Trip64 {
    /// What continues the loop: a sign of the result, or of the signed or
    /// unsigned difference of the operands.
    fn predicate(&self) -> Option<(Sign, Option<bool>)> {
        use ConditionCode as C;
        use Sign::*;
        let result = matches!(
            self.kind,
            FlagKind::Sub
                | FlagKind::Add
                | FlagKind::Logic
                | FlagKind::Increment
                | FlagKind::Decrement
        );
        let compare = self.kind == FlagKind::Sub;
        // A step or a logical result leaves its sign in SF, and OF only at
        // the end of the range.
        let own = matches!(
            self.kind,
            FlagKind::Logic | FlagKind::Increment | FlagKind::Decrement
        );
        let signed = compare.then_some(true);
        Some(match self.cond {
            C::ne if result => (NotZero, None),
            C::e if result => (Zero, None),
            C::s if result => (Less, None),
            C::ns if result => (GreaterEqual, None),
            C::l if compare || own => (Less, signed),
            C::ge if compare || own => (GreaterEqual, signed),
            C::le if compare || own => (LessEqual, signed),
            C::g if compare || own => (Greater, signed),
            C::b if compare => (Less, Some(false)),
            C::ae if compare => (GreaterEqual, Some(false)),
            C::be if compare => (LessEqual, Some(false)),
            C::a if compare => (Greater, Some(false)),
            _ => return None,
        })
    }

    /// The iterations up to the one that leaves, if nothing wraps before.
    fn count(&self, values: &Values<'_>) -> u64 {
        let Some((sign, operands)) = self.predicate() else {
            return u64::MAX;
        };
        let bits = u32::from(self.width) * 8;
        let extend = |v: u64, signed: bool| {
            let v = v << (64 - bits);
            if signed {
                i128::from(v as i64 >> (64 - bits))
            } else {
                i128::from(v >> (64 - bits))
            }
        };
        let (a, b) = (values.first(&self.a), values.first(&self.b));
        let (result, step) = match self.kind {
            FlagKind::Sub => (a.wrapping_sub(b), self.a.step.wrapping_sub(self.b.step)),
            FlagKind::Add => (a.wrapping_add(b), self.a.step.wrapping_add(self.b.step)),
            FlagKind::Increment => (a.wrapping_add(1), self.a.step),
            FlagKind::Decrement => (a.wrapping_sub(1), self.a.step),
            _ => (a, self.a.step),
        };
        let step = extend(step, true);
        let first = match operands {
            Some(signed) => extend(a, signed) - extend(b, signed),
            None => extend(result, true),
        };
        // Neither exceeds 64 bits without its sign.
        let (size, by) = (first.unsigned_abs() as u64, step.unsigned_abs() as u64);
        // The first iteration whose condition fails, counted from 0.
        let last = match (sign, step.signum()) {
            (Sign::NotZero, _) if first == 0 => 0,
            (Sign::NotZero, 0) => return u64::MAX,
            (Sign::NotZero, way) => {
                // The distance to zero modulo the width.
                let whole = extend(result, false) as u64;
                let distance = if way < 0 {
                    whole
                } else {
                    whole.wrapping_neg() & (u64::MAX >> (64 - bits))
                };
                if !distance.is_multiple_of(by) {
                    return u64::MAX;
                }
                distance / by
            }
            (Sign::Zero, 0) if first == 0 => return u64::MAX,
            (Sign::Zero, _) => u64::from(first == 0),
            (Sign::Less, _) if first >= 0 => 0,
            (Sign::Less, 1) => size.div_ceil(by),
            (Sign::GreaterEqual, _) if first < 0 => 0,
            (Sign::GreaterEqual, -1) => (size / by).saturating_add(1),
            (Sign::LessEqual, _) if first > 0 => 0,
            (Sign::LessEqual, 1) => (size / by).saturating_add(1),
            (Sign::Greater, _) if first <= 0 => 0,
            (Sign::Greater, -1) => size.div_ceil(by),
            _ => return u64::MAX,
        };
        last.saturating_add(1)
    }
}
