//! Swap-chain method semantics beneath their entries.
//!
//! An entry decodes its convention's arguments and moves the caller's memory;
//! each call here takes decoded values and returns its results by value.
use super::*;
use crate::dxgi::{
    caps::SwapCoverage,
    swap::{Buffers, Chain, Description, Resize, Services, Window},
};
use adv_abi::types::DXGI_MATRIX_3X2_F;

pub fn services(env: &ServiceEnv<'_>) -> Result<&'static dyn Buffers, Error> {
    Ok(env
        .ext
        .try_get::<Services>()
        .ok_or(Error::InvalidArgument)?
        .buffers)
}

fn window_state(env: &ServiceEnv<'_>, window: u32, size: [u32; 2]) -> Result<Window, Error> {
    let services = env
        .ext
        .try_get::<Services>()
        .ok_or(Error::InvalidArgument)?;
    if window == 0 {
        return Ok(Window {
            client: size,
            minimized: false,
        });
    }
    (services.window)(env.ext, &env.services.objects, window).ok_or(Error::InvalidCall)
}

fn coverage(build: u32) -> SwapCoverage {
    SwapCoverage {
        bitblt: true,
        flip: true,
        srgb: true,
        multisample: true,
        flags: 2 | 4 | if build >= 9600 { 64 } else { 0 },
    }
}

/// Whether a device can present through composition at all, which is settled
/// before the caller's description is read.
pub fn admit_composition(env: &mut ServiceEnv<'_>, device: u32) -> Result<(), Error> {
    if env.ext.get::<Services>().reported_build < 9200 {
        return Err(Error::NotImplemented);
    }
    if services(env)?.adapter(env, device)? == Adapter::Null {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Create a composition chain, restricted to an output unless `restrict` is null.
pub fn create_composition(
    env: &mut ServiceEnv<'_>,
    factory: u32,
    device: u32,
    restrict: u32,
    desc: DXGI_SWAP_CHAIN_DESC1,
) -> Result<u32, Error> {
    if desc.SwapEffect != 3 || desc.Scaling != 0 || desc.Width == 0 || desc.Height == 0 {
        return Err(Error::InvalidCall);
    }
    if restrict != 0 {
        output_display(env, restrict)?;
    }
    create(
        env,
        factory,
        device,
        Destination::Composition(restrict),
        desc,
        WINDOWED,
    )
}

/// Why a CoreWindow chain cannot be created.
pub fn core_window(env: &ServiceEnv<'_>) -> Error {
    if env.ext.get::<Services>().reported_build < 9200 {
        Error::NotImplemented
    } else {
        // A Win32 caller has no CoreWindow to associate with the chain.
        Error::InvalidCall
    }
}

/// The fullscreen state of a chain created without one.
pub const WINDOWED: DXGI_SWAP_CHAIN_FULLSCREEN_DESC = DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
    RefreshRate: DXGI_RATIONAL {
        Numerator: 0,
        Denominator: 0,
    },
    ScanlineOrdering: 0,
    Scaling: 0,
    Windowed: 1,
};

/// Create a chain from the description of the original interface, which
/// states the window and fullscreen mode as well.
pub fn create_legacy(
    env: &mut ServiceEnv<'_>,
    factory: u32,
    device: u32,
    legacy: DXGI_SWAP_CHAIN_DESC,
) -> Result<u32, Error> {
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
    create(env, factory, device, window, modern, fullscreen)
}

/// The description [`create_legacy`] takes, as the chain stands.
pub fn legacy_description(chain: &Chain) -> DXGI_SWAP_CHAIN_DESC {
    let raw = chain.description.desc();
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
    }
}

pub enum Destination {
    Window(u32),
    Composition(u32),
}

pub fn create(
    env: &mut ServiceEnv<'_>,
    factory: u32,
    device: u32,
    destination: Destination,
    desc: DXGI_SWAP_CHAIN_DESC1,
    fullscreen: DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
) -> Result<u32, Error> {
    let (window, composition) = match destination {
        Destination::Window(window) => (window, None),
        Destination::Composition(restrict) => (0, Some(restrict)),
    };
    let backend = services(env)?;
    backend.validate_device(env, device)?;
    let build = env.ext.get::<Services>().reported_build;
    let window_state = window_state(env, window, [desc.Width, desc.Height])?;
    if desc.Flags & 64 != 0 && (desc.SwapEffect < 3 || fullscreen.Windowed == 0) {
        return Err(Error::InvalidCall);
    }
    let description =
        Description::new(desc, window_state, backend.caps(env.ext)?, coverage(build))?;
    check_factory(env, factory)?;
    backend.retain_device(env, device)?;
    let actual = description.desc();
    let chain = Chain {
        device,
        buffers: Vec::new(),
        description,
        window,
        composition: composition.map(|_| 0),
        fullscreen: DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
            Windowed: 1,
            ..fullscreen
        },
        target: 0,
        generation: 0,
        queue: Default::default(),
        background: [0.0; 4],
        rotation: 1,
        matrix: DXGI_MATRIX_3X2_F {
            _11: 1.0,
            _22: 1.0,
            ..Default::default()
        },
        source: [actual.Width, actual.Height],
        waitable: 0,
        latency: 1,
    };
    let base = [
        IID_IDXGIDEVICESUBOBJECT,
        IID_IDXGISWAPCHAIN,
        IID_IDXGISWAPCHAIN1,
    ];
    let extended = (build >= 9600).then_some(IID_IDXGISWAPCHAIN2);
    let kind = Kind::SwapChain(Box::new(chain));
    let interfaces = base.into_iter().chain(extended);
    let pointer = super::create(env, VtableKind::SwapChain, kind, Some(factory), interfaces)
        .inspect_err(|_| backend.drop_device_ref(env, device))?;
    // The chain owns each part as soon as there is one, so that giving it up
    // gives up them all.
    let filled = (|| {
        if let Some(restrict) = composition.filter(|&restrict| restrict != 0) {
            retain(env, restrict)?;
            chain_mut(env, pointer)?.composition = composition;
        }
        chain_mut(env, pointer)?.buffers = backend.create(env, device, actual)?;
        if desc.Flags & 64 != 0 {
            let waitable = env.services.objects.insert(adv_machine::Object::Timer {
                manual_reset: false,
                signaled: true,
                deadline: None,
                period_us: 0,
            });
            if waitable == 0 {
                return Err(Error::OutOfMemory);
            }
            chain_mut(env, pointer)?.waitable = waitable;
        }
        if window != 0 {
            let chains = &mut env.ext.get_mut::<State>().chains;
            chains.entry(window).or_default().push(pointer);
        }
        if fullscreen.Windowed == 0 {
            change_fullscreen(env, pointer, true, 0)?;
        }
        Ok(pointer)
    })();
    if filled.is_err() {
        discard(env, pointer, device);
    }
    filled
}

/// Destroy a chain of `device` that no caller has seen. A failed creation has
/// no guest call to make, so what the chain held is let go of here.
fn discard(env: &mut ServiceEnv<'_>, pointer: u32, device: u32) {
    let backend = env.ext.get::<Services>().buffers;
    let mut interfaces = Vec::new();
    let mut interfaces64 = Vec::new();
    destroy(env, pointer, &mut interfaces, &mut interfaces64);
    for interface in interfaces {
        if interface == device {
            backend.drop_device_ref(env, device);
        } else {
            release(env, interface);
        }
    }
}

pub fn chain<'a>(env: &'a ServiceEnv<'_>, this: u32) -> Result<&'a Chain, Error> {
    match &object(env, this)?.kind {
        Kind::SwapChain(chain) => Ok(chain),
        Kind::Factory(_) | Kind::Adapter(_) | Kind::Output | Kind::Duplication(_) => {
            Err(Error::InvalidCall)
        }
    }
}
pub fn chain_mut<'a>(env: &'a mut ServiceEnv<'_>, this: u32) -> Result<&'a mut Chain, Error> {
    match &mut object_mut(env, this)?.kind {
        Kind::SwapChain(chain) => Ok(chain),
        Kind::Factory(_) | Kind::Adapter(_) | Kind::Output | Kind::Duplication(_) => {
            Err(Error::InvalidCall)
        }
    }
}

/// The device behind a chain, as the interface `iid`.
pub fn device(env: &mut ServiceEnv<'_>, this: u32, iid: Iid) -> Result<u32, Error> {
    let pointer = chain(env, this)?.device;
    services(env)?.query(env, pointer, iid)
}

pub fn buffer(env: &mut ServiceEnv<'_>, this: u32, index: u32, iid: Iid) -> Result<u32, Error> {
    let chain = chain(env, this)?;
    let index = chain.description.buffer(index)?;
    let pointer = chain.buffers[index as usize];
    services(env)?.query(env, pointer, iid)
}

/// Present, blocking until the queue has room unless `flags` forbid it.
pub fn present(env: &mut ServiceEnv<'_>, this: u32, interval: u32, flags: u32) -> ServiceOutcome {
    let result = (|| {
        let chain = chain(env, this)?;
        let desc = chain.description;
        let raw = desc.desc();
        let window = window_state(env, chain.window, [raw.Width, raw.Height])?;
        if interval > 4 || flags & !(1 | 2 | 4 | 8 | 16 | 32 | 0x100 | 0x200) != 0 {
            return Err(Error::InvalidCall);
        }
        let status = desc.present_status(window);
        if status != 0 || flags & 1 != 0 {
            return Ok(ServiceOutcome::Return(status));
        }
        let backend = services(env)?;
        let device = chain.device;
        let buffer = chain.buffers[0];
        let hwnd = chain.window;
        let first = chain.generation == 0;
        let composition = chain.composition.is_some();
        let hz = chain.fullscreen.RefreshRate;
        let hz = if hz.Numerator == 0 || hz.Denominator == 0 {
            60
        } else {
            (hz.Numerator / hz.Denominator).max(1)
        };
        let source = chain.source;
        let latency = if chain.waitable == 0 {
            backend.latency(env, device)
        } else {
            chain.latency
        };
        let latency = latency.max(1);
        let now = env.services.clock.now_us();
        if let Some(deadline) = chain_mut(env, this)?.queue.available(now, latency) {
            if flags & 8 != 0 {
                return Ok(ServiceOutcome::Return(0x887a000a));
            }
            env.services.mark_exact_deadline();
            return Ok(ServiceOutcome::block(
                Wait::Until(deadline),
                move |env, _| present(env, this, interval, flags),
            ));
        }
        let serial = env.ext.get::<State>().presentation + 1;
        #[cfg(feature = "gpu")]
        let generation = backend.present_wake_generation(env.ext);
        let completed_serial =
            match backend.present(env, buffer, source, serial, first, composition) {
                Ok((published, completed)) => {
                    if published {
                        env.ext.get_mut::<State>().presentation = serial;
                    }
                    completed
                }
                Err(Error::StillDrawing) if flags & 8 == 0 => {
                    #[cfg(feature = "gpu")]
                    if let Some(generation) = generation {
                        return Ok(backend.wait_for_present(
                            env,
                            generation,
                            Box::new(move |env, _| present(env, this, interval, flags)),
                        ));
                    }
                    let deadline = now + 1000;
                    env.services.mark_exact_deadline();
                    return Ok(ServiceOutcome::block(
                        Wait::Until(deadline),
                        move |env, _| present(env, this, interval, flags),
                    ));
                }
                Err(error) => return Err(error),
            };
        if crate::text::on_ext(env.ext)
            && let Some(store) = backend.text_store(env, buffer)
        {
            let rect = |[w, h]: [u32; 2]| adv_device::surface::Rect { x: 0, y: 0, w, h };
            let (client, read) = (rect(window.client), rect(source));
            if let Some(map) = crate::text::rect_map(client, read) {
                crate::text::presented_service(env, store, hwnd, client, map);
            }
        }
        let chain = chain_mut(env, this)?;
        chain.queue.submit(now, interval, hz);
        chain.generation = serial;
        // Buffer zero keeps its COM identity across Present. Views created from
        // GetBuffer(0) target every later frame until ResizeBuffers.
        update_latency_timer(env, this)?;
        Ok(complete_present(env, hwnd, completed_serial))
    })();
    result.unwrap_or_else(|error: Error| ServiceOutcome::Return(error.hresult()))
}

pub fn complete_present(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    serial: Option<u64>,
) -> ServiceOutcome {
    env.ext
        .get::<Services>()
        .completed
        .zip(serial)
        .and_then(|(completed, serial)| completed(env, hwnd, serial))
        .unwrap_or(ServiceOutcome::Return(0))
}

pub fn alt_enter(env: &mut ServiceEnv<'_>, window: u32) -> bool {
    let state = env.ext.get::<State>();
    let Some(pointer) = state
        .chains
        .get(&window)
        .and_then(|chains| chains.last())
        .copied()
    else {
        return false;
    };
    let presented = object(env, pointer).unwrap();
    let Kind::SwapChain(chain) = &presented.kind else {
        unreachable!()
    };
    let Kind::Factory(factory) = &object(env, presented.parent.unwrap()).unwrap().kind else {
        unreachable!()
    };
    if factory
        .window
        .is_some_and(|associated| associated != window)
        || factory.window_flags & 3 != 0
    {
        return false;
    }
    change_fullscreen(env, pointer, chain.fullscreen.Windowed != 0, 0).is_ok()
}

pub fn change_fullscreen(
    env: &mut ServiceEnv<'_>,
    this: u32,
    full: bool,
    target: u32,
) -> Result<(), Error> {
    let chain = chain(env, this)?;
    if chain.composition.is_some() || full && (chain.window == 0 || chain.waitable != 0) {
        return Err(Error::InvalidCall);
    }
    let old = chain.target;
    if target != 0 && !matches!(object(env, target)?.kind, Kind::Output) {
        return Err(Error::InvalidCall);
    }
    if !full && target != 0 {
        return Err(Error::InvalidCall);
    }
    let backend = services(env)?;
    let device = backend.identity(env, chain.device)?;
    if full {
        if backend.adapter(env, device)? == Adapter::Software {
            return Err(if target == 0 {
                Error::Unsupported
            } else {
                Error::InvalidCall
            });
        }
        if target != 0 {
            retain(env, target)?;
        }
        if let Err(error) = claim_output(env, this, device, false) {
            if target != 0 {
                release(env, target);
            }
            return Err(error);
        }
    } else {
        release_output(env, this, &mut Vec::new());
    }
    let state = chain_mut(env, this)?;
    state.fullscreen.Windowed = i32::from(!full);
    state.target = target;
    if old != 0 {
        release(env, old);
    }
    Ok(())
}

/// Retain the output a chain fills, choosing the device's own one if the
/// application named none. Null in windowed mode.
pub fn fullscreen_output(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    let chain = chain(env, this)?;
    let (pointer, device) = (chain.target, chain.device);
    if pointer == 0 && chain.fullscreen.Windowed == 0 {
        return services(env)?.output(env, device);
    }
    if pointer != 0 {
        retain(env, pointer)?;
    }
    Ok(pointer)
}

/// Retain the output a composition chain is restricted to, if any.
pub fn restrict_output(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    let pointer = chain(env, this)?.composition.unwrap_or(0);
    if pointer != 0 {
        retain(env, pointer)?;
    }
    Ok(pointer)
}

pub fn hwnd(env: &ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    match chain(env, this)?.window {
        0 => Err(Error::InvalidCall),
        window => Ok(window),
    }
}

pub fn resize_buffers(
    env: &mut ServiceEnv<'_>,
    this: u32,
    buffers: u32,
    size: [u32; 2],
    format: i32,
    flags: u32,
) -> ServiceOutcome {
    let mut release = Vec::new();
    let mut release64 = Vec::new();
    let result = (|| {
        let backend = services(env)?;
        let state = chain(env, this)?;
        let (device, current, window) = (state.device, state.buffers.clone(), state.window);
        let raw = state.description.desc();
        let window = window_state(env, window, [raw.Width, raw.Height])?;
        if (raw.Flags ^ flags) & 64 != 0 {
            return Err(Error::InvalidCall);
        }
        backend.unbind(env, device, &current, &mut release, &mut release64);
        let resize = Resize {
            buffers,
            size,
            format,
            flags,
            referenced: current
                .iter()
                .any(|&pointer| backend.referenced(env, pointer)),
        };
        let caps = coverage(env.ext.get::<Services>().reported_build);
        let desc =
            chain(env, this)?
                .description
                .resize(resize, window, backend.caps(env.ext)?, caps)?;
        let buffers = backend.create(env, device, desc.desc())?;
        let chain = chain_mut(env, this)?;
        let previous = std::mem::replace(&mut chain.buffers, buffers);
        chain.description = desc;
        chain.source = [desc.desc().Width, desc.desc().Height];
        chain.generation = 0;
        for pointer in previous {
            backend.release(env, pointer, &mut release, &mut release64);
        }
        Ok(())
    })();
    let status = result.map_or_else(|error: Error| error.hresult(), |()| 0);
    release_interfaces_all(env, release64, release, status)
}

pub fn resize_target(env: &mut ServiceEnv<'_>, this: u32, mode: DXGI_MODE_DESC) -> ServiceOutcome {
    let window = match chain(env, this) {
        Ok(chain) if chain.composition.is_none() => chain.window,
        Ok(_) => return ServiceOutcome::Return(Error::InvalidCall.hresult()),
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    let resize = env.ext.get::<Services>().resize;
    resize(
        env,
        window,
        mode,
        Box::new(move |env, result| {
            if result.value() == 0 {
                return ServiceOutcome::Return(Error::InvalidCall.hresult());
            }
            let Ok(chain) = chain_mut(env, this) else {
                return ServiceOutcome::Return(Error::InvalidCall.hresult());
            };
            let fullscreen = &mut chain.fullscreen;
            fullscreen.RefreshRate = mode.RefreshRate;
            fullscreen.ScanlineOrdering = mode.ScanlineOrdering;
            fullscreen.Scaling = mode.Scaling;
            if fullscreen.Windowed == 0 {
                output_mode_changed(env.ext);
            }
            ServiceOutcome::Return(0)
        }),
    )
}

pub fn containing_output(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    let chain = chain(env, this)?;
    if chain.composition.is_some() {
        return Err(Error::InvalidCall);
    }
    services(env)?.output(env, chain.device)
}

pub fn statistics(env: &ServiceEnv<'_>, this: u32) -> Result<DXGI_FRAME_STATISTICS, Error> {
    let queue = &chain(env, this)?.queue;
    if queue.count == 0 {
        return Err(Error::FrameStatisticsDisjoint);
    }
    let refresh = (queue.sync * 60 / 1_000_000) as u32;
    Ok(DXGI_FRAME_STATISTICS {
        PresentCount: queue.count,
        PresentRefreshCount: refresh,
        SyncRefreshCount: refresh,
        SyncQPCTime: (queue.sync * 10) as i64,
        SyncGPUTime: 0,
        ..Default::default()
    })
}

pub fn set_rotation(env: &mut ServiceEnv<'_>, this: u32, rotation: u32) -> Result<(), Error> {
    if !(1..=4).contains(&rotation) {
        return Err(Error::InvalidArgument);
    }
    chain_mut(env, this)?.rotation = rotation as i32;
    Ok(())
}

pub fn set_source_size(
    env: &mut ServiceEnv<'_>,
    this: u32,
    [width, height]: [u32; 2],
) -> Result<(), Error> {
    let chain = chain_mut(env, this)?;
    let raw = chain.description.desc();
    if raw.SwapEffect < 3 || width == 0 || height == 0 || width > raw.Width || height > raw.Height {
        return Err(Error::InvalidCall);
    }
    chain.source = [width, height];
    Ok(())
}

pub fn set_latency(env: &mut ServiceEnv<'_>, this: u32, latency: u32) -> Result<(), Error> {
    let chain = chain_mut(env, this)?;
    if chain.waitable == 0 || !(1..=16).contains(&latency) {
        return Err(Error::InvalidCall);
    }
    chain.latency = latency;
    update_latency_timer(env, this)
}

pub fn latency(env: &ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    let chain = chain(env, this)?;
    if chain.waitable == 0 {
        return Err(Error::InvalidCall);
    }
    Ok(chain.latency)
}

fn update_latency_timer(env: &mut ServiceEnv<'_>, this: u32) -> Result<(), Error> {
    let now = env.services.clock.now_us();
    let chain = chain_mut(env, this)?;
    let handle = chain.waitable;
    if handle != 0 {
        let deadline = chain.queue.available(now, chain.latency).unwrap_or(now);
        env.services.arm_timer(handle, deadline, 0);
    }
    Ok(())
}

/// A new handle to the chain's latency timer, or null without one.
pub fn waitable(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    match chain(env, this).map_or(0, |chain| chain.waitable) {
        0 => 0,
        handle => env.services.objects.duplicate(handle).unwrap_or(0),
    }
}

pub fn set_matrix(
    env: &mut ServiceEnv<'_>,
    this: u32,
    matrix: DXGI_MATRIX_3X2_F,
) -> Result<(), Error> {
    let chain = chain_mut(env, this)?;
    if chain.composition.is_none() || matrix._12 != 0.0 || matrix._21 != 0.0 {
        return Err(Error::InvalidCall);
    }
    chain.matrix = matrix;
    Ok(())
}

pub fn matrix(env: &ServiceEnv<'_>, this: u32) -> Result<DXGI_MATRIX_3X2_F, Error> {
    let chain = chain(env, this)?;
    if chain.composition.is_none() {
        return Err(Error::InvalidCall);
    }
    Ok(chain.matrix)
}
