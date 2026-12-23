//! Classify the two logical iterations before any of their stores. A case
//! computes only the arms that occurred and publishes each last writer.

use super::{
    Access, BatchBody, BatchEmitter, Builder, Defs, End, FlagKind, Func, IntOp, IntUnary, Known,
    Loop, Memory, Op, OpCode, Paths, Plan, Program, Shape, Step, Stream, Target, Type, Unary,
    Value, Values, VecUnary, Work, packed_binary,
};
use crate::asm::Label;
use crate::encode::{
    Cond, Index, Logic, Reg, Size, VReg, VSize, cmn_imm, cmp_imm, fmov_from_v, ldp_v, umaxv, vlogic,
};
use crate::translate::lower::X4;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
struct Arm {
    bindings: BTreeMap<Value, Value>,
    store: Option<Stream>,
    charge: i32,
    path: Vec<(super::super::Block, usize)>,
}

impl Arm {
    fn value(&self, value: Value) -> Value {
        self.bindings.get(&value).copied().unwrap_or(value)
    }

    fn follow(&mut self, func: &Func, at: super::super::Block, edge: usize, target: &Target) {
        self.path.push((at, edge));
        self.charge += target.charge;
        for (&param, &argument) in func.blocks[target.block.0 as usize]
            .params
            .iter()
            .zip(&target.args)
        {
            self.bindings.insert(param, self.value(argument));
        }
    }
}

enum Dispatch {
    Test(usize, Box<Self>, Box<Self>),
    Arm(usize),
}

impl Dispatch {
    /// A single mask can decide the whole strip before the remaining
    /// predicates. Mixed strips still use both lanes of the original mask.
    fn early_arm(&self) -> Option<(usize, bool)> {
        let Self::Test(_, taken, fall) = self else {
            return None;
        };
        match (&**taken, &**fall) {
            (Self::Arm(arm), Self::Test(..)) => Some((*arm, true)),
            (Self::Test(..), Self::Arm(arm)) => Some((*arm, false)),
            _ => None,
        }
    }

    /// Branches to the case of the arm `lane` takes, or falls through to
    /// the one of `last`.
    fn emit(&self, emitter: &mut BatchEmitter<'_, '_>, lane: u32, cases: &[Label]) {
        let Self::Test(test, taken, fall) = self else {
            return;
        };
        let test = Reg::new(*test as u8);
        match (&**taken, &**fall) {
            (Self::Arm(arm), rest) => {
                emitter.asm().tbz(true, test, 32 * lane, cases[*arm]);
                rest.emit(emitter, lane, cases);
            }
            (rest, Self::Arm(arm)) => {
                emitter.asm().tbz(false, test, 32 * lane, cases[*arm]);
                rest.emit(emitter, lane, cases);
            }
            (taken, fall) => {
                let no = emitter.asm().label();
                emitter.asm().tbz(false, test, 32 * lane, no);
                taken.emit(emitter, lane, cases);
                emitter.asm().b(cases[taken.last()]);
                emitter.asm().bind(no);
                fall.emit(emitter, lane, cases);
            }
        }
    }

    /// The arm that `emit` falls through to.
    fn last(&self) -> usize {
        match self {
            Self::Arm(arm) => *arm,
            Self::Test(_, taken, fall) => match &**fall {
                Self::Arm(_) if !matches!(**taken, Self::Arm(_)) => taken.last(),
                fall => fall.last(),
            },
        }
    }

    /// The instructions `emit` runs to reach an arm's case.
    fn words(&self, child: usize) -> Option<u32> {
        match self {
            Self::Arm(arm) => (*arm == child).then_some(0),
            Self::Test(_, taken, fall) => {
                let jump = !matches!(**fall, Self::Arm(_)) && !matches!(**taken, Self::Arm(_));
                taken
                    .words(child)
                    .map(|n| n + u32::from(jump && taken.last() == child))
                    .or_else(|| fall.words(child))
                    .map(|n| n + 1)
            }
        }
    }
}

struct Walk<'a> {
    func: &'a Func,
    lp: &'a Loop,
    defs: &'a Defs,
    tests: Vec<(Value, BTreeMap<Value, Value>)>,
    arms: Vec<Arm>,
}

impl Walk<'_> {
    fn walk(&mut self, mut at: super::super::Block, mut arm: Arm) -> Option<Dispatch> {
        loop {
            let block = &self.func.blocks[at.0 as usize];
            if block.pcs.iter().any(|pc| self.func.calls.contains(pc)) {
                return None;
            }
            for &(_, op) in &block.insts {
                match op {
                    Op::Load { .. } if arm.store.is_some() => return None,
                    Op::Store {
                        value,
                        addr,
                        width: 8,
                        ..
                    } if arm.store.is_none() => {
                        let addr = self.defs.address(&self.lp.blocks, addr);
                        arm.store = self
                            .lp
                            .streams
                            .iter()
                            .copied()
                            .find(|s| s.addr == addr && s.access == Access::Store(value));
                        arm.store?;
                    }
                    Op::Store { .. } => return None,
                    Op::PageCross { .. } | Op::FrameDisjoint { .. } | Op::Validate => {}
                    Op::Load { .. } | Op::Select { .. } | Op::Constant(..) | Op::Test { .. } => {}
                    Op::Flags {
                        kind:
                            FlagKind::Add
                            | FlagKind::Sub
                            | FlagKind::Logic
                            | FlagKind::Increment
                            | FlagKind::Decrement
                            | FlagKind::Shr,
                        ..
                    } => {}
                    Op::Int(
                        IntOp::Add
                        | IntOp::Sub
                        | IntOp::And
                        | IntOp::Or
                        | IntOp::Xor
                        | IntOp::Shl
                        | IntOp::Shr
                        | IntOp::Sar
                        | IntOp::Mul,
                        ..,
                    ) => {}
                    Op::IntUnary(
                        IntUnary::Not
                        | IntUnary::ZeroExtend8
                        | IntUnary::ZeroExtend16
                        | IntUnary::SignExtend8
                        | IntUnary::SignExtend16,
                        _,
                    ) => {}
                    Op::Bits { to, value }
                        if to != Type::F64 && self.func.ty(value) != Type::F64 => {}
                    Op::Vec(op, ..) if packed_binary(op, false).is_some() => {}
                    Op::VecUnary(
                        VecUnary::Shuffle(1, _, false)
                        | VecUnary::Low64
                        | VecUnary::ShiftImm(_, 0..=2, _, false),
                        _,
                    ) => {}
                    _ => return None,
                }
            }
            if at == self.lp.latch {
                arm.path.push((at, usize::from(!self.lp.latch_taken)));
                let leaf = self.arms.len();
                self.arms.push(arm);
                return Some(Dispatch::Arm(leaf));
            }
            match &block.end {
                End::Jump(edge) => {
                    arm.follow(self.func, at, 0, edge);
                    at = edge.block;
                }
                End::Branch { cond, taken, fall }
                    if self.tests.len() < 3 && arm.store.is_none() =>
                {
                    let slot = self.tests.len();
                    self.tests.push((*cond, arm.bindings.clone()));
                    let mut yes = arm.clone();
                    yes.follow(self.func, at, 0, taken);
                    arm.follow(self.func, at, 1, fall);
                    return Some(Dispatch::Test(
                        slot,
                        Box::new(self.walk(taken.block, yes)?),
                        Box::new(self.walk(fall.block, arm)?),
                    ));
                }
                _ => return None,
            }
        }
    }
}

pub(in crate::translate::opt) type Path = Vec<(super::super::Block, usize)>;

/// A value whose meaning is independent of the selected arm. Only streams
/// already loaded by the dispatch can be read before choosing the arms.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Input {
    Load(Stream),
    Constant(u128),
    Broadcast(Value),
}

impl Input {
    pub(super) fn of(inst: &super::Inst) -> Option<Self> {
        match inst.op {
            OpCode::Load(Memory { stream, count: 1 }) => Some(Self::Load(stream)),
            OpCode::Constant(bits) => Some(Self::Constant(bits)),
            OpCode::Broadcast(value) => Some(Self::Broadcast(value)),
            _ => None,
        }
    }

    fn op(self) -> OpCode {
        match self {
            Self::Load(stream) => OpCode::Load(Memory { stream, count: 1 }),
            Self::Constant(bits) => OpCode::Constant(bits),
            Self::Broadcast(value) => OpCode::Broadcast(value),
        }
    }
}

struct Cases {
    tests: Program,
    dispatch: Dispatch,
    cases: Vec<Vec<Program>>,
    paths: Vec<Path>,
    backwards: bool,
    repeated: Option<(Stream, VReg)>,
}

/// Once a whole strip takes a store-free path, four more copies of
/// its sole varying input need no further classification. Only compare
/// within the current checked span, before advancing any induction value.
fn repeat(
    emitter: &mut BatchEmitter<'_, '_>,
    stream: Stream,
    value: VReg,
    class: u8,
    debit: i32,
    exit: Label,
) -> u32 {
    let start = emitter.asm().offset();
    emitter.asm().emit(cmp_imm(Size::X, X4, 5, false));
    emitter.asm().b_cond(Cond::Lo, exit);
    let (base, offset) = if stream.stride < 0 {
        (stream.addr.shifted(stream.stride as u32), -64)
    } else {
        (stream.addr, 16)
    };
    let address = emitter.address(base);
    let [a, b, c, d] = [28, 29, 30, 31].map(VReg::new);
    let bits = Reg::new(16);
    emitter.asm().emit_all(&[
        ldp_v(VSize::Q, Index::Offset, a, b, address, offset),
        ldp_v(VSize::Q, Index::Offset, c, d, address, offset + 32),
        vlogic(Logic::Eor, true, a, a, value),
        vlogic(Logic::Eor, true, b, b, value),
        vlogic(Logic::Eor, true, c, c, value),
        vlogic(Logic::Eor, true, d, d, value),
        vlogic(Logic::Orr, true, a, a, b),
        vlogic(Logic::Orr, true, c, c, d),
        vlogic(Logic::Orr, true, a, a, c),
        umaxv(a, a),
        fmov_from_v(Size::W, bits, a),
    ]);
    emitter.asm().cbz(Size::W, true, bits, exit);
    let check = ((emitter.asm().offset() - start) / 4) as u32;
    emitter.repeat_class(class, debit, 4);
    emitter.asm().b(exit);
    // Price the failed check or the amortized successful group, whichever
    // costs more per strip.
    check.max(((emitter.asm().offset() - start) / 4).div_ceil(5) as u32)
}

impl BatchBody for Cases {
    fn lower_preheader(&self, emitter: &mut BatchEmitter<'_, '_>) {
        self.tests.lower_preheader(emitter);
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        let test_start = emitter.asm().offset();
        let mut rest = self.tests.code.as_slice();
        let early = self.dispatch.early_arm().map(|(arm, ones)| {
            let end = rest
                .iter()
                .position(|s| matches!(s, Step::ClassTest(..)))
                .unwrap()
                + 1;
            let (first, later) = rest.split_at(end);
            self.tests.lower_steps(first, emitter, 0);
            rest = later;
            let target = emitter.asm().label();
            let mask = Reg::new(0);
            if ones {
                emitter.asm().emit(cmn_imm(Size::X, mask, 1, false));
                emitter.asm().b_cond(Cond::Eq, target);
            } else {
                emitter.asm().cbz(Size::X, false, mask, target);
            }
            (
                arm,
                target,
                ((emitter.asm().offset() - test_start) / 4) as u32,
            )
        });
        self.tests.lower_steps(rest, emitter, 0);
        let test_words = ((emitter.asm().offset() - test_start) / 4) as u32;
        let count = self.paths.len();
        let first = (0..count)
            .map(|_| emitter.asm().label())
            .collect::<Vec<_>>();
        let exit = emitter.asm().label();
        let lane = u32::from(self.backwards);
        // The case each dispatch falls through to follows it.
        let last = self.dispatch.last();
        let order = || std::iter::once(last).chain((0..count).filter(move |&arm| arm != last));
        self.dispatch.emit(emitter, lane, &first);
        for left in order() {
            emitter.asm().bind(first[left]);
            let choices = (0..count)
                .map(|_| emitter.asm().label())
                .collect::<Vec<_>>();
            self.dispatch.emit(emitter, lane ^ 1, &choices);
            for right in order() {
                let program = &self.cases[left][right];
                emitter.asm().bind(choices[right]);
                let tests = if let Some((_, target, words)) =
                    early.filter(|&(arm, _, _)| left == arm && right == arm)
                {
                    emitter.asm().bind(target);
                    words
                } else {
                    test_words
                        + self.dispatch.words(left).unwrap()
                        + self.dispatch.words(right).unwrap()
                };
                let class = (left * count + right) as u8;
                emitter.count_class(class);
                let body_start = emitter.asm().offset();
                program.lower(emitter);
                let mut body = ((emitter.asm().offset() - body_start) / 4) as u32;
                if let Some((stream, value)) = self.repeated
                    && early.is_some_and(|(arm, _, _)| left == arm && right == arm)
                    && program
                        .code
                        .iter()
                        .all(|s| matches!(s, Step::Update(..) | Step::Debit(_)))
                {
                    let debit = match program.code.last() {
                        Some(Step::Debit(cost)) => *cost,
                        _ => 0,
                    };
                    body += repeat(emitter, stream, value, class, debit, exit);
                } else {
                    emitter.asm().b(exit);
                    body += 1;
                }
                let paths = [left, right].map(|arm| self.paths[arm].clone());
                emitter.price_class(Work::Paths(paths), tests + body);
            }
        }
        emitter.asm().bind(exit);
    }
}

fn transform(defs: &Defs, arm: &Arm, value: Value, param: Value) -> Option<(u32, u32)> {
    let value = arm.value(value);
    if value == param {
        return Some((u32::MAX, 0));
    }
    if let Some(bits) = defs.constant(value) {
        return Some((0, bits as u32));
    }
    let Op::Int(op @ (IntOp::And | IntOp::Or), left, right) = defs.op(value)? else {
        return None;
    };
    let rhs = defs.constant(arm.value(right))? as u32;
    let (keep, set) = transform(defs, arm, left, param)?;
    Some(if op == IntOp::And {
        (keep & rhs, set & rhs)
    } else {
        (keep & !rhs, set | rhs)
    })
}

pub(super) fn recognize(
    func: &Func,
    lp: &Loop,
    defs: &Defs,
    groups: &[Vec<(usize, Stream)>],
) -> Option<Plan> {
    if lp.streams.iter().any(|s| s.width > 8)
        || lp
            .blocks
            .iter()
            .filter_map(|b| func.blocks[b.0 as usize].head)
            .any(|head| {
                func.records[head.record.0 as usize]
                    .xmm
                    .iter()
                    .any(Option::is_some)
            })
    {
        return None;
    }
    let mut walk = Walk {
        func,
        lp,
        defs,
        tests: Vec::new(),
        arms: Vec::new(),
    };
    let dispatch = walk.walk(lp.head, Arm::default())?;
    if walk.tests.is_empty() {
        return None;
    }
    // Every arm publishes the registers. The next iteration computes the
    // flag recipes again, unless an arm hands on what it received.
    if lp.flag_carried.iter().any(|&(param, returned)| {
        walk.arms.iter().any(|arm| {
            let value = arm.value(returned);
            value != param && lp.flag_carried.iter().any(|&(p, _)| p == value)
                || value == param && returned != param
        })
    }) {
        return None;
    }
    // Two iterations of a stream fill one vector, or each qword of up to
    // four has a vector of its own.
    if groups.iter().any(|group| {
        let s = group[0].1;
        let covered = |&(_, s): &(usize, Stream)| lp.covering_read(s).is_some();
        !s.write()
            && s.stride != 0
            && !group.iter().all(covered)
            && (s.width != 8
                || group.len() > 4
                || s.stride.unsigned_abs() != 8 * group.len() as u32)
    }) {
        return None;
    }
    let first = walk.arms.iter().find_map(|arm| arm.store)?;
    if first.stride.unsigned_abs() != 8
        || walk
            .arms
            .iter()
            .filter_map(|arm| arm.store)
            .any(|s| s.addr != first.addr || s.stride != first.stride)
    {
        return None;
    }
    // Each strip reserves a guarded scalar iteration before the next
    // checkpoint. It defines head values used only by recovery in the
    // loop. A forwarded parameter, even on just one arm, is a real use.
    let mut used = vec![false; func.types.len()];
    let mut mark = |v: Value| used[v.0 as usize] = true;
    for (index, block) in func.blocks.iter().enumerate() {
        let outside = !lp.blocks.iter().any(|b| b.0 as usize == index);
        if outside && let Some(head) = block.head {
            func.records[head.record.0 as usize]
                .uses()
                .for_each(&mut mark);
        }
        for (_, op) in &block.insts {
            op.uses().for_each(&mut mark);
            if outside && let Op::Store { after, .. } = op {
                func.records[after.0 as usize].uses().for_each(&mut mark);
            }
        }
        for edge in block.end.targets() {
            edge.args.iter().copied().for_each(&mut mark);
        }
        match block.end {
            End::Branch { cond, .. } => mark(cond),
            End::Exit(id) => func.records[id.0 as usize].uses().for_each(&mut mark),
            _ => {}
        }
    }
    let paths = Paths::default();
    let stable = lp
        .carried
        .iter()
        .filter_map(|&(param, returned)| {
            walk.arms
                .iter()
                .all(|arm| arm.value(returned) == param)
                .then_some((param, u32::MAX))
        })
        .collect();
    let values = Values {
        known: Known::default(),
        func,
        defs,
        loop_: lp,
        paths: &paths,
        stable,
        retained: BTreeMap::new(),
        sums: BTreeMap::new(),
        totals: BTreeMap::new(),
        echoes: BTreeMap::new(),
        reduction: None,
    };
    let shape = Shape::Packed(8);
    let backwards = first.stride < 0;
    let mut inputs = Vec::new();
    let mut program = |build: &mut dyn FnMut(&mut Builder<'_>) -> Option<()>| {
        let mut b = Builder::new(&values, shape);
        b.read_inputs(groups)?;
        build(&mut b)?;
        b.retain_live();
        inputs.extend(b.insts.iter().filter_map(|i| match i.op {
            OpCode::Broadcast(v) => Some(v),
            _ => None,
        }));
        Some(b)
    };
    let tests = program(&mut |b| {
        let loads = b.mapped.clone();
        for (test, (value, bindings)) in walk.tests.iter().enumerate() {
            b.bind(bindings, &loads);
            let condition = b.compare(*value)?;
            let mut bits = b.binary(condition.op, condition.left, condition.right);
            if condition.inverted {
                bits = b.emit(OpCode::Unary(Unary::Not), vec![bits]);
            }
            b.effect(OpCode::ClassTest(test as u8), vec![bits]);
        }
        Some(())
    })?;
    let mut cases = Vec::new();
    for (a, left) in walk.arms.iter().enumerate() {
        let mut row = Vec::new();
        for (b, right) in walk.arms.iter().enumerate() {
            row.push(program(&mut |builder| {
                let mut stores = Vec::new();
                let mut outputs = Vec::new();
                let mut publish = [Vec::new(), Vec::new()];
                for &(param, returned) in &lp.carried {
                    if !used[param.0 as usize] || lp.ivs.iter().any(|iv| iv.base == param) {
                        continue;
                    }
                    let ty = func.ty(param);
                    if ty == Type::I32
                        && let (Some((k0, s0)), Some((k1, s1))) = (
                            transform(defs, left, returned, param),
                            transform(defs, right, returned, param),
                        )
                    {
                        let (keep, set) = (k0 & k1, (s0 & k1) | s1);
                        if (keep, set) != (u32::MAX, 0) {
                            outputs.push((OpCode::Update(param, keep, set), Vec::new()));
                        }
                        continue;
                    }
                    let lane = usize::from(right.value(returned) != param);
                    let arm = [left, right][lane];
                    let value = arm.value(returned);
                    if value != param {
                        publish[lane].push((param, value, ty));
                    }
                }
                let loads = builder.mapped.clone();
                let first = usize::from(a == b);
                for (lane, arm) in [(0usize, left), (1, right)].into_iter().skip(first) {
                    builder.bind(&arm.bindings, &loads);
                    if let Some(s) = arm.store {
                        let Access::Store(value) = s.access else {
                            unreachable!()
                        };
                        let value = builder.packed(value)?;
                        if a == b {
                            stores.push((
                                OpCode::Store(Memory {
                                    stream: s,
                                    count: 1,
                                }),
                                value,
                            ));
                        } else {
                            stores.push((OpCode::LaneStore(s, lane as u32), value));
                        }
                    }
                    for &(param, value, ty) in &publish[lane] {
                        let value = match ty {
                            Type::I32 => builder.scalar(value, u32::MAX)?,
                            Type::V128 => builder.packed(value)?,
                            _ => return None,
                        };
                        let physical = lane as u32 ^ u32::from(backwards);
                        outputs.push((OpCode::Publish(param, physical, ty), vec![value]));
                    }
                }
                for (op, value) in stores {
                    builder.effect(op, vec![value]);
                }
                for (op, values) in outputs {
                    builder.effect(op, values);
                }
                let debit = left.charge + right.charge;
                if debit != 0 {
                    builder.effect(OpCode::Debit(debit), Vec::new());
                }
                Some(())
            })?);
        }
        cases.push(row);
    }
    // Reserve the same registers across the dispatch and all its successors.
    // Keep only as many as fit the most demanding arm without spilling.
    let mut shared = Vec::new();
    let invariants = cases
        .iter()
        .flatten()
        .flat_map(|b| b.insts.iter().filter_map(Input::of))
        .filter(|input| !matches!(input, Input::Load(_)));
    // A non-repeating vector constant costs two scalar constructions and
    // transfers. Reserve it ahead of single broadcasts under pressure.
    let tables = invariants
        .clone()
        .filter(|input| matches!(*input, Input::Constant(n) if n as u64 != (n >> 64) as u64));
    let test_inputs = tests.insts.iter().filter_map(Input::of);
    let loads = test_inputs.clone().filter(|i| matches!(i, Input::Load(_)));
    for input in loads.chain(tables).chain(test_inputs).chain(invariants) {
        if !shared.contains(&input) {
            shared.push(input);
            if shared.len() == 12 {
                break;
            }
        }
    }
    let (tests, cases, repeated) = (0..=shared.len()).rev().find_map(|n| {
        let shared = &shared[..n];
        let allocate = |builder: &Builder<'_>| {
            let allocated = builder.try_allocate(0, shared)?;
            Some(Program {
                shape,
                backwards,
                preheader: allocated.preheader,
                code: allocated.body,
                unroll2: None,
                epilogue: Vec::new(),
            })
        };
        let mut dispatch = allocate(&tests)?;
        let cases = cases
            .iter()
            .map(|row| row.iter().map(allocate).collect::<Option<Vec<_>>>())
            .collect::<Option<Vec<_>>>()?;
        let mut loads = Vec::new();
        for (slot, &input) in shared.iter().enumerate() {
            let steps = if matches!(input, Input::Load(s) if s.stride != 0) {
                &mut loads
            } else {
                &mut dispatch.preheader
            };
            let inst = super::Inst {
                op: input.op(),
                inputs: Vec::new(),
                outputs: vec![0],
            };
            tests.emit_inst(steps, &inst, &[VReg::new(16 + slot as u8)], None, None, 0);
        }
        loads.append(&mut dispatch.code);
        dispatch.code = loads;
        let mut varying = tests.insts.iter().filter_map(|i| match i.op {
            OpCode::Load(m) if m.stream.stride != 0 => Some(m),
            _ => None,
        });
        let repeated = match (varying.next(), varying.next()) {
            (Some(Memory { stream, count: 1 }), None) if stream.stride.unsigned_abs() == 8 => {
                shared
                    .iter()
                    .position(|&i| i == Input::Load(stream))
                    .map(|slot| (stream, VReg::new(16 + slot as u8)))
            }
            _ => None,
        };
        Some((dispatch, cases, repeated))
    })?;
    inputs.sort_unstable_by_key(|v| v.0);
    inputs.dedup();
    Some(Plan {
        name: "conditional",
        lanes: 2,
        inputs,
        arm_pairs: true,
        exclusive: Some(first),
        echoes: Vec::new(),
        body: Box::new(Cases {
            tests,
            dispatch,
            cases,
            backwards,
            repeated,
            paths: walk.arms.into_iter().map(|arm| arm.path).collect(),
        }),
    })
}
