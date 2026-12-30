//! Swap-chain entries over [`ops::swap_chain`](chains).
use super::*;
use crate::dxgi::ops::swap_chain::{self as chains, Destination, chain, chain_mut};
use adv_abi::types::DXGI_PRESENT_PARAMETERS;

pub(super) const SLOTS: &[Slot] = vtable!("IDXGISwapChain2",
    QueryInterface => query Implement,
    AddRef => add_ref Implement,
    Release => release Implement,
    SetPrivateData => set_private Implement,
    SetPrivateDataInterface => set_interface Implement,
    GetPrivateData => get_private Implement,
    GetParent => parent Implement,
    GetDevice => device Implement,
    Present => present Implement,
    GetBuffer => buffer Implement,
    SetFullscreenState => set_fullscreen Implement,
    GetFullscreenState => fullscreen State,
    GetDesc => description State,
    ResizeBuffers => resize_buffers Implement,
    ResizeTarget => resize_target Implement,
    GetContainingOutput => containing_output Implement,
    GetFrameStatistics => statistics State,
    GetLastPresentCount => present_count State,
    GetDesc1 => description1 State,
    GetFullscreenDesc => fullscreen_description State,
    GetHwnd => hwnd State,
    GetCoreWindow => core_window State,
    Present1 => present1 Implement,
    IsTemporaryMonoSupported => zero State,
    GetRestrictToOutput => restrict_output State,
    SetBackgroundColor => set_background State,
    GetBackgroundColor => background State,
    SetRotation => set_rotation State,
    GetRotation => rotation State,
    SetSourceSize => set_source_size State,
    GetSourceSize => source_size State,
    SetMaximumFrameLatency => set_latency State,
    GetMaximumFrameLatency => latency State,
    GetFrameLatencyWaitableObject => waitable Implement,
    SetMatrixTransform => set_matrix State,
    GetMatrixTransform => matrix State,
);

pub(super) fn create(env: &mut Env<'_>, invocation: DeviceCall) -> Option<Outcome> {
    use DeviceOperation::*;
    let factory = invocation.this;
    Some(match invocation.operation {
        CreateSwapChain => {
            let [device, desc, out, ..] = invocation.arguments;
            call(|| create_legacy(env, factory, device, desc, out))
        }
        CreateSwapChainForHwnd => {
            let [device, window, desc, fullscreen, _, out] = invocation.arguments;
            call(|| {
                let desc = read(env, desc)?;
                let fullscreen = if fullscreen == 0 {
                    chains::WINDOWED
                } else {
                    read(env, fullscreen)?
                };
                let window = Destination::Window(window);
                let pointer = chains::create(env, factory, device, window, desc, fullscreen)?;
                write(env, out, pointer)
            })
        }
        CreateSwapChainForCoreWindow => Outcome::Return(chains::core_window(env).hresult()),
        CreateSwapChainForComposition => {
            let [device, desc, restrict, out, ..] = invocation.arguments;
            call(|| {
                chains::admit_composition(env, device)?;
                let desc = read(env, desc)?;
                let pointer = chains::create_composition(env, factory, device, restrict, desc)?;
                write(env, out, pointer)
            })
        }
        GetSharedResourceAdapterLuid
        | TakeOwnership
        | ReleaseOwnership
        | GetGammaControlCapabilities
        | SetGammaControl
        | GetGammaControl
        | SetDisplaySurface
        | GetDisplaySurfaceData
        | GetDisplaySurfaceData1
        | DuplicateOutput
        | DuplicateOutput1 => return None,
    })
}

pub(super) fn create_legacy(
    env: &mut Env<'_>,
    factory: u32,
    device: u32,
    desc: u32,
    output: u32,
) -> Result<(), Error> {
    let legacy: DXGI_SWAP_CHAIN_DESC = read(env, desc)?;
    let modern = DXGI_SWAP_CHAIN_DESC1 {
        Width: legacy.BufferDesc.Width,
        Height: legacy.BufferDesc.Height,
        Format: legacy.BufferDesc.Format,
        SampleDesc: legacy.SampleDesc,
        BufferUsage: legacy.BufferUsage,
        BufferCount: legacy.BufferCount,
        SwapEffect: legacy.SwapEffect,
        Flags: legacy.Flags,
        ..Default::default()
    };
    let fullscreen = DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
        RefreshRate: legacy.BufferDesc.RefreshRate,
        ScanlineOrdering: legacy.BufferDesc.ScanlineOrdering,
        Scaling: legacy.BufferDesc.Scaling,
        Windowed: legacy.Windowed,
    };
    let window = Destination::Window(legacy.OutputWindow);
    let pointer = chains::create(env, factory, device, window, modern, fullscreen)?;
    write(env, output, pointer)
}

fn device(env: &mut Env<'_>) -> Outcome {
    let (this, iid, out) = (env.arg(0), read(env, env.arg(1)), env.arg(2));
    interface_out(env, out, |env| chains::device(env, this, iid?))
}
fn buffer(env: &mut Env<'_>) -> Outcome {
    let (this, index, iid, out) = (env.arg(0), env.arg(1), read(env, env.arg(2)), env.arg(3));
    interface_out(env, out, |env| chains::buffer(env, this, index, iid?))
}

fn present(env: &mut Env<'_>) -> Outcome {
    chains::present(env, env.arg(0), env.arg(1), env.arg(2))
}
fn present1(env: &mut Env<'_>) -> Outcome {
    let params = read::<DXGI_PRESENT_PARAMETERS>(env, env.arg(3));
    if let Err(error) = params {
        return Outcome::Return(error.hresult());
    }
    present(env)
}

fn set_fullscreen(env: &mut Env<'_>) -> Outcome {
    let (this, full, target) = (env.arg(0), env.arg(1) != 0, env.arg(2));
    call(|| chains::change_fullscreen(env, this, full, target))
}

fn fullscreen(env: &mut Env<'_>) -> Outcome {
    let (this, status, target) = (env.arg(0), env.arg(1), env.arg(2));
    call(|| {
        let full = i32::from(chain(env, this)?.fullscreen.Windowed == 0);
        if status != 0 {
            write(env, status, full)?;
        }
        if target != 0 {
            let pointer = chains::fullscreen_output(env, this)?;
            write(env, target, pointer)?;
        }
        Ok(())
    })
}

fn description(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let chain = chain(env, this)?;
        let raw = chain.description.desc();
        write(
            env,
            out,
            DXGI_SWAP_CHAIN_DESC {
                BufferDesc: DXGI_MODE_DESC {
                    Width: raw.Width,
                    Height: raw.Height,
                    Format: raw.Format,
                    RefreshRate: chain.fullscreen.RefreshRate,
                    ScanlineOrdering: chain.fullscreen.ScanlineOrdering,
                    Scaling: chain.fullscreen.Scaling,
                },
                SampleDesc: raw.SampleDesc,
                BufferUsage: raw.BufferUsage,
                BufferCount: raw.BufferCount,
                OutputWindow: chain.window,
                Windowed: chain.fullscreen.Windowed,
                SwapEffect: raw.SwapEffect,
                Flags: raw.Flags,
            },
        )
    })
}

fn description1(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chain(env, this)?.description.desc()))
}
fn fullscreen_description(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chain(env, this)?.fullscreen))
}
fn hwnd(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chains::hwnd(env, this)?))
}
fn core_window(env: &mut Env<'_>) -> Outcome {
    let out = env.arg(2);
    call(|| {
        write(env, out, 0u32)?;
        if chain(env, env.arg(0))?.composition.is_some() {
            return Err(Error::InvalidCall);
        }
        Err(Error::NoInterface)
    })
}
fn restrict_output(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    interface_out(env, out, |env| chains::restrict_output(env, this))
}

fn resize_buffers(env: &mut Env<'_>) -> Outcome {
    let [this, buffers, width, height, format, flags] = std::array::from_fn(|i| env.arg(i as u32));
    chains::resize_buffers(env, this, buffers, [width, height], format as i32, flags)
}
fn resize_target(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    match read(env, env.arg(1)) {
        Ok(mode) => chains::resize_target(env, this, mode),
        Err(error) => Outcome::Return(error.hresult()),
    }
}
fn containing_output(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    interface_out(env, out, |env| chains::containing_output(env, this))
}

fn statistics(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chains::statistics(env, this)?))
}
fn present_count(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chain(env, this)?.queue.count))
}

fn set_background(env: &mut Env<'_>) -> Outcome {
    let (this, raw) = (env.arg(0), read::<[f32; 4]>(env, env.arg(1)));
    call(|| {
        chain_mut(env, this)?.background = raw?;
        Ok(())
    })
}
fn background(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chain(env, this)?.background))
}
fn set_rotation(env: &mut Env<'_>) -> Outcome {
    let (this, rotation) = (env.arg(0), env.arg(1));
    call(|| chains::set_rotation(env, this, rotation))
}
fn rotation(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chain(env, this)?.rotation))
}

fn set_source_size(env: &mut Env<'_>) -> Outcome {
    let (this, size) = (env.arg(0), [env.arg(1), env.arg(2)]);
    call(|| chains::set_source_size(env, this, size))
}
fn source_size(env: &mut Env<'_>) -> Outcome {
    let (this, width, height) = (env.arg(0), env.arg(1), env.arg(2));
    call(|| {
        let [w, h] = chain(env, this)?.source;
        write(env, width, w)?;
        write(env, height, h)
    })
}

fn set_latency(env: &mut Env<'_>) -> Outcome {
    let (this, latency) = (env.arg(0), env.arg(1));
    call(|| chains::set_latency(env, this, latency))
}
fn latency(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chains::latency(env, this)?))
}
fn waitable(env: &mut Env<'_>) -> Outcome {
    Outcome::Return(chains::waitable(env, env.arg(0)))
}

fn set_matrix(env: &mut Env<'_>) -> Outcome {
    let (this, matrix) = (env.arg(0), read(env, env.arg(1)));
    call(|| chains::set_matrix(env, this, matrix?))
}
fn matrix(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| write(env, out, chains::matrix(env, this)?))
}
