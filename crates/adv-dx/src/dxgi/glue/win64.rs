//! Microsoft x64 entries for DXGI factories, adapters, outputs, swap chains,
//! and desktop duplication.
use super::*;
use crate::dxgi::object::Kind;
use crate::dxgi::ops::swap_chain::{self as chains, Destination, chain, chain_mut};
use crate::win64::{Call, Interface, entries, handle, wide_handle};
use adv_abi::guest::{GuestPtr64, Handle64};
#[cfg(feature = "gpu")]
use adv_abi::types::DXGI_OUTDUPL_FRAME_INFO;
use adv_abi::types::{DXGI_MATRIX_3X2_F, DXGI_OUTDUPL_DESC, DXGI_SAMPLE_DESC};
use adv_cpu::amd64::Access;
#[cfg(feature = "gpu")]
use adv_machine::Wait;

/// Where a caller wants an interface pointer.
type Output = GuestPtr64<u64>;

entries!(fn method_lookup {
    "IDXGIFactory7" {
        QueryInterface => query_object,
        AddRef => add_ref,
        Release => release_object,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetPrivateData => get_private,
        GetParent => parent_object,
        EnumAdapters => enum_adapters,
        MakeWindowAssociation => associate_window,
        GetWindowAssociation => window_association,
        CreateSwapChain => create,
        CreateSoftwareAdapter => software_adapter,
        EnumAdapters1 => enum_adapters,
        IsCurrent => yes,
        IsWindowedStereoEnabled => zero,
        CreateSwapChainForHwnd => create_for_window,
        CreateSwapChainForCoreWindow => create_for_core_window,
        GetSharedResourceAdapterLuid => shared_resource_luid,
        RegisterStereoStatusWindow => register_window(Notification::Stereo),
        RegisterStereoStatusEvent => register_event(Notification::Stereo),
        UnregisterStereoStatus => unregister_void(Notification::Stereo),
        RegisterOcclusionStatusWindow => register_window(Notification::Occlusion),
        RegisterOcclusionStatusEvent => register_event(Notification::Occlusion),
        UnregisterOcclusionStatus => unregister_void(Notification::Occlusion),
        CreateSwapChainForComposition => create_for_composition,
        GetCreationFlags => zero,
        EnumAdapterByLuid => enum_adapter_by_luid,
        EnumWarpAdapter => enum_warp,
        CheckFeatureSupport => factory_feature,
        EnumAdapterByGpuPreference => enum_adapter_by_preference,
        RegisterAdaptersChangedEvent => register_event(Notification::Adapters),
        UnregisterAdaptersChangedEvent => unregister_result(Notification::Adapters),
    }
    "IDXGIAdapter4" {
        QueryInterface => query_object,
        AddRef => add_ref,
        Release => release_object,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetPrivateData => get_private,
        GetParent => parent_object,
        EnumOutputs => enum_outputs,
        GetDesc => adapter_desc,
        CheckInterfaceSupport => check_interface,
        GetDesc1 => adapter_desc1,
        GetDesc2 => adapter_desc2,
        RegisterHardwareContentProtectionTeardownStatusEvent => register_event(Notification::ContentProtection),
        UnregisterHardwareContentProtectionTeardownStatus => unregister_void(Notification::ContentProtection),
        QueryVideoMemoryInfo => video_memory,
        SetVideoMemoryReservation => reserve_memory,
        RegisterVideoMemoryBudgetChangeNotificationEvent => register_event(Notification::MemoryBudget),
        UnregisterVideoMemoryBudgetChangeNotification => unregister_void(Notification::MemoryBudget),
        GetDesc3 => adapter_desc2,
    }
    "IDXGIOutput6" {
        QueryInterface => query_object,
        AddRef => add_ref,
        Release => release_object,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetPrivateData => get_private,
        GetParent => parent_object,
        GetDesc => output_desc,
        GetDisplayModeList => mode_list,
        FindClosestMatchingMode => closest_mode,
        WaitForVBlank => wait_vblank,
        TakeOwnership => take_ownership,
        ReleaseOwnership => release_ownership,
        GetGammaControlCapabilities => gamma_caps,
        SetGammaControl => set_gamma,
        GetGammaControl => get_gamma,
        SetDisplaySurface => set_surface,
        GetDisplaySurfaceData => get_surface(DeviceOperation::GetDisplaySurfaceData),
        GetFrameStatistics => output_statistics,
        GetDisplayModeList1 => mode_list1,
        FindClosestMatchingMode1 => closest_mode1,
        GetDisplaySurfaceData1 => get_surface(DeviceOperation::GetDisplaySurfaceData1),
        DuplicateOutput => duplicate_output,
        SupportsOverlays => zero,
        CheckOverlaySupport => overlay_support,
        CheckOverlayColorSpaceSupport => overlay_color_space_support,
        DuplicateOutput1 => duplicate_output1,
        GetDesc1 => output_desc1,
        CheckHardwareCompositionSupport => composition_support,
    }
    "IDXGIOutputDuplication" {
        QueryInterface => query_object,
        AddRef => add_ref,
        Release => release_object,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetPrivateData => get_private,
        GetParent => parent_object,
        GetDesc => duplication_desc,
        AcquireNextFrame => acquire_next_frame,
        GetFrameDirtyRects => dirty_rects,
        GetFrameMoveRects => move_rects,
        GetFramePointerShape => pointer_shape,
        MapDesktopSurface => map_desktop,
        UnMapDesktopSurface => unmap_desktop,
        ReleaseFrame => release_frame,
    }
    "IDXGISwapChain2" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_object,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetPrivateData => get_private,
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
    match name {
        "CreateDXGIFactory" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_factory(call, FactoryOrigin::Legacy, arguments))
        }),
        "CreateDXGIFactory1" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_factory(call, FactoryOrigin::Version1, arguments))
        }),
        "CreateDXGIFactory2" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_factory2(call, arguments))
        }),
        _ => method_lookup(name),
    }
}

fn create_factory(
    call: &mut Call<'_>,
    origin: FactoryOrigin,
    (iid, out): (GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = read(call, iid);
    interface_out(call, out, |env| ops::create_factory(env, origin, iid?))
}

fn create_factory2(
    call: &mut Call<'_>,
    (flags, iid, out): (u32, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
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

/// `DXGI_ADAPTER_DESC` with 64-bit `SIZE_T` memory sizes.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct AdapterDesc64 {
    description: [u16; 128],
    vendor_id: u32,
    device_id: u32,
    sub_sys_id: u32,
    revision: u32,
    dedicated_video_memory: u64,
    dedicated_system_memory: u64,
    shared_system_memory: u64,
    adapter_luid: LUID,
}

impl From<DXGI_ADAPTER_DESC2> for AdapterDesc64 {
    fn from(desc: DXGI_ADAPTER_DESC2) -> Self {
        Self {
            description: desc.Description,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            sub_sys_id: desc.SubSysId,
            revision: desc.Revision,
            dedicated_video_memory: u64::from(desc.DedicatedVideoMemory),
            dedicated_system_memory: u64::from(desc.DedicatedSystemMemory),
            shared_system_memory: u64::from(desc.SharedSystemMemory),
            adapter_luid: desc.AdapterLuid,
        }
    }
}

/// `DXGI_ADAPTER_DESC1` with 64-bit `SIZE_T` fields and trailing alignment.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct AdapterDesc1_64 {
    base: AdapterDesc64,
    flags: u32,
    _padding: u32,
}

/// `DXGI_ADAPTER_DESC2` and `DXGI_ADAPTER_DESC3` with 64-bit `SIZE_T` fields.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct AdapterDesc2_64 {
    base: AdapterDesc64,
    flags: u32,
    graphics_preemption: i32,
    compute_preemption: i32,
    _padding: u32,
}

/// `DXGI_OUTPUT_DESC` with a 64-bit `HMONITOR`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct OutputDesc64 {
    device_name: [u16; 32],
    desktop_coordinates: RECT,
    attached_to_desktop: i32,
    rotation: i32,
    monitor: Handle64,
}

impl From<DXGI_OUTPUT_DESC> for OutputDesc64 {
    fn from(desc: DXGI_OUTPUT_DESC) -> Self {
        Self {
            device_name: desc.DeviceName,
            desktop_coordinates: desc.DesktopCoordinates,
            attached_to_desktop: desc.AttachedToDesktop,
            rotation: desc.Rotation,
            monitor: wide_handle(desc.Monitor),
        }
    }
}

/// `DXGI_OUTPUT_DESC1` with a 64-bit `HMONITOR`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct OutputDesc1_64 {
    base: OutputDesc64,
    bits_per_color: u32,
    color_space: i32,
    red_primary: [f32; 2],
    green_primary: [f32; 2],
    blue_primary: [f32; 2],
    white_point: [f32; 2],
    min_luminance: f32,
    max_luminance: f32,
    max_full_frame_luminance: f32,
    _padding: u32,
}

impl From<DXGI_OUTPUT_DESC1> for OutputDesc1_64 {
    fn from(desc: DXGI_OUTPUT_DESC1) -> Self {
        Self {
            base: OutputDesc64 {
                device_name: desc.DeviceName,
                desktop_coordinates: desc.DesktopCoordinates,
                attached_to_desktop: desc.AttachedToDesktop,
                rotation: desc.Rotation,
                monitor: wide_handle(desc.Monitor),
            },
            bits_per_color: desc.BitsPerColor,
            color_space: desc.ColorSpace,
            red_primary: desc.RedPrimary,
            green_primary: desc.GreenPrimary,
            blue_primary: desc.BluePrimary,
            white_point: desc.WhitePoint,
            min_luminance: desc.MinLuminance,
            max_luminance: desc.MaxLuminance,
            max_full_frame_luminance: desc.MaxFullFrameLuminance,
            _padding: 0,
        }
    }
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

fn writable<T>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<(), Error> {
    call.check(at, Access::Write)
        .map_err(|_| Error::InvalidCall)
}

fn answer(result: Result<(), Error>) -> ServiceOutcome {
    super::call_service(|| result)
}

/// Write what `value` reads from the receiver, once it proves to be one.
fn get<T: Pod>(
    call: &mut Call<'_>,
    out: GuestPtr64<T>,
    value: impl FnOnce(&mut ServiceEnv<'_>) -> Result<T, Error>,
) -> ServiceOutcome {
    let value = value(&mut call.env());
    answer(value.and_then(|value| write(call, out, value)))
}

/// Clear `out`, then fill it with the interface `make` returns.
fn interface_out(
    call: &mut Call<'_>,
    out: Output,
    make: impl FnOnce(&mut ServiceEnv<'_>) -> Result<u32, Error>,
) -> ServiceOutcome {
    if let Err(error) = write(call, out, 0) {
        return ServiceOutcome::Return(error.hresult());
    }
    get(call, out, |env| make(env).map(u64::from))
}

/// Release any 64-bit guest private-data interfaces, then any host interfaces.
fn release_all(
    call: &mut Call<'_>,
    mut interfaces64: Vec<u64>,
    interfaces32: Vec<u32>,
    result: u32,
) -> ServiceOutcome {
    match interfaces64.pop() {
        Some(pointer) => call
            .call_interface(pointer, 2, move |call, _| {
                release_all(call, interfaces64, interfaces32, result)
            })
            .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidCall.hresult())),
        None => ops::release_interfaces(&mut call.env(), interfaces32, result),
    }
}

fn release_object(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let (refs, interfaces32, interfaces64) = ops::destroy64(&mut call.env(), this.0);
    release_all(call, interfaces64, interfaces32, refs)
}

fn query_object(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    if let Err(error) = ops::object(&call.env(), this.0) {
        return ServiceOutcome::Return(error.hresult());
    }
    let iid = read(call, iid);
    interface_out(call, out, |env| ops::query(env, this.0, iid?))
}

fn parent_object(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    if let Err(error) = ops::object(&call.env(), this.0) {
        return ServiceOutcome::Return(error.hresult());
    }
    let iid = read(call, iid);
    interface_out(call, out, |env| ops::parent(env, this.0, iid?))
}

fn finish_private64(
    call: &mut Call<'_>,
    result: Result<(u32, Option<u64>), Error>,
) -> ServiceOutcome {
    match result {
        Ok((code, Some(old))) => call
            .call_interface(old, 2, move |_, _| ServiceOutcome::Return(code))
            .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidCall.hresult())),
        Ok((code, None)) => ServiceOutcome::Return(code),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn set_private(
    call: &mut Call<'_>,
    (this, name, size, data): (Interface, GuestPtr64<Iid>, u32, GuestPtr64<u8>),
) -> ServiceOutcome {
    let parsed: Result<(Iid, Option<PrivateData>), Error> = (|| {
        ops::object(&call.env(), this.0)?;
        let iid = read(call, name)?;
        if data.is_null() {
            return Ok((iid, None));
        }
        let bytes = call
            .array(data, u64::from(size))
            .map_err(|_| Error::InvalidCall)?;
        Ok((iid, Some(PrivateData::Bytes(bytes))))
    })();
    match parsed {
        Ok((iid, value)) => {
            let result = ops::swap_private64(&mut call.env(), this.0, iid, value);
            finish_private64(call, result)
        }
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn set_private_interface(
    call: &mut Call<'_>,
    (this, name, unknown): (Interface, GuestPtr64<Iid>, u64),
) -> ServiceOutcome {
    let parsed: Result<Iid, Error> = (|| {
        ops::object(&call.env(), this.0)?;
        read(call, name)
    })();
    let iid = match parsed {
        Ok(iid) => iid,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    if unknown == 0 {
        let result = ops::swap_private64(&mut call.env(), this.0, iid, None);
        return finish_private64(call, result);
    }
    call.call_interface(unknown, 1, move |call, _| {
        let result = ops::swap_private64(
            &mut call.env(),
            this.0,
            iid,
            Some(PrivateData::Interface64(unknown)),
        );
        match result {
            Ok((code, old)) => finish_private64(call, Ok((code, old))),
            Err(error) => call
                .call_interface(unknown, 2, move |_, _| {
                    ServiceOutcome::Return(error.hresult())
                })
                .unwrap_or_else(|_| ServiceOutcome::Return(error.hresult())),
        }
    })
    .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidCall.hresult()))
}

fn get_private(
    call: &mut Call<'_>,
    (this, name, size, output): (Interface, GuestPtr64<Iid>, GuestPtr64<u32>, GuestPtr64<u8>),
) -> ServiceOutcome {
    enum Retained {
        None,
        Host(u32),
        Guest(u64),
    }
    let copied = (|| {
        ops::object(&call.env(), this.0)?;
        let iid = read(call, name)?;
        let value = ops::private(&call.env(), this.0, iid)?;
        let capacity = read(call, size)?;
        let length = match &value {
            PrivateData::Bytes(bytes) => bytes.len() as u32,
            PrivateData::Interface(_) | PrivateData::Interface64(_) => 8,
        };
        write(call, size, length)?;
        if output.is_null() {
            return Ok(Retained::None);
        }
        if capacity < length {
            return Err(Error::MoreData);
        }
        match value {
            PrivateData::Bytes(bytes) => {
                call.write_bytes(output, &bytes)
                    .map_err(|_| Error::InvalidCall)?;
                Ok(Retained::None)
            }
            PrivateData::Interface(pointer) => {
                write(call, output.cast::<u64>(), u64::from(pointer))?;
                Ok(Retained::Host(pointer))
            }
            PrivateData::Interface64(pointer) => {
                write(call, output.cast::<u64>(), pointer)?;
                Ok(Retained::Guest(pointer))
            }
        }
    })();
    match copied {
        Ok(Retained::None) => ServiceOutcome::Return(0),
        Ok(Retained::Host(pointer)) => ops::retain_private(&mut call.env(), pointer),
        Ok(Retained::Guest(pointer)) => call
            .call_interface(pointer, 1, |_, _| ServiceOutcome::Return(0))
            .unwrap_or_else(|_| ServiceOutcome::Return(Error::InvalidCall.hresult())),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn yes(_: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(1)
}

fn zero(_: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn enum_adapters(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, Output),
) -> ServiceOutcome {
    interface_out(call, out, |env| {
        ops::enum_adapter(env, this.0, ops::adapter_at(index)?)
    })
}

fn enum_adapter_by_luid(
    call: &mut Call<'_>,
    (this, luid, iid, out): (Interface, u64, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = read(call, iid);
    interface_out(call, out, |env| {
        let adapter = ops::adapter_by_luid(env, luid);
        ops::enum_adapter_as(env, this.0, adapter, iid?)
    })
}

fn enum_warp(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = read(call, iid);
    interface_out(call, out, |env| {
        ops::enum_adapter_as(env, this.0, Ok(Adapter::Software), iid?)
    })
}

fn enum_adapter_by_preference(
    call: &mut Call<'_>,
    (this, index, preference, iid, out): (Interface, u32, u32, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = read(call, iid);
    interface_out(call, out, |env| {
        let adapter = ops::adapter_by_preference(index, preference);
        ops::enum_adapter_as(env, this.0, adapter, iid?)
    })
}

fn associate_window(
    call: &mut Call<'_>,
    (this, window, flags): (Interface, Handle64, u32),
) -> ServiceOutcome {
    let window = if window.0 == 0 { 0 } else { handle(window) };
    answer(ops::associate_window(
        &mut call.env(),
        this.0,
        window,
        flags,
    ))
}

fn window_association(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<Handle64>),
) -> ServiceOutcome {
    get(call, out, |env| ops::window(env, this.0).map(wide_handle))
}

fn software_adapter(
    call: &mut Call<'_>,
    (this, module, out): (Interface, Handle64, Output),
) -> ServiceOutcome {
    interface_out(call, out, |env| {
        ops::check_factory(env, this.0)?;
        Err(if module.0 == 0 {
            Error::InvalidCall
        } else {
            adv_abi::warn_unavailable_service(
                env,
                "IDXGIFactory::CreateSoftwareAdapter",
                "guest software rasterizer DLLs are outside the adapter set",
            );
            Error::Unsupported
        })
    })
}

fn factory_feature(
    call: &mut Call<'_>,
    (this, feature, data, size): (Interface, i32, GuestPtr64<u32>, u32),
) -> ServiceOutcome {
    answer((|| {
        ops::check_factory(&call.env(), this.0)?;
        if feature != 0 || size != 4 {
            return Err(Error::InvalidArgument);
        }
        write(call, data, 0u32)
    })())
}

fn shared_resource_luid(
    call: &mut Call<'_>,
    (this, resource, out): (Interface, Handle64, GuestPtr64<LUID>),
) -> ServiceOutcome {
    if let Err(error) = writable(call, out) {
        return ServiceOutcome::Return(error.hresult());
    }
    if resource.0 == 0 {
        return ServiceOutcome::Return(Error::InvalidCall.hresult());
    }
    let handle = handle(resource);
    let result = {
        let env = &call.env();
        if let Err(error) = ops::check_factory(env, this.0) {
            return ServiceOutcome::Return(error.hresult());
        }
        let Some(services) = env.ext.try_get::<crate::dxgi::swap::Services>() else {
            return ops::device_unavailable(DeviceOperation::GetSharedResourceAdapterLuid);
        };
        services.buffers.shared_adapter(env, handle).map(|adapter| {
            let info = &env.ext.get::<State>().provider.adapter;
            adapter.description(info).AdapterLuid
        })
    };
    answer(result.and_then(|luid| write(call, out, luid)))
}

fn register_window(
    call: &mut Call<'_>,
    kind: Notification,
    (this, window, _msg, cookie): (Interface, Handle64, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        writable(call, cookie)?;
        let handle = if window.0 == 0 { 0 } else { handle(window) };
        let value = ops::register_notification(&mut call.env(), this.0, kind, handle, true)?;
        write(call, cookie, value)
    })())
}

fn register_event(
    call: &mut Call<'_>,
    kind: Notification,
    (this, event, cookie): (Interface, Handle64, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        writable(call, cookie)?;
        let handle = if event.0 == 0 { 0 } else { handle(event) };
        let value = ops::register_notification(&mut call.env(), this.0, kind, handle, false)?;
        write(call, cookie, value)
    })())
}

fn unregister_void(
    call: &mut Call<'_>,
    kind: Notification,
    (this, cookie): (Interface, u32),
) -> ServiceOutcome {
    let _ = ops::unregister_notification(&mut call.env(), this.0, kind, cookie);
    ServiceOutcome::Return(0)
}

fn unregister_result(
    call: &mut Call<'_>,
    kind: Notification,
    (this, cookie): (Interface, u32),
) -> ServiceOutcome {
    answer(ops::unregister_notification(
        &mut call.env(),
        this.0,
        kind,
        cookie,
    ))
}

fn enum_outputs(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, Output),
) -> ServiceOutcome {
    interface_out(call, out, |env| ops::enum_output(env, this.0, index))
}

fn adapter_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<AdapterDesc64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        ops::adapter_desc(env, this.0).map(AdapterDesc64::from)
    })
}

fn adapter_desc1(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<AdapterDesc1_64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let desc = ops::adapter_desc(env, this.0)?;
        Ok(AdapterDesc1_64 {
            base: desc.into(),
            flags: desc.Flags,
            _padding: 0,
        })
    })
}

fn adapter_desc2(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<AdapterDesc2_64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let desc = ops::adapter_desc(env, this.0)?;
        Ok(AdapterDesc2_64 {
            base: desc.into(),
            flags: desc.Flags,
            graphics_preemption: desc.GraphicsPreemptionGranularity,
            compute_preemption: desc.ComputePreemptionGranularity,
            _padding: 0,
        })
    })
}

fn check_interface(
    call: &mut Call<'_>,
    (this, iid, version): (Interface, GuestPtr64<Iid>, GuestPtr64<u64>),
) -> ServiceOutcome {
    answer((|| {
        ops::adapter(&call.env(), this.0)?;
        let iid = read(call, iid)?;
        let umd = ops::interface_support(&call.env(), this.0, iid)?;
        if !version.is_null() {
            write(call, version, umd)?;
        }
        Ok(())
    })())
}

fn video_memory(
    call: &mut Call<'_>,
    (this, node, segment, out): (
        Interface,
        u32,
        u32,
        GuestPtr64<DXGI_QUERY_VIDEO_MEMORY_INFO>,
    ),
) -> ServiceOutcome {
    get(call, out, |env| {
        ops::video_memory(env, this.0, node, segment)
    })
}

fn reserve_memory(
    call: &mut Call<'_>,
    (this, node, segment, amount): (Interface, u32, u32, u64),
) -> ServiceOutcome {
    answer(ops::reserve_memory(
        &call.env(),
        this.0,
        node,
        segment,
        amount,
    ))
}

fn output_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<OutputDesc64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        Ok(ops::output_display(env, this.0)?.description().into())
    })
}

fn output_desc1(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<OutputDesc1_64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        Ok(ops::output_display(env, this.0)?.description1().into())
    })
}

fn mode_list(
    call: &mut Call<'_>,
    (this, format, flags, count, out): (
        Interface,
        i32,
        u32,
        GuestPtr64<u32>,
        GuestPtr64<DXGI_MODE_DESC>,
    ),
) -> ServiceOutcome {
    answer((|| {
        let request = ModeRequest::new(format, flags, false)?;
        let modes = ops::mode_list(&call.env(), this.0, request)?;
        let needed = modes.len() as u32;
        let capacity = if out.is_null() { 0 } else { read(call, count)? };
        write(call, count, needed)?;
        if out.is_null() {
            return Ok(());
        }
        if capacity < needed {
            return Err(Error::MoreData);
        }
        if modes.is_empty() {
            return Ok(());
        }
        let base: Vec<DXGI_MODE_DESC> = modes.into_iter().map(desc::base_mode).collect();
        call.write_bytes(out.cast(), bytemuck::cast_slice(&base))
            .map_err(|_| Error::InvalidCall)
    })())
}

fn mode_list1(
    call: &mut Call<'_>,
    (this, format, flags, count, out): (
        Interface,
        i32,
        u32,
        GuestPtr64<u32>,
        GuestPtr64<DXGI_MODE_DESC1>,
    ),
) -> ServiceOutcome {
    answer((|| {
        let request = ModeRequest::new(format, flags, true)?;
        let modes = ops::mode_list(&call.env(), this.0, request)?;
        let needed = modes.len() as u32;
        let capacity = if out.is_null() { 0 } else { read(call, count)? };
        write(call, count, needed)?;
        if out.is_null() {
            return Ok(());
        }
        if capacity < needed {
            return Err(Error::MoreData);
        }
        if modes.is_empty() {
            return Ok(());
        }
        call.write_bytes(out.cast(), bytemuck::cast_slice(&modes))
            .map_err(|_| Error::InvalidCall)
    })())
}

fn closest_mode(
    call: &mut Call<'_>,
    (this, input, out, _device): (
        Interface,
        GuestPtr64<DXGI_MODE_DESC>,
        GuestPtr64<DXGI_MODE_DESC>,
        Interface,
    ),
) -> ServiceOutcome {
    answer((|| {
        ops::output_display(&call.env(), this.0)?;
        let input = read(call, input)?;
        let mode = DXGI_MODE_DESC1 {
            Width: input.Width,
            Height: input.Height,
            RefreshRate: input.RefreshRate,
            Format: input.Format,
            ScanlineOrdering: input.ScanlineOrdering,
            Scaling: input.Scaling,
            Stereo: 0,
        };
        let matched = ops::closest(&call.env(), this.0, desc::closest_request(mode)?)?;
        write(call, out, desc::base_mode(matched))
    })())
}

fn closest_mode1(
    call: &mut Call<'_>,
    (this, input, out, _device): (
        Interface,
        GuestPtr64<DXGI_MODE_DESC1>,
        GuestPtr64<DXGI_MODE_DESC1>,
        Interface,
    ),
) -> ServiceOutcome {
    answer((|| {
        ops::output_display(&call.env(), this.0)?;
        let request = desc::closest_request(read(call, input)?)?;
        let matched = ops::closest(&call.env(), this.0, request)?;
        write(call, out, matched)
    })())
}

fn wait_vblank(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ops::wait_vblank(&mut call.env(), this.0)
}

fn has_devices(env: &ServiceEnv<'_>) -> bool {
    env.ext.get::<State>().provider.devices.is_some()
}

fn take_ownership(
    call: &mut Call<'_>,
    (this, device, exclusive): (Interface, Interface, i32),
) -> ServiceOutcome {
    let env = &mut call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::TakeOwnership);
    }
    super::call_service(|| output::take_ownership(env, this.0, device.0, exclusive != 0))
}

fn release_ownership(call: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    let env = &mut call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::ReleaseOwnership);
    }
    output::release_ownership(env)
}

fn gamma_caps(
    call: &mut Call<'_>,
    (_this, out): (Interface, GuestPtr64<DXGI_GAMMA_CONTROL_CAPABILITIES>),
) -> ServiceOutcome {
    if let Err(error) = writable(call, out) {
        return ServiceOutcome::Return(error.hresult());
    }
    let env = &call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::GetGammaControlCapabilities);
    }
    let result = output::gamma_caps(env);
    answer(result.and_then(|(caps, written)| {
        call.write_bytes(out.cast(), &bytemuck::bytes_of(&caps)[..written])
            .map_err(|_| Error::InvalidCall)
    }))
}

fn set_gamma(
    call: &mut Call<'_>,
    (_this, gamma): (Interface, GuestPtr64<DXGI_GAMMA_CONTROL>),
) -> ServiceOutcome {
    let gamma = match read(call, gamma) {
        Ok(gamma) => gamma,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    let env = &mut call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::SetGammaControl);
    }
    super::call_service(|| output::set_gamma(env, gamma))
}

fn get_gamma(
    call: &mut Call<'_>,
    (_this, out): (Interface, GuestPtr64<DXGI_GAMMA_CONTROL>),
) -> ServiceOutcome {
    if let Err(error) = writable(call, out) {
        return ServiceOutcome::Return(error.hresult());
    }
    let env = &call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::GetGammaControl);
    }
    let result = output::get_gamma(env);
    answer(result.and_then(|gamma| write(call, out, gamma)))
}

fn set_surface(call: &mut Call<'_>, (this, surface): (Interface, Interface)) -> ServiceOutcome {
    if surface.0 == 0 {
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    let env = &mut call.env();
    if !has_devices(env) {
        return ops::device_unavailable(DeviceOperation::SetDisplaySurface);
    }
    output::set_display_surface(env, this.0, surface.0)
}

fn get_surface(
    call: &mut Call<'_>,
    operation: DeviceOperation,
    (_this, surface): (Interface, Interface),
) -> ServiceOutcome {
    if surface.0 == 0 {
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    let env = &mut call.env();
    if !has_devices(env) {
        return ops::device_unavailable(operation);
    }
    #[cfg(feature = "gpu")]
    return super::call_service(|| output::display_surface(env, surface.0));
    #[cfg(not(feature = "gpu"))]
    ops::device_unavailable(operation)
}

fn output_statistics(
    call: &mut Call<'_>,
    (_this, out): (Interface, GuestPtr64<DXGI_FRAME_STATISTICS>),
) -> ServiceOutcome {
    answer((|| {
        writable(call, out)?;
        Err(Error::FrameStatisticsDisjoint)
    })())
}

fn duplicate_output(
    call: &mut Call<'_>,
    (this, device, out): (Interface, Interface, Output),
) -> ServiceOutcome {
    if let Err(error) = write(call, out, 0) {
        return ServiceOutcome::Return(error.hresult());
    }
    if device.0 == 0 {
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    if !has_devices(&call.env()) {
        return ops::device_unavailable(DeviceOperation::DuplicateOutput);
    }
    get(call, out, |env| {
        output::create_duplication(env, this.0, device.0, 87).map(u64::from)
    })
}

fn duplicate_output1(
    call: &mut Call<'_>,
    (this, device, flags, count, formats, out): (
        Interface,
        Interface,
        u32,
        u32,
        GuestPtr64<i32>,
        Output,
    ),
) -> ServiceOutcome {
    if let Err(error) = write(call, out, 0) {
        return ServiceOutcome::Return(error.hresult());
    }
    if device.0 == 0 {
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    let formats = match call.array(formats, u64::from(count)) {
        Ok(formats) => formats,
        Err(_) => return ServiceOutcome::Return(Error::InvalidArgument.hresult()),
    };
    if !has_devices(&call.env()) {
        return ops::device_unavailable(DeviceOperation::DuplicateOutput1);
    }
    get(call, out, |env| {
        let format = output::select_duplication_format(flags, &formats)?;
        output::create_duplication(env, this.0, device.0, format).map(u64::from)
    })
}

fn overlay_support(
    call: &mut Call<'_>,
    (_this, _format, device, flags): (Interface, i32, Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        writable(call, flags)?;
        if device.0 == 0 {
            return Err(Error::InvalidArgument);
        }
        Err(Error::Unsupported)
    })())
}

fn overlay_color_space_support(
    call: &mut Call<'_>,
    (_this, _format, _color_space, device, flags): (
        Interface,
        i32,
        i32,
        Interface,
        GuestPtr64<u32>,
    ),
) -> ServiceOutcome {
    answer((|| {
        writable(call, flags)?;
        if device.0 == 0 {
            return Err(Error::InvalidArgument);
        }
        Err(Error::Unsupported)
    })())
}

fn composition_support(
    call: &mut Call<'_>,
    (_this, flags): (Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer(write(call, flags, 0u32))
}

fn duplication_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_OUTDUPL_DESC>),
) -> ServiceOutcome {
    let desc = ops::object(&call.env(), this.0).ok().and_then(|object| {
        let Kind::Duplication(duplicate) = &object.kind else {
            return None;
        };
        Some(DXGI_OUTDUPL_DESC {
            ModeDesc: duplicate.mode,
            Rotation: 1,
            DesktopImageInSystemMemory: 0,
        })
    });
    if let Some(desc) = desc {
        let _ = write(call, out, desc);
    }
    ServiceOutcome::Return(0)
}

#[cfg(not(feature = "gpu"))]
fn acquire_next_frame(
    _: &mut Call<'_>,
    (_this, _timeout, _info, _out): (Interface, u32, GuestPtr64<u8>, Output),
) -> ServiceOutcome {
    ServiceOutcome::Return(Error::Unsupported.hresult())
}

#[cfg(feature = "gpu")]
fn acquire_next_frame(
    call: &mut Call<'_>,
    (this, timeout, info, out): (Interface, u32, GuestPtr64<DXGI_OUTDUPL_FRAME_INFO>, Output),
) -> ServiceOutcome {
    if writable(call, info).is_err() || write(call, out, 0).is_err() {
        return ServiceOutcome::Return(Error::InvalidArgument.hresult());
    }
    let env = &mut call.env();
    let deadline =
        (timeout != u32::MAX).then(|| env.services.clock.now_us() + u64::from(timeout) * 1000);
    acquire_frame64(env, this.0, deadline, info, out)
}

#[cfg(feature = "gpu")]
fn acquire_frame64(
    env: &mut ServiceEnv<'_>,
    this: u32,
    deadline: Option<u64>,
    info: GuestPtr64<DXGI_OUTDUPL_FRAME_INFO>,
    out: Output,
) -> ServiceOutcome {
    let result: Result<bool, Error> = (|| {
        let Some((frame_info, resource, captured)) = output::try_acquire_frame(env, this)? else {
            return Ok(false);
        };
        env.vm
            .mem_mut()
            .write(info.addr(), bytemuck::bytes_of(&frame_info))
            .map_err(|_| Error::InvalidCall)?;
        env.vm
            .mem_mut()
            .write(out.addr(), &u64::from(resource).to_le_bytes())
            .map_err(|_| Error::InvalidCall)?;
        output::finish_acquire_frame(env, this, captured)?;
        Ok(true)
    })();
    match result {
        Ok(true) => ServiceOutcome::Return(0),
        Ok(false) => {
            let now = env.services.clock.now_us();
            if deadline.is_some_and(|deadline| deadline <= now) {
                return ServiceOutcome::Return(Error::WaitTimeout.hresult());
            }
            let next = deadline.map_or(now + 1000, |deadline| deadline.min(now + 1000));
            env.services.mark_exact_deadline();
            ServiceOutcome::block(Wait::Until(next), move |env, _| {
                acquire_frame64(env, this, deadline, info, out)
            })
        }
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn dirty_rects(
    call: &mut Call<'_>,
    (this, size, buffer, required): (Interface, u32, GuestPtr64<RECT>, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        let mode = output::held(&call.env(), this.0)?;
        if buffer.is_null() {
            return Err(Error::InvalidArgument);
        }
        write(call, required, size_of::<RECT>() as u32)?;
        if size < size_of::<RECT>() as u32 {
            return Err(Error::MoreData);
        }
        write(
            call,
            buffer,
            RECT {
                left: 0,
                top: 0,
                right: mode.Width as i32,
                bottom: mode.Height as i32,
            },
        )
    })())
}

fn move_rects(
    call: &mut Call<'_>,
    (this, _size, buffer, required): (Interface, u32, GuestPtr64<u8>, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        output::held(&call.env(), this.0)?;
        if buffer.is_null() {
            return Err(Error::InvalidArgument);
        }
        write(call, required, 0u32)
    })())
}

fn pointer_shape(
    call: &mut Call<'_>,
    (this, _size, buffer, required, info): (
        Interface,
        u32,
        GuestPtr64<u8>,
        GuestPtr64<u32>,
        GuestPtr64<u8>,
    ),
) -> ServiceOutcome {
    answer((|| {
        output::held(&call.env(), this.0)?;
        if buffer.is_null() || info.is_null() {
            return Err(Error::InvalidArgument);
        }
        write(call, required, 0u32)
    })())
}

fn map_desktop(call: &mut Call<'_>, (this, _rect): (Interface, GuestPtr64<u8>)) -> ServiceOutcome {
    answer((|| {
        output::held(&call.env(), this.0)?;
        Err(Error::Unsupported)
    })())
}

fn unmap_desktop(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    answer((|| {
        output::duplication(&call.env(), this.0)?;
        Err(Error::InvalidCall)
    })())
}

fn release_frame(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    answer((|| {
        output::held(&call.env(), this.0)?;
        output::duplication_mut(&mut call.env(), this.0)?.held = false;
        Ok(())
    })())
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
) -> ServiceOutcome {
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
) -> ServiceOutcome {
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
) -> ServiceOutcome {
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
) -> ServiceOutcome {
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

fn query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| ops::query(env, this.0, iid?))
}
fn add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(ops::add_ref(&mut call.env(), this.0))
}
fn parent(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| ops::parent(env, this.0, iid?))
}
fn device(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| chains::device(env, this.0, iid?))
}
fn buffer(
    call: &mut Call<'_>,
    (this, index, iid, out): (Interface, u32, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let iid = given(call, this, iid);
    interface_out(call, out, |env| chains::buffer(env, this.0, index, iid?))
}

fn present(call: &mut Call<'_>, (this, interval, flags): (Interface, u32, u32)) -> ServiceOutcome {
    chains::present(&mut call.env(), this.0, interval, flags)
}
fn present1(
    call: &mut Call<'_>,
    (this, interval, flags, parameters): (Interface, u32, u32, GuestPtr64<PresentParameters64>),
) -> ServiceOutcome {
    match given(call, this, parameters) {
        Ok(_) => present(call, (this, interval, flags)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn set_fullscreen(
    call: &mut Call<'_>,
    (this, full, target): (Interface, i32, Interface),
) -> ServiceOutcome {
    let env = &mut call.env();
    answer(chains::change_fullscreen(env, this.0, full != 0, target.0))
}
fn fullscreen(
    call: &mut Call<'_>,
    (this, status, target): (Interface, GuestPtr64<i32>, Output),
) -> ServiceOutcome {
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
) -> ServiceOutcome {
    get(call, out, |env| {
        Ok(chains::legacy_description(chain(env, this.0)?).into())
    })
}
fn description1(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_SWAP_CHAIN_DESC1>),
) -> ServiceOutcome {
    get(call, out, |env| Ok(chain(env, this.0)?.description.desc()))
}
fn fullscreen_description(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_SWAP_CHAIN_FULLSCREEN_DESC>),
) -> ServiceOutcome {
    get(call, out, |env| Ok(chain(env, this.0)?.fullscreen))
}
fn hwnd(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<Handle64>)) -> ServiceOutcome {
    get(call, out, |env| chains::hwnd(env, this.0).map(wide_handle))
}
fn core_window(
    call: &mut Call<'_>,
    (this, _iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    interface_out(call, out, |env| {
        Err(if chain(env, this.0)?.composition.is_some() {
            Error::InvalidCall
        } else {
            Error::NoInterface
        })
    })
}
fn temporary_mono(_: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}
fn restrict_output(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    interface_out(call, out, |env| chains::restrict_output(env, this.0))
}

fn resize_buffers(
    call: &mut Call<'_>,
    (this, buffers, width, height, format, flags): (Interface, u32, u32, u32, i32, u32),
) -> ServiceOutcome {
    let env = &mut call.env();
    chains::resize_buffers(env, this.0, buffers, [width, height], format, flags)
}
fn resize_target(
    call: &mut Call<'_>,
    (this, mode): (Interface, GuestPtr64<DXGI_MODE_DESC>),
) -> ServiceOutcome {
    match given(call, this, mode) {
        Ok(mode) => chains::resize_target(&mut call.env(), this.0, mode),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}
fn containing_output(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    interface_out(call, out, |env| chains::containing_output(env, this.0))
}

fn statistics(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_FRAME_STATISTICS>),
) -> ServiceOutcome {
    get(call, out, |env| chains::statistics(env, this.0))
}
fn present_count(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> ServiceOutcome {
    get(call, out, |env| Ok(chain(env, this.0)?.queue.count))
}

fn set_background(
    call: &mut Call<'_>,
    (this, color): (Interface, GuestPtr64<[f32; 4]>),
) -> ServiceOutcome {
    answer((|| {
        let color = given(call, this, color)?;
        chain_mut(&mut call.env(), this.0)?.background = color;
        Ok(())
    })())
}
fn background(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<[f32; 4]>),
) -> ServiceOutcome {
    get(call, out, |env| Ok(chain(env, this.0)?.background))
}
fn set_rotation(call: &mut Call<'_>, (this, rotation): (Interface, u32)) -> ServiceOutcome {
    answer(chains::set_rotation(&mut call.env(), this.0, rotation))
}
fn rotation(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<i32>)) -> ServiceOutcome {
    get(call, out, |env| Ok(chain(env, this.0)?.rotation))
}

fn set_source_size(
    call: &mut Call<'_>,
    (this, width, height): (Interface, u32, u32),
) -> ServiceOutcome {
    let env = &mut call.env();
    answer(chains::set_source_size(env, this.0, [width, height]))
}
fn source_size(
    call: &mut Call<'_>,
    (this, width, height): (Interface, GuestPtr64<u32>, GuestPtr64<u32>),
) -> ServiceOutcome {
    answer((|| {
        let [w, h] = chain(&call.env(), this.0)?.source;
        write(call, width, w)?;
        write(call, height, h)
    })())
}

fn set_latency(call: &mut Call<'_>, (this, latency): (Interface, u32)) -> ServiceOutcome {
    answer(chains::set_latency(&mut call.env(), this.0, latency))
}
fn latency(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> ServiceOutcome {
    get(call, out, |env| chains::latency(env, this.0))
}
fn waitable(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let handle = chains::waitable(&mut call.env(), this.0);
    ServiceOutcome::Return64(wide_handle(handle).0)
}

fn set_matrix(
    call: &mut Call<'_>,
    (this, matrix): (Interface, GuestPtr64<DXGI_MATRIX_3X2_F>),
) -> ServiceOutcome {
    let matrix = given(call, this, matrix);
    answer(matrix.and_then(|matrix| chains::set_matrix(&mut call.env(), this.0, matrix)))
}
fn matrix(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<DXGI_MATRIX_3X2_F>),
) -> ServiceOutcome {
    get(call, out, |env| chains::matrix(env, this.0))
}

#[cfg(test)]
mod tests;
