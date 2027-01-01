//! Direct3D 9Ex extensions to the shared factory, device and implicit swap chain.
use super::*;
use adv_abi::types::{D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DDISPLAYMODEFILTER};

pub(super) const OCCLUDED: u32 = 0x08760878;
pub(super) const STILL_DRAWING: u32 = 0x8876021c;
pub(super) const DONOTWAIT: u32 = 1;
pub(super) const DONOTFLIP: u32 = 4;
pub(super) const DEFAULT_LATENCY: u32 = 3;

pub(super) fn register(registry: &mut Registry) {
    for api in [
        mode_count_ABI,
        enumerate_ABI,
        adapter_display_ABI,
        adapter_luid_ABI,
        create_device_ex_ABI,
        device_display_ABI,
        present_ex_ABI,
        check_state_ABI,
        with_private_releases!(reset_ex_ABI),
        wait_vblank_ABI,
        get_latency_ABI,
        set_latency_ABI,
        render_target_ABI,
        offscreen_ABI,
        depth_stencil_ABI,
    ] {
        registry.register(api);
    }
    // The remaining Ex slots all return HRESULT and use the SDK stack cleanup.
    for signature in adv_abi::signature::com_signatures().iter().filter(|s| {
        matches!(s.module, "IDirect3DSwapChain9Ex" | "IDirect3DDevice9Ex")
            && method_owner(s) == s.module
    }) {
        let name = format!("{}::{}", signature.module, signature.name);
        if registry.get("d3d9.dll", &name).is_none() {
            registry.add("d3d9.dll", &name, signature.conv.unwrap(), |_| {
                Outcome::Return(UNAVAILABLE)
            });
        }
    }
}

pub(super) fn modes_for(
    env: &ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    filter: D3DDISPLAYMODEFILTER,
) -> Vec<D3DDISPLAYMODE> {
    if capabilities::factory(env, this, adapter)
        && filter.Size == size_of::<D3DDISPLAYMODEFILTER>() as u32
        && filter.Format == 22
        && matches!(filter.ScanLineOrdering, 0 | 1)
    {
        capabilities::adapter_modes(env)
    } else {
        Vec::new()
    }
}

fn modes(
    env: &mut Env<'_>,
    this: u32,
    adapter: u32,
    filter: GuestPtr<D3DDISPLAYMODEFILTER>,
) -> Vec<D3DDISPLAYMODE> {
    if let Ok(filter) = filter.read(env.cpu) {
        env.with_service_env(|env| modes_for(env, this, adapter, filter))
    } else {
        Vec::new()
    }
}

fn write_mode(
    env: &mut Env<'_>,
    output: GuestPtr<D3DDISPLAYMODEEX>,
    rotation: GuestPtr<u32>,
    display: D3DDISPLAYMODE,
) -> u32 {
    if output.is_null() {
        return if rotation.is_null() {
            INVALID
        } else {
            capabilities::put(env, rotation, 1)
        };
    }
    let size = size_of::<D3DDISPLAYMODEEX>() as u32;
    if output.cast::<u32>().read(env.cpu).ok() != Some(size)
        || (!rotation.is_null()
            && adv_abi::guest::check_range(env.cpu, rotation.addr(), 4, Prot::WRITE).is_err())
    {
        return INVALID;
    }
    let mode = D3DDISPLAYMODEEX {
        Size: size,
        Width: display.Width,
        Height: display.Height,
        RefreshRate: display.RefreshRate,
        Format: display.Format,
        ScanLineOrdering: 1,
    };
    if output.write(env.cpu, mode).is_err()
        || (!rotation.is_null() && rotation.write(env.cpu, 1).is_err())
    {
        return INVALID;
    }
    0
}

#[win32(d3d9,name="IDirect3D9Ex::GetAdapterModeCountEx",level=implement)]
fn mode_count(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    filter: GuestPtr<D3DDISPLAYMODEFILTER>,
) -> u32 {
    modes(env, this.addr(), adapter, filter).len() as u32
}

#[win32(d3d9,name="IDirect3D9Ex::EnumAdapterModesEx",level=implement)]
fn enumerate(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    filter: GuestPtr<D3DDISPLAYMODEFILTER>,
    index: u32,
    output: GuestPtr<D3DDISPLAYMODEEX>,
) -> u32 {
    let Some(mode) = modes(env, this.addr(), adapter, filter)
        .get(index as usize)
        .copied()
    else {
        return INVALID;
    };
    write_mode(env, output, GuestPtr::new(0), mode)
}

#[win32(d3d9,name="IDirect3D9Ex::GetAdapterDisplayModeEx",level=implement)]
fn adapter_display(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    output: GuestPtr<D3DDISPLAYMODEEX>,
    rotation: GuestPtr<u32>,
) -> u32 {
    let Some(mode) = env.with_service_env(|env| {
        capabilities::factory(env, this.addr(), adapter).then(|| capabilities::mode_value(env))
    }) else {
        return INVALID;
    };
    write_mode(env, output, rotation, mode)
}

#[win32(d3d9,name="IDirect3D9Ex::GetAdapterLUID",level=implement)]
fn adapter_luid(env: &mut Env<'_>, this: GuestPtr<()>, adapter: u32, output: GuestPtr<u64>) -> u32 {
    if !env.with_service_env(|env| capabilities::factory(env, this.addr(), adapter)) {
        return INVALID;
    }
    // The sole display adapter has the same LUID as DXGI's hardware adapter.
    capabilities::put(env, output, 1)
}

#[win32(d3d9,name="IDirect3DDevice9Ex::GetDisplayModeEx",level=implement)]
pub(super) fn device_display(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swap: u32,
    output: GuestPtr<D3DDISPLAYMODEEX>,
    rotation: GuestPtr<u32>,
) -> u32 {
    let Some(mode) = env.with_service_env(|env| {
        (swap == 0 && device(env, this.addr()).is_some()).then(|| capabilities::mode_value(env))
    }) else {
        return INVALID;
    };
    write_mode(env, output, rotation, mode)
}

pub(super) fn valid_mode_values(
    env: &ServiceEnv<'_>,
    p: D3DPRESENT_PARAMETERS,
    mode: Option<D3DDISPLAYMODEEX>,
) -> bool {
    if p.Windowed != 0 {
        return mode.is_none();
    }
    let Some(display) = mode else {
        return false;
    };
    display.Size == size_of::<D3DDISPLAYMODEEX>() as u32
        && matches!(display.ScanLineOrdering, 0 | 1)
        && display.Width == p.BackBufferWidth
        && display.Height == p.BackBufferHeight
        && matches!(p.BackBufferFormat, 21 | 22)
        && capabilities::adapter_modes(env).iter().any(|candidate| {
            candidate.Width == display.Width
                && candidate.Height == display.Height
                && candidate.Format == display.Format
                && [display.RefreshRate, p.FullScreen_RefreshRateInHz]
                    .iter()
                    .all(|&hz| hz == 0 || hz == candidate.RefreshRate)
        })
}

fn valid_mode(
    env: &mut Env<'_>,
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    mode: GuestPtr<D3DDISPLAYMODEEX>,
) -> bool {
    let Ok(p) = parameters.read(env.cpu) else {
        return false;
    };
    let display = if mode.is_null() {
        None
    } else {
        match mode.read(env.cpu) {
            Ok(display) => Some(display),
            Err(_) => return false,
        }
    };
    env.with_service_env(|env| valid_mode_values(env, p, display))
}

#[win32(d3d9, name = "IDirect3D9Ex::CreateDeviceEx", level = implement)]
fn create_device_ex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    focus: Handle,
    flags: u32,
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    mode: GuestPtr<D3DDISPLAYMODEEX>,
    output: GuestPtr<u32>,
) -> Outcome {
    if !valid_mode(env, parameters, mode) {
        let _ = output.write(env.cpu, 0);
        return Outcome::Return(INVALID);
    }
    create_device(env, this, adapter, kind, focus, flags, parameters, output)
}

#[win32(d3d9, name = "IDirect3DDevice9Ex::ResetEx", level = implement)]
fn reset_ex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    mode: GuestPtr<D3DDISPLAYMODEEX>,
) -> Outcome {
    let marked = env.with_service_env(|env| {
        let Some(Payload::Device(d)) =
            com(env).get_mut(&mut env.services.objects, this.addr().into())
        else {
            return false;
        };
        // A successful reset clears this flag after installing the new buffers.
        d.needs_reset = true;
        true
    });
    if !marked || !valid_mode(env, parameters, mode) {
        return Outcome::Return(INVALID);
    }
    reset(env, this, parameters)
}

pub(super) fn check_state_op(env: &ServiceEnv<'_>, this: u32, window: Handle) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let state = env.ext.get::<State>();
    let Some(gpu) = state.gpu.as_ref() else {
        return UNAVAILABLE;
    };
    if d.gpu_lost || d.needs_reset || gpu.check().is_err() {
        return DEVICE_LOST;
    }
    if state.fullscreen.is_some_and(|owner| owner != d.pointer) || window_occluded(env, window.0) {
        return OCCLUDED;
    }
    0
}

#[win32(d3d9,name="IDirect3DDevice9Ex::CheckDeviceState",level=implement)]
pub(super) fn check_state(env: &mut Env<'_>, this: GuestPtr<()>, window: Handle) -> u32 {
    env.with_service_env(|env| check_state_op(env, this.addr(), window))
}

pub(super) fn window_occluded(env: &ServiceEnv<'_>, hwnd: u32) -> bool {
    hwnd != 0
        && (env.ext.get::<State>().provider.visible)(env.ext, &env.services.objects, hwnd, None)
            == Some(false)
}

/// Whether PresentEx takes no such flags. LINEAR_CONTENT has no effect without
/// D3DCAPS3_LINEAR_TO_SRGB_PRESENTATION.
pub(super) fn refuses_present(flags: u32) -> bool {
    flags & !(DONOTWAIT | 2 | DONOTFLIP) != 0
}

#[win32(d3d9,name="IDirect3DDevice9Ex::PresentEx",level=implement)]
pub(super) fn present_ex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    window: Handle,
    dirty: GuestPtr<()>,
    flags: u32,
) -> Outcome {
    if refuses_present(flags) {
        return Outcome::Return(INVALID);
    }
    let regions = Regions::at(source, destination, dirty);
    crate::run_service_with(env, |env| {
        present_with_flags(env, this, regions, window, flags)
    })
}

pub(super) fn wait_vblank_op(env: &mut ServiceEnv<'_>, this: u32, swap: u32) -> ServiceOutcome {
    let Some(d) = device(env, this).filter(|_| swap == 0) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (_, _, hz) = capabilities::effective_display(env, d.chain.parameters);
    let vsync = (env.ext.get::<State>().provider.vsync)(env.ext);
    match pacing::deadline(env.services.clock.now_us(), 1, hz, false, vsync, None) {
        Ok(deadline) => pacing::finish(env, deadline, 0, false),
        Err(()) => ServiceOutcome::Return(UNAVAILABLE),
    }
}

#[win32(d3d9,name="IDirect3DDevice9Ex::WaitForVBlank",level=implement)]
pub(super) fn wait_vblank(env: &mut Env<'_>, this: GuestPtr<()>, swap: u32) -> Outcome {
    crate::run_service_with(env, |env| wait_vblank_op(env, this.addr(), swap))
}

#[win32(d3d9,name="IDirect3DDevice9Ex::GetMaximumFrameLatency",level=implement)]
fn get_latency(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(latency) = env.with_service_env(|env| device(env, this.addr()).map(|d| d.max_latency))
    else {
        return INVALID;
    };
    capabilities::put(env, output, latency)
}
pub(super) fn set_latency_op(env: &mut ServiceEnv<'_>, this: u32, latency: u32) -> u32 {
    let Some(Payload::Device(d)) = com(env).get_mut(&mut env.services.objects, this.into()) else {
        return INVALID;
    };
    d.max_latency = match latency {
        0 => DEFAULT_LATENCY,
        1..=30 => latency,
        _ => return INVALID,
    };
    0
}
#[win32(d3d9,name="IDirect3DDevice9Ex::SetMaximumFrameLatency",level=state)]
pub(super) fn set_latency(env: &mut Env<'_>, this: GuestPtr<()>, latency: u32) -> u32 {
    env.with_service_env(|env| set_latency_op(env, this.addr(), latency))
}

pub(super) fn surface_error_code(format: u32, usage: u32) -> u32 {
    const EXTENDED_USAGE: u32 = 0x3800 | 0x0080_0000 | 0x1000_0000;
    if format == 0 || usage & !EXTENDED_USAGE != 0 {
        INVALID
    } else {
        UNAVAILABLE
    }
}

fn surface_error(env: &mut Env<'_>, output: GuestPtr<u32>, format: u32, usage: u32) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        INVALID
    } else {
        surface_error_code(format, usage)
    }
}

#[win32(d3d9,name="IDirect3DDevice9Ex::CreateRenderTargetEx",level=implement)]
fn render_target(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    lockable: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
    usage: u32,
) -> Outcome {
    if format == 0 || usage != 0 {
        return Outcome::Return(surface_error(env, output, format, usage));
    }
    targets::create(
        env, this, width, height, format, samples, quality, lockable, output, shared,
    )
}
#[win32(d3d9,name="IDirect3DDevice9Ex::CreateOffscreenPlainSurfaceEx",level=implement)]
fn offscreen(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    pool: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
    usage: u32,
) -> Outcome {
    if format == 0 || usage != 0 {
        return Outcome::Return(surface_error(env, output, format, usage));
    }
    readback::create_offscreen(env, this, width, height, format, pool, output, shared)
}
#[win32(d3d9,name="IDirect3DDevice9Ex::CreateDepthStencilSurfaceEx",level=implement)]
fn depth_stencil(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    discard: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
    usage: u32,
) -> u32 {
    if format == 0 || usage != 0 {
        return surface_error(env, output, format, usage);
    }
    depth::create(
        env, this, width, height, format, samples, quality, discard, output, shared,
    )
}

#[cfg(test)]
mod tests;
