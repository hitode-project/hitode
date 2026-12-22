//! Registers for the values of a strip. Values that no iteration changes move
//! out of the loop as far as registers last.

use super::{
    ADDRESS, Builder, FpReduction, Memory, OpCode, SCALAR, Shape, Step, Stream, Transfer, Unary,
    guarded,
};
use crate::encode::{
    Arr, Index, Size, VReg, VSize, ldp_v, mov, movz, stp_v, vdup, vtransfer_four_post,
};

pub(super) struct AllocatedCode {
    pub preheader: Vec<Step>,
    pub body: Vec<Step>,
    pub unroll2: Option<Vec<Step>>,
    pub epilogue: Vec<Step>,
    pub stored: Option<guarded::Stored>,
}

/// The values in `v16..=v27`.
#[derive(Clone, Copy, Default)]
struct Slots {
    owners: [Option<usize>; 12],
    /// Held for the whole loop.
    pinned: [bool; 12],
}

impl Slots {
    fn register(slot: usize) -> VReg {
        VReg::new(16 + slot as u8)
    }

    fn pin(&mut self) -> Option<VReg> {
        let slot = self.owners.iter().position(Option::is_none)?;
        self.owners[slot] = Some(usize::MAX);
        self.pinned[slot] = true;
        Some(Self::register(slot))
    }

    fn take_one(&mut self, v: usize) -> Option<VReg> {
        let slot = self.owners.iter().position(Option::is_none)?;
        self.owners[slot] = Some(v);
        Some(Self::register(slot))
    }

    fn take(&mut self, outputs: &[usize]) -> Option<Vec<VReg>> {
        let n = outputs.len();
        // Prefer consecutive slots so LD2/LD3/LD4 transfers need zero temporary moves.
        if n > 1
            && let Some(start) =
                (0..=12 - n).find(|&s| self.owners[s..s + n].iter().all(Option::is_none))
        {
            for (k, &v) in outputs.iter().enumerate() {
                self.owners[start + k] = Some(v);
            }
            return Some((start..start + n).map(Self::register).collect());
        }
        outputs.iter().map(|&v| self.take_one(v)).collect()
    }

    /// Whether the value in a slot has no use after `at`.
    fn ends(&self, slot: usize, last: &[usize], at: usize) -> bool {
        !self.pinned[slot] && self.owners[slot].is_some_and(|v| last[v] <= at)
    }

    /// A slot with one of `inputs` that has no use after `at`.
    fn last_read(&self, last: &[usize], at: usize, inputs: &[usize]) -> Option<usize> {
        (0..12).rfind(|&slot| {
            self.ends(slot, last, at) && self.owners[slot].is_some_and(|v| inputs.contains(&v))
        })
    }

    fn release(&mut self, last: &[usize], at: usize) {
        for slot in 0..12 {
            if self.ends(slot, last, at) {
                self.owners[slot] = None;
            }
        }
    }
}

impl Builder<'_> {
    pub fn allocate(&self) -> Option<AllocatedCode> {
        if let Some(copy) = self.plain_copy() {
            return Some(copy);
        }
        let max_hoist = self
            .insts
            .iter()
            .filter(|i| self.is_hoistable(&i.op) && i.outputs.len() == 1)
            .count();
        for limit in (0..=max_hoist).rev() {
            if let Some(allocated) = self.try_allocate(limit) {
                return Some(allocated);
            }
        }
        None
    }

    /// For a plain forward copy the checked pointers advance in lockstep with
    /// the IVs. Keep them in batch scratch registers across strips.
    fn plain_copy(&self) -> Option<AllocatedCode> {
        if self.shape == Shape::Packed(16)
            && let [load, store] = self.insts.as_slice()
            && let (OpCode::Load(src), OpCode::Store(dst)) = (&load.op, &store.op)
            && load.outputs == store.inputs
            && src.count.is_multiple_of(4)
            && src.stream.stride > 0
            && dst.stream.stride > 0
        {
            use crate::translate::lower::{X0, X1};
            let mut preheader = Vec::new();
            let mut body = Vec::new();
            for (stream, ptr) in [(src.stream, X0), (dst.stream, X1)] {
                preheader.push(Step::Address(
                    stream,
                    Transfer::Host(mov(Size::X, ptr, ADDRESS)),
                ));
                for i in (0..src.count).step_by(4) {
                    body.push(Step::Word(vtransfer_four_post(
                        stream.write(),
                        VReg::new(16 + i as u8),
                        ptr,
                    )));
                }
            }
            return Some(AllocatedCode {
                preheader,
                body,
                unroll2: None,
                epilogue: Vec::new(),
                stored: None,
            });
        }
        None
    }

    fn try_allocate(&self, hoist_limit: usize) -> Option<AllocatedCode> {
        let mut last = vec![0; self.next];
        for (i, inst) in self.insts.iter().enumerate() {
            for &v in inst.inputs.iter().chain(&inst.outputs) {
                last[v] = i;
            }
        }

        let mut slots = Slots::default();
        let mut locations = vec![VReg::new(0); self.next];
        let mut preheader = Vec::new();
        let mut epilogue = Vec::new();
        let acc_reg = match self.values.reduction {
            Some(red) => {
                let reg = slots.pin()?;
                self.reduce_in(red, reg, &mut preheader, &mut epilogue)?;
                Some(reg)
            }
            None => None,
        };
        let sign_mask_reg = self.hoist_sign_mask(&mut slots, &mut preheader);

        // Hoist loop-invariant constants, broadcasts, scalar invariants, and
        // `stride == 0` LD1R loads into preheader up to `hoist_limit`.
        let mut hoisted = vec![false; self.insts.len()];
        let mut hoisted_count = 0usize;
        for (i, inst) in self.insts.iter().enumerate() {
            if hoisted_count >= hoist_limit
                || !self.is_hoistable(&inst.op)
                || inst.outputs.len() != 1
            {
                continue;
            }
            if let Some(reg) = slots.pin() {
                locations[inst.outputs[0]] = reg;
                hoisted[i] = true;
                hoisted_count += 1;
                self.emit_inst(&mut preheader, inst, &locations, sign_mask_reg, acc_reg, 0);
            }
        }

        // Allocate the single-strip body.
        let mut body_slots = slots;
        let mut body = Vec::new();
        let mut stored = None::<guarded::Stored>;
        for (i, inst) in self.insts.iter().enumerate() {
            if hoisted[i] {
                continue;
            }
            let freed = body_slots.last_read(&last, i, &inst.inputs);
            body_slots.release(&last, i);
            // A blend that overwrites an input needs no copy.
            if let (OpCode::Blend, Some(slot)) = (&inst.op, freed) {
                body_slots.owners[slot] = Some(inst.outputs[0]);
                locations[inst.outputs[0]] = Slots::register(slot);
            } else {
                let regs = body_slots.take(&inst.outputs)?;
                for (&v, reg) in inst.outputs.iter().zip(regs) {
                    locations[v] = reg;
                }
            }
            let input = |n: usize| locations[inst.inputs[n]];
            match (&inst.op, &mut stored) {
                (OpCode::AnyStores { ones }, stored) => {
                    *stored = Some(guarded::Stored::new(input(0), *ones));
                }
                (OpCode::Guarded, Some(stored)) => {
                    let stream = self.values.paths.guard.as_ref().unwrap().stream;
                    let memory = Memory { stream, count: 1 };
                    stored.value = input(0);
                    self.memory(&mut stored.whole, memory, &[input(0)], 0);
                }
                (OpCode::Retain(value, bits), Some(stored)) => {
                    stored.retained.push((*value, *bits, input(0)));
                }
                (_, stored) => {
                    let code = stored
                        .as_mut()
                        .map_or(&mut body, |stored| &mut stored.steps);
                    self.emit_inst(code, inst, &locations, sign_mask_reg, acc_reg, 0);
                }
            }
        }

        // Attempt 2× strip unrolling for eligible FP vector strips without
        // increasing register pressure (must fit cleanly in remaining `v16..v27`).
        let unroll2 = if self.shape.is_float() && !self.shape.repeat() {
            self.try_allocate_unroll2(&hoisted, slots, &locations, sign_mask_reg, acc_reg)
        } else {
            None
        };

        Some(AllocatedCode {
            preheader,
            body,
            unroll2,
            epilogue,
            stored,
        })
    }

    /// Starts a reduction before the loop and ends it after, unless lanes could
    /// pass the exact integers within one strip.
    fn reduce_in(
        &self,
        red: FpReduction,
        reg: VReg,
        preheader: &mut Vec<Step>,
        epilogue: &mut Vec<Step>,
    ) -> Option<()> {
        let double = self.shape == Shape::Float64;
        let half_limit: u128 = if double { 1u128 << 52 } else { 1u128 << 23 };
        let per_strip = u128::from(self.shape.lanes()).saturating_mul(red.max_term);
        let max_strips = (half_limit / per_strip) as u64;
        if max_strips == 0 {
            return None;
        }
        preheader.push(Step::ReduceInit {
            acc: red.param,
            dst: reg,
            double,
            max_strips,
        });
        epilogue.push(Step::ReduceFinish {
            acc: red.param,
            src: reg,
            double,
        });
        Some(())
    }

    /// Keeps the sign bits for `FpNeg` and `FpAbs` in a register, if the strip
    /// has any of them and there is one left.
    fn hoist_sign_mask(&self, slots: &mut Slots, preheader: &mut Vec<Step>) -> Option<VReg> {
        let double = self.insts.iter().find_map(|inst| match inst.op {
            OpCode::Unary(Unary::FpNeg(d) | Unary::FpAbs(d)) => Some(d),
            _ => None,
        })?;
        let has_count4 = self
            .insts
            .iter()
            .any(|inst| matches!(inst.op, OpCode::Load(m) | OpCode::Store(m) if m.count == 4));
        // `v31` is untouched unless temporary LD4/ST4 uses `v28..v31`.
        let reg = if has_count4 {
            slots.pin()?
        } else {
            VReg::new(31)
        };
        let (size, arr, shift) = if double {
            (Size::X, Arr::D2, 48)
        } else {
            (Size::W, Arr::S4, 16)
        };
        preheader.push(Step::Word(movz(size, SCALAR, 0x8000, shift)));
        preheader.push(Step::Word(vdup(arr, reg, SCALAR)));
        Some(reg)
    }

    fn try_allocate_unroll2(
        &self,
        hoisted: &[bool],
        mut slots: Slots,
        base_locations: &[VReg],
        sign_mask_reg: Option<VReg>,
        acc_reg: Option<VReg>,
    ) -> Option<Vec<Step>> {
        // Only unroll straight-line FP strips (no control-flow charge/publish ops).
        let body_indices: Vec<usize> = (0..self.insts.len()).filter(|&i| !hoisted[i]).collect();
        if body_indices.is_empty()
            || body_indices.iter().any(|&i| {
                matches!(
                    self.insts[i].op,
                    OpCode::Charge(_)
                        | OpCode::ClassTest(_)
                        | OpCode::LaneStore(..)
                        | OpCode::Publish(..)
                        | OpCode::Update(..)
                        | OpCode::Debit(_)
                        | OpCode::AnyStores { .. }
                        | OpCode::Guarded
                        | OpCode::Retain(..)
                        | OpCode::RetainLast(..)
                        | OpCode::Reduce { .. }
                        | OpCode::Last(..)
                        | OpCode::ChargeLanes
                )
            })
        {
            return None;
        }

        // Build interleaved 2× schedule: each body instruction `i` runs for
        // strip 0 (`step_idx = 2*k`) and strip 1 (`step_idx = 2*k + 1`).
        // All loads, computations, and validations for BOTH strips execute
        // BEFORE any store or reduction update commits.
        let n_vals = self.next;
        let total_vals = n_vals * 2;
        let mut last = vec![0usize; total_vals];
        for (k, &orig_i) in body_indices.iter().enumerate() {
            let inst = &self.insts[orig_i];
            for copy in 0..2usize {
                let step_idx = k * 2 + copy;
                let off = copy * n_vals;
                for &v in &inst.inputs {
                    let mapped = if self
                        .insts
                        .iter()
                        .enumerate()
                        .any(|(ii, x)| hoisted[ii] && x.outputs.contains(&v))
                    {
                        v
                    } else {
                        v + off
                    };
                    last[mapped] = step_idx;
                }
                for &v in &inst.outputs {
                    last[v + off] = step_idx;
                }
            }
        }

        let mut locs0 = base_locations.to_vec();
        let mut locs1 = base_locations.to_vec();
        let mut code = Vec::new();
        let lanes = u32::from(self.shape.lanes());

        for (k, &orig_i) in body_indices.iter().enumerate() {
            let inst = &self.insts[orig_i];
            let step0 = k * 2;
            let step1 = k * 2 + 1;

            // Free values dead at or before step0.
            slots.release(&last, step0);

            // Paired contiguous `Load` -> single `LDP`!
            if let OpCode::Load(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let v0 = inst.outputs[0];
                let r0 = slots.take_one(v0)?;
                let r1 = slots.take_one(v0 + n_vals)?;
                locs0[v0] = r0;
                locs1[v0] = r1;
                code.push(self.pair_transfer(memory.stream, vsize, [r0, r1]));
                continue;
            }

            // Paired contiguous `Store` -> single `STP`!
            if let OpCode::Store(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let r0 = locs0[inst.inputs[0]];
                let r1 = locs1[inst.inputs[0]];
                code.push(self.pair_transfer(memory.stream, vsize, [r0, r1]));
                continue;
            }

            // Allocate outputs for strip 0 and emit strip 0.
            let regs0 = slots.take(&inst.outputs)?;
            for (&v, reg) in inst.outputs.iter().zip(regs0) {
                locs0[v] = reg;
            }
            self.emit_inst(&mut code, inst, &locs0, sign_mask_reg, acc_reg, 0);

            // Free values dead at or before step1.
            slots.release(&last, step1);

            // Allocate outputs for strip 1 and emit strip 1.
            let outs1: Vec<usize> = inst.outputs.iter().map(|&v| v + n_vals).collect();
            let regs1 = slots.take(&outs1)?;
            for (&v, reg) in inst.outputs.iter().zip(regs1) {
                locs1[v] = reg;
            }
            self.emit_inst(&mut code, inst, &locs1, sign_mask_reg, acc_reg, lanes);
        }

        Some(code)
    }

    fn is_hoistable(&self, op: &OpCode) -> bool {
        matches!(
            op,
            OpCode::Constant(_)
                | OpCode::Broadcast(_)
                | OpCode::Lanes(_)
                | OpCode::BroadcastExactF32(_)
                | OpCode::ScalarInvariant(_, _)
                | OpCode::ScalarConstant(_)
        ) || matches!(op, OpCode::Load(mem) if mem.stream.stride == 0 && mem.count == 1)
    }

    /// The same column of two strips in one transfer.
    fn pair_transfer(&self, s: Stream, size: VSize, [r0, r1]: [VReg; 2]) -> Step {
        let (iteration, low, high) = if s.stride > 0 {
            (0, r0, r1)
        } else {
            (2 * u32::from(self.shape.lanes()) - 1, r1, r0)
        };
        let transfer = if s.write() { stp_v } else { ldp_v };
        let word = transfer(size, Index::Offset, low, high, ADDRESS, 0);
        Step::AddressShift(s, iteration, Transfer::Host(word))
    }

    fn can_pair_memory(&self, memory: Memory) -> Option<VSize> {
        let s = memory.stream;
        if memory.count != 1 || s.stride == 0 {
            return None;
        }
        let log = s.width.trailing_zeros();
        let (work, bytes) = match self.shape {
            Shape::Float32 => (2, s.width * 4),
            Shape::Float64 => (if s.write() { 3 } else { log }, s.width * 2),
            _ => return None,
        };
        if work != log {
            return None;
        }
        match bytes {
            8 => Some(VSize::D),
            16 => Some(VSize::Q),
            _ => None,
        }
    }
}
