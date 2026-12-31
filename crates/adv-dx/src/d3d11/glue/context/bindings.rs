//! Pipeline state changes beneath their entries.
//!
//! An entry decodes its convention's arguments and reads the caller's arrays;
//! each call here takes the context and decoded values. Objects a context may
//! not bind become null, and whatever a change unbinds is released last,
//! because that can run guest code.
use super::*;

pub fn state<'a>(env: &'a ServiceEnv<'_>, context: u32) -> Result<&'a ContextState, Error> {
    ops::object(env, table(env), context)?
        .context()
        .ok_or(Error::InvalidArgument)
}

pub fn state_mut<'a>(
    env: &'a mut ServiceEnv<'_>,
    context: u32,
) -> Result<&'a mut ContextState, Error> {
    ops::object_mut(env, table(env), context)?
        .context_mut()
        .ok_or(Error::InvalidArgument)
}

pub fn groups<'a>(env: &'a ServiceEnv<'_>, context: u32) -> Result<&'a Snapshot, Error> {
    Ok(state(env, context)?.groups())
}

/// The device a context belongs to.
pub fn owner(env: &ServiceEnv<'_>, context: u32) -> Result<u32, Error> {
    ops::object(env, table(env), context)?
        .device()
        .ok_or(Error::InvalidArgument)
}

/// An object of the context's own device.
pub fn owned<'a>(env: &'a ServiceEnv<'_>, context: u32, pointer: u32) -> Option<&'a Object> {
    let object = table(env).get(&env.services.objects, pointer)?;
    (object.device() == Some(owner(env, context).ok()?)).then_some(object)
}

/// The report of the level a context runs at, which its state object can lower.
pub fn report<'a>(
    env: &'a ServiceEnv<'_>,
    context: u32,
) -> Result<&'a crate::d3d11::caps::Report, Error> {
    let level = ops::object(env, table(env), context)?
        .context_data()
        .and_then(|context| context.level)
        .ok_or(Error::InvalidArgument)?;
    let reports = &env.ext.get::<State>().devices.reports;
    reports[level.column()]
        .as_deref()
        .map_or_else(|| device::report(env, owner(env, context)?), Ok)
}

fn object_pointer(
    env: &ServiceEnv<'_>,
    context: u32,
    pointer: u32,
    valid: impl FnOnce(&Object) -> bool,
) -> u32 {
    owned(env, context, pointer)
        .filter(|object| valid(object))
        .and_then(|_| table(env).canonical(&env.services.objects, pointer))
        .unwrap_or(0)
}

fn buffer_pointer(env: &ServiceEnv<'_>, context: u32, pointer: u32, bind: u32) -> u32 {
    object_pointer(env, context, pointer, |object| {
        matches!(object.resource(), Some(Resource::Buffer(_)))
            && object.resource().unwrap().bind().contains(bind)
    })
}

fn settle(result: Result<ServiceOutcome, Error>) -> ServiceOutcome {
    result.unwrap_or_else(|error| ServiceOutcome::Return(error.hresult()))
}

fn replace(
    env: &mut ServiceEnv<'_>,
    context: u32,
    changes: impl IntoIterator<Item = (u32, u32)>,
    apply: impl FnOnce(&mut ContextState),
) -> ServiceOutcome {
    let table = table(env);
    let mut released = Release::default();
    let result = (|| {
        state(env, context)?;
        for (old, new) in changes {
            if old != new {
                if new != 0 {
                    table.retain_bound(&mut env.services.objects, new)?;
                    #[cfg(feature = "gpu")]
                    if deferred::current(env, context).is_some() {
                        deferred::retain_binding(env, context, new)?;
                    }
                }
                table.drop_binding(&mut env.services.objects, old, &mut released);
            }
        }
        apply(state_mut(env, context)?);
        Ok(())
    })();
    released.references = result.map_or_else(Error::hresult, |()| 0);
    retire(env, released)
}

pub fn clear(env: &mut ServiceEnv<'_>, context: u32) -> ServiceOutcome {
    let mut released = Release::default();
    released.references =
        clear_bindings(env, context, &mut released).map_or_else(Error::hresult, |()| 0);
    retire(env, released)
}

pub fn clear_bindings(
    env: &mut ServiceEnv<'_>,
    context: u32,
    released: &mut Release,
) -> Result<(), Error> {
    let table = table(env);
    let old = state_mut(env, context)?.clear();
    old.for_each_binding(|pointer| {
        table.drop_binding(&mut env.services.objects, pointer, released)
    });
    Ok(())
}

pub fn set_input_layout(env: &mut ServiceEnv<'_>, context: u32, layout: u32) -> ServiceOutcome {
    let new = object_pointer(env, context, layout, |object| {
        object.input_layout().is_some()
    });
    settle((|| {
        let old = groups(env, context)?.ia.layout;
        Ok(replace(env, context, [(old, new)], |state| {
            state.set_input_layout(new)
        }))
    })())
}

/// Bind `vertices` from slot `first`, except buffers bound for stream output.
pub fn set_vertices(
    env: &mut ServiceEnv<'_>,
    context: u32,
    first: usize,
    mut vertices: Vec<VertexBuffer>,
) -> ServiceOutcome {
    settle((|| {
        let groups = groups(env, context)?;
        let output = groups.so.buffers;
        let old = groups.ia.clone();
        for vertex in &mut vertices {
            if output.contains(&vertex.buffer) {
                *vertex = VertexBuffer::default();
            } else {
                vertex.buffer = buffer_pointer(env, context, vertex.buffer, Bind::VERTEX);
            }
        }
        let changes = old.vertices[first..]
            .iter()
            .zip(&vertices)
            .map(|(old, new)| (old.buffer, new.buffer));
        Ok(replace(env, context, changes, |state| {
            state.set_vertices(first, &vertices)
        }))
    })())
}

/// Bind an index buffer. A format that cannot index leaves the binding alone.
pub fn set_indices(env: &mut ServiceEnv<'_>, context: u32, indices: IndexBuffer) -> ServiceOutcome {
    settle((|| {
        let old = groups(env, context)?.ia.indices.buffer;
        if !matches!(indices.format, 0 | 42 | 57) {
            return Ok(ServiceOutcome::Return(0));
        }
        let new = IndexBuffer {
            buffer: buffer_pointer(env, context, indices.buffer, Bind::INDEX),
            ..indices
        };
        Ok(replace(env, context, [(old, new.buffer)], |state| {
            state.set_indices(new)
        }))
    })())
}

pub fn set_topology(env: &mut ServiceEnv<'_>, context: u32, topology: u32) -> Result<(), Error> {
    let state = state_mut(env, context)?;
    if matches!(topology, 0..=5 | 10..=13 | 33..=64) {
        state.set_topology(topology);
    }
    Ok(())
}

/// The shader `pointer` binds to `stage`, or null. An entry settles it, and
/// that `context` is one, before it reads the class instances.
pub fn stage_shader(
    env: &ServiceEnv<'_>,
    context: u32,
    stage: Stage,
    pointer: u32,
) -> Result<u32, Error> {
    use crate::shader::ir::Stage as ShaderStage;
    state(env, context)?;
    Ok(object_pointer(env, context, pointer, |object| {
        object.shader().is_some_and(|shader| {
            matches!(
                (stage, shader.stage),
                (Stage::Vertex, ShaderStage::Vertex)
                    | (Stage::Geometry, ShaderStage::Geometry)
                    | (Stage::Hull, ShaderStage::Hull)
                    | (Stage::Domain, ShaderStage::Domain)
                    | (Stage::Pixel, ShaderStage::Pixel)
                    | (Stage::Compute, ShaderStage::Compute)
            )
        })
    }))
}

/// Bind the [`stage_shader`] `new`, specialized to its class instances.
pub fn set_shader(
    env: &mut ServiceEnv<'_>,
    context: u32,
    stage: Stage,
    new: u32,
    classes: Vec<u32>,
) -> ServiceOutcome {
    settle((|| {
        let old = groups(env, context)?.stages[stage as usize].clone();
        if old.shader == new && old.classes == classes {
            return Ok(ServiceOutcome::Return(0));
        }
        let specialized = specialize(env, context, new, &classes)?;
        let changed = std::iter::once((old.shader, new))
            .chain((0..old.classes.len().max(classes.len())).map(|index| {
                (
                    old.classes.get(index).copied().unwrap_or(0),
                    classes.get(index).copied().unwrap_or(0),
                )
            }))
            .collect::<smallvec::SmallVec<[_; 1]>>();
        Ok(replace(env, context, changed, |state| {
            state.set_shader(stage, new, classes, specialized)
        }))
    })())
}

/// The variant of a shader its class instances select. Only a shader with
/// linkage takes any.
fn specialize(
    env: &ServiceEnv<'_>,
    context: u32,
    shader: u32,
    classes: &[u32],
) -> Result<Option<std::sync::Arc<crate::d3d11::desc::Shader>>, Error> {
    let Some(object) = owned(env, context, shader) else {
        return Ok(None);
    };
    let shader = object.shader().unwrap();
    let Some(class_tables) = &shader.linkage else {
        if !classes.is_empty() {
            return Err(Error::InvalidArgument);
        }
        return Ok(None);
    };
    let linkage = object.shader_linkage().unwrap();
    let bindings = classes
        .iter()
        .map(|&pointer| {
            let instance = owned(env, context, pointer)
                .and_then(Object::class_instance)
                .filter(|instance| instance.linkage == linkage)
                .ok_or(Error::InvalidArgument)?;
            let desc = instance.desc;
            if desc.Created != 0 {
                return Ok((
                    instance.class.as_slice(),
                    [
                        desc.ConstantBuffer,
                        desc.BaseConstantBufferOffset,
                        desc.BaseTexture,
                        desc.BaseSampler,
                    ],
                ));
            }
            let index = desc.InstanceIndex;
            let named = class_tables
                .instances
                .iter()
                .find(|named| named.name == instance.name && index < u32::from(named.count))
                .ok_or(Error::InvalidArgument)?;
            let class = class_tables
                .class(named.class)
                .ok_or(Error::InvalidArgument)?;
            let [cb, vector, texture, sampler] = named.offsets;
            let texture = if class.textures == 0 {
                127
            } else {
                texture + index * u32::from(class.textures)
            };
            let sampler = if class.samplers == 0 {
                15
            } else {
                sampler + index * u32::from(class.samplers)
            };
            Ok((
                class.name.as_slice(),
                [
                    cb,
                    vector + index * u32::from(class.constants),
                    texture,
                    sampler,
                ],
            ))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(Some(std::sync::Arc::new(shader.specialize(&bindings)?)))
}

/// Bind `constants` from slot `first`.
pub fn set_constants(
    env: &mut ServiceEnv<'_>,
    context: u32,
    stage: Stage,
    first: usize,
    mut constants: Vec<ConstantBuffer>,
) -> ServiceOutcome {
    settle((|| {
        for slot in &mut constants {
            slot.buffer = buffer_pointer(env, context, slot.buffer, Bind::CONSTANT);
        }
        if constants
            .iter()
            .any(|slot| slot.first % 16 != 0 || slot.count % 16 != 0 || slot.count > 4096)
        {
            return Err(Error::InvalidArgument);
        }
        let old = groups(env, context)?.stages[stage as usize].clone();
        let changes = old.constants[first..]
            .iter()
            .zip(&constants)
            .map(|(old, new)| (old.buffer, new.buffer));
        Ok(replace(env, context, changes, |state| {
            state.set_constants(stage, first, &constants)
        }))
    })())
}

/// Bind `samplers` from slot `first`.
pub fn set_samplers(
    env: &mut ServiceEnv<'_>,
    context: u32,
    stage: Stage,
    first: usize,
    mut samplers: Vec<u32>,
) -> ServiceOutcome {
    settle((|| {
        for pointer in &mut samplers {
            *pointer = object_pointer(env, context, *pointer, |object| {
                matches!(object.pipeline(), Some(PipelineState::Sampler(_)))
            });
        }
        let old = groups(env, context)?.stages[stage as usize].clone();
        let changes = old.samplers[first..]
            .iter()
            .copied()
            .zip(samplers.iter().copied());
        Ok(replace(env, context, changes, |state| {
            state.set_samplers(stage, first, &samplers)
        }))
    })())
}

fn as_view(env: &ServiceEnv<'_>, context: u32, pointer: u32) -> Option<BoundView> {
    let (resource, desc) = owned(env, context, pointer)?.view()?;
    let pointer = table(env).canonical(&env.services.objects, pointer)?;
    Some(BoundView {
        pointer,
        resource,
        allocation: table(env).allocation_key(&env.services.objects, resource)?,
        desc: desc.clone(),
    })
}

/// Bind views in order, each unbinding whatever conflicts with it.
pub fn bind_views(
    env: &mut ServiceEnv<'_>,
    context: u32,
    binds: impl IntoIterator<Item = (ViewSlot, u32)>,
) -> ServiceOutcome {
    let mut changes = smallvec::SmallVec::<[(u32, u32); 8]>::new();
    settle((|| {
        for (slot, pointer) in binds {
            let view = as_view(env, context, pointer);
            state_mut(env, context)?.bind_view(slot, view, |_, old, now| {
                changes.push((old.map_or(0, |view| view.pointer), now.unwrap_or(0)));
            });
        }
        Ok(replace(env, context, changes, |_| ()))
    })())
}

/// Set the hidden counters of unordered-access views, `u32::MAX` keeping one.
#[cfg(feature = "gpu")]
pub fn reset_counters(
    env: &mut ServiceEnv<'_>,
    context: u32,
    counters: impl Iterator<Item = (u32, u32)>,
) -> Result<(), Error> {
    if deferred::current(env, context).is_some() {
        deferred::record_counters(env, context, counters)
    } else {
        gpu::reset_counter_values(env, context, counters)
    }
}

/// How many slots a compute shader's unordered-access views may use.
pub fn compute_uav_slots(env: &ServiceEnv<'_>, context: u32) -> Result<usize, Error> {
    let level = report(env, context)?.level;
    Ok(level.limit(crate::d3d11::caps::Requirement::ComputeUavSlots) as usize)
}

/// How many slots the output merger's unordered-access views may use.
pub fn output_uav_slots(env: &ServiceEnv<'_>, context: u32) -> Result<usize, Error> {
    let level = device::report(env, owner(env, context)?)?.level;
    Ok(level.limit(crate::d3d11::caps::Requirement::OutputMergerUavSlots) as usize)
}

pub fn set_rasterizer(env: &mut ServiceEnv<'_>, context: u32, rasterizer: u32) -> ServiceOutcome {
    let new = object_pointer(env, context, rasterizer, |object| {
        matches!(object.pipeline(), Some(PipelineState::Rasterizer(_)))
    });
    settle((|| {
        let old = groups(env, context)?.rs.state;
        Ok(replace(env, context, [(old, new)], |state| {
            state.set_rasterizer(new)
        }))
    })())
}

pub fn set_blend(
    env: &mut ServiceEnv<'_>,
    context: u32,
    blend: u32,
    factor: [f32; 4],
    mask: u32,
) -> ServiceOutcome {
    let new = object_pointer(env, context, blend, |object| {
        matches!(object.pipeline(), Some(PipelineState::Blend(_)))
    });
    settle((|| {
        let old = groups(env, context)?.om.blend;
        Ok(replace(env, context, [(old, new)], |state| {
            state.set_blend(new, factor, mask)
        }))
    })())
}

pub fn set_depth_stencil(
    env: &mut ServiceEnv<'_>,
    context: u32,
    depth: u32,
    reference: u32,
) -> ServiceOutcome {
    let new = object_pointer(env, context, depth, |object| {
        matches!(object.pipeline(), Some(PipelineState::DepthStencil(_)))
    });
    settle((|| {
        let old = groups(env, context)?.om.depth_stencil;
        Ok(replace(env, context, [(old, new)], |state| {
            state.set_depth_stencil(new, reference)
        }))
    })())
}

pub fn set_predication(
    env: &mut ServiceEnv<'_>,
    context: u32,
    predicate: u32,
    value: bool,
) -> ServiceOutcome {
    let new = object_pointer(env, context, predicate, |object| {
        object.query().is_some_and(|query| query.predicate)
    });
    settle((|| {
        let old = groups(env, context)?.predication.predicate;
        Ok(replace(env, context, [(old, new)], |state| {
            state.set_predication(new, value)
        }))
    })())
}

/// Replace every stream-output target with `(buffer, offset)` pairs, unbinding
/// those buffers from input assembly.
pub fn set_stream_output(
    env: &mut ServiceEnv<'_>,
    context: u32,
    targets: impl Iterator<Item = (u32, u32)>,
) -> ServiceOutcome {
    settle((|| {
        let mut new = StreamOutput::default();
        for (slot, (pointer, offset)) in targets.enumerate() {
            let pointer = buffer_pointer(env, context, pointer, Bind::STREAM_OUTPUT);
            let resource = owned(env, context, pointer).and_then(Object::resource);
            if let Some(Resource::Buffer(buffer)) = resource {
                if offset != u32::MAX && (offset % 4 != 0 || offset > buffer.size()) {
                    return Err(Error::InvalidArgument);
                }
                if new.buffers.contains(&pointer) {
                    return Err(Error::InvalidArgument);
                }
                new.buffers[slot] = pointer;
                new.offsets[slot] = offset;
            }
        }
        let old = groups(env, context)?.clone();
        let mut vertices = old.ia.vertices;
        for vertex in &mut vertices {
            if vertex.buffer != 0 && new.buffers.contains(&vertex.buffer) {
                *vertex = VertexBuffer::default();
            }
        }
        let index = if new.buffers.contains(&old.ia.indices.buffer) {
            IndexBuffer::default()
        } else {
            old.ia.indices
        };
        #[cfg(feature = "gpu")]
        gpu::reset_stream_cursors(env, context, &new)?;
        let changes = old
            .so
            .buffers
            .into_iter()
            .zip(new.buffers)
            .chain(
                old.ia
                    .vertices
                    .iter()
                    .zip(&vertices)
                    .map(|(old, new)| (old.buffer, new.buffer)),
            )
            .chain([(old.ia.indices.buffer, index.buffer)]);
        Ok(replace(env, context, changes, |state| {
            state.set_vertices(0, &vertices);
            state.set_indices(index);
            state.set_stream_output(new);
        }))
    })())
}

/// Clamp a resource's finest level, which only a clampable one honors.
pub fn set_min_lod(
    env: &mut ServiceEnv<'_>,
    context: u32,
    resource: u32,
    lod: f32,
) -> Result<(), Error> {
    use crate::d3d11::desc::Misc;
    // Every child of the device would otherwise pass for one of its contexts.
    state(env, context)?;
    if owned(env, context, resource)
        .and_then(Object::resource)
        .is_some_and(|resource| resource.misc().contains(Misc::RESOURCE_CLAMP))
    {
        ops::object_mut(env, table(env), resource)?.set_min_lod(lod.max(0.));
    }
    Ok(())
}
