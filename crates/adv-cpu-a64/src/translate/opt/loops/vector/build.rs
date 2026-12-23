//! The order of a strip: its loads, everything that can fail, its stores and
//! then the registers it leaves exact.

use super::flow::Guard;
use super::{
    Access, AllocatedCode, Binary, Cost, Inst, Mask, Memory, Op, OpCode, Shape, Stream, Tree, Type,
    Unary, Value, Values, low_mask, sums,
};
use crate::encode::{Arr, Same, ShiftImm};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Builder<'a> {
    pub values: &'a Values<'a>,
    pub shape: Shape,
    pub mapped: BTreeMap<(Value, u32), usize>,
    pub checked: BTreeSet<usize>,
    pub insts: Vec<Inst>,
    pub memory_order: bool,
    pub cursors: Vec<Stream>,
    pub next: usize,
    bindings: BTreeMap<Value, Value>,
    pub conditions: BTreeMap<Value, Mask>,
    pub masks: BTreeMap<(u32, usize, usize), usize>,
    /// What each iteration adds to a register, and the register after it.
    /// Nothing while that is being found.
    pub totals: BTreeMap<Value, Option<sums::Running>>,
}

impl<'a> Builder<'a> {
    pub fn new(values: &'a Values<'a>, shape: Shape) -> Self {
        Self {
            values,
            shape,
            mapped: BTreeMap::new(),
            checked: BTreeSet::new(),
            insts: Vec::new(),
            memory_order: false,
            cursors: Vec::new(),
            next: 0,
            bindings: BTreeMap::new(),
            conditions: BTreeMap::new(),
            masks: BTreeMap::new(),
            totals: BTreeMap::new(),
        }
    }

    /// Starts expressions over with other values for block parameters.
    pub fn bind(
        &mut self,
        bindings: &BTreeMap<Value, Value>,
        mapped: &BTreeMap<(Value, u32), usize>,
    ) {
        // Consecutive tests on the same edge bindings see the same SSA
        // values, including any expressions already reduced to lane masks.
        if self.bindings == *bindings {
            return;
        }
        self.bindings.clone_from(bindings);
        self.mapped.clone_from(mapped);
        self.conditions.clear();
    }

    pub fn resolve(&self, value: Value) -> Value {
        self.bindings.get(&value).copied().unwrap_or(value)
    }

    pub fn read_inputs(&mut self, groups: &[Vec<(usize, Stream)>]) -> Option<()> {
        for group in groups {
            let stream = group[0].1;
            if stream.write()
                || self.values.echoes(group)
                || self.shape == Shape::Packed(8)
                    && group
                        .iter()
                        .all(|&(_, s)| self.values.loop_.covering_read(s).is_some())
            {
                continue;
            }
            self.memory_shape(stream, group.len())?;
            let memory = Memory {
                stream,
                count: group.len(),
            };
            let range = self.next..self.next + memory.count;
            self.next = range.end;
            for (&(_, s), id) in group.iter().zip(range.clone()) {
                let Access::Load(v) = s.access else {
                    unreachable!()
                };
                self.mapped.insert((v, u32::MAX), id);
            }
            self.insts.push(Inst {
                op: OpCode::Load(memory),
                inputs: vec![],
                outputs: range.collect(),
            });
        }
        Some(())
    }

    pub fn build(&mut self, groups: &[Vec<(usize, Stream)>]) -> Option<AllocatedCode> {
        self.read_inputs(groups)?;
        // Emit the entire read set and all computations + pre-store lane
        // validations (`A64-OPT-10`) before any store commits.
        let stores = self.stored_values(groups)?;
        let mut reduction_term = None;
        if let Some(red) = self.values.reduction {
            let double = self.shape == Shape::Float64;
            if red.single == double {
                return None;
            }
            let term = self.float_val(red.term, false, !double)?;
            self.mapped.insert((red.next, u32::MAX), term);
            reduction_term = Some((term, double));
        }
        if self.shape.is_float() && !self.covers_failures() {
            return None;
        }
        for (memory, inputs) in stores {
            self.effect(OpCode::Store(memory), inputs);
        }
        if let Some((term, double)) = reduction_term {
            self.effect(OpCode::ReduceAdd { double }, vec![term]);
        }
        let values = self.values;
        let stored = if let Some(guard) = &values.paths.guard {
            let stores = guard.value.map(&|v| Some(Tree::Leaf(v.is_some())))?;
            self.mask_for(&stores)?
        } else {
            Mask::None
        };
        if values
            .paths
            .guard
            .as_ref()
            .is_none_or(|guard| guard.charges.is_none())
        {
            self.charge(&values.paths.cost)?;
        }
        for (&param, sum) in &values.sums {
            self.sum(param, sum)?;
        }
        let mut with_store = Vec::new();
        for (&param, left) in &values.retained {
            let lanes = left.map(&|&v| Some(Tree::Leaf(v != param)))?;
            let lanes = self.mask_for(&lanes)?;
            if lanes == stored {
                with_store.push((param, left));
                continue;
            }
            let (bits, value) = self.retained(param, left)?;
            let (mask, ones) = lanes.register()?;
            self.effect(OpCode::RetainLast(param, bits, ones), vec![value, mask]);
        }
        if let Some(guard) = &values.paths.guard {
            self.guarded_store(guard, stored, with_store)?;
        }
        // Before the strip changes them.
        self.insts
            .sort_by_key(|inst| !matches!(inst.op, OpCode::Current(_) | OpCode::Before(..)));
        self.retain_live();
        self.memory_order = self.preserves_memory_order();
        self.allocate()
    }

    /// What every lane retires, and what each retires beyond that.
    fn cost(&mut self, cost: &Cost) -> Option<(i32, Option<usize>)> {
        let arr = self.shape.arr();
        let mut fixed = cost.fixed;
        let mut total = None;
        for (cond, sides) in &cost.tests {
            let cond = self.condition(*cond)?;
            let sides = [self.cost(&sides[0])?, self.cost(&sides[1])?];
            let least = sides[0].0.min(sides[1].0);
            fixed += least;
            let mut beyond = [None; 2];
            for ((side, lanes), beyond) in sides.into_iter().zip(&mut beyond) {
                *beyond = lanes;
                if side != least {
                    let more = self.constant((side - least) as u128);
                    *beyond = Some(lanes.map_or(more, |lanes| {
                        self.binary(Binary::Same(Same::Add, arr), lanes, more)
                    }));
                }
            }
            let Some(lanes) = self.either(cond, beyond) else {
                continue;
            };
            total = Some(total.map_or(lanes, |total| {
                self.binary(Binary::Same(Same::Add, arr), total, lanes)
            }));
        }
        Some((fixed, total))
    }

    fn charge(&mut self, cost: &Cost) -> Option<()> {
        // A lane holds what an iteration retires beyond the least.
        let lane = u32::MAX >> 32u32.saturating_sub(self.shape.arr().bits());
        if (cost.most() - cost.least()) as u32 > lane {
            return None;
        }
        let (fixed, lanes) = self.cost(cost)?;
        if fixed != 0 {
            self.effect(OpCode::Charge(fixed), Vec::new());
        }
        if let Some(lanes) = lanes {
            self.effect(OpCode::ChargeLanes, vec![lanes]);
        }
        Some(())
    }

    /// What the lanes that set `param` leave in its low bits, and how many.
    fn retained(&mut self, param: Value, left: &Tree<Value>) -> Option<(u32, usize)> {
        let values = self.values;
        let Shape::Scalar(width) = self.shape else {
            return None;
        };
        let lane = low_mask(width);
        let set = left.map(&|&v| (v != param).then_some(Tree::Leaf(v)))?;
        let fits = set.fold(&|&v| values.may_set(v), &|a, b| a | b) & !lane == 0;
        let (bits, mask) = match values.stable[&param] {
            0 if fits => (32, lane),
            0xffff_0000 if width >= 2 => (16, 0xffff),
            0xffff_ff00 => (8, 0xff),
            _ => return None,
        };
        Some((bits, self.choose(&set, mask)?))
    }

    /// Moves the loads that nothing before `at` uses after it, unless they
    /// would pass a store.
    fn defer_loads(&mut self, at: usize) {
        let (before, _) = self.insts.split_at(at);
        if before
            .iter()
            .any(|inst| matches!(inst.op, OpCode::Store(_)))
        {
            return;
        }
        let used = before
            .iter()
            .flat_map(|inst| inst.inputs.iter().copied())
            .collect::<BTreeSet<_>>();
        let rest = self.insts.split_off(at + 1);
        let late = |inst: &mut Inst| {
            matches!(inst.op, OpCode::Load(_)) && !inst.outputs.iter().any(|v| used.contains(v))
        };
        let late = self.insts.extract_if(.., late).collect::<Vec<_>>();
        self.insts.extend(late);
        self.insts.extend(rest);
    }

    /// What each group of stores writes, except for a store that only some
    /// iterations reach.
    fn stored_values(
        &mut self,
        groups: &[Vec<(usize, Stream)>],
    ) -> Option<Vec<(Memory, Vec<usize>)>> {
        let mut stores = Vec::new();
        for group in groups {
            let stream = group[0].1;
            if !stream.write() {
                continue;
            }
            if let Some(guard) = &self.values.paths.guard
                && stream.width == guard.stream.width
                && group.iter().any(|(_, s)| s.addr == guard.stream.addr)
            {
                if group.len() != 1 {
                    return None;
                }
                self.memory_shape(stream, 1)?;
                continue;
            }
            self.memory_shape(stream, group.len())?;
            let mut inputs = Vec::new();
            for &(_, s) in group {
                let Access::Store(v) = s.access else {
                    unreachable!()
                };
                let value = match self.shape {
                    Shape::Scalar(_) => self.scalar(v, low_mask(s.width))?,
                    Shape::Packed(_) => self.packed(v)?,
                    Shape::Float32 | Shape::Float64 => self.float_store(v, s.width)?,
                };
                inputs.push(value);
            }
            stores.push((
                Memory {
                    stream,
                    count: group.len(),
                },
                inputs,
            ));
        }
        Some(stores)
    }

    /// Every potentially-failing FP op in the loop body must be covered by our
    /// validated data path so no exception can be skipped.
    fn covers_failures(&self) -> bool {
        for &b in &self.values.loop_.blocks {
            for &(res, op) in &self.values.func.blocks[b.0 as usize].insts {
                if let Op::FpValidate { values, .. } = op {
                    if values
                        .into_iter()
                        .flatten()
                        .any(|v| !self.mapped.contains_key(&(v, u32::MAX)))
                    {
                        return false;
                    }
                    continue;
                }
                if op.can_fail()
                    && !matches!(
                        op,
                        Op::Load { .. }
                            | Op::Store { .. }
                            | Op::PageCross { .. }
                            | Op::FrameDisjoint { .. }
                    )
                    && res.is_none_or(|v| !self.mapped.contains_key(&(v, u32::MAX)))
                {
                    return false;
                }
            }
        }
        true
    }

    /// The store that only the lanes of `stored` reach, with the registers that
    /// change in just those.
    fn guarded_store(
        &mut self,
        guard: &Guard,
        stored: Mask,
        with_store: Vec<(Value, &Tree<Value>)>,
    ) -> Option<()> {
        let (mask, ones) = stored.register()?;
        let at = self.insts.len();
        self.effect(OpCode::AnyStores { ones }, vec![mask]);
        let value = guard.value.map(&|v| v.map(Tree::Leaf))?;
        let value = self.choose(&value, low_mask(guard.stream.width))?;
        let retained = with_store
            .into_iter()
            .map(|(param, left)| Some((param, self.retained(param, left)?)))
            .collect::<Option<Vec<_>>>()?;
        self.effect(OpCode::Guarded, vec![value]);
        for (param, (bits, value)) in retained {
            self.effect(OpCode::Retain(param, bits), vec![value]);
        }
        self.defer_loads(at);
        Some(())
    }

    /// The registers of the scalar loop that the strip reads.
    pub fn scalar_inputs(&self) -> Vec<Value> {
        let mut inputs: Vec<Value> = self
            .insts
            .iter()
            .filter_map(|i| match i.op {
                OpCode::Broadcast(v)
                | OpCode::Current(v)
                | OpCode::BroadcastExactF32(v)
                | OpCode::ScalarInvariant(v, _) => Some(v),
                _ => None,
            })
            .collect();
        inputs.extend(self.values.reduction.map(|red| red.param));
        inputs
    }

    pub fn effect(&mut self, op: OpCode, inputs: Vec<usize>) {
        self.insts.push(Inst {
            op,
            inputs,
            outputs: Vec::new(),
        });
    }

    /// A transpose at the loads cancels the inverse transpose at the stores
    /// if every column follows the same lane-local expression. Walk the live
    /// operands together, including their order, back to complete input groups.
    fn preserves_memory_order(&self) -> bool {
        let width = match self.shape {
            Shape::Scalar(w) | Shape::Packed(w @ 8) => w,
            _ => return false,
        };
        if !self
            .insts
            .iter()
            .any(|i| matches!(i.op, OpCode::Store(m) if m.count > 1))
        {
            return false;
        }
        let mut producer = vec![0; self.next];
        let mut pending = Vec::new();
        for (n, inst) in self.insts.iter().enumerate() {
            for &id in &inst.outputs {
                producer[id] = n;
            }
            match inst.op {
                OpCode::Store(m) if m.stream.width == width => pending.push(inst.inputs.clone()),
                OpCode::Charge(_) => (),
                _ if inst.outputs.is_empty() => return false,
                _ => (),
            }
        }
        let mut seen = BTreeSet::new();
        while let Some(group) = pending.pop() {
            if seen.contains(&group) {
                continue;
            }
            let source = |id: usize| &self.insts[producer[id]];
            let first = source(group[0]);
            if group.iter().any(|&id| source(id).op != first.op) {
                return false;
            }
            match first.op {
                OpCode::Load(m) if m.stream.stride != 0 => {
                    if m.stream.width != width || first.outputs != group {
                        return false;
                    }
                }
                OpCode::Load(m) if m.count == 1 && m.stream.width <= width => (),
                OpCode::Broadcast(_) => (),
                OpCode::Constant(bits) if width < 8 || bits.rotate_left(64) == bits => (),
                OpCode::Unary(Unary::Not) | OpCode::Binary(Binary::Logic(_)) | OpCode::Blend => (),
                OpCode::Binary(Binary::Same(Same::Addp, _)) => return false,
                OpCode::Unary(Unary::Shift(_, arr, _))
                | OpCode::Binary(Binary::Same(_, arr) | Binary::UnsignedGt(arr))
                    if arr.bits() <= u32::from(width) * 8 => {}
                _ => return false,
            }
            for i in 0..first.inputs.len() {
                pending.push(group.iter().map(|&id| source(id).inputs[i]).collect());
            }
            seen.insert(group);
        }
        true
    }

    pub fn retain_live(&mut self) {
        let mut live = vec![false; self.next];
        self.insts = std::mem::take(&mut self.insts)
            .into_iter()
            .rev()
            .filter(|inst| {
                let needed = inst.outputs.is_empty() || inst.outputs.iter().any(|&v| live[v]);
                if needed {
                    for &v in &inst.inputs {
                        live[v] = true;
                    }
                }
                needed
            })
            .collect();
        self.insts.reverse();
    }

    fn memory_shape(&self, stream: Stream, count: usize) -> Option<()> {
        if self.shape.is_float() {
            let elem_ok = match (self.shape, stream.write()) {
                (Shape::Float32, false) => matches!(stream.width, 1 | 2 | 4),
                (Shape::Float32, true) => stream.width == 4,
                (Shape::Float64, false) => matches!(stream.width, 1 | 2 | 4 | 8),
                (Shape::Float64, true) => matches!(stream.width, 4 | 8),
                _ => unreachable!(),
            };
            if !elem_ok {
                return None;
            }
            if stream.stride == 0 {
                let expected = if self.shape == Shape::Float64 { 8 } else { 4 };
                return (stream.width == expected).then_some(());
            }
        }
        if stream.stride == 0 {
            return matches!(stream.width, 1 | 2 | 4 | 8 | 16).then_some(());
        }
        let bytes = match self.shape {
            Shape::Packed(_) => 16,
            Shape::Scalar(_) | Shape::Float32 | Shape::Float64 => {
                u32::from(self.shape.lanes()) * u32::from(stream.width)
            }
        };
        if count == 1 {
            if self.shape == Shape::Float64 && !stream.write() {
                matches!(bytes, 2 | 4 | 8 | 16).then_some(())
            } else {
                matches!(bytes, 4 | 8 | 16).then_some(())
            }
        } else {
            matches!(bytes, 8 | 16).then_some(())
        }
    }

    pub fn emit(&mut self, op: OpCode, inputs: Vec<usize>) -> usize {
        // Key packed arithmetic by the actual vector operands. Guest values
        // from different arms or different dwords can name the same work.
        if self.shape == Shape::Packed(8)
            && matches!(
                op,
                OpCode::Unary(_) | OpCode::Binary(_) | OpCode::Constant(_) | OpCode::Broadcast(_)
            )
            && let Some(prior) = self
                .insts
                .iter()
                .rev()
                .find(|i| i.op == op && i.inputs == inputs)
        {
            return prior.outputs[0];
        }
        let id = self.next;
        self.next += 1;
        self.insts.push(Inst {
            op,
            inputs,
            outputs: vec![id],
        });
        id
    }

    pub fn defining(&self, id: usize) -> Option<&Inst> {
        self.insts.iter().rev().find(|i| i.outputs == [id])
    }

    /// The unshifted source of a high dword, including a broadcast that
    /// already provides the same value in both halves.
    pub fn high_dword(&self, id: usize) -> Option<usize> {
        let def = self.defining(id)?;
        match def.op {
            OpCode::Unary(Unary::Shift(ShiftImm::Ushr, Arr::D2, 32)) => Some(def.inputs[0]),
            OpCode::Constant(n) if n.rotate_left(32) == n => Some(id),
            OpCode::Broadcast(v) if self.values.func.ty(v) == Type::I32 => Some(id),
            _ => None,
        }
    }

    /// Keep lane-wise integer expressions in their original dwords until
    /// a consumer needs a particular one. This lets both projections share
    /// the arithmetic, even when the guest computed them independently.
    pub fn dword(&mut self, op: OpCode, mut inputs: Vec<usize>) -> usize {
        if self.shape != Shape::Packed(8) {
            return self.emit(op, inputs);
        }
        if inputs.iter().all(|&v| self.high_dword(v).is_some()) {
            let mut shifted = false;
            for input in &mut inputs {
                let full = self.high_dword(*input).unwrap();
                shifted |= full != *input;
                *input = full;
            }
            if shifted {
                let value = self.emit(op, inputs);
                return self.emit(
                    OpCode::Unary(Unary::Shift(ShiftImm::Ushr, Arr::D2, 32)),
                    vec![value],
                );
            }
        }
        self.emit(op, inputs)
    }

    pub fn constant(&mut self, n: u128) -> usize {
        // Packed constants describe the whole register, so a table with
        // different indices in each half can use the same allocator.
        let bits = if self.shape == Shape::Packed(8) {
            u128::from(n as u64) | (n << 64)
        } else {
            n
        };
        self.emit(OpCode::Constant(bits), vec![])
    }

    pub fn binary(&mut self, op: Binary, a: usize, b: usize) -> usize {
        self.emit(OpCode::Binary(op), vec![a, b])
    }

    pub fn shift(&mut self, op: ShiftImm, bits: u32, a: usize) -> usize {
        if bits == 0 {
            a
        } else {
            self.dword(
                OpCode::Unary(Unary::Shift(op, self.shape.integers(), bits)),
                vec![a],
            )
        }
    }
}
