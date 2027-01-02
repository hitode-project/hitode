//! Whole-loop NEON kernels for media and block memory loops.
//!
//! A plan compares what an iteration stores with the kernel's definition,
//! using `dataflow` rather than an instruction pattern. The owner calls the
//! kernel before the Tier-2 region and always leaves an iteration for it.
//! That iteration recomputes scratch registers, vectors and flags, so the
//! kernel only advances memory, linear registers and the counter.
//!
//! The backedge of the Tier-1 loop calls the kernel directly when enough
//! iterations remain, and otherwise stays in the loop.
use super::{
    abi::{self, imm, r},
    dataflow::{Access as Touch, Id, Iteration, Linear, Node, Store, Sum, Terms, ZERO},
    shadow::Runtime,
    tier1::Unit,
    tier2,
};
use crate::{
    asm::Asm,
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
    },
    policy::amd64::{HELD, MIN_BLOCK_BYTES, MIN_LINKED_COPY_BYTES, MIN_PACK, MIN_ROWS, TRACE},
    translate::front::amd64::{FlowControl, Instruction, K, M, gpr, trace, width},
};
use adv_cpu_core::amd64::{Access, Amd64State, DirectLease, SparseMemory};
use std::{arch::aarch64::*, cell::RefCell, ops::Range};

const PAGE: u64 = adv_cpu_core::amd64::PAGE_SIZE as u64;

/// Iterations in one batch of the pack kernel.
const PACK: u64 = 8;
const MAX_STREAMS: usize = 12;

struct Latch {
    counter: usize,
    narrow: bool,
    step: u64,
    /// The loop continues at or above this value, or until zero.
    floor: Option<u64>,
}

impl Latch {
    /// Also return which instructions belong to the latch.
    fn parse(insns: &[Instruction]) -> Option<(Self, [usize; 2])> {
        let (jump, body) = insns.split_last()?;
        // Moves and LEA can separate the comparison from its branch.
        let setter = body.iter().rposition(|i| i.rflags_modified() != 0)?;
        let i = &body[setter];
        let reg = i.op0_register();
        if i.op0_kind() != K::Register || !(reg.is_gpr32() || reg.is_gpr64()) {
            return None;
        }
        let immediate = |i: &Instruction| {
            let value = match i.op1_kind() {
                K::Register | K::Memory => return None,
                _ => i.immediate(1),
            };
            Some(if width(i) == 32 {
                value as u32 as u64
            } else {
                value
            })
        };
        let (update, step, floor) = match (i.mnemonic(), jump.mnemonic()) {
            (M::Dec, M::Jne) => (setter, 1, None),
            (M::Sub, M::Jne) => (setter, immediate(i)?, None),
            (M::Cmp, M::Jae) => {
                let update = body[..setter]
                    .iter()
                    .rposition(|j| j.mnemonic() == M::Sub && j.op0_register() == reg)?;
                (update, immediate(&body[update])?, Some(immediate(i)?))
            }
            _ => return None,
        };
        // A lower floor would let the counter wrap before the exit.
        if step == 0 || floor.is_some_and(|floor| floor < step) {
            return None;
        }
        Some((
            Self {
                counter: gpr(reg).index,
                narrow: reg.is_gpr32(),
                step,
                floor,
            },
            [update, setter],
        ))
    }

    fn value(&self, state: &Amd64State) -> u64 {
        let value = state.regs[self.counter];
        if self.narrow {
            value as u32 as u64
        } else {
            value
        }
    }

    fn trips(&self, state: &Amd64State) -> Option<u64> {
        let value = self.value(state);
        match self.floor {
            Some(floor) => Some(value.checked_sub(floor)? / self.step + 1),
            None => value.is_multiple_of(self.step).then_some(value / self.step),
        }
    }
}

/// All accesses whose addresses differ only by a constant.
struct Stream {
    at: Linear,
    bytes: u64,
    step: Linear,
    read: bool,
    write: bool,
    /// Address modulo 16 that satisfies the aligned operands.
    align: Option<u64>,
}

/// The run-time part of a stream.
struct Operand {
    start: Sum,
    step: Sum,
    bytes: u64,
    read: bool,
    write: bool,
    align: Option<u64>,
}

type Grants = [(Range<u64>, Access); 2 * MAX_STREAMS];

/// An address relative to its stream.
#[derive(Clone, Copy)]
struct Pointer {
    stream: usize,
    offset: u64,
}

/// One byte repeated in every other lane of a 16-byte vector.
#[derive(Clone, Copy)]
enum Splat {
    Memory(Pointer),
    Vector { register: u8, first: u8 },
}

#[derive(Clone, Copy)]
enum Channel {
    Zero,
    Shared(Pointer),
    Pair(Pointer, Pointer),
}

/// `sat_u8((((a + b) + (c + d)) + round) >> shift)` with saturating word
/// additions. Each letter is a PMADDUBSW pair in `rows` and `taps` order.
struct Filter {
    rows: [Pointer; 8],
    taps: [Splat; 8],
    round: [Splat; 2],
    shift: u8,
    average: bool,
    to: Pointer,
}

enum Kind {
    Copy {
        from: Pointer,
        to: Pointer,
        bytes: u64,
    },
    Fill {
        to: Pointer,
        bytes: u64,
        value: u8,
    },
    Filter(Box<Filter>),
    /// Two four-byte pixels per iteration and row.
    Pack(Vec<(Pointer, [Channel; 4])>),
}

/// Cached validated direct-view page grants for repeated kernel invocations
/// while the memory view's generation stays unchanged.
#[derive(Default)]
struct LeaseCache {
    lease: Option<DirectLease>,
    held: Vec<(Range<u64>, Access)>,
}

impl LeaseCache {
    fn page_range(span: &Range<u64>) -> Range<u64> {
        let start = span.start & !(PAGE - 1);
        let end = ((span.end - 1) & !(PAGE - 1)).saturating_add(PAGE);
        start..end
    }

    fn coalesce(&mut self) {
        self.held
            .sort_unstable_by_key(|(r, a)| (*a == Access::Write, r.start));
        self.held.dedup_by(|(next, b), (prev, a)| {
            if a != b || next.start > prev.end {
                return false;
            }
            prev.end = prev.end.max(next.end);
            true
        });
    }

    fn grant(
        &mut self,
        memory: &mut SparseMemory,
        grants: &[(Range<u64>, Access)],
    ) -> Option<usize> {
        if let Some(lease) = self.lease
            && let Some(base) = memory.direct_base(lease)
        {
            if grants.iter().all(|(span, access)| {
                self.held
                    .iter()
                    .any(|(h, a)| a == access && span.start >= h.start && span.end <= h.end)
            }) {
                return Some(base);
            }
            let mut missing = Vec::new();
            for (span, access) in grants {
                let mut at = span.start;
                for (h, a) in &self.held {
                    if a != access || h.end <= at {
                        continue;
                    }
                    if h.start >= span.end {
                        break;
                    }
                    if at < h.start {
                        missing.push((at..h.start, *access));
                    }
                    at = h.end;
                    if at >= span.end {
                        break;
                    }
                }
                if at < span.end {
                    missing.push((at..span.end, *access));
                }
            }
            if missing.is_empty() {
                return Some(base);
            }
            let lease = memory.direct_lease(&missing)?;
            let base = memory.direct_base(lease)?;
            self.lease = Some(lease);
            for (span, access) in grants {
                self.held.push((Self::page_range(span), *access));
            }
            self.coalesce();
            if self.held.len() > HELD {
                self.held.clear();
                for (span, access) in grants {
                    self.held.push((Self::page_range(span), *access));
                }
                self.coalesce();
            }
            return Some(base);
        }
        self.held.clear();
        let lease = memory.direct_lease(grants)?;
        let base = memory.direct_base(lease)?;
        self.lease = Some(lease);
        for (span, access) in grants {
            self.held.push((Self::page_range(span), *access));
        }
        self.coalesce();
        Some(base)
    }
}

pub(super) struct Kernel {
    kind: Kind,
    operands: Vec<Operand>,
    steps: Vec<(usize, Sum)>,
    /// Dword values and their steps. They must stay below 2^31.
    narrow: Vec<(Sum, Sum)>,
    latch: Latch,
    count: u64,
    /// The owner's slot for observed iterations.
    pub counter: usize,
    lease_cache: RefCell<LeaseCache>,
}

fn combine(terms: &Terms, steps: &[Linear; 16]) -> Option<Linear> {
    terms
        .iter()
        .zip(steps)
        .filter(|(k, _)| **k != 0)
        .try_fold(Linear::ZERO, |sum, (&k, &s)| sum.add(s, k))
}

fn streams(accesses: &[Touch], steps: &[Linear; 16]) -> Option<Vec<Stream>> {
    let mut streams: Vec<Stream> = vec![];
    for a in accesses {
        let bytes = i64::from(a.bytes);
        let end = a.at.constant.checked_add(bytes)?;
        let align = a.aligned.then_some(a.at.constant);
        let Some(s) = streams.iter_mut().find(|s| s.at.terms == a.at.terms) else {
            streams.push(Stream {
                at: a.at,
                bytes: a.bytes.into(),
                step: combine(&a.at.terms, steps)?,
                read: !a.write,
                write: a.write,
                align: align.map(|at| at.rem_euclid(16) as u64),
            });
            continue;
        };
        let start = s.at.constant.min(a.at.constant);
        let end = end.max(s.at.constant.checked_add(s.bytes as i64)?);
        s.bytes = end.checked_sub(start)? as u64;
        s.at.constant = start;
        s.read |= !a.write;
        s.write |= a.write;
        if let Some(at) = align {
            let at = at.rem_euclid(16) as u64;
            if s.align.is_some_and(|other| other != at) {
                return None;
            }
            s.align = Some(at);
        }
    }
    // The displacement was only needed to compare the operands.
    for s in &mut streams {
        s.align = s
            .align
            .map(|at| (s.at.constant.rem_euclid(16) as u64 + 16 - at) % 16);
    }
    Some(streams)
}

struct Matcher<'a> {
    it: &'a Iteration,
    streams: &'a [Stream],
}

impl Matcher<'_> {
    fn node(&self, id: Id) -> Node {
        self.it.nodes[id as usize]
    }

    fn load(&self, id: Id) -> Option<(Terms, i64)> {
        match self.node(id) {
            Node::Load(terms, at) => Some((terms, at)),
            _ => None,
        }
    }

    fn pointer(&self, terms: &Terms, at: i64) -> Option<Pointer> {
        let stream = self.streams.iter().position(|s| s.at.terms == *terms)?;
        let offset = at.checked_sub(self.streams[stream].at.constant)? as u64;
        Some(Pointer { stream, offset })
    }

    fn target(&self, store: &Store) -> Option<Pointer> {
        self.pointer(&store.at.terms, store.at.constant)
    }

    /// Unrolled 16-byte stores that cover one contiguous block.
    fn block(&self) -> Option<Kind> {
        let first = self.it.stores.iter().min_by_key(|s| s.at.constant)?;
        let bytes = 16 * self.it.stores.len() as u64;
        let mut starts: Vec<_> = self.it.stores.iter().map(|s| s.at.constant).collect();
        starts.sort_unstable();
        if self.it.stores.len() < 2
            || starts
                .windows(2)
                .any(|w| w[0].checked_add(16) != Some(w[1]))
            || self
                .it
                .stores
                .iter()
                .any(|s| s.at.terms != first.at.terms || s.bytes.len() != 16)
        {
            return None;
        }
        let to = self.target(first)?;
        if self.streams[to.stream].read {
            return None;
        }
        match self.node(first.bytes[0]) {
            Node::Vector(value, _) => {
                let same = |s: &Store| {
                    (0..16).all(|b| self.node(s.bytes[b]) == Node::Vector(value, b as u8))
                };
                (self.it.stores.iter().all(same)).then_some(Kind::Fill { to, bytes, value })
            }
            Node::Load(terms, at) => {
                let same = |s: &Store| {
                    let from = at.wrapping_add(s.at.constant.wrapping_sub(first.at.constant));
                    (0..16).all(|b| {
                        self.node(s.bytes[b]) == Node::Load(terms, from.wrapping_add(b as i64))
                    })
                };
                if !self.it.stores.iter().all(same) {
                    return None;
                }
                let from = self.pointer(&terms, at)?;
                Some(Kind::Copy { from, to, bytes })
            }
            _ => None,
        }
    }

    fn pack(&self) -> Option<Kind> {
        let mut rows = vec![];
        for (n, store) in self.it.stores.iter().enumerate() {
            let to = self.target(store)?;
            // Batches can write separate rows only when no row reads them.
            if store.bytes.len() != 8
                || self.streams[to.stream].read
                || self.it.stores[..n]
                    .iter()
                    .any(|s| s.at.terms == store.at.terms)
            {
                return None;
            }
            let mut channels = [Channel::Zero; 4];
            for (c, channel) in channels.iter_mut().enumerate() {
                let (a, b) = (store.bytes[c], store.bytes[c + 4]);
                if (a, b) == (ZERO, ZERO) {
                    continue;
                }
                let (left, right) = (self.load(a)?, self.load(b)?);
                let left = self.pointer(&left.0, left.1)?;
                *channel = if a == b {
                    Channel::Shared(left)
                } else {
                    Channel::Pair(left, self.pointer(&right.0, right.1)?)
                };
            }
            rows.push((to, channels));
        }
        (!rows.is_empty()).then_some(Kind::Pack(rows))
    }

    /// The bytes must be `first`, `first + 2`, ..., `first + 14`.
    fn splat(&self, mut ids: Vec<Id>) -> Option<Splat> {
        ids.sort_unstable();
        ids.dedup();
        let mut nodes: Vec<_> = ids.into_iter().map(|id| self.node(id)).collect();
        nodes.sort_unstable_by_key(|n| match n {
            Node::Vector(_, b) => i64::from(*b),
            Node::Load(_, at) => *at,
            _ => 0,
        });
        if nodes.len() != 8 {
            return None;
        }
        match nodes[0] {
            Node::Vector(register, first) => (0..8)
                .all(|n| nodes[n as usize] == Node::Vector(register, first + 2 * n))
                .then_some(Splat::Vector { register, first }),
            Node::Load(terms, at) => {
                let same = (0..8).all(|n| {
                    at.checked_add(2 * n as i64)
                        .is_some_and(|off| nodes[n] == Node::Load(terms, off))
                });
                let pointer = self.pointer(&terms, at)?;
                (same
                    && self.streams[pointer.stream].step == Linear::ZERO
                    && !self.streams[pointer.stream].write)
                    .then_some(Splat::Memory(pointer))
            }
            _ => None,
        }
    }

    /// Split a pixel into its sources, each with a (row, tap) leaf. Sorting
    /// by row address removes the commutative choices.
    #[allow(clippy::type_complexity)]
    fn pixel(&self, id: Id, lane: i64) -> Option<([((Terms, i64), Id); 8], [Id; 2], u8)> {
        let Node::Saturate(word) = self.node(id) else {
            return None;
        };
        let Node::Shift(sum, shift) = self.node(word) else {
            return None;
        };
        let add = |id| match self.node(id) {
            Node::Add(a, b) => Some((a, b)),
            _ => None,
        };
        let dots = |id| {
            let (left, right) = add(id)?;
            let mut pairs = [[None; 2]; 2];
            for (pair, side) in pairs.iter_mut().zip([left, right]) {
                let (a, b) = add(side)?;
                for (to, dot) in pair.iter_mut().zip([a, b]) {
                    let Node::Dot(products) = self.node(dot) else {
                        return None;
                    };
                    let mut leaves = [((([0; 16]), 0), ZERO); 2];
                    for (leaf, (row, tap)) in leaves.iter_mut().zip(products) {
                        let (terms, at) = self.load(row)?;
                        *leaf = ((terms, at.wrapping_sub(lane)), tap);
                    }
                    leaves.sort_unstable();
                    *to = Some(leaves);
                }
                pair.sort_unstable();
            }
            pairs.sort_unstable();
            let mut flat = pairs.into_iter().flatten().flatten().flatten();
            Some(std::array::from_fn(|_| flat.next().unwrap()))
        };
        let (a, b) = add(sum)?;
        let (leaves, round) = dots(a)
            .map(|d| (d, b))
            .or_else(|| dots(b).map(|d| (d, a)))?;
        let Node::Word(low, high) = self.node(round) else {
            return None;
        };
        Some((leaves, [low, high], shift))
    }

    fn filter(&self) -> Option<Kind> {
        let [store] = &self.it.stores[..] else {
            return None;
        };
        if store.bytes.len() != 16 {
            return None;
        }
        let to = self.target(store)?;
        let mut average = None;
        let mut first = None;
        let mut taps: [Vec<Id>; 8] = Default::default();
        let mut rounds: [Vec<Id>; 2] = Default::default();
        for (lane, &id) in store.bytes.iter().enumerate() {
            let lane = lane as i64;
            let previous = Node::Load(store.at.terms, store.at.constant.wrapping_add(lane));
            let (value, blend) = match self.node(id) {
                Node::Average(a, b) if self.node(a) == previous => (b, true),
                Node::Average(a, b) if self.node(b) == previous => (a, true),
                _ => (id, false),
            };
            let (leaves, round, shift) = self.pixel(value, lane)?;
            let rows = leaves.map(|(row, _)| row);
            // A repeated row would make the order of its taps ambiguous.
            if *average.get_or_insert(blend) != blend
                || *first.get_or_insert((rows, shift)) != (rows, shift)
                || (0..8).any(|k| rows[..k].contains(&rows[k]))
            {
                return None;
            }
            for (tap, (_, id)) in taps.iter_mut().zip(leaves) {
                tap.push(id);
            }
            for (to, id) in rounds.iter_mut().zip(round) {
                to.push(id);
            }
        }
        let (rows, shift) = first?;
        let average = average?;
        let output = &self.streams[to.stream];
        if output.read != average || output.bytes != 16 {
            return None;
        }
        let mut pointers = [to; 8];
        for (p, (terms, at)) in pointers.iter_mut().zip(rows) {
            *p = self.pointer(&terms, at)?;
        }
        // One stride for all rows lets a single offset advance them.
        let step = self.streams[pointers[0].stream].step;
        if pointers.iter().any(|p| self.streams[p.stream].step != step) {
            return None;
        }
        let mut splats = [Splat::Vector {
            register: 0,
            first: 0,
        }; 8];
        for (to, ids) in splats.iter_mut().zip(taps) {
            *to = self.splat(ids)?;
        }
        let [low, high] = rounds;
        Some(Kind::Filter(Box::new(Filter {
            rows: pointers,
            taps: splats,
            round: [self.splat(low)?, self.splat(high)?],
            shift,
            average,
            to,
        })))
    }
}

/// The native side of `Kernel::attach`.
unsafe extern "C" fn enter(
    state: *mut Amd64State,
    run: *mut Runtime,
    fuel: u64,
    kernel: *const Kernel,
) -> u64 {
    // SAFETY: enter_native lends the state and the owner exclusively to this
    // invocation. The kernel lives as long as the code that names it.
    let (state, run, kernel) = unsafe { (&mut *state, &mut *run, &*kernel) };
    let memory = unsafe { &mut *run.memory };
    let Some(n) = kernel.batch(memory, state, fuel, kernel.linked_minimum()) else {
        return fuel;
    };
    let counts = unsafe { &mut *run.counts };
    counts.kernel_runs += 1;
    counts.kernel_iterations += n;
    // SAFETY: the owner freezes the table until native code has returned.
    let hits = unsafe { &mut *run.counters.add(kernel.counter) };
    *hits += n;
    fuel - n * kernel.count
}

impl Kernel {
    /// Short loops and unrolled filters spanning two traces can run a kernel
    /// immediately. Longer loops wait for a hot link to the entry.
    pub fn discover(memory: &mut SparseMemory, rip: u64) -> (Vec<Instruction>, Option<Self>) {
        let insns = trace(memory, rip);
        if tier2::candidate(&insns) {
            let kernel = Self::detect(&insns);
            return (insns, kernel);
        }
        if insns.len() < TRACE {
            return (insns, None);
        }
        let last = &insns[insns.len() - 1];
        if last.next_ip() < rip
            || match last.flow_control() {
                FlowControl::Next => false,
                // A backward branch ends its trace on purpose.
                FlowControl::ConditionalBranch => last.near_branch_target() <= last.ip(),
                _ => true,
            }
        {
            return (insns, None);
        }
        // Most paths run into this next unit anyway, so watching its bytes
        // early changes little.
        let rest = trace(memory, last.next_ip());
        let whole = [&insns[..], &rest].concat();
        if tier2::candidate(&whole) {
            let kernel = Self::detect(&whole);
            return (whole, kernel);
        }
        (insns, None)
    }

    /// Route the backedge of a Tier-1 loop. Short remainders stay native. A
    /// refused call leaves through the owner, which has other loop plans.
    pub fn attach(&self, unit: &mut Unit, head: u64) {
        let Some(link) = unit.links.iter().find(|l| l.target == head) else {
            return;
        };
        let base = unit.words.len() * 4;
        let step = self.latch.step;
        let least = (self.linked_minimum() + 1).saturating_mul(step);
        let enough = match self.latch.floor {
            Some(floor) => floor.saturating_add(least - step),
            None => least,
        };
        if self.latch.narrow && enough > u64::from(u32::MAX) {
            return;
        }
        let size = if self.latch.narrow { W } else { X };
        let mut a = Asm::new();
        let branch = |a: &mut Asm, cond: Option<Cond>, to: usize| {
            let by = to as i32 - (base + a.offset()) as i32;
            a.emit(cond.map_or_else(|| a::b(by), |c| a::b_cond(c, by)));
        };
        imm(&mut a, r(4), enough);
        a.emit(a::cmp(size, abi::pinned(self.latch.counter), r(4), Lsl, 0));
        branch(&mut a, Some(Cond::Lo), unit.entry);
        let fp_clean = matches!(
            self.kind,
            Kind::Copy { .. } | Kind::Fill { .. } | Kind::Pack(_)
        );
        abi::call(
            &mut a,
            enter as *const () as usize,
            std::ptr::from_ref(self) as u64,
            fp_clean,
        );
        branch(&mut a, Some(Cond::Ne), unit.entry);
        branch(&mut a, None, link.cold);
        unit.words[link.offset / 4] = a::b((base - link.offset) as i32);
        unit.words.extend(a.finish());
    }

    fn linked_minimum(&self) -> u64 {
        match self.kind {
            Kind::Copy { bytes, .. } => MIN_LINKED_COPY_BYTES.div_ceil(bytes),
            _ => self.least(),
        }
    }

    fn least(&self) -> u64 {
        match self.kind {
            Kind::Copy { bytes, .. } | Kind::Fill { bytes, .. } => MIN_BLOCK_BYTES.div_ceil(bytes),
            Kind::Filter(_) => MIN_ROWS,
            Kind::Pack(_) => MIN_PACK,
        }
    }

    /// Called only on a Tier-2 candidate, whose last branch targets the head.
    pub fn detect(insns: &[Instruction]) -> Option<Self> {
        let (latch, own) = Latch::parse(insns)?;
        let body = &insns[..insns.len() - 1];
        let rest = body
            .iter()
            .enumerate()
            .filter(|(n, _)| !own.contains(n))
            .map(|(_, i)| i);
        let mut it = Iteration::run(rest)?;
        let steps = it.steps(latch.counter)?;
        let streams = streams(&it.accesses, &steps)?;
        let matcher = Matcher {
            it: &it,
            streams: &streams,
        };
        let kind = matcher
            .block()
            .or_else(|| matcher.filter())
            .or_else(|| matcher.pack())?;
        // Constant values are the same on every iteration, like immediates.
        it.narrow.dedup();
        let narrow = it
            .narrow
            .iter()
            .map(|v| Some((Sum::new(v)?, Sum::new(&combine(&v.terms, &steps)?)?)))
            .collect::<Option<_>>()?;
        let operands: Vec<_> = streams
            .iter()
            .map(|s| {
                Some(Operand {
                    start: Sum::new(&s.at)?,
                    step: Sum::new(&s.step)?,
                    bytes: s.bytes,
                    read: s.read,
                    write: s.write,
                    align: s.align,
                })
            })
            .collect::<Option<_>>()?;
        if operands.len() > MAX_STREAMS {
            return None;
        }
        let steps = steps
            .iter()
            .enumerate()
            .filter(|(_, s)| **s != Linear::ZERO)
            .map(|(r, s)| Some((r, Sum::new(s)?)))
            .collect::<Option<_>>()?;
        Some(Self {
            kind,
            operands,
            steps,
            narrow,
            latch,
            count: insns.len() as u64,
            counter: 0,
            lease_cache: RefCell::default(),
        })
    }

    /// Run whole iterations and return their number. The caller must still
    /// have fuel for the next one, which these checks cover as well.
    pub fn run(&self, memory: &mut SparseMemory, state: &mut Amd64State, fuel: u64) -> Option<u64> {
        self.batch(memory, state, fuel, self.least())
    }

    fn batch(
        &self,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        minimum: u64,
    ) -> Option<u64> {
        let mut n = self
            .latch
            .trips(state)?
            .min(fuel / self.count)
            .checked_sub(1)?;
        if matches!(self.kind, Kind::Pack(_)) {
            n -= n % PACK;
        }
        if n < minimum {
            return None;
        }
        let regs = &state.regs;
        for (value, step) in &self.narrow {
            let first = value.exact(regs);
            let last = first + i128::from(step.eval(regs) as i64) * i128::from(n);
            if !(0..1 << 31).contains(&first) || !(0..1 << 31).contains(&last) {
                return None;
            }
        }
        let mut addresses = [(0, 0); MAX_STREAMS];
        let mut spans: [Range<u64>; MAX_STREAMS] = Default::default();
        for ((s, address), to) in self.operands.iter().zip(&mut addresses).zip(&mut spans) {
            let start = s.start.eval(regs);
            let step = s.step.eval(regs) as i64;
            if s.align.is_some_and(|at| start % 16 != at || step % 16 != 0) {
                return None;
            }
            let last = i128::from(start) + i128::from(step) * i128::from(n);
            let low = u64::try_from(last.min(start.into())).ok()?;
            let high = u64::try_from(last.max(start.into())).ok()?;
            *address = (start, step);
            *to = low..high.checked_add(s.bytes)?;
        }
        let mut grants: Grants = [const { (0..0, Access::Read) }; _];
        let grants = self.grants(&spans[..self.operands.len()], &mut grants)?;
        let base = self.lease_cache.borrow_mut().grant(memory, grants)?;
        // SAFETY: every access stays in a granted span of the direct view
        // validated for the current memory generation. Written spans are
        // disjoint from all others, apart from the filter reading its own
        // output row first. All pointers end before returning.
        unsafe {
            let cursor = |p: Pointer| {
                let (start, step) = addresses[p.stream];
                Cursor {
                    at: base.wrapping_add((start + p.offset) as usize) as *mut u8,
                    step: step as isize,
                }
            };
            self.execute(state, cursor, n as usize)?;
        }
        // Steps only depend on registers that stay the same.
        for (reg, step) in &self.steps {
            let step = step.eval(&state.regs);
            state.regs[*reg] = state.regs[*reg].wrapping_add(step.wrapping_mul(n));
        }
        state.regs[self.latch.counter] = self.latch.value(state) - n * self.latch.step;
        Some(n)
    }

    /// Merge the reads that share pages. Refuse any other overlap.
    fn grants<'a>(
        &self,
        spans: &[Range<u64>],
        to: &'a mut Grants,
    ) -> Option<&'a [(Range<u64>, Access)]> {
        let mut len = 0;
        for (s, span) in self.operands.iter().zip(spans) {
            if !s.read {
                continue;
            }
            // Rows of one image touch the same pages. Extend a grant that
            // already covers the start or end of this span.
            let near = |a: &Range<u64>, b: &Range<u64>| {
                b.end
                    .checked_next_multiple_of(PAGE)
                    .is_some_and(|end| a.start <= end)
                    && a.end
                        .checked_next_multiple_of(PAGE)
                        .is_some_and(|end| b.start <= end)
            };
            if let Some((kept, _)) = to[..len].iter_mut().find(|(kept, _)| near(kept, span)) {
                *kept = kept.start.min(span.start)..kept.end.max(span.end);
            } else {
                to[len] = (span.clone(), Access::Read);
                len += 1;
            }
        }
        for (n, (s, span)) in self.operands.iter().zip(spans).enumerate() {
            if s.write {
                let clash = |(k, other): (usize, &Range<u64>)| {
                    k != n && span.start < other.end && other.start < span.end
                };
                if spans.iter().enumerate().any(clash) {
                    return None;
                }
                to[len] = (span.clone(), Access::Write);
                len += 1;
            }
        }
        Some(&to[..len])
    }

    /// Decline before the first store if a value rules out the kernel.
    ///
    /// # Safety
    /// `cursor` must return pointers that are valid for `n` iterations of
    /// each operand, plus the operand that follows.
    unsafe fn execute(
        &self,
        state: &Amd64State,
        cursor: impl Fn(Pointer) -> Cursor,
        n: usize,
    ) -> Option<()> {
        // SAFETY: the caller provides the operands of every iteration.
        unsafe {
            match &self.kind {
                &Kind::Copy { from, to, bytes } => {
                    let (from, to) = (cursor(from), cursor(to));
                    if from.step != bytes as isize || to.step != bytes as isize {
                        return None;
                    }
                    std::ptr::copy_nonoverlapping(from.at, to.at, n * bytes as usize);
                }
                &Kind::Fill { to, bytes, value } => {
                    let to = cursor(to);
                    if to.step != bytes as isize {
                        return None;
                    }
                    let v = vld1q_u8(state.xmm[value as usize].as_ptr());
                    for block in 0..n * bytes as usize / 32 {
                        vst1q_u8_x2(to.at.add(block * 32), uint8x16x2_t(v, v));
                    }
                    if !(n * bytes as usize).is_multiple_of(32) {
                        vst1q_u8(to.at.add(n * bytes as usize - 16), v);
                    }
                }
                Kind::Filter(f) => {
                    let splat = |s: Splat| match s {
                        Splat::Memory(p) => {
                            let at = cursor(p).at;
                            let mut bytes = [0; 16];
                            std::ptr::copy_nonoverlapping(at, bytes.as_mut_ptr(), 15);
                            uniform(bytes, 0)
                        }
                        Splat::Vector { register, first } => {
                            uniform(state.xmm[register as usize], first)
                        }
                    };
                    let mut taps = [0; 8];
                    for (to, &from) in taps.iter_mut().zip(&f.taps) {
                        *to = splat(from)? as i8 as i16;
                    }
                    let round = i16::from_le_bytes([splat(f.round[0])?, splat(f.round[1])?]);
                    let rows = f.rows.map(&cursor);
                    let run = if f.average {
                        filter::<true>
                    } else {
                        filter::<false>
                    };
                    run(rows, taps, round, f.shift, cursor(f.to), n);
                }
                Kind::Pack(rows) => {
                    // Prove the layout of every row before writing any.
                    let mut planes = Vec::with_capacity(rows.len());
                    for (to, channels) in rows {
                        let to = cursor(*to);
                        if to.step != 8 {
                            return None;
                        }
                        let mut sources = [Plane::Zero; 4];
                        for (source, channel) in sources.iter_mut().zip(channels) {
                            *source = match *channel {
                                Channel::Zero => Plane::Zero,
                                Channel::Shared(p) if cursor(p).step == 1 => {
                                    Plane::Half(cursor(p).at)
                                }
                                Channel::Pair(a, b) => {
                                    let (a, b) = (cursor(a), cursor(b));
                                    if (a.step, b.step, a.at.wrapping_add(1)) != (2, 2, b.at) {
                                        return None;
                                    }
                                    Plane::Full(a.at)
                                }
                                Channel::Shared(_) => return None,
                            };
                        }
                        planes.push((to.at, sources));
                    }
                    for (to, sources) in planes {
                        pack(to, sources, n);
                    }
                }
            }
        }
        Some(())
    }
}

#[derive(Clone, Copy)]
struct Cursor {
    at: *mut u8,
    step: isize,
}

#[derive(Clone, Copy)]
enum Plane {
    Zero,
    /// One byte for both pixels of an iteration.
    Half(*const u8),
    Full(*const u8),
}

/// The common value of every other byte from `first`.
fn uniform(bytes: [u8; 16], first: u8) -> Option<u8> {
    let first = first.into();
    let value = bytes[first];
    (first..16)
        .step_by(2)
        .all(|b| bytes[b] == value)
        .then_some(value)
}

/// # Safety
/// `n` is a multiple of `PACK`. The planes hold `n` or `2 * n` readable
/// bytes, and `to` has `8 * n` writable bytes that overlap no plane.
unsafe fn pack(to: *mut u8, planes: [Plane; 4], n: usize) {
    // SAFETY: every batch stays within the caller's bounds.
    unsafe {
        for at in (0..n).step_by(PACK as usize) {
            let [a, b, c, d] = planes.map(|plane| match plane {
                Plane::Zero => vdupq_n_u8(0),
                Plane::Half(p) => {
                    let v = vcombine_u8(vld1_u8(p.add(at)), vdup_n_u8(0));
                    vzip1q_u8(v, v)
                }
                Plane::Full(p) => vld1q_u8(p.add(2 * at)),
            });
            vst4q_u8(to.add(8 * at), uint8x16x4_t(a, b, c, d));
        }
    }
}

/// # Safety
/// The rows and the output hold 16 bytes at each of their `n` steps. The
/// output overlaps no row.
unsafe fn filter<const AVERAGE: bool>(
    rows: [Cursor; 8],
    taps: [i16; 8],
    round: i16,
    shift: u8,
    to: Cursor,
    n: usize,
) {
    // SAFETY: only the caller's operands are accessed.
    unsafe {
        let taps = vld1q_s16(taps.as_ptr());
        let round = vdupq_n_s16(round);
        let shift = vdupq_n_s16(-i16::from(shift));
        for y in 0..n as isize {
            let row = rows.map(|r| vld1q_u8(r.at.offset(y * r.step)));
            let low = row.map(|v| vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(v))));
            let high = row.map(|v| vreinterpretq_s16_u16(vmovl_high_u8(v)));
            let word = |p: [int16x8_t; 8]| {
                // An unsigned byte times a signed byte always fits a word.
                let a = vqaddq_s16(
                    vmulq_laneq_s16::<0>(p[0], taps),
                    vmulq_laneq_s16::<1>(p[1], taps),
                );
                let b = vqaddq_s16(
                    vmulq_laneq_s16::<2>(p[2], taps),
                    vmulq_laneq_s16::<3>(p[3], taps),
                );
                let c = vqaddq_s16(
                    vmulq_laneq_s16::<4>(p[4], taps),
                    vmulq_laneq_s16::<5>(p[5], taps),
                );
                let d = vqaddq_s16(
                    vmulq_laneq_s16::<6>(p[6], taps),
                    vmulq_laneq_s16::<7>(p[7], taps),
                );
                let sum = vqaddq_s16(vqaddq_s16(a, b), vqaddq_s16(c, d));
                vshlq_s16(vqaddq_s16(sum, round), shift)
            };
            let mut out = vqmovun_high_s16(vqmovun_s16(word(low)), word(high));
            let to = to.at.offset(y * to.step);
            if AVERAGE {
                out = vrhaddq_u8(out, vld1q_u8(to));
            }
            vst1q_u8(to, out);
        }
    }
}
