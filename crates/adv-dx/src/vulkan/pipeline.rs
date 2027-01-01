use super::*;
use adv_device::gpu::{Dispatch, ModernShader, ShaderStage};
use adv_gpu::{Rect, pipeline as p};
use naga::{AddressSpace as Space, ResourceBinding, TypeInner};
use std::hash::{Hash, Hasher};
use xxhash_rust::xxh3::xxh3_64;

fn key(value: impl Hash) -> u64 {
    let mut h = rustc_hash::FxHasher::default();
    value.hash(&mut h);
    h.finish()
}

pub(super) const PUSH: u32 = u32::MAX;
pub(super) const STREAM: u32 = 0x8000_0000;
pub(super) struct Shader {
    hash: u64,
    module: naga::Module,
    variants: Map<u64, Arc<ModernShader>>,
}
pub(super) enum Pipeline {
    Graphics(Graphics),
    Compute(Dispatch),
}
pub(super) struct Graphics {
    pub state_ids: [u64; 4],
    pub vertex: Arc<ModernShader>,
    pub inverted: Option<Arc<ModernShader>>,
    pub fragment: Option<Arc<ModernShader>>,
    pub primitive: p::Primitive,
    pub blend: Vec<(Option<(p::BlendComponent, p::BlendComponent)>, u8)>,
    pub viewport: Option<[f32; 6]>,
    pub scissor: Option<Rect>,
    pub depth: (p::Compare, bool),
}
pub(super) struct Set {
    pool: u64,
    pub bindings: std::collections::BTreeMap<(u32, u32), Descriptor>,
}
#[derive(Clone, Copy)]
pub(super) enum Descriptor {
    Image {
        view: u64,
        sampler: u64,
        storage: bool,
    },
    Buffer {
        buffer: u64,
        offset: u64,
        size: u64,
        dynamic: bool,
    },
}
pub(super) fn compare(n: u32) -> p::Compare {
    use p::Compare::*;
    match n {
        0 => Never,
        1 => Less,
        2 => Equal,
        3 => LessEqual,
        4 => Greater,
        5 => NotEqual,
        6 => GreaterEqual,
        _ => Always,
    }
}
fn factor(n: u32) -> Vk<p::Factor> {
    use p::Factor::*;
    Ok(match n {
        0 => Zero,
        1 => One,
        2 => Src,
        3 => OneMinusSrc,
        4 => Dst,
        5 => OneMinusDst,
        6 => SrcAlpha,
        7 => OneMinusSrcAlpha,
        8 => DstAlpha,
        9 => OneMinusDstAlpha,
        10 | 12 => Constant,
        11 | 13 => OneMinusConstant,
        14 => SrcAlphaSaturated,
        _ => return Err(Error::Status(-8)),
    })
}
fn component(m: &SparseMemory, at: u64) -> Vk<p::BlendComponent> {
    use p::BlendOp::*;
    Ok(p::BlendComponent {
        src: factor(word(m, at)?)?,
        dst: factor(word(m, at + 4)?)?,
        op: match word(m, at + 8)? {
            0 => Add,
            1 => Subtract,
            2 => ReverseSubtract,
            3 => Min,
            4 => Max,
            _ => return Err(Error::Status(-8)),
        },
    })
}
pub(super) fn register(set: u32, binding: u32, element: u32) -> u32 {
    (set << 24) | (binding << 8) | element
}

fn parse(code: &[u32]) -> Vk<Shader> {
    // SPIR-V has a downward framebuffer Y axis and a 0..1 depth interval.
    // Naga changes only Y on import. The backend performs its normal lowering.
    let module = spirv::import(code)?;
    lower_module(module, xxh3_64(bytemuck::cast_slice(code)))
}

pub(super) fn lower_module(mut module: naga::Module, hash: u64) -> Vk<Shader> {
    packed::lower(&mut module);
    for (_, v) in module.global_variables.iter_mut() {
        // Vulkan permits tightly packed arrays in push constants and in
        // uniform buffers with uniformBufferStandardLayout. Preserve their
        // byte offsets using a read-only storage binding on both backends.
        let read_only = Space::Storage {
            access: naga::StorageAccess::LOAD,
        };
        if v.space == Space::Immediate {
            v.space = read_only;
            v.binding = Some(ResourceBinding {
                group: 3,
                binding: PUSH,
            });
        } else if let Some(b) = &mut v.binding {
            b.binding = register(b.group, b.binding, 0);
            b.group = match v.space {
                Space::Uniform => {
                    v.space = read_only;
                    3
                }
                Space::Storage { .. } => 3,
                Space::Handle => match module.types[v.ty].inner {
                    TypeInner::Sampler { .. } => 2,
                    TypeInner::Image {
                        class: naga::ImageClass::Storage { .. },
                        ..
                    } => 3,
                    _ => 1,
                },
                _ => return Err(Error::Status(-8)),
            };
        }
    }
    split_arrays(&mut module)?;
    Ok(Shader {
        hash,
        variants: Map::default(),
        module,
    })
}

// The GPU front uses individual slots. Static accesses to a descriptor array
// become globals so both backends see the same compact resource interface.
fn split_arrays(module: &mut naga::Module) -> Vk {
    use naga::{Expression as E, Literal as L};
    let mut arrays = Map::default();
    let mut globals = Vec::new();
    for (handle, v) in module.global_variables.iter() {
        if let TypeInner::BindingArray {
            base,
            size: naga::ArraySize::Constant(n),
        } = module.types[v.ty].inner
        {
            globals.push((handle, v.clone(), base, n.get()));
        }
    }
    for (handle, mut v, base, n) in globals {
        v.ty = base;
        let binding = v.binding.ok_or(Error::Status(-8))?;
        let mut elements = Vec::new();
        for i in 0..n {
            v.binding = Some(ResourceBinding {
                binding: binding.binding + i,
                ..binding
            });
            elements.push(
                module
                    .global_variables
                    .append(v.clone(), naga::Span::UNDEFINED),
            );
        }
        arrays.insert(handle, elements);
    }
    if arrays.is_empty() {
        return Ok(());
    }
    for f in module
        .functions
        .iter_mut()
        .map(|(_, f)| f)
        .chain(module.entry_points.iter_mut().map(|ep| &mut ep.function))
    {
        let mut replacements = Vec::new();
        for (handle, e) in f.expressions.iter() {
            let base = match *e {
                E::AccessIndex { base, .. } | E::Access { base, .. } => base,
                _ => continue,
            };
            let E::GlobalVariable(g) = f.expressions[base] else {
                continue;
            };
            let Some(elements) = arrays.get(&g) else {
                continue;
            };
            let index = match *e {
                E::AccessIndex { index, .. } => index,
                E::Access { index, .. } => {
                    let expr = match f.expressions[index] {
                        E::Constant(c) => &module.global_expressions[module.constants[c].init],
                        ref e => e,
                    };
                    match *expr {
                        E::Literal(L::U32(n)) => n,
                        E::Literal(L::I32(n)) => n as u32,
                        _ => return Err(Error::Status(-8)),
                    }
                }
                _ => unreachable!(),
            };
            replacements.push((
                handle,
                *elements.get(index as usize).ok_or(Error::Status(-8))?,
            ));
        }
        if !replacements.is_empty() {
            for (h, g) in replacements {
                f.expressions[h] = E::GlobalVariable(g);
            }
            filter_emits(&mut f.body, &f.expressions);
        }
    }
    Ok(())
}

pub(super) fn filter_emits(block: &mut naga::Block, expressions: &naga::Arena<naga::Expression>) {
    use naga::Statement as S;
    for (mut stmt, span) in std::mem::take(block).span_into_iter() {
        match &mut stmt {
            S::Emit(range) => {
                for h in range.clone() {
                    if !expressions[h].needs_pre_emit() {
                        block.push(S::Emit(naga::Range::new_from_bounds(h, h)), span);
                    }
                }
                continue;
            }
            S::Block(child) => filter_emits(child, expressions),
            S::If { accept, reject, .. } => {
                filter_emits(accept, expressions);
                filter_emits(reject, expressions);
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    filter_emits(&mut case.body, expressions);
                }
            }
            S::Loop {
                body, continuing, ..
            } => {
                filter_emits(body, expressions);
                filter_emits(continuing, expressions);
            }
            _ => {}
        }
        block.push(stmt, span);
    }
}

#[derive(Clone, Copy, Hash)]
struct Attribute {
    location: u32,
    binding: u32,
    format: u32,
    offset: u32,
    stride: u32,
    instance: bool,
}
fn attributes(m: &SparseMemory, p: u64) -> Vk<Vec<Attribute>> {
    let mut result = Vec::new();
    if p == 0 {
        return Ok(result);
    }
    let desc = wide(m, p + 24)?;
    let attrs = wide(m, p + 40)?;
    for i in 0..u64::from(word(m, p + 32)?) {
        let at = attrs + 16 * i;
        let binding = word(m, at + 4)?;
        let mut stream = None;
        for j in 0..u64::from(word(m, p + 20)?) {
            let b = desc + j * 12;
            if word(m, b)? == binding {
                stream = Some(b);
                break;
            }
        }
        let stream = stream.ok_or(Error::Status(-8))?;
        result.push(Attribute {
            location: word(m, at)?,
            binding,
            format: word(m, at + 8)?,
            offset: word(m, at + 12)?,
            stride: word(m, stream + 4)?,
            instance: word(m, stream + 8)? != 0,
        });
    }
    Ok(result)
}

impl State {
    fn stage(
        &mut self,
        m: &SparseMemory,
        at: u64,
        stage: ShaderStage,
        attrs: &[Attribute],
        inverted: bool,
    ) -> Vk<Arc<ModernShader>> {
        let shader = self
            .shaders
            .get_mut(&wide(m, at + 24)?)
            .ok_or(Error::Status(-8))?;
        let name = string(m, wide(m, at + 32)?)?;
        let identity = key((shader.hash, &name, stage as u8, attrs, inverted));
        if let Some(variant) = shader.variants.get(&identity) {
            return Ok(variant.clone());
        }
        let mut module = shader.module.clone();
        if inverted {
            // Negative Vulkan viewport height reverses the coordinate adjustment
            // made by the SPIR-V entry wrapper. Keep the backend viewport positive.
            let entry = module
                .entry_points
                .iter_mut()
                .find(|ep| ep.name == name && ep.stage == naga::ShaderStage::Vertex)
                .ok_or(Error::Status(-8))?;
            let f = &mut entry.function;
            for stmt in f.body.iter_mut() {
                if let naga::Statement::Store { pointer, value } = stmt
                    && let naga::Expression::Unary {
                        op: naga::UnaryOperator::Negate,
                        expr,
                    } = f.expressions[*value]
                    && let naga::Expression::Load { pointer: source } = f.expressions[expr]
                    && source == *pointer
                    && matches!(
                        f.expressions[source],
                        naga::Expression::AccessIndex { index: 1, .. }
                    )
                {
                    *value = expr;
                }
            }
        }
        if stage == ShaderStage::Vertex && !attrs.is_empty() {
            pull(&mut module, &name, attrs)?;
        }
        let variant = Arc::new(ModernShader::new(identity, module, &name, stage)?);
        shader.variants.insert(identity, variant.clone());
        Ok(variant)
    }

    fn graphics(&mut self, m: &SparseMemory, p: u64) -> Vk<Graphics> {
        let attrs = attributes(m, wide(m, p + 32)?)?;
        let mut dynamic_vp = false;
        let mut dynamic_clip = false;
        let dynamic = wide(m, p + 96)?;
        if dynamic != 0 {
            let states = wide(m, dynamic + 24)?;
            for i in 0..u64::from(word(m, dynamic + 20)?) {
                match word(m, states + 4 * i)? {
                    0 => dynamic_vp = true,
                    1 => dynamic_clip = true,
                    _ => {}
                }
            }
        }
        let vp = wide(m, p + 56)?;
        let v = wide(m, vp + 24)?;
        let s = wide(m, vp + 40)?;
        let viewport = if dynamic_vp {
            None
        } else {
            Some(commands::viewport(m, v)?)
        };
        let scissor = if dynamic_clip {
            None
        } else {
            Some(commands::rect(m, s)?)
        };
        let mut vertex = None;
        let mut inverted = None;
        let mut fragment = None;
        for i in 0..u64::from(word(m, p + 20)?) {
            let at = wide(m, p + 24)? + i * 48;
            match word(m, at + 20)? {
                1 => {
                    let negative = viewport.is_some_and(|v| v[3] < 0.);
                    vertex = Some(self.stage(m, at, ShaderStage::Vertex, &attrs, negative)?);
                    if dynamic_vp {
                        inverted = Some(self.stage(m, at, ShaderStage::Vertex, &attrs, true)?);
                    }
                }
                16 => fragment = Some(self.stage(m, at, ShaderStage::Fragment, &[], false)?),
                _ => return Err(Error::Status(-8)),
            }
        }
        let raster = wide(m, p + 64)?;
        let topology = match word(m, wide(m, p + 40)? + 20)? {
            0 => p::Topology::Points,
            1 => p::Topology::Lines,
            2 => p::Topology::LineStrip,
            3 => p::Topology::Triangles,
            4 => p::Topology::TriangleStrip,
            _ => return Err(Error::Status(-8)),
        };
        let primitive = p::Primitive {
            topology,
            cull: match word(m, raster + 32)? {
                0 => p::Cull::None,
                1 => p::Cull::Front,
                2 => p::Cull::Back,
                _ => return Err(Error::Status(-8)),
            },
            front_ccw: word(m, raster + 36)? == 0,
            wireframe: word(m, raster + 28)? == 1,
            unclipped_depth: word(m, raster + 20)? != 0,
        };
        let colors = wide(m, p + 88)?;
        let mut blend = Vec::new();
        if colors != 0 {
            for i in 0..u64::from(word(m, colors + 28)?) {
                let at = wide(m, colors + 32)? + i * 32;
                let mode = if word(m, at)? != 0 {
                    Some((component(m, at + 4)?, component(m, at + 16)?))
                } else {
                    None
                };
                blend.push((mode, word(m, at + 28)? as u8));
            }
        }
        let d = wide(m, p + 80)?;
        let depth = if d == 0 || word(m, d + 20)? == 0 {
            (p::Compare::Always, false)
        } else {
            (compare(word(m, d + 28)?), word(m, d + 24)? != 0)
        };
        Ok(Graphics {
            state_ids: [key(&attrs), key(&blend), key(primitive), key(depth)],
            vertex: vertex.ok_or(Error::Status(-8))?,
            inverted,
            fragment,
            primitive,
            blend,
            viewport,
            scissor,
            depth,
        })
    }

    pub(super) fn pipeline(&mut self, api: Api, m: &mut SparseMemory, a: [u64; 10]) -> Vk {
        use Api::*;
        let [_, p, q, out, ..] = a;
        match api {
            CreateShaderModule => {
                let len = wide(m, p + 24)? as usize;
                let code = wide(m, p + 32)?;
                m.check(code, len, adv_cpu::amd64::Access::Read)?;
                if !len.is_multiple_of(4) {
                    return Err(Error::Status(-1000012000));
                }
                let mut words = vec![0u32; len / 4];
                m.read(code, bytemuck::cast_slice_mut(&mut words))?;
                let shader = parse(&words)?;
                let id = self.id();
                self.shaders.insert(id, shader);
                put(m, out, id)?;
            }
            DestroyShaderModule => {
                self.shaders.remove(&p);
            }
            CreateGraphicsPipelines | CreateComputePipelines => {
                for i in 0..q as u32 {
                    let n = u64::from(i);
                    let pipeline = if api == CreateGraphicsPipelines {
                        Pipeline::Graphics(self.graphics(m, out + 144 * n)?)
                    } else {
                        let shader =
                            self.stage(m, out + 96 * n + 24, ShaderStage::Compute, &[], false)?;
                        Pipeline::Compute(self.gpu.prepare_dispatch(shader)?)
                    };
                    let id = self.id();
                    self.pipelines.insert(id, pipeline);
                    put(m, a[5] + 8 * n, id)?;
                }
            }
            DestroyPipeline => {
                self.pipelines.remove(&p);
            }
            AllocateDescriptorSets => {
                let pool = wide(m, p + 16)?;
                for i in 0..u64::from(word(m, p + 24)?) {
                    let id = self.id();
                    self.sets.insert(
                        id,
                        Set {
                            pool,
                            bindings: Default::default(),
                        },
                    );
                    put(m, q + 8 * i, id)?;
                }
            }
            FreeDescriptorSets => {
                for i in 0..q as u32 {
                    self.sets.remove(&wide(m, out + 8 * u64::from(i))?);
                }
            }
            ResetDescriptorPool | DestroyDescriptorPool => self.sets.retain(|_, set| set.pool != p),
            UpdateDescriptorSets => {
                for i in 0..p as u32 {
                    let at = q + 64 * u64::from(i);
                    let set = self
                        .sets
                        .get_mut(&wide(m, at + 16)?)
                        .ok_or(Error::Status(-4))?;
                    let binding = word(m, at + 24)?;
                    let kind = word(m, at + 36)?;
                    let first = word(m, at + 28)?;
                    for element in 0..word(m, at + 32)? {
                        let descriptor = match kind {
                            0..=3 => {
                                let info = wide(m, at + 40)? + 24 * u64::from(element);
                                Descriptor::Image {
                                    view: if kind == 0 { 0 } else { wide(m, info + 8)? },
                                    sampler: if kind < 2 { wide(m, info)? } else { 0 },
                                    storage: kind == 3,
                                }
                            }
                            6..=9 => {
                                let info = wide(m, at + 48)? + 24 * u64::from(element);
                                Descriptor::Buffer {
                                    buffer: wide(m, info)?,
                                    offset: wide(m, info + 8)?,
                                    size: wide(m, info + 16)?,
                                    dynamic: kind >= 8,
                                }
                            }
                            _ => {
                                return Err(Error::Fault(format!("Vulkan descriptor type {kind}")));
                            }
                        };
                        set.bindings.insert((binding, first + element), descriptor);
                    }
                }
                for i in 0..out as u32 {
                    let at = a[4] + 56 * u64::from(i);
                    let src = wide(m, at + 16)?;
                    let dst = wide(m, at + 32)?;
                    let source = word(m, at + 24)?;
                    let dest = word(m, at + 40)?;
                    for i in 0..word(m, at + 48)? {
                        let descriptor = self.sets[&src].bindings[&(source, word(m, at + 28)? + i)];
                        self.sets
                            .get_mut(&dst)
                            .ok_or(Error::Status(-4))?
                            .bindings
                            .insert((dest, word(m, at + 44)? + i), descriptor);
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

// SPIR-V import creates an entry wrapper that stores each input into a
// private variable. Keep its builtins and replace the location stores' sources
// with loads from the pipeline's vertex streams.
fn pull(module: &mut naga::Module, name: &str, attrs: &[Attribute]) -> Vk {
    use naga::{Binding, BuiltIn, Expression as E, Scalar, Span, Statement as S, Type};
    let span = Span::UNDEFINED;
    let f = &mut module
        .entry_points
        .iter_mut()
        .find(|e| e.stage == naga::ShaderStage::Vertex && e.name == name)
        .ok_or(Error::Status(-8))?
        .function;
    let uint = module.types.insert(
        Type {
            name: None,
            inner: TypeInner::Scalar(Scalar::U32),
        },
        span,
    );
    let array = module.types.insert(
        Type {
            name: None,
            inner: TypeInner::Array {
                base: uint,
                size: naga::ArraySize::Dynamic,
                stride: 4,
            },
        },
        span,
    );
    let mut inputs = Vec::new();
    for (i, arg) in std::mem::take(&mut f.arguments).into_iter().enumerate() {
        if let Some(Binding::Location { location, .. }) = arg.binding {
            let attr = attrs
                .iter()
                .find(|a| a.location == location)
                .ok_or(Error::Status(-8))?;
            let old = f
                .expressions
                .iter()
                .find(|(_, e)| **e == E::FunctionArgument(i as u32))
                .map(|(h, _)| h)
                .ok_or(Error::Status(-8))?;
            f.expressions[old] = E::ZeroValue(arg.ty);
            inputs.push((old, arg.ty, attr));
        } else {
            for (_, e) in f.expressions.iter_mut() {
                if *e == E::FunctionArgument(i as u32) {
                    *e = E::FunctionArgument(f.arguments.len() as u32);
                }
            }
            f.arguments.push(arg);
        }
    }
    let mut globals = Map::default();
    let mut prefix = naga::Block::new();
    for (old_handle, ty, a) in inputs {
        if (a.offset | a.stride) & 3 != 0
            || !matches!(a.format, 37 | 83 | 97 | 100 | 103 | 106 | 109)
        {
            return Err(Error::Status(-8));
        }
        let builtin = Binding::BuiltIn(if a.instance {
            BuiltIn::InstanceIndex
        } else {
            BuiltIn::VertexIndex
        });
        let index = f
            .arguments
            .iter()
            .position(|arg| arg.binding.as_ref() == Some(&builtin))
            .unwrap_or_else(|| {
                f.arguments.push(naga::FunctionArgument {
                    name: None,
                    ty: uint,
                    binding: Some(builtin),
                });
                f.arguments.len() - 1
            });
        let stream = *globals.entry(a.binding).or_insert_with(|| {
            module.global_variables.append(
                naga::GlobalVariable {
                    name: None,
                    space: Space::Storage {
                        access: naga::StorageAccess::LOAD,
                    },
                    binding: Some(ResourceBinding {
                        group: 3,
                        binding: STREAM | a.binding,
                    }),
                    ty: array,
                    init: None,
                    memory_decorations: Default::default(),
                },
                span,
            )
        });
        let ex = &mut f.expressions;
        let vertex = ex.append(E::FunctionArgument(index as u32), span);
        let base = ex.append(E::GlobalVariable(stream), span);
        let stride = ex.append(E::Literal(naga::Literal::U32(a.stride / 4)), span);
        let lanes = match a.format {
            97 | 103 => 2,
            106 => 3,
            109 => 4,
            _ => 1,
        };
        let offsets: Vec<_> = (0..lanes)
            .map(|i| ex.append(E::Literal(naga::Literal::U32(a.offset / 4 + i)), span))
            .collect();
        let width = match module.types[ty].inner {
            TypeInner::Vector { size, .. } => size as usize,
            _ => 1,
        };
        let zero = ex.append(E::Literal(naga::Literal::F32(0.)), span);
        let one = ex.append(E::Literal(naga::Literal::F32(1.)), span);
        let start = ex.len();
        let first = ex.append(
            E::Binary {
                op: naga::BinaryOperator::Multiply,
                left: vertex,
                right: stride,
            },
            span,
        );
        let mut components = Vec::new();
        for right in offsets {
            let index = ex.append(
                E::Binary {
                    op: naga::BinaryOperator::Add,
                    left: first,
                    right,
                },
                span,
            );
            let pointer = ex.append(E::Access { base, index }, span);
            let expr = ex.append(E::Load { pointer }, span);
            let value = if matches!(a.format, 37 | 83 | 97) {
                E::Math {
                    fun: if a.format == 37 {
                        naga::MathFunction::Unpack4x8unorm
                    } else {
                        naga::MathFunction::Unpack2x16float
                    },
                    arg: expr,
                    arg1: None,
                    arg2: None,
                    arg3: None,
                }
            } else {
                E::As {
                    expr,
                    kind: naga::ScalarKind::Float,
                    convert: None,
                }
            };
            let part = ex.append(value, span);
            let count = match a.format {
                37 => 4,
                83 | 97 => 2,
                _ => 1,
            };
            if count == 1 {
                components.push(part);
            } else {
                for index in 0..count {
                    components.push(ex.append(E::AccessIndex { base: part, index }, span));
                }
            }
        }
        // Vertex fetch drops extra components and fills absent ones with (0,0,0,1).
        components.truncate(width);
        while components.len() < width {
            components.push(if components.len() == 3 { one } else { zero });
        }
        let loaded = if width == 1 {
            components[0]
        } else {
            ex.append(E::Compose { ty, components }, span)
        };
        prefix.push(S::Emit(ex.range_from(start)), span);
        for stmt in f.body.iter_mut() {
            if let S::Store { value, .. } = stmt
                && *value == old_handle
            {
                *value = loaded;
            }
        }
    }
    prefix.append(&mut f.body);
    f.body = prefix;
    Ok(())
}
