//! Vertices computed on the CPU, for the bounds of D3D11 draws and for the
//! places where they sample other targets.

use super::{
    ir::{
        Index, Instruction, Interpolation, Modifier, Module, Opcode, Register, ResourceDimension,
        SignatureElement, Statement, SystemValue,
        interpreter::{
            ConstantBuffers, Inputs, NoTextures, Prepared, Scratch,
            batch::{Batch, Slots, WIDTH},
        },
        passes,
    },
    wgsl::pulled::{InputStep, VertexFetch},
};
use crate::shader::analysis::Reflection;
use smallvec::SmallVec;
use std::ops::Range;

/// Statements one vertex may execute.
const FUEL: usize = 4096;

/// The statements of a vertex shader that some of its outputs depend on.
#[derive(Clone, Debug)]
pub struct Program {
    prepared: Prepared,
    batch: Option<Batch>,
    /// The register of the position, then the other ones to compute.
    outputs: Vec<u32>,
    inputs: Vec<u32>,
}

impl Program {
    /// The position alone, or every output.
    pub fn new(module: &Module, whole: bool) -> Option<Self> {
        let output = &module.signatures.output;
        let position = (output.iter()).find(|e| e.system_value == SystemValue::Position)?;
        let input = &module.signatures.input;
        let inputs: Vec<u32> = input.iter().map(|e| e.register).collect();
        // The caller does not supply the vertex index.
        let numbered = (input.iter())
            .filter(|e| e.system_value == SystemValue::VertexId)
            .fold(0, |mask, e| mask | 1 << e.register);
        let mut outputs = vec![position.register];
        for element in output.iter().filter(|_| whole) {
            if !outputs.contains(&element.register) {
                outputs.push(element.register);
            }
        }
        let sliced = passes::slice(module, &outputs);
        let prepared = Prepared::new(&sliced).ok()?.with_fuel(FUEL);
        let batch = prepared.batch(&inputs);
        let read = batch.as_ref().map_or(u32::MAX, Batch::input_mask);
        (read & numbered == 0).then_some(Self {
            batch,
            prepared,
            outputs,
            inputs,
        })
    }

    /// The place of an output register in what `place` emits.
    pub fn output(&self, register: u32) -> Option<usize> {
        self.outputs.iter().position(|&output| output == register)
    }

    /// Pass the outputs of each vertex of one instance to `emit`. `None` when
    /// an input or the execution is beyond the CPU, or `emit` gives up.
    pub fn place<'a>(
        &self,
        vertices: Range<u32>,
        instance: u32,
        fetches: &[VertexFetch],
        stream: impl Fn(u32) -> Option<&'a [u8]>,
        constants: &impl ConstantBuffers,
        mut emit: impl FnMut(&[[f32; 4]]) -> Option<()>,
    ) -> Option<()> {
        let read = (self.batch.as_ref()).map_or(u32::MAX, Batch::input_mask);
        let fetches = fetches
            .iter()
            .filter(|fetch| read & 1 << fetch.layout.register != 0)
            .map(|fetch| Some((fetch, stream(fetch.layout.stream)?)))
            .collect::<Option<SmallVec<[_; 4]>>>()?;
        let supported = std::cell::Cell::new(true);
        let input = |vertex: u32, register: u32| {
            let mut value = [0; 4];
            for (fetch, bytes) in &fetches {
                if fetch.layout.register == register {
                    let index = match fetch.layout.step {
                        InputStep::Vertex => vertex,
                        InputStep::Instance(_) => instance,
                    };
                    if fetch.read(bytes, index, &mut value).is_none() {
                        supported.set(false);
                    }
                }
            }
            value
        };
        if let Some(batch) = &self.batch {
            let mut slots = Slots::default();
            for first in vertices.clone().step_by(WIDTH) {
                let count = WIDTH.min((vertices.end - first) as usize);
                batch.run(constants, &mut slots, count, |n, register| {
                    input(first + n as u32, register)
                });
                for n in 0..count {
                    let read = |&output| batch.output(&slots, n, output).map(f32::from_bits);
                    emit(&self.outputs.iter().map(read).collect::<SmallVec<[_; 4]>>())?;
                }
                supported.get().then_some(())?;
            }
            return Some(());
        }
        let mut inputs = Inputs::default();
        let mut scratch = Scratch::default();
        for vertex in vertices {
            inputs.registers.clear();
            for &register in &self.inputs {
                inputs
                    .registers
                    .insert((Register::Input, register), input(vertex, register));
            }
            supported.get().then_some(())?;
            let output = self
                .prepared
                .run_in(&inputs, constants, &mut NoTextures, &mut scratch)
                .ok()?;
            let read = |&register: &u32| {
                let value = output.registers.get(&(Register::Output, register));
                value.copied().unwrap_or_default().map(f32::from_bits)
            };
            emit(&self.outputs.iter().map(read).collect::<SmallVec<[_; 4]>>())?;
        }
        Some(())
    }
}

/// A place where a pixel shader samples a texture: two lanes of an
/// interpolated input and an offset in texels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub slot: u32,
    pub register: u32,
    pub lanes: [u8; 2],
    pub offset: [i32; 2],
}

impl Sample {
    /// The same place in the vertex shader's `outputs`. Stages link by
    /// semantic, so either can keep a value in other registers and lanes.
    pub fn linked(self, outputs: &[SignatureElement], inputs: &[SignatureElement]) -> Option<Self> {
        let source = |lane: u8| {
            let input = (inputs.iter())
                .find(|e| e.register == self.register && e.mask & (1 << lane) != 0)?;
            let output = outputs.iter().find(|output| {
                output.semantic.eq_ignore_ascii_case(&input.semantic)
                    && output.semantic_index == input.semantic_index
            })?;
            let before = (input.mask & ((1 << lane) - 1)).count_ones();
            passes::variant::lanes(output).nth(before as usize)
        };
        let [u, v] = [source(self.lanes[0])?, source(self.lanes[1])?];
        (u.register == v.register).then_some(Self {
            register: u.register,
            lanes: [u.component as u8, v.component as u8],
            ..self
        })
    }
}

fn visit<'a>(block: &'a [Statement], f: &mut impl FnMut(&'a Instruction)) {
    for statement in block {
        match statement {
            Statement::Execute(instruction) => f(instruction),
            Statement::If {
                test,
                accept,
                reject,
            } => {
                f(test);
                visit(accept, f);
                visit(reject.as_deref().unwrap_or_default(), f);
            }
            Statement::Loop(body) => visit(body, f),
            Statement::Switch { cases, .. } => {
                cases.iter().for_each(|case| visit(&case.body, f));
            }
            Statement::Declare(_)
            | Statement::ImmediateConstants(_)
            | Statement::CustomData { .. } => {}
        }
    }
}

/// Every read of the textures that a pixel shader only samples at inputs.
pub fn samples(module: &Module, reflection: &Reflection) -> Vec<Sample> {
    let sampled = |instruction: &Instruction, slot: u32| {
        let coordinate = instruction.sources.first()?;
        let Some((Register::Input, [Index::Direct(register)])) = coordinate.register() else {
            return None;
        };
        let register = *register as u32;
        let [x, y, ..] = coordinate.components.swizzle();
        let plain = matches!(
            instruction.opcode,
            Opcode::Sample | Opcode::SampleL | Opcode::SampleB
        ) && coordinate.modifier == Modifier::None
            && matches!(
                reflection.interpolation.get(&register),
                Some(Interpolation::Linear | Interpolation::Perspective)
            )
            && (module.signatures.input.iter())
                .filter(|element| element.register == register)
                .all(|element| element.system_value == SystemValue::None);
        let [u, v, _] = instruction.resource.offset.unwrap_or_default();
        plain.then_some(Sample {
            slot,
            register,
            lanes: [x, y],
            offset: [u, v],
        })
    };
    let mut found = Vec::new();
    let mut other = Vec::new();
    let mut unknown = false;
    visit(&module.body, &mut |instruction| {
        for operand in &instruction.sources {
            match operand.register() {
                Some((Register::Resource, [Index::Direct(slot)])) => {
                    match sampled(instruction, *slot as u32) {
                        Some(sample) => found.push(sample),
                        None => other.push(*slot as u32),
                    }
                }
                Some((Register::Resource, _)) => unknown = true,
                _ => {}
            }
        }
    });
    let flat = |slot| {
        (reflection.bindings.iter()).any(|binding| {
            binding.register == Register::Resource
                && binding.slot == slot
                && matches!(
                    binding.kind,
                    super::ir::BindingKind::Typed {
                        dimension: ResourceDimension::Texture2D,
                        ..
                    }
                )
        })
    };
    found.retain(|sample| !unknown && !other.contains(&sample.slot) && flat(sample.slot));
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::ir::ValueType;

    // spec: GFX-REC-15
    #[test]
    fn a_sampled_input_follows_its_semantic_to_the_vertex_output() {
        let element = |semantic: &str, semantic_index, register, mask| SignatureElement {
            semantic: semantic.into(),
            semantic_index,
            system_value: SystemValue::None,
            value_type: ValueType::Float,
            register,
            mask,
            used_mask: mask,
            stream: 0,
            min_precision: 0,
        };
        let outputs = [
            element("COLOR", 0, 1, 0xf),
            element("TEXCOORD", 0, 2, 0b0011),
            element("TEXCOORD", 1, 2, 0b1100),
        ];
        let inputs = [
            element("texcoord", 1, 1, 0b0011),
            element("TEXCOORD", 0, 1, 0b1100),
            element("TEXCOORD", 2, 2, 0b0011),
        ];
        let linked = |register, lanes| {
            let sample = Sample {
                slot: 3,
                register,
                lanes,
                offset: [1, -2],
            };
            sample.linked(&outputs, &inputs).map(|linked| {
                assert_eq!((linked.slot, linked.offset), (3, [1, -2]));
                (linked.register, linked.lanes)
            })
        };
        assert_eq!(linked(1, [0, 1]), Some((2, [2, 3])));
        assert_eq!(linked(1, [3, 2]), Some((2, [1, 0])));
        // No output holds it, or no input declares the lane.
        assert_eq!(linked(2, [0, 1]), None);
        assert_eq!(linked(2, [0, 2]), None);
    }
}
