//! Lower immutable immediate-context bindings to the existing modern executor.
mod variants;
pub(in crate::d3d11) use variants::ShaderVariants;

use self::variants::*;
use super::{resource::storage_format, *};
use crate::{
    d3d11::{
        desc::{Aspects, Bind, InputRate, Misc, TextureKind},
        recording::{Placement, Sampled},
        state::{
            IndexBuffer, RENDER_TARGETS, SAMPLERS, STREAMS, Snapshot, Stage, VIEWPORTS, ViewSlot,
        },
    },
    shader::{
        analysis::Reflection,
        expand,
        ir::{BindingKind, Register, ResourceDimension, SamplerMode, SystemValue},
        variant::{Bin, DrawFacts, Variant},
        wgsl::{
            self, BindingLocation, BorderChannel, BorderSampler, BorderTexture, LodSampler,
            Options, TextureLod, Translation,
            pulled::{
                self, DRAW_ARGUMENTS_SLOT, DrawStart, FetchLayout, InputStep, VERTEX_STREAM_BASE,
                VertexComponent, VertexFetch, VertexFormat,
            },
        },
    },
};
use adv_abi::types::{
    D3D11_BLEND_DESC1, D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_STENCILOP_DESC,
    D3D11_RASTERIZER_DESC1, D3D11_SAMPLER_DESC,
};
use adv_device::gpu::{
    CapturedWindow, DispatchArguments, DrawArguments, ModernColor, ModernDepth, ModernDraw,
    ModernShader, SlotBindings, StorageBinding,
};
use adv_gpu::{
    encode::{IndexFormat, Load, Store},
    pipeline as p, resource as r,
};
use std::{collections::HashMap, ops::Range, sync::Arc};

#[derive(Clone)]
enum DrawRange {
    Direct {
        vertices: Range<u32>,
        instances: Range<u32>,
        base_vertex: i32,
    },
    Indirect(BufferRange, ResourceKey, Option<u32>),
}

impl DrawRange {
    fn direct(
        vertices: u32,
        first: u32,
        instances: u32,
        base_instance: u32,
        base_vertex: i32,
    ) -> Result<Self, Error> {
        Ok(Self::Direct {
            vertices: first..first.checked_add(vertices).ok_or(Error::InvalidArgument)?,
            instances: base_instance
                ..base_instance
                    .checked_add(instances)
                    .ok_or(Error::InvalidArgument)?,
            base_vertex,
        })
    }

    fn arguments(&self) -> DrawArguments {
        match self {
            Self::Direct {
                vertices,
                instances,
                base_vertex,
            } => DrawArguments::Direct {
                vertices: vertices.clone(),
                instances: instances.clone(),
                base_vertex: *base_vertex,
            },
            Self::Indirect(buffer, ..) => DrawArguments::Indirect(buffer.clone()),
        }
    }

    fn start(&self, indexed: bool) -> DrawStart {
        match self {
            Self::Direct { .. } => DrawStart::Direct,
            Self::Indirect(..) => DrawStart::Indirect { indexed },
        }
    }

    fn parameters(&self, indexed: bool) -> DrawParameters {
        match self {
            Self::Direct {
                vertices,
                instances,
                base_vertex,
            } => DrawParameters {
                base_vertex: if indexed {
                    *base_vertex as u32
                } else {
                    vertices.start
                },
                first_instance: instances.start,
                ..Default::default()
            },
            Self::Indirect(args, ..) => DrawParameters {
                argument_word: (args.range.start / 4) as u32,
                ..Default::default()
            },
        }
    }
}

/// The fixed prefix of DxDrawState, followed by pairs of vertex offsets and strides.
#[repr(C)]
#[derive(Default, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct DrawParameters {
    first: u32,
    base_vertex: u32,
    first_instance: u32,
    primitives: u32,
    index_offset: u32,
    count: u32,
    argument_word: u32,
    instances: u32,
}

impl DrawParameters {
    fn upload(self, gpu: &Gpu, fetches: &[VertexFetch]) -> Result<BufferWindow, Error> {
        let size = size_of::<Self>() + 16 * fetches.len().div_ceil(2).max(1);
        let uniform = gpu.uniform_window(size as u32, |out| {
            let (prefix, fetch_params) = out.split_at_mut(size_of::<Self>());
            prefix.copy_from_slice(bytemuck::bytes_of(&self));
            let (parameters, _) = fetch_params.as_chunks_mut::<8>();
            let (used, padding) = parameters.split_at_mut(fetches.len());
            for (out, fetch) in used.iter_mut().zip(fetches) {
                out.copy_from_slice(bytemuck::bytes_of(&[fetch.offset, fetch.stride]));
            }
            padding.fill([0; 8]);
            Ok::<_, Error>(())
        })?;
        Ok(BufferWindow::Uniform(uniform))
    }
}

pub(in crate::d3d11::glue) fn draw(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, vertices, start) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| draw_args(env, vertices, start))
    })
}
pub(in crate::d3d11::glue) fn draw_args(
    env: &mut ServiceEnv<'_>,
    vertices: u32,
    start: u32,
) -> Result<(), Error> {
    render(env, false, DrawRange::direct(vertices, start, 1, 0, 0)?)
}
pub(in crate::d3d11::glue) fn draw_indexed(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, count, start, base) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3) as i32);
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            draw_indexed_args(env, count, start, base)
        })
    })
}
pub(in crate::d3d11::glue) fn draw_indexed_args(
    env: &mut ServiceEnv<'_>,
    count: u32,
    start: u32,
    base: i32,
) -> Result<(), Error> {
    render(env, true, DrawRange::direct(count, start, 1, 0, base)?)
}
pub(in crate::d3d11::glue) fn draw_instanced(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, vertices, instances, start_vertex, start_instance) =
        (env.arg(0), env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            draw_instanced_args(env, vertices, instances, start_vertex, start_instance)
        })
    })
}
pub(in crate::d3d11::glue) fn draw_instanced_args(
    env: &mut ServiceEnv<'_>,
    vertices: u32,
    instances: u32,
    start_vertex: u32,
    start_instance: u32,
) -> Result<(), Error> {
    render(
        env,
        false,
        DrawRange::direct(vertices, start_vertex, instances, start_instance, 0)?,
    )
}
pub(in crate::d3d11::glue) fn draw_indexed_instanced(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, count, instances, start_index, base_vertex, start_instance) = (
        env.arg(0),
        env.arg(1),
        env.arg(2),
        env.arg(3),
        env.arg(4) as i32,
        env.arg(5),
    );
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            draw_indexed_instanced_args(
                env,
                count,
                instances,
                start_index,
                base_vertex,
                start_instance,
            )
        })
    })
}
pub(in crate::d3d11::glue) fn draw_indexed_instanced_args(
    env: &mut ServiceEnv<'_>,
    count: u32,
    instances: u32,
    start_index: u32,
    base_vertex: i32,
    start_instance: u32,
) -> Result<(), Error> {
    render(
        env,
        true,
        DrawRange::direct(count, start_index, instances, start_instance, base_vertex)?,
    )
}

pub(in crate::d3d11::glue) fn draw_indirect(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer, offset) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| draw_indirect_args(env, pointer, offset))
    })
}
pub(in crate::d3d11::glue) fn draw_indirect_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    offset: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (args, resource) = indirect(env, pointer, offset, 16)?;
    render(env, false, DrawRange::Indirect(args, resource, None))
}
pub(in crate::d3d11::glue) fn draw_indexed_indirect(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer, offset) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            draw_indexed_indirect_args(env, pointer, offset)
        })
    })
}
pub(in crate::d3d11::glue) fn draw_indexed_indirect_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    offset: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (args, resource) = indirect(env, pointer, offset, 20)?;
    render(env, true, DrawRange::Indirect(args, resource, None))
}

pub(in crate::d3d11::glue) fn draw_auto(env: &mut Env<'_>) -> Result<(), Error> {
    let context = env.arg(0);
    env.with_service_env(|env| context::with_context(env, context, draw_auto_args))
}

pub(in crate::d3d11::glue) fn draw_auto_args(env: &mut ServiceEnv<'_>) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let slot = context::groups(env)?.ia.vertices[0];
    let source = slot.buffer;
    if slot.stride == 0
        || !context::owned(env, source)
            .and_then(Object::resource)
            .is_some_and(|resource| resource.bind().contains(Bind::STREAM_OUTPUT))
    {
        return Ok(());
    }
    let cursor = stream_cursor(env, source)?;
    let key = key(env, source, 0);
    let exec = execution(env.ext)?;
    let (pipeline, slots, arguments) =
        expand::draw_auto(&exec.gpu, cursor, slot.offset, slot.stride)?;
    let extent = extent_rect([1, 1, 1]);
    exec.recording.append(
        &mut exec.gpu,
        Command::Dispatch(Box::new(crate::d3d11::recording::Compute {
            pipeline: Arc::new(pipeline),
            bindings: slots,
            arguments: DispatchArguments::Direct([1, 1, 1]),
        })),
        Effects {
            bounds: extent,
            reads: &[key],
            writes: &[(key, false)],
            retained_bytes: 0,
        },
    )?;
    let Resource::Buffer(buffer) = description(env, source)? else {
        unreachable!()
    };
    render(
        env,
        false,
        DrawRange::Indirect(
            arguments,
            key,
            Some(buffer.size().saturating_sub(slot.offset) / slot.stride),
        ),
    )
}

fn indirect(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    offset: u32,
    length: u32,
) -> Result<(BufferRange, ResourceKey), Error> {
    let desc = description(env, pointer)?;
    let Resource::Buffer(buffer) = desc else {
        return Err(Error::InvalidArgument);
    };
    if !offset.is_multiple_of(4)
        || offset
            .checked_add(length)
            .is_none_or(|end| end > buffer.size())
        || !desc.misc().contains(Misc::INDIRECT)
    {
        return Err(Error::InvalidArgument);
    }
    let Backing::Buffer(buffer) = backing(env, pointer, desc)? else {
        unreachable!()
    };
    Ok((
        BufferRange {
            buffer,
            range: u64::from(offset)..u64::from(offset + length),
        },
        key(env, pointer, 0),
    ))
}

fn bound_shader<'a>(
    env: &'a ServiceEnv<'_>,
    snapshot: &'a Snapshot,
    stage: Stage,
) -> Option<&'a crate::d3d11::desc::Shader> {
    let group = &snapshot.stages[stage as usize];
    group
        .specialized
        .as_deref()
        .or_else(|| context::owned(env, group.shader).and_then(Object::shader))
}

fn pipeline<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a PipelineState> {
    table(env).get(&env.services.objects, pointer)?.pipeline()
}

pub(in crate::d3d11) type BufferCaptures =
    HashMap<(ResourceKey, Range<u32>), (u64, CapturedWindow)>;

struct CapturedIndex {
    binding: (BufferWindow, IndexFormat),
    storage: BufferWindow,
    offset: u32,
    len: u32,
    vertices: Option<Range<u32>>,
}

fn indexed_vertices(bytes: &[u8], stride: usize, base_vertex: i32, strip: bool) -> Range<u32> {
    let restart = if stride == 2 { 0xffff } else { u32::MAX };
    let mut first = u32::MAX;
    let mut last = 0;
    for bytes in bytes.chunks_exact(stride) {
        let mut word = [0; 4];
        word[..bytes.len()].copy_from_slice(bytes);
        let index = u32::from_le_bytes(word);
        if strip && index == restart {
            continue;
        }
        let vertex = i64::from(index) + i64::from(base_vertex);
        if let Ok(vertex) = u32::try_from(vertex) {
            first = first.min(vertex);
            last = last.max(vertex);
        }
    }
    if first <= last {
        first..last.saturating_add(1)
    } else {
        0..0
    }
}

fn ensure_index(
    env: &mut ServiceEnv<'_>,
    binding: IndexBuffer,
    args: &mut DrawRange,
    strip: bool,
    captured: &mut usize,
) -> Result<CapturedIndex, Error> {
    let (format, stride) = match binding.format {
        42 => (IndexFormat::U32, 4),
        57 => (IndexFormat::U16, 2),
        _ => return Err(Error::InvalidArgument),
    };
    let desc = description(env, binding.buffer)?;
    let Resource::Buffer(buffer) = desc else {
        return Err(Error::InvalidArgument);
    };
    if !binding.offset.is_multiple_of(stride)
        || binding.offset >= buffer.size()
        || matches!(args, DrawRange::Direct { vertices, .. }
            if u64::from(vertices.end) * u64::from(stride) + u64::from(binding.offset) > u64::from(buffer.size()))
    {
        return Err(Error::InvalidArgument);
    }
    let capture_shadow = captures_shadow(env, binding.buffer, desc);
    if capture_shadow
        && let DrawRange::Direct {
            vertices,
            base_vertex,
            ..
        } = args
    {
        let range =
            binding.offset + vertices.start * stride..binding.offset + vertices.end * stride;
        let window = capture_buffer(env, binding.buffer, range, captured)?;
        let BufferWindow::Captured(captured) = &window else {
            unreachable!()
        };
        // The upload window is an index source and read-only expansion input.
        let bytes = &unsafe { captured.bytes() }[..vertices.len() * stride as usize];
        let fetched = indexed_vertices(bytes, stride as usize, *base_vertex, strip);
        *vertices = 0..vertices.len() as u32;
        let len = bytes.len() as u32;
        return Ok(CapturedIndex {
            binding: (window.clone(), format),
            storage: window,
            offset: 0,
            len,
            vertices: Some(fetched),
        });
    }
    let (window, storage, offset) = if captures_shadow(env, binding.buffer, desc) {
        let window = capture_buffer(env, binding.buffer, binding.offset..buffer.size(), captured)?;
        (window.clone(), window, 0)
    } else {
        match backing(env, binding.buffer, desc)? {
            Backing::Buffer(native) => {
                let padded = u64::from(buffer.size()).next_multiple_of(4);
                let window: BufferWindow = BufferRange {
                    range: u64::from(binding.offset)..padded,
                    buffer: native.clone(),
                }
                .into();
                let storage: BufferWindow = BufferRange {
                    buffer: native.clone(),
                    range: 0..native.desc().size,
                }
                .into();
                (window, storage, binding.offset)
            }
            Backing::Constant(full) => {
                let padded = u64::from(buffer.size()).next_multiple_of(4);
                let window = BufferWindow::Uniform(full.slice(u64::from(binding.offset)..padded));
                let storage = BufferWindow::Uniform(full);
                (window, storage, binding.offset)
            }
            _ => unreachable!(),
        }
    };
    // The native index binding stays on the GPU. Bound only dynamic
    // vertex snapshots, using the bytes that originally populated it.
    let vertices = if let DrawRange::Direct {
        vertices,
        base_vertex,
        ..
    } = args
        && let Some(bytes) = context::owned(env, binding.buffer).unwrap().initial_data(0)
        && context::groups(env)?.ia.vertices.iter().any(|slot| {
            slot.buffer != 0
                && description(env, slot.buffer)
                    .is_ok_and(|desc| captures_shadow(env, slot.buffer, desc))
        }) {
        let start = (binding.offset + vertices.start * stride) as usize;
        let end = (binding.offset + vertices.end * stride) as usize;
        Some(indexed_vertices(
            &bytes[start..end],
            stride as usize,
            *base_vertex,
            strip,
        ))
    } else {
        None
    };
    Ok(CapturedIndex {
        binding: (window, format),
        storage,
        offset,
        len: buffer.size() - binding.offset,
        vertices,
    })
}

fn captures_shadow(env: &ServiceEnv<'_>, pointer: u32, desc: Resource) -> bool {
    desc.usage() == Usage::Dynamic && !context::owned(env, pointer).unwrap().dynamic_shadow_stale()
}

fn capture_shadow(
    env: &ServiceEnv<'_>,
    pointer: u32,
    resource: ResourceKey,
    range: Range<u32>,
) -> Result<CapturedWindow, Error> {
    let shadow = context::owned(env, pointer).unwrap().shadow();
    let revision = shadow.capture_revision();
    let address = shadow.pointer() + u64::from(range.start);
    let size = range.end - range.start;
    let key = (resource, range);
    let mut cache = device_state(env)?.captures.borrow_mut();
    let exec = env
        .ext
        .get::<State>()
        .execution
        .as_ref()
        .ok_or(Error::Device)?;
    let reused = cache
        .get(&key)
        .filter(|(version, _)| revision == Some(*version));
    if let Some((_, window)) = reused {
        #[cfg(feature = "d3d9-counters")]
        exec.count_capture_reuse();
        Ok(window.clone())
    } else {
        let mem = env.vm.mem();
        let window = exec.gpu.capture_window(size, |bytes| {
            mem.read(address, bytes).map_err(|_| Error::InvalidArgument)
        })?;
        #[cfg(feature = "d3d9-counters")]
        exec.count_capture_bytes(u64::from(size));
        if let Some(revision) = revision {
            cache.insert(key, (revision, window.clone()));
        }
        Ok(window)
    }
}

fn capture_buffer(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    range: Range<u32>,
    captured: &mut usize,
) -> Result<BufferWindow, Error> {
    let desc = description(env, pointer)?;
    let Resource::Buffer(buffer) = desc else {
        return Err(Error::InvalidArgument);
    };
    if captures_shadow(env, pointer, desc) {
        let window = capture_shadow(env, pointer, key(env, pointer, 0), range.clone())?;
        *captured += range.len();
        return Ok(BufferWindow::Captured(window));
    }
    match backing(env, pointer, desc)? {
        Backing::Buffer(native) => Ok(BufferRange {
            range: u64::from(range.start)..u64::from(buffer.size()).next_multiple_of(4),
            buffer: native,
        }
        .into()),
        Backing::Constant(window) => Ok(BufferWindow::Uniform(
            window.slice(u64::from(range.start)..u64::from(buffer.size()).next_multiple_of(4)),
        )),
        _ => unreachable!(),
    }
}

fn vertex_capture(
    fetch: VertexFetch,
    size: u32,
    args: &DrawRange,
    vertices: Option<&Range<u32>>,
) -> Range<u32> {
    let elements = match (fetch.layout.step, args) {
        (InputStep::Vertex, _) => vertices.cloned(),
        (InputStep::Instance(rate), DrawRange::Direct { instances, .. }) => {
            let last = (instances.len() as u32 - 1).checked_div(rate).unwrap_or(0);
            Some(instances.start..instances.start + last + 1)
        }
        _ => None,
    };
    let address = |index: u32| {
        (u64::from(index) * u64::from(fetch.stride) + u64::from(fetch.offset)).min(u64::from(size))
            as u32
    };
    match elements {
        Some(elements) if elements.is_empty() => 0..0,
        Some(elements) => {
            address(elements.start)
                ..address(elements.end - 1)
                    .saturating_add(fetch.layout.format.bytes)
                    .min(size)
        }
        None => fetch.offset.min(size)..size,
    }
}

fn capture_texture(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    desc: Resource,
    texture: Texture,
) -> Result<Backing, Error> {
    let table = table(env);
    let write = key(env, pointer, 0);
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    let current = object.backing().unwrap().clone();
    let storage = object.mapping().unwrap();
    let base = storage.pointer();
    let layout = storage.layout(0);
    let extent = texture.extent(0);
    let layout_bytes = update_layout(desc, extent);
    // A discard map may rewrite identical texels. Include row padding in
    // the identity so a pitched shadow needs no packing on a hit.
    let mem = env.vm.mem();
    let shadow = mem.shared_bytes(
        layout.slice(base, 0),
        (layout.depth_pitch() * extent[2]) as usize,
    );
    let (identity, reuse) = storage.texture_capture(shadow);
    if reuse {
        storage.dynamic_uploaded(0, identity);
        return Ok(current.unwrap());
    }

    let pixels =
        if let Some(bytes) = shadow.filter(|_| u64::from(layout.row_pitch()) == layout_bytes[0]) {
            Pixels::Packed(bytes)
        } else {
            let rows = GuestRows::new(
                mem,
                layout.slice(base, 0),
                layout_bytes,
                (layout.row_pitch(), layout.depth_pitch()),
            )?;
            Pixels::Guest(mem, rows)
        };
    let execution = execution(env.ext)?;
    let backing = match current {
        Some(backing) => backing,
        None => Backing::new(&execution.gpu, desc)?,
    };
    if let Some(upload) =
        backing.upload_texture(&execution.gpu, texture, 0, [0; 3], extent, pixels)?
    {
        execution.append(Command::Transfer(upload), extent_rect(extent), None, write)?;
    }
    object.take_initial_data();
    *object.backing().unwrap() = Some(backing.clone());
    object.mapping().unwrap().dynamic_uploaded(0, identity);
    Ok(backing)
}

fn slots_for(
    env: &mut ServiceEnv<'_>,
    stage: Stage,
    (reflection, locations, counters): (&Reflection, &[BindingLocation], &[(u32, u32)]),
    reads: &mut smallvec::SmallVec<[ResourceKey; 8]>,
    writes: &mut smallvec::SmallVec<[(ResourceKey, bool); 4]>,
    retained_bytes: &mut usize,
) -> Result<SlotBindings, Error> {
    let mut slots = SlotBindings::default();
    if locations.is_empty() && counters.is_empty() {
        return Ok(slots);
    }
    let table = table(env);
    let ctx_id = context::current_id(env);
    use Register::*;
    let needs_om = stage != Stage::Compute
        && (!counters.is_empty()
            || locations
                .iter()
                .any(|location| location.register == UnorderedAccessView));
    let (stage_state, om_state) = {
        let groups = table
            .get(&env.services.objects, ctx_id)
            .unwrap()
            .context()
            .unwrap()
            .groups();
        (
            Arc::clone(&groups.stages[stage as usize]),
            needs_om.then(|| Arc::clone(&groups.om)),
        )
    };
    for location in locations {
        let index = location.slot as usize;
        let binding = location.binding as usize;
        match location.register {
            ConstantBuffer => {
                let constant = stage_state.constants[index];
                let length = reflection
                    .bindings
                    .iter()
                    .find_map(|binding| match binding.kind {
                        BindingKind::ConstantBuffer { bytes, .. }
                            if binding.slot == location.slot =>
                        {
                            Some(bytes)
                        }
                        _ => None,
                    })
                    .unwrap()
                    .max(16);
                let selected = length.min(constant.count.saturating_mul(16));
                let offset = u64::from(constant.first) * 16;
                let length = u64::from(length);
                let mut window = None;
                if constant.buffer != 0 {
                    let desc = description(env, constant.buffer)?;
                    let super::Resource::Buffer(buf) = desc else {
                        unreachable!()
                    };
                    let available = u64::from(buf.size())
                        .saturating_sub(offset)
                        .min(u64::from(selected));
                    if available != 0 {
                        let key = key(env, constant.buffer, 0);
                        reads.push(key);
                        let Backing::Constant(buffer) = backing(env, constant.buffer, desc)? else {
                            unreachable!()
                        };
                        window = Some(if available == length {
                            buffer.slice(offset..offset + length)
                        } else {
                            let execution = execution(env.ext)?;
                            let source = buffer.slice(offset..offset + available);
                            let known = source.bytes();
                            let padded = execution.gpu.uniform_window(length as u32, |out| {
                                let (out, padding) = out.split_at_mut(available as usize);
                                if let Some(known) = known {
                                    out.copy_from_slice(known);
                                }
                                padding.fill(0);
                                Ok::<_, Error>(())
                            })?;
                            if known.is_none() {
                                execution.append(
                                    Command::Transfer(ModernTransfer::CopyBufferWindow {
                                        source: BufferWindow::Uniform(source),
                                        destination: BufferWindow::Uniform(padded.clone()),
                                    }),
                                    extent_rect([length as u32, 1, 1]),
                                    Some(key),
                                    key,
                                )?;
                            }
                            padded
                        });
                    }
                }
                let window = match window {
                    Some(window) => window,
                    None => {
                        let execution = execution(env.ext)?;
                        if execution.zero_constants.is_none() {
                            execution.zero_constants =
                                Some(execution.gpu.uniform_window(65536, |out| {
                                    out.fill(0);
                                    Ok::<_, Error>(())
                                })?);
                        }
                        execution.zero_constants.as_ref().unwrap().slice(0..length)
                    }
                };
                slots.uniforms.set(binding, BufferWindow::Uniform(window));
            }
            Sampler => {
                let sampler_ptr = stage_state.samplers[index];
                let mut desc = sampler_description(env, sampler_ptr);
                let gpu_caps = caps(env.ext).ok_or(Error::Device)?;
                let shader_bias = location.point_sampler || needs_shader_bias(gpu_caps, desc);
                if location.point_sampler {
                    desc.Filter = 0;
                    desc.MinLOD = 0.;
                    desc.MaxLOD = f32::MAX;
                }
                if let Some(minimum) = location.sampler_min_lod_bits.map(f32::from_bits) {
                    desc.MinLOD = desc.MinLOD.max(minimum);
                    desc.MaxLOD = desc.MaxLOD.max(desc.MinLOD);
                }
                let mode = if location.point_sampler {
                    BindingKind::Sampler(SamplerMode::Default)
                } else {
                    reflection
                        .bindings
                        .iter()
                        .find(|binding| {
                            binding.register == Register::Sampler && binding.slot == location.slot
                        })
                        .unwrap()
                        .kind
                };
                let sampler = execution(env.ext)?.sampler(sampler_desc(desc, mode, shader_bias))?;
                slots.samplers.set(binding, sampler);
            }
            Resource | UnorderedAccessView => {
                let bound = match (location.register, stage) {
                    (Resource, _) => stage_state.srvs().get(index).and_then(Option::as_ref),
                    (UnorderedAccessView, Stage::Compute) => {
                        stage_state.uavs().get(index).and_then(Option::as_ref)
                    }
                    (UnorderedAccessView, _) => om_state
                        .as_deref()
                        .and_then(|om| om.uavs().get(index))
                        .and_then(Option::as_ref),
                    _ => unreachable!(),
                }
                .ok_or(Error::InvalidArgument)?;
                let view_pointer = bound.pointer;
                let view_resource = bound.resource;
                let view_desc = &bound.desc;
                let view_format = view_desc.format();
                let view_mip_start = view_desc.subresources().mips.start;
                let view_elements = view_desc.elements();
                let desc = description(env, view_resource)?;
                let resource = key(env, view_resource, view_mip_start);
                reads.push(resource);
                if let super::Resource::Buffer(buffer) = desc {
                    let unit = if view_format == 0 {
                        buffer.stride()
                    } else {
                        let layout = crate::dxgi::formats::format_layout(view_format).unwrap();
                        u32::from(layout.aligned_unit_bytes)
                    };
                    let range = view_elements.start * unit..view_elements.end * unit;
                    // SRV reads leave the shadow authoritative. A later copy or
                    // writable binding still acquires the native backing in order.
                    let storage = if location.register == Resource
                        && range.len().is_multiple_of(4)
                        && captures_shadow(env, view_resource, desc)
                    {
                        *retained_bytes += range.len();
                        let window = capture_shadow(env, view_resource, resource, range)?;
                        StorageBinding::Window(BufferWindow::Captured(window))
                    } else {
                        let backing = if desc.usage() == Usage::Dynamic {
                            Location::new(env, view_resource, 0)?.acquire(env, true)?
                        } else {
                            backing(env, view_resource, desc)?
                        };
                        match backing {
                            Backing::Buffer(buffer) => StorageBinding::Buffer(BufferRange {
                                buffer,
                                range: u64::from(range.start)..u64::from(range.end),
                            }),
                            Backing::Constant(window) => {
                                StorageBinding::Window(BufferWindow::Uniform(
                                    window.slice(u64::from(range.start)..u64::from(range.end)),
                                ))
                            }
                            _ => unreachable!(),
                        }
                    };
                    slots.storage.set(binding, storage);
                    continue;
                }
                let backing = match desc {
                    super::Resource::Texture(texture)
                        if desc.usage() == Usage::Dynamic
                            && context::owned(env, view_resource)
                                .unwrap()
                                .dynamic_cpu_newer() =>
                    {
                        capture_texture(env, view_resource, desc, texture)?
                    }
                    _ => backing(env, view_resource, desc)?,
                };
                match (backing, desc) {
                    (Backing::Image(image), super::Resource::Texture(texture))
                        if location.register == UnorderedAccessView
                            && resource::storage_uses_buffer(
                                execution(env.ext)?.gpu.device().caps(),
                                view_format,
                                reflection
                                    .atomic_bindings
                                    .contains(&(location.register, location.slot)),
                            ) =>
                    {
                        let range = view_desc.subresources();
                        let identity = table
                            .allocation_key(&env.services.objects, view_resource)
                            .unwrap();
                        reads.extend(range.layers.clone().map(|layer| {
                            ResourceKey(
                                identity,
                                u64::from(layer * texture.levels() + range.mips.start),
                                0,
                            )
                        }));
                        let alias = resource::LinearStorage::new(texture, view_desc).alias(
                            &execution(env.ext)?.gpu,
                            texture,
                            view_desc,
                            &image,
                        )?;
                        slots
                            .storage
                            .set(binding, StorageBinding::ImageAlias(alias));
                    }
                    (backing @ (Backing::Image(_) | Backing::Blocks(_)), _) => {
                        let view = stage_backing_view_with(
                            env.ext,
                            table,
                            &mut env.services.objects,
                            view_pointer,
                            view_resource,
                            &backing,
                            view_desc,
                        )?;
                        if location.group == 1 {
                            slots.images.set(binding, view);
                        } else {
                            slots.storage.set(binding, StorageBinding::Image(view));
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => return Err(Error::InvalidArgument),
        }
    }
    for &(slot, binding) in counters {
        let view_pointer = match stage {
            Stage::Compute => stage_state
                .uavs()
                .get(slot as usize)
                .and_then(Option::as_ref),
            _ => om_state
                .as_deref()
                .and_then(|om| om.uavs().get(slot as usize))
                .and_then(Option::as_ref),
        }
        .map(|view| view.pointer)
        .ok_or(Error::InvalidArgument)?;
        let counter = counter_buffer(env, view_pointer)?;
        writes.push((key(env, view_pointer, 0), false));
        slots.storage.set(
            binding as usize,
            StorageBinding::Buffer(BufferRange {
                buffer: counter,
                range: 0..4,
            }),
        );
    }
    Ok(slots)
}

fn bindings(translation: &Translation) -> (&Reflection, &[BindingLocation], &[(u32, u32)]) {
    (
        &translation.reflection,
        &translation.locations,
        &translation.counters,
    )
}

fn sampler_description(env: &ServiceEnv<'_>, pointer: u32) -> D3D11_SAMPLER_DESC {
    match pipeline(env, pointer) {
        Some(PipelineState::Sampler(desc)) => *desc,
        _ => D3D11_SAMPLER_DESC {
            Filter: 0x15,
            AddressU: 3,
            AddressV: 3,
            AddressW: 3,
            MaxLOD: f32::MAX,
            ComparisonFunc: 1,
            ..Default::default()
        },
    }
}

#[derive(Default)]
struct ShaderViews {
    options: ViewOptions,
    writable: smallvec::SmallVec<[(u32, u32); 4]>,
}

#[derive(Default, PartialEq, Eq, Hash)]
struct ViewOptions {
    storage_formats: smallvec::SmallVec<[(u32, naga::StorageFormat); 2]>,
    storage_extents: smallvec::SmallVec<[(u32, [u32; 4]); 1]>,
    storage_slices: smallvec::SmallVec<[(u32, std::ops::Range<u32>); 1]>,
    alpha_uavs: u32,
    unbound_srvs: u128,
    unbound_uavs: u64,
    buffer_formats: smallvec::SmallVec<[(u32, naga::StorageFormat); 2]>,
    rgb_buffers: smallvec::SmallVec<[u32; 1]>,
    buffer_elements: smallvec::SmallVec<[(Register, u32, u32); 2]>,
}

impl ShaderViews {
    fn new(
        env: &ServiceEnv<'_>,
        snapshot: &Snapshot,
        stage: Stage,
        reflection: &Reflection,
    ) -> Result<Self, Error> {
        let mut views = Self::default();
        for binding in &reflection.bindings {
            let writable = binding.register == Register::UnorderedAccessView;
            let slot = match binding.register {
                Register::Resource => ViewSlot::srv(stage, binding.slot as usize),
                Register::UnorderedAccessView if stage == Stage::Compute => {
                    ViewSlot::cs_uav(binding.slot as usize)
                }
                Register::UnorderedAccessView => ViewSlot::om_uav(binding.slot as usize),
                _ => None,
            };
            let Some(view) = slot.and_then(|slot| snapshot.view(slot)) else {
                match binding.register {
                    Register::Resource if binding.slot < 128 => {
                        views.options.unbound_srvs |= 1u128 << binding.slot;
                    }
                    Register::UnorderedAccessView if binding.slot < 64 => {
                        views.options.unbound_uavs |= 1u64 << binding.slot;
                    }
                    _ => {}
                }
                continue;
            };
            if writable {
                let range = view.desc.subresources();
                if let super::Resource::Texture(texture) = description(env, view.resource)? {
                    views.writable.extend(
                        range.layers.clone().map(|layer| {
                            (view.resource, layer * texture.levels() + range.mips.start)
                        }),
                    );
                    let atomic = reflection
                        .atomic_bindings
                        .contains(&(binding.register, binding.slot));
                    if resource::storage_uses_buffer(
                        caps(env.ext).ok_or(Error::Device)?,
                        view.desc.format(),
                        atomic,
                    ) {
                        let extent = resource::LinearStorage::new(texture, &view.desc).extent;
                        views.options.storage_extents.push((binding.slot, extent));
                    } else if texture.kind() == TextureKind::D3 {
                        views
                            .options
                            .storage_slices
                            .push((binding.slot, view.desc.elements()));
                    }
                } else {
                    views.writable.push((view.resource, 0));
                }
            }
            if let BindingKind::Typed { dimension, .. } = binding.kind {
                if writable {
                    views
                        .options
                        .storage_formats
                        .push((binding.slot, storage_format(view.desc.format())?));
                    if view.desc.format() == 65 {
                        views.options.alpha_uavs |= 1 << binding.slot;
                    }
                } else if dimension == ResourceDimension::Buffer {
                    let (format, rgb) = resource::buffer_format(view.desc.format())?;
                    views.options.buffer_formats.push((binding.slot, format));
                    if rgb {
                        views.options.rgb_buffers.push(binding.slot);
                    }
                }
                if dimension == ResourceDimension::Buffer {
                    views.options.buffer_elements.push((
                        binding.register,
                        binding.slot,
                        view.desc.elements().len() as u32,
                    ));
                }
            }
        }
        Ok(views)
    }

    fn writes(
        &self,
        env: &ServiceEnv<'_>,
        writes: &mut smallvec::SmallVec<[(ResourceKey, bool); 4]>,
    ) {
        writes.extend(
            self.writable
                .iter()
                .map(|&(resource, mip)| (key(env, resource, mip), false)),
        );
    }
}

impl ViewOptions {
    fn options<'a>(&'a self, options: Options<'a>) -> Options<'a> {
        Options {
            storage_formats: &self.storage_formats,
            storage_extents: &self.storage_extents,
            storage_slices: &self.storage_slices,
            alpha_uavs: self.alpha_uavs,
            unbound_srvs: self.unbound_srvs,
            unbound_uavs: self.unbound_uavs,
            buffer_formats: &self.buffer_formats,
            rgb_buffers: &self.rgb_buffers,
            buffer_elements: &self.buffer_elements,
            ..options
        }
    }
}

#[derive(Default, PartialEq, Eq, Hash)]
struct Sampling {
    lods: smallvec::SmallVec<[TextureLod; 1]>,
    samplers: smallvec::SmallVec<[(u32, LodSampler); 4]>,
    border_samplers: smallvec::SmallVec<[BorderSampler; 2]>,
    border_textures: smallvec::SmallVec<[BorderTexture; 2]>,
    depths: smallvec::SmallVec<[u32; 2]>,
    depths24: smallvec::SmallVec<[u32; 1]>,
    color_comparison: smallvec::SmallVec<[u32; 1]>,
    unorm: smallvec::SmallVec<[(u32, [u8; 4]); 8]>,
    manual_filter: smallvec::SmallVec<[u32; 1]>,
    manual_samplers: smallvec::SmallVec<[BorderSampler; 1]>,
}

impl Sampling {
    fn new(
        env: &ServiceEnv<'_>,
        snapshot: &Snapshot,
        stage: Stage,
        reflection: &Reflection,
    ) -> Self {
        use crate::dxgi::formats::{Channel, Interpretation};
        if !reflection
            .bindings
            .iter()
            .any(|b| matches!(b.register, Register::Sampler | Register::Resource))
        {
            return Self::default();
        }
        let gpu_caps = caps(env.ext).unwrap();
        let mut state = Self::default();
        let mut candidate_samplers = smallvec::SmallVec::<[BorderSampler; SAMPLERS]>::new();
        for binding in &reflection.bindings {
            if binding.register != Register::Sampler {
                continue;
            }
            let slot = binding.slot;
            let sampler =
                sampler_description(env, snapshot.stages[stage as usize].samplers[slot as usize]);
            let round_mip = round_point_mip(sampler);
            let shader_bias = needs_shader_bias(gpu_caps, sampler);
            let lod = LodSampler {
                bias: sampler.MipLODBias,
                min: sampler.MinLOD,
                max: sampler.MaxLOD,
                max_anisotropy: if sampler.Filter & 0x40 == 0 {
                    1
                } else {
                    sampler.MaxAnisotropy as u16
                },
                round_mip,
                shader_bias,
                point: sampler.Filter == 0,
                linear_comparison: sampler.Filter & 0x184 == 0x84,
            };
            if reflection.lod_queries
                || lod.round_mip
                || (lod.shader_bias && lod.bias != 0.)
                || lod.point
                || lod.linear_comparison
            {
                state.samplers.push((slot, lod));
            }
            let filter = BorderSampler {
                slot,
                axes: [sampler.AddressU, sampler.AddressV, sampler.AddressW]
                    .map(|address| address == 4),
                color: sampler.BorderColor,
                linear: [0x10, 0x4, 0x1].map(|mask| sampler.Filter & mask != 0),
                lod,
                comparison: sampler.ComparisonFunc,
            };
            candidate_samplers.push(filter);
            if custom_border(sampler) {
                state.border_samplers.push(filter);
            }
        }
        let has_shader_bias = state
            .samplers
            .iter()
            .any(|(_, lod)| lod.shader_bias && lod.bias != 0.);
        for binding in &reflection.bindings {
            if binding.register != Register::Resource {
                continue;
            }
            let Some(view) =
                ViewSlot::srv(stage, binding.slot as usize).and_then(|slot| snapshot.view(slot))
            else {
                continue;
            };
            let minimum = context::owned(env, view.resource)
                .and_then(Object::min_lod)
                .unwrap_or(0.);
            let mips = &view.desc.subresources().mips;
            let minimum = minimum - mips.start as f32;
            let depth = view.desc.aspects().intersects(Aspects::DEPTH);
            let color_comparison = !cfg!(target_vendor = "apple")
                && !depth
                && reflection.comparison_textures.contains(&binding.slot);
            if color_comparison {
                state.color_comparison.push(binding.slot);
            }
            if resource::unfilterable_view(gpu_caps, view.desc.format(), depth) {
                state.manual_filter.push(binding.slot);
            }
            if depth {
                state.depths.push(binding.slot);
            }
            if view.desc.format() == 46 {
                state.depths24.push(binding.slot);
            }
            let format = crate::dxgi::formats::format_layout(view.desc.format());
            let lanes = |format: &crate::dxgi::formats::FormatLayout, lane: usize| {
                let channel = [Channel::R, Channel::G, Channel::B, Channel::A][lane];
                format.channels.iter().position(|&value| value == channel)
            };
            if !depth
                && let Some(format) = format
                && format.alignment == [1; 3]
            {
                let widths = std::array::from_fn(|lane| {
                    lanes(format, lane).map_or(0, |component| {
                        let bits = format.component_bits[component];
                        if format.interpretations[component] == Interpretation::Unorm && bits <= 16
                        {
                            bits
                        } else {
                            0
                        }
                    })
                });
                if widths != [0; 4] {
                    state.unorm.push((binding.slot, widths));
                }
            } else if view.desc.format() == 98 {
                state.unorm.push((binding.slot, [8; 4]));
            }
            if (color_comparison
                || !state.border_samplers.is_empty()
                || state.manual_filter.contains(&binding.slot)
                || (has_shader_bias
                    && (depth || reflection.comparison_textures.contains(&binding.slot))))
                && let Some(format) = format
            {
                let channels = std::array::from_fn(|lane| {
                    lanes(format, lane).map_or(BorderChannel::Missing, |component| {
                        let bits = format.component_bits[component];
                        match format.interpretations[component] {
                            _ if bits == 0 => BorderChannel::Missing,
                            Interpretation::Unorm => BorderChannel::Unorm(bits),
                            Interpretation::Snorm => BorderChannel::Snorm(bits),
                            _ => BorderChannel::Float,
                        }
                    })
                });
                state.border_textures.push(BorderTexture {
                    slot: binding.slot,
                    channels,
                });
            }
            if minimum > 0. {
                let format = format.unwrap();
                let default_alpha = if format.channels.contains(&Channel::A) {
                    0
                } else if matches!(
                    format.interpretations[0],
                    Interpretation::Uint | Interpretation::Sint
                ) {
                    1
                } else {
                    1f32.to_bits()
                };
                state.lods.push(TextureLod {
                    slot: binding.slot,
                    minimum,
                    last: mips.len() as u32 - 1,
                    default_alpha,
                });
            }
        }
        if !state.manual_filter.is_empty()
            || !state.color_comparison.is_empty()
            || (has_shader_bias
                && (!state.depths.is_empty() || !reflection.comparison_textures.is_empty()))
        {
            state.manual_samplers.extend(candidate_samplers);
        }
        state
    }

    fn options(&self) -> Options<'_> {
        Options {
            texture_lods: &self.lods,
            lod_samplers: &self.samplers,
            border_samplers: &self.border_samplers,
            border_textures: &self.border_textures,
            depth_textures: &self.depths,
            depth24_textures: &self.depths24,
            color_comparison: &self.color_comparison,
            exact_unorm: &self.unorm,
            manual_filter: &self.manual_filter,
            manual_samplers: &self.manual_samplers,
            ..Default::default()
        }
    }
}

fn custom_border(desc: D3D11_SAMPLER_DESC) -> bool {
    [desc.AddressU, desc.AddressV, desc.AddressW].contains(&4)
        && ![[0.; 4], [0., 0., 0., 1.], [1.; 4]].contains(&desc.BorderColor)
}

fn round_point_mip(desc: D3D11_SAMPLER_DESC) -> bool {
    matches!(desc.Filter, 0 | 0x14) && desc.MinLOD.fract() == 0. && desc.MaxLOD.fract() == 0.
}

fn needs_shader_bias(caps: &adv_gpu::Caps, desc: D3D11_SAMPLER_DESC) -> bool {
    round_point_mip(desc)
        || (desc.MipLODBias != 0.0
            && (desc.MipLODBias.abs() > caps.limits.max_sampler_lod_bias
                || f32::from((desc.MipLODBias * 256.).round() as i16).abs() / 256.0
                    > caps.limits.max_sampler_lod_bias))
}

fn sampler_desc(desc: D3D11_SAMPLER_DESC, mode: BindingKind, shader_bias: bool) -> r::SamplerDesc {
    let linear = |mask| {
        if desc.Filter & mask != 0 {
            r::Filter::Linear
        } else {
            r::Filter::Nearest
        }
    };
    let address = |value| match value {
        1 => r::Address::Repeat,
        2 => r::Address::Mirror,
        3 => r::Address::Clamp,
        4 => r::Address::Border,
        5 => r::Address::MirrorOnce,
        _ => unreachable!(),
    };
    let border = if desc.BorderColor == [1.; 4] {
        r::BorderColor::OpaqueWhite
    } else if desc.BorderColor == [0., 0., 0., 1.] {
        r::BorderColor::OpaqueBlack
    } else {
        r::BorderColor::TransparentBlack
    };
    let get_lod = |value: f32| (value * 256.).round() as u16;
    r::SamplerDesc {
        min: linear(0x10),
        mag: linear(0x4),
        mip: linear(0x1),
        address: [desc.AddressU, desc.AddressV, desc.AddressW].map(address),
        border,
        lod_bias: if shader_bias {
            0
        } else {
            (desc.MipLODBias * 256.).round() as i16
        },
        lod_min: get_lod(desc.MinLOD),
        lod_max: get_lod(desc.MaxLOD),
        anisotropy: if desc.Filter & 0x40 == 0 {
            1
        } else {
            desc.MaxAnisotropy as u8
        },
        compare: (mode == BindingKind::Sampler(SamplerMode::Comparison))
            .then(|| compare(desc.ComparisonFunc)),
    }
}

fn compare(value: i32) -> p::Compare {
    match value {
        1 => p::Compare::Never,
        2 => p::Compare::Less,
        3 => p::Compare::Equal,
        4 => p::Compare::LessEqual,
        5 => p::Compare::Greater,
        6 => p::Compare::NotEqual,
        7 => p::Compare::GreaterEqual,
        8 => p::Compare::Always,
        _ => unreachable!(),
    }
}
fn blend_factor(value: i32) -> p::Factor {
    match value {
        1 => p::Factor::Zero,
        2 => p::Factor::One,
        3 => p::Factor::Src,
        4 => p::Factor::OneMinusSrc,
        5 => p::Factor::SrcAlpha,
        6 => p::Factor::OneMinusSrcAlpha,
        7 => p::Factor::DstAlpha,
        8 => p::Factor::OneMinusDstAlpha,
        9 => p::Factor::Dst,
        10 => p::Factor::OneMinusDst,
        11 => p::Factor::SrcAlphaSaturated,
        14 | 20 => p::Factor::Constant,
        15 | 21 => p::Factor::OneMinusConstant,
        16 => p::Factor::Src1,
        17 => p::Factor::OneMinusSrc1,
        18 => p::Factor::Src1Alpha,
        19 => p::Factor::OneMinusSrc1Alpha,
        _ => unreachable!(),
    }
}
fn blend_component(src: i32, dst: i32, op: i32) -> p::BlendComponent {
    let op = match op {
        1 => p::BlendOp::Add,
        2 => p::BlendOp::Subtract,
        3 => p::BlendOp::ReverseSubtract,
        4 => p::BlendOp::Min,
        5 => p::BlendOp::Max,
        _ => unreachable!(),
    };
    p::BlendComponent {
        src: blend_factor(src),
        dst: blend_factor(dst),
        op,
    }
}
fn blend_color(
    desc: Option<D3D11_BLEND_DESC1>,
    slot: usize,
    view: ImageView,
    format: u32,
) -> ModernColor {
    let target = desc.map(|desc| {
        desc.RenderTarget[if desc.IndependentBlendEnable != 0 {
            slot
        } else {
            0
        }]
    });
    ModernColor {
        view,
        load: Load::Load,
        store: Store::Store,
        blend: target
            .filter(|target| target.BlendEnable != 0)
            .map(|target| {
                let mut rgb = blend_component(target.SrcBlend, target.DestBlend, target.BlendOp);
                let alpha = blend_component(
                    target.SrcBlendAlpha,
                    target.DestBlendAlpha,
                    target.BlendOpAlpha,
                );
                if format == 65 {
                    let alpha_to_red = |factor| match factor {
                        p::Factor::DstAlpha => p::Factor::Dst,
                        p::Factor::OneMinusDstAlpha => p::Factor::OneMinusDst,
                        p::Factor::SrcAlphaSaturated => p::Factor::One,
                        factor => factor,
                    };
                    rgb = p::BlendComponent {
                        src: alpha_to_red(alpha.src),
                        dst: alpha_to_red(alpha.dst),
                        op: alpha.op,
                    };
                } else if matches!(format, 88 | 93) {
                    let opaque = |factor| match factor {
                        p::Factor::DstAlpha => p::Factor::One,
                        p::Factor::OneMinusDstAlpha | p::Factor::SrcAlphaSaturated => {
                            p::Factor::Zero
                        }
                        factor => factor,
                    };
                    rgb.src = opaque(rgb.src);
                    rgb.dst = opaque(rgb.dst);
                }
                (rgb, alpha)
            }),
        write_mask: target.map_or(if format == 65 { 1 } else { 15 }, |target| {
            if format == 65 {
                target.RenderTargetWriteMask >> 3 & 1
            } else {
                target.RenderTargetWriteMask
            }
        }),
    }
}
fn depth_stencil(
    desc: Option<D3D11_DEPTH_STENCIL_DESC>,
    view: ImageView,
    aspects: Aspects,
    bias: bool,
) -> ModernDepth {
    let depth_write = aspects.intersects(Aspects::DEPTH)
        && desc.is_none_or(|desc| desc.DepthEnable != 0 && desc.DepthWriteMask != 0);
    let stencil = |desc: D3D11_DEPTH_STENCILOP_DESC| {
        let op = |value| match value {
            1 => p::StencilOp::Keep,
            2 => p::StencilOp::Zero,
            3 => p::StencilOp::Replace,
            4 => p::StencilOp::IncrementClamp,
            5 => p::StencilOp::DecrementClamp,
            6 => p::StencilOp::Invert,
            7 => p::StencilOp::IncrementWrap,
            8 => p::StencilOp::DecrementWrap,
            _ => unreachable!(),
        };
        p::StencilFace {
            compare: compare(desc.StencilFunc),
            fail: op(desc.StencilFailOp),
            depth_fail: op(desc.StencilDepthFailOp),
            pass: op(desc.StencilPassOp),
        }
    };
    ModernDepth {
        state: p::DepthStencil {
            format: view.format(),
            depth_compare: desc.map_or(p::Compare::Less, |desc| {
                if desc.DepthEnable != 0 {
                    compare(desc.DepthFunc)
                } else {
                    p::Compare::Always
                }
            }),
            depth_write,
            stencil: desc
                .filter(|desc| desc.StencilEnable != 0)
                .map(|desc| (stencil(desc.FrontFace), stencil(desc.BackFace))),
            stencil_read_mask: desc.map_or(255, |desc| desc.StencilReadMask),
            stencil_write_mask: if aspects.intersects(Aspects::STENCIL) {
                desc.map_or(255, |desc| desc.StencilWriteMask)
            } else {
                0
            },
            depth_bias: bias,
        },
        view,
        depth: (Load::Load, Store::Store),
        stencil: (Load::Load, Store::Store),
        read_only: !aspects.intersects(Aspects::DEPTH) && !aspects.intersects(Aspects::STENCIL),
    }
}

fn render(env: &mut ServiceEnv<'_>, indexed: bool, mut args: DrawRange) -> Result<(), Error> {
    if null_device(env)?
        || matches!(&args, DrawRange::Direct { vertices, instances, .. } if vertices.is_empty() || instances.is_empty())
    {
        return Ok(());
    }
    let (
        vertex,
        pixel,
        geometry,
        layout,
        topology_id,
        indices_binding,
        rs_state,
        om_blend,
        om_depth_stencil,
        om_sample_mask,
        om_stencil_reference,
        om_blend_factor,
        predicate_ptr,
        predicate_value,
        raster_stream,
        so_declarations,
        declared_streams,
        rtv_specs,
        dsv_spec,
        tessellation,
    ) = {
        let snapshot = context::groups(env)?;
        let vertex = snapshot.stages[Stage::Vertex as usize].shader;
        if vertex == 0 {
            return Ok(());
        }
        let pixel = snapshot.stages[Stage::Pixel as usize].shader;
        let geometry = snapshot.stages[Stage::Geometry as usize].shader;
        let so = bound_shader(env, snapshot, Stage::Geometry)
            .and_then(|shader| shader.stream_output.as_ref());
        let (raster_stream, so_declarations, declared_streams): (_, Vec<_>, _) =
            if let Some(so) = so {
                let missing =
                    so.targets
                        .iter()
                        .zip(snapshot.so.buffers)
                        .fold(0, |mask, (target, buffer)| match target {
                            Some(target) if buffer == 0 => mask | (1u32 << target.stream),
                            _ => mask,
                        });
                let targets = so
                    .targets
                    .iter()
                    .zip(snapshot.so.buffers)
                    .filter_map(|(target, buffer)| {
                        let target = target
                            .as_ref()
                            .filter(|target| missing & (1 << target.stream) == 0)?;
                        Some((
                            buffer,
                            expand::StreamOutput {
                                stream: target.stream,
                                elements: target.elements.clone(),
                            },
                        ))
                    })
                    .collect();
                let declared = so
                    .targets
                    .iter()
                    .flatten()
                    .fold(0, |mask, target| mask | (1u32 << target.stream));
                (so.rasterized, targets, declared)
            } else {
                (Some(0), Vec::new(), 0)
            };
        let topology_id = snapshot.ia.topology;
        let tessellation = if (33..=64).contains(&topology_id) {
            let Some(hull) = bound_shader(env, snapshot, Stage::Hull) else {
                return Ok(());
            };
            let Some(domain) = bound_shader(env, snapshot, Stage::Domain) else {
                return Ok(());
            };
            let layout =
                expand::Tessellation::new(hull.module(), domain.module()).map_err(shader_error)?;
            if layout.input_points != topology_id - 32 {
                return Err(Error::InvalidArgument);
            }
            Some(layout)
        } else {
            None
        };
        let mut rtv_specs = smallvec::SmallVec::<[(usize, u32, u32); RENDER_TARGETS]>::new();
        for slot in 0..RENDER_TARGETS {
            if let Some(bound) = snapshot.view(ViewSlot::rtv(slot).unwrap()) {
                rtv_specs.push((slot, bound.pointer, bound.desc.format()));
            }
        }
        let dsv_spec = snapshot
            .view(ViewSlot::DSV)
            .map(|bound| (bound.pointer, bound.desc.writable_aspects()));
        (
            vertex,
            pixel,
            geometry,
            snapshot.ia.layout,
            topology_id,
            snapshot.ia.indices,
            snapshot.rs.state,
            snapshot.om.blend,
            snapshot.om.depth_stencil,
            snapshot.om.sample_mask,
            snapshot.om.stencil_reference,
            snapshot.om.blend_factor,
            snapshot.predication.predicate,
            snapshot.predication.value,
            raster_stream,
            so_declarations,
            declared_streams,
            rtv_specs,
            dsv_spec,
            tessellation,
        )
    };
    let stream_statistics = if declared_streams == 0 {
        None
    } else {
        queries::stream_queries(env)?
    };
    let counted_streams = if stream_statistics.is_some() {
        declared_streams
    } else {
        0
    };
    let statistics_active = queries::active_statistics(env)?;
    let bound_predicate = queries::predicate(env, predicate_ptr);
    let raster = match pipeline(env, rs_state) {
        Some(PipelineState::Rasterizer(desc)) => *desc,
        _ => D3D11_RASTERIZER_DESC1 {
            FillMode: 3,
            CullMode: 3,
            DepthClipEnable: 1,
            ..Default::default()
        },
    };
    let blend = match pipeline(env, om_blend) {
        Some(PipelineState::Blend(desc)) => Some(**desc),
        _ => None,
    };
    let depth = match pipeline(env, om_depth_stencil) {
        Some(PipelineState::DepthStencil(desc)) => Some(*desc),
        _ => None,
    };
    let (topology, input_topology, input_vertices, step, flip_winding) = match topology_id {
        0 => return Ok(()),
        33..=64 => {
            let layout = tessellation.unwrap();
            let topology = match layout.topology {
                expand::Topology::Point => p::Topology::Points,
                expand::Topology::Line => p::Topology::Lines,
                expand::Topology::Triangle => p::Topology::Triangles,
            };
            (
                topology,
                layout.topology,
                layout.topology.vertices(),
                layout.input_points,
                false,
            )
        }
        1 => (p::Topology::Points, expand::Topology::Point, 1, 1, false),
        2 => (p::Topology::Lines, expand::Topology::Line, 2, 2, false),
        3 => (p::Topology::LineStrip, expand::Topology::Line, 2, 1, false),
        4 => (
            p::Topology::Triangles,
            expand::Topology::Triangle,
            3,
            3,
            false,
        ),
        5 => (
            p::Topology::TriangleStrip,
            expand::Topology::Triangle,
            3,
            1,
            true,
        ),
        10 => (p::Topology::Lines, expand::Topology::Line, 4, 4, false),
        11 => (p::Topology::LineStrip, expand::Topology::Line, 4, 1, false),
        12 => (
            p::Topology::Triangles,
            expand::Topology::Triangle,
            6,
            6,
            false,
        ),
        13 => (
            p::Topology::TriangleStrip,
            expand::Topology::Triangle,
            6,
            2,
            true,
        ),
        _ => return Err(Error::InvalidArgument),
    };
    let mut colors = smallvec::SmallVec::<[ModernColor; RENDER_TARGETS]>::new();
    let mut color_slots = 0;
    let mut alpha_targets = 0;
    let mut writes = smallvec::SmallVec::<[(ResourceKey, bool); 4]>::new();
    let mut reads = smallvec::SmallVec::<[ResourceKey; 8]>::new();
    for (slot, pointer, format) in rtv_specs {
        let (view, key) = image_view(env, pointer, ViewKind::RenderTarget)?;
        colors.push(blend_color(blend, slot, view, format));
        if format == 65 {
            alpha_targets |= 1 << slot;
        }
        color_slots |= 1 << slot;
        writes.push((key, false));
    }
    let bias = raster.DepthBias != 0 || raster.SlopeScaledDepthBias != 0.;
    let depth = dsv_spec
        .map(|(pointer, writable_aspects)| {
            let (view, key) = image_view(env, pointer, ViewKind::DepthStencil)?;
            let split = view.image().desc().format.has_stencil();
            let depth = depth_stencil(depth, view, writable_aspects, bias);
            let mut uses = |aspect, writes_it| {
                let key = ResourceKey(key.0, key.1, aspect);
                if writes_it {
                    writes.push((key, false));
                } else {
                    reads.push(key);
                }
            };
            uses(if split { DEPTH } else { 0 }, depth.state.depth_write);
            if split && depth.state.stencil.is_some() {
                uses(STENCIL, depth.state.stencil_write_mask != 0);
            }
            Ok::<_, Error>(depth)
        })
        .transpose()?;
    let (viewport_index, raster_stream, extent, samples, layer_count, raster_bins, mut scissor) = {
        let snapshot = context::groups(env)?;
        let (viewport_index, layer_index) = raster_stream
            .and_then(|stream| {
                let shader = bound_shader(env, snapshot, Stage::Geometry)?;
                (shader.module().stage == crate::shader::ir::Stage::Geometry).then(|| {
                    let writes_index = |system_value| {
                        shader.reflection().signatures.output.iter().any(|entry| {
                            entry.stream == stream && entry.system_value == system_value
                        })
                    };
                    (
                        writes_index(SystemValue::ViewportArrayIndex),
                        writes_index(SystemValue::RenderTargetArrayIndex),
                    )
                })
            })
            .unwrap_or_default();
        let raster_stream = raster_stream.filter(|_| {
            snapshot.rs.viewport_count != 0
                && (pixel != 0
                    || depth.as_ref().is_some_and(|depth| {
                        depth.state.depth_compare != p::Compare::Always
                            || depth.state.depth_write
                            || depth.state.stencil.is_some()
                    }))
        });
        let viewport_count = if viewport_index {
            snapshot.rs.viewport_count
        } else {
            snapshot.rs.viewport_count.min(1)
        };
        let viewports = &snapshot.rs.viewports[..viewport_count];
        let (extent, samples) = if raster_stream.is_none() {
            (extent_rect([1, 1, 1]), 1)
        } else {
            match colors
                .first()
                .map(|color| &color.view)
                .or_else(|| depth.as_ref().map(|depth| &depth.view))
            {
                Some(attachment) => (view_rect(attachment), attachment.image().desc().samples),
                None => {
                    let extent = viewports.iter().fold(Rect::default(), |area, vp| {
                        area.union(extent_rect([
                            (vp.TopLeftX + vp.Width).ceil() as u32,
                            (vp.TopLeftY + vp.Height).ceil() as u32,
                            1,
                        ]))
                    });
                    (extent, 1)
                }
            }
        };
        let mut layer_count = 1;
        if layer_index {
            layer_count = (0..RENDER_TARGETS)
                .filter_map(|slot| snapshot.view(ViewSlot::rtv(slot).unwrap()))
                .chain(snapshot.view(ViewSlot::DSV))
                .map(|bound| bound.desc.attachment_layers().len())
                .min()
                .unwrap_or(1);
        }
        let mut raster_bins = smallvec::SmallVec::<[(Bin, [f32; 6], Rect); 1]>::new();
        let mut scissor = Rect::default();
        if raster_stream.is_some() {
            for (index, vp) in viewports.iter().enumerate() {
                let bounds = if raster.ScissorEnable == 0 {
                    extent
                } else if index < snapshot.rs.scissor_count {
                    let raw = snapshot.rs.scissors[index];
                    Rect {
                        x: raw.left.max(0) as u32,
                        y: raw.top.max(0) as u32,
                        w: raw.right.saturating_sub(raw.left.max(0)).max(0) as u32,
                        h: raw.bottom.saturating_sub(raw.top.max(0)).max(0) as u32,
                    }
                    .clipped(extent)
                } else {
                    Rect::default()
                };
                if vp.Width <= 0. || vp.Height <= 0. || bounds.empty() {
                    continue;
                }
                scissor = scissor.union(bounds);
                let viewport = [
                    vp.TopLeftX,
                    vp.TopLeftY,
                    vp.Width,
                    vp.Height,
                    vp.MinDepth,
                    vp.MaxDepth,
                ];
                for layer in 0..layer_count {
                    raster_bins.push((
                        Bin {
                            viewport: index as u16,
                            first_layer: layer as u16,
                            layers: 1,
                        },
                        viewport,
                        bounds,
                    ));
                }
            }
        }
        (
            viewport_index,
            raster_stream,
            extent,
            samples,
            layer_count,
            raster_bins,
            scissor,
        )
    };
    let raster_stream = raster_stream.filter(|_| !raster_bins.is_empty());
    if raster_stream.is_none() {
        if so_declarations.is_empty() && counted_streams == 0 && !statistics_active {
            return Ok(());
        }
        writes.clear();
        scissor = extent;
    }
    let mut stream_targets = Vec::new();
    let mut stream_output = Vec::new();
    for (pointer, declaration) in so_declarations {
        let desc = description(env, pointer)?;
        let Resource::Buffer(buffer) = desc else {
            unreachable!()
        };
        let Backing::Buffer(native) = backing(env, pointer, desc)? else {
            unreachable!()
        };
        stream_targets.push((
            BufferRange {
                buffer: native,
                range: 0..u64::from(buffer.size()),
            },
            stream_cursor(env, pointer)?,
        ));
        writes.push((key(env, pointer, 0), false));
        stream_output.push(declaration);
    }
    let indexed_strip = indexed && step < input_vertices && tessellation.is_none();
    // Keep the unmasked pipeline and ignore bits beyond the attachment's sample count.
    let active_samples = u32::MAX >> (u32::BITS - samples);
    let sample_mask = if raster_stream.is_some() {
        om_sample_mask | !active_samples
    } else {
        u32::MAX
    };
    let metal_mask = if cfg!(target_vendor = "apple") {
        sample_mask
    } else {
        u32::MAX
    };
    let mut captured = 0;
    let (index, indices, index_offset, index_len, vertices) = if indexed {
        let strip = matches!(
            topology,
            p::Topology::LineStrip | p::Topology::TriangleStrip
        );
        let index = ensure_index(env, indices_binding, &mut args, strip, &mut captured)?;
        reads.push(key(env, indices_binding.buffer, 0));
        (
            Some(index.binding),
            Some(index.storage),
            index.offset,
            index.len,
            index.vertices,
        )
    } else if let DrawRange::Direct { vertices, .. } = &args {
        (None, None, 0, 0, Some(vertices.clone()))
    } else {
        (None, None, 0, 0, None)
    };
    let mut stream_buffers = [0u32; STREAMS];
    let (
        vertex_shader,
        pixel_shader,
        mut vertex_bindings,
        fragment_bindings,
        geometry_bindings,
        hull_bindings,
        domain_bindings,
        expansion,
        captures,
        fetches,
        alpha_to_coverage,
        inexact_sample_mask,
        placement,
    ) = {
        let (
            vertex,
            pixel,
            vertex_code,
            pixel_code,
            vertex_reflection,
            geometry_reflection,
            hull_reflection,
            domain_reflection,
            expanded,
            captures,
            fetches,
            alpha_to_coverage,
            inexact_sample_mask,
            placement,
            needs_indirect_readback,
        ) = {
            let snapshot = context::groups(env)?;
            let execution = env
                .ext
                .get::<State>()
                .execution
                .as_ref()
                .ok_or(Error::Device)?;
            let caps = execution.gpu.device().caps();
            let mut cache = device_state(env)?.variants.borrow_mut();
            let vertex_shader =
                bound_shader(env, snapshot, Stage::Vertex).ok_or(Error::InvalidArgument)?;
            let pixel_shader =
                raster_stream.and_then(|_| bound_shader(env, snapshot, Stage::Pixel));
            let alpha_to_coverage = blend.is_some_and(|blend| blend.AlphaToCoverageEnable != 0)
                && pixel_shader.is_some_and(|shader| {
                    !shader
                        .reflection()
                        .signatures
                        .output
                        .iter()
                        .any(|e| e.system_value == SystemValue::Coverage)
                });
            let reflection = vertex_shader.reflection();
            let pixel_reflection =
                pixel_shader.map(|shader| (u64::from(pixel), shader.reflection()));
            let input_layout = context::owned(env, layout).and_then(Object::input_layout);
            let mut fetches = smallvec::SmallVec::<[VertexFetch; 8]>::new();
            let mut captures: [Option<Range<u32>>; STREAMS] = std::array::from_fn(|_| None);
            let mut has_instanced_input = false;
            for input in &reflection.signatures.input {
                if input.system_value == SystemValue::InstanceId {
                    has_instanced_input = true;
                    continue;
                }
                if input.system_value != SystemValue::None {
                    continue;
                }
                let entry = input_layout.and_then(|layout| {
                    layout.element(input.semantic.as_bytes(), input.semantic_index)
                });
                let Some(entry) = entry else { continue };
                if matches!(entry.rate, InputRate::Instance(_)) {
                    has_instanced_input = true;
                }
                let bound = snapshot.ia.vertices[entry.slot];
                if bound.buffer == 0 {
                    continue;
                }
                stream_buffers[entry.slot] = bound.buffer;
                let fetch = VertexFetch {
                    layout: FetchLayout {
                        register: input.register,
                        mask: input.mask,
                        stream: entry.slot as u32,
                        step: match entry.rate {
                            InputRate::Vertex => InputStep::Vertex,
                            InputRate::Instance(rate) => InputStep::Instance(rate),
                        },
                        format: vertex_format(entry.format)?,
                    },
                    offset: bound
                        .offset
                        .checked_add(entry.offset)
                        .ok_or(Error::InvalidArgument)?,
                    stride: bound.stride,
                };
                let desc = description(env, bound.buffer)?;
                let Resource::Buffer(buffer) = desc else {
                    return Err(Error::InvalidArgument);
                };
                if captures_shadow(env, bound.buffer, desc) {
                    let range = vertex_capture(fetch, buffer.size(), &args, vertices.as_ref());
                    if !range.is_empty() {
                        let captured = captures[entry.slot].get_or_insert_with(|| range.clone());
                        captured.start = captured.start.min(range.start);
                        captured.end = captured.end.max(range.end);
                    }
                }
                fetches.push(fetch);
            }
            for fetch in &mut fetches {
                if let Some(range) = &captures[fetch.layout.stream as usize] {
                    fetch.offset = fetch.offset.wrapping_sub(range.start);
                }
            }
            let geometry_shader = bound_shader(env, snapshot, Stage::Geometry)
                .filter(|shader| shader.module().stage == crate::shader::ir::Stage::Geometry);
            let (hull_shader, domain_shader) = if tessellation.is_some() {
                (
                    bound_shader(env, snapshot, Stage::Hull),
                    bound_shader(env, snapshot, Stage::Domain),
                )
            } else {
                (None, None)
            };
            let (producer_stage, producer_shader) = if let Some(shader) = geometry_shader {
                (Stage::Geometry, shader)
            } else if let Some(shader) = domain_shader {
                (Stage::Domain, shader)
            } else {
                (Stage::Vertex, vertex_shader)
            };
            let producer = producer_shader.reflection();
            let clip_components = producer
                .signatures
                .output
                .iter()
                .filter(|element| element.system_value == SystemValue::ClipDistance)
                .map(|element| element.mask.count_ones() as u8)
                .sum();
            let facts = DrawFacts {
                fragment: pixel_reflection,
                clip_components,
                producer_identity: Some(u64::from(if geometry == 0 { vertex } else { geometry })),
                alpha_to_coverage,
                emulated_sample_mask: metal_mask != u32::MAX,
                raster_samples: samples,
                wireframe: raster.FillMode == 2,
                geometry: geometry_shader.is_some(),
                tessellated: tessellation.is_some(),
                stream_output: !stream_output.is_empty() || counted_streams != 0,
                rasterization_disabled: raster_stream.is_none(),
                statistics: statistics_active,
                software_statistics: pixel_shader.is_none(),
                viewport_count: if viewport_index { VIEWPORTS as u32 } else { 1 },
                layer_count: layer_count as u32,
                ..Default::default()
            };
            let variant = Variant::select(reflection, &facts, caps);
            let expand = variant.pulled()
                || input_vertices > input_topology.vertices()
                || raster_stream.is_none()
                || (statistics_active && indexed_strip);
            let facts = DrawFacts {
                software_statistics: facts.software_statistics || expand,
                ..facts
            };
            let variant = Variant::select(reflection, &facts, caps);
            let views = ShaderViews::new(env, snapshot, Stage::Vertex, reflection)?;
            views.writes(env, &mut writes);
            let vertex_input = StageInput {
                shader: ShaderIdentity::new(snapshot, Stage::Vertex, vertex_shader),
                variant,
                options: StageOptions {
                    raster_samples: samples,
                    sampling: Sampling::new(env, snapshot, Stage::Vertex, reflection),
                    views: views.options,
                    ..Default::default()
                },
            };
            let fragment_identity =
                pixel_shader.map(|shader| ShaderIdentity::new(snapshot, Stage::Pixel, shader));
            let mut vertex_input = Some(vertex_input);
            let mut needs_indirect_readback = None;
            let expanded = if expand {
                let (first, count, base_vertex, first_instance, instance_count, indirect) =
                    match &args {
                        DrawRange::Direct {
                            vertices,
                            instances,
                            base_vertex,
                        } => (
                            vertices.start,
                            vertices.len() as u32,
                            *base_vertex,
                            instances.start,
                            instances.len() as u32,
                            None,
                        ),
                        DrawRange::Indirect(arguments, _, automatic) => {
                            let (vertices, instances) = if let Some(vertices) = automatic {
                                (*vertices, 1)
                            } else {
                                let index_extent = index.as_ref().map(|(_, format)| {
                                    let stride = if *format == IndexFormat::U32 { 4 } else { 2 };
                                    index_len / stride
                                });
                                let instance_invariant = !has_instanced_input
                                    && !statistics_active
                                    && execution.active_queries.is_empty()
                                    && stream_output.is_empty()
                                    && counted_streams == 0
                                    && !alpha_to_coverage
                                    && colors.iter().all(|c| c.blend.is_none())
                                    && depth.as_ref().is_none_or(|d| {
                                        d.state.stencil.is_none()
                                            && !(d.state.depth_write
                                                && d.state.depth_compare == p::Compare::NotEqual)
                                    })
                                    && [
                                        Some(vertex_shader),
                                        hull_shader,
                                        domain_shader,
                                        geometry_shader,
                                        pixel_shader,
                                    ]
                                    .into_iter()
                                    .flatten()
                                    .all(|shader| !shader.reflection().writes_uav());
                                match indirect_bounds(
                                    env,
                                    snapshot,
                                    &fetches,
                                    index_extent,
                                    instance_invariant,
                                )? {
                                    Some(limits) => limits,
                                    None => {
                                        needs_indirect_readback = Some(arguments.clone());
                                        (0, 0)
                                    }
                                }
                            };
                            (
                                0,
                                vertices,
                                0,
                                0,
                                instances,
                                Some((arguments.range.start / 4) as u32),
                            )
                        }
                    };
                if needs_indirect_readback.is_some() {
                    None
                } else {
                    let assembly = expand::Assembly {
                        count_statistics: statistics_active,
                        predicate: bound_predicate.as_ref().map(|_| !predicate_value),
                        indirect: indirect.is_some(),
                        index: index.as_ref().map(|(_, format)| expand::IndexInput {
                            wide: *format == IndexFormat::U32,
                        }),
                        step,
                        flip_winding,
                    };
                    let primitives_per_instance = assembly.primitives(
                        count,
                        tessellation.map_or(input_vertices, |layout| layout.input_points),
                    );
                    let primitives = primitives_per_instance
                        .checked_mul(instance_count)
                        .ok_or(Error::InvalidArgument)?;
                    if primitives == 0 {
                        return Ok(());
                    }
                    let parameters = DrawParameters {
                        first,
                        base_vertex: base_vertex as u32,
                        first_instance,
                        primitives: primitives_per_instance,
                        index_offset,
                        count,
                        argument_word: indirect.unwrap_or_default(),
                        instances: instance_count,
                    };
                    let mut stage_input = |shader: Option<&crate::d3d11::desc::Shader>, stage| {
                        shader
                            .map(|shader| {
                                let reflection = shader.reflection();
                                let views = ShaderViews::new(env, snapshot, stage, reflection)?;
                                views.writes(env, &mut writes);
                                Ok::<_, Error>(StageInput {
                                    shader: ShaderIdentity::new(snapshot, stage, shader),
                                    variant: Variant::select(
                                        reflection,
                                        &DrawFacts {
                                            storage_formats: &views.options.storage_formats,
                                            ..facts
                                        },
                                        caps,
                                    ),
                                    options: StageOptions {
                                        sampling: Sampling::new(env, snapshot, stage, reflection),
                                        views: views.options,
                                        ..Default::default()
                                    },
                                })
                            })
                            .transpose()
                    };
                    let key = ExpansionKey {
                        vertex: vertex_input.take().unwrap(),
                        geometry: stage_input(geometry_shader, Stage::Geometry)?,
                        hull: stage_input(hull_shader, Stage::Hull)?,
                        domain: stage_input(domain_shader, Stage::Domain)?,
                        fetches: fetches.iter().map(|fetch| fetch.layout).collect(),
                        assembly,
                        tessellation,
                        topology: input_topology,
                        input_vertices,
                        raster: raster_stream.map(|stream| RasterKey {
                            bins: raster_bins
                                .iter()
                                .map(|(bin, _, _)| {
                                    Variant::select(
                                        producer,
                                        &DrawFacts { bin: *bin, ..facts },
                                        caps,
                                    )
                                })
                                .collect(),
                            fragment: fragment_identity.clone(),
                            stream,
                            cull: match raster.CullMode {
                                1 => expand::Cull::None,
                                2 => expand::Cull::Front,
                                3 => expand::Cull::Back,
                                _ => unreachable!(),
                            },
                            front_ccw: raster.FrontCounterClockwise != 0,
                            depth_clip: raster.DepthClipEnable != 0,
                        }),
                        stream_shader: geometry,
                        stream_output,
                        stream_statistics: counted_streams,
                    };
                    let programs = cached(&mut cache.expansion, key, execution, |key| {
                        let vertex = key.vertex.expansion(vertex_shader);
                        let hs;
                        let ds;
                        let source = if let Some(layout) = key.tessellation {
                            hs = key.hull.as_ref().unwrap().expansion(hull_shader.unwrap());
                            ds = key
                                .domain
                                .as_ref()
                                .unwrap()
                                .expansion(domain_shader.unwrap());
                            expand::Source::Tessellated {
                                vertex,
                                hull: &hs,
                                domain: &ds,
                                fetches: &key.fetches,
                                assembly: key.assembly,
                                layout,
                            }
                        } else {
                            expand::Source::InputAssembler {
                                shader: vertex,
                                fetches: &key.fetches,
                                assembly: key.assembly,
                            }
                        };
                        let bins: Vec<_> =
                            key.raster.iter().flat_map(|raster| &raster.bins).collect();
                        expand::Plan {
                            source,
                            topology: key.topology,
                            input_vertices: key.input_vertices,
                            geometry: key
                                .geometry
                                .as_ref()
                                .zip(geometry_shader)
                                .map(|(input, shader)| input.expansion(shader)),
                            raster: key.raster.as_ref().map(|raster| expand::Raster {
                                bins: &bins,
                                fragment: pixel_reflection.map(|(_, reflection)| reflection),
                                stream: raster.stream,
                                cull: raster.cull,
                                front_ccw: raster.front_ccw,
                                depth_clip: raster.depth_clip,
                            }),
                            stream_output: &key.stream_output,
                            stream_statistics: key.stream_statistics,
                        }
                        .emit()
                        .map(std::rc::Rc::new)
                        .map_err(shader_error)
                    })?;
                    Some((programs, primitives, parameters))
                }
            } else {
                None
            };
            if needs_indirect_readback.is_some() {
                (
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    captures,
                    fetches,
                    false,
                    false,
                    None,
                    needs_indirect_readback,
                )
            } else {
                let (pixel, pixel_code, inexact_sample_mask) = if let Some(shader) =
                    pixel_shader.filter(|_| metal_mask & active_samples != 0)
                {
                    let views = ShaderViews::new(env, snapshot, Stage::Pixel, shader.reflection())?;
                    views.writes(env, &mut writes);
                    let variant = Variant::select(
                        shader.reflection(),
                        &DrawFacts {
                            storage_formats: &views.options.storage_formats,
                            ..facts
                        },
                        caps,
                    );
                    let reflection = shader.reflection();
                    let writes_uav = reflection.writes.keys().any(|&(register, slot)| {
                        register == Register::UnorderedAccessView
                            && slot.is_none_or(|s| {
                                s >= 64 || views.options.unbound_uavs & (1u64 << s) == 0
                            })
                    });
                    let inexact_sample_mask = metal_mask != u32::MAX
                        && (variant.early_tests() && depth.is_some()
                            || samples > 1 && {
                                let reads_coverage = reflection
                                    .reads
                                    .contains_key(&(Register::InputCoverageMask, Some(0)));
                                writes_uav
                                    || reads_coverage
                                        && (metal_mask & active_samples).count_ones() > 1
                            });
                    let key = FragmentKey {
                        input: StageInput {
                            shader: fragment_identity.clone().unwrap(),
                            variant,
                            options: StageOptions {
                                raster_samples: samples,
                                raster_sample_mask: metal_mask,
                                alpha_targets,
                                image_atomics: true,
                                sampling: Sampling::new(env, snapshot, Stage::Pixel, reflection),
                                views: views.options,
                            },
                        },
                        expanded: expanded.as_ref().map(|(programs, ..)| {
                            (
                                ShaderIdentity::new(snapshot, producer_stage, producer_shader),
                                programs.fragment_layout(),
                            )
                        }),
                    };
                    let translated = cached(&mut cache.fragment, key, execution, |key| {
                        let input = &key.input;
                        let options = input.options.wgsl();
                        let code = if let Some((programs, ..)) = &expanded {
                            programs.fragment_code(
                                shader.module(),
                                &input.variant,
                                producer,
                                options,
                            )
                        } else {
                            wgsl::emit_variant(shader.module(), &input.variant, None, options)
                        }
                        .map_err(shader_error)?;
                        Translated::new(code, adv_gpu::shader::Stage::Fragment)
                            .map(std::rc::Rc::new)
                    })?;
                    (
                        Some(translated.shader.clone()),
                        Some(translated),
                        inexact_sample_mask,
                    )
                } else if metal_mask != u32::MAX {
                    // Depth-only draws still need a mask output. An empty mask also
                    // suppresses the guest shader's side effects.
                    let shader = cached(&mut cache.masks, metal_mask, execution, |mask| {
                        let source = format!(
                            "@fragment fn fragment_main() -> @builtin(sample_mask) u32 {{ return {mask}u; }}"
                        );
                        let id = xxhash_rust::xxh3::xxh3_64(source.as_bytes());
                        Ok(Arc::new(ModernShader::wgsl(
                            id,
                            &source,
                            "fragment_main",
                            adv_gpu::shader::Stage::Fragment,
                        )?))
                    })?;
                    (Some(shader), None, false)
                } else {
                    (None, None, false)
                };
                let mut vertex_code = None;
                let mut vertex_reflection = None;
                let mut geometry_reflection = None;
                let mut hull_reflection = None;
                let mut domain_reflection = None;
                let mut placement = None;
                let vertex = if let Some((programs, ..)) = &expanded {
                    vertex_reflection = Some(vertex_shader.reflection_handle());
                    geometry_reflection =
                        geometry_shader.map(crate::d3d11::desc::Shader::reflection_handle);
                    if programs.tessellation_stages().is_some() {
                        hull_reflection = Some(hull_shader.unwrap().reflection_handle());
                        domain_reflection = Some(domain_shader.unwrap().reflection_handle());
                    }
                    None
                } else {
                    let key = VertexKey {
                        input: vertex_input.unwrap(),
                        fragment: fragment_identity,
                        fetches: fetches.iter().map(|fetch| fetch.layout).collect(),
                        start: args.start(indexed),
                    };
                    let translated = cached(&mut cache.vertex, key, execution, |key| {
                        let code = pulled::vertex(
                            vertex_shader.module(),
                            &key.input.variant,
                            pixel_reflection.map(|(_, reflection)| reflection),
                            key.input.options.wgsl(),
                            &key.fetches,
                            key.start,
                        )
                        .map_err(shader_error)?;
                        Translated::new(code, adv_gpu::shader::Stage::Vertex).map(std::rc::Rc::new)
                    })?;
                    if execution.recording.observes()
                        && vertex_shader.specialization.is_none()
                        && let DrawRange::Direct { instances, .. } = &args
                        && instances.len() == 1
                        && let Some(vertices) = vertices.clone()
                        && vertices.len() <= Placement::VERTICES
                        && let Some(program) = vertex_shader.placement(false)
                    {
                        let sampled = pixel_shader
                            .map(|shader| sampled_targets(env, snapshot, vertex_shader, shader))
                            .unwrap_or_default();
                        let varyings = (!sampled.is_empty())
                            .then(|| vertex_shader.placement(true).cloned())
                            .flatten();
                        placement = Some(Placement {
                            sampled,
                            varyings,
                            program: program.clone(),
                            vertices,
                            instance: instances.start,
                            fetches: fetches.iter().copied().collect(),
                            constants: (translated.code.locations.iter())
                                .filter(|location| location.register == Register::ConstantBuffer)
                                .map(|location| (location.slot, location.binding))
                                .collect(),
                        });
                    }
                    let shader = translated.shader.clone();
                    vertex_code = Some(translated);
                    Some(shader)
                };
                (
                    vertex,
                    pixel,
                    vertex_code,
                    pixel_code,
                    vertex_reflection,
                    geometry_reflection,
                    hull_reflection,
                    domain_reflection,
                    expanded,
                    captures,
                    fetches,
                    alpha_to_coverage && metal_mask & active_samples != 0,
                    inexact_sample_mask,
                    placement,
                    None,
                )
            }
        };
        if let Some(arguments) = needs_indirect_readback {
            let direct = read_indirect_draw(env, &arguments, indexed)?;
            return render(env, indexed, direct);
        }
        let mut tessellation_bindings = None;
        let (vertex_slots, gs_slots) = if let Some((programs, ..)) = &expanded {
            let vertex_source = if let Some((vertex, hull)) = programs.tessellation_stages() {
                tessellation_bindings = Some((
                    (
                        hull_reflection.as_deref().unwrap(),
                        hull.bindings.as_slice(),
                        hull.counters.as_slice(),
                    ),
                    (
                        domain_reflection.as_deref().unwrap(),
                        programs.source.bindings.as_slice(),
                        programs.source.counters.as_slice(),
                    ),
                ));
                vertex
            } else {
                &programs.source
            };
            (
                (
                    vertex_reflection.as_deref().unwrap(),
                    vertex_source.bindings.as_slice(),
                    vertex_source.counters.as_slice(),
                ),
                geometry_reflection.as_deref().map(|reflection| {
                    (
                        reflection,
                        programs.primitive.bindings.as_slice(),
                        programs.primitive.counters.as_slice(),
                    )
                }),
            )
        } else {
            (bindings(&vertex_code.as_ref().unwrap().code), None)
        };
        let mut bind =
            |stage, layout| slots_for(env, stage, layout, &mut reads, &mut writes, &mut captured);
        let vertex_bindings = bind(Stage::Vertex, vertex_slots)?;
        let geometry_bindings = gs_slots
            .map(|layout| bind(Stage::Geometry, layout))
            .transpose()?
            .unwrap_or_default();
        let (hull, domain) = if let Some((hull, domain)) = tessellation_bindings {
            (bind(Stage::Hull, hull)?, bind(Stage::Domain, domain)?)
        } else {
            (SlotBindings::default(), SlotBindings::default())
        };
        let fragment = pixel_code
            .as_ref()
            .map(|code| bind(Stage::Pixel, bindings(&code.code)))
            .transpose()?
            .unwrap_or_default();
        (
            vertex,
            pixel,
            vertex_bindings,
            fragment,
            geometry_bindings,
            hull,
            domain,
            expanded,
            captures,
            fetches,
            alpha_to_coverage,
            inexact_sample_mask,
            placement,
        )
    };
    if let DrawRange::Indirect(args, resource, _) = &args {
        reads.push(*resource);
        vertex_bindings.storage.set(
            DRAW_ARGUMENTS_SLOT as usize,
            StorageBinding::Buffer(BufferRange {
                buffer: args.buffer.clone(),
                range: 0..args.buffer.desc().size,
            }),
        );
    }
    for fetch in &fetches {
        let stream = fetch.layout.stream as usize;
        let slot = VERTEX_STREAM_BASE as usize + stream;
        if vertex_bindings.storage.get(slot).is_some() {
            continue;
        }
        let pointer = stream_buffers[stream];
        let window = capture_buffer(
            env,
            pointer,
            captures[stream].clone().unwrap_or(0..0),
            &mut captured,
        )?;
        reads.push(key(env, pointer, 0));
        let window = match window {
            BufferWindow::Native(mut native) => {
                native.range.start = 0;
                native.into()
            }
            captured => captured,
        };
        vertex_bindings
            .storage
            .set(slot, StorageBinding::Window(window));
    }
    let (occlusion, statistics) =
        queries::draw_slots(env, raster_stream.is_some(), expansion.is_none())?;
    let gpu_statistics = if statistics_active && expansion.is_some() {
        let counters = queries::counter_buffer(
            &execution(env.ext)?.gpu,
            (expand::statistics::GPU_WORDS * 4) as u64,
        )?;
        queries::record_statistics(
            env,
            [0; 11],
            Some((
                counters.clone(),
                crate::d3d11::object::query::Sample::Expansion,
            )),
        )?;
        Some(counters)
    } else {
        None
    };
    let native_args = args.arguments();
    let gated_args = if let Some(buffer) = &bound_predicate
        && (expansion.is_none() || statistics_active && !indexed_strip)
    {
        let words = match &native_args {
            DrawArguments::Direct {
                vertices,
                instances,
                base_vertex,
            } => {
                let mut words = vec![
                    vertices.len() as u32,
                    instances.len() as u32,
                    vertices.start,
                ];
                if indexed {
                    words.push(*base_vertex as u32);
                }
                words.push(instances.start);
                queries::ArgumentWords::Direct(words)
            }
            DrawArguments::Indirect(arguments) => {
                queries::ArgumentWords::Indirect(arguments.clone())
            }
        };
        Some(queries::gate_arguments(
            env.ext,
            buffer,
            predicate_value,
            words,
            &reads,
        )?)
    } else {
        None
    };
    if statistics_active && !indexed_strip {
        use expand::statistics::{AssemblyTopology, Indirect, Rasterization};
        let width = tessellation.map_or(input_vertices, |layout| layout.input_points);
        let assembly = if step < width {
            AssemblyTopology::Strip(width, step)
        } else {
            AssemblyTopology::List(width)
        };
        let count_kind = Indirect::Draw {
            topology: assembly,
            gs_instances: 0,
            hull: tessellation.is_some(),
            rasterization: Rasterization::select(
                raster_stream.is_some() && expansion.is_none(),
                pixel != 0,
                depth.is_some(),
            ),
        };
        if let Some(arguments) = gated_args.as_ref().or(match &native_args {
            DrawArguments::Indirect(arguments) => Some(arguments),
            _ => None,
        }) {
            queries::count_indirect(env, arguments, count_kind, &reads)?;
        } else if let DrawRange::Direct {
            vertices,
            instances,
            ..
        } = &args
        {
            let count = vertices.len() as u32;
            let vertices = u64::from(count) * instances.len() as u64;
            let primitives = u64::from(assembly.primitives(count)) * instances.len() as u64;
            let mut counters = [0; 11];
            counters[0] = vertices;
            counters[1] = primitives;
            counters[2] = vertices;
            if raster_stream.is_some() && expansion.is_none() {
                counters[5] = primitives;
            }
            if tessellation.is_some() {
                counters[8] = primitives;
            }
            queries::record_statistics(env, counters, None)?;
        }
    }
    let state_ids = [layout, rs_state, om_blend, om_depth_stencil].map(u64::from);
    let primitive = p::Primitive {
        topology,
        cull: match raster.CullMode {
            1 => p::Cull::None,
            2 => p::Cull::Front,
            3 => p::Cull::Back,
            _ => unreachable!(),
        },
        front_ccw: raster.FrontCounterClockwise != 0,
        wireframe: raster.FillMode == 2,
        unclipped_depth: raster.DepthClipEnable == 0,
    };
    let depth_bias = [
        raster.DepthBias as f32,
        raster.SlopeScaledDepthBias,
        raster.DepthBiasClamp,
    ];
    let command = if let Some((programs, primitives, parameters)) = expansion {
        let make_draw = |vertex, viewport, bounds: Rect, occlusion| ModernDraw {
            state_ids,
            vertex,
            fragment: pixel_shader.clone(),
            colors: colors.iter().cloned().collect(),
            color_slots: Some(color_slots),
            depth: depth.clone(),
            samples,
            sample_mask,
            inexact_sample_mask,
            alpha_to_coverage,
            primitive,
            area: extent.into(),
            viewport,
            scissor: bounds.into(),
            stencil_reference: om_stencil_reference,
            blend_constant: om_blend_factor,
            depth_bias,
            arguments: gated_args
                .clone()
                .map_or_else(|| native_args.clone(), DrawArguments::Indirect),
            index: index.clone(),
            occlusion,
            predicate: None,
        };
        let mut bins = Vec::new();
        for (i, (bin, viewport, bounds)) in raster_bins.into_iter().enumerate() {
            let (occlusion, statistics) = if i == 0 {
                (occlusion.clone(), statistics.clone())
            } else {
                queries::draw_slots(env, true, false)?
            };
            let mut draw = make_draw(programs.vertex_shader(i)?, viewport, bounds, occlusion);
            if layer_count > 1 {
                let layer = u32::from(bin.first_layer);
                let snapshot = context::groups(env)?;
                for (slot, color) in (0..RENDER_TARGETS)
                    .filter_map(|slot| snapshot.view(ViewSlot::rtv(slot).unwrap()))
                    .zip(&mut draw.colors)
                {
                    color.view = attachment_layer(&color.view, &slot.desc, layer)?;
                }
                if let Some(depth) = &mut draw.depth {
                    let slot = snapshot.view(ViewSlot::DSV).unwrap();
                    depth.view = attachment_layer(&depth.view, &slot.desc, layer)?;
                }
            }
            bins.push(expand::BinDraw {
                draw,
                fragment: fragment_bindings.clone(),
                statistics,
            });
        }
        let execution = execution(env.ext)?;
        Command::Expand(Box::new(programs.command(
            &execution.gpu,
            expand::Inputs {
                primitives,
                draw_state: Some(expand::DrawState {
                    uniform: parameters.upload(&execution.gpu, &fetches)?,
                    primitives_per_instance: parameters.primitives,
                }),
                vertices: None,
                indices,
                vertex: vertex_bindings,
                geometry: geometry_bindings,
                hull: hull_bindings,
                domain: domain_bindings,
                indirect: match args {
                    DrawRange::Indirect(arguments, ..) => Some(BufferRange {
                        range: 0..arguments.buffer.desc().size,
                        buffer: arguments.buffer,
                    }),
                    _ => None,
                },
                statistics: gpu_statistics,
                predicate: bound_predicate,
                stream_output: stream_targets,
                stream_statistics,
            },
            bins,
        )?))
    } else {
        let state = args
            .parameters(indexed)
            .upload(&execution(env.ext)?.gpu, &fetches)?;
        expand::bind_draw_state(&mut vertex_bindings, state);
        let (_, viewport, bounds) = raster_bins[0];
        Command::Draw(Box::new(crate::d3d11::recording::Draw {
            draw: ModernDraw {
                state_ids,
                vertex: vertex_shader.unwrap(),
                fragment: pixel_shader,
                colors: colors.into_iter().collect(),
                color_slots: Some(color_slots),
                depth,
                samples,
                sample_mask,
                inexact_sample_mask,
                alpha_to_coverage,
                primitive,
                area: extent.into(),
                viewport,
                scissor: bounds.into(),
                stencil_reference: om_stencil_reference,
                blend_constant: om_blend_factor,
                depth_bias,
                arguments: gated_args.map_or(native_args, DrawArguments::Indirect),
                index,
                occlusion,
                predicate: None,
            },
            vertex: vertex_bindings,
            fragment: fragment_bindings,
            statistics,
            placement,
        }))
    };
    let execution = execution(env.ext)?;
    execution.recording.append(
        &mut execution.gpu,
        command,
        Effects {
            bounds: scissor,
            reads: &reads,
            writes: &writes,
            retained_bytes: captured,
        },
    )?;
    // The recorder has no affine map for a D3D11 draw's samples.
    let draw = adv_machine::text_records::MoveKind::Draw;
    crate::text::drew_service(env, draw, scissor, &writes, &reads, |_| None);
    Ok(())
}

/// The render targets a pixel shader samples at interpolated inputs alone.
fn sampled_targets(
    env: &ServiceEnv<'_>,
    snapshot: &Snapshot,
    vertex: &crate::d3d11::desc::Shader,
    shader: &crate::d3d11::desc::Shader,
) -> smallvec::SmallVec<[Sampled; 1]> {
    let samples = shader.samples();
    let mut sampled = smallvec::SmallVec::new();
    let mut other = Vec::new();
    if samples.is_empty() {
        return sampled;
    }
    for binding in &shader.reflection().bindings {
        let view = (binding.register == Register::Resource)
            .then(|| ViewSlot::srv(Stage::Pixel, binding.slot as usize))
            .flatten()
            .and_then(|slot| snapshot.view(slot));
        let Some(view) = view else { continue };
        let Ok(desc) = description(env, view.resource) else {
            continue;
        };
        if !desc.bind().contains(Bind::RENDER_TARGET) {
            continue;
        }
        let allocation = key(env, view.resource, 0).0;
        let size = match desc {
            Resource::Texture(texture) if desc.subresources() == 1 => texture.extent(0),
            _ => [0; 3],
        };
        let linked: Option<Vec<_>> = (samples.iter())
            .filter(|sample| sample.slot == binding.slot)
            .map(|sample| {
                sample.linked(
                    &vertex.reflection().signatures.output,
                    &shader.reflection().signatures.input,
                )
            })
            .collect();
        match linked {
            Some(linked) if size[0] != 0 && !linked.is_empty() => {
                sampled.extend(linked.into_iter().map(|at| Sampled {
                    allocation,
                    size: [size[0], size[1]],
                    at,
                }));
            }
            _ => other.push(allocation),
        }
    }
    sampled.retain(|read| !other.contains(&read.allocation));
    sampled
}

pub(super) fn attachment_layer(
    view: &ImageView,
    desc: &View,
    layer: u32,
) -> Result<ImageView, Error> {
    let image = view.image();
    let range = desc.subresources();
    let layer = desc.attachment_layers().start + layer;
    Ok(image.create_view(&r::ViewDesc {
        format: (view.format() != image.desc().format).then_some(view.format()),
        dimension: matches!(
            image.desc().dimension,
            r::Dimension::Cube | r::Dimension::D3
        )
        .then_some(r::Dimension::D2),
        mips: range.mips.clone(),
        layers: layer..layer + 1,
        plane: 0,
    })?)
}

fn read_indirect_draw(
    env: &mut ServiceEnv<'_>,
    arguments: &BufferRange,
    indexed: bool,
) -> Result<DrawRange, Error> {
    let exec = execution(env.ext)?;
    exec.barrier(Boundary::Map)?;
    let buffer = exec.gpu.device().create_buffer(&BufferDesc {
        size: arguments.range.end - arguments.range.start,
        memory: Memory::Readback,
        usage: BufferUsage::COPY_DST,
        label: "indirect draw argument readback",
    })?;
    exec.gpu.transfer(ModernTransfer::CopyBuffer {
        source: arguments.clone(),
        destination: buffer.clone(),
        offset: 0,
    })?;
    exec.gpu.completion()?.recv().map_err(|_| Error::Device)?;
    exec.note_gpu_submitted(None);
    exec.complete_queued_queries();
    #[cfg(feature = "d3d9-counters")]
    exec.recording
        .count_indirect_readback(arguments.range.end - arguments.range.start);
    #[cfg(feature = "d3d9-counters")]
    exec.gpu
        .count_readback(arguments.range.end - arguments.range.start);
    // The completion marker follows the argument transfer.
    let words: &[u32] = bytemuck::cast_slice(unsafe { buffer.mapped().unwrap().as_ref() });
    let (base_vertex, first_instance) = if indexed {
        (words[3] as i32, words[4])
    } else {
        (0, words[3])
    };
    DrawRange::direct(words[0], words[2], words[1], first_instance, base_vertex)
}

fn resolve_indirect_bounds(
    vertex_extent: Option<u32>,
    index_extent: Option<u32>,
    instance_extent: Option<u32>,
    instance_invariant: bool,
) -> Option<(u32, u32)> {
    let vertices = index_extent.or(vertex_extent)?;
    let instances = instance_extent.or_else(|| instance_invariant.then_some(1))?;
    Some((vertices, instances))
}

fn indirect_bounds(
    env: &ServiceEnv<'_>,
    snapshot: &Snapshot,
    fetches: &[VertexFetch],
    index_extent: Option<u32>,
    instance_invariant: bool,
) -> Result<Option<(u32, u32)>, Error> {
    let mut vertex_extent = None::<u32>;
    let mut instance_extent = None::<u32>;
    for fetch in fetches {
        if fetch.stride == 0 {
            continue;
        }
        let resource = description(
            env,
            snapshot.ia.vertices[fetch.layout.stream as usize].buffer,
        )?;
        let Resource::Buffer(buffer) = resource else {
            unreachable!()
        };
        let available = buffer.size().saturating_sub(fetch.offset);
        let records = if available < fetch.layout.format.bytes {
            0
        } else {
            1 + (available - fetch.layout.format.bytes) / fetch.stride
        };
        match fetch.layout.step {
            InputStep::Vertex => {
                vertex_extent = Some(vertex_extent.map_or(records, |current| current.min(records)));
            }
            InputStep::Instance(rate) if rate != 0 => {
                let instances = records.saturating_mul(rate);
                instance_extent =
                    Some(instance_extent.map_or(instances, |current| current.min(instances)));
            }
            InputStep::Instance(_) => (),
        }
    }
    Ok(resolve_indirect_bounds(
        vertex_extent,
        index_extent,
        instance_extent,
        instance_invariant,
    ))
}

fn shader_error(error: crate::shader::ir::Error) -> Error {
    log::debug!("D3D11 shader variant: {error}");
    Error::InvalidArgument
}

pub(in crate::d3d11::glue) fn dispatch(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, x, y, z) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| dispatch_args(env, x, y, z))
    })
}
pub(in crate::d3d11::glue) fn dispatch_args(
    env: &mut ServiceEnv<'_>,
    x: u32,
    y: u32,
    z: u32,
) -> Result<(), Error> {
    compute(env, DispatchArguments::Direct([x, y, z]), None)
}
pub(in crate::d3d11::glue) fn dispatch_indirect(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer, offset) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            dispatch_indirect_args(env, pointer, offset)
        })
    })
}
pub(in crate::d3d11::glue) fn dispatch_indirect_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    offset: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (arguments, resource) = indirect(env, pointer, offset, 12)?;
    compute(env, DispatchArguments::Indirect(arguments), Some(resource))
}

fn compute(
    env: &mut ServiceEnv<'_>,
    arguments: DispatchArguments,
    indirect_read: Option<ResourceKey>,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let mut writes = smallvec::SmallVec::<[(ResourceKey, bool); 4]>::new();
    let (cached_entry, threads, predicate_ptr, predicate_value) = {
        let snapshot = context::groups(env)?;
        let Some(shader) = bound_shader(env, snapshot, Stage::Compute) else {
            return Ok(());
        };
        let views = ShaderViews::new(env, snapshot, Stage::Compute, shader.reflection())?;
        views.writes(env, &mut writes);
        let gpu_execution = env
            .ext
            .get::<State>()
            .execution
            .as_ref()
            .ok_or(Error::Device)?;
        let facts = DrawFacts {
            storage_formats: &views.options.storage_formats,
            ..Default::default()
        };
        let input = StageInput {
            shader: ShaderIdentity::new(snapshot, Stage::Compute, shader),
            variant: Variant::select(
                shader.reflection(),
                &facts,
                gpu_execution.gpu.device().caps(),
            ),
            options: StageOptions {
                image_atomics: true,
                sampling: Sampling::new(env, snapshot, Stage::Compute, shader.reflection()),
                views: views.options,
                ..Default::default()
            },
        };
        let threads = shader
            .reflection()
            .workgroup_size
            .unwrap()
            .into_iter()
            .product::<u32>();
        let cached_entry = cached(
            &mut device_state(env)?.variants.borrow_mut().compute,
            input,
            gpu_execution,
            |input| {
                let code =
                    wgsl::emit_variant(shader.module(), &input.variant, None, input.options.wgsl())
                        .map_err(shader_error)?;
                let stage = Translated::new(code, adv_gpu::shader::Stage::Compute)?;
                let pipeline = Arc::new(gpu_execution.gpu.prepare_dispatch(stage.shader.clone())?);
                Ok(std::rc::Rc::new((stage, pipeline)))
            },
        )?;
        let (pred_ptr, pred_val) = (snapshot.predication.predicate, snapshot.predication.value);
        (cached_entry, threads, pred_ptr, pred_val)
    };
    let (code, pipeline) = &*cached_entry;
    let mut reads = smallvec::SmallVec::<[ResourceKey; 8]>::new();
    reads.extend(indirect_read);
    let mut retained_bytes = 0;
    let bindings = slots_for(
        env,
        Stage::Compute,
        bindings(&code.code),
        &mut reads,
        &mut writes,
        &mut retained_bytes,
    )?;
    let mut arguments = arguments;
    if let Some(buffer) = queries::predicate(env, predicate_ptr) {
        let words = match arguments {
            DispatchArguments::Direct(groups) => queries::ArgumentWords::Direct(groups.to_vec()),
            DispatchArguments::Indirect(arguments) => queries::ArgumentWords::Indirect(arguments),
        };
        arguments = DispatchArguments::Indirect(queries::gate_arguments(
            env.ext,
            &buffer,
            predicate_value,
            words,
            &reads,
        )?);
    }
    if queries::active_statistics(env)? {
        match &arguments {
            DispatchArguments::Direct(groups) => {
                let mut counters = [0; 11];
                counters[10] = groups
                    .iter()
                    .copied()
                    .chain([threads])
                    .map(u64::from)
                    .product();
                queries::record_statistics(env, counters, None)?;
            }
            DispatchArguments::Indirect(arguments) => queries::count_indirect(
                env,
                arguments,
                expand::statistics::Indirect::Dispatch {
                    threads_per_group: threads,
                },
                &reads,
            )?,
        }
    }
    let execution = execution(env.ext)?;
    let extent = extent_rect([1, 1, 1]);
    execution.recording.append(
        &mut execution.gpu,
        Command::Dispatch(Box::new(crate::d3d11::recording::Compute {
            pipeline: pipeline.clone(),
            bindings,
            arguments,
        })),
        Effects {
            bounds: extent,
            reads: &reads,
            writes: &writes,
            retained_bytes,
        },
    )?;
    Ok(())
}

fn vertex_format(format: &crate::dxgi::formats::FormatLayout) -> Result<VertexFormat, Error> {
    use crate::dxgi::formats::{Channel, Interpretation};
    let mut widths = [0; 4];
    let mut offsets = [0; 4];
    let mut kinds = [VertexComponent::Uint; 4];
    let mut offset = 0;
    for ((channel, interpretation), bits) in format
        .channels
        .iter()
        .zip(format.interpretations)
        .zip(format.component_bits)
    {
        let lane = match channel {
            Channel::R => Some(0),
            Channel::G => Some(1),
            Channel::B => Some(2),
            Channel::A => Some(3),
            Channel::D | Channel::S | Channel::X => None,
        };
        if let Some(lane) = lane {
            widths[lane] = bits;
            offsets[lane] = offset;
            kinds[lane] = match interpretation {
                Interpretation::Float => VertexComponent::Float,
                Interpretation::Sint => VertexComponent::Sint,
                Interpretation::Snorm => VertexComponent::Snorm,
                Interpretation::Uint => VertexComponent::Uint,
                Interpretation::Unorm => VertexComponent::Unorm,
                Interpretation::Fixed28 | Interpretation::Typeless | Interpretation::UnormSrgb => {
                    return Err(Error::InvalidArgument);
                }
            };
        }
        offset += bits;
    }
    Ok(VertexFormat {
        bytes: u32::from(format.aligned_unit_bytes),
        bits: widths,
        kinds,
        offsets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: GFX-REC-7
    #[test]
    fn dynamic_ia_captures_only_the_window_determined_at_admission() {
        let draw = DrawRange::direct(3, 5, 5, 3, 0).ok().unwrap();
        let fetch = VertexFetch {
            offset: 12,
            stride: 24,
            layout: FetchLayout {
                register: 0,
                mask: 15,
                stream: 0,
                step: InputStep::Vertex,
                format: VertexFormat {
                    bytes: 16,
                    bits: [32; 4],
                    kinds: [VertexComponent::Float; 4],
                    offsets: [0, 32, 64, 96],
                },
            },
        };
        assert_eq!(vertex_capture(fetch, 1024, &draw, Some(&(5..8))), 132..196);
        assert_eq!(vertex_capture(fetch, 1024, &draw, None), 12..1024);
        let instanced = VertexFetch {
            layout: FetchLayout {
                step: InputStep::Instance(2),
                ..fetch.layout
            },
            ..fetch
        };
        assert_eq!(vertex_capture(instanced, 1024, &draw, None), 84..148);
    }

    // spec: GFX-REC-7
    #[test]
    fn indirect_bounds_allows_non_instanced_invariant_draws_and_rejects_unbounded_instancing() {
        // Both vertex and instance resource bounds present: stays on GPU.
        assert_eq!(
            resolve_indirect_bounds(Some(12), None, Some(4), false),
            Some((12, 4))
        );
        assert_eq!(
            resolve_indirect_bounds(Some(12), Some(24), Some(4), false),
            Some((24, 4))
        );
        // Non-instanced invariant draw without instanced vertex stream: stays on GPU with 1 instance.
        assert_eq!(
            resolve_indirect_bounds(Some(12), None, None, true),
            Some((12, 1))
        );
        assert_eq!(
            resolve_indirect_bounds(None, Some(36), None, true),
            Some((36, 1))
        );
        // Unbounded instance dimension when draw can observe InstanceCount > 1 (GFX-REC-7): must read back.
        assert_eq!(resolve_indirect_bounds(Some(12), None, None, false), None);
        // Unbounded vertex/index dimension: must always read back.
        assert_eq!(resolve_indirect_bounds(None, None, Some(4), true), None);
        assert_eq!(resolve_indirect_bounds(None, None, None, true), None);
    }
}
