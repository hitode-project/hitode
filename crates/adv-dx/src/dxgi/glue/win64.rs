//! Microsoft x64 entries for swap chains and the factory methods that make them.
use super::*;
use crate::dxgi::ops::swap_chain::{self as chains, Destination, chain, chain_mut};
use crate::win64::bridge::{self, Count, Front, Parameter, Rule, Storage};
use crate::win64::{Call, Interface, entries, handle, wide_handle};
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{DXGI_MATRIX_3X2_F, DXGI_SAMPLE_DESC};
use adv_cpu::amd64::Access;

/// Where a caller wants an interface pointer.
type Output = GuestPtr64<u64>;

entries!(fn method_lookup {
    "IDXGIFactory7" {
        CreateSwapChain => create,
        CreateSwapChainForHwnd => create_for_window,
        CreateSwapChainForCoreWindow => create_for_core_window,
        CreateSwapChainForComposition => create_for_composition,
    }
    "IDXGISwapChain2" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release,
        GetParent => parent,
        GetDevice => device,
        Present => present,
        GetBuffer => buffer,
        SetFullscreenState => set_fullscreen,
        GetFullscreenState => fullscreen,
        GetDesc => description,
        ResizeBuffers => resize_buffers,
        ResizeTarget => resize_target,
        GetContainingOutput => containing_output,
        GetFrameStatistics => statistics,
        GetLastPresentCount => present_count,
        GetDesc1 => description1,
        GetFullscreenDesc => fullscreen_description,
        GetHwnd => hwnd,
        GetCoreWindow => core_window,
        Present1 => present1,
        IsTemporaryMonoSupported => temporary_mono,
        GetRestrictToOutput => restrict_output,
        SetBackgroundColor => set_background,
        GetBackgroundColor => background,
        SetRotation => set_rotation,
        GetRotation => rotation,
        SetSourceSize => set_source_size,
        GetSourceSize => source_size,
        SetMaximumFrameLatency => set_latency,
        GetMaximumFrameLatency => latency,
        GetFrameLatencyWaitableObject => waitable,
        SetMatrixTransform => set_matrix,
        GetMatrixTransform => matrix,
    }
});

pub(crate) fn lookup(name: &str) -> Option<crate::win64::Entry> {
    if name == "CreateDXGIFactory2" {
        return Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_factory2(call, arguments))
        });
    }
    method_lookup(name)
}

fn create_factory2(
    call: &mut Call<'_>,
    (flags, iid, out): (u32, GuestPtr64<Iid>, Output),
) -> Outcome {
    const DXGI_CREATE_FACTORY_DEBUG: u32 = 1;
    answer((|| {
        write(call, out, 0)?;
        let iid = read(call, iid)?;
        if flags & !DXGI_CREATE_FACTORY_DEBUG != 0 {
            return Err(Error::InvalidArgument);
        }
        if flags & DXGI_CREATE_FACTORY_DEBUG != 0 {
            return Err(Error::SdkComponentMissing);
        }
        let pointer = ops::create_factory(&mut call.env(), FactoryOrigin::Version1, iid)?;
        write(call, out, u64::from(pointer))
    })())
}

/// What the Win32 handlers answer through the
/// [`bridge`](crate::win64::bridge): factories, adapters, outputs and private
/// data. None of them touches a frame.
pub(crate) const WIN64: Front = Front {
    module: "dxgi.dll",
    faces: &[
        ("IDXGIFactory7", None),
        ("IDXGIAdapter4", None),
        ("IDXGIOutput6", None),
        ("IDXGIOutputDuplication", None),
    ],
    exports: &["CreateDXGIFactory", "CreateDXGIFactory1"],
    undocumented: &[
        (
            "IDXGISwapChain2::GetPrivateData",
            &["Guid*", "u32*", "void*"],
        ),
        (
            "IDXGISwapChain2::SetPrivateData",
            &["Guid*", "u32", "void*"],
        ),
        (
            "IDXGISwapChain2::SetPrivateDataInterface",
            &["Guid*", "IUnknown"],
        ),
    ],
    rule: bridged,
    refusal: |_, _| Error::InvalidArgument.hresult(),
    storage: Storage::none,
};

fn bridged(_: &str, method: &str, index: usize) -> Option<Rule> {
    use Count::{Argument, At};
    Some(match (method, index) {
        // A swap chain's description is its own entry's to read.
        (method, _) if method.starts_with("CreateSwapChain") => Rule::Exactly(Parameter::Opaque),
        ("GetDisplayModeList" | "GetDisplayModeList1", 4) => Rule::Array(At(3)),
        ("CheckFeatureSupport", 2) => Rule::Array(Argument(3)),
        ("DuplicateOutput1", 4) => Rule::Array(Argument(3)),
        ("GetFrameDirtyRects", 2) => Rule::Array(Count::Measured(|_, a| Some(a[1] / 16))),
        ("GetFrameMoveRects", 2) => Rule::Array(Count::Measured(|_, a| Some(a[1] / 24))),
        ("GetFramePointerShape", 2) => Rule::Array(Argument(1)),
        // Null removes what is stored.
        ("SetPrivateDataInterface", 2) => Rule::Exactly(Parameter::Foreign),
        _ => return bridge::private_data(method, index),
    })
}

/// `DXGI_SWAP_CHAIN_DESC` with a 64-bit window handle.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct SwapChainDesc64 {
    pub mode: DXGI_MODE_DESC,
    pub samples: DXGI_SAMPLE_DESC,
    pub usage: u32,
    pub buffers: u32,
    pub _reserved: u32,
    pub window: Handle64,
    pub windowed: i32,
    pub effect: i32,
    pub flags: u32,
    pub _padding: u32,
}

impl From<SwapChainDesc64> for DXGI_SWAP_CHAIN_DESC {
    fn from(desc: SwapChainDesc64) -> Self {
        Self {
            BufferDesc: desc.mode,
            SampleDesc: desc.samples,
            BufferUsage: desc.usage,
            BufferCount: desc.buffers,
            OutputWindow: handle(desc.window),
            Windowed: desc.windowed,
            SwapEffect: desc.effect,
            Flags: desc.flags,
        }
    }
}

impl From<DXGI_SWAP_CHAIN_DESC> for SwapChainDesc64 {
    fn from(desc: DXGI_SWAP_CHAIN_DESC) -> Self {
        Self {
            mode: desc.BufferDesc,
            samples: desc.SampleDesc,
            usage: desc.BufferUsage,
            buffers: desc.BufferCount,
            _reserved: 0,
            window: wide_handle(desc.OutputWindow),
            windowed: desc.Windowed,
            effect: desc.SwapEffect,
            flags: desc.Flags,
            _padding: 0,
        }
    }
}

/// `DXGI_PRESENT_PARAMETERS`, whose rectangles only hint at what changed.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PresentParameters64 {
    dirty_count: u32,
    _reserved: u32,
    dirty: u64,
    scroll: u64,
    offset: u64,
}

fn read<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<T, Error> {
    call.read(at).map_err(|_| Error::InvalidCall)
}

fn write<T: Pod>(call: &mut Call<'_>, at: GuestPtr64<T>, value: T) -> Result<(), Error> {
    call.write(at, value).map_err(|_| Error::InvalidCall)
}

/// Read what a caller gives a method of chain `this`, once it proves to be one.
fn given<T: Pod>(call: &mut Call<'_>, this: Interface, at: GuestPtr64<T>) -> Result<T, Error> {
    chain(&call.env(), this.0)?;
    read(call, at)
}

fn readable<T>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<(), Error> {
    call.check(at, Access::Read).map_err(|_| Error::InvalidCall)
}

fn answer(result: Result<(), Error>) -> Outcome {
    super::call(|| result)
}

/// Write what `value` reads from the chain, once it proves to be one.
fn get<T: Pod>(
    call: &mut Call<'_>,
    out: GuestPtr64<T>,
    value: impl FnOnce(&mut Env<'_>) -> Result<T, Error>,
) -> Outcome {
    let value = value(&mut call.env());
    answer(value.and_then(|value| write(call, out, value)))
}

/// Clear `out`, then fill it with the interface `make` returns.
fn interface_out(
    call: &mut Call<'_>,
    out: Output,
    make: impl FnOnce(&mut Env<'_>) -> Result<u32, Error>,
) -> Outcome {
    if let Err(error) = write(call, out, 0) {
        return Outcome::Return(error.hresult());
    }
    get(call, out, |env| make(env).map(u64::from))
}

/// What every creator checks before it reads a description. One without a
/// factory touches nothing.
fn admit_creation(
    call: &mut Call<'_>,
    factory: Interface,
    device: Interface,
    out: Output,
) -> Result<(), Error> {
    ops::check_factory(&call.env(), factory.0)?;
    write(call, out, 0)?;
    if device.0 == 0 {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

fn create(
    call: &mut Call<'_>,
    (factory, device, desc, out): (Interface, Interface, GuestPtr64<SwapChainDesc64>, Output),
) -> Outcome {
    answer((|| {
        admit_creation(call, factory, device, out)?;
        let desc = read(call, desc)?;
        let pointer = chains::create_legacy(&mut call.env(), factory.0, device.0, desc.into())?;
        write(call, out, u64::from(pointer))
    })())
}

/// Create the chain of `D3D11CreateDeviceAndSwapChain`.
pub(crate) fn create_device_swap_chain64(
    call: &mut Call<'_>,
    adapter: u32,
    device: u32,
    desc: GuestPtr64<SwapChainDesc64>,
    out: Output,
) -> Result<(), Error> {
    let factory = ops::parent(&mut call.env(), adapter, IID_IDXGIFACTORY1)?;
    let result = (|| {
        let desc = read(call, desc)?;
        let pointer = chains::create_legacy(&mut call.env(), factory, device, desc.into())?;
        write(call, out, u64::from(pointer))
    })();
    ops::release(&mut call.env(), factory);
    result
}

fn create_for_window(
    call: &mut Call<'_>,
    (factory, device, window, desc, fullscreen, _restrict, out): (
        Interface,
        Interface,
        Handle64,
        GuestPtr64<DXGI_SWAP_CHAIN_DESC1>,
        GuestPtr64<DXGI_SWAP_CHAIN_FULLSCREEN_DESC>,
        Interface,
        Output,
    ),
) -> Outcome {
    answer((|| {
        admit_creation(call, factory, device, out)?;
        if window.0 == 0 {
            return Err(Error::InvalidArgument);
        }
        let fullscreen = if fullscreen.is_null() {
            chains::WINDOWED
        } else {
            read(call, fullscreen)?
        };
        let desc = read(call, desc)?;
        let window = Destination::Window(handle(window));
        let env = &mut call.env();
        let pointer = chains::create(env, factory.0, device.0, window, desc, fullscreen)?;
        write(call, out, u64::from(pointer))
    })())
}

fn create_for_core_window(
    call: &mut Call<'_>,
    (factory, device, _window, desc, _restrict, out): (
        Interface,
        Interface,
        Interface,
        GuestPtr64<DXGI_SWAP_CHAIN_DESC1>,
        Interface,
        Output,
    ),
) -> Outcome {
    answer((|| {
        admit_creation(call, factory, device, out)?;
        readable(call, desc)?;
        let env = &call.env();
        chains::services(env)?;
        Err(chains::core_window(env))
    })())
}

fn create_for_composition(
    call: &mut Call<'_>,
    (factory, device, desc, restrict, out): (
        Interface,
        Interface,
        GuestPtr64<DXGI_SWAP_CHAIN_DESC1>,
        Interface,
        Output,
    ),
) -> Outcome {
    answer((|| {
        admit_creation(call, factory, device, out)?;
        readable(call, desc)?;
        let env = &mut call.env();
        chains::services(env)?;
        chains::admit_composition(env, device.0)?;
        let desc = read(call, desc)?;
        let env = &mut call.env();
        let pointer = chains::create_composition(env, factory.0, device.0, restrict.0, desc)?;
        write(call, out, u64::from(pointer))
    })())
}

fn query(call: &mut Call<'_>, (this, iid, out): (Interface, GuestPtr64<Iid>, Output)) -> Outcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| ops::query(env, this.0, iid?))
}
fn add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(ops::add_ref(&mut call.env(), this.0))
}
fn release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    ops::release(&mut call.env(), this.0)
}
fn parent(call: &mut Call<'_>, (this, iid, out): (Interface, GuestPtr64<Iid>, Output)) -> Outcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| ops::parent(env, this.0, iid?))
}
fn device(call: &mut Call<'_>, (this, iid, out): (Interface, GuestPtr64<Iid>, Output)) -> Outcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| chains::device(env, this.0, iid?))
}
fn buffer(
    call: &mut Call<'_>,
    (this, index, iid, out): (Interface, u32, GuestPtr64<Iid>, Output),
) -> Outcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| chains::buffer(env, this.0, index, iid?))
}

fn present(call: &mut Call<'_>, (this, interval, flags): (Interface, u32, u32)) -> Outcome {
    chains::present(&mut call.env(), this.0, interval, flags)
}
fn present1(
    call: &mut Call<'_>,
    (this, interval, flags, parameters): (Interface, u32, u32, GuestPtr64<PresentParameters64>),
) -> Outcome {
    match given(call, this, parameters) {
        Ok(_) => present(call, (this, interval, flags)),
        Err(error) => Outcome::Return(error.hresult()),
    }
}

fn set_fullscreen(
    call: &mut Call<'_>,
    (this, full, target): (Interface, i32, Interface),
) -> Outcome {
    let env = &mut call.env();
    answer(chains::change_fullscreen(env, this.0, full != 0, target.0))
}
fn fullscreen(
    call: &mut Call<'_>,
    (this, status, target): (Interface, GuestPtr64<i32>, Output),
) -> Outcome {
    answer((|| {
        let full = i32::from(chain(&call.env(), this.0)?.fullscreen.Windowed == 0);
        if !status.is_null() {
            write(call, status, full)?;
        }
        if !target.is_null() {
            // A reference the caller could not be given would leak.
            call.check(target, Access::Write)
                .map_err(|_| Error::InvalidCall)?;
            let pointer = chains::fullscreen_output(&mut call.env(), this.0)?;
            write(call, target, u64::from(pointer))?;
        }
        Ok(())
    })())
}

fn description(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<SwapChainDesc64>),
) -> Outcome {
    get(call, out, |env| {
        Ok(chains::legacy_description(chain(env, this.0)?).into())
    })
}
fn description1(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_SWAP_CHAIN_DESC1>),
) -> Outcome {
    get(call, out, |env| Ok(chain(env, this.0)?.description.desc()))
}
fn fullscreen_description(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_SWAP_CHAIN_FULLSCREEN_DESC>),
) -> Outcome {
    get(call, out, |env| Ok(chain(env, this.0)?.fullscreen))
}
fn hwnd(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<Handle64>)) -> Outcome {
    get(call, out, |env| chains::hwnd(env, this.0).map(wide_handle))
}
fn core_window(
    call: &mut Call<'_>,
    (this, _iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> Outcome {
    interface_out(call, out, |env| {
        Err(if chain(env, this.0)?.composition.is_some() {
            Error::InvalidCall
        } else {
            Error::NoInterface
        })
    })
}
fn temporary_mono(_: &mut Call<'_>, (_this,): (Interface,)) -> Outcome {
    Outcome::Return(0)
}
fn restrict_output(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    interface_out(call, out, |env| chains::restrict_output(env, this.0))
}

fn resize_buffers(
    call: &mut Call<'_>,
    (this, buffers, width, height, format, flags): (Interface, u32, u32, u32, i32, u32),
) -> Outcome {
    let env = &mut call.env();
    chains::resize_buffers(env, this.0, buffers, [width, height], format, flags)
}
fn resize_target(
    call: &mut Call<'_>,
    (this, mode): (Interface, GuestPtr64<DXGI_MODE_DESC>),
) -> Outcome {
    match given(call, this, mode) {
        Ok(mode) => chains::resize_target(&mut call.env(), this.0, mode),
        Err(error) => Outcome::Return(error.hresult()),
    }
}
fn containing_output(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    interface_out(call, out, |env| chains::containing_output(env, this.0))
}

fn statistics(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_FRAME_STATISTICS>),
) -> Outcome {
    get(call, out, |env| chains::statistics(env, this.0))
}
fn present_count(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    get(call, out, |env| Ok(chain(env, this.0)?.queue.count))
}

fn set_background(
    call: &mut Call<'_>,
    (this, color): (Interface, GuestPtr64<[f32; 4]>),
) -> Outcome {
    answer((|| {
        let color = given(call, this, color)?;
        chain_mut(&mut call.env(), this.0)?.background = color;
        Ok(())
    })())
}
fn background(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<[f32; 4]>)) -> Outcome {
    get(call, out, |env| Ok(chain(env, this.0)?.background))
}
fn set_rotation(call: &mut Call<'_>, (this, rotation): (Interface, u32)) -> Outcome {
    answer(chains::set_rotation(&mut call.env(), this.0, rotation))
}
fn rotation(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<i32>)) -> Outcome {
    get(call, out, |env| Ok(chain(env, this.0)?.rotation))
}

fn set_source_size(call: &mut Call<'_>, (this, width, height): (Interface, u32, u32)) -> Outcome {
    let env = &mut call.env();
    answer(chains::set_source_size(env, this.0, [width, height]))
}
fn source_size(
    call: &mut Call<'_>,
    (this, width, height): (Interface, GuestPtr64<u32>, GuestPtr64<u32>),
) -> Outcome {
    answer((|| {
        let [w, h] = chain(&call.env(), this.0)?.source;
        write(call, width, w)?;
        write(call, height, h)
    })())
}

fn set_latency(call: &mut Call<'_>, (this, latency): (Interface, u32)) -> Outcome {
    answer(chains::set_latency(&mut call.env(), this.0, latency))
}
fn latency(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    get(call, out, |env| chains::latency(env, this.0))
}
fn waitable(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    let handle = chains::waitable(&mut call.env(), this.0);
    Outcome::Return64(wide_handle(handle).0)
}

fn set_matrix(
    call: &mut Call<'_>,
    (this, matrix): (Interface, GuestPtr64<DXGI_MATRIX_3X2_F>),
) -> Outcome {
    let matrix = given(call, this, matrix);
    answer(matrix.and_then(|matrix| chains::set_matrix(&mut call.env(), this.0, matrix)))
}
fn matrix(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<DXGI_MATRIX_3X2_F>)) -> Outcome {
    get(call, out, |env| chains::matrix(env, this.0))
}

#[cfg(test)]
mod tests;
