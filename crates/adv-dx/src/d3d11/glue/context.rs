//! Context state and guest array marshaling.
pub(super) use super::with_context;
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

// The GPU paths run inside a context method, whose receiver is set via `with_context`.

pub(super) fn current_id(env: &ServiceEnv<'_>) -> u32 {
    env.ext
        .get::<State>()
        .current_context
        .expect("D3D11 context operation outside with_context")
        .0
}

pub(super) fn groups<'a>(env: &'a ServiceEnv<'_>) -> Result<&'a Snapshot, Error> {
    bindings::groups(env, current_id(env))
}

#[cfg(feature = "gpu")]
pub(super) fn owner(env: &ServiceEnv<'_>) -> Result<u32, Error> {
    let (context, device) = env
        .ext
        .get::<State>()
        .current_context
        .expect("D3D11 context operation outside with_context");
    if device != 0 {
        Ok(device)
    } else {
        bindings::owner(env, context)
    }
}

pub(super) fn owned<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Object> {
    let (context, device) = env
        .ext
        .get::<State>()
        .current_context
        .expect("D3D11 context operation outside with_context");
    let device = if device != 0 {
        device
    } else {
        bindings::owner(env, context).ok()?
    };
    let object = table(env).get(&env.services.objects, pointer)?;
    (object.device() == Some(device)).then_some(object)
}

/// Whether `context` is one whose calls are recorded.
pub(super) fn is_recording(env: &ServiceEnv<'_>, context: u32) -> bool {
    deferred::current(env, context).is_some()
}

fn is_deferred(env: &ServiceEnv<'_>) -> bool {
    deferred::current(env, current_id(env)).is_some()
}

fn on_context(
    env: &mut Env<'_>,
    f: impl FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome,
) -> Outcome {
    let context = env.arg(0);
    crate::run_service_with(env, |env| with_context(env, context, |env| f(env, context)))
}

fn range(first: u32, count: u32, limit: usize) -> Result<Range<usize>, Error> {
    let end = first
        .checked_add(count)
        .filter(|&end| end as usize <= limit)
        .ok_or(Error::InvalidArgument)?;
    Ok(first as usize..end as usize)
}

pub(super) fn output_array<T: Pod>(
    env: &mut ServiceEnv<'_>,
    address: u32,
    values: &[T],
) -> Result<(), Error> {
    if address != 0 {
        env.vm
            .mem_mut()
            .write(u64::from(address), bytemuck::cast_slice(values))
            .map_err(|_| Error::InvalidArgument)?;
    }
    Ok(())
}

pub(super) fn optional<T: Pod>(
    env: &mut ServiceEnv<'_>,
    address: u32,
    value: T,
) -> Result<(), Error> {
    if address != 0 {
        write(env, address, value)?;
    }
    Ok(())
}

fn reference_array(env: &mut ServiceEnv<'_>, address: u32, pointers: &[u32]) -> Result<(), Error> {
    if address != 0 {
        let table = table(env);
        output_array(env, address, pointers)?;
        for &pointer in pointers {
            if pointer != 0 {
                table.add_ref(&mut env.services.objects, pointer)?;
            }
        }
    }
    Ok(())
}

fn clear(env: &mut Env<'_>) -> Outcome {
    on_context(env, bindings::clear)
}

/// Drops the immediate context's bindings of swap chain buffers before a resize (GFX-DXGI-6).
#[cfg(feature = "gpu")]
pub(super) fn unbind_buffers(
    env: &mut ServiceEnv<'_>,
    device: u32,
    buffers: &[u32],
    released: &mut Release,
) {
    let table = table(env);
    let objects = &mut env.services.objects;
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
    let layout = env.arg(1);
    on_context(env, |env, context| {
        bindings::set_input_layout(env, context, layout)
    })
}

fn ia_get_layout(env: &mut Env<'_>) -> Outcome {
    let out = env.arg(1);
    on_context(env, |env, _| {
        call((|| {
            let layout = groups(env)?.ia.layout;
            reference_array(env, out, &[layout])
        })())
    })
}

fn ia_set_vertices(env: &mut Env<'_>) -> Outcome {
    let [_, first, count, buffers, strides, offsets] =
        std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let mut vertices = [VertexBuffer::default(); STREAMS];
        let result = (|| {
            range(first, count, STREAMS)?;
            let n = count as usize;
            let mut buf_ptrs = [0u32; STREAMS];
            let mut stride_vals = [0u32; STREAMS];
            let mut offset_vals = [0u32; STREAMS];
            array_into(env, buffers, &mut buf_ptrs[..n])?;
            array_into(env, strides, &mut stride_vals[..n])?;
            array_into(env, offsets, &mut offset_vals[..n])?;
            for i in 0..n {
                vertices[i] = VertexBuffer {
                    buffer: buf_ptrs[i],
                    stride: stride_vals[i],
                    offset: offset_vals[i],
                };
            }
            Ok(n)
        })();
        match result {
            Ok(n) => bindings::set_vertices(env, context, first as usize, &mut vertices[..n]),
            Err(error) => ServiceOutcome::Return(Error::hresult(error)),
        }
    })
}

fn ia_get_vertices(env: &mut Env<'_>) -> Outcome {
    let [first, count, buffers, strides, offsets] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    on_context(env, |env, _| {
        call((|| {
            let slots = range(first, count, STREAMS)?;
            let n = slots.len();
            let mut refs = [0u32; STREAMS];
            let mut strides_data = [0u32; STREAMS];
            let mut offsets_data = [0u32; STREAMS];
            {
                let vertices = &groups(env)?.ia.vertices[slots];
                for (i, entry) in vertices.iter().enumerate() {
                    refs[i] = entry.buffer;
                    strides_data[i] = entry.stride;
                    offsets_data[i] = entry.offset;
                }
            }
            reference_array(env, buffers, &refs[..n])?;
            output_array(env, strides, &strides_data[..n])?;
            output_array(env, offsets, &offsets_data[..n])
        })())
    })
}

fn ia_set_index(env: &mut Env<'_>) -> Outcome {
    let indices = IndexBuffer {
        buffer: env.arg(1),
        format: env.arg(2),
        offset: env.arg(3),
    };
    on_context(env, |env, context| {
        bindings::set_indices(env, context, indices)
    })
}

fn ia_get_index(env: &mut Env<'_>) -> Outcome {
    let (buffer, format, offset) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call((|| {
            let index = groups(env)?.ia.indices;
            reference_array(env, buffer, &[index.buffer])?;
            optional(env, format, index.format)?;
            optional(env, offset, index.offset)
        })())
    })
}

fn ia_set_topology(env: &mut Env<'_>) -> Outcome {
    let topology = env.arg(1);
    on_context(env, |env, context| {
        call(bindings::set_topology(env, context, topology))
    })
}

fn ia_get_topology(env: &mut Env<'_>) -> Outcome {
    let out = env.arg(1);
    on_context(env, |env, _| {
        call((|| {
            let topology = groups(env)?.ia.topology;
            write(env, out, topology)
        })())
    })
}

fn set_shader(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let [_, shader, instances, count] = std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let decoded = (|| {
            let new = bindings::stage_shader(env, context, stage, shader)?;
            if count > 256 {
                return Err(Error::InvalidArgument);
            }
            let classes = if new == 0 || count == 0 {
                Vec::new()
            } else {
                array::<u32>(env, instances, count)?
            };
            Ok((new, classes))
        })();
        match decoded {
            Ok((new, classes)) => bindings::set_shader(env, context, stage, new, classes),
            Err(error) => ServiceOutcome::Return(error.hresult()),
        }
    })
}

fn get_shader(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (out, instances, count) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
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
    })
}

fn set_constants(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constants(env, stage, None)
}

fn set_constants1(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constants(env, stage, Some((env.arg(4), env.arg(5))))
}

fn constants(env: &mut Env<'_>, stage: Stage, windows: Option<(u32, u32)>) -> Outcome {
    let [_, first, count, buffers] = std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let mut constants = [ConstantBuffer::default(); CONSTANTS];
        let result = (|| {
            range(first, count, CONSTANTS)?;
            let n = count as usize;
            let mut pointers = [0u32; CONSTANTS];
            array_into(env, buffers, &mut pointers[..n])?;
            let (starts_addr, sizes_addr) = windows.unwrap_or_default();
            let mut starts = [0u32; CONSTANTS];
            if starts_addr != 0 {
                array_into(env, starts_addr, &mut starts[..n])?;
            }
            let mut sizes = [4096u32; CONSTANTS];
            if sizes_addr != 0 {
                array_into(env, sizes_addr, &mut sizes[..n])?;
            }
            for i in 0..n {
                constants[i] = ConstantBuffer {
                    buffer: pointers[i],
                    first: starts[i],
                    count: sizes[i],
                };
            }
            Ok(n)
        })();
        match result {
            Ok(n) => {
                bindings::set_constants(env, context, stage, first as usize, &mut constants[..n])
            }
            Err(error) => ServiceOutcome::Return(Error::hresult(error)),
        }
    })
}

fn get_constants(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constant_outputs(env, stage, (0, 0))
}

fn get_constants1(env: &mut Env<'_>, stage: Stage) -> Outcome {
    constant_outputs(env, stage, (env.arg(4), env.arg(5)))
}

fn constant_outputs(env: &mut Env<'_>, stage: Stage, windows: (u32, u32)) -> Outcome {
    let (first, count, buffers) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call((|| {
            let slots = range(first, count, CONSTANTS)?;
            let n = slots.len();
            let mut refs = [0u32; CONSTANTS];
            let mut starts = [0u32; CONSTANTS];
            let mut sizes = [0u32; CONSTANTS];
            {
                let constants = &groups(env)?.stages[stage as usize].constants[slots];
                for (i, entry) in constants.iter().enumerate() {
                    refs[i] = entry.buffer;
                    starts[i] = entry.first;
                    sizes[i] = entry.count;
                }
            }
            reference_array(env, buffers, &refs[..n])?;
            output_array(env, windows.0, &starts[..n])?;
            output_array(env, windows.1, &sizes[..n])
        })())
    })
}

fn set_samplers(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let [_, first, count, input] = std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let mut samplers = [0u32; SAMPLERS];
        let result = range(first, count, SAMPLERS).and_then(|slots| {
            let n = slots.len();
            array_into(env, input, &mut samplers[..n])?;
            Ok(n)
        });
        match result {
            Ok(n) => {
                bindings::set_samplers(env, context, stage, first as usize, &mut samplers[..n])
            }
            Err(error) => ServiceOutcome::Return(error.hresult()),
        }
    })
}

fn get_samplers(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call((|| {
            let slots = range(first, count, SAMPLERS)?;
            let n = slots.len();
            let mut samplers = [0u32; SAMPLERS];
            samplers[..n].copy_from_slice(&groups(env)?.stages[stage as usize].samplers[slots]);
            reference_array(env, output, &samplers[..n])
        })())
    })
}

fn read_view_inputs<const N: usize>(
    env: &ServiceEnv<'_>,
    range: Range<usize>,
    address: u32,
    slot: impl Fn(usize) -> Option<ViewSlot>,
    out: &mut [(ViewSlot, u32); N],
) -> Result<usize, Error> {
    let n = range.len();
    let mut pointers = [0u32; N];
    array_into(env, address, &mut pointers[..n])?;
    for (i, index) in range.enumerate() {
        out[i] = (slot(index).unwrap(), pointers[i]);
    }
    Ok(n)
}

fn view_outputs(
    env: &mut ServiceEnv<'_>,
    range: Range<usize>,
    output: u32,
    slot: impl Fn(usize) -> Option<ViewSlot>,
) -> Result<(), Error> {
    let n = range.len();
    let mut pointers = [0u32; SRVS];
    {
        let groups = groups(env)?;
        for (i, index) in range.enumerate() {
            pointers[i] = groups
                .view(slot(index).unwrap())
                .map_or(0, |view| view.pointer);
        }
    }
    reference_array(env, output, &pointers[..n])
}

fn set_srvs(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, pointers) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, context| {
        let result = range(first, count, SRVS).and_then(|slots| {
            let n = slots.len();
            if n <= 16 {
                let mut buf = [0u32; 16];
                array_into(env, pointers, &mut buf[..n])?;
                Ok(bindings::set_srvs(
                    env,
                    context,
                    stage,
                    slots.start,
                    &buf[..n],
                ))
            } else {
                let mut buf = [0u32; SRVS];
                array_into(env, pointers, &mut buf[..n])?;
                Ok(bindings::set_srvs(
                    env,
                    context,
                    stage,
                    slots.start,
                    &buf[..n],
                ))
            }
        });
        match result {
            Ok(outcome) => outcome,
            Err(error) => ServiceOutcome::Return(error.hresult()),
        }
    })
}

fn get_srvs(env: &mut Env<'_>, stage: Stage) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call(range(first, count, SRVS).and_then(|slots| {
            view_outputs(env, slots, output, |index| ViewSlot::srv(stage, index))
        }))
    })
}

fn cs_set_uavs(env: &mut Env<'_>) -> Outcome {
    let (first, count, input, values) = (env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    on_context(env, |env, context| {
        let mut binds = [(ViewSlot::DSV, 0u32); UAVS];
        let result = (|| {
            let length = bindings::compute_uav_slots(env, context)?;
            let slots = range(first, count, UAVS)?;
            let supported = length.saturating_sub(slots.start);
            let n = read_view_inputs(env, slots, input, ViewSlot::cs_uav, &mut binds)?;
            for (_, pointer) in binds[..n].iter_mut().skip(supported) {
                *pointer = 0;
            }
            Ok(n)
        })();
        match result {
            Ok(n) => {
                if let Err(error) = reset_counters(env, context, &binds[..n], values) {
                    return ServiceOutcome::Return(error.hresult());
                }
                bindings::bind_views(env, context, &binds[..n])
            }
            Err(error) => ServiceOutcome::Return(Error::hresult(error)),
        }
    })
}

fn cs_get_uavs(env: &mut Env<'_>) -> Outcome {
    let (first, count, output) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call(
            range(first, count, UAVS)
                .and_then(|slots| view_outputs(env, slots, output, ViewSlot::cs_uav)),
        )
    })
}

fn om_targets(
    env: &ServiceEnv<'_>,
    count: u32,
    input: u32,
    depth: u32,
) -> Result<[(ViewSlot, u32); RENDER_TARGETS + 1], Error> {
    range(0, count, RENDER_TARGETS)?;
    let n = count as usize;
    let mut rtvs = [0u32; RENDER_TARGETS];
    array_into(env, input, &mut rtvs[..n])?;
    let mut binds = [(ViewSlot::DSV, 0u32); RENDER_TARGETS + 1];
    for (slot, &pointer) in rtvs.iter().enumerate() {
        binds[slot] = (ViewSlot::rtv(slot).unwrap(), pointer);
    }
    binds[RENDER_TARGETS] = (ViewSlot::DSV, depth);
    Ok(binds)
}

fn om_set_targets(env: &mut Env<'_>) -> Outcome {
    let (count, targets, depth) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, context| {
        match om_targets(env, count, targets, depth) {
            Ok(binds) => bindings::bind_views(env, context, &binds),
            Err(error) => ServiceOutcome::Return(error.hresult()),
        }
    })
}

fn om_set_uavs(env: &mut Env<'_>) -> Outcome {
    let [count, targets, depth, first, uavs, pointers, values] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    on_context(env, |env, context| {
        let mut binds = [(ViewSlot::DSV, 0u32); RENDER_TARGETS + 1 + UAVS];
        let result = (|| {
            let mut len = 0;
            if count != u32::MAX {
                let tv = om_targets(env, count, targets, depth)?;
                binds[..tv.len()].copy_from_slice(&tv);
                len = tv.len();
            }
            let targets_len = len;
            if uavs != u32::MAX {
                let length = bindings::output_uav_slots(env, context)?;
                let slots = range(first, uavs, length)?;
                let mut uav_binds = [(ViewSlot::DSV, 0u32); UAVS];
                let n = read_view_inputs(env, slots, pointers, ViewSlot::om_uav, &mut uav_binds)?;
                binds[len..len + n].copy_from_slice(&uav_binds[..n]);
                len += n;
            }
            Ok((targets_len, len))
        })();
        match result {
            Ok((targets_len, len)) => {
                if let Err(error) = reset_counters(env, context, &binds[targets_len..len], values) {
                    return ServiceOutcome::Return(error.hresult());
                }
                bindings::bind_views(env, context, &binds[..len])
            }
            Err(error) => ServiceOutcome::Return(Error::hresult(error)),
        }
    })
}

fn om_target_outputs(
    env: &mut ServiceEnv<'_>,
    count: u32,
    output: u32,
    depth: u32,
) -> Result<(), Error> {
    view_outputs(env, range(0, count, RENDER_TARGETS)?, output, ViewSlot::rtv)?;
    let view = groups(env)?
        .view(ViewSlot::DSV)
        .map_or(0, |view| view.pointer);
    reference_array(env, depth, &[view])
}

fn om_get_targets(env: &mut Env<'_>) -> Outcome {
    let (count, output, depth) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call(om_target_outputs(env, count, output, depth))
    })
}

fn om_get_uavs(env: &mut Env<'_>) -> Outcome {
    let [count, output, depth, first, uavs, pointers] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    on_context(env, |env, _| {
        call((|| {
            om_target_outputs(env, count, output, depth)?;
            view_outputs(env, range(first, uavs, UAVS)?, pointers, ViewSlot::om_uav)
        })())
    })
}

fn rs_set_state(env: &mut Env<'_>) -> Outcome {
    let rasterizer = env.arg(1);
    on_context(env, |env, context| {
        bindings::set_rasterizer(env, context, rasterizer)
    })
}

fn rs_get_state(env: &mut Env<'_>) -> Outcome {
    let output = env.arg(1);
    on_context(env, |env, _| {
        call((|| {
            let state = groups(env)?.rs.state;
            reference_array(env, output, &[state])
        })())
    })
}

fn rs_set_viewports(env: &mut Env<'_>) -> Outcome {
    let (count, input) = (env.arg(1), env.arg(2));
    on_context(env, |env, context| {
        call((|| {
            range(0, count, VIEWPORTS)?;
            let n = count as usize;
            let mut viewports = [bytemuck::Zeroable::zeroed(); VIEWPORTS];
            array_into(env, input, &mut viewports[..n])?;
            bindings::state_mut(env, context)?.set_viewports(&viewports[..n]);
            Ok(())
        })())
    })
}

fn rs_set_scissors(env: &mut Env<'_>) -> Outcome {
    let (count, input) = (env.arg(1), env.arg(2));
    on_context(env, |env, context| {
        call((|| {
            range(0, count, VIEWPORTS)?;
            let n = count as usize;
            let mut scissors = [bytemuck::Zeroable::zeroed(); VIEWPORTS];
            array_into(env, input, &mut scissors[..n])?;
            bindings::state_mut(env, context)?.set_scissors(&scissors[..n]);
            Ok(())
        })())
    })
}

fn rs_get_viewports(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    on_context(env, |env, _| {
        call((|| {
            let state = groups(env)?.rs.clone();
            counted_output(env, count, output, &state.viewports[..state.viewport_count])
        })())
    })
}

fn rs_get_scissors(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    on_context(env, |env, _| {
        call((|| {
            let state = groups(env)?.rs.clone();
            counted_output(env, count, output, &state.scissors[..state.scissor_count])
        })())
    })
}

fn counted_output<T: Pod>(
    env: &mut ServiceEnv<'_>,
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
    let [_, blend, factor_ptr, mask] = std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let factor = if factor_ptr == 0 {
            Ok([1.; 4])
        } else {
            read(env, factor_ptr)
        };
        match factor {
            Ok(factor) => bindings::set_blend(env, context, blend, factor, mask),
            Err(error) => ServiceOutcome::Return(error.hresult()),
        }
    })
}

fn om_get_blend(env: &mut Env<'_>) -> Outcome {
    let (output, factor, mask) = (env.arg(1), env.arg(2), env.arg(3));
    on_context(env, |env, _| {
        call((|| {
            let om = groups(env)?.om.clone();
            reference_array(env, output, &[om.blend])?;
            optional(env, factor, om.blend_factor)?;
            optional(env, mask, om.sample_mask)
        })())
    })
}

fn om_set_depth(env: &mut Env<'_>) -> Outcome {
    let (depth, reference) = (env.arg(1), env.arg(2));
    on_context(env, |env, context| {
        bindings::set_depth_stencil(env, context, depth, reference)
    })
}

fn om_get_depth(env: &mut Env<'_>) -> Outcome {
    let (output, reference) = (env.arg(1), env.arg(2));
    on_context(env, |env, _| {
        call((|| {
            let om = groups(env)?.om.clone();
            reference_array(env, output, &[om.depth_stencil])?;
            optional(env, reference, om.stencil_reference)
        })())
    })
}

fn set_predication(env: &mut Env<'_>) -> Outcome {
    let (predicate, value) = (env.arg(1), env.arg(2) != 0);
    on_context(env, |env, context| {
        bindings::set_predication(env, context, predicate, value)
    })
}

fn get_predication(env: &mut Env<'_>) -> Outcome {
    let (pointer, value) = (env.arg(1), env.arg(2));
    on_context(env, |env, _| {
        call((|| {
            let predication = *groups(env)?.predication;
            reference_array(env, pointer, &[predication.predicate])?;
            optional(env, value, i32::from(predication.value))
        })())
    })
}

fn so_set_targets(env: &mut Env<'_>) -> Outcome {
    let [_, count, targets, offsets] = std::array::from_fn(|index| env.arg(index as u32));
    on_context(env, |env, context| {
        let mut pointers = [0u32; STREAM_OUTPUTS];
        let mut offset_vals = [0u32; STREAM_OUTPUTS];
        let result = (|| {
            range(0, count, STREAM_OUTPUTS)?;
            let n = count as usize;
            array_into(env, targets, &mut pointers[..n])?;
            array_into(env, offsets, &mut offset_vals[..n])?;
            Ok(n)
        })();
        match result {
            Ok(n) => bindings::set_stream_output(
                env,
                context,
                pointers[..n]
                    .iter()
                    .copied()
                    .zip(offset_vals[..n].iter().copied()),
            ),
            Err(error) => ServiceOutcome::Return(Error::hresult(error)),
        }
    })
}

fn so_get_targets(env: &mut Env<'_>) -> Outcome {
    let (count, output) = (env.arg(1), env.arg(2));
    on_context(env, |env, _| {
        call((|| {
            let slots = range(0, count, STREAM_OUTPUTS)?;
            let buffers = groups(env)?.so.buffers;
            reference_array(env, output, &buffers[slots])
        })())
    })
}

/// `D3D11_MAPPED_SUBRESOURCE` in 64-bit layout.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MappedSubresource64 {
    data: u64,
    row_pitch: u32,
    depth_pitch: u32,
}

fn map_resource(env: &mut Env<'_>) -> Outcome {
    let [pointer, subresource, mode, flags, out] =
        std::array::from_fn(|index| env.arg(index as u32 + 1));
    on_context(env, |env, _| {
        map_context(env, pointer, subresource, mode, flags, u64::from(out))
    })
}

fn map_context(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    mode: u32,
    flags: u32,
    out: u64,
) -> ServiceOutcome {
    let wide = env.is_64();
    let size = if wide {
        size_of::<MappedSubresource64>()
    } else {
        size_of::<D3D11_MAPPED_SUBRESOURCE>()
    };
    if owned(env, pointer).is_none() || out == 0 || !env.mem().accessible(out, size, Prot::WRITE) {
        return call(Err(Error::InvalidArgument));
    }
    let mapped = if is_deferred(env) {
        #[cfg(feature = "gpu")]
        {
            deferred::map_resource(env, current_id(env), pointer, subresource, mode, flags).inspect(
                |_| {
                    #[cfg(feature = "d3d9-counters")]
                    gpu::count_map(env.ext, false);
                },
            )
        }
        #[cfg(not(feature = "gpu"))]
        Err(Error::InvalidArgument)
    } else {
        map_subresource_inner(env, pointer, subresource, mode, flags, true)
    };
    match mapped {
        Ok(mapped) if wide => {
            let mapped = MappedSubresource64 {
                data: mapped.data,
                row_pitch: mapped.row_pitch,
                depth_pitch: mapped.depth_pitch,
            };
            call(
                env.mem_mut()
                    .write(out, bytemuck::bytes_of(&mapped))
                    .map_err(|_| Error::InvalidArgument),
            )
        }
        Ok(mapped) => call(write(env, out as u32, mapped.to_win32())),
        #[cfg(feature = "gpu")]
        Err(Error::Map(map::Error::StillDrawing)) if flags == 0 => {
            gpu::wait_for_map(env, pointer, subresource, move |env| {
                map_context(env, pointer, subresource, mode, flags, out)
            })
        }
        Err(error) => {
            if wide && matches!(error, Error::Object(ObjectError::Exhausted)) {
                let _ = env
                    .mem_mut()
                    .write(out, &[0; size_of::<MappedSubresource64>()]);
            }
            call(Err(error))
        }
    }
}

pub(super) fn map_subresource(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    mode: u32,
    flags: u32,
) -> Result<map::MappedSubresource, Error> {
    map_subresource_inner(env, pointer, subresource, mode, flags, false)
}

fn map_subresource_inner(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    mode: u32,
    flags: u32,
    suspend: bool,
) -> Result<map::MappedSubresource, Error> {
    let table = table(env);
    let resource = ops::object(env, table, pointer)?
        .resource()
        .ok_or(Error::InvalidArgument)?;
    let request = map::Map::admit(resource, subresource, mode, flags)?;
    #[cfg(feature = "gpu")]
    if let map::Map::Staging { access, wait } = request
        && let Some(mapped) = gpu::map_staging(env, pointer, subresource, access, wait, suspend)?
    {
        #[cfg(feature = "d3d9-counters")]
        gpu::count_map(env.ext, false);
        return Ok(mapped);
    }
    #[cfg(not(feature = "gpu"))]
    let _ = (request, suspend);
    #[cfg(feature = "gpu")]
    let text = gpu::shadow_text(env, pointer, subresource);
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    #[cfg(feature = "gpu")]
    let backing = object.backing().and_then(|backing| backing.clone());
    let storage = object.mapping().ok_or(Error::InvalidArgument)?;
    let base = storage.pointer();
    let layout0 = storage.layout(subresource);
    let at0 = layout0.slice(base, 0);
    let len0 = layout0.size();
    if mode == 4 {
        storage.clear_needs_zero(subresource);
    }
    #[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
    let constant_time = request == map::Map::Dynamic && !storage.dynamic_shadow_stale(subresource);
    #[cfg(feature = "gpu")]
    let mut synced_gpu = false;
    #[cfg_attr(not(feature = "gpu"), allow(unused_mut))]
    let mut full_downloaded = false;
    let mapped = storage.map(subresource, mode, flags, false, |layout, slice, parts| {
        #[cfg(feature = "gpu")]
        if let Some(backing) = &backing {
            let full_single =
                parts.len() == 1 && parts[0] == layout.full() && layout.depth() == 1 && slice == 0;
            full_downloaded |= full_single;
            let shadow = gpu::Shadow {
                base,
                layout,
                slice,
                text,
            };
            synced_gpu |= gpu::download(
                env.ext,
                env.vm.mem_mut(),
                backing,
                resource,
                subresource,
                shadow,
                parts,
            )
            .map_err(|_| map::Error::InvalidArgument)?;
        }
        #[cfg(not(feature = "gpu"))]
        let _ = (base, layout, slice, parts);
        Ok(())
    })?;
    if full_downloaded {
        storage.clear_needs_zero(subresource);
    } else if storage.take_needs_zero(subresource) {
        env.vm
            .mem_mut()
            .fill(at0, 0, len0 as usize)
            .map_err(|_| Error::InvalidArgument)?;
    }
    #[cfg(feature = "gpu")]
    if let map::Map::Staging { wait: true, .. } = request
        && let Some(mut pending) = object.pending().remove(&subresource)
        && !synced_gpu
    {
        pending.wait(true)?;
    }
    #[cfg(all(feature = "gpu", feature = "d3d9-counters"))]
    gpu::count_map(env.ext, constant_time);
    Ok(mapped)
}

fn unmap_resource(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        let (resource, subresource) = (env.arg(1), env.arg(2));
        on_context(env, |env, context| {
            call(if is_deferred(env) {
                deferred::unmap_resource(env, context, resource, subresource)
            } else {
                gpu::unmap_buffer(env, resource, subresource)
            })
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
            {
                let context = env.arg(0);
                let deferred = env.with_service_env(|env| deferred::current(env, context).is_some());
                let result = if deferred {
                    deferred::record(env, stringify!($name))
                } else {
                    gpu::$name(env)
                };
                return Outcome::Return(result.map_or_else(Error::hresult, |()| 0));
            }
            #[cfg(not(feature = "gpu"))]
            {
                let _ = env;
                Outcome::Return(0)
            }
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
    let context = env.arg(0);
    if env.with_service_env(|env| deferred::current(env, context).is_some()) {
        return Outcome::Return(Error::InvalidArgument.hresult());
    }
    #[cfg(feature = "gpu")]
    return Outcome::Return(gpu::get_data(env).unwrap_or_else(Error::hresult));
    #[cfg(not(feature = "gpu"))]
    {
        let _ = env;
        Outcome::Return(1)
    }
}

fn set_min_lod(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        let context = env.arg(0);
        if env.with_service_env(|env| deferred::current(env, context).is_some()) {
            return Outcome::Return(
                deferred::record(env, "set_min_lod").map_or_else(Error::hresult, |()| 0),
            );
        }
    }
    let (resource, lod) = (env.arg(1), f32::from_bits(env.arg(2)));
    on_context(env, |env, context| {
        call(bindings::set_min_lod(env, context, resource, lod))
    })
}

fn min_lod(env: &mut Env<'_>) -> Outcome {
    let (context, resource) = (env.arg(0), env.arg(1));
    let lod = env.with_service_env(|env| {
        bindings::owned(env, context, resource)
            .and_then(Object::min_lod)
            .unwrap_or_default()
    });
    Outcome::ReturnF32(lod)
}

fn discard(_: &mut Env<'_>) -> Outcome {
    // Undefined contents can retain their previous value until the next write.
    Outcome::Return(0)
}

gpu_methods!(clear_view, copy_structure_count, draw_auto);

fn reset_counters(
    env: &mut ServiceEnv<'_>,
    context: u32,
    views: &[(ViewSlot, u32)],
    initial: u32,
) -> Result<(), Error> {
    #[cfg(feature = "gpu")]
    {
        if initial == 0 {
            return Ok(());
        }
        let n = views.len();
        let mut values = [0u32; UAVS];
        array_into(env, initial, &mut values[..n])?;
        bindings::reset_counters(
            env,
            context,
            views
                .iter()
                .map(|&(_, pointer)| pointer)
                .zip(values[..n].iter().copied()),
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (env, context, views, initial);
        Ok(())
    }
}
