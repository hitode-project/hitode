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
            call(|| env.with_service_env(|senv| create_legacy(senv, factory, device, desc, out)))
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
                let pointer = env.with_service_env(|senv| {
                    chains::create(senv, factory, device, window, desc, fullscreen)
                })?;
                write(env, out, pointer)
            })
        }
        CreateSwapChainForCoreWindow => Outcome::Return(
            env.with_service_env(|senv| chains::core_window(senv))
                .hresult(),
        ),
        CreateSwapChainForComposition => {
            let [device, desc, restrict, out, ..] = invocation.arguments;
            call(|| {
                env.with_service_env(|senv| chains::admit_composition(senv, device))?;
                let desc = read(env, desc)?;
                let pointer = env.with_service_env(|senv| {
                    chains::create_composition(senv, factory, device, restrict, desc)
                })?;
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
    env: &mut ServiceEnv<'_>,
    factory: u32,
    device: u32,
    desc: u32,
    output: u32,
) -> Result<(), Error> {
    let desc = read_service(env, desc)?;
    let pointer = chains::create_legacy(env, factory, device, desc)?;
    write_service(env, output, pointer)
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
    let (this, interval, flags) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |senv| chains::present(senv, this, interval, flags))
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
    call(|| env.with_service_env(|senv| chains::change_fullscreen(senv, this, full, target)))
}

fn fullscreen(env: &mut Env<'_>) -> Outcome {
    let (this, status, target) = (env.arg(0), env.arg(1), env.arg(2));
    call(|| {
        let full = env.with_service_env(|senv| {
            Ok::<_, Error>(i32::from(chain(senv, this)?.fullscreen.Windowed == 0))
        })?;
        if status != 0 {
            write(env, status, full)?;
        }
        if target != 0 {
            let pointer = env.with_service_env(|senv| chains::fullscreen_output(senv, this))?;
            write(env, target, pointer)?;
        }
        Ok(())
    })
}

fn description(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let desc = env.with_service_env(|senv| {
            Ok::<_, Error>(chains::legacy_description(chain(senv, this)?))
        })?;
        write(env, out, desc)
    })
}

fn description1(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let desc =
            env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.description.desc()))?;
        write(env, out, desc)
    })
}
fn fullscreen_description(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let desc = env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.fullscreen))?;
        write(env, out, desc)
    })
}
fn hwnd(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let hwnd = env.with_service_env(|senv| chains::hwnd(senv, this))?;
        write(env, out, hwnd)
    })
}
fn core_window(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(2));
    call(|| {
        write(env, out, 0u32)?;
        let composition =
            env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.composition.is_some()))?;
        if composition {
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
    crate::run_service_with(env, |senv| {
        chains::resize_buffers(senv, this, buffers, [width, height], format as i32, flags)
    })
}
fn resize_target(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    match read(env, env.arg(1)) {
        Ok(mode) => crate::run_service_with(env, |senv| chains::resize_target(senv, this, mode)),
        Err(error) => Outcome::Return(error.hresult()),
    }
}
fn containing_output(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    interface_out(env, out, |env| chains::containing_output(env, this))
}

fn statistics(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let stats = env.with_service_env(|senv| chains::statistics(senv, this))?;
        write(env, out, stats)
    })
}
fn present_count(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let count = env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.queue.count))?;
        write(env, out, count)
    })
}

fn set_background(env: &mut Env<'_>) -> Outcome {
    let (this, raw) = (env.arg(0), read::<[f32; 4]>(env, env.arg(1)));
    call(|| {
        let raw = raw?;
        env.with_service_env(|senv| {
            chain_mut(senv, this)?.background = raw;
            Ok(())
        })
    })
}
fn background(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let bg = env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.background))?;
        write(env, out, bg)
    })
}
fn set_rotation(env: &mut Env<'_>) -> Outcome {
    let (this, rotation) = (env.arg(0), env.arg(1));
    call(|| env.with_service_env(|senv| chains::set_rotation(senv, this, rotation)))
}
fn rotation(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let rot = env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.rotation))?;
        write(env, out, rot)
    })
}

fn set_source_size(env: &mut Env<'_>) -> Outcome {
    let (this, size) = (env.arg(0), [env.arg(1), env.arg(2)]);
    call(|| env.with_service_env(|senv| chains::set_source_size(senv, this, size)))
}
fn source_size(env: &mut Env<'_>) -> Outcome {
    let (this, width, height) = (env.arg(0), env.arg(1), env.arg(2));
    call(|| {
        let [w, h] = env.with_service_env(|senv| Ok::<_, Error>(chain(senv, this)?.source))?;
        write(env, width, w)?;
        write(env, height, h)
    })
}

fn set_latency(env: &mut Env<'_>) -> Outcome {
    let (this, latency) = (env.arg(0), env.arg(1));
    call(|| env.with_service_env(|senv| chains::set_latency(senv, this, latency)))
}
fn latency(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let lat = env.with_service_env(|senv| chains::latency(senv, this))?;
        write(env, out, lat)
    })
}
fn waitable(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    Outcome::Return(env.with_service_env(|senv| chains::waitable(senv, this)))
}

fn set_matrix(env: &mut Env<'_>) -> Outcome {
    let (this, matrix) = (env.arg(0), read(env, env.arg(1)));
    call(|| {
        let matrix = matrix?;
        env.with_service_env(|senv| chains::set_matrix(senv, this, matrix))
    })
}
fn matrix(env: &mut Env<'_>) -> Outcome {
    let (this, out) = (env.arg(0), env.arg(1));
    call(|| {
        let m = env.with_service_env(|senv| chains::matrix(senv, this))?;
        write(env, out, m)
    })
}
