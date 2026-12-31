//! Direct3D 8 render and texture stage states. The direct bodies answer
//! these first; the handlers here record state blocks and report refusals.
use super::*;

pub(super) fn register(registry: &mut Registry) {
    for api in [set_render_ABI, get_render_ABI, set_stage_ABI, get_stage_ABI] {
        registry.register(api);
    }
}

#[win32(d3d8, name = "IDirect3DDevice8::SetRenderState", level = state)]
fn set_render(env: &mut Env<'_>, this: GuestPtr<()>, state: i32, value: u32) -> u32 {
    if state as u32 == direct::SOFTWARE_VERTEX_PROCESSING {
        return creation::set_software(env, this, value as i32);
    }
    let setting = fixed::state_map::render(Dialect::D3D8, state, value);
    env.with_service_env(|env| fixed::update_fixed(env, this.addr(), setting))
}
#[win32(d3d8, name = "IDirect3DDevice8::GetRenderState", level = implement)]
fn get_render(env: &mut Env<'_>, this: GuestPtr<()>, state: i32, output: GuestPtr<u32>) -> u32 {
    // The Windows runtime succeeds without writing the token.
    if state as u32 == direct::DEBUG_MONITOR_TOKEN {
        return 0;
    }
    let value = env.with_service_env(|env| {
        if state as u32 == direct::SOFTWARE_VERTEX_PROCESSING {
            device(env, this.addr()).map(|d| u32::from(d.creation.software()))
        } else {
            fixed::current(env, this.addr()).and_then(|f| f.render.get(&state).copied())
        }
    });
    match value {
        Some(value) => output.write(env.cpu, value).map_or(INVALID, |()| 0),
        None => INVALID,
    }
}
#[win32(d3d8, name = "IDirect3DDevice8::SetTextureStageState", level = state)]
fn set_stage(env: &mut Env<'_>, this: GuestPtr<()>, stage: u32, kind: i32, value: u32) -> u32 {
    let setting = fixed::state_map::stage(Dialect::D3D8, stage, kind, value);
    env.with_service_env(|env| fixed::update_fixed(env, this.addr(), setting))
}
#[win32(d3d8, name = "IDirect3DDevice8::GetTextureStageState", level = implement)]
fn get_stage(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stage: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> u32 {
    let value = env.with_service_env(|env| {
        fixed::current(env, this.addr())
            .and_then(|f| fixed::stage_value(&f, Dialect::D3D8, stage, kind))
    });
    match value {
        Some(value) => output.write(env.cpu, value).map_or(INVALID, |()| 0),
        None => INVALID,
    }
}

pub(super) fn register_bindings(registry: &mut Registry) {
    for api in [
        with_private_releases!(set_stream_ABI),
        get_stream_ABI,
        with_private_releases!(set_indices_ABI),
        get_indices_ABI,
        draw_indexed_ABI,
    ] {
        registry.register(api);
    }
}
#[win32(d3d8, name = "IDirect3DDevice8::SetStreamSource", level = state)]
fn set_stream(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    buffer: GuestPtr<()>,
    stride: u32,
) -> u32 {
    buffers::set_stream(env, this, stream, buffer, 0, stride)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetStreamSource", level = implement)]
fn get_stream(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    output: GuestPtr<u32>,
    stride: GuestPtr<u32>,
) -> u32 {
    let Some(offset) = Scratch::<u32>::new(env) else {
        return OUT_OF_MEMORY;
    };
    let code = buffers::get_stream(env, this, stream, output, offset.pointer(), stride);
    offset.release(env);
    code
}
#[win32(d3d8, name = "IDirect3DDevice8::SetIndices", level = state)]
fn set_indices(env: &mut Env<'_>, this: GuestPtr<()>, buffer: GuestPtr<()>, base: u32) -> u32 {
    env.with_service_env(|env| buffers::set_indices_from(env, this.addr(), buffer.addr(), base))
}
#[win32(d3d8, name = "IDirect3DDevice8::GetIndices", level = implement)]
fn get_indices(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u32>,
    base: GuestPtr<u32>,
) -> u32 {
    let Some(value) = env.with_service_env(|env| {
        device(env, this.addr()).map(|d| d.hot.borrow().buffers.base_vertex)
    }) else {
        return INVALID;
    };
    if base.write(env.cpu, value).is_err() {
        return INVALID;
    }
    buffers::get_indices(env, this, output)
}
/// The base vertex index comes from SetIndices.
#[win32(d3d8, name = "IDirect3DDevice8::DrawIndexedPrimitive", level = implement)]
fn draw_indexed(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    kind: i32,
    minimum: u32,
    vertices: u32,
    start: u32,
    count: u32,
) -> Outcome {
    let Some(base) = env.with_service_env(|env| {
        device(env, this.addr()).map(|d| d.hot.borrow().buffers.base_vertex)
    }) else {
        return Outcome::Return(INVALID);
    };
    buffers::draw_indexed(
        env,
        this,
        kind,
        base as i32,
        minimum,
        vertices,
        start,
        count,
    )
}
