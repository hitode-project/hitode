//! Microsoft x64 entries over the context's [`bindings`].
use super::super::win64::{Interfaces, add_ref, array, interfaces, query, read, related, release};
use super::{bindings, *};
use crate::win64::{Call, Interface, entries};
use adv_abi::guest::GuestPtr64;

entries!(pub(in crate::d3d11::glue) fn lookup {
    "ID3D11DeviceContext2" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release,
        GetDevice => related(Object::device),
        VSSetConstantBuffers => set_constants(Stage::Vertex),
        PSSetShaderResources => set_srvs(Stage::Pixel),
        PSSetShader => set_shader(Stage::Pixel),
        PSSetSamplers => set_samplers(Stage::Pixel),
        VSSetShader => set_shader(Stage::Vertex),
        PSSetConstantBuffers => set_constants(Stage::Pixel),
        IASetInputLayout => set_layout,
        IASetVertexBuffers => set_vertices,
        IASetIndexBuffer => set_index,
        GSSetConstantBuffers => set_constants(Stage::Geometry),
        GSSetShader => set_shader(Stage::Geometry),
        IASetPrimitiveTopology => set_topology,
        VSSetShaderResources => set_srvs(Stage::Vertex),
        VSSetSamplers => set_samplers(Stage::Vertex),
        SetPredication => set_predication,
        GSSetShaderResources => set_srvs(Stage::Geometry),
        GSSetSamplers => set_samplers(Stage::Geometry),
        OMSetRenderTargets => set_targets,
        OMSetRenderTargetsAndUnorderedAccessViews => set_targets_and_uavs,
        OMSetBlendState => set_blend,
        OMSetDepthStencilState => set_depth,
        SOSetTargets => set_stream_output,
        RSSetState => set_rasterizer,
        RSSetViewports => set_viewports,
        RSSetScissorRects => set_scissors,
        SetResourceMinLOD => set_min_lod,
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
        ClearState => clear,
        VSSetConstantBuffers1 => set_constants1(Stage::Vertex),
        HSSetConstantBuffers1 => set_constants1(Stage::Hull),
        DSSetConstantBuffers1 => set_constants1(Stage::Domain),
        GSSetConstantBuffers1 => set_constants1(Stage::Geometry),
        PSSetConstantBuffers1 => set_constants1(Stage::Pixel),
        CSSetConstantBuffers1 => set_constants1(Stage::Compute),
    }
});

type Words = GuestPtr64<u32>;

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

fn clear(call: &mut Call<'_>, (context,): (Interface,)) -> Outcome {
    bindings::clear(&mut call.env(), context.0)
}

fn set_layout(call: &mut Call<'_>, (context, layout): (Interface, Interface)) -> Outcome {
    bindings::set_input_layout(&mut call.env(), context.0, layout.0)
}

fn set_vertices(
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

fn set_index(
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

fn set_topology(call: &mut Call<'_>, (context, topology): (Interface, u32)) -> Outcome {
    super::call(bindings::set_topology(&mut call.env(), context.0, topology))
}

/// The receiver is settled before the class instances are read.
fn set_shader(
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

fn set_constants(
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

fn set_samplers(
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

fn set_srvs(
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

fn set_targets(
    call: &mut Call<'_>,
    (context, count, targets, depth): (Interface, u32, Interfaces, Interface),
) -> Outcome {
    settle((|| {
        admit(call, context)?;
        let binds = target_views(call, count, targets, depth)?;
        Ok(bindings::bind_views(&mut call.env(), context.0, binds))
    })())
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

fn set_rasterizer(call: &mut Call<'_>, (context, state): (Interface, Interface)) -> Outcome {
    bindings::set_rasterizer(&mut call.env(), context.0, state.0)
}

fn set_viewports(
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

fn set_scissors(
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

fn set_blend(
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

fn set_depth(
    call: &mut Call<'_>,
    (context, state, reference): (Interface, Interface, u32),
) -> Outcome {
    bindings::set_depth_stencil(&mut call.env(), context.0, state.0, reference)
}

fn set_predication(
    call: &mut Call<'_>,
    (context, predicate, value): (Interface, Interface, i32),
) -> Outcome {
    bindings::set_predication(&mut call.env(), context.0, predicate.0, value != 0)
}

fn set_stream_output(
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

fn set_min_lod(
    call: &mut Call<'_>,
    (context, resource, lod): (Interface, Interface, f32),
) -> Outcome {
    let env = &mut call.env();
    if deferred::current(env, context.0).is_some() {
        // A command list replays Win32 calls, which this one is not.
        return Outcome::Fail("SetResourceMinLOD on a 64-bit deferred context".into());
    }
    super::call(bindings::set_min_lod(env, context.0, resource.0, lod))
}
