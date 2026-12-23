//! Straight-line programs over several invocations at once. Results match the
//! scalar interpreter bit for bit; it runs every program that does not fit.

use super::alu::{evaluate, flush, modify, saturate};
use super::*;

/// Invocations computed together.
pub const WIDTH: usize = 16;

type Lane = [u32; WIDTH];
type Slot = [Lane; 4];

/// Register storage of one run, kept across runs.
pub type Slots = Vec<Slot>;

#[derive(Clone, Copy, Debug)]
enum Source {
    Slot(usize),
    Row(u32, u32),
    Immediate(Vector),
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

/// A prepared program without branches, resources or relative registers.
#[derive(Clone, Debug)]
pub struct Batch {
    steps: Vec<Step>,
    slots: usize,
    inputs: Vec<(u32, usize)>,
    input_mask: u32,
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
                Statement::Declare(_)
                | Statement::ImmediateConstants(_)
                | Statement::CustomData { .. } => {}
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
        Some(Batch {
            steps,
            slots: slots.len(),
            inputs: reads,
            input_mask,
            outputs: writes,
        })
    }
}

/// `f` for every invocation of up to three lanes.
fn each(a: &Lane, b: &Lane, c: &Lane, f: impl Fn(u32, u32, u32) -> u32) -> Lane {
    std::array::from_fn(|n| f(a[n], b[n], c[n]))
}

fn float(a: &Lane, b: &Lane, c: &Lane, f: impl Fn(f32, f32, f32) -> f32) -> Lane {
    each(a, b, c, |a, b, c| {
        f(f32::from_bits(a), f32::from_bits(b), f32::from_bits(c)).to_bits()
    })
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
        let reads = op
            .sources
            .iter()
            .zip(src_types)
            .map(|(operand, &ty)| {
                let source = match &operand.value {
                    OperandValue::Immediate(value) => Source::Immediate(*value),
                    OperandValue::Constant { slot, byte_offset } => {
                        Source::Row(slot.direct()?, byte_offset.direct()? / 16)
                    }
                    OperandValue::Register { register, indices } => {
                        let [index] = indices.as_slice() else {
                            return None;
                        };
                        let index = index.direct()?;
                        Source::Slot(match register {
                            Register::Temp if index < temps => slot_of(*register, index),
                            Register::Input if inputs.contains(&index) => slot_of(*register, index),
                            _ => return None,
                        })
                    }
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
        slots.clear();
        slots.resize(self.slots, [[0; WIDTH]; 4]);
        for &(register, index) in &self.inputs {
            let slot = &mut slots[index];
            for n in 0..count {
                let value = input(n, register);
                for (lane, value) in slot.iter_mut().zip(value) {
                    lane[n] = value;
                }
            }
        }
        for step in &self.steps {
            step.run(constants, slots);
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
    fn run(&self, constants: &impl ConstantBuffers, slots: &mut Slots) {
        use Opcode::*;
        // Scalar writes only need the selected swizzle of each source. Read
        // them all before writing, since the destination can alias an input.
        if let [write] = self.writes.as_slice()
            && let Some(slot) = write.slot
            && write.mask.is_power_of_two()
            && matches!(self.operation.opcode, Mov | Add | Mul | Mad)
        {
            let k = write.mask.trailing_zeros() as usize;
            let lane = |i: usize| self.reads[i].lane(constants, slots, k);
            let a = lane(0);
            let result = match self.operation.opcode {
                Mov => a,
                Add => float(&a, &lane(1), &a, |x, y, _| x + y),
                Mul => float(&a, &lane(1), &a, |x, y, _| x * y),
                Mad => float(&a, &lane(1), &lane(2), |x, y, z| x * y + z),
                _ => unreachable!(),
            };
            slots[slot][k] = write.finish(result);
            return;
        }
        let mut arguments: SmallVec<[Slot; 3]> = SmallVec::new();
        for read in &self.reads {
            arguments.push(read.load(constants, slots));
        }
        let zero = [[0; WIDTH]; 4];
        let argument = |n: usize| arguments.get(n).unwrap_or(&zero);
        let (a, b, c) = (argument(0), argument(1), argument(2));
        let floats = |f: fn(f32, f32, f32) -> f32| -> Slot {
            std::array::from_fn(|k| float(&a[k], &b[k], &c[k], f))
        };
        let mut results = [zero; 2];
        results[0] = match self.operation.opcode {
            Mov => *a,
            Movc => std::array::from_fn(|k| {
                each(&a[k], &b[k], &c[k], |a, b, c| if a == 0 { c } else { b })
            }),
            Add => std::array::from_fn(|k| float(&a[k], &b[k], &c[k], |x, y, _| x + y)),
            Mul => std::array::from_fn(|k| float(&a[k], &b[k], &c[k], |x, y, _| x * y)),
            Mad => std::array::from_fn(|k| float(&a[k], &b[k], &c[k], |x, y, z| x * y + z)),
            Dp2 | Dp3 | Dp4 => {
                let count = match self.operation.opcode {
                    Dp2 => 2,
                    Dp3 => 3,
                    _ => 4,
                };
                // The scalar sum adds the first product last.
                let mut rest = float(&a[1], &b[1], &b[1], |x, y, _| x * y);
                for k in 2..count {
                    rest = float(&a[k], &b[k], &rest, |x, y, sum| sum + x * y);
                }
                [float(&a[0], &b[0], &rest, |x, y, sum| x * y + sum); 4]
            }
            Rcp => floats(|x, _, _| 1.0 / x),
            Rsq => floats(|x, _, _| 1.0 / x.sqrt()),
            Min => floats(|x, y, _| x.min(y)),
            Max => floats(|x, y, _| x.max(y)),
            _ => {
                for n in 0..WIDTH {
                    let scalar: SmallVec<[Vector; 6]> =
                        arguments.iter().map(|v| v.map(|lane| lane[n])).collect();
                    let values =
                        evaluate(&self.operation, &scalar).expect("the opcode was accepted");
                    for (result, value) in results.iter_mut().zip(values) {
                        for (lane, value) in result.iter_mut().zip(value) {
                            lane[n] = value;
                        }
                    }
                }
                results[0]
            }
        };
        for (write, result) in self.writes.iter().zip(&mut results) {
            let Some(slot) = write.slot else {
                continue;
            };
            for (k, lane) in result.iter_mut().enumerate() {
                if write.mask & 1 << k == 0 {
                    continue;
                }
                slots[slot][k] = write.finish(*lane);
            }
        }
    }
}

impl Write {
    fn finish(&self, mut lane: Lane) -> Lane {
        if self.flush {
            lane = lane.map(flush);
        }
        if self.saturate {
            lane = lane.map(saturate);
        }
        lane
    }
}

impl Read {
    fn lane(&self, constants: &impl ConstantBuffers, slots: &Slots, k: usize) -> Lane {
        let component = self.swizzle[k] as usize;
        let mut lane = match self.source {
            Source::Slot(slot) => slots[slot][component],
            Source::Row(slot, row) => [constants.row(slot, row)[component]; WIDTH],
            Source::Immediate(value) => [value[component]; WIDTH],
        };
        if self.flush {
            lane = lane.map(flush);
        }
        if self.modifier != Modifier::None {
            lane = lane.map(|v| modify(v, self.modifier, self.ty, false));
        }
        lane
    }

    fn load(&self, constants: &impl ConstantBuffers, slots: &Slots) -> Slot {
        let vector = match self.source {
            Source::Slot(_) => return std::array::from_fn(|k| self.lane(constants, slots, k)),
            Source::Row(slot, row) => constants.row(slot, row),
            Source::Immediate(value) => value,
        };
        self.swizzle.map(|k| {
            let value = vector[k as usize];
            let value = if self.flush { flush(value) } else { value };
            [modify(value, self.modifier, self.ty, false); WIDTH]
        })
    }
}
