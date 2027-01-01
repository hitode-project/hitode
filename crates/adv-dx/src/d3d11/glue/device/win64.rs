//! Microsoft x64 entries over the device's [`calls`].
#[cfg(feature = "gpu")]
use super::super::win64::read_wide_string;
use super::super::win64::{
    Output, add_ref, array, fill, get_private, optional, output, query, read, related, release,
    set_private, set_private_interface, write,
};
use super::{calls, *};
use crate::dxgi::SwapChainDesc64;
#[cfg(feature = "gpu")]
use crate::win64::handle;
use crate::win64::{Call, Entry, Interface, entries};
use adv_abi::guest::{GuestPtr64, Handle64, Usize64};
use adv_abi::types::{
    D3D11_COUNTER_INFO, D3D11_PACKED_MIP_DESC, D3D11_QUERY_DESC, D3D11_SO_DECLARATION_ENTRY,
    D3D11_TILE_SHAPE,
};

entries!(pub(in crate::d3d11::glue) fn method {
    "ID3D11Device2" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release,
        CreateBuffer => buffer,
        CreateTexture1D => texture_1d,
        CreateTexture2D => texture_2d,
        CreateTexture3D => texture_3d,
        CreateShaderResourceView => srv,
        CreateUnorderedAccessView => uav,
        CreateRenderTargetView => rtv,
        CreateDepthStencilView => dsv,
        CreateInputLayout => input_layout,
        CreateVertexShader => shader(Stage::Vertex, "ID3D11VertexShader"),
        CreateGeometryShader => shader(Stage::Geometry, "ID3D11GeometryShader"),
        CreateGeometryShaderWithStreamOutput => stream_output_shader,
        CreatePixelShader => shader(Stage::Pixel, "ID3D11PixelShader"),
        CreateHullShader => shader(Stage::Hull, "ID3D11HullShader"),
        CreateDomainShader => shader(Stage::Domain, "ID3D11DomainShader"),
        CreateComputeShader => shader(Stage::Compute, "ID3D11ComputeShader"),
        CreateClassLinkage => create_class_linkage,
        CreateBlendState => pipeline(PipelineState::blend),
        CreateBlendState1 => pipeline(PipelineState::blend1),
        CreateDepthStencilState => pipeline(|desc, _| PipelineState::depth_stencil(desc)),
        CreateRasterizerState => pipeline(PipelineState::rasterizer),
        CreateRasterizerState1 => pipeline(PipelineState::rasterizer1),
        CreateSamplerState => pipeline(PipelineState::sampler),
        CreateQuery => new_query(false),
        CreatePredicate => new_query(true),
        CreateCounter => check_counter,
        CreateDeferredContext => create_deferred,
        CreateDeferredContext1 => create_deferred,
        CreateDeferredContext2 => create_deferred,
        CreateDeviceContextState => create_context_state,
        OpenSharedResource => open_shared,
        OpenSharedResource1 => open_shared_nt,
        OpenSharedResourceByName => open_shared_by_name,
        CheckFormatSupport => format_support,
        CheckMultisampleQualityLevels => multisample_quality,
        CheckMultisampleQualityLevels1 => multisample_quality1,
        CheckCounterInfo => counter_info,
        CheckCounter => check_counter,
        CheckFeatureSupport => feature_support,
        GetPrivateData => get_private,
        SetPrivateData => set_private,
        SetPrivateDataInterface => set_private_interface,
        GetFeatureLevel => feature_level,
        GetCreationFlags => creation_flags,
        GetDeviceRemovedReason => removed_reason,
        GetImmediateContext => related(Object::immediate),
        GetImmediateContext1 => related(Object::immediate),
        GetImmediateContext2 => related(Object::immediate),
        SetExceptionMode => set_exception_mode,
        GetExceptionMode => exception_mode,
        GetResourceTiling => resource_tiling,
    }
    "ID3D11Multithread" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release,
        Enter => enter,
        Leave => leave,
        SetMultithreadProtected => set_protected,
        GetMultithreadProtected => protected,
    }
});

pub(in crate::d3d11::glue) fn lookup(name: &str) -> Option<Entry> {
    match name {
        "D3D11CreateDevice" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create(call, arguments))
        }),
        "D3D11CreateDeviceAndSwapChain" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_and_swap(call, arguments))
        }),
        "D3D11CoreCreateDevice" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_core(call, arguments))
        }),
        _ => method(name),
    }
}

/// `D3D11_SUBRESOURCE_DATA`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(in crate::d3d11::glue) struct SubresourceData64 {
    pub data: GuestPtr64<u8>,
    pub row_pitch: u32,
    pub slice_pitch: u32,
}

/// `D3D11_INPUT_ELEMENT_DESC`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(in crate::d3d11::glue) struct InputElement64 {
    pub semantic: GuestPtr64<u8>,
    pub index: u32,
    pub format: i32,
    pub slot: u32,
    pub offset: u32,
    pub class: i32,
    pub step_rate: u32,
}

/// `D3D11_SO_DECLARATION_ENTRY`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct StreamOutputEntry64 {
    stream: u32,
    _reserved: u32,
    semantic: GuestPtr64<u8>,
    index: u32,
    start: u8,
    count: u8,
    slot: u8,
    _padding: u8,
}

type Levels = GuestPtr64<u32>;
/// Adapter, driver type, software module, flags, levels and their count, and
/// SDK version: what both creators take first.
type Request = (Interface, u32, Handle64, u32, Levels, u32, u32);
/// The swap chain a device is created with, and where its pointer goes.
type Swap = (GuestPtr64<SwapChainDesc64>, Output);

fn create(
    call: &mut Call<'_>,
    (adapter, driver, module, flags, levels, count, sdk, device, level, context): (
        Interface,
        u32,
        Handle64,
        u32,
        Levels,
        u32,
        u32,
        Output,
        GuestPtr64<u32>,
        Output,
    ),
) -> ServiceOutcome {
    let request = (adapter, driver, module, flags, levels, count, sdk);
    status(create_device(
        call,
        request,
        None,
        (device, level, context),
        false,
    ))
}

#[allow(clippy::type_complexity)]
fn create_core(
    call: &mut Call<'_>,
    (_factory, adapter, driver, module, flags, levels, count, sdk, device, level): (
        Interface,
        Interface,
        u32,
        Handle64,
        u32,
        Levels,
        u32,
        u32,
        Output,
        GuestPtr64<u32>,
    ),
) -> ServiceOutcome {
    if !call.env().ext.get::<State>().force_d3d9
        && adapter.0 == 0
        && driver == 0
        && !levels.is_null()
        && count != 0
    {
        return ServiceOutcome::Fail("ABI guest memory fault: Unmapped(0)".into());
    }
    let request = (adapter, driver, module, flags, levels, count, sdk);
    status(create_device(
        call,
        request,
        None,
        (device, level, Output::default()),
        true,
    ))
}

#[allow(clippy::type_complexity)]
fn create_and_swap(
    call: &mut Call<'_>,
    (adapter, driver, module, flags, levels, count, sdk, desc, chain, device, level, context): (
        Interface,
        u32,
        Handle64,
        u32,
        Levels,
        u32,
        u32,
        GuestPtr64<SwapChainDesc64>,
        Output,
        Output,
        GuestPtr64<u32>,
        Output,
    ),
) -> ServiceOutcome {
    let request = (adapter, driver, module, flags, levels, count, sdk);
    let swap = (!chain.is_null()).then_some((desc, chain));
    status(create_device(
        call,
        request,
        swap,
        (device, level, context),
        false,
    ))
}

fn create_device(
    call: &mut Call<'_>,
    (adapter, driver, module, flags, levels, count, sdk): Request,
    swap: Option<Swap>,
    (device_out, level_out, context_out): (Output, GuestPtr64<u32>, Output),
    core: bool,
) -> Result<u32, Error> {
    if let Some((desc, out)) = swap {
        write(call, out, 0)?;
        if desc.is_null() {
            return Err(Error::InvalidArgument);
        }
    }
    for out in [device_out, context_out] {
        if !out.is_null() {
            write(call, out, 0)?;
        }
    }
    if !level_out.is_null() {
        write(call, level_out, 0)?;
    }
    let driver = calls::driver(&call.env(), driver)?;
    let levels = (!levels.is_null())
        .then(|| array(call, levels, count))
        .transpose()?;
    let request = DeviceRequest {
        driver,
        has_adapter: adapter.0 != 0,
        has_software_module: module.0 != 0,
        levels: levels.as_deref(),
        flags,
        sdk_version: sdk,
        level_count: count,
        wants_device: !device_out.is_null() || swap.is_some(),
        wants_context: !context_out.is_null(),
    };
    let selection = calls::select(&call.env(), adapter.0, request, core)?;
    if !level_out.is_null() {
        write(call, level_out, selection.level as u32)?;
    }
    if selection.status != 0 {
        return Ok(selection.status);
    }
    let Created { device, context } = calls::create(&mut call.env(), selection, flags)?;
    if let Some((desc, out)) = swap {
        let adapter = calls::state(&call.env(), device)?.adapter;
        if let Err(error) =
            crate::dxgi::create_device_swap_chain64(call, adapter, device, desc, out)
        {
            let env = &mut call.env();
            calls::drop_reference(env, context);
            calls::drop_reference(env, device);
            return Err(error.into());
        }
    }
    for (out, pointer) in [(context_out, context), (device_out, device)] {
        if out.is_null() {
            calls::drop_reference(&mut call.env(), pointer);
        } else {
            write(call, out, u64::from(pointer))?;
        }
    }
    Ok(0)
}

/// The device, description, initial data and output of a resource creator.
pub(in crate::d3d11::glue) type ResourceCall<T> = (
    Interface,
    GuestPtr64<T>,
    GuestPtr64<SubresourceData64>,
    Output,
);

/// Settle that `device` is one, before anything its caller points to is read.
pub(in crate::d3d11::glue) fn admit(call: &mut Call<'_>, device: Interface) -> Result<(), Error> {
    report(&call.env(), device.0).map(|_| ())
}

pub(in crate::d3d11::glue) fn resource<T: Pod>(
    call: &mut Call<'_>,
    (device, desc, initial, out): ResourceCall<T>,
    validate: impl FnOnce(T, bool, &Report, u64) -> Result<Resource, super::super::super::desc::Error>,
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        let desc = read(call, desc)?;
        let has_data = !initial.is_null();
        let resource = {
            let env = &call.env();
            let max_size = env.ext.get::<State>().devices.max_buffer_size;
            validate(desc, has_data, report(env, device.0)?, max_size)?
        };
        let initial = if has_data {
            array(call, initial, resource.subresources())?
        } else {
            Vec::new()
        };
        if out.is_null() {
            return Ok(1);
        }
        write(call, out, 0)?;
        let data = initial
            .iter()
            .enumerate()
            .map(|(subresource, initial)| {
                let (row, slice) = (initial.row_pitch, initial.slice_pitch);
                let source = Source::new(resource, subresource as u32, row, slice)?;
                let bytes = array(call, initial.data, source.bytes)?;
                Ok(source.pack(&bytes))
            })
            .collect::<Result<_, Error>>()?;
        fill(call, out, |env| {
            calls::resource(env, device.0, resource, data)
        })
    })())
}

fn buffer(call: &mut Call<'_>, arguments: ResourceCall<D3D11_BUFFER_DESC>) -> ServiceOutcome {
    resource(call, arguments, |desc, initial, report, max_size| {
        Buffer::new(desc, initial, report, max_size).map(Resource::Buffer)
    })
}
fn texture_1d(
    call: &mut Call<'_>,
    arguments: ResourceCall<D3D11_TEXTURE1D_DESC>,
) -> ServiceOutcome {
    resource(call, arguments, |desc, initial, report, _| {
        Texture::new_1d(desc, initial, report).map(Resource::Texture)
    })
}
fn texture_2d(
    call: &mut Call<'_>,
    arguments: ResourceCall<D3D11_TEXTURE2D_DESC>,
) -> ServiceOutcome {
    resource(call, arguments, |desc, initial, report, _| {
        Texture::new_2d(desc, initial, report).map(Resource::Texture)
    })
}
fn texture_3d(
    call: &mut Call<'_>,
    arguments: ResourceCall<D3D11_TEXTURE3D_DESC>,
) -> ServiceOutcome {
    resource(call, arguments, |desc, initial, report, _| {
        Texture::new_3d(desc, initial, report).map(Resource::Texture)
    })
}

pub(in crate::d3d11::glue) fn semantic_name(
    call: &mut Call<'_>,
    name: GuestPtr64<u8>,
) -> Result<Vec<u8>, Error> {
    terminated(|offset| {
        let at = name.offset(offset.into()).ok_or(Error::InvalidArgument)?;
        read(call, at)
    })
}

pub(in crate::d3d11::glue) fn create_class_linkage(
    call: &mut Call<'_>,
    (device, out): (Interface, Output),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        output(call, out, |env| linkage::new_linkage(env, device.0))
    })())
}

fn create_deferred(
    call: &mut Call<'_>,
    (device, flags, out): (Interface, u32, Output),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        write(call, out, 0)?;
        fill(call, out, |env| {
            context::deferred::new_deferred(env, device.0, flags)
        })
        .map(|_| ())
    })())
}

#[allow(clippy::type_complexity)]
fn create_context_state(
    call: &mut Call<'_>,
    (device, flags, levels, count, sdk, interface, chosen, out): (
        Interface,
        u32,
        Levels,
        u32,
        u32,
        GuestPtr64<Iid>,
        GuestPtr64<u32>,
        Output,
    ),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        optional(call, out, 0u64)?;
        let interface = read(call, interface)?;
        let levels = if count == 0 {
            Vec::new()
        } else {
            array(call, levels, count)?
        };
        let (selected, object) = context::deferred::create_state_op(
            &mut call.env(),
            device.0,
            flags,
            &levels,
            sdk,
            interface,
            !out.is_null(),
        )?;
        optional(call, chosen, selected as u32)?;
        match object {
            Some(object) => {
                write(call, out, u64::from(object))?;
                Ok(0)
            }
            None => Ok(1),
        }
    })())
}

pub(in crate::d3d11::glue) fn open_shared(
    call: &mut Call<'_>,
    (device, shared_handle, iid, out): (Interface, Handle64, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        write(call, out, 0)?;
        #[cfg(feature = "gpu")]
        {
            let iid = read(call, iid)?;
            let resource =
                dxgi::shared::open_legacy(&mut call.env(), device.0, handle(shared_handle), iid)?;
            write(call, out, u64::from(resource))
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = (shared_handle, iid);
            Err(Error::InvalidArgument)
        }
    })())
}

fn open_shared_nt(
    call: &mut Call<'_>,
    (device, shared_handle, iid, out): (Interface, Handle64, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        write(call, out, 0)?;
        #[cfg(feature = "gpu")]
        {
            let iid = read(call, iid)?;
            let resource = dxgi::shared::open_shared_nt_op(
                &mut call.env(),
                device.0,
                handle(shared_handle),
                iid,
            )?;
            write(call, out, u64::from(resource))
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = (shared_handle, iid);
            Err(Error::InvalidArgument)
        }
    })())
}

fn open_shared_by_name(
    call: &mut Call<'_>,
    (device, name, access, iid, out): (Interface, GuestPtr64<u16>, u32, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        write(call, out, 0)?;
        #[cfg(feature = "gpu")]
        {
            if !dxgi::shared::valid_access(access) {
                return Err(Error::InvalidArgument);
            }
            let name = read_wide_string(call, name)?;
            let iid = read(call, iid)?;
            let resource = dxgi::shared::open_shared_by_name_op(
                &mut call.env(),
                device.0,
                &name,
                access,
                iid,
            )?;
            write(call, out, u64::from(resource))
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = (name, access, iid);
            Err(Error::InvalidArgument)
        }
    })())
}

#[allow(clippy::type_complexity)]
fn resource_tiling(
    call: &mut Call<'_>,
    (device, _resource, tiles, packed, shape, count, _first, _tilings): (
        Interface,
        Interface,
        GuestPtr64<u32>,
        GuestPtr64<D3D11_PACKED_MIP_DESC>,
        GuestPtr64<D3D11_TILE_SHAPE>,
        GuestPtr64<u32>,
        u32,
        GuestPtr64<u32>,
    ),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        optional(call, tiles, 0u32)?;
        optional(call, count, 0u32)?;
        optional(call, packed, D3D11_PACKED_MIP_DESC::default())?;
        optional(call, shape, D3D11_TILE_SHAPE::default())
    })())
}

pub(in crate::d3d11::glue) fn input_layout(
    call: &mut Call<'_>,
    (device, elements, count, bytecode, size, out): (
        Interface,
        GuestPtr64<InputElement64>,
        u32,
        GuestPtr64<u8>,
        Usize64,
        Output,
    ),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        if count > 32 {
            return Err(Error::InvalidArgument);
        }
        let entries = array(call, elements, count)?
            .into_iter()
            .map(|entry| {
                let desc = D3D11_INPUT_ELEMENT_DESC {
                    // The name travels beside the description.
                    SemanticName: 0,
                    SemanticIndex: entry.index,
                    Format: entry.format,
                    InputSlot: entry.slot,
                    AlignedByteOffset: entry.offset,
                    InputSlotClass: entry.class,
                    InstanceDataStepRate: entry.step_rate,
                };
                Ok((semantic_name(call, entry.semantic)?, desc))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let signature = array(call, bytecode, size.0)?;
        let layout = InputLayout::new(entries, &signature, report(&call.env(), device.0)?)?;
        output(call, out, |env| calls::input_layout(env, device.0, layout))
    })())
}

/// The device, resource, optional description and output of a view creator.
pub(in crate::d3d11::glue) type ViewCall<T> = (Interface, Interface, GuestPtr64<T>, Output);

pub(in crate::d3d11::glue) fn view<T: Pod + Into<ViewDesc>>(
    call: &mut Call<'_>,
    kind: ViewKind,
    (device, resource, desc, out): ViewCall<T>,
) -> ServiceOutcome {
    status((|| {
        let (resource, description) = calls::viewed(&call.env(), device.0, resource.0)?;
        let desc = (!desc.is_null())
            .then(|| read(call, desc).map(Into::into))
            .transpose()?;
        let view = View::new(kind, description, desc, report(&call.env(), device.0)?)?;
        output(call, out, |env| Ok(attach_view(env, resource, view)?))
    })())
}

fn srv(
    call: &mut Call<'_>,
    arguments: ViewCall<D3D11_SHADER_RESOURCE_VIEW_DESC>,
) -> ServiceOutcome {
    view(call, ViewKind::ShaderResource, arguments)
}
fn uav(
    call: &mut Call<'_>,
    arguments: ViewCall<D3D11_UNORDERED_ACCESS_VIEW_DESC>,
) -> ServiceOutcome {
    view(call, ViewKind::UnorderedAccess, arguments)
}
fn rtv(call: &mut Call<'_>, arguments: ViewCall<D3D11_RENDER_TARGET_VIEW_DESC>) -> ServiceOutcome {
    view(call, ViewKind::RenderTarget, arguments)
}
fn dsv(call: &mut Call<'_>, arguments: ViewCall<D3D11_DEPTH_STENCIL_VIEW_DESC>) -> ServiceOutcome {
    view(call, ViewKind::DepthStencil, arguments)
}

pub(in crate::d3d11::glue) fn shader(
    call: &mut Call<'_>,
    stage: Stage,
    face: &'static str,
    (device, bytecode, size, linkage, out): (Interface, GuestPtr64<u8>, Usize64, Interface, Output),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        calls::validate_linkage(&call.env(), device.0, linkage.0)?;
        let bytecode = array(call, bytecode, size.0)?;
        let linked = linkage.0 != 0;
        let shader = Shader::new(stage, &bytecode, linked, report(&call.env(), device.0)?)?;
        output(call, out, |env| {
            calls::shader(env, device.0, face, shader, linkage.0)
        })
    })())
}

#[allow(clippy::type_complexity)]
fn stream_output_shader(
    call: &mut Call<'_>,
    (device, bytecode, size, entries, count, strides, stride_count, rasterized, linkage, out): (
        Interface,
        GuestPtr64<u8>,
        Usize64,
        GuestPtr64<StreamOutputEntry64>,
        u32,
        GuestPtr64<u32>,
        u32,
        u32,
        Interface,
        Output,
    ),
) -> ServiceOutcome {
    status((|| {
        if count > 512 || stride_count > 4 {
            return Err(Error::InvalidArgument);
        }
        admit(call, device)?;
        calls::validate_linkage(&call.env(), device.0, linkage.0)?;
        let entries = array(call, entries, count)?
            .into_iter()
            .map(|entry| {
                let name = (!entry.semantic.is_null())
                    .then(|| semantic_name(call, entry.semantic))
                    .transpose()?;
                let entry = D3D11_SO_DECLARATION_ENTRY {
                    Stream: entry.stream,
                    SemanticIndex: entry.index,
                    StartComponent: entry.start,
                    ComponentCount: entry.count,
                    OutputSlot: entry.slot,
                    ..Default::default()
                };
                Ok((name, entry))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let bytecode = array(call, bytecode, size.0)?;
        let strides = array(call, strides, stride_count)?;
        let shader = Shader::with_stream_output(
            &bytecode,
            linkage.0 != 0,
            report(&call.env(), device.0)?,
            &entries,
            &strides,
            rasterized,
        )?;
        output(call, out, |env| {
            calls::shader(env, device.0, "ID3D11GeometryShader", shader, linkage.0)
        })
    })())
}

pub(in crate::d3d11::glue) fn pipeline<T: Pod>(
    call: &mut Call<'_>,
    validate: impl FnOnce(T, FeatureLevel) -> Result<PipelineState, super::super::super::desc::Error>,
    (device, desc, out): (Interface, GuestPtr64<T>, Output),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        let desc = read(call, desc)?;
        let state = validate(desc, report(&call.env(), device.0)?.level)?;
        output(call, out, |env| Ok(attach_pipeline(env, device.0, state)?))
    })())
}

pub(in crate::d3d11::glue) fn new_query(
    call: &mut Call<'_>,
    predicate: bool,
    (device, desc, out): (Interface, GuestPtr64<D3D11_QUERY_DESC>, Output),
) -> ServiceOutcome {
    status((|| {
        admit(call, device)?;
        let query = Query::new(read(call, desc)?, predicate)?;
        let face = if predicate {
            "ID3D11Predicate"
        } else {
            "ID3D11Query"
        };
        output(call, out, |env| calls::query(env, device.0, face, query))
    })())
}

pub(in crate::d3d11::glue) fn format_support(
    call: &mut Call<'_>,
    (device, format, out): (Interface, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        let support = report(&call.env(), device.0)?.check_format(format);
        write(call, out, support.unwrap_or(0))?;
        Ok(support.map(|_| ())?)
    })())
}

pub(in crate::d3d11::glue) fn multisample_quality(
    call: &mut Call<'_>,
    (device, format, count, out): (Interface, u32, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    multisample_quality1(call, (device, format, count, 0, out))
}

/// Flag 1 asks about tiled resources, which have no multisampling.
fn multisample_quality1(
    call: &mut Call<'_>,
    (device, format, count, flags, out): (Interface, u32, u32, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        let quality = report(&call.env(), device.0)?.multisample_quality(format, count)?;
        write(call, out, if flags & 1 != 0 { 0 } else { quality })
    })())
}

pub(in crate::d3d11::glue) fn counter_info(
    call: &mut Call<'_>,
    (device, out): (Interface, GuestPtr64<D3D11_COUNTER_INFO>),
) -> ServiceOutcome {
    super::call((|| {
        let info = report(&call.env(), device.0)?.counter_info();
        write(call, out, info)
    })())
}

/// No counter exists, so neither creating nor checking one has an output.
pub(in crate::d3d11::glue) fn check_counter(
    call: &mut Call<'_>,
    (device, desc): (Interface, GuestPtr64<D3D11_COUNTER_DESC>),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        read(call, desc)?;
        Ok(report(&call.env(), device.0)?.check_counter()?)
    })())
}

fn feature_support(
    call: &mut Call<'_>,
    (device, feature, data, size): (Interface, u32, GuestPtr64<u32>, u32),
) -> ServiceOutcome {
    super::call((|| {
        admit(call, device)?;
        let format = if matches!(feature, 2 | 3) {
            read(call, data)?
        } else {
            0
        };
        let answer =
            report(&call.env(), device.0)?.check_feature(feature, size as usize, format)?;
        call.write_bytes(data.cast(), bytemuck::cast_slice(answer.words()))
            .map_err(|_| Error::InvalidArgument)
    })())
}

pub(in crate::d3d11::glue) fn feature_level(
    call: &mut Call<'_>,
    (device,): (Interface,),
) -> ServiceOutcome {
    status(report(&call.env(), device.0).map(|report| report.level as u32))
}
pub(in crate::d3d11::glue) fn creation_flags(
    call: &mut Call<'_>,
    (device,): (Interface,),
) -> ServiceOutcome {
    status(calls::state(&call.env(), device.0).map(|state| state.flags))
}
pub(in crate::d3d11::glue) fn removed_reason(
    call: &mut Call<'_>,
    (device,): (Interface,),
) -> ServiceOutcome {
    super::call(calls::removed_reason(&mut call.env(), device.0))
}
pub(in crate::d3d11::glue) fn set_exception_mode(
    call: &mut Call<'_>,
    (device, flags): (Interface, u32),
) -> ServiceOutcome {
    super::call(calls::set_exception_mode(&mut call.env(), device.0, flags))
}
pub(in crate::d3d11::glue) fn exception_mode(
    call: &mut Call<'_>,
    (device,): (Interface,),
) -> ServiceOutcome {
    status(calls::state(&call.env(), device.0).map(|state| state.exception_mode))
}

fn enter(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    calls::enter(&call.env(), device.0)
}
fn leave(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    super::call(calls::leave(&mut call.env(), device.0))
}
fn set_protected(call: &mut Call<'_>, (device, value): (Interface, i32)) -> ServiceOutcome {
    let env = &mut call.env();
    status(calls::set_protected(env, device.0, value != 0).map(u32::from))
}
fn protected(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    status(calls::state(&call.env(), device.0).map(|state| u32::from(state.multithreaded)))
}
