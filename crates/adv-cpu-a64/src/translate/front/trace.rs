//! Traces: the guest instructions one unit covers, in emission order
//! (A64-TR-3).
//!
//! A trace follows the fall-through path, direct jumps and direct calls. A
//! call inlines its callee in a new frame while depth and room allow, so
//! the callee's `ret` becomes a check that the popped EIP is the expected
//! one; otherwise it becomes a real call whose continuation is the next
//! instruction of the trace, reached again through the shadow stack.
//! A cold entry takes one path. At a hot entry, a backward internal edge
//! permits a larger trace that ends at the last loop latch. Taken paths
//! that rejoin the trace in the same frame append to it; paths that leave
//! it remain side exits.
//!
//! Budget (A64-CTL-7): the entry and call continuations prepay their regions.
//! Inlined calls and joining arms share the reservation. Only a shorter
//! arm refunds credit, and a latch pays for the next iteration.
//!
//! Flags (A64-FLAG-3): backward liveness tracks recovery observations
//! separately from guest reads. Merges agree on the flags recovery needs.

use adv_cpu_core::floating::fast::Fast;
use adv_cpu_core::memory::Memory;
use adv_cpu_core::probe::Begin;

use super::decode::{Decodes, Effects, Fetcher, Helper, Op, Src};
use super::foresee::{Foresight, callable};
use super::forms::X87;
use crate::translate::front::flags::FlagSet;

/// Longest trace without a loop, in weighted guest instructions.
pub use crate::policy::tier1::MAX_INSTRUCTIONS;
use crate::policy::tier1::{LOOP_LIMIT, WIDE_WEIGHT, inline_call};
const SLOTS: usize = 2 * LOOP_LIMIT;

/// Where control goes from an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// Instruction `index` of the same trace.
    Internal(usize),
    /// Dispatch to a static guest EIP.
    Exit(u32),
    /// Leave at the untranslatable encoding.
    Event(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// The next instruction of the trace.
    Fall,
    Edge(Edge),
    /// A target computed at run time, which the instruction branches to.
    Dynamic,
}

/// How a call or a ret is translated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Plain,
    /// A call that pushes a shadow entry; the next instruction is its
    /// continuation and starts a region.
    Real,
    /// A ret from an inlined callee, expected to return to the EIP.
    Inline(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inst {
    /// The thunk of a recognized host call (A64-CTL-12).
    pub call: Option<u32>,
    /// The slot that names this call's target, which the entry of a form
    /// checks once.
    pub guarded_slot: Option<super::decode::Mem>,
    /// What the target of this call or jump was read from, where no entry can
    /// check it. It has to be the same again each time the trace runs.
    pub expects: Option<Src>,
    pub row_alignment: Option<(u8, u32, bool)>,
    pub locked: Option<(super::decode::Mem, u8, u8)>,
    pub pc: u32,
    pub next_pc: u32,
    pub op: Op,
    pub effects: Effects,
    pub mode: Mode,
    pub next: Next,
    /// Where a taken jcc goes.
    pub taken: Option<Edge>,
    pub spin: bool,
    frame: u16,
}

impl Inst {
    pub(in crate::translate) fn resident_backedge(&self, target: u32) -> bool {
        if self.spin || target > self.pc {
            return false;
        }
        matches!(self.op, Op::Jmp(_) | Op::Jcc(..))
    }
}

#[derive(Clone, Copy)]
struct Frame {
    parent: u16,
    ret: u32,
    depth: u8,
}

/// A trace and its analysis; its buffers are reused from trace to trace.
#[derive(Clone, Default)]
pub struct Trace {
    pub insts: Vec<Inst>,
    /// Decoded instructions supplied for optimized builds.
    pub(crate) x86: Vec<Option<std::sync::Arc<super::summary::Summary>>>,
    /// Guest bytes the trace was decoded from, as (address, length).
    pub code: Vec<(u32, u32)>,
    budget: crate::policy::region::Budget,
    /// Instructions that internal edges reach.
    pub merge: Vec<bool>,
    resident_heads: Vec<bool>,
    /// Flags read on entry to each instruction.
    pub live_in: Vec<FlagSet>,
    /// Flags read after each instruction, on any path.
    pub live_out: Vec<FlagSet>,
    /// Flags an observer may see before a rewrite, including cold paths.
    pub observe_in: Vec<FlagSet>,
    /// Flags an observer may see after the instruction.
    pub observe_out: Vec<FlagSet>,
    frames: Vec<Frame>,
    /// Instruction index + 1 by (EIP, frame), borrowed during construction.
    slots: Vec<u16>,
    /// End of the original path, before any appended paths.
    pub primary: usize,
    /// `Fetcher::failure` of the fetch that ended the trace.
    pub failure: u8,
    /// What each `Op::Value` runs.
    pub helpers: Vec<Helper>,
    /// What each `Op::Body` calls.
    pub bodies: Vec<Bound>,
    pub memory_pages: (u32, u32),
    /// The first instruction is probed (EXEC-PROBE-1), with its attempts
    /// beginning there: it is the trace's only instruction, and lowering
    /// publishes its hits.
    pub probe: Option<Begin>,
}

/// Where traces end: before an owner stop or a probed instruction, except
/// at the entry. A trace that starts at a probed instruction holds only it.
#[derive(Clone, Copy, Default)]
pub struct Boundaries<'a> {
    pub stops: &'a [u32],
    /// Probed addresses, sorted, and where their attempts begin.
    pub probes: &'a [(u32, Begin)],
}

/// Where a function entry's calls go instead (A64-CTL-14): `target` while
/// the entry still holds `original`, or `body` called in place.
pub struct Redirect<'a> {
    pub target: u32,
    pub original: &'a [u8],
    pub checks: &'a [(u32, Box<[u8]>)],
    pub body: Option<adv_cpu_core::body::DirectBody>,
}

/// A direct body call (A64-CALL-2).
#[derive(Clone, Copy, Debug)]
pub struct Bound {
    pub body: adv_cpu_core::body::DirectBody,
    /// The full path, which a body that stops leaves for.
    pub thunk: u32,
    /// At the entry itself, the return address pushed, rather than at a
    /// call that pushes nothing.
    pub entry: bool,
}

/// The boundaries, behind a one-word filter: most EIPs are not stops.
struct Stops<'s> {
    bounds: Boundaries<'s>,
    filter: u64,
}

impl<'s> Stops<'s> {
    fn new(bounds: Boundaries<'s>) -> Self {
        let filter = bounds
            .stops
            .iter()
            .chain(bounds.probes.iter().map(|(pc, _)| pc))
            .fold(0, |filter, &stop| filter | 1 << (stop & 63));
        Self { bounds, filter }
    }

    /// Whether traces end before `pc`.
    fn contains(&self, pc: u32) -> bool {
        self.filter >> (pc & 63) & 1 != 0
            && (self.bounds.stops.contains(&pc) || self.probe(pc).is_some())
    }

    fn probe(&self, pc: u32) -> Option<Begin> {
        if self.filter >> (pc & 63) & 1 == 0 {
            return None;
        }
        let probes = self.bounds.probes;
        let at = probes.binary_search_by_key(&pc, |&(pc, _)| pc).ok()?;
        Some(probes[at].1)
    }
}

fn slot(pc: u32, frame: u16) -> usize {
    let key = pc ^ u32::from(frame) << 16;
    (key.wrapping_mul(0x9E37_79B1) >> (32 - SLOTS.trailing_zeros())) as usize
}

/// Compare guest memory bytes against `expected` without heap allocation.
fn bytes_match(memory: &Memory, mut at: u32, mut expected: &[u8]) -> bool {
    let mut buf = [0u8; 64];
    while !expected.is_empty() {
        let len = expected.len().min(buf.len());
        if memory.read_into(at, &mut buf[..len]).is_err() || buf[..len] != expected[..len] {
            return false;
        }
        expected = &expected[len..];
        if !expected.is_empty() {
            let Some(next) = at.checked_add(len as u32) else {
                return false;
            };
            at = next;
        }
    }
    true
}

/// Resolve forwarding entries whose register and stack effects cancel before
/// their tail transfer. Every instruction and pointer slot is a code dependency.
fn forwarded_body<'r>(
    memory: &mut Memory,
    mut pc: u32,
    redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
    stops: &Stops<'_>,
    decodes: &mut Decodes,
) -> Option<(Bound, Vec<(u32, u32)>)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Value {
        Register(u8),
        Stack(i32),
    }
    let initial = std::array::from_fn::<_, 8, _>(|r| {
        if r == 4 {
            Value::Stack(0)
        } else {
            Value::Register(r as u8)
        }
    });
    let mut registers = initial;
    let mut stack = Vec::new();
    let mut seen = Vec::new();
    let mut watched = Vec::new();
    let mut fetcher = Fetcher::new();
    while !seen.contains(&pc) {
        if stops.contains(pc) {
            return None;
        }
        seen.push(pc);
        if registers == initial
            && stack.is_empty()
            && let Some(Redirect {
                target,
                original,
                checks,
                body: Some(body),
            }) = redirect(pc)
            && bytes_match(memory, pc, original)
            && checks
                .iter()
                .all(|(at, bytes)| bytes_match(memory, *at, bytes))
        {
            watched.push((pc, original.len() as u32));
            watched.extend(checks.iter().map(|(at, bytes)| (*at, bytes.len() as u32)));
            return Some((
                Bound {
                    body,
                    thunk: target,
                    entry: false,
                },
                watched,
            ));
        }
        let (op, size) = fetcher.fetch(memory, pc, decodes)?;
        watched.push((pc, size));
        let next = pc.wrapping_add(size);
        pc = match op {
            Op::Nop => next,
            Op::Mov(Src::Reg(dst), Src::Reg(src)) if dst != 4 => {
                registers[usize::from(dst)] = registers[usize::from(src)];
                next
            }
            Op::Push(Src::Reg(reg)) => {
                let Value::Stack(offset) = registers[4] else {
                    return None;
                };
                stack.push(registers[usize::from(reg)]);
                registers[4] = Value::Stack(offset - 4);
                next
            }
            Op::Pop(reg) if reg != 4 => {
                let Value::Stack(offset) = registers[4] else {
                    return None;
                };
                registers[usize::from(reg)] = stack.pop()?;
                registers[4] = Value::Stack(offset + 4);
                next
            }
            Op::Jmp(target) if registers == initial && stack.is_empty() => target,
            Op::JmpIndirect(Src::Mem(slot))
                if registers == initial
                    && stack.is_empty()
                    && slot.base.is_none()
                    && slot.index.is_none()
                    && !slot.fs
                    && slot.address_bits == 32
                    && memory.foldable(slot.disp, 4) =>
            {
                let mut bytes = [0; 4];
                memory.read_into(slot.disp, &mut bytes).ok()?;
                watched.push((slot.disp, 4));
                u32::from_le_bytes(bytes)
            }
            _ => return None,
        };
    }
    None
}

/// What a trace holds before a path is added.
struct Mark {
    insts: usize,
    code: usize,
    last_code: Option<(u32, u32)>,
    bodies: usize,
    helpers: usize,
    frames: usize,
    weight: usize,
}

type RowObservation<'a> = Option<&'a [u32; 8]>;
type Callbacks<'a, 'r> = (
    &'a dyn Fn(u32, u32) -> Option<u32>,
    &'a dyn Fn(u32) -> Option<Redirect<'r>>,
    &'a dyn Fn(u32) -> bool,
);

/// Snapshot of the `MAX_INSTRUCTIONS` prefix during a `LOOP_LIMIT` primary walk
/// so a trace with no back-edge can truncate in place instead of re-decoding.
#[derive(Clone, Copy)]
struct ColdCut {
    insts_len: usize,
    edge: Edge,
    code_len: usize,
    last_code: Option<(u32, u32)>,
    bodies_len: usize,
    helpers_len: usize,
    frames_len: usize,
    failure: u8,
}

#[derive(Default)]
struct ColdFallback {
    diverged: bool,
    cut: Option<ColdCut>,
}

impl Trace {
    /// Traces from `entry`, ending before any of `stops` except at the
    /// entry. `redirect` gives, for a function entry whose calls go
    /// elsewhere, the target and the bytes the function must still begin
    /// with; the trace then jumps there instead of decoding the function.
    /// Only `loops` permits the larger loop trace; a cold entry takes one
    /// path of at most `MAX_INSTRUCTIONS`.
    #[cfg(test)]
    pub fn build<'r>(
        &mut self,
        memory: &mut Memory,
        entry: u32,
        stops: &[u32],
        host: &dyn Fn(u32, u32) -> Option<u32>,
        redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
        loops: bool,
    ) {
        let mut decodes = Decodes::default();
        let bounds = Boundaries { stops, probes: &[] };
        self.build_cached(
            memory,
            entry,
            bounds,
            host,
            redirect,
            &|_| false,
            (loops, None),
            &mut decodes,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_cached<'r>(
        &mut self,
        memory: &mut Memory,
        entry: u32,
        stops: Boundaries<'_>,
        host: &dyn Fn(u32, u32) -> Option<u32>,
        redirect: &dyn Fn(u32) -> Option<Redirect<'r>>,
        existing: &dyn Fn(u32) -> bool,
        (loops, observed): (bool, Option<&[u32; 8]>),
        decodes: &mut Decodes,
    ) {
        self.slots = std::mem::take(&mut decodes.trace_slots);
        let limit = if loops { LOOP_LIMIT } else { MAX_INSTRUCTIONS };
        let mut cold = ColdFallback::default();
        match self.build_paths(
            memory,
            entry,
            stops,
            (host, redirect, existing),
            (limit, None, observed),
            decodes,
            loops.then_some(&mut cold),
        ) {
            Some(end) => {
                self.build_paths(
                    memory,
                    entry,
                    stops,
                    (host, redirect, existing),
                    (LOOP_LIMIT, Some(end), observed),
                    decodes,
                    None,
                );
            }
            None if loops
                && self.last_backedge(&Stops::new(stops)).is_none()
                && !self.returns_after_primary() =>
            {
                if cold.diverged {
                    self.build_paths(
                        memory,
                        entry,
                        stops,
                        (host, redirect, existing),
                        (MAX_INSTRUCTIONS, None, observed),
                        decodes,
                        None,
                    );
                } else if let Some(cut) = cold.cut {
                    self.truncate_to_cold(cut);
                }
            }
            None => {}
        }
        let stops = Stops::new(stops);
        // Inlined callees and loops revisit bytes: watch each one once.
        self.code.sort_unstable();
        let mut merged = 0;
        for index in 0..self.code.len() {
            let (start, len) = self.code[index];
            match merged {
                0 => merged = 1,
                _ => {
                    let last = &mut self.code[merged - 1];
                    let end = last.0.saturating_add(last.1);
                    if start <= end {
                        last.1 = last.1.max(start.saturating_add(len) - last.0);
                    } else {
                        self.code[merged] = (start, len);
                        merged += 1;
                    }
                }
            }
        }
        self.code.truncate(merged);
        for index in 0..self.insts.len() {
            let inst = self.insts[index];
            if let Op::Jcc(_, target) = inst.op {
                self.insts[index].taken = Some(match self.find(target, inst.frame) {
                    Some(to) if !stops.contains(target) => Edge::Internal(to),
                    _ => Edge::Exit(target),
                });
            }
        }
        decodes.trace_slots = std::mem::take(&mut self.slots);
        self.mark_spin_backedges(memory, decodes);
        self.analyze();
    }

    /// A pretest and a returning latch can share their guest address
    /// while consuming flag values from different instructions.
    pub(crate) fn row_latches(&self) -> Vec<(usize, usize)> {
        self.insts
            .iter()
            .enumerate()
            .filter_map(|(at, inst)| {
                let latch = match inst.next {
                    Next::Fall => at + 1,
                    Next::Edge(Edge::Internal(latch)) => latch,
                    _ => return None,
                };
                let test = self.insts.get(latch)?;
                let (
                    Op::Jcc(crate::translate::front::decode::Cc::Flags(cond), _),
                    Some(Edge::Internal(body)),
                ) = (test.op, test.taken)
                else {
                    return None;
                };
                let start = self.insts[body].pc;
                if inst.frame != test.frame
                    || inst.next_pc != test.pc
                    || !(start..test.pc).contains(&inst.pc)
                    || !matches!(
                        cond,
                        iced_x86::ConditionCode::s
                            | iced_x86::ConditionCode::ns
                            | iced_x86::ConditionCode::e
                            | iced_x86::ConditionCode::ne
                    )
                {
                    return None;
                }
                self.insts
                    .iter()
                    .enumerate()
                    .any(|(before, pretest)| {
                        let reach = pretest.next == Next::Edge(Edge::Internal(latch))
                            || (pretest.next == Next::Fall && before + 1 == latch)
                            || pretest.taken == Some(Edge::Internal(latch));
                        reach && pretest.frame == test.frame && pretest.pc < start
                    })
                    .then_some((at, latch))
            })
            .collect()
    }

    pub(crate) fn separate_row_latches(&mut self, latches: &[(usize, usize)]) {
        for &(tail, at) in latches {
            let mut test = self.insts[at];
            if test.next == Next::Fall {
                test.next = Next::Edge(Edge::Internal(at + 1));
            }
            self.insts[tail].next = Next::Edge(Edge::Internal(self.insts.len()));
            self.insts.push(test);
            self.x86.push(self.x86[at].clone());
        }
        self.analyze();
    }

    /// Specialize a TEST/Jcc alignment fork. The affine proof must
    /// establish both the first address and the pitch under this mask.
    pub(crate) fn specialize_row_alignment(&mut self, regs: &[u32; 8]) -> bool {
        use super::decode::{Alu, Cc};
        use iced_x86::ConditionCode::{e, ne};
        let mut changed = false;
        for at in 1..self.insts.len() {
            let test = self.insts[at - 1];
            let branch = self.insts[at];
            let Op::Alu(Alu::Test, Src::Reg(reg), Src::Imm(mask)) = test.op else {
                continue;
            };
            if !(3..=31).contains(&mask)
                || !(mask + 1).is_power_of_two()
                || test.next != Next::Fall
                || test.next_pc != branch.pc
                || self.merge[at]
            {
                continue;
            }
            let Op::Jcc(Cc::Flags(condition @ (e | ne)), _) = branch.op else {
                continue;
            };
            let nonzero = regs[usize::from(reg)] & mask != 0;
            self.insts[at - 1].row_alignment = Some((reg, mask, nonzero));
            self.select_branch(at, nonzero == (condition == ne));
            changed = true;
        }
        if changed {
            self.analyze();
        }
        changed
    }

    fn select_branch(&mut self, at: usize, taken: bool) {
        let branch = &mut self.insts[at];
        let Op::Jcc(_, target) = branch.op else {
            unreachable!()
        };
        branch.op = if taken {
            branch.next = Next::Edge(branch.taken.unwrap());
            Op::Jmp(target)
        } else {
            Op::Nop
        };
        branch.effects = branch.op.effects();
        branch.taken = None;
    }

    pub(crate) fn select_row_branches(&mut self, choices: &[[bool; 2]]) {
        for (at, &[fall, taken]) in choices.iter().enumerate() {
            if fall != taken {
                self.select_branch(at, taken);
            }
        }
        self.analyze();
    }

    fn may_close_spin(&self, memory: &Memory, next_pc: u32) -> bool {
        let Some(first) = self.insts.first() else {
            return false;
        };
        if next_pc <= first.pc
            || (next_pc - first.pc) as usize >= adv_cpu_core::spin::MAX_BYTES
            || !self
                .insts
                .last()
                .is_some_and(|last| last.next_pc == next_pc)
            || !self
                .insts
                .windows(2)
                .all(|pair| pair[0].next_pc == pair[1].pc)
            || !self.insts.iter().all(|inst| {
                inst.frame == 0
                    && inst.mode == Mode::Plain
                    && inst.next == Next::Fall
                    && inst.taken.is_none()
                    && !matches!(inst.op, Op::Body(..))
            })
        {
            return false;
        }
        let mut buf = [0u8; adv_cpu_core::spin::MAX_BYTES];
        let mut len = 0;
        let page_rem = (0x1000 - (first.pc & 0xfff)) as usize;
        let first_len = page_rem.min(buf.len());
        if let Ok(slice) = memory.read(first.pc, first_len) {
            buf[..first_len].copy_from_slice(slice);
            len = first_len;
            if len < buf.len()
                && let Some(second_pc) = first.pc.checked_add(len as u32)
                && let Ok(slice) = memory.read(second_pc, buf.len() - len)
            {
                buf[len..].copy_from_slice(slice);
                len = buf.len();
            }
        }
        adv_cpu_core::spin::starts_at(&buf[..len], first.pc)
    }

    fn mark_spin_backedges(&mut self, memory: &Memory, decodes: &Decodes) {
        for from in 0..self.insts.len() {
            let latch = self.insts[from];
            let Some(Edge::Internal(to)) = latch.taken.or(match latch.next {
                Next::Edge(edge) => Some(edge),
                _ => None,
            }) else {
                continue;
            };
            if to >= from {
                continue;
            }
            let target = self.insts[to].pc;
            let len = latch.next_pc.wrapping_sub(target) as usize;
            if target >= latch.pc
                || len > adv_cpu_core::spin::MAX_BYTES
                || !self.insts[to..=from].windows(2).all(|pair| {
                    let [inst, next] = [pair[0], pair[1]];
                    inst.frame == latch.frame
                        && inst.next_pc == next.pc
                        && inst.mode == Mode::Plain
                        && inst.next == Next::Fall
                        && inst.taken.is_none()
                        && !matches!(inst.op, Op::Body(..))
                })
            {
                continue;
            }
            self.insts[from].spin = memory.committed(target, len).is_ok()
                && decodes.spin(&self.insts[to..=from], target, latch.pc);
        }
    }

    fn truncate_to_cold(&mut self, cut: ColdCut) {
        // Reverse insertion order preserves the slot probe chains.
        while self.insts.len() > cut.insts_len {
            let id = self.insts.len() as u16;
            let inst = self.insts.pop().unwrap();
            let mut at = slot(inst.pc, inst.frame);
            while self.slots[at] != id {
                at = (at + 1) & (SLOTS - 1);
            }
            self.slots[at] = 0;
        }
        if cut.insts_len > 0 {
            self.insts[cut.insts_len - 1].next = Next::Edge(cut.edge);
        }
        self.primary = cut.insts_len;
        self.code.truncate(cut.code_len);
        if let Some(last) = cut.last_code {
            self.code[cut.code_len - 1] = last;
        }
        self.bodies.truncate(cut.bodies_len);
        self.helpers.truncate(cut.helpers_len);
        self.frames.truncate(cut.frames_len);
        self.failure = cut.failure;
    }

    /// Builds the primary path and, for a loop, the paths that return to it.
    /// Returns the stop for a rebuild when the primary path ran past its latch.
    #[allow(clippy::too_many_arguments)]
    fn build_paths<'r>(
        &mut self,
        memory: &mut Memory,
        entry: u32,
        stops: Boundaries<'_>,
        callbacks: Callbacks<'_, 'r>,
        bounds: (usize, Option<(u32, u16)>, RowObservation<'_>),
        decodes: &mut Decodes,
        cold: Option<&mut ColdFallback>,
    ) -> Option<(u32, u16)> {
        let (limit, end, observed) = bounds;
        self.memory_pages = (memory.base >> 12, (memory.len >> 12) as u32);
        self.probe = None;
        self.insts.clear();
        self.x86.clear();
        self.code.clear();
        self.bodies.clear();
        self.frames.clear();
        self.frames.push(Frame {
            parent: 0,
            ret: 0,
            depth: 0,
        });
        self.slots.clear();
        self.slots.resize(SLOTS, 0);
        let mut fetcher = Fetcher::new();
        self.helpers.clear();
        fetcher.helpers = Some(std::mem::take(&mut self.helpers));
        let stops = Stops::new(stops);
        let mut weight = 0;
        let bounds = (limit, &stops, end, observed);
        self.path(
            (entry, 0),
            &mut weight,
            (&mut *memory, &mut fetcher, decodes),
            bounds,
            callbacks,
            cold,
        );
        self.primary = self.insts.len();
        let latch = self.last_backedge(&stops);
        // A path that returns from its function may have passed the branch
        // that goes around the loop.
        let left = self
            .insts
            .last()
            .is_some_and(|inst| inst.next == Next::Dynamic);
        if limit == LOOP_LIMIT && (latch.is_some() || left) {
            if let Some(latch) = latch
                && latch + 1 < self.primary
                && end.is_none()
            {
                let inst = self.insts[latch];
                self.helpers = fetcher.helpers.take().unwrap_or_default();
                return Some((inst.next_pc, inst.frame));
            }
            // Without a latch, a branch around the loop may pass others. A
            // first walk keeps every path to find those that reach the head.
            let primary = latch.is_none().then(|| self.mark(&fetcher, weight));
            let mut around = None;
            let mut index = 0;
            loop {
                if weight >= limit || index == self.insts.len() {
                    if let Some(mark) = &primary
                        && around.is_none()
                    {
                        let paths = self.paths_to_head(mark.insts);
                        weight = self.rewind(mark, &mut fetcher);
                        if paths.is_empty() {
                            break;
                        }
                        around = Some(paths);
                        index = 0;
                        continue;
                    }
                    break;
                }
                let inst = self.insts[index];
                if let Op::Jcc(_, target) = inst.op
                    && !stops.contains(target)
                    && end != Some((target, inst.frame))
                    && self.find(target, inst.frame).is_none()
                {
                    let mark = self.mark(&fetcher, weight);
                    fetcher.locked = None;
                    let joins = self.path(
                        (target, inst.frame),
                        &mut weight,
                        (&mut *memory, &mut fetcher, decodes),
                        bounds,
                        callbacks,
                        None,
                    );
                    let kept = match (&primary, &around) {
                        (Some(_), None) => true,
                        (_, Some(around)) => around.contains(&(target, inst.frame)),
                        _ => joins,
                    };
                    if !kept {
                        weight = self.rewind(&mark, &mut fetcher);
                    }
                }
                index += 1;
            }
        }
        self.helpers = fetcher.helpers.take().unwrap_or_default();
        None
    }

    /// Whether appended paths go back to the first instruction.
    fn returns_after_primary(&self) -> bool {
        self.insts.len() > self.primary
    }

    /// Where the paths from `start` on begin that can go back to the first
    /// instruction.
    fn paths_to_head(&self, start: usize) -> Vec<(u32, u16)> {
        let mut reaches = vec![false; self.insts.len()];
        loop {
            let mut changed = false;
            for i in (0..self.insts.len()).rev().filter(|&i| i > 0) {
                let inst = &self.insts[i];
                let next = match inst.next {
                    Next::Fall => Some(i + 1),
                    Next::Edge(Edge::Internal(to)) => Some(to),
                    _ => None,
                };
                let taken = match inst.op {
                    Op::Jcc(_, target) => self.find(target, inst.frame),
                    _ => None,
                };
                let back = |to: Option<usize>| to.is_some_and(|to| to == 0 || reaches[to]);
                if !reaches[i] && (back(next) || back(taken)) {
                    reaches[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        (start..self.insts.len())
            .filter(|&i| reaches[i])
            .map(|i| (self.insts[i].pc, self.insts[i].frame))
            .collect()
    }

    fn mark(&self, fetcher: &Fetcher, weight: usize) -> Mark {
        Mark {
            insts: self.insts.len(),
            code: self.code.len(),
            last_code: self.code.last().copied(),
            bodies: self.bodies.len(),
            helpers: fetcher.helpers.as_ref().unwrap().len(),
            frames: self.frames.len(),
            weight,
        }
    }

    /// Drops what was added since the mark. Returns the weight at it.
    fn rewind(&mut self, mark: &Mark, fetcher: &mut Fetcher) -> usize {
        // Reverse insertion order preserves the slot probe chains.
        while self.insts.len() > mark.insts {
            let id = self.insts.len() as u16;
            let inst = self.insts.pop().unwrap();
            let mut at = slot(inst.pc, inst.frame);
            while self.slots[at] != id {
                at = (at + 1) & (SLOTS - 1);
            }
            self.slots[at] = 0;
        }
        self.code.truncate(mark.code);
        if let Some(last) = mark.last_code {
            self.code[mark.code - 1] = last;
        }
        self.bodies.truncate(mark.bodies);
        fetcher.helpers.as_mut().unwrap().truncate(mark.helpers);
        self.frames.truncate(mark.frames);
        mark.weight
    }

    /// Walks one fall-through path, reporting a join to an earlier path.
    fn path<'r>(
        &mut self,
        (mut pc, mut frame): (u32, u16),
        weight: &mut usize,
        (memory, fetcher, decodes): (&mut Memory, &mut Fetcher, &mut Decodes),
        (limit, stops, stop, observed): (usize, &Stops<'_>, Option<(u32, u16)>, RowObservation<'_>),
        (host, redirect, existing): Callbacks<'_, 'r>,
        mut cold: Option<&mut ColdFallback>,
    ) -> bool {
        let start = self.insts.len();
        let mut foresight = observed.filter(|_| start == 0).map(Foresight::new);
        loop {
            let len = self.insts.len();
            let end = if len > 0 && (stops.contains(pc) || stop == Some((pc, frame))) {
                Some(Edge::Exit(pc))
            } else if let Some(index) = self.find(pc, frame) {
                Some(Edge::Internal(index))
            } else if len == limit
                || *weight >= limit
                || (len > 0
                    && frame == 0
                    && limit != LOOP_LIMIT
                    && existing(pc)
                    && !self.may_close_spin(memory, pc))
            {
                Some(Edge::Exit(pc))
            } else {
                None
            };
            if let Some(edge) = end {
                self.insts[len - 1].next = Next::Edge(edge);
                return matches!(edge, Edge::Internal(to) if to < start);
            }
            if let Some(cold) = cold.as_deref_mut()
                && !cold.diverged
                && cold.cut.is_none()
                && (len == MAX_INSTRUCTIONS
                    || *weight >= MAX_INSTRUCTIONS
                    || (len > 0 && frame == 0 && existing(pc) && !self.may_close_spin(memory, pc)))
            {
                cold.cut = Some(ColdCut {
                    insts_len: len,
                    edge: Edge::Exit(pc),
                    code_len: self.code.len(),
                    last_code: self.code.last().copied(),
                    bodies_len: self.bodies.len(),
                    helpers_len: fetcher.helpers.as_ref().unwrap().len(),
                    frames_len: self.frames.len(),
                    failure: self.failure,
                });
            }
            let intact = |entry: u32| {
                redirect(entry).filter(|redirect| {
                    bytes_match(memory, entry, redirect.original)
                        && redirect
                            .checks
                            .iter()
                            .all(|(at, original)| bytes_match(memory, *at, original))
                })
            };
            let helpers = fetcher.helpers.as_ref().unwrap().len();
            let redirected = intact(pc);
            // A probed instruction runs as itself, alone in its trace.
            let probe = (len == 0 && redirected.is_none())
                .then(|| stops.probe(pc))
                .flatten();
            let fetched = match redirected {
                Some(redirect) => {
                    self.code.push((pc, redirect.original.len() as u32));
                    self.code.extend(
                        redirect
                            .checks
                            .iter()
                            .map(|(at, bytes)| (*at, bytes.len() as u32)),
                    );
                    match redirect.body {
                        Some(body) if self.bodies.len() <= usize::from(u8::MAX) => {
                            self.bodies.push(Bound {
                                body,
                                thunk: redirect.target,
                                entry: true,
                            });
                            Some((Op::Body((self.bodies.len() - 1) as u8), 0))
                        }
                        _ => Some((Op::Jmp(redirect.target), 0)),
                    }
                }
                None => fetcher.fetch(memory, pc, decodes),
            };
            let Some((op, size)) = fetched else {
                if start == 0 {
                    self.failure = fetcher.failure;
                    if let Some(span) = decodes.span(pc) {
                        self.code.push((pc, span));
                    }
                }
                if len > start {
                    self.insts[len - 1].next = Next::Edge(if fetcher.failure == 2 {
                        Edge::Exit(pc)
                    } else {
                        Edge::Event(pc)
                    });
                }
                return false;
            };
            let next_pc = pc.wrapping_add(size);
            // Import slots and the entries calls reach are watched like code,
            // so a transfer through them is static (A64-CALL-1).
            let mut watched = Vec::new();
            let mut guarded_slot = None;
            let op = match op {
                Op::CallIndirect(Src::Mem(slot)) | Op::JmpIndirect(Src::Mem(slot))
                    if slot.base.is_none()
                        && slot.index.is_none()
                        && !slot.fs
                        && slot.address_bits == 32
                        && memory.foldable(slot.disp, 4) =>
                {
                    let mut target = [0; 4];
                    match memory.read_into(slot.disp, &mut target) {
                        Ok(()) => {
                            watched.push((slot.disp, 4));
                            let target = u32::from_le_bytes(target);
                            if matches!(op, Op::CallIndirect(_)) {
                                Op::Call(target)
                            } else {
                                Op::Jmp(target)
                            }
                        }
                        Err(_) => op,
                    }
                }
                Op::CallIndirect(Src::Mem(slot))
                    if frame == 0
                        && slot.index.is_none()
                        && !slot.fs
                        && slot.address_bits == 32 =>
                {
                    // The entry registers name this slot only while no
                    // earlier instruction rewrote its base. An unconfirmed
                    // target in writable memory can be data, even on an
                    // executable page such as a guest stack.
                    let target = observed.zip(slot.base).and_then(|(regs, base)| {
                        if decodes.may_write_register(&self.insts, base) {
                            return None;
                        }
                        let address = regs[usize::from(base)].wrapping_add(slot.disp);
                        if !memory.computation_range(address, 4, false) {
                            return None;
                        }
                        let mut word = [0; 4];
                        memory.read_into(address, &mut word).ok()?;
                        let target = u32::from_le_bytes(word);
                        callable(memory, target).then_some(target)
                    });
                    if let Some(target) = target {
                        guarded_slot = Some(slot);
                        Op::Call(target)
                    } else {
                        op
                    }
                }
                _ => op,
            };
            let mut expects = None;
            let op = match op {
                Op::CallIndirect(src) | Op::JmpIndirect(src)
                    if let Some(foresight) = &foresight
                        && let Some(target) = foresight.target(memory, src) =>
                {
                    expects = Some(src);
                    if matches!(op, Op::CallIndirect(_)) {
                        Op::Call(target)
                    } else {
                        Op::Jmp(target)
                    }
                }
                _ => op,
            };
            let op = match op {
                Op::Call(target)
                    if guarded_slot.is_none()
                        && expects.is_none()
                        && probe.is_none()
                        && target != next_pc
                        && self.bodies.len() <= usize::from(u8::MAX) =>
                {
                    match forwarded_body(memory, target, redirect, stops, decodes) {
                        Some((bound, dependencies)) => {
                            watched.extend(dependencies);
                            self.bodies.push(bound);
                            Op::Body((self.bodies.len() - 1) as u8)
                        }
                        _ => op,
                    }
                }
                _ => op,
            };
            let cost = if matches!(
                op,
                Op::X87(X87 {
                    fast: Fast::LoadControl | Fast::StoreControl,
                    ..
                })
            ) {
                // A control access carries no stack operand or arithmetic.
                WIDE_WEIGHT / 2
            } else if matches!(op, Op::X87(_) | Op::Fild64(..))
                || matches!(
                    op,
                    Op::Simd(crate::translate::front::forms::Simd {
                        kind: crate::translate::front::forms::SimdKind::PackedToInt(..)
                            | crate::translate::front::forms::SimdKind::MaskMove
                            | crate::translate::front::forms::SimdKind::Approximate(..),
                        ..
                    })
                )
            {
                WIDE_WEIGHT
            } else {
                1
            };
            if limit == LOOP_LIMIT && *weight + cost > limit {
                // Only a wide decoded instruction can exceed the remaining room.
                fetcher.helpers.as_mut().unwrap().truncate(helpers);
                if len > start {
                    self.insts[len - 1].next = Next::Edge(Edge::Exit(pc));
                }
                return false;
            }
            *weight += cost;
            match self.code.last_mut() {
                // Spans grow along the fall-through path.
                Some((start, bytes)) if start.wrapping_add(*bytes) == pc => *bytes += size,
                _ => self.code.push((pc, size)),
            }
            let mut inst = Inst {
                guarded_slot,
                expects,
                row_alignment: None,
                locked: fetcher.locked,
                call: if matches!(op, Op::Syscall) && size == 2 {
                    let mut bytes = [0; 7];
                    memory
                        .read_into(pc.wrapping_sub(5), &mut bytes)
                        .ok()
                        .and_then(|_| {
                            let word = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
                            (bytes[0] == 0x68 && bytes[5..] == [0xcd, 0x2e])
                                .then(|| host(pc, word))
                                .flatten()
                        })
                } else {
                    None
                },
                pc,
                next_pc,
                op,
                effects: Effects {
                    site: op.effects().site || expects.is_some(),
                    ..op.effects()
                },
                mode: Mode::Plain,
                next: Next::Fall,
                taken: None,
                spin: false,
                frame,
            };
            if inst.call.is_some() {
                self.code.push((pc.wrapping_sub(5), 7));
            }
            self.code.extend(watched);
            // A continuation must be new to the trace and leave room after it.
            let continuation = || {
                *weight + 4 < limit
                    && !stops.contains(next_pc)
                    && stop != Some((next_pc, frame))
                    && self.find(next_pc, frame).is_none()
            };
            let then = match op {
                Op::Jmp(target) => Some((target, frame)),
                // `call $+5` only pushes its own address.
                Op::Call(target) if target == next_pc => Some((next_pc, frame)),
                Op::Call(target) => {
                    let depth = self.frames[usize::from(frame)].depth;
                    if inline_call(depth, limit - *weight, || stops.contains(target)) {
                        if let Some(cold) = cold.as_deref_mut()
                            && !cold.diverged
                            && cold.cut.is_none()
                            && !inline_call(depth, MAX_INSTRUCTIONS.saturating_sub(*weight), || {
                                false
                            })
                        {
                            cold.diverged = true;
                        }
                        Some((target, self.callee(frame, next_pc, depth)))
                    } else if continuation() {
                        if let Some(cold) = cold.as_deref_mut()
                            && !cold.diverged
                            && cold.cut.is_none()
                            && *weight + 4 >= MAX_INSTRUCTIONS
                        {
                            cold.diverged = true;
                        }
                        inst.mode = Mode::Real;
                        Some((next_pc, frame))
                    } else {
                        inst.next = Next::Edge(Edge::Exit(target));
                        None
                    }
                }
                Op::CallIndirect(_) if start == 0 && continuation() => {
                    if let Some(cold) = cold.as_deref_mut()
                        && !cold.diverged
                        && cold.cut.is_none()
                        && *weight + 4 >= MAX_INSTRUCTIONS
                    {
                        cold.diverged = true;
                    }
                    inst.mode = Mode::Real;
                    Some((next_pc, frame))
                }
                Op::Body(index) if self.bodies[usize::from(index)].entry && frame != 0 => {
                    let Frame { parent, ret, .. } = self.frames[usize::from(frame)];
                    inst.mode = Mode::Inline(ret);
                    Some((ret, parent))
                }
                Op::Body(index) if self.bodies[usize::from(index)].entry => {
                    inst.next = Next::Dynamic;
                    None
                }
                Op::Ret(_) if frame != 0 => {
                    let Frame { parent, ret, .. } = self.frames[usize::from(frame)];
                    inst.mode = Mode::Inline(ret);
                    Some((ret, parent))
                }
                Op::Ret(_) | Op::JmpIndirect(_) | Op::CallIndirect(_) | Op::Event(_) => {
                    inst.next = Next::Dynamic;
                    None
                }
                _ => Some((next_pc, frame)),
            };
            if probe.is_some() {
                self.probe = probe;
                inst.mode = Mode::Plain;
                inst.next = match (op, then) {
                    (Op::CallIndirect(_), _) => Next::Dynamic,
                    // A plain call only pushes: it leaves for its target.
                    (Op::Call(target), _) => Next::Edge(Edge::Exit(target)),
                    (_, Some((to, _))) => Next::Edge(Edge::Exit(to)),
                    (_, None) => inst.next,
                };
                self.insert(pc, frame, len);
                self.insts.push(inst);
                return false;
            }
            self.insert(pc, frame, len);
            self.insts.push(inst);
            if let Some(foresight) = &mut foresight {
                foresight.follow(memory, decodes, &inst);
            }
            match then {
                Some((to, to_frame)) => (pc, frame) = (to, to_frame),
                None => return false,
            }
        }
    }

    fn last_backedge(&self, stops: &Stops<'_>) -> Option<usize> {
        (0..self.primary).rfind(|&index| {
            let inst = self.insts[index];
            matches!(inst.next, Next::Edge(Edge::Internal(to)) if to <= index)
                || matches!(inst.op, Op::Jcc(_, target) if !stops.contains(target)
                    && self.find(target, inst.frame).is_some_and(|to| to <= index))
        })
    }

    fn find(&self, pc: u32, frame: u16) -> Option<usize> {
        let mut at = slot(pc, frame);
        loop {
            match self.slots[at] {
                0 => return None,
                n => {
                    let inst = &self.insts[usize::from(n) - 1];
                    if inst.pc == pc && inst.frame == frame {
                        return Some(usize::from(n) - 1);
                    }
                }
            }
            at = (at + 1) & (SLOTS - 1);
        }
    }

    fn insert(&mut self, pc: u32, frame: u16, index: usize) {
        let mut at = slot(pc, frame);
        while self.slots[at] != 0 {
            at = (at + 1) & (SLOTS - 1);
        }
        self.slots[at] = (index + 1) as u16;
    }

    /// The frame of a callee inlined from `frame`, returning to `ret`.
    fn callee(&mut self, frame: u16, ret: u32, depth: u8) -> u16 {
        let found = self
            .frames
            .iter()
            .position(|f| f.depth > 0 && f.parent == frame && f.ret == ret);
        let index = found.unwrap_or_else(|| {
            self.frames.push(Frame {
                parent: frame,
                ret,
                depth: depth + 1,
            });
            self.frames.len() - 1
        });
        index as u16
    }

    /// A scoped join publishes conditional state before the serial tail
    /// can observe it. The worker leaves on the latch's non-returning edge.
    pub(crate) fn end_at_latch(&mut self, at: usize, loops_on_taken: bool) {
        let target = if loops_on_taken {
            match self.insts[at].next {
                Next::Fall => Edge::Internal(at + 1),
                Next::Edge(edge) => edge,
                Next::Dynamic => unreachable!(),
            }
        } else {
            self.insts[at].taken.unwrap()
        };
        let exit = match target {
            Edge::Internal(to) => Edge::Exit(self.insts[to].pc),
            Edge::Exit(pc) | Edge::Event(pc) => Edge::Exit(pc),
        };
        if loops_on_taken {
            self.insts[at].next = Next::Edge(exit);
        } else {
            self.insts[at].taken = Some(exit);
        }
        self.analyze();
    }

    /// A copy in which each `cut` instruction leaves at its own EIP instead
    /// of running, analysed again. It has no helpers: only forms that refuse
    /// them build from it.
    pub(crate) fn cut(&self, cut: &[bool]) -> Trace {
        let mut insts = self.insts.clone();
        for (inst, _) in insts.iter_mut().zip(cut).filter(|(_, cut)| **cut) {
            *inst = Inst {
                call: None,
                guarded_slot: None,
                expects: None,
                row_alignment: None,
                locked: None,
                op: Op::Nop,
                effects: Op::Nop.effects(),
                mode: Mode::Plain,
                next: Next::Edge(Edge::Exit(inst.pc)),
                taken: None,
                spin: false,
                ..*inst
            };
        }
        let mut trace = Trace {
            insts,
            x86: self.x86.clone(),
            code: self.code.clone(),
            frames: self.frames.clone(),
            primary: self.primary,
            failure: self.failure,
            bodies: self.bodies.clone(),
            memory_pages: self.memory_pages,
            probe: self.probe,
            ..Trace::default()
        };
        trace.analyze();
        trace
    }

    fn analyze(&mut self) {
        let len = self.insts.len();
        self.budget.plan(len, |i| {
            let inst = &self.insts[i];
            let next = match inst.next {
                Next::Fall if inst.mode != Mode::Real => Some(i + 1),
                Next::Edge(Edge::Internal(to)) => Some(to),
                _ => None,
            };
            let taken = match inst.taken {
                Some(Edge::Internal(to)) => Some(to),
                _ => None,
            };
            [next, taken]
        });
        self.merge.clear();
        self.merge.resize(len, false);
        let mut backward = false;
        for (index, inst) in self.insts.iter().enumerate() {
            if let Some(Edge::Internal(to)) = inst.taken {
                self.merge[to] = true;
                backward |= to <= index;
            }
            if let Next::Edge(Edge::Internal(to)) = inst.next {
                self.merge[to] = true;
                backward |= to <= index;
            }
        }
        self.live_in.clear();
        self.live_in.resize(len, FlagSet::NONE);
        self.live_out.clear();
        self.live_out.resize(len, FlagSet::NONE);
        self.observe_in.clear();
        self.observe_in.resize(len, FlagSet::NONE);
        self.observe_out.clear();
        self.observe_out.resize(len, FlagSet::NONE);
        while self.liveness(true, false) && backward {}
        while self.liveness(false, false) && backward {}
    }

    /// The discovery and resident paths of a back edge can observe every
    /// flag even when its Tier-1 path stays internal.
    pub(in crate::translate) fn with_resident_links(&self) -> Option<Self> {
        let mut heads = self.insts.iter().enumerate().flat_map(|(from, inst)| {
            let next = match inst.next {
                Next::Edge(edge) => Some(edge),
                _ => None,
            };
            [next, inst.taken]
                .into_iter()
                .flatten()
                .filter_map(move |edge| match edge {
                    Edge::Internal(to) if self.discovery_edge(from, to) => Some(to),
                    _ => None,
                })
        });
        let first = heads.next()?;
        let mut trace = self.clone();
        trace.resident_heads.resize(trace.len(), false);
        trace.resident_heads[first] = true;
        for to in heads {
            trace.resident_heads[to] = true;
        }
        while trace.liveness(true, true) {}
        while trace.liveness(false, true) {}
        Some(trace)
    }

    /// The branch may enter an appended loop body whose last edge pays
    /// for the next iteration. A join that only reaches the branch after
    /// returning to the caller belongs to another invocation.
    pub(in crate::translate) fn discovery_edge(&self, from: usize, to: usize) -> bool {
        let branch = &self.insts[from];
        branch.resident_backedge(self.insts[to].pc)
            && self.reaches(to, from, |inst| {
                inst.frame == branch.frame && matches!(inst.op, Op::Ret(_))
            })
    }

    pub(in crate::translate) fn resident_edge(&self, from: usize, to: usize) -> bool {
        let inst = &self.insts[from];
        self.resident_heads.get(to) == Some(&true)
            && !inst.spin
            && !matches!(inst.op, Op::Call(_) | Op::Ret(_))
    }

    /// Whether the trace can stop after one outer iteration: edges reenter
    /// its first instruction, and every one of them checks the countdown, so
    /// all flags are observable where it would leave.
    pub(crate) fn returns_at_head(&self) -> bool {
        let mut edges = self.insts.iter().enumerate().flat_map(|(from, inst)| {
            let next = match inst.next {
                Next::Edge(edge) => Some(edge),
                _ => None,
            };
            [next, inst.taken]
                .into_iter()
                .flatten()
                .filter(|&edge| edge == Edge::Internal(0))
                .map(move |_| from)
        });
        let mut any = false;
        edges.all(|from| {
            any = true;
            self.net(from, 0) > 0
        }) && any
    }

    /// A resident cut keeps the loop only if a path still takes a latch.
    pub(crate) fn reaches_latch_without(&self, cut: &dyn Fn(u32) -> bool) -> bool {
        self.reaches(0, 0, |inst| cut(inst.pc))
    }

    /// Reach an instruction through at least one internal edge.
    fn reaches(&self, start: usize, target: usize, cut: impl Fn(&Inst) -> bool) -> bool {
        let mut seen = vec![false; self.len()];
        let mut work = vec![start];
        while let Some(i) = work.pop() {
            if seen[i] || cut(&self.insts[i]) {
                continue;
            }
            seen[i] = true;
            let inst = &self.insts[i];
            let next = match inst.next {
                Next::Fall if i + 1 < self.len() => Some(Edge::Internal(i + 1)),
                Next::Edge(edge) => Some(edge),
                _ => None,
            };
            for edge in [next, inst.taken].into_iter().flatten() {
                match edge {
                    Edge::Internal(to) if to == target => return true,
                    Edge::Internal(to) => work.push(to),
                    _ => {}
                }
            }
        }
        false
    }

    pub fn len(&self) -> usize {
        self.insts.len()
    }

    /// Whether `index` starts a region with its own countdown check.
    pub fn head(&self, index: usize) -> bool {
        index == 0 || self.insts[index - 1].mode == Mode::Real
    }

    /// Instructions a region head prepays.
    pub fn prepaid(&self, head: usize) -> u32 {
        self.owed(head)
    }

    /// What an arrival at `index` owes its region: it and the rest.
    pub fn owed(&self, index: usize) -> u32 {
        self.budget.owed(index)
    }

    /// Prepaid instructions left uncompleted once `index` completes.
    pub fn unused(&self, index: usize) -> u32 {
        self.budget.unused(index)
    }

    /// The countdown an edge from `from` to `to` takes: positive when it
    /// must check, negative when it refunds.
    pub fn net(&self, from: usize, to: usize) -> i64 {
        self.budget.net(from, to)
    }

    fn edge_live(&self, from: usize, edge: Edge, observe: bool, resident: bool) -> FlagSet {
        match edge {
            Edge::Internal(to)
                if observe
                    && (self.net(from, to) > 0 || resident && self.resident_edge(from, to)) =>
            {
                FlagSet::ALL
            }
            Edge::Internal(to) => {
                if observe {
                    self.observe_in[to]
                } else {
                    self.live_in[to]
                }
            }
            Edge::Exit(_) | Edge::Event(_) => FlagSet::ALL,
        }
    }

    /// Recovery observations constrain merges; recipes serve other sites.
    fn liveness(&mut self, observe: bool, resident: bool) -> bool {
        let mut changed = false;
        let x87 = observe && self.insts.iter().any(|inst| matches!(inst.op, Op::X87(_)));
        for index in (0..self.len()).rev() {
            let inst = &self.insts[index];
            let mut out = match inst.next {
                Next::Fall => self.edge_live(index, Edge::Internal(index + 1), observe, resident),
                Next::Edge(edge) => self.edge_live(index, edge, observe, resident),
                Next::Dynamic => FlagSet::ALL,
            };
            if let Some(taken) = inst.taken
                && (observe || matches!(taken, Edge::Internal(_)))
            {
                out = out.or(self.edge_live(index, taken, observe, resident));
            }
            if inst.mode != Mode::Plain || inst.spin && observe {
                out = FlagSet::ALL;
            }
            let effects = inst.effects;
            let mut live = effects.reads.or(out.minus(effects.writes));
            // A merge can enter an x87 run and transfer to a different
            // version before the instruction overwrites any flags.
            if observe && (effects.site || x87 && self.merge[index]) {
                live = FlagSet::ALL;
            } else if !observe && self.merge[index] {
                live = live.or(self.observe_in[index]);
            }
            let (ins, outs) = if observe {
                (&mut self.observe_in, &mut self.observe_out)
            } else {
                (&mut self.live_in, &mut self.live_out)
            };
            if live != ins[index] || out != outs[index] {
                changed = true;
                ins[index] = live;
                outs[index] = out;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu_core::memory::{EXEC, READ};

    fn assert_traces_equal(a: &Trace, b: &Trace, label: &str) {
        assert_eq!(a.insts, b.insts, "{label}: insts");
        assert_eq!(a.primary, b.primary, "{label}: primary");
        assert_eq!(a.code, b.code, "{label}: code");
        assert_eq!(a.merge, b.merge, "{label}: merge");
        assert_eq!(a.live_in, b.live_in, "{label}: live_in");
        assert_eq!(a.live_out, b.live_out, "{label}: live_out");
        assert_eq!(a.observe_in, b.observe_in, "{label}: observe_in");
        assert_eq!(a.observe_out, b.observe_out, "{label}: observe_out");
        assert_eq!(a.bodies.len(), b.bodies.len(), "{label}: bodies");
        assert_eq!(a.helpers.len(), b.helpers.len(), "{label}: helpers");
    }

    // spec: A64-OPT-8
    #[test]
    fn a_pretested_loop_discovers_the_body_even_when_it_pays_at_the_test() {
        use crate::translate::front::decode::Cc;

        let instruction = |pc, op: Op, next, taken| Inst {
            pc,
            next_pc: pc + 1,
            op,
            effects: op.effects(),
            mode: Mode::Plain,
            next,
            taken,
            call: None,
            guarded_slot: None,
            expects: None,
            row_alignment: None,
            locked: None,
            spin: false,
            frame: 0,
        };
        let mut trace = Trace::default();
        let branch = |pc, dest, to| {
            instruction(
                pc,
                Op::Jcc(Cc::EcxZero, dest),
                Next::Fall,
                Some(Edge::Internal(to)),
            )
        };
        trace.insts = vec![
            instruction(0, Op::Jmp(2), Next::Edge(Edge::Internal(1)), None),
            instruction(2, Op::Nop, Next::Fall, None),
            branch(3, 1, 5),
            branch(4, 0, 0),
            instruction(5, Op::Nop, Next::Dynamic, None),
            instruction(1, Op::Nop, Next::Edge(Edge::Internal(1)), None),
        ];
        trace.analyze();
        assert!(trace.net(2, 5) <= 0);
        let linked = trace.with_resident_links().unwrap();
        assert!(linked.discovery_edge(2, 5));
        assert!(linked.resident_edge(2, 5));
    }

    // spec: A64-TR-3
    #[test]
    fn build_cached_single_pass_matches_cold_when_no_backedge() {
        const CODE: u32 = 0x1_0000;
        let mut memory = Memory::new(0, 0x4_0000).unwrap();
        memory.protect(CODE, 0x2000, READ | EXEC).unwrap();

        // 1. Short non-looping trace (< MAX_INSTRUCTIONS).
        let short = [0x40u8, 0x40, 0x40, 0xc3]; // inc eax x3; ret
        memory.write(CODE, &short).unwrap();

        // 2. Long straight-line trace (> MAX_INSTRUCTIONS), exercising in-place truncation.
        let long_pc = CODE + 0x100;
        let mut long = vec![0x40u8; MAX_INSTRUCTIONS + 32]; // inc eax * 128
        long.push(0xc3);
        memory.write(long_pc, &long).unwrap();

        // 3. Nested calls share the cold path and its budget.
        let caller = CODE + 0x400;
        let mid = CODE + 0x500;
        let leaf = CODE + 0x600;
        let call_rel = |from: u32, to: u32| -> [u8; 5] {
            let rel = to.wrapping_sub(from + 5).to_le_bytes();
            [0xe8, rel[0], rel[1], rel[2], rel[3]]
        };
        let mut caller_bytes = Vec::new();
        caller_bytes.extend_from_slice(&call_rel(caller, mid));
        caller_bytes.push(0xc3);
        memory.write(caller, &caller_bytes).unwrap();
        let mut mid_bytes = Vec::new();
        mid_bytes.extend_from_slice(&call_rel(mid, leaf));
        mid_bytes.push(0xc3);
        memory.write(mid, &mid_bytes).unwrap();
        memory.write(leaf, &[0x40, 0xc3]).unwrap();

        for (label, entry, existing_pc) in [
            ("short", CODE, None),
            ("long", long_pc, None),
            ("long_existing", long_pc, Some(long_pc + 10)),
            ("deep_call", caller, None),
        ] {
            let mut decodes_loop = Decodes::default();
            let mut decodes_cold = Decodes::default();
            let mut t_loop = Trace::default();
            let mut t_cold = Trace::default();
            let existing = |pc: u32| existing_pc == Some(pc);
            t_loop.build_cached(
                &mut memory,
                entry,
                Boundaries::default(),
                &|_, _| None,
                &|_| None,
                &existing,
                (true, None),
                &mut decodes_loop,
            );
            t_cold.build_cached(
                &mut memory,
                entry,
                Boundaries::default(),
                &|_, _| None,
                &|_| None,
                &existing,
                (false, None),
                &mut decodes_cold,
            );
            assert_traces_equal(&t_loop, &t_cold, label);
        }
    }
}
