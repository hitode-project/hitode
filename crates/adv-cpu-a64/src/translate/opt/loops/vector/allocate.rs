//! Registers for the values of a strip. Values that no iteration changes move
//! out of the loop as far as registers last.

use super::{ADDRESS, Builder, Memory, OpCode, SCALAR, Shape, Step, Transfer, Unary, guarded};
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

impl Builder<'_> {
    pub fn allocate(&self) -> Option<AllocatedCode> {
        // For a plain forward copy the checked pointers advance in lockstep
        // with the IVs. Keep them in batch scratch registers across strips.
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

    fn try_allocate(&self, hoist_limit: usize) -> Option<AllocatedCode> {
        let mut last = vec![0; self.next];
        for (i, inst) in self.insts.iter().enumerate() {
            for &v in inst.inputs.iter().chain(&inst.outputs) {
                last[v] = i;
            }
        }

        let mut owners = [None; 12];
        let mut locations = vec![VReg::new(0); self.next];
        let mut preheader = Vec::new();
        let mut epilogue = Vec::new();
        let mut pinned = vec![false; 12];

        // Reserve dedicated register for exact-integer FP reduction accumulator.
        let acc_reg = if let Some(red) = self.values.reduction {
            let slot = owners.iter().position(Option::is_none)?;
            owners[slot] = Some(usize::MAX);
            pinned[slot] = true;
            let reg = VReg::new(16 + slot as u8);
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
            Some(reg)
        } else {
            None
        };

        // Hoist FpNeg/FpAbs sign-bit mask out of the inner loop into preheader.
        let sign_mask_double = self.insts.iter().find_map(|inst| match inst.op {
            OpCode::Unary(Unary::FpNeg(d) | Unary::FpAbs(d)) => Some(d),
            _ => None,
        });
        let has_count4 = self
            .insts
            .iter()
            .any(|inst| matches!(inst.op, OpCode::Load(m) | OpCode::Store(m) if m.count == 4));
        let sign_mask_reg = if let Some(double) = sign_mask_double {
            // `v31` is untouched unless temporary LD4/ST4 uses `v28..v31`.
            let reg = if !has_count4 {
                VReg::new(31)
            } else if let Some(slot) = owners.iter().position(Option::is_none) {
                owners[slot] = Some(usize::MAX);
                pinned[slot] = true;
                VReg::new(16 + slot as u8)
            } else {
                VReg::new(28)
            };
            if reg != VReg::new(28) {
                if double {
                    preheader.push(Step::Word(movz(Size::X, SCALAR, 0x8000, 48)));
                    preheader.push(Step::Word(vdup(Arr::D2, reg, SCALAR)));
                } else {
                    preheader.push(Step::Word(movz(Size::W, SCALAR, 0x8000, 16)));
                    preheader.push(Step::Word(vdup(Arr::S4, reg, SCALAR)));
                }
                Some(reg)
            } else {
                None
            }
        } else {
            None
        };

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
            if let Some(slot) = owners.iter().position(Option::is_none) {
                let v = inst.outputs[0];
                owners[slot] = Some(usize::MAX);
                pinned[slot] = true;
                locations[v] = VReg::new(16 + slot as u8);
                hoisted[i] = true;
                hoisted_count += 1;
                self.emit_inst(&mut preheader, inst, &locations, sign_mask_reg, acc_reg, 0);
            }
        }

        // Allocate the single-strip body.
        let mut body_owners = owners;
        let mut body = Vec::new();
        let mut stored = None::<guarded::Stored>;
        for (i, inst) in self.insts.iter().enumerate() {
            if hoisted[i] {
                continue;
            }
            let mut freed = None;
            for (slot, owner) in body_owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= i) {
                    if owner.is_some_and(|v| inst.inputs.contains(&v)) {
                        freed = Some(slot);
                    }
                    *owner = None;
                }
            }
            // A blend that overwrites an input needs no copy.
            let slots = if let (OpCode::Blend, Some(slot)) = (&inst.op, freed) {
                body_owners[slot] = Some(inst.outputs[0]);
                vec![slot]
            } else {
                Self::alloc_slots(&mut body_owners, &inst.outputs)?
            };
            for (&v, slot) in inst.outputs.iter().zip(slots) {
                locations[v] = VReg::new(16 + slot as u8);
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
            self.try_allocate_unroll2(
                &hoisted,
                &owners,
                &pinned,
                &locations,
                sign_mask_reg,
                acc_reg,
            )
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

    fn try_allocate_unroll2(
        &self,
        hoisted: &[bool],
        base_owners: &[Option<usize>; 12],
        pinned: &[bool],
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

        let mut owners = *base_owners;
        let mut locs0 = base_locations.to_vec();
        let mut locs1 = base_locations.to_vec();
        let mut code = Vec::new();
        let lanes = u32::from(self.shape.lanes());

        for (k, &orig_i) in body_indices.iter().enumerate() {
            let inst = &self.insts[orig_i];
            let step0 = k * 2;
            let step1 = k * 2 + 1;

            // Free values dead at or before step0.
            for (slot, owner) in owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= step0) {
                    *owner = None;
                }
            }

            // Paired contiguous `Load` -> single `LDP`!
            if let OpCode::Load(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let v0 = inst.outputs[0];
                let v1 = v0 + n_vals;
                let s0 = owners.iter().position(Option::is_none)?;
                owners[s0] = Some(v0);
                let s1 = owners.iter().position(Option::is_none)?;
                owners[s1] = Some(v1);
                let r0 = VReg::new(16 + s0 as u8);
                let r1 = VReg::new(16 + s1 as u8);
                locs0[v0] = r0;
                locs1[v0] = r1;
                let s = memory.stream;
                if s.stride > 0 {
                    code.push(Step::AddressShift(
                        s,
                        0,
                        Transfer::Host(ldp_v(vsize, Index::Offset, r0, r1, ADDRESS, 0)),
                    ));
                } else {
                    code.push(Step::AddressShift(
                        s,
                        2 * lanes - 1,
                        Transfer::Host(ldp_v(vsize, Index::Offset, r1, r0, ADDRESS, 0)),
                    ));
                }
                continue;
            }

            // Paired contiguous `Store` -> single `STP`!
            if let OpCode::Store(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let r0 = locs0[inst.inputs[0]];
                let r1 = locs1[inst.inputs[0]];
                let s = memory.stream;
                if s.stride > 0 {
                    code.push(Step::AddressShift(
                        s,
                        0,
                        Transfer::Host(stp_v(vsize, Index::Offset, r0, r1, ADDRESS, 0)),
                    ));
                } else {
                    code.push(Step::AddressShift(
                        s,
                        2 * lanes - 1,
                        Transfer::Host(stp_v(vsize, Index::Offset, r1, r0, ADDRESS, 0)),
                    ));
                }
                continue;
            }

            // Allocate outputs for strip 0 and emit strip 0.
            let outs0: Vec<usize> = inst.outputs.clone();
            let slots0 = Self::alloc_slots(&mut owners, &outs0)?;
            for (&v, slot) in outs0.iter().zip(slots0) {
                locs0[v] = VReg::new(16 + slot as u8);
            }
            self.emit_inst(&mut code, inst, &locs0, sign_mask_reg, acc_reg, 0);

            // Free values dead at or before step1.
            for (slot, owner) in owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= step1) {
                    *owner = None;
                }
            }

            // Allocate outputs for strip 1 and emit strip 1.
            let outs1: Vec<usize> = inst.outputs.iter().map(|&v| v + n_vals).collect();
            let slots1 = Self::alloc_slots(&mut owners, &outs1)?;
            for (&v, slot) in inst.outputs.iter().zip(slots1) {
                locs1[v] = VReg::new(16 + slot as u8);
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

    fn alloc_slots(owners: &mut [Option<usize>; 12], outputs: &[usize]) -> Option<Vec<usize>> {
        if outputs.len() > 1 {
            // Prefer consecutive slots so LD2/LD3/LD4 transfers need zero temporary moves.
            let n = outputs.len();
            if let Some(start) =
                (0..=12 - n).find(|&s| owners[s..s + n].iter().all(Option::is_none))
            {
                let mut slots = Vec::with_capacity(n);
                for (k, &v) in outputs.iter().enumerate() {
                    owners[start + k] = Some(v);
                    slots.push(start + k);
                }
                return Some(slots);
            }
        }
        let mut slots = Vec::with_capacity(outputs.len());
        for &v in outputs {
            let slot = owners.iter().position(Option::is_none)?;
            owners[slot] = Some(v);
            slots.push(slot);
        }
        Some(slots)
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
