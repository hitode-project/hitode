//! Straight-line programs over several invocations at once. Results match the
//! scalar interpreter bit for bit; it runs every program that does not fit.

use super::alu::{evaluate, flush, modify, saturate};
use super::*;

/// Invocations computed together.
pub const WIDTH: usize = 16;

/// The constant buffer that names the program's own table; no real one does.
const IMMEDIATE: u32 = u32::MAX;

/// The constant buffers a program reads, with its own table.
struct Tables<'a, C> {
    constants: &'a C,
    immediate: &'a [Vector],
}

impl<C: ConstantBuffers> ConstantBuffers for Tables<'_, C> {
    fn row(&self, slot: u32, row: u32) -> Vector {
        if slot == IMMEDIATE {
            self.immediate
                .get(row as usize)
                .copied()
                .unwrap_or_default()
        } else {
            self.constants.row(slot, row)
        }
    }
}

type Lane = [u32; WIDTH];
type Slot = [Lane; 4];

/// Register storage of one run, kept across runs.
pub type Slots = Vec<Slot>;

#[derive(Clone, Copy, Debug)]
enum Source {
    Slot(usize),
    Row(u32, u32),
    /// A row each invocation picks: a byte address moved by 16 times one
    /// component of a slot.
    Relative {
        buffer: u32,
        base: u64,
        index: usize,
        component: u8,
    },
    Immediate(Vector),
}

impl Source {
    /// Row `at` of `buffer`, where one step of `at` is `unit` bytes.
    fn row(
        buffer: u32,
        at: &Index,
        unit: u64,
        slot_of: &mut impl FnMut(&OperandValue) -> Option<usize>,
    ) -> Option<Self> {
        Some(match at {
            Index::Direct(at) => Self::Row(buffer, (at * unit / 16) as u32),
            Index::Relative { base, register } => Self::Relative {
                buffer,
                base: base * unit,
                index: slot_of(&register.value).filter(|_| register.modifier == Modifier::None)?,
                component: register.components.swizzle()[0],
            },
        })
    }
}

#[derive(Clone, Debug)]
struct Read {
    source: Source,
    swizzle: [u8; 4],
    modifier: Modifier,
    ty: ValueType,
    /// Flush the value, which keeps its sign, before the modifier.
    flush: bool,
}

#[derive(Clone, Debug)]
struct Write {
    /// `None` discards the value.
    slot: Option<usize>,
    mask: u8,
    flush: bool,
    saturate: bool,
}

#[derive(Clone, Debug)]
struct Step {
    /// Kept whole for [`evaluate`].
    operation: Instruction,
    reads: SmallVec<[Read; 3]>,
    writes: SmallVec<[Write; 1]>,
}

/// A prepared program without branches, resources or relative registers; it can
/// address constant rows relatively.
#[derive(Clone, Debug)]
pub struct Batch {
    immediate: Vec<Vector>,
    steps: Vec<Step>,
    slots: usize,
    inputs: Vec<(u32, usize)>,
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    input_mask: u32,
    input_slots_mask: u64,
    outputs: Vec<(u32, usize)>,
}

impl Prepared {
    /// This program for [`WIDTH`] invocations at a time, when it is straight
    /// and reads no input outside `inputs`.
    pub fn batch(&self, inputs: &[u32]) -> Option<Batch> {
        // Only allocate storage for registers the slice actually touches.
        // In particular, placement can drop most of a shader's inputs.
        let mut slots = HashMap::new();
        let (mut reads, mut writes, mut steps) = (Vec::new(), Vec::new(), Vec::new());
        let mut immediate = Vec::new();
        let mut slot = |register: Register, index: u32| {
            let next = slots.len();
            *slots.entry((register, index)).or_insert_with(|| {
                match register {
                    Register::Input => reads.push((index, next)),
                    Register::Output => writes.push((index, next)),
                    _ => {}
                }
                next
            })
        };
        let entry = &self.module.body[..self.entry];
        if entry.len() > self.fuel {
            return None;
        }
        for (n, statement) in entry.iter().enumerate() {
            match statement {
                Statement::Declare(_) | Statement::CustomData { .. } => {}
                Statement::ImmediateConstants(table)
                    if steps.is_empty() && immediate.is_empty() =>
                {
                    immediate.clone_from(table);
                }
                Statement::Execute(op) if op.opcode == Opcode::Nop => {}
                Statement::Execute(op) if op.opcode == Opcode::Ret && n + 1 == entry.len() => {}
                Statement::Execute(op) => {
                    steps.push(Batch::step(
                        op,
                        self.module.model.flushes_denormals(),
                        self.temporary_count,
                        inputs,
                        &mut slot,
                    )?);
                }
                _ => return None,
            }
        }
        let input_mask = reads
            .iter()
            .fold(0, |mask, &(n, _)| mask | 1u32.checked_shl(n).unwrap_or(0));
        let input_slots_mask =
            reads.iter().fold(
                0u64,
                |mask, &(_, s)| {
                    if s < 64 { mask | (1u64 << s) } else { mask }
                },
            );
        Some(Batch {
            immediate,
            steps,
            slots: slots.len(),
            inputs: reads,
            input_mask,
            input_slots_mask,
            outputs: writes,
        })
    }
}

impl Batch {
    fn step(
        op: &Instruction,
        flushes: bool,
        temps: u32,
        inputs: &[u32],
        slot_of: &mut impl FnMut(Register, u32) -> usize,
    ) -> Option<Step> {
        let (dst_types, src_types) = op.opcode.types();
        if src_types.contains(&ValueType::Binding) || dst_types.contains(&ValueType::Binding) {
            return None;
        }
        let mut read_slot = |value: &OperandValue| {
            let OperandValue::Register { register, indices } = value else {
                return None;
            };
            let [index] = indices.as_slice() else {
                return None;
            };
            let index = index.direct()?;
            match register {
                Register::Temp if index < temps => Some(slot_of(*register, index)),
                Register::Input if inputs.contains(&index) => Some(slot_of(*register, index)),
                _ => None,
            }
        };
        let reads = op
            .sources
            .iter()
            .zip(src_types)
            .map(|(operand, &ty)| {
                let source = match &operand.value {
                    OperandValue::Immediate(value) => Source::Immediate(*value),
                    OperandValue::Constant { slot, byte_offset } => {
                        Source::row(slot.direct()?, byte_offset, 1, &mut read_slot)?
                    }
                    OperandValue::Register {
                        register: Register::ImmediateConstantBuffer,
                        indices,
                    } => {
                        let [index] = indices.as_slice() else {
                            return None;
                        };
                        Source::row(IMMEDIATE, index, 16, &mut read_slot)?
                    }
                    value @ OperandValue::Register { .. } => Source::Slot(read_slot(value)?),
                    OperandValue::Immediate64(_) => return None,
                };
                let integer = matches!(ty, ValueType::Int | ValueType::Uint);
                Some(Read {
                    source,
                    swizzle: operand.components.swizzle(),
                    modifier: operand.modifier,
                    ty,
                    flush: (flushes && operand.modifier != Modifier::None && !integer)
                        || (op.flush_inputs && ty == ValueType::Float),
                })
            })
            .collect::<Option<SmallVec<_>>>()?;
        let writes = op
            .destinations
            .iter()
            .zip(dst_types)
            .zip(0..)
            .map(|((operand, ty), index)| {
                let (register, indices) = operand.register()?;
                let slot = match (register, indices) {
                    (Register::Null, _) => None,
                    (Register::Temp, [n]) if n.direct()? < temps => {
                        Some(slot_of(register, n.direct()?))
                    }
                    (Register::Output, [n]) => Some(slot_of(register, n.direct()?)),
                    _ => return None,
                };
                Some(Write {
                    slot,
                    mask: operand.components.mask(),
                    flush: op.flush_outputs && *ty == ValueType::Float,
                    saturate: op.saturate && index == 0,
                })
            })
            .collect::<Option<SmallVec<[Write; 1]>>>()?;
        // What the scalar evaluator refuses, this refuses too.
        let probe: SmallVec<[Vector; 6]> = reads.iter().map(|_| [0; 4]).collect();
        if writes.len() > 2 || evaluate(op, &probe).is_err() {
            return None;
        }
        Some(Step {
            operation: op.clone(),
            reads,
            writes,
        })
    }

    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(crate) fn input_mask(&self) -> u32 {
        self.input_mask
    }

    /// Run every invocation, reading `input(invocation, register)`.
    pub fn run(
        &self,
        constants: &impl ConstantBuffers,
        slots: &mut Slots,
        count: usize,
        input: impl Fn(usize, u32) -> Vector,
    ) {
        assert!(count <= WIDTH);
        if count == 0 {
            return;
        }
        if slots.len() < self.slots {
            slots.resize(self.slots, [[0; WIDTH]; 4]);
        }
        for (s, slot) in slots[..self.slots].iter_mut().enumerate() {
            if s < 64 && (self.input_slots_mask & (1u64 << s)) != 0 {
                continue;
            }
            for lane in slot.iter_mut() {
                lane[..count].fill(0);
            }
        }
        for &(register, index) in &self.inputs {
            let slot = &mut slots[index];
            for n in 0..count {
                let value = input(n, register);
                for (lane, value) in slot.iter_mut().zip(value) {
                    lane[n] = value;
                }
            }
        }
        let tables = Tables {
            constants,
            immediate: &self.immediate,
        };
        for step in &self.steps {
            step.run(&tables, slots, count);
        }
    }

    /// An output of one invocation; an unwritten one reads as zero.
    pub fn output(&self, slots: &Slots, invocation: usize, register: u32) -> Vector {
        self.output_slot(slots, register)
            .map_or([0; 4], |slot| slot.map(|lane| lane[invocation]))
    }

    pub(crate) fn output_slot<'a>(&self, slots: &'a Slots, register: u32) -> Option<&'a Slot> {
        self.outputs
            .iter()
            .find(|&&(n, _)| n == register)
            .map(|&(_, at)| &slots[at])
    }
}

impl Step {
    fn run(&self, constants: &impl ConstantBuffers, slots: &mut Slots, count: usize) {
        use Opcode::*;
        if let [write] = self.writes.as_slice()
            && matches!(
                self.operation.opcode,
                Mov | Movc | Add | Mul | Mad | Dp2 | Dp3 | Dp4 | Rcp | Rsq | Min | Max
            )
        {
            let Some(dst_slot) = write.slot else {
                return;
            };
            let mask = write.mask;
            if mask == 0 {
                return;
            }
            match self.operation.opcode {
                Dp2 | Dp3 | Dp4 => {
                    let terms = match self.operation.opcode {
                        Dp2 => 2,
                        Dp3 => 3,
                        _ => 4,
                    };
                    let mut out = [0u32; WIDTH];
                    if let (Source::Slot(src_slot), false, Modifier::None, Some(b)) = (
                        self.reads[0].source,
                        self.reads[0].flush,
                        self.reads[0].modifier,
                        self.reads[1].uniform_vector(constants),
                    ) {
                        let swz = self.reads[0].swizzle;
                        let s = &slots[src_slot];
                        let a0 = &s[swz[0] as usize][..count];
                        let a1 = &s[swz[1] as usize][..count];
                        let b0 = f32::from_bits(b[0]);
                        let b1 = f32::from_bits(b[1]);
                        match terms {
                            2 => {
                                for ((dst, &x0), &x1) in out[..count].iter_mut().zip(a0).zip(a1) {
                                    let rest = f32::from_bits(x1) * b1;
                                    *dst = (f32::from_bits(x0) * b0 + rest).to_bits();
                                }
                            }
                            3 => {
                                let a2 = &s[swz[2] as usize][..count];
                                let b2 = f32::from_bits(b[2]);
                                for (((dst, &x0), &x1), &x2) in
                                    out[..count].iter_mut().zip(a0).zip(a1).zip(a2)
                                {
                                    let rest = f32::from_bits(x1) * b1 + f32::from_bits(x2) * b2;
                                    *dst = (f32::from_bits(x0) * b0 + rest).to_bits();
                                }
                            }
                            _ => {
                                let a2 = &s[swz[2] as usize][..count];
                                let a3 = &s[swz[3] as usize][..count];
                                let b2 = f32::from_bits(b[2]);
                                let b3 = f32::from_bits(b[3]);
                                for ((((dst, &x0), &x1), &x2), &x3) in
                                    out[..count].iter_mut().zip(a0).zip(a1).zip(a2).zip(a3)
                                {
                                    let rest = (f32::from_bits(x1) * b1 + f32::from_bits(x2) * b2)
                                        + f32::from_bits(x3) * b3;
                                    *dst = (f32::from_bits(x0) * b0 + rest).to_bits();
                                }
                            }
                        }
                    } else {
                        let mut sa = [[0u32; WIDTH]; 4];
                        let mut sb = [[0u32; WIDTH]; 4];
                        let [sa0, sa1, sa2, sa3] = &mut sa;
                        let [sb0, sb1, sb2, sb3] = &mut sb;
                        let a0 = self.reads[0].slice(constants, slots, 0, count, sa0);
                        let a1 = self.reads[0].slice(constants, slots, 1, count, sa1);
                        let b0 = self.reads[1].slice(constants, slots, 0, count, sb0);
                        let b1 = self.reads[1].slice(constants, slots, 1, count, sb1);
                        for ((dst, &x1), &y1) in out[..count].iter_mut().zip(a1).zip(b1) {
                            *dst = (f32::from_bits(x1) * f32::from_bits(y1)).to_bits();
                        }
                        if terms >= 3 {
                            let a2 = self.reads[0].slice(constants, slots, 2, count, sa2);
                            let b2 = self.reads[1].slice(constants, slots, 2, count, sb2);
                            for ((dst, &x2), &y2) in out[..count].iter_mut().zip(a2).zip(b2) {
                                *dst = (f32::from_bits(*dst)
                                    + f32::from_bits(x2) * f32::from_bits(y2))
                                .to_bits();
                            }
                        }
                        if terms == 4 {
                            let a3 = self.reads[0].slice(constants, slots, 3, count, sa3);
                            let b3 = self.reads[1].slice(constants, slots, 3, count, sb3);
                            for ((dst, &x3), &y3) in out[..count].iter_mut().zip(a3).zip(b3) {
                                *dst = (f32::from_bits(*dst)
                                    + f32::from_bits(x3) * f32::from_bits(y3))
                                .to_bits();
                            }
                        }
                        for ((dst, &x0), &y0) in out[..count].iter_mut().zip(a0).zip(b0) {
                            *dst = (f32::from_bits(x0) * f32::from_bits(y0) + f32::from_bits(*dst))
                                .to_bits();
                        }
                    }
                    write.finish_slice(&mut out[..count]);
                    for (k, lane) in slots[dst_slot].iter_mut().enumerate() {
                        if mask & (1 << k) != 0 {
                            lane[..count].copy_from_slice(&out[..count]);
                        }
                    }
                }
                op => {
                    let mut out_lanes = [[0u32; WIDTH]; 4];
                    let mut s0 = [0u32; WIDTH];
                    let mut s1 = [0u32; WIDTH];
                    let mut s2 = [0u32; WIDTH];
                    for (k, out) in out_lanes.iter_mut().enumerate() {
                        if mask & (1 << k) == 0 {
                            continue;
                        }
                        let dst = &mut out[..count];
                        let a = self.reads[0].slice(constants, slots, k, count, &mut s0);
                        match op {
                            Mov => dst.copy_from_slice(a),
                            Movc => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                let c = self.reads[2].slice(constants, slots, k, count, &mut s2);
                                for (((d, &x), &y), &z) in dst.iter_mut().zip(a).zip(b).zip(c) {
                                    *d = if x == 0 { z } else { y };
                                }
                            }
                            Add => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                for ((d, &x), &y) in dst.iter_mut().zip(a).zip(b) {
                                    *d = (f32::from_bits(x) + f32::from_bits(y)).to_bits();
                                }
                            }
                            Mul => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                for ((d, &x), &y) in dst.iter_mut().zip(a).zip(b) {
                                    *d = (f32::from_bits(x) * f32::from_bits(y)).to_bits();
                                }
                            }
                            Mad => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                let c = self.reads[2].slice(constants, slots, k, count, &mut s2);
                                for (((d, &x), &y), &z) in dst.iter_mut().zip(a).zip(b).zip(c) {
                                    *d = (f32::from_bits(x) * f32::from_bits(y)
                                        + f32::from_bits(z))
                                    .to_bits();
                                }
                            }
                            Rcp => {
                                for (d, &x) in dst.iter_mut().zip(a) {
                                    *d = (1.0 / f32::from_bits(x)).to_bits();
                                }
                            }
                            Rsq => {
                                for (d, &x) in dst.iter_mut().zip(a) {
                                    *d = (1.0 / f32::from_bits(x).sqrt()).to_bits();
                                }
                            }
                            Min => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                for ((d, &x), &y) in dst.iter_mut().zip(a).zip(b) {
                                    *d = f32::from_bits(x).min(f32::from_bits(y)).to_bits();
                                }
                            }
                            Max => {
                                let b = self.reads[1].slice(constants, slots, k, count, &mut s1);
                                for ((d, &x), &y) in dst.iter_mut().zip(a).zip(b) {
                                    *d = f32::from_bits(x).max(f32::from_bits(y)).to_bits();
                                }
                            }
                            _ => unreachable!(),
                        }
                        write.finish_slice(dst);
                    }
                    for (k, out) in out_lanes.iter().enumerate() {
                        if mask & (1 << k) != 0 {
                            slots[dst_slot][k][..count].copy_from_slice(&out[..count]);
                        }
                    }
                }
            }
            return;
        }
        let zero = [[0; WIDTH]; 4];
        let mut fixed_args = [zero; 3];
        let mut extra_args: SmallVec<[Slot; 6]> = SmallVec::new();
        let arguments: &[Slot] = if self.reads.len() <= 3 {
            for (dst, read) in fixed_args.iter_mut().zip(&self.reads) {
                *dst = read.load(constants, slots, count);
            }
            &fixed_args[..self.reads.len()]
        } else {
            for read in &self.reads {
                extra_args.push(read.load(constants, slots, count));
            }
            &extra_args
        };
        let mut results = [zero; 2];
        for n in 0..count {
            let scalar: SmallVec<[Vector; 6]> =
                arguments.iter().map(|v| v.map(|lane| lane[n])).collect();
            let values = evaluate(&self.operation, &scalar).expect("the opcode was accepted");
            for (result, value) in results.iter_mut().zip(values) {
                for (lane, value) in result.iter_mut().zip(value) {
                    lane[n] = value;
                }
            }
        }
        for (write, result) in self.writes.iter().zip(&mut results) {
            let Some(slot) = write.slot else {
                continue;
            };
            for (k, lane) in result.iter_mut().enumerate() {
                if write.mask & 1 << k == 0 {
                    continue;
                }
                write.finish_slice(&mut lane[..count]);
                slots[slot][k][..count].copy_from_slice(&lane[..count]);
            }
        }
    }
}

impl Write {
    #[inline(always)]
    fn finish_slice(&self, slice: &mut [u32]) {
        if self.flush {
            for v in slice.iter_mut() {
                *v = flush(*v);
            }
        }
        if self.saturate {
            for v in slice.iter_mut() {
                *v = saturate(*v);
            }
        }
    }
}

impl Read {
    #[inline(always)]
    fn uniform_vector(&self, constants: &impl ConstantBuffers) -> Option<Vector> {
        let raw = match self.source {
            Source::Slot(_) | Source::Relative { .. } => return None,
            Source::Row(slot, row) => constants.row(slot, row),
            Source::Immediate(raw) => raw,
        };
        Some(self.swizzle.map(|k| {
            let mut v = raw[k as usize];
            if self.flush {
                v = flush(v);
            }
            if self.modifier != Modifier::None {
                v = modify(v, self.modifier, self.ty, false);
            }
            v
        }))
    }

    #[inline(always)]
    fn slice<'a>(
        &self,
        constants: &impl ConstantBuffers,
        slots: &'a Slots,
        k: usize,
        count: usize,
        scratch: &'a mut Lane,
    ) -> &'a [u32] {
        let component = self.swizzle[k] as usize;
        if let Source::Slot(slot) = self.source
            && !self.flush
            && self.modifier == Modifier::None
        {
            return &slots[slot][component][..count];
        }
        let dst = &mut scratch[..count];
        match self.source {
            Source::Slot(slot) => {
                dst.copy_from_slice(&slots[slot][component][..count]);
                if self.flush {
                    for v in dst.iter_mut() {
                        *v = flush(*v);
                    }
                }
                if self.modifier != Modifier::None {
                    for v in dst.iter_mut() {
                        *v = modify(*v, self.modifier, self.ty, false);
                    }
                }
            }
            Source::Relative {
                buffer,
                base,
                index,
                component: from,
            } => {
                let indices = &slots[index][from as usize][..count];
                for (v, &index) in dst.iter_mut().zip(indices) {
                    let address = base.wrapping_add_signed(i64::from(index as i32) * 16);
                    *v = constants.row(buffer, (address / 16) as u32)[component];
                    if self.flush {
                        *v = flush(*v);
                    }
                    if self.modifier != Modifier::None {
                        *v = modify(*v, self.modifier, self.ty, false);
                    }
                }
            }
            Source::Row(slot, row) => {
                let mut v = constants.row(slot, row)[component];
                if self.flush {
                    v = flush(v);
                }
                if self.modifier != Modifier::None {
                    v = modify(v, self.modifier, self.ty, false);
                }
                dst.fill(v);
            }
            Source::Immediate(value) => {
                let mut v = value[component];
                if self.flush {
                    v = flush(v);
                }
                if self.modifier != Modifier::None {
                    v = modify(v, self.modifier, self.ty, false);
                }
                dst.fill(v);
            }
        }
        dst
    }

    #[inline]
    fn load(&self, constants: &impl ConstantBuffers, slots: &Slots, count: usize) -> Slot {
        if let Some(vector) = self.uniform_vector(constants) {
            return vector.map(|v| [v; WIDTH]);
        }
        std::array::from_fn(|k| {
            let mut scratch = [0; WIDTH];
            let mut lane = [0; WIDTH];
            lane[..count].copy_from_slice(self.slice(constants, slots, k, count, &mut scratch));
            lane
        })
    }
}
