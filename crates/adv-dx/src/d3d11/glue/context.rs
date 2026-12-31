//! Context state and guest array marshaling.
use super::*;
use crate::d3d11::{
    desc::Bind,
    state::{
        BoundView, CONSTANTS, ConstantBuffer, ContextState, IndexBuffer, RENDER_TARGETS, SAMPLERS,
        SRVS, STREAM_OUTPUTS, STREAMS, Snapshot, Stage, StreamOutput, UAVS, VIEWPORTS,
        VertexBuffer, ViewSlot,
    },
};
use std::ops::Range;

pub(super) mod bindings;
pub(in crate::d3d11) mod deferred;
pub(super) mod win64;
use deferred::{execute_list, finish_list, get_context_flags, get_type, swap_state};

macro_rules! methods {
    ($($method:ident => $handler:ident $level:ident),+ $(,)?) => {
        ("ID3D11DeviceContext2", &[
            $((concat!("ID3D11DeviceContext2::", stringify!($method)), $handler, ImplementationLevel::$level)),+
        ])
    };
}

pub(super) const FACE: (&str, &[Slot]) = methods!(
    QueryInterface => query Implement,
    AddRef => add_ref Implement,
    Release => release Implement,
    GetDevice => get_device Implement,
    GetPrivateData => get_private Implement,
    SetPrivateData => set_private Implement,
    SetPrivateDataInterface => set_interface Implement,
    VSSetConstantBuffers => vs_set_constants State,
    PSSetShaderResources => ps_set_srvs State,
    PSSetShader => ps_set_shader State,
    PSSetSamplers => ps_set_samplers State,
    VSSetShader => vs_set_shader State,
    DrawIndexed => draw_indexed Implement,
    Draw => draw Implement,
    Map => map_resource Implement,
    Unmap => unmap_resource Implement,
    PSSetConstantBuffers => ps_set_constants State,
    IASetInputLayout => ia_set_layout State,
    IASetVertexBuffers => ia_set_vertices State,
    IASetIndexBuffer => ia_set_index State,
    DrawIndexedInstanced => draw_indexed_instanced Implement,
    DrawInstanced => draw_instanced Implement,
    GSSetConstantBuffers => gs_set_constants State,
    GSSetShader => gs_set_shader State,
    IASetPrimitiveTopology => ia_set_topology State,
    VSSetShaderResources => vs_set_srvs State,
    VSSetSamplers => vs_set_samplers State,
    Begin => begin_query Implement,
    End => end_query Implement,
    GetData => get_data Implement,
    SetPredication => set_predication State,
    GSSetShaderResources => gs_set_srvs State,
    GSSetSamplers => gs_set_samplers State,
    OMSetRenderTargets => om_set_targets State,
    OMSetRenderTargetsAndUnorderedAccessViews => om_set_uavs State,
    OMSetBlendState => om_set_blend State,
    OMSetDepthStencilState => om_set_depth State,
    SOSetTargets => so_set_targets State,
    DrawAuto => draw_auto Implement,
    DrawIndexedInstancedIndirect => draw_indexed_indirect Implement,
    DrawInstancedIndirect => draw_indirect Implement,
    Dispatch => dispatch Implement,
    DispatchIndirect => dispatch_indirect Implement,
    RSSetState => rs_set_state State,
    RSSetViewports => rs_set_viewports State,
    RSSetScissorRects => rs_set_scissors State,
    CopySubresourceRegion => copy_region Implement,
    CopyResource => copy_resource Implement,
    UpdateSubresource => update_resource Implement,
    CopyStructureCount => copy_structure_count Implement,
    ClearRenderTargetView => clear_color Implement,
    ClearUnorderedAccessViewUint => clear_uav_uint Implement,
    ClearUnorderedAccessViewFloat => clear_uav_float Implement,
    ClearDepthStencilView => clear_depth Implement,
    GenerateMips => generate_mips Implement,
    SetResourceMinLOD => set_min_lod State,
    GetResourceMinLOD => min_lod State,
    ResolveSubresource => resolve Implement,
    ExecuteCommandList => execute_list Implement,
    HSSetShaderResources => hs_set_srvs State,
    HSSetShader => hs_set_shader State,
    HSSetSamplers => hs_set_samplers State,
    HSSetConstantBuffers => hs_set_constants State,
    DSSetShaderResources => ds_set_srvs State,
    DSSetShader => ds_set_shader State,
    DSSetSamplers => ds_set_samplers State,
    DSSetConstantBuffers => ds_set_constants State,
    CSSetShaderResources => cs_set_srvs State,
    CSSetUnorderedAccessViews => cs_set_uavs State,
    CSSetShader => cs_set_shader State,
    CSSetSamplers => cs_set_samplers State,
    CSSetConstantBuffers => cs_set_constants State,
    VSGetConstantBuffers => vs_get_constants State,
    PSGetShaderResources => ps_get_srvs State,
    PSGetShader => ps_get_shader State,
    PSGetSamplers => ps_get_samplers State,
    VSGetShader => vs_get_shader State,
    PSGetConstantBuffers => ps_get_constants State,
    IAGetInputLayout => ia_get_layout State,
    IAGetVertexBuffers => ia_get_vertices State,
    IAGetIndexBuffer => ia_get_index State,
    GSGetConstantBuffers => gs_get_constants State,
    GSGetShader => gs_get_shader State,
    IAGetPrimitiveTopology => ia_get_topology State,
    VSGetShaderResources => vs_get_srvs State,
    VSGetSamplers => vs_get_samplers State,
    GetPredication => get_predication State,
    GSGetShaderResources => gs_get_srvs State,
    GSGetSamplers => gs_get_samplers State,
    OMGetRenderTargets => om_get_targets State,
    OMGetRenderTargetsAndUnorderedAccessViews => om_get_uavs State,
    OMGetBlendState => om_get_blend State,
    OMGetDepthStencilState => om_get_depth State,
    SOGetTargets => so_get_targets State,
    RSGetState => rs_get_state State,
    RSGetViewports => rs_get_viewports State,
    RSGetScissorRects => rs_get_scissors State,
    HSGetShaderResources => hs_get_srvs State,
    HSGetShader => hs_get_shader State,
    HSGetSamplers => hs_get_samplers State,
    HSGetConstantBuffers => hs_get_constants State,
    DSGetShaderResources => ds_get_srvs State,
    DSGetShader => ds_get_shader State,
    DSGetSamplers => ds_get_samplers State,
    DSGetConstantBuffers => ds_get_constants State,
    CSGetShaderResources => cs_get_srvs State,
    CSGetUnorderedAccessViews => cs_get_uavs State,
    CSGetShader => cs_get_shader State,
    CSGetSamplers => cs_get_samplers State,
    CSGetConstantBuffers => cs_get_constants State,
    ClearState => clear State,
    Flush => flush Implement,
    GetType => get_type State,
    GetContextFlags => get_context_flags State,
    FinishCommandList => finish_list Implement,
    CopySubresourceRegion1 => copy_region Implement,
    UpdateSubresource1 => update_resource Implement,
    DiscardResource => discard State,
    DiscardView => discard State,
    VSSetConstantBuffers1 => vs_set_constants1 State,
    HSSetConstantBuffers1 => hs_set_constants1 State,
    DSSetConstantBuffers1 => ds_set_constants1 State,
    GSSetConstantBuffers1 => gs_set_constants1 State,
    PSSetConstantBuffers1 => ps_set_constants1 State,
    CSSetConstantBuffers1 => cs_set_constants1 State,
    VSGetConstantBuffers1 => vs_get_constants1 State,
    HSGetConstantBuffers1 => hs_get_constants1 State,
    DSGetConstantBuffers1 => ds_get_constants1 State,
    GSGetConstantBuffers1 => gs_get_constants1 State,
    PSGetConstantBuffers1 => ps_get_constants1 State,
    CSGetConstantBuffers1 => cs_get_constants1 State,
    SwapDeviceContextState => swap_state Implement,
    ClearView => clear_view Implement,
    DiscardView1 => discard State,
    UpdateTileMappings => invalid_tile_operation Implement,
    CopyTileMappings => invalid_tile_operation Implement,
    CopyTiles => no_effect State,
    UpdateTiles => no_effect State,
    ResizeTilePool => invalid_tile_operation Implement,
    TiledResourceBarrier => no_effect State,
    IsAnnotationEnabled => no_effect State,
    SetMarkerInt => no_effect State,
    BeginEventInt => no_effect State,
    EndEvent => no_effect State,
);

fn invalid_tile_operation(_: &mut Env<'_>) -> Outcome {
    Outcome::Return(Error::InvalidArgument.hresult())
}

fn no_effect(_: &mut Env<'_>) -> Outcome {
    Outcome::Return(0)
}

macro_rules! stage_methods {
    ($stage:ident, $($name:ident => $method:ident),+ $(,)?) => {
        $(fn $name(env: &mut Env<'_>) -> Outcome { $method(env, Stage::$stage) })+
    };
}
stage_methods!(Vertex,
    vs_set_shader => set_shader,
    vs_get_shader => get_shader,
    vs_set_constants => set_constants,
    vs_get_constants => get_constants,
    vs_set_srvs => set_srvs,
    vs_get_srvs => get_srvs,
    vs_set_samplers => set_samplers,
    vs_get_samplers => get_samplers,
    vs_set_constants1 => set_constants1,
    vs_get_constants1 => get_constants1,
);
stage_methods!(Pixel,
    ps_set_shader => set_shader,
    ps_get_shader => get_shader,
    ps_set_constants => set_constants,
    ps_get_constants => get_constants,
    ps_set_srvs => set_srvs,
    ps_get_srvs => get_srvs,
    ps_set_samplers => set_samplers,
    ps_get_samplers => get_samplers,
    ps_set_constants1 => set_constants1,
    ps_get_constants1 => get_constants1,
);
stage_methods!(Geometry,
    gs_set_shader => set_shader,
    gs_get_shader => get_shader,
    gs_set_constants => set_constants,
    gs_get_constants => get_constants,
    gs_set_srvs => set_srvs,
    gs_get_srvs => get_srvs,
    gs_set_samplers => set_samplers,
    gs_get_samplers => get_samplers,
    gs_set_constants1 => set_constants1,
    gs_get_constants1 => get_constants1,
);
stage_methods!(Hull,
    hs_set_shader => set_shader,
    hs_get_shader => get_shader,
    hs_set_constants => set_constants,
    hs_get_constants => get_constants,
    hs_set_srvs => set_srvs,
    hs_get_srvs => get_srvs,
    hs_set_samplers => set_samplers,
    hs_get_samplers => get_samplers,
    hs_set_constants1 => set_constants1,
    hs_get_constants1 => get_constants1,
);
stage_methods!(Domain,
    ds_set_shader => set_shader,
    ds_get_shader => get_shader,
    ds_set_constants => set_constants,
    ds_get_constants => get_constants,
    ds_set_srvs => set_srvs,
    ds_get_srvs => get_srvs,
    ds_set_samplers => set_samplers,
    ds_get_samplers => get_samplers,
    ds_set_constants1 => set_constants1,
    ds_get_constants1 => get_constants1,
);
stage_methods!(Compute,
    cs_set_shader => set_shader,
    cs_get_shader => get_shader,
    cs_set_constants => set_constants,
    cs_get_constants => get_constants,
    cs_set_srvs => set_srvs,
    cs_get_srvs => get_srvs,
    cs_set_samplers => set_samplers,
    cs_get_samplers => get_samplers,
    cs_set_constants1 => set_constants1,
    cs_get_constants1 => get_constants1,
);

pub(super) use deferred::list_flags;

// The GPU paths run inside a context method, whose receiver is their context.

pub(super) fn current_id(env: &Env<'_>) -> u32 {
    env.ext
        .get::<State>()
        .current_context
        .unwrap_or_else(|| env.arg(0))
}

pub(super) fn groups<'a>(env: &'a Env<'_>) -> Result<&'a Snapshot, Error> {
    bindings::groups(env, current_id(env))
}

#[cfg(feature = "gpu")]
pub(super) fn owner(env: &Env<'_>) -> Result<u32, Error> {
    bindings::owner(env, current_id(env))
}

pub(super) fn owned<'a>(env: &'a Env<'_>, pointer: u32) -> Option<&'a Object> {
    bindings::owned(env, current_id(env), pointer)
}

/// Whether `context` is one whose calls are recorded.
pub(super) fn is_recording(env: &Env<'_>, context: u32) -> bool {
    deferred::current(env, context).is_some()
}

/// Where the maps of `resource` find what `context` records.
pub(super) fn recorded_mapping<'a>(
    env: &'a Env<'_>,
    context: u32,
    resource: u32,
) -> Option<&'a map::Storage> {
    #[cfg(feature = "gpu")]
    return deferred::mapping(env, context, resource);
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (env, context, resource);
        None
    }
}

fn is_deferred(env: &Env<'_>) -> bool {
    deferred::current(env, current_id(env)).is_some()
}

fn range(first: u32, count: u32, limit: usize) -> Result<Range<usize>, Error> {
    let end = first
        .checked_add(count)
        .filter(|&end| end as usize <= limit)
        .ok_or(Error::InvalidArgument)?;
    Ok(first as usize..end as usize)
}

pub(super) fn output_array<T: Pod>(
    env: &mut Env<'_>,
    address: u32,
    values: &[T],
) -> Result<(), Error> {
    if address != 0 {
        env.cpu
            .write(address, bytemuck::cast_slice(values))
            .map_err(|_| Error::InvalidArgument)?;
    }
    Ok(())
}

pub(super) fn optional<T: Pod>(env: &mut Env<'_>, address: u32, value: T) -> Result<(), Error> {
    if address != 0 {
        write(env, address, value)?;
    }
    Ok(())
}

fn reference_array(env: &mut Env<'_>, address: u32, pointers: &[u32]) -> Result<(), Error> {
    if address != 0 {
        let table = table(env);
        output_array(env, address, pointers)?;
        for &pointer in pointers {
            if pointer != 0 {
                table.add_ref(&mut env.sys.objects, pointer)?;
            }
        }
    }
    Ok(())
}

fn clear(env: &mut Env<'_>) -> Outcome {
    let context = env.arg(0);
    bindings::clear(env, context)
}

/// Drops the immediate context's bindings of swap chain buffers before a resize (GFX-DXGI-6).
#[cfg(feature = "gpu")]
pub(super) fn unbind_buffers(
    env: &mut Env<'_>,
    device: u32,
    buffers: &[u32],
    released: &mut Release,
) {
    let table = table(env);
    let objects = &mut env.sys.objects;
    let immediate = table
        .get(objects, device)
        .and_then(Object::immediate)
        .unwrap();
    for &buffer in buffers {
        let allocation = table.allocation_key(objects, buffer).unwrap();
        let views = table
            .get_mut(objects, immediate)
            .and_then(Object::context_mut)
            .unwrap()
            .unbind_allocation(allocation);
        for view in views {
            table.drop_binding(objects, view.pointer, released);
        }
    }
}

fn ia_set_layout(env: &mut Env<'_>) -> Outcome {
    let (context, layout) = (env.arg(0), env.arg(1));
    bindings::set_input_layout(env, context, layout)
}

fn ia_get_layout(env: &mut Env<'_>) -> Outcome {
    let out = env.arg(1);
    call((|| {
        let layout = groups(env)?.ia.layout;
        reference_array(env, out, &[layout])
    })())
}

fn ia_set_vertices(env: &mut Env<'_>) -> Outcome {
    let [context, first, count, buffers, strides, offsets] =
        std::array::from_fn(|index| env.arg(index as u32));
    let vertices = (|| {
        range(first, count, STREAMS)?;
        let buffers = array::<u32>(env, buffers, count)?;
        let strides = array::<u32>(env, strides, count)?;
        let offsets = array::<u32>(env, offsets, count)?;
        Ok(buffers
            .into_iter()
            .zip(strides)
            .zip(offsets)
            .map(|((buffer, stride), offset)| VertexBuffer {
                buffer,
                stride,
                offset,
            })
            .collect())
    })();
    match vertices {
        Ok(vertices) => bindings::set_vertices(env, context, first as usize, vertices),
        Err(error) => Outcome::Return(Error::hresult(error)),
    }
}

fn ia_get_vertices(env: &mut Env<'_>) -> Outcome {
    let [first, count, buffers, strides, offsets] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    call((|| {
        let slots = range(first, count, STREAMS)?;
        let vertices = &groups(env)?.ia.vertices[slots];
        let refs: Vec<_> = vertices.iter().map(|entry| entry.buffer).collect();
        let strides_data: Vec<_> = vertices.iter().map(|entry| entry.stride).collect();
        let offsets_data: Vec<_> = vertices.iter().map(|entry| entry.offset).collect();
        reference_array(env, buffers, &refs)?;
        output_array(env, strides, &strides_data)?;
        output_array(env, offsets, &offsets_data)
    })())
}

fn ia_set_index(env: &mut Env<'_>) -> Outcome {
    let context = env.arg(0);
    let indices = IndexBuffer {
        buffer: env.arg(1),
        format: env.arg(2),
        offset: env.arg(3),
    };
    bindings::set_indices(env, context, indices)
}

fn ia_get_index(env: &mut Env<'_>) -> Outcome {
    let (buffer, format, offset) = (env.arg(1), env.arg(2), env.arg(3));
    call((|| {
        let index = groups(env)?.ia.indices;
        reference_array(env, buffer, &[index.buffer])?;
        optional(env, format, index.format)?;
        optional(env, offset, index.offset)
    })())
}

fn ia_set_topology(env: &mut Env<'_>) -> Outcome {
    let (context, topology) = (env.arg(0), env.arg(1));
    call(bindings::set_topology(env, context, topology))
}

fn ia_get_topology(env: &mut Env<'_>) -> Outcome {
    let out = env.arg(1);
    call((|| {
        let topology = groups(env)?.ia.topology;
        write(env, out, topology)
    })())
}

fn set_shader(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let [context, shader, instances, count] = std::array::from_fn(|index| env.arg(index as u32));
    let decoded = (|| {
        let new = bindings::stage_shader(env, context, stage, shader)?;
        if count > 256 {
            return Err(Error::InvalidArgument);
        }
        let classes = if new == 0 {
            Vec::new()
        } else {
            array::<u32>(env, instances, count)?
        };
        Ok((new, classes))
    })();
    match decoded {
        Ok((new, classes)) => bindings::set_shader(env, context, stage, new, classes),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn get_shader(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (out, instances, count) = (env.arg(1), env.arg(2), env.arg(3));
    call((|| {
        let stage = groups(env)?.stages[stage as usize].clone();
        reference_array(env, out, &[stage.shader])?;
        if instances != 0 {
            let capacity = read::<u32>(env, count)? as usize;
            reference_array(
                env,
                instances,
                &stage.classes[..stage.classes.len().min(capacity)],
            )?;
        }
        optional(env, count, stage.classes.len() as u32)
    })())
}

fn set_constants(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constants(env, stage, None)
}

fn set_constants1(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constants(env, stage, Some((env.arg(4), env.arg(5))))
}

fn constants(env: &mut Env<'_>, stage: Stage, windows: Option<(u32, u32)>) -> Outcome {
    let [context, first, count, buffers] = std::array::from_fn(|index| env.arg(index as u32));
    let constants = (|| {
        range(first, count, CONSTANTS)?;
        let pointers = array::<u32>(env, buffers, count)?;
        let (first, sizes) = windows.unwrap_or_default();
        let first = (first != 0)
            .then(|| array::<u32>(env, first, count))
            .transpose()?;
        let sizes = (sizes != 0)
            .then(|| array::<u32>(env, sizes, count))
            .transpose()?;
        Ok(pointers
            .into_iter()
            .enumerate()
            .map(|(index, buffer)| ConstantBuffer {
                buffer,
                first: first.as_ref().map_or(0, |first| first[index]),
                count: sizes.as_ref().map_or(4096, |sizes| sizes[index]),
            })
            .collect())
    })();
    match constants {
        Ok(constants) => bindings::set_constants(env, context, stage, first as usize, constants),
        Err(error) => Outcome::Return(Error::hresult(error)),
    }
}

fn get_constants(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constant_outputs(env, stage, (0, 0))
}

fn get_constants1(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constant_outputs(env, stage, (env.arg(4), env.arg(5)))
}

fn constant_outputs(env: &mut Env<'_>, stage: Stage, windows: (u32, u32)) -> Outcome {
    let (first, count, buffers) = (env.arg(1), env.arg(2), env.arg(3));
    call((|| {
        let slots = range(first, count, CONSTANTS)?;
        let constants = &groups(env)?.stages[stage as usize].constants[slots];
        let refs: Vec<_> = constants.iter().map(|entry| entry.buffer).collect();
        let first: Vec<_> = constants.iter().map(|entry| entry.first).collect();
        let sizes: Vec<_> = constants.iter().map(|entry| entry.count).collect();
        reference_array(env, buffers, &refs)?;
        output_array(env, windows.0, &first)?;
        output_array(env, windows.1, &sizes)
    })())
}

fn set_samplers(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let [context, first, count, input] = std::array::from_fn(|index| env.arg(index as u32));
    match range(first, count, SAMPLERS).and_then(|_| array(env, input, count)) {
        Ok(samplers) => bindings::set_samplers(env, context, stage, first as usize, samplers),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn get_samplers(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    call((|| {
        let slots = range(first, count, SAMPLERS)?;
        let stage = groups(env)?.stages[stage as usize].clone();
        reference_array(env, output, &stage.samplers[slots])
    })())
}

fn bind_views(env: &mut Env<'_>, binds: impl IntoIterator<Item = (ViewSlot, u32)>) -> Outcome {
    let context = env.arg(0);
    bindings::bind_views(env, context, binds)
}

fn view_inputs<F: Fn(usize) -> Option<ViewSlot>>(
    env: &Env<'_>,
    range: Range<usize>,
    address: u32,
    slot: F,
) -> Result<impl Iterator<Item = (ViewSlot, u32)> + use<F>, Error> {
    let pointers = array::<u32>(env, address, range.len() as u32)?;
    Ok(range.map(move |index| slot(index).unwrap()).zip(pointers))
}

fn view_outputs(
    env: &mut Env<'_>,
    range: Range<usize>,
    output: u32,
    slot: impl Fn(usize) -> Option<ViewSlot>,
) -> Result<(), Error> {
    let groups = groups(env)?;
    let pointers: Vec<_> = range
        .map(|index| {
            groups
                .view(slot(index).unwrap())
                .map_or(0, |view| view.pointer)
        })
        .collect();
    reference_array(env, output, &pointers)
}

fn set_srvs(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, pointers) = (env.arg(1), env.arg(2), env.arg(3));
    let result = range(first, count, SRVS).and_then(|slots| {
        view_inputs(env, slots, pointers, move |index| {
            ViewSlot::srv(stage, index)
        })
    });
    match result {
        Ok(binds) => bind_views(env, binds),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn get_srvs(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    call(
        range(first, count, SRVS).and_then(|slots| {
            view_outputs(env, slots, output, |index| ViewSlot::srv(stage, index))
        }),
    )
}

fn cs_set_uavs(env: &mut Env<'_>) -> Outcome {
    let (first, count, input) = (env.arg(1), env.arg(2), env.arg(3));
    let result = (|| {
        let length = bindings::compute_uav_slots(env, env.arg(0))?;
        let slots = range(first, count, UAVS)?;
        view_inputs(env, slots, input, ViewSlot::cs_uav).map(|binds| {
            binds.enumerate().map(move |(index, (slot, pointer))| {
                (
                    slot,
                    if first as usize + index < length {
                        pointer
                    } else {
                        0
                    },
                )
            })
        })
    })();
    match result {
        Ok(binds) => {
            let binds: smallvec::SmallVec<[_; UAVS]> = binds.collect();
            let values = env.arg(4);
            if let Err(error) =
                reset_counters(env, binds.iter().map(|&(_, pointer)| pointer), values)
            {
                return Outcome::Return(error.hresult());
            }
            bind_views(env, binds)
        }
        Err(error) => Outcome::Return(Error::hresult(error)),
    }
}

fn cs_get_uavs(env: &mut Env<'_>) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    call(
        range(first, count, UAVS)
            .and_then(|slots| view_outputs(env, slots, output, ViewSlot::cs_uav)),
    )
}

fn om_targets(
    env: &Env<'_>,
    count: u32,
    input: u32,
    depth: u32,
) -> Result<Vec<(ViewSlot, u32)>, Error> {
    let slots = range(0, count, RENDER_TARGETS)?;
    let assigned = view_inputs(env, slots, input, ViewSlot::rtv)?;
    let empty = (count as usize..RENDER_TARGETS).map(|slot| (ViewSlot::rtv(slot).unwrap(), 0));
    Ok(assigned
        .chain(empty)
        .chain([(ViewSlot::DSV, depth)])
        .collect())
}

fn om_set_targets(env: &mut Env<'_>) -> Outcome {
    match om_targets(env, env.arg(1), env.arg(2), env.arg(3)) {
        Ok(binds) => bind_views(env, binds),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn om_set_uavs(env: &mut Env<'_>) -> Outcome {
    let [count, targets, depth, first, uavs, pointers] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    let result = (|| {
        let mut binds = if count == u32::MAX {
            Vec::new()
        } else {
            om_targets(env, count, targets, depth)?
        };
        let counters = binds.len();
        if uavs != u32::MAX {
            let length = bindings::output_uav_slots(env, env.arg(0))?;
            let slots = range(first, uavs, length)?;
            binds.extend(view_inputs(env, slots, pointers, ViewSlot::om_uav)?);
        }
        Ok((binds, counters))
    })();
    match result {
        Ok((binds, counters)) => {
            let values = env.arg(7);
            if let Err(error) = reset_counters(
                env,
                binds[counters..].iter().map(|&(_, pointer)| pointer),
                values,
            ) {
                return Outcome::Return(error.hresult());
            }
            bind_views(env, binds)
        }
        Err(error) => Outcome::Return(Error::hresult(error)),
    }
}

fn om_target_outputs(env: &mut Env<'_>, count: u32, output: u32, depth: u32) -> Result<(), Error> {
    view_outputs(env, range(0, count, RENDER_TARGETS)?, output, ViewSlot::rtv)?;
    let view = groups(env)?
        .view(ViewSlot::DSV)
        .map_or(0, |view| view.pointer);
    reference_array(env, depth, &[view])
}

fn om_get_targets(env: &mut Env<'_>) -> Outcome {
    let (count, output, depth) = (env.arg(1), env.arg(2), env.arg(3));
    call(om_target_outputs(env, count, output, depth))
}

fn om_get_uavs(env: &mut Env<'_>) -> Outcome {
    let [count, output, depth, first, uavs, pointers] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    call((|| {
        om_target_outputs(env, count, output, depth)?;
        view_outputs(env, range(first, uavs, UAVS)?, pointers, ViewSlot::om_uav)
    })())
}

fn rs_set_state(env: &mut Env<'_>) -> Outcome {
    let (context, rasterizer) = (env.arg(0), env.arg(1));
    bindings::set_rasterizer(env, context, rasterizer)
}

fn rs_get_state(env: &mut Env<'_>) -> Outcome {
    let output = env.arg(1);
    call((|| {
        let state = groups(env)?.rs.state;
        reference_array(env, output, &[state])
    })())
}

fn rs_set_viewports(env: &mut Env<'_>) -> Outcome {
    let (context, count, input) = (env.arg(0), env.arg(1), env.arg(2));
    call((|| {
        range(0, count, VIEWPORTS)?;
        let viewports = array::<D3D11_VIEWPORT>(env, input, count)?;
        bindings::state_mut(env, context)?.set_viewports(&viewports);
        Ok(())
    })())
}

fn rs_set_scissors(env: &mut Env<'_>) -> Outcome {
    let (context, count, input) = (env.arg(0), env.arg(1), env.arg(2));
    call((|| {
        range(0, count, VIEWPORTS)?;
        let scissors = array::<RECT>(env, input, count)?;
        bindings::state_mut(env, context)?.set_scissors(&scissors);
        Ok(())
    })())
}

fn rs_get_viewports(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    call((|| {
        let state = groups(env)?.rs.clone();
        counted_output(env, count, output, &state.viewports[..state.viewport_count])
    })())
}

fn rs_get_scissors(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    call((|| {
        let state = groups(env)?.rs.clone();
        counted_output(env, count, output, &state.scissors[..state.scissor_count])
    })())
}

fn counted_output<T: Pod>(
    env: &mut Env<'_>,
    count: u32,
    output: u32,
    values: &[T],
) -> Result<(), Error> {
    if output != 0 {
        let capacity = (read::<u32>(env, count)? as usize).min(VIEWPORTS);
        let mut data = [T::zeroed(); VIEWPORTS];
        let len = values.len().min(capacity);
        data[..len].copy_from_slice(&values[..len]);
        output_array(env, output, &data[..capacity])?;
    }
    write(env, count, values.len() as u32)
}

fn om_set_blend(env: &mut Env<'_>) -> Outcome {
    let [context, blend, factor, mask] = std::array::from_fn(|index| env.arg(index as u32));
    let factor = if factor == 0 {
        Ok([1.; 4])
    } else {
        read(env, factor)
    };
    match factor {
        Ok(factor) => bindings::set_blend(env, context, blend, factor, mask),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn om_get_blend(env: &mut Env<'_>) -> Outcome {
    let (output, factor, mask) = (env.arg(1), env.arg(2), env.arg(3));
    call((|| {
        let om = groups(env)?.om.clone();
        reference_array(env, output, &[om.blend])?;
        optional(env, factor, om.blend_factor)?;
        optional(env, mask, om.sample_mask)
    })())
}

fn om_set_depth(env: &mut Env<'_>) -> Outcome {
    let (context, depth, reference) = (env.arg(0), env.arg(1), env.arg(2));
    bindings::set_depth_stencil(env, context, depth, reference)
}

fn om_get_depth(env: &mut Env<'_>) -> Outcome {
    let (output, reference) = (env.arg(1), env.arg(2));
    call((|| {
        let om = groups(env)?.om.clone();
        reference_array(env, output, &[om.depth_stencil])?;
        optional(env, reference, om.stencil_reference)
    })())
}

fn set_predication(env: &mut Env<'_>) -> Outcome {
    let (context, predicate, value) = (env.arg(0), env.arg(1), env.arg(2) != 0);
    bindings::set_predication(env, context, predicate, value)
}

fn get_predication(env: &mut Env<'_>) -> Outcome {
    let (pointer, value) = (env.arg(1), env.arg(2));
    call((|| {
        let predication = *groups(env)?.predication;
        reference_array(env, pointer, &[predication.predicate])?;
        optional(env, value, i32::from(predication.value))
    })())
}

fn so_set_targets(env: &mut Env<'_>) -> Outcome {
    let [context, count, targets, offsets] = std::array::from_fn(|index| env.arg(index as u32));
    let targets = (|| {
        range(0, count, STREAM_OUTPUTS)?;
        let pointers = array::<u32>(env, targets, count)?;
        Ok(pointers.into_iter().zip(array::<u32>(env, offsets, count)?))
    })();
    match targets {
        Ok(targets) => bindings::set_stream_output(env, context, targets),
        Err(error) => Outcome::Return(Error::hresult(error)),
    }
}

fn so_get_targets(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    call((|| {
        let slots = range(0, count, STREAM_OUTPUTS)?;
        let buffers = groups(env)?.so.buffers;
        reference_array(env, output, &buffers[slots])
    })())
}

fn map_resource(env: &mut Env<'_>) -> Outcome {
    let [pointer, subresource, mode, flags, out] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    call((|| {
        if owned(env, pointer).is_none() {
            return Err(Error::InvalidArgument);
        }
        writable::<D3D11_MAPPED_SUBRESOURCE>(env, out)?;
        let mapped = if is_deferred(env) {
            #[cfg(feature = "gpu")]
            {
                let context = env.arg(0);
                let mapped =
                    deferred::map_resource(env, context, pointer, subresource, mode, flags)?;
                #[cfg(feature = "d3d9-counters")]
                gpu::count_map(env.ext, false);
                mapped
            }
            #[cfg(not(feature = "gpu"))]
            return Err(Error::InvalidArgument);
        } else {
            map_subresource(env, pointer, subresource, mode, flags)?
        };
        write(env, out, mapped)
    })())
}

pub(super) fn map_subresource(
    env: &mut Env<'_>,
    pointer: u32,
    subresource: u32,
    mode: u32,
    flags: u32,
) -> Result<D3D11_MAPPED_SUBRESOURCE, Error> {
    let table = table(env);
    let resource = ops::object(env, table, pointer)?
        .resource()
        .ok_or(Error::InvalidArgument)?;
    let request = map::Map::admit(resource, subresource, mode, flags)?;
    #[cfg(feature = "gpu")]
    let staging_wait = match request {
        map::Map::Staging { wait: false, .. } => {
            gpu::wait_staging(env, pointer, subresource, false)?;
            false
        }
        map::Map::Staging { wait: true, .. } => true,
        _ => false,
    };
    #[cfg(not(feature = "gpu"))]
    let _ = request;
    #[cfg(feature = "gpu")]
    let text = gpu::shadow_text(env, pointer, subresource);
    let object = table.get_mut(&mut env.sys.objects, pointer).unwrap();
    #[cfg(feature = "gpu")]
    let backing = object.backing().and_then(|backing| backing.clone());
    #[cfg(feature = "gpu")]
    let mut pre_pending = if backing.is_some() {
        object.pending().remove(&subresource)
    } else {
        None
    };
    let storage = object.mapping().ok_or(Error::InvalidArgument)?;
    let base = storage.pointer();
    let alloc = storage.allocation();
    let layout0 = storage.layout(subresource);
    let at0 = layout0.slice(base, 0);
    let len0 = layout0.size();
    #[cfg(feature = "gpu")]
    let wide = crate::win64::is_wide(env.ext);
    #[cfg(feature = "gpu")]
    if wide && backing.is_some() && storage.mirror_only(subresource) {
        if mode == 4 {
            storage.set_mirror_only(subresource, false);
        } else if crate::win64::mirror_resident(env.ext, at0, len0) {
            let written = mode != 1;
            let _ = crate::win64::lend_direct(
                env.ext,
                env.cpu,
                crate::win64::Loan {
                    owner: alloc,
                    at: at0,
                    length: len0,
                    read: false,
                    written,
                },
            );
            if written {
                storage.set_mirror_only(subresource, false);
            }
        } else {
            storage.staging_gpu_overwrite(subresource);
        }
    }
    if mode == 4 {
        storage.clear_needs_zero(subresource);
    }
    #[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
    let constant_time = request == map::Map::Dynamic && !storage.dynamic_shadow_stale(subresource);
    #[cfg(feature = "gpu")]
    let mut synced_gpu = false;
    let mut full_downloaded = false;
    #[cfg(feature = "gpu")]
    let mut wrote_mirror_only = false;
    let map_result = storage.map(subresource, mode, flags, false, |layout, slice, parts| {
        #[cfg(feature = "gpu")]
        if let Some(backing) = &backing {
            let full_single =
                parts.len() == 1 && parts[0] == layout.full() && layout.depth() == 1 && slice == 0;
            full_downloaded |= full_single;
            let direct_mirror = wide
                && mode == 1
                && full_single
                && !matches!(backing, crate::d3d11::resource::Backing::Blocks(_))
                && crate::win64::lend_direct(
                    env.ext,
                    env.cpu,
                    crate::win64::Loan {
                        owner: alloc,
                        at: layout.slice(base, 0),
                        length: layout.size(),
                        read: false,
                        written: false,
                    },
                )
                .unwrap_or(false);
            let shadow = gpu::Shadow {
                base,
                layout,
                slice,
                text,
            };
            let result = match gpu::finish_pre_readback(
                env.ext,
                env.cpu,
                &mut pre_pending,
                resource,
                subresource,
                shadow,
                parts,
            ) {
                Ok(true) => Ok(true),
                Ok(false) => gpu::download(
                    env.ext,
                    env.cpu,
                    backing,
                    resource,
                    subresource,
                    shadow,
                    parts,
                ),
                Err(e) => Err(e),
            };
            match result {
                Ok(synced) => {
                    synced_gpu |= synced;
                    if direct_mirror {
                        wrote_mirror_only = true;
                    }
                }
                Err(_) => {
                    if direct_mirror {
                        crate::win64::unlend_exact(env.ext, layout.slice(base, 0), layout.size());
                    }
                    return Err(map::Error::InvalidArgument);
                }
            }
        }
        #[cfg(not(feature = "gpu"))]
        let _ = (base, layout, slice, parts);
        Ok(())
    });
    let mapped = match map_result {
        Ok(mapped) => mapped,
        Err(error) => {
            #[cfg(feature = "gpu")]
            if let Some(pending) = pre_pending {
                table
                    .get_mut(&mut env.sys.objects, pointer)
                    .unwrap()
                    .pending()
                    .insert(subresource, pending);
            }
            return Err(error.into());
        }
    };
    if full_downloaded {
        storage.clear_needs_zero(subresource);
    } else if storage.take_needs_zero(subresource) {
        env.cpu
            .fill_memory(at0, 0, len0 as usize)
            .map_err(|_| Error::InvalidArgument)?;
    }
    #[cfg(feature = "gpu")]
    if wrote_mirror_only {
        storage.set_mirror_only(subresource, true);
    }
    #[cfg(feature = "gpu")]
    if let Some(pending) = pre_pending {
        gpu::retire_pending(env.ext, pending, staging_wait && !synced_gpu)?;
    } else if staging_wait {
        if synced_gpu {
            gpu::clear_staging_pending(env, pointer, subresource);
        } else {
            gpu::wait_staging(env, pointer, subresource, true)?;
        }
    }
    #[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
    gpu::count_map(env.ext, constant_time);
    Ok(mapped)
}

/// Take back a map of `resource`, by the context that recorded it if one did,
/// whose caller never got its address.
pub(super) fn drop_map(env: &mut Env<'_>, context: Option<u32>, resource: u32, subresource: u32) {
    #[cfg(feature = "gpu")]
    if let Some(context) = context {
        deferred::drop_map(env, context, resource);
    } else {
        let object = table(env).get_mut(&mut env.sys.objects, resource);
        if let Some(storage) = object.and_then(Object::mapping) {
            storage.unmap(subresource);
        }
    }
    #[cfg(not(feature = "gpu"))]
    let _ = (env, context, resource, subresource);
}

fn unmap_resource(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        let (resource, subresource) = (env.arg(1), env.arg(2));
        call(if is_deferred(env) {
            let context = env.arg(0);
            deferred::unmap_resource(env, context, resource, subresource)
        } else {
            gpu::unmap_buffer(env, resource, subresource)
        })
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = env;
        Outcome::Return(0)
    }
}

macro_rules! gpu_methods {
    ($($name:ident),+ $(,)?) => {$(
        fn $name(env: &mut Env<'_>) -> Outcome {
            #[cfg(feature = "gpu")]
            return call(if is_deferred(env) {
                deferred::record(env, stringify!($name))
            } else {
                gpu::$name(env)
            });
            #[cfg(not(feature = "gpu"))]
            let _ = env;
            #[cfg(not(feature = "gpu"))]
            Outcome::Return(0)
        }
    )+};
}

gpu_methods!(
    copy_region,
    copy_resource,
    update_resource,
    clear_color,
    clear_depth,
    resolve,
    generate_mips,
    flush
);

gpu_methods!(
    draw,
    draw_indexed,
    draw_instanced,
    draw_indexed_instanced,
    draw_indirect,
    draw_indexed_indirect,
    dispatch,
    dispatch_indirect,
    clear_uav_uint,
    clear_uav_float,
);

gpu_methods!(begin_query, end_query);

fn get_data(env: &mut Env<'_>) -> Outcome {
    if is_deferred(env) {
        return Outcome::Return(Error::InvalidArgument.hresult());
    }
    #[cfg(feature = "gpu")]
    return status(gpu::get_data(env));
    #[cfg(not(feature = "gpu"))]
    {
        let _ = env;
        Outcome::Return(1)
    }
}

fn set_min_lod(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    if is_deferred(env) {
        return call(deferred::record(env, "set_min_lod"));
    }
    let (context, resource, lod) = (env.arg(0), env.arg(1), f32::from_bits(env.arg(2)));
    call(bindings::set_min_lod(env, context, resource, lod))
}

fn min_lod(env: &mut Env<'_>) -> Outcome {
    let lod = owned(env, env.arg(1))
        .and_then(Object::min_lod)
        .unwrap_or_default();
    Outcome::ReturnF32(lod)
}

fn discard(_: &mut Env<'_>) -> Outcome {
    // Undefined contents can retain their previous value until the next write.
    Outcome::Return(0)
}

gpu_methods!(clear_view, copy_structure_count, draw_auto);

fn reset_counters(
    env: &mut Env<'_>,
    pointers: impl Iterator<Item = u32>,
    initial: u32,
) -> Result<(), Error> {
    #[cfg(feature = "gpu")]
    {
        if initial == 0 {
            return Ok(());
        }
        let context = env.arg(0);
        let pointers: smallvec::SmallVec<[_; UAVS]> = pointers.collect();
        let values = array::<u32>(env, initial, pointers.len() as u32)?;
        bindings::reset_counters(env, context, pointers.into_iter().zip(values))
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (env, pointers, initial);
        Ok(())
    }
}
