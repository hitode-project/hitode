//! Microsoft x64 entries for `ID3D11DeviceContext2`.
use super::super::win64::{
    Interfaces, Mapping, Output, add_ref, array, check_write, get_private, interfaces, optional,
    output_array, query, read, reference_array, related, release, retire64, set_private,
    set_private_interface, write,
};
use super::{bindings, *};
#[cfg(feature = "gpu")]
use crate::win64::bridge;
use crate::win64::{Call, Entry, Interface, entries};
use adv_abi::guest::GuestPtr64;
use adv_abi::types::D3D11_BOX;
#[cfg(feature = "gpu")]
use adv_cpu::amd64::Access;

/// `D3D11_MAPPED_SUBRESOURCE` in 64-bit layout.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MappedSubresource64 {
    data: u64,
    row_pitch: u32,
    depth_pitch: u32,
}

pub(in crate::d3d11::glue) fn lookup(name: &str) -> Option<Entry> {
    match name {
        "ID3D11DeviceContext2::UpdateSubresource" | "ID3D11DeviceContext2::UpdateSubresource1" => {
            Some(|call| {
                let arguments = call.arguments()?;
                Ok(update(call, arguments))
            })
        }
        "ID3D11DeviceContext2::CopySubresourceRegion"
        | "ID3D11DeviceContext2::CopySubresourceRegion1" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(copy_region(call, arguments))
        }),
        "ID3D10Device1::UpdateSubresource" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(update_10(call, arguments))
        }),
        _ => method(name),
    }
}

entries!(pub(in crate::d3d11::glue) fn method {
    "ID3D11DeviceContext2" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release,
        GetDevice => related(Object::device),
        GetPrivateData => get_private,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        VSSetConstantBuffers => set_constants(Stage::Vertex),
        PSSetShaderResources => set_srvs(Stage::Pixel),
        PSSetShader => set_shader(Stage::Pixel),
        PSSetSamplers => set_samplers(Stage::Pixel),
        VSSetShader => set_shader(Stage::Vertex),
        DrawIndexed => draw_indexed,
        Draw => draw,
        Map => map_resource,
        Unmap => unmap_resource,
        PSSetConstantBuffers => set_constants(Stage::Pixel),
        IASetInputLayout => set_layout,
        IASetVertexBuffers => set_vertices,
        IASetIndexBuffer => set_index,
        DrawIndexedInstanced => draw_indexed_instanced,
        DrawInstanced => draw_instanced,
        GSSetConstantBuffers => set_constants(Stage::Geometry),
        GSSetShader => set_shader(Stage::Geometry),
        IASetPrimitiveTopology => set_topology,
        VSSetShaderResources => set_srvs(Stage::Vertex),
        VSSetSamplers => set_samplers(Stage::Vertex),
        Begin => begin_query,
        End => end_query,
        GetData => get_data,
        SetPredication => set_predication,
        GSSetShaderResources => set_srvs(Stage::Geometry),
        GSSetSamplers => set_samplers(Stage::Geometry),
        OMSetRenderTargets => set_targets,
        OMSetRenderTargetsAndUnorderedAccessViews => set_targets_and_uavs,
        OMSetBlendState => set_blend,
        OMSetDepthStencilState => set_depth,
        SOSetTargets => set_stream_output,
        DrawAuto => draw_auto,
        DrawIndexedInstancedIndirect => draw_indexed_indirect,
        DrawInstancedIndirect => draw_indirect,
        Dispatch => dispatch,
        DispatchIndirect => dispatch_indirect,
        RSSetState => set_rasterizer,
        RSSetViewports => set_viewports,
        RSSetScissorRects => set_scissors,
        CopyResource => copy_resource,
        CopyStructureCount => copy_structure_count,
        ClearRenderTargetView => clear_color,
        ClearUnorderedAccessViewUint => clear_uav(true),
        ClearUnorderedAccessViewFloat => clear_uav(false),
        ClearDepthStencilView => clear_depth,
        GenerateMips => generate_mips,
        SetResourceMinLOD => set_min_lod,
        GetResourceMinLOD => get_min_lod,
        ResolveSubresource => resolve,
        ExecuteCommandList => execute_list,
        HSSetShaderResources => set_srvs(Stage::Hull),
        HSSetShader => set_shader(Stage::Hull),
        HSSetSamplers => set_samplers(Stage::Hull),
        HSSetConstantBuffers => set_constants(Stage::Hull),
        DSSetShaderResources => set_srvs(Stage::Domain),
        DSSetShader => set_shader(Stage::Domain),
        DSSetSamplers => set_samplers(Stage::Domain),
        DSSetConstantBuffers => set_constants(Stage::Domain),
        CSSetShaderResources => set_srvs(Stage::Compute),
        CSSetUnorderedAccessViews => set_compute_uavs,
        CSSetShader => set_shader(Stage::Compute),
        CSSetSamplers => set_samplers(Stage::Compute),
        CSSetConstantBuffers => set_constants(Stage::Compute),
        VSGetConstantBuffers => get_constants(Stage::Vertex),
        PSGetShaderResources => get_srvs(Stage::Pixel),
        PSGetShader => get_shader(Stage::Pixel),
        PSGetSamplers => get_samplers(Stage::Pixel),
        VSGetShader => get_shader(Stage::Vertex),
        PSGetConstantBuffers => get_constants(Stage::Pixel),
        IAGetInputLayout => get_layout,
        IAGetVertexBuffers => get_vertices,
        IAGetIndexBuffer => get_index,
        GSGetConstantBuffers => get_constants(Stage::Geometry),
        GSGetShader => get_shader(Stage::Geometry),
        IAGetPrimitiveTopology => get_topology,
        VSGetShaderResources => get_srvs(Stage::Vertex),
        VSGetSamplers => get_samplers(Stage::Vertex),
        GetPredication => get_predication,
        GSGetShaderResources => get_srvs(Stage::Geometry),
        GSGetSamplers => get_samplers(Stage::Geometry),
        OMGetRenderTargets => get_targets,
        OMGetRenderTargetsAndUnorderedAccessViews => get_targets_and_uavs,
        OMGetBlendState => get_blend,
        OMGetDepthStencilState => get_depth,
        SOGetTargets => get_stream_output,
        RSGetState => get_rasterizer,
        RSGetViewports => get_viewports,
        RSGetScissorRects => get_scissors,
        HSGetShaderResources => get_srvs(Stage::Hull),
        HSGetShader => get_shader(Stage::Hull),
        HSGetSamplers => get_samplers(Stage::Hull),
        HSGetConstantBuffers => get_constants(Stage::Hull),
        DSGetShaderResources => get_srvs(Stage::Domain),
        DSGetShader => get_shader(Stage::Domain),
        DSGetSamplers => get_samplers(Stage::Domain),
        DSGetConstantBuffers => get_constants(Stage::Domain),
        CSGetShaderResources => get_srvs(Stage::Compute),
        CSGetUnorderedAccessViews => get_compute_uavs,
        CSGetShader => get_shader(Stage::Compute),
        CSGetSamplers => get_samplers(Stage::Compute),
        CSGetConstantBuffers => get_constants(Stage::Compute),
        ClearState => clear,
        Flush => flush,
        GetType => get_type,
        GetContextFlags => get_context_flags,
        FinishCommandList => finish_list,
        DiscardResource => no_effect,
        DiscardView => no_effect,
        VSSetConstantBuffers1 => set_constants1(Stage::Vertex),
        HSSetConstantBuffers1 => set_constants1(Stage::Hull),
        DSSetConstantBuffers1 => set_constants1(Stage::Domain),
        GSSetConstantBuffers1 => set_constants1(Stage::Geometry),
        PSSetConstantBuffers1 => set_constants1(Stage::Pixel),
        CSSetConstantBuffers1 => set_constants1(Stage::Compute),
        VSGetConstantBuffers1 => get_constants1(Stage::Vertex),
        HSGetConstantBuffers1 => get_constants1(Stage::Hull),
        DSGetConstantBuffers1 => get_constants1(Stage::Domain),
        GSGetConstantBuffers1 => get_constants1(Stage::Geometry),
        PSGetConstantBuffers1 => get_constants1(Stage::Pixel),
        CSGetConstantBuffers1 => get_constants1(Stage::Compute),
        SwapDeviceContextState => swap_state,
        ClearView => clear_view,
        DiscardView1 => no_effect,
        UpdateTileMappings => invalid_tile_operation,
        CopyTileMappings => invalid_tile_operation,
        CopyTiles => no_effect,
        UpdateTiles => no_effect,
        ResizeTilePool => invalid_tile_operation,
        TiledResourceBarrier => no_effect,
        IsAnnotationEnabled => no_effect,
        SetMarkerInt => no_effect,
        BeginEventInt => no_effect,
        EndEvent => no_effect,
    }
});

pub(in crate::d3d11::glue) type Words = GuestPtr64<u32>;

/// The outcome of a binding, or of failing to decode one.
fn settle(result: Result<Outcome, Error>) -> Outcome {
    result.unwrap_or_else(|error| Outcome::Return(error.hresult()))
}

/// Settle that `context` is one, before anything its caller points to is read.
fn admit(call: &mut Call<'_>, context: Interface) -> Result<(), Error> {
    bindings::state(&call.env(), context.0).map(|_| ())
}

/// An array a caller may leave out.
fn optional_array(call: &mut Call<'_>, at: Words, count: u32) -> Result<Option<Vec<u32>>, Error> {
    (!at.is_null()).then(|| array(call, at, count)).transpose()
}

fn no_effect(_: &mut Call<'_>, (_this,): (Interface,)) -> Outcome {
    Outcome::Return(0)
}

fn invalid_tile_operation(_: &mut Call<'_>, (_this,): (Interface,)) -> Outcome {
    Outcome::Return(Error::InvalidArgument.hresult())
}

pub(in crate::d3d11::glue) fn clear(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    bindings::clear(&mut call.env(), context.0)
}

pub(in crate::d3d11::glue) fn set_layout(
    call: &mut Call<'_>,
    (context, layout): (Interface, Interface),
) -> Outcome {
    bindings::set_input_layout(&mut call.env(), context.0, layout.0)
}

pub(in crate::d3d11::glue) fn get_layout(
    call: &mut Call<'_>,
    (context, out): (Interface, Output),
) -> Outcome {
    super::call((|| {
        let layout = bindings::groups(&call.env(), context.0)?.ia.layout;
        reference_array(call, out, &[layout])
    })())
}

pub(in crate::d3d11::glue) fn set_vertices(
    call: &mut Call<'_>,
    (context, first, count, buffers, strides, offsets): (
        Interface,
        u32,
        u32,
        Interfaces,
        Words,
        Words,
    ),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        range(first, count, STREAMS)?;
        let buffers = interfaces(call, buffers, count)?;
        let strides = array(call, strides, count)?;
        let offsets = array(call, offsets, count)?;
        let vertices = buffers
            .into_iter()
            .zip(strides)
            .zip(offsets)
            .map(|((buffer, stride), offset)| VertexBuffer {
                buffer,
                stride,
                offset,
            })
            .collect();
        let env = &mut call.env();
        Ok(bindings::set_vertices(
            env,
            context.0,
            first as usize,
            vertices,
        ))
    })())
}

pub(in crate::d3d11::glue) fn get_vertices(
    call: &mut Call<'_>,
    (context, first, count, buffers, strides, offsets): (Interface, u32, u32, Output, Words, Words),
) -> Outcome {
    super::call((|| {
        let slots = range(first, count, STREAMS)?;
        let (refs, strides_data, offsets_data): (Vec<_>, Vec<_>, Vec<_>) = {
            let env = &call.env();
            let vertices = &bindings::groups(env, context.0)?.ia.vertices[slots];
            (
                vertices.iter().map(|entry| entry.buffer).collect(),
                vertices.iter().map(|entry| entry.stride).collect(),
                vertices.iter().map(|entry| entry.offset).collect(),
            )
        };
        reference_array(call, buffers, &refs)?;
        output_array(call, strides, &strides_data)?;
        output_array(call, offsets, &offsets_data)
    })())
}

pub(in crate::d3d11::glue) fn set_index(
    call: &mut Call<'_>,
    (context, buffer, format, offset): (Interface, Interface, u32, u32),
) -> Outcome {
    let indices = IndexBuffer {
        buffer: buffer.0,
        format,
        offset,
    };
    bindings::set_indices(&mut call.env(), context.0, indices)
}

pub(in crate::d3d11::glue) fn get_index(
    call: &mut Call<'_>,
    (context, buffer, format, offset): (Interface, Output, Words, Words),
) -> Outcome {
    super::call((|| {
        let index = bindings::groups(&call.env(), context.0)?.ia.indices;
        reference_array(call, buffer, &[index.buffer])?;
        optional(call, format, index.format)?;
        optional(call, offset, index.offset)
    })())
}

pub(in crate::d3d11::glue) fn set_topology(
    call: &mut Call<'_>,
    (context, topology): (Interface, u32),
) -> Outcome {
    super::call(bindings::set_topology(&mut call.env(), context.0, topology))
}

pub(in crate::d3d11::glue) fn get_topology(
    call: &mut Call<'_>,
    (context, out): (Interface, Words),
) -> Outcome {
    super::call((|| {
        let topology = bindings::groups(&call.env(), context.0)?.ia.topology;
        write(call, out, topology)
    })())
}

/// The receiver is settled before the class instances are read.
pub(in crate::d3d11::glue) fn set_shader(
    call: &mut Call<'_>,
    stage: Stage,
    (context, shader, instances, count): (Interface, Interface, Interfaces, u32),
) -> Outcome {
    settle((|| {
        let new = bindings::stage_shader(&call.env(), context.0, stage, shader.0)?;
        if count > 256 {
            return Err(Error::InvalidArgument);
        }
        let classes = if new == 0 {
            Vec::new()
        } else {
            interfaces(call, instances, count)?
        };
        let env = &mut call.env();
        Ok(bindings::set_shader(env, context.0, stage, new, classes))
    })())
}

pub(in crate::d3d11::glue) fn get_shader(
    call: &mut Call<'_>,
    stage: Stage,
    (context, out, instances, count): (Interface, Output, Output, Words),
) -> Outcome {
    super::call((|| {
        let stage = bindings::groups(&call.env(), context.0)?.stages[stage as usize].clone();
        reference_array(call, out, &[stage.shader])?;
        if !instances.is_null() {
            let capacity = read(call, count)? as usize;
            reference_array(
                call,
                instances,
                &stage.classes[..stage.classes.len().min(capacity)],
            )?;
        }
        optional(call, count, stage.classes.len() as u32)
    })())
}

pub(in crate::d3d11::glue) fn set_constants(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, buffers): (Interface, u32, u32, Interfaces),
) -> Outcome {
    let null = Words::default();
    set_constants1(call, stage, (context, first, count, buffers, null, null))
}

/// Without windows a buffer is bound whole, up to 4096 constants.
fn set_constants1(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, buffers, starts, sizes): (
        Interface,
        u32,
        u32,
        Interfaces,
        Words,
        Words,
    ),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        range(first, count, CONSTANTS)?;
        let buffers = interfaces(call, buffers, count)?;
        let starts = optional_array(call, starts, count)?;
        let sizes = optional_array(call, sizes, count)?;
        let constants = buffers
            .into_iter()
            .enumerate()
            .map(|(index, buffer)| ConstantBuffer {
                buffer,
                first: starts.as_ref().map_or(0, |starts| starts[index]),
                count: sizes.as_ref().map_or(4096, |sizes| sizes[index]),
            })
            .collect();
        let env = &mut call.env();
        Ok(bindings::set_constants(
            env,
            context.0,
            stage,
            first as usize,
            constants,
        ))
    })())
}

pub(in crate::d3d11::glue) fn get_constants(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, buffers): (Interface, u32, u32, Output),
) -> Outcome {
    let null = Words::default();
    get_constants1(call, stage, (context, first, count, buffers, null, null))
}

fn get_constants1(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, buffers, starts, sizes): (Interface, u32, u32, Output, Words, Words),
) -> Outcome {
    super::call((|| {
        let slots = range(first, count, CONSTANTS)?;
        let (refs, first_data, sizes_data): (Vec<_>, Vec<_>, Vec<_>) = {
            let env = &call.env();
            let constants =
                &bindings::groups(env, context.0)?.stages[stage as usize].constants[slots];
            (
                constants.iter().map(|entry| entry.buffer).collect(),
                constants.iter().map(|entry| entry.first).collect(),
                constants.iter().map(|entry| entry.count).collect(),
            )
        };
        reference_array(call, buffers, &refs)?;
        output_array(call, starts, &first_data)?;
        output_array(call, sizes, &sizes_data)
    })())
}

pub(in crate::d3d11::glue) fn set_samplers(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, samplers): (Interface, u32, u32, Interfaces),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        range(first, count, SAMPLERS)?;
        let samplers = interfaces(call, samplers, count)?;
        let env = &mut call.env();
        Ok(bindings::set_samplers(
            env,
            context.0,
            stage,
            first as usize,
            samplers,
        ))
    })())
}

pub(in crate::d3d11::glue) fn get_samplers(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, out): (Interface, u32, u32, Output),
) -> Outcome {
    super::call((|| {
        let slots = range(first, count, SAMPLERS)?;
        let samplers = bindings::groups(&call.env(), context.0)?.stages[stage as usize].samplers
            [slots]
            .to_vec();
        reference_array(call, out, &samplers)
    })())
}

fn views(
    call: &mut Call<'_>,
    slots: Range<usize>,
    pointers: Interfaces,
    slot: impl Fn(usize) -> Option<ViewSlot>,
) -> Result<Vec<(ViewSlot, u32)>, Error> {
    let pointers = interfaces(call, pointers, slots.len() as u32)?;
    Ok(slots
        .map(|index| slot(index).unwrap())
        .zip(pointers)
        .collect())
}

fn view_outputs(
    call: &mut Call<'_>,
    context: Interface,
    slots: Range<usize>,
    out: Output,
    slot: impl Fn(usize) -> Option<ViewSlot>,
) -> Result<(), Error> {
    let pointers: Vec<_> = {
        let env = &call.env();
        let groups = bindings::groups(env, context.0)?;
        slots
            .map(|index| {
                groups
                    .view(slot(index).unwrap())
                    .map_or(0, |view| view.pointer)
            })
            .collect()
    };
    reference_array(call, out, &pointers)
}

pub(in crate::d3d11::glue) fn set_srvs(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, pointers): (Interface, u32, u32, Interfaces),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        let slots = range(first, count, SRVS)?;
        let binds = views(call, slots, pointers, |index| ViewSlot::srv(stage, index))?;
        Ok(bindings::bind_views(&mut call.env(), context.0, binds))
    })())
}

pub(in crate::d3d11::glue) fn get_srvs(
    call: &mut Call<'_>,
    stage: Stage,
    (context, first, count, out): (Interface, u32, u32, Output),
) -> Outcome {
    super::call((|| {
        let slots = range(first, count, SRVS)?;
        view_outputs(call, context, slots, out, |index| {
            ViewSlot::srv(stage, index)
        })
    })())
}

/// Reset the hidden counters of `views` to the caller's values, if it gave any.
fn reset_counters(
    call: &mut Call<'_>,
    context: Interface,
    views: &[(ViewSlot, u32)],
    counters: Words,
) -> Result<(), Error> {
    #[cfg(feature = "gpu")]
    if let Some(counters) = optional_array(call, counters, views.len() as u32)? {
        let pointers = views.iter().map(|&(_, pointer)| pointer);
        let env = &mut call.env();
        bindings::reset_counters(env, context.0, pointers.zip(counters))?;
    }
    #[cfg(not(feature = "gpu"))]
    let _ = (call, context, views, counters);
    Ok(())
}

/// Views past the level's slots are unbound rather than bound.
fn set_compute_uavs(
    call: &mut Call<'_>,
    (context, first, count, pointers, counters): (Interface, u32, u32, Interfaces, Words),
) -> Outcome {
    settle((|| {
        let length = bindings::compute_uav_slots(&call.env(), context.0)?;
        let slots = range(first, count, UAVS)?;
        let supported = length.saturating_sub(slots.start);
        let mut binds = views(call, slots, pointers, ViewSlot::cs_uav)?;
        for (_, pointer) in binds.iter_mut().skip(supported) {
            *pointer = 0;
        }
        reset_counters(call, context, &binds, counters)?;
        Ok(bindings::bind_views(&mut call.env(), context.0, binds))
    })())
}

fn get_compute_uavs(
    call: &mut Call<'_>,
    (context, first, count, out): (Interface, u32, u32, Output),
) -> Outcome {
    super::call((|| {
        let slots = range(first, count, UAVS)?;
        view_outputs(call, context, slots, out, ViewSlot::cs_uav)
    })())
}

fn target_views(
    call: &mut Call<'_>,
    count: u32,
    targets: Interfaces,
    depth: Interface,
) -> Result<Vec<(ViewSlot, u32)>, Error> {
    let slots = range(0, count, RENDER_TARGETS)?;
    let mut binds = views(call, slots, targets, ViewSlot::rtv)?;
    // Slots the caller does not name are unbound.
    let rest = count as usize..RENDER_TARGETS;
    binds.extend(rest.map(|slot| (ViewSlot::rtv(slot).unwrap(), 0)));
    binds.push((ViewSlot::DSV, depth.0));
    Ok(binds)
}

pub(in crate::d3d11::glue) fn set_targets(
    call: &mut Call<'_>,
    (context, count, targets, depth): (Interface, u32, Interfaces, Interface),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        let binds = target_views(call, count, targets, depth)?;
        Ok(bindings::bind_views(&mut call.env(), context.0, binds))
    })())
}

fn target_outputs(
    call: &mut Call<'_>,
    context: Interface,
    count: u32,
    out: Output,
    depth: Output,
) -> Result<(), Error> {
    let slots = range(0, count, RENDER_TARGETS)?;
    view_outputs(call, context, slots, out, ViewSlot::rtv)?;
    let view = bindings::groups(&call.env(), context.0)?
        .view(ViewSlot::DSV)
        .map_or(0, |view| view.pointer);
    reference_array(call, depth, &[view])
}

pub(in crate::d3d11::glue) fn get_targets(
    call: &mut Call<'_>,
    (context, count, out, depth): (Interface, u32, Output, Output),
) -> Outcome {
    super::call(target_outputs(call, context, count, out, depth))
}

/// A count of `u32::MAX` keeps the render targets, or the unordered-access
/// views, that are bound.
fn set_targets_and_uavs(
    call: &mut Call<'_>,
    (context, count, targets, depth, first, uavs, pointers, counters): (
        Interface,
        u32,
        Interfaces,
        Interface,
        u32,
        u32,
        Interfaces,
        Words,
    ),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        let mut binds = if count == u32::MAX {
            Vec::new()
        } else {
            target_views(call, count, targets, depth)?
        };
        let targets = binds.len();
        if uavs != u32::MAX {
            let length = bindings::output_uav_slots(&call.env(), context.0)?;
            let slots = range(first, uavs, length)?;
            binds.extend(views(call, slots, pointers, ViewSlot::om_uav)?);
        }
        reset_counters(call, context, &binds[targets..], counters)?;
        Ok(bindings::bind_views(&mut call.env(), context.0, binds))
    })())
}

fn get_targets_and_uavs(
    call: &mut Call<'_>,
    (context, count, out, depth, first, uavs, pointers): (
        Interface,
        u32,
        Output,
        Output,
        u32,
        u32,
        Output,
    ),
) -> Outcome {
    super::call((|| {
        target_outputs(call, context, count, out, depth)?;
        let slots = range(first, uavs, UAVS)?;
        view_outputs(call, context, slots, pointers, ViewSlot::om_uav)
    })())
}

pub(in crate::d3d11::glue) fn set_rasterizer(
    call: &mut Call<'_>,
    (context, state): (Interface, Interface),
) -> Outcome {
    bindings::set_rasterizer(&mut call.env(), context.0, state.0)
}

pub(in crate::d3d11::glue) fn get_rasterizer(
    call: &mut Call<'_>,
    (context, out): (Interface, Output),
) -> Outcome {
    super::call((|| {
        let state = bindings::groups(&call.env(), context.0)?.rs.state;
        reference_array(call, out, &[state])
    })())
}

pub(in crate::d3d11::glue) fn set_viewports(
    call: &mut Call<'_>,
    (context, count, viewports): (Interface, u32, GuestPtr64<D3D11_VIEWPORT>),
) -> Outcome {
    super::call((|| {
        admit(call, context)?;
        range(0, count, VIEWPORTS)?;
        let viewports = array(call, viewports, count)?;
        bindings::state_mut(&mut call.env(), context.0)?.set_viewports(&viewports);
        Ok(())
    })())
}

pub(in crate::d3d11::glue) fn set_scissors(
    call: &mut Call<'_>,
    (context, count, scissors): (Interface, u32, GuestPtr64<RECT>),
) -> Outcome {
    super::call((|| {
        admit(call, context)?;
        range(0, count, VIEWPORTS)?;
        let scissors = array(call, scissors, count)?;
        bindings::state_mut(&mut call.env(), context.0)?.set_scissors(&scissors);
        Ok(())
    })())
}

fn counted_output<T: Pod>(
    call: &mut Call<'_>,
    count: Words,
    out: GuestPtr64<T>,
    values: &[T],
) -> Result<(), Error> {
    if !out.is_null() {
        let capacity = (read(call, count)? as usize).min(VIEWPORTS);
        let mut data = [T::zeroed(); VIEWPORTS];
        let len = values.len().min(capacity);
        data[..len].copy_from_slice(&values[..len]);
        output_array(call, out, &data[..capacity])?;
    }
    write(call, count, values.len() as u32)
}

fn get_viewports(
    call: &mut Call<'_>,
    (context, count, out): (Interface, Words, GuestPtr64<D3D11_VIEWPORT>),
) -> Outcome {
    super::call((|| {
        let rs = bindings::groups(&call.env(), context.0)?.rs.clone();
        counted_output(call, count, out, &rs.viewports[..rs.viewport_count])
    })())
}

pub(in crate::d3d11::glue) fn get_scissors(
    call: &mut Call<'_>,
    (context, count, out): (Interface, Words, GuestPtr64<RECT>),
) -> Outcome {
    super::call((|| {
        let rs = bindings::groups(&call.env(), context.0)?.rs.clone();
        counted_output(call, count, out, &rs.scissors[..rs.scissor_count])
    })())
}

pub(in crate::d3d11::glue) fn set_blend(
    call: &mut Call<'_>,
    (context, blend, factor, mask): (Interface, Interface, GuestPtr64<[f32; 4]>, u32),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        let factor = if factor.is_null() {
            [1.; 4]
        } else {
            read(call, factor)?
        };
        let env = &mut call.env();
        Ok(bindings::set_blend(env, context.0, blend.0, factor, mask))
    })())
}

pub(in crate::d3d11::glue) fn get_blend(
    call: &mut Call<'_>,
    (context, out, factor, mask): (Interface, Output, GuestPtr64<[f32; 4]>, Words),
) -> Outcome {
    super::call((|| {
        let om = bindings::groups(&call.env(), context.0)?.om.clone();
        reference_array(call, out, &[om.blend])?;
        optional(call, factor, om.blend_factor)?;
        optional(call, mask, om.sample_mask)
    })())
}

pub(in crate::d3d11::glue) fn set_depth(
    call: &mut Call<'_>,
    (context, state, reference): (Interface, Interface, u32),
) -> Outcome {
    bindings::set_depth_stencil(&mut call.env(), context.0, state.0, reference)
}

pub(in crate::d3d11::glue) fn get_depth(
    call: &mut Call<'_>,
    (context, out, reference): (Interface, Output, Words),
) -> Outcome {
    super::call((|| {
        let om = bindings::groups(&call.env(), context.0)?.om.clone();
        reference_array(call, out, &[om.depth_stencil])?;
        optional(call, reference, om.stencil_reference)
    })())
}

pub(in crate::d3d11::glue) fn set_predication(
    call: &mut Call<'_>,
    (context, predicate, value): (Interface, Interface, i32),
) -> Outcome {
    bindings::set_predication(&mut call.env(), context.0, predicate.0, value != 0)
}

pub(in crate::d3d11::glue) fn get_predication(
    call: &mut Call<'_>,
    (context, out, value): (Interface, Output, GuestPtr64<i32>),
) -> Outcome {
    super::call((|| {
        let predication = *bindings::groups(&call.env(), context.0)?.predication;
        reference_array(call, out, &[predication.predicate])?;
        optional(call, value, i32::from(predication.value))
    })())
}

pub(in crate::d3d11::glue) fn set_stream_output(
    call: &mut Call<'_>,
    (context, count, targets, offsets): (Interface, u32, Interfaces, Words),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        range(0, count, STREAM_OUTPUTS)?;
        let targets = interfaces(call, targets, count)?;
        let offsets = array(call, offsets, count)?;
        let targets = targets.into_iter().zip(offsets);
        Ok(bindings::set_stream_output(
            &mut call.env(),
            context.0,
            targets,
        ))
    })())
}

pub(in crate::d3d11::glue) fn get_stream_output(
    call: &mut Call<'_>,
    (context, count, out): (Interface, u32, Output),
) -> Outcome {
    super::call((|| {
        let slots = range(0, count, STREAM_OUTPUTS)?;
        let buffers = bindings::groups(&call.env(), context.0)?.so.buffers;
        reference_array(call, out, &buffers[slots])
    })())
}

fn set_min_lod(
    call: &mut Call<'_>,
    (context, resource, lod): (Interface, Interface, f32),
) -> Outcome {
    let env = &mut call.env();
    #[cfg(feature = "gpu")]
    if is_recording(env, context.0) {
        return super::call(deferred::record_args(
            env,
            context.0,
            "set_min_lod",
            "ID3D11DeviceContext2::SetResourceMinLOD",
            vec![context.0, resource.0, lod.to_bits()],
            Vec::new(),
        ));
    }
    super::call(bindings::set_min_lod(env, context.0, resource.0, lod))
}

fn get_min_lod(call: &mut Call<'_>, (context, resource): (Interface, Interface)) -> Outcome {
    let lod = bindings::owned(&call.env(), context.0, resource.0)
        .and_then(Object::min_lod)
        .unwrap_or_default();
    Outcome::ReturnF32(lod)
}

fn get_type(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    Outcome::Return(u32::from(is_recording(&call.env(), context.0)))
}

fn get_context_flags(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    Outcome::Return(deferred::current(&call.env(), context.0).map_or(0, |list| list.flags))
}

fn finish_list(call: &mut Call<'_>, (context, restore, out): (Interface, i32, Output)) -> Outcome {
    let mut released = Release::default();
    let result = (|| {
        optional(call, out, 0u64)?;
        let pointer = {
            let env = &mut call.env();
            let pointer = deferred::close_list(env, context.0, !out.is_null(), &mut released)?;
            if restore == 0 {
                bindings::clear_bindings(env, context.0, &mut released)?;
            }
            #[cfg(feature = "gpu")]
            if restore != 0 {
                deferred::retain_current_bindings(env, context.0)?;
            }
            pointer
        };
        optional(call, out, u64::from(pointer))
    })();
    released.references = result.map_or_else(Error::hresult, |()| 0);
    retire64(call, released)
}

fn execute_list(
    call: &mut Call<'_>,
    (context, list, restore): (Interface, Interface, i32),
) -> Outcome {
    let valid = bindings::owned(&call.env(), context.0, list.0)
        .and_then(Object::command_list)
        .is_some();
    if !valid {
        return Outcome::Return(0);
    }
    #[cfg(feature = "gpu")]
    {
        let replayed = bridge::beside_storage(call, |env| {
            with_context(env, context.0, |env| {
                deferred::replay(env, context.0, list.0)
            })
        });
        if let Err(error) = replayed {
            return Outcome::Return(error.hresult());
        }
    }
    if restore == 0 {
        bindings::clear(&mut call.env(), context.0)
    } else {
        Outcome::Return(0)
    }
}

fn swap_state(
    call: &mut Call<'_>,
    (context, next, out): (Interface, Interface, Output),
) -> Outcome {
    let mut released = Release::default();
    let result = (|| {
        if next.0 == 0 {
            return Ok(());
        }
        optional(call, out, 0u64)?;
        let previous = deferred::activate_state(
            &mut call.env(),
            context.0,
            next.0,
            !out.is_null(),
            &mut released,
        )?;
        optional(call, out, u64::from(previous))
    })();
    released.references = result.map_or_else(Error::hresult, |()| 0);
    retire64(call, released)
}

fn map_resource(
    call: &mut Call<'_>,
    (context, resource, subresource, mode, flags, out): (
        Interface,
        Interface,
        u32,
        u32,
        u32,
        GuestPtr64<MappedSubresource64>,
    ),
) -> Outcome {
    super::call((|| {
        if bindings::owned(&call.env(), context.0, resource.0).is_none() {
            return Err(Error::InvalidArgument);
        }
        check_write(call, out)?;
        let mapped =
            Mapping::context(context.0, resource.0, subresource).map_with(call, mode, |env| {
                if is_recording(env, context.0) {
                    #[cfg(feature = "gpu")]
                    {
                        let mapped = deferred::map_resource(
                            env,
                            context.0,
                            resource.0,
                            subresource,
                            mode,
                            flags,
                        )?;
                        #[cfg(feature = "d3d9-counters")]
                        gpu::count_map(env.ext, false);
                        Ok(mapped)
                    }
                    #[cfg(not(feature = "gpu"))]
                    Err(Error::InvalidArgument)
                } else {
                    #[cfg(feature = "gpu")]
                    {
                        with_context(env, context.0, |env| {
                            map_subresource(env, resource.0, subresource, mode, flags)
                        })
                    }
                    #[cfg(not(feature = "gpu"))]
                    map_subresource(env, resource.0, subresource, mode, flags)
                }
            });
        match mapped {
            Ok((data, row_pitch, depth_pitch)) => write(
                call,
                out,
                MappedSubresource64 {
                    data,
                    row_pitch,
                    depth_pitch,
                },
            ),
            Err(Error::Object(ObjectError::Exhausted)) => {
                let _ = write(
                    call,
                    out,
                    MappedSubresource64 {
                        data: 0,
                        row_pitch: 0,
                        depth_pitch: 0,
                    },
                );
                Err(Error::Object(ObjectError::Exhausted))
            }
            Err(error) => Err(error),
        }
    })())
}

fn unmap_resource(
    call: &mut Call<'_>,
    (context, resource, subresource): (Interface, Interface, u32),
) -> Outcome {
    Mapping::context(context.0, resource.0, subresource).unmap_with(call, |env| {
        #[cfg(feature = "gpu")]
        {
            super::call(if is_recording(env, context.0) {
                deferred::unmap_resource(env, context.0, resource.0, subresource)
            } else {
                with_context(env, context.0, |env| {
                    gpu::unmap_buffer(env, resource.0, subresource)
                })
            })
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = env;
            Outcome::Return(0)
        }
    })
}

/// Run an immediate GPU operation with `context` active (and mirror storage in
/// sight if anything is lent), or record it onto a deferred context.
#[cfg(feature = "gpu")]
fn gpu_op(
    call: &mut Call<'_>,
    context: Interface,
    method: &str,
    binding: &str,
    recorded_args: impl FnOnce() -> (Vec<u32>, Vec<(usize, Vec<u8>)>),
    immediate: impl FnOnce(&mut Env<'_>) -> Result<(), Error>,
) -> Outcome {
    if is_recording(&call.env(), context.0) {
        let (args, data) = recorded_args();
        return super::call(deferred::record_args(
            &mut call.env(),
            context.0,
            method,
            binding,
            args,
            data,
        ));
    }
    super::call(bridge::beside_storage(call, |env| {
        with_context(env, context.0, immediate)
    }))
}

pub(in crate::d3d11::glue) fn draw(
    call: &mut Call<'_>,
    (context, vertices, start): (Interface, u32, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw",
        "ID3D11DeviceContext2::Draw",
        || (vec![context.0, vertices, start], Vec::new()),
        |env| gpu::draw_args(env, vertices, start),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, vertices, start);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn draw_indexed(
    call: &mut Call<'_>,
    (context, count, start, base): (Interface, u32, u32, i32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_indexed",
        "ID3D11DeviceContext2::DrawIndexed",
        || (vec![context.0, count, start, base as u32], Vec::new()),
        |env| gpu::draw_indexed_args(env, count, start, base),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, count, start, base);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn draw_instanced(
    call: &mut Call<'_>,
    (context, vertices, instances, start_v, start_i): (Interface, u32, u32, u32, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_instanced",
        "ID3D11DeviceContext2::DrawInstanced",
        || {
            (
                vec![context.0, vertices, instances, start_v, start_i],
                Vec::new(),
            )
        },
        |env| gpu::draw_instanced_args(env, vertices, instances, start_v, start_i),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, vertices, instances, start_v, start_i);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn draw_indexed_instanced(
    call: &mut Call<'_>,
    (context, count, instances, start_i, base_v, start_inst): (Interface, u32, u32, u32, i32, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_indexed_instanced",
        "ID3D11DeviceContext2::DrawIndexedInstanced",
        || {
            (
                vec![
                    context.0,
                    count,
                    instances,
                    start_i,
                    base_v as u32,
                    start_inst,
                ],
                Vec::new(),
            )
        },
        |env| gpu::draw_indexed_instanced_args(env, count, instances, start_i, base_v, start_inst),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, count, instances, start_i, base_v, start_inst);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn draw_auto(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_auto",
        "ID3D11DeviceContext2::DrawAuto",
        || (vec![context.0], Vec::new()),
        gpu::draw_auto,
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context);
        Outcome::Return(0)
    }
}

fn draw_indirect(
    call: &mut Call<'_>,
    (context, buffer, offset): (Interface, Interface, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_indirect",
        "ID3D11DeviceContext2::DrawInstancedIndirect",
        || (vec![context.0, buffer.0, offset], Vec::new()),
        |env| gpu::draw_indirect_args(env, buffer.0, offset),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, buffer, offset);
        Outcome::Return(0)
    }
}

fn draw_indexed_indirect(
    call: &mut Call<'_>,
    (context, buffer, offset): (Interface, Interface, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "draw_indexed_indirect",
        "ID3D11DeviceContext2::DrawIndexedInstancedIndirect",
        || (vec![context.0, buffer.0, offset], Vec::new()),
        |env| gpu::draw_indexed_indirect_args(env, buffer.0, offset),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, buffer, offset);
        Outcome::Return(0)
    }
}

fn dispatch(call: &mut Call<'_>, (context, x, y, z): (Interface, u32, u32, u32)) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "dispatch",
        "ID3D11DeviceContext2::Dispatch",
        || (vec![context.0, x, y, z], Vec::new()),
        |env| gpu::dispatch_args(env, x, y, z),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, x, y, z);
        Outcome::Return(0)
    }
}

fn dispatch_indirect(
    call: &mut Call<'_>,
    (context, buffer, offset): (Interface, Interface, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "dispatch_indirect",
        "ID3D11DeviceContext2::DispatchIndirect",
        || (vec![context.0, buffer.0, offset], Vec::new()),
        |env| gpu::dispatch_indirect_args(env, buffer.0, offset),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, buffer, offset);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn copy_resource(
    call: &mut Call<'_>,
    (context, dst, src): (Interface, Interface, Interface),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "copy_resource",
        "ID3D11DeviceContext2::CopyResource",
        || (vec![context.0, dst.0, src.0], Vec::new()),
        |env| gpu::copy_resource_args(env, dst.0, src.0),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, dst, src);
        Outcome::Return(0)
    }
}

#[allow(clippy::type_complexity)]
pub(in crate::d3d11::glue) fn copy_region(
    call: &mut Call<'_>,
    (context, dst, dst_sub, x, y, z, src, src_sub, area): (
        Interface,
        Interface,
        u32,
        u32,
        u32,
        u32,
        Interface,
        u32,
        GuestPtr64<D3D11_BOX>,
    ),
) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        if let Err(error) = admit(call, context) {
            return Outcome::Return(error.hresult());
        }
        let area = match (!area.is_null()).then(|| read(call, area)).transpose() {
            Ok(area) => area,
            Err(error) => return Outcome::Return(error.hresult()),
        };
        gpu_op(
            call,
            context,
            "copy_region",
            "ID3D11DeviceContext2::CopySubresourceRegion",
            || {
                let mut data = Vec::new();
                if let Some(area) = area {
                    data.push((8, bytemuck::bytes_of(&area).to_vec()));
                }
                (
                    vec![context.0, dst.0, dst_sub, x, y, z, src.0, src_sub, 0],
                    data,
                )
            },
            |env| gpu::copy_region_args(env, dst.0, dst_sub, [x, y, z], src.0, src_sub, area),
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, dst, dst_sub, x, y, z, src, src_sub, area);
        Outcome::Return(0)
    }
}

fn copy_structure_count(
    call: &mut Call<'_>,
    (context, dst, offset, view): (Interface, Interface, u32, Interface),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "copy_structure_count",
        "ID3D11DeviceContext2::CopyStructureCount",
        || (vec![context.0, dst.0, offset, view.0], Vec::new()),
        |env| gpu::copy_structure_count_args(env, dst.0, offset, view.0),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, dst, offset, view);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn clear_color(
    call: &mut Call<'_>,
    (context, view, value): (Interface, Interface, GuestPtr64<[f32; 4]>),
) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        if let Err(error) = admit(call, context) {
            return Outcome::Return(error.hresult());
        }
        let value = match read(call, value) {
            Ok(value) => value,
            Err(error) => return Outcome::Return(error.hresult()),
        };
        gpu_op(
            call,
            context,
            "clear_color",
            "ID3D11DeviceContext2::ClearRenderTargetView",
            || {
                (
                    vec![context.0, view.0, 0],
                    vec![(2, bytemuck::bytes_of(&value).to_vec())],
                )
            },
            |env| gpu::clear_color_args(env, view.0, value),
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, view, value);
        Outcome::Return(0)
    }
}

fn clear_uav(
    call: &mut Call<'_>,
    integer: bool,
    (context, view, value): (Interface, Interface, GuestPtr64<[u32; 4]>),
) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        if let Err(error) = admit(call, context) {
            return Outcome::Return(error.hresult());
        }
        let value = match read(call, value) {
            Ok(value) => value,
            Err(error) => return Outcome::Return(error.hresult()),
        };
        let (method, binding) = if integer {
            (
                "clear_uav_uint",
                "ID3D11DeviceContext2::ClearUnorderedAccessViewUint",
            )
        } else {
            (
                "clear_uav_float",
                "ID3D11DeviceContext2::ClearUnorderedAccessViewFloat",
            )
        };
        gpu_op(
            call,
            context,
            method,
            binding,
            || {
                (
                    vec![context.0, view.0, 0],
                    vec![(2, bytemuck::bytes_of(&value).to_vec())],
                )
            },
            |env| gpu::clear_uav_args(env, view.0, value, integer),
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, integer, context, view, value);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn clear_depth(
    call: &mut Call<'_>,
    (context, view, flags, depth, stencil): (Interface, Interface, u32, f32, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "clear_depth",
        "ID3D11DeviceContext2::ClearDepthStencilView",
        || {
            (
                vec![context.0, view.0, flags, depth.to_bits(), stencil & 255],
                Vec::new(),
            )
        },
        |env| gpu::clear_depth_args(env, view.0, flags, depth.to_bits(), stencil & 255),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, view, flags, depth, stencil);
        Outcome::Return(0)
    }
}

fn clear_view(
    call: &mut Call<'_>,
    (context, view, value, rects, count): (
        Interface,
        Interface,
        GuestPtr64<[f32; 4]>,
        GuestPtr64<RECT>,
        u32,
    ),
) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        if let Err(error) = admit(call, context) {
            return Outcome::Return(error.hresult());
        }
        let decoded: Result<_, Error> = (|| {
            let value = read(call, value)?;
            let rects = if count == 0 {
                Vec::new()
            } else {
                array(call, rects, count)?
            };
            Ok((value, rects))
        })();
        let (value, rects) = match decoded {
            Ok(decoded) => decoded,
            Err(error) => return Outcome::Return(error.hresult()),
        };
        gpu_op(
            call,
            context,
            "clear_view",
            "ID3D11DeviceContext2::ClearView",
            || {
                let mut data = vec![(2, bytemuck::bytes_of(&value).to_vec())];
                if !rects.is_empty() {
                    data.push((3, bytemuck::cast_slice(&rects).to_vec()));
                }
                (vec![context.0, view.0, 0, 0, count], data)
            },
            |env| gpu::clear_view_args(env, view.0, value, &rects),
        )
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, view, value, rects, count);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn generate_mips(
    call: &mut Call<'_>,
    (context, view): (Interface, Interface),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "generate_mips",
        "ID3D11DeviceContext2::GenerateMips",
        || (vec![context.0, view.0], Vec::new()),
        |env| gpu::generate_mips_args(env, view.0),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, view);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn resolve(
    call: &mut Call<'_>,
    (context, dst, dst_sub, src, src_sub, format): (Interface, Interface, u32, Interface, u32, u32),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "resolve",
        "ID3D11DeviceContext2::ResolveSubresource",
        || {
            (
                vec![context.0, dst.0, dst_sub, src.0, src_sub, format],
                Vec::new(),
            )
        },
        |env| gpu::resolve_args(env, dst.0, dst_sub, src.0, src_sub, format),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, dst, dst_sub, src, src_sub, format);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn flush(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "flush",
        "ID3D11DeviceContext2::Flush",
        || (vec![context.0], Vec::new()),
        gpu::flush,
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn begin_query(
    call: &mut Call<'_>,
    (context, query_obj): (Interface, Interface),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "begin_query",
        "ID3D11DeviceContext2::Begin",
        || (vec![context.0, query_obj.0], Vec::new()),
        |env| gpu::begin_query_args(env, query_obj.0),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, query_obj);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn end_query(
    call: &mut Call<'_>,
    (context, query_obj): (Interface, Interface),
) -> Outcome {
    #[cfg(feature = "gpu")]
    return gpu_op(
        call,
        context,
        "end_query",
        "ID3D11DeviceContext2::End",
        || (vec![context.0, query_obj.0], Vec::new()),
        |env| gpu::end_query_args(env, query_obj.0),
    );
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, query_obj);
        Outcome::Return(0)
    }
}

pub(in crate::d3d11::glue) fn get_data(
    call: &mut Call<'_>,
    (context, query_obj, out, size, flags): (Interface, Interface, GuestPtr64<u8>, u32, u32),
) -> Outcome {
    if is_recording(&call.env(), context.0) {
        return Outcome::Return(Error::InvalidArgument.hresult());
    }
    #[cfg(feature = "gpu")]
    {
        status((|| {
            let (code, bytes) = with_context(&mut call.env(), context.0, |env| {
                gpu::get_data_args(env, query_obj.0, !out.is_null(), size, flags)
            })?;
            if let Some(bytes) = bytes {
                call.write_bytes(out, &bytes)
                    .map_err(|_| Error::InvalidArgument)?;
            }
            Ok(code)
        })())
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, context, query_obj, out, size, flags);
        Outcome::Return(1)
    }
}

/// The context, destination and its subresource, box, pixels, and their row and
/// slice pitch. The flags of `UpdateSubresource1` follow and change nothing.
type UpdateCall = (
    Interface,
    Interface,
    u32,
    GuestPtr64<D3D11_BOX>,
    GuestPtr64<u8>,
    u32,
    u32,
);

/// An update reads the caller's rows, and nothing between them, into the one
/// packed copy the upload takes or a deferred context keeps.
fn update(call: &mut Call<'_>, arguments: UpdateCall) -> Outcome {
    #[cfg(feature = "gpu")]
    {
        let (context, resource, subresource, area, data, row_pitch, slice_pitch) = arguments;
        super::call((|| {
            admit(call, context)?;
            let area = (!area.is_null()).then(|| read(call, area)).transpose()?;
            let target = (resource.0, subresource);
            let Some(update) = gpu::Update::new(&call.env(), context.0, target, area)? else {
                return Ok(());
            };
            let layout = update.layout();
            let bytes = packed(call, data, layout, (row_pitch, slice_pitch))?;
            let env = &mut call.env();
            // Records name memory in Win32 terms, which not every address has.
            let source = match crate::win64::named(env, data.addr()) {
                u32::MAX => data.narrow().map(|data| data.addr()),
                mapped => Some(mapped),
            };
            if is_recording(env, context.0) {
                let source = source.unwrap_or(0);
                let pixels = (layout, bytes);
                return deferred::record_update(env, context.0, target, area, source, pixels);
            }
            gpu::upload(env, update, gpu::Pixels::Packed(bytes))?;
            if let Some(source) = source
                && crate::text::on(env)
            {
                update.note(env, source, row_pitch);
            }
            Ok(())
        })())
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, arguments);
        Outcome::Return(0)
    }
}

/// The same update of a Direct3D 10 device, which is its own context.
fn update_10(call: &mut Call<'_>, mut arguments: UpdateCall) -> Outcome {
    match d3d10::active_context(&call.env(), arguments.0.0) {
        Ok(Some(context)) => {
            arguments.0 = Interface(context);
            update(call, arguments)
        }
        Ok(None) => Outcome::Return(0),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

/// The rows at `data` without the gaps between them.
#[cfg(feature = "gpu")]
pub(in crate::d3d11::glue) fn packed(
    call: &mut Call<'_>,
    data: GuestPtr64<u8>,
    [row, rows, slices]: [u64; 3],
    (row_pitch, slice_pitch): (u32, u32),
) -> Result<Vec<u8>, Error> {
    let (row_pitch, slice_pitch) = (u64::from(row_pitch), u64::from(slice_pitch));
    let slice = rows * row;
    let total = slices.checked_mul(slice).ok_or(Error::InvalidArgument)?;
    let tight = (rows == 1 || row_pitch == row) && (slices == 1 || slice_pitch == slice);
    if tight {
        return array(call, data, total);
    }
    // No row starts past the last one, so its end bounds every address.
    let last = (slices - 1) * slice_pitch + (rows - 1) * row_pitch;
    let end = data.addr().checked_add(last + row);
    end.ok_or(Error::InvalidArgument)?;
    let total = usize::try_from(total).map_err(|_| Error::InvalidArgument)?;
    let row = usize::try_from(row).map_err(|_| Error::InvalidArgument)?;
    let starts = (0..slices)
        .flat_map(|z| (0..rows).map(move |y| (z, y)))
        .map(|(z, y)| GuestPtr64::<u8>::new(data.addr() + z * slice_pitch + y * row_pitch));
    // The rows are mapped before their size is allocated.
    for at in starts.clone() {
        call.range(at, row, Access::Read)
            .map_err(|_| Error::InvalidArgument)?;
    }
    let mut bytes = vec![0; total];
    for (at, out) in starts.zip(bytes.chunks_exact_mut(row)) {
        call.read_bytes(at, out)
            .map_err(|_| Error::InvalidArgument)?;
    }
    Ok(bytes)
}
