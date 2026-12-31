//! Device creation and resource factory entry points.
use super::super::object::query::Query;
use super::linkage::create_linkage;
use super::*;
use crate::d3d11::{
    caps::{Coverage, DeviceAdapter, DeviceRequest, Driver, FeatureLevel, Report},
    desc::{Buffer, InputLayout, Shader, Texture, ViewDesc},
};
use crate::shader::ir::Stage;
use adv_abi::types::{
    D3D11_COUNTER_DESC, D3D11_INPUT_ELEMENT_DESC, D3D11_PACKED_MIP_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TILE_SHAPE,
};
use context::deferred::{create_deferred, create_state};
use std::sync::Arc;

pub(super) mod calls;
pub(super) mod win64;
use calls::Created;
pub(super) use calls::Source;
pub(super) use calls::{report, state};

macro_rules! methods {
    ($($method:ident => $handler:ident $level:ident),+ $(,)?) => {
        ("ID3D11Device2", &[
            $((concat!("ID3D11Device2::", stringify!($method)), $handler, ImplementationLevel::$level)),+
        ])
    };
}

pub(super) const FACE: (&str, &[Slot]) = methods!(
    QueryInterface => query Implement,
    AddRef => add_ref Implement,
    Release => release Implement,
    CreateBuffer => buffer Implement,
    CreateTexture1D => texture_1d Implement,
    CreateTexture2D => texture_2d Implement,
    CreateTexture3D => texture_3d Implement,
    CreateShaderResourceView => srv Implement,
    CreateUnorderedAccessView => uav Implement,
    CreateRenderTargetView => rtv Implement,
    CreateDepthStencilView => dsv Implement,
    CreateInputLayout => input_layout Implement,
    CreateVertexShader => vertex_shader Implement,
    CreateGeometryShader => geometry_shader Implement,
    CreateGeometryShaderWithStreamOutput => stream_output_shader Implement,
    CreatePixelShader => pixel_shader Implement,
    CreateHullShader => hull_shader Implement,
    CreateDomainShader => domain_shader Implement,
    CreateComputeShader => compute_shader Implement,
    CreateClassLinkage => create_linkage Implement,
    CreateBlendState => blend Implement,
    CreateDepthStencilState => depth_stencil Implement,
    CreateRasterizerState => rasterizer Implement,
    CreateSamplerState => sampler Implement,
    CreateQuery => create_query Implement,
    CreatePredicate => create_predicate Implement,
    CreateCounter => check_counter Implement,
    CreateDeferredContext => create_deferred Implement,
    OpenSharedResource => open_shared Implement,
    CheckFormatSupport => format_support Implement,
    CheckMultisampleQualityLevels => multisample_quality Implement,
    CheckCounterInfo => counter_info Implement,
    CheckCounter => check_counter Implement,
    CheckFeatureSupport => feature_support Implement,
    GetPrivateData => get_private Implement,
    SetPrivateData => set_private Implement,
    SetPrivateDataInterface => set_interface Implement,
    GetFeatureLevel => feature_level State,
    GetCreationFlags => creation_flags State,
    GetDeviceRemovedReason => removed_reason State,
    GetImmediateContext => immediate_context Implement,
    SetExceptionMode => set_exception_mode State,
    GetExceptionMode => exception_mode State,
    GetImmediateContext1 => immediate_context Implement,
    CreateDeferredContext1 => create_deferred Implement,
    CreateBlendState1 => blend1 Implement,
    CreateRasterizerState1 => rasterizer1 Implement,
    CreateDeviceContextState => create_state Implement,
    OpenSharedResource1 => open_shared_nt Implement,
    OpenSharedResourceByName => open_shared_by_name Implement,
    GetImmediateContext2 => immediate_context Implement,
    CreateDeferredContext2 => create_deferred Implement,
    GetResourceTiling => resource_tiling State,
    CheckMultisampleQualityLevels1 => multisample_quality1 Implement,
);

#[derive(Default)]
pub(super) struct CreateDevices {
    pub(super) reports: [Option<Arc<Report>>; FeatureLevel::ALL.len()],
    pub(super) max_buffer_size: u64,
}

impl CreateDevices {
    pub(super) fn derive(hardware: &adv_gpu::Caps, paths: Coverage<'_>) -> Self {
        Self {
            reports: FeatureLevel::ALL.map(|level| {
                Report::derive_at_most(hardware, paths, level)
                    .filter(|report| report.level == level)
                    .map(Arc::new)
            }),
            max_buffer_size: hardware.limits.max_buffer_size,
        }
    }
}

pub(super) fn create(env: &mut Env<'_>) -> Outcome {
    let arguments = std::array::from_fn(|index| env.arg(index as u32));
    create_device(env, arguments, None, false)
}

pub(super) fn create_and_swap(env: &mut Env<'_>) -> Outcome {
    let arguments = std::array::from_fn(|i| env.arg(if i < 7 { i as u32 } else { i as u32 + 2 }));
    create_device(env, arguments, Some((env.arg(7), env.arg(8))), false)
}

pub(super) fn create_core(env: &mut Env<'_>) -> Outcome {
    let arguments = std::array::from_fn(|i| if i == 9 { 0 } else { env.arg(i as u32 + 1) });
    if !env.ext.get::<State>().force_d3d9
        && arguments[0] == 0
        && arguments[1] == 0
        && arguments[4] != 0
        && arguments[5] != 0
    {
        return super::super::exports::access_violation(env);
    }
    create_device(env, arguments, None, true)
}

fn create_device(
    env: &mut Env<'_>,
    arguments: [u32; 10],
    swap: Option<(u32, u32)>,
    core: bool,
) -> Outcome {
    let [
        adapter,
        driver,
        module,
        flags,
        levels,
        count,
        sdk,
        device_out,
        level_out,
        context_out,
    ] = arguments;
    crate::run_service_with(env, |env| {
        status((|| {
            if let Some((desc, out)) = swap
                && out != 0
            {
                write(env, out, 0u32)?;
                if desc == 0 {
                    return Err(Error::InvalidArgument);
                }
            }

            for pointer in [device_out, context_out] {
                if pointer != 0 {
                    write(env, pointer, 0u32)?;
                }
            }
            if level_out != 0 {
                write(env, level_out, 0u32)?;
            }
            let driver = calls::driver(env, driver)?;
            let levels = (levels != 0)
                .then(|| array::<u32>(env, levels, count))
                .transpose()?;
            let request = DeviceRequest {
                driver,
                has_adapter: adapter != 0,
                has_software_module: module != 0,
                levels: levels.as_deref(),
                flags,
                sdk_version: sdk,
                level_count: count,
                wants_device: device_out != 0 || swap.is_some_and(|(_, out)| out != 0),
                wants_context: context_out != 0,
            };
            let selection = calls::select(env, adapter, request, core)?;
            if level_out != 0 {
                write(env, level_out, selection.level as u32)?;
            }
            if selection.status != 0 {
                return Ok(selection.status);
            }

            let Created { device, context } = calls::create(env, selection, flags)?;
            if let Some((desc, output)) = swap.filter(|(_, output)| *output != 0) {
                let adapter = calls::state(env, device)?.adapter;
                if let Err(error) =
                    crate::dxgi::create_device_swap_chain(env, adapter, device, desc, output)
                {
                    calls::drop_reference(env, context);
                    calls::drop_reference(env, device);
                    return Err(error.into());
                }
            }
            if context_out != 0 {
                write(env, context_out, context)?;
            } else {
                calls::drop_reference(env, context);
            }
            if device_out != 0 {
                write(env, device_out, device)?;
            } else {
                calls::drop_reference(env, device);
            }
            Ok(0)
        })())
    })
}

fn resource<T: Pod>(
    env: &mut Env<'_>,
    validate: impl FnOnce(T, bool, &Report, u64) -> Result<Resource, super::super::desc::Error>,
) -> Outcome {
    let (device, desc, initial, out) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    crate::run_service_with(env, |env| {
        status((|| {
            let max_size = env.ext.get::<State>().devices.max_buffer_size;
            let resource = validate(
                read(env, desc)?,
                initial != 0,
                report(env, device)?,
                max_size,
            )?;
            let initial = if initial == 0 {
                Vec::new()
            } else {
                array::<D3D11_SUBRESOURCE_DATA>(env, initial, resource.subresources())?
            };
            output(env, out, |env| {
                let data = initial_data(env, resource, &initial)?;
                calls::resource(env, device, resource, data)
            })
        })())
    })
}

fn initial_data(
    env: &ServiceEnv<'_>,
    resource: Resource,
    initial: &[D3D11_SUBRESOURCE_DATA],
) -> Result<Vec<Vec<u8>>, Error> {
    initial
        .iter()
        .enumerate()
        .map(|(subresource, initial)| {
            let (row, slice) = (initial.SysMemPitch, initial.SysMemSlicePitch);
            let source = Source::new(resource, subresource as u32, row, slice)?;
            let bytes = array::<u8>(env, initial.pSysMem, source.bytes)?;
            Ok(source.pack(&bytes))
        })
        .collect()
}

fn buffer(env: &mut Env<'_>) -> Outcome {
    resource(env, |desc, initial, report, max_size| {
        Buffer::new(desc, initial, report, max_size).map(Resource::Buffer)
    })
}

macro_rules! texture {
    ($method:ident, $constructor:ident) => {
        fn $method(env: &mut Env<'_>) -> Outcome {
            resource(env, |desc, initial, report, _| {
                Texture::$constructor(desc, initial, report).map(Resource::Texture)
            })
        }
    };
}
texture!(texture_1d, new_1d);
texture!(texture_2d, new_2d);
texture!(texture_3d, new_3d);

fn input_layout(env: &mut Env<'_>) -> Outcome {
    let [device, elements, count, bytecode, size, out] =
        std::array::from_fn(|index| env.arg(index as u32));
    crate::run_service_with(env, |env| {
        status((|| {
            if count > 32 {
                return Err(Error::InvalidArgument);
            }
            let entries = array::<D3D11_INPUT_ELEMENT_DESC>(env, elements, count)?
                .into_iter()
                .map(|entry| semantic_name(env, entry.SemanticName).map(|name| (name, entry)))
                .collect::<Result<Vec<_>, Error>>()?;
            let signature = array::<u8>(env, bytecode, size)?;
            let layout = InputLayout::new(entries, &signature, report(env, device)?)?;
            output(env, out, |env| calls::input_layout(env, device, layout))
        })())
    })
}

pub(super) fn semantic_name(env: &ServiceEnv<'_>, pointer: u32) -> Result<Vec<u8>, Error> {
    terminated(|offset| {
        let address = pointer.checked_add(offset).ok_or(Error::InvalidArgument)?;
        read(env, address)
    })
}

/// A name of at most 255 bytes, reading none past its terminator.
fn terminated(mut byte: impl FnMut(u32) -> Result<u8, Error>) -> Result<Vec<u8>, Error> {
    let mut name = Vec::new();
    for offset in 0..256 {
        let byte = byte(offset)?;
        if byte == 0 {
            return Ok(name);
        }
        name.push(byte);
    }
    Err(Error::InvalidArgument)
}

fn view<T: Pod + Into<ViewDesc>>(env: &mut Env<'_>, kind: ViewKind) -> Outcome {
    let (device, resource, desc, out) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    crate::run_service_with(env, |env| {
        status((|| {
            let (resource, description) = calls::viewed(env, device, resource)?;
            let desc = (desc != 0)
                .then(|| read::<T>(env, desc).map(Into::into))
                .transpose()?;
            let view = View::new(kind, description, desc, report(env, device)?)?;
            output(env, out, |env| Ok(attach_view(env, resource, view)?))
        })())
    })
}

fn srv(env: &mut Env<'_>) -> Outcome {
    view::<D3D11_SHADER_RESOURCE_VIEW_DESC>(env, ViewKind::ShaderResource)
}
fn uav(env: &mut Env<'_>) -> Outcome {
    view::<D3D11_UNORDERED_ACCESS_VIEW_DESC>(env, ViewKind::UnorderedAccess)
}
fn rtv(env: &mut Env<'_>) -> Outcome {
    view::<D3D11_RENDER_TARGET_VIEW_DESC>(env, ViewKind::RenderTarget)
}
fn dsv(env: &mut Env<'_>) -> Outcome {
    view::<D3D11_DEPTH_STENCIL_VIEW_DESC>(env, ViewKind::DepthStencil)
}

fn shader(env: &mut Env<'_>, stage: Stage, face: &'static str) -> Outcome {
    let (device, bytes, length, linkage, out) =
        (env.arg(0), env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    crate::run_service_with(env, |env| {
        status((|| {
            calls::validate_linkage(env, device, linkage)?;
            let bytecode = array::<u8>(env, bytes, length)?;
            let shader = Shader::new(stage, &bytecode, linkage != 0, report(env, device)?)?;
            output(env, out, |env| {
                calls::shader(env, device, face, shader, linkage)
            })
        })())
    })
}

fn stream_output_shader(env: &mut Env<'_>) -> Outcome {
    use adv_abi::types::D3D11_SO_DECLARATION_ENTRY;
    let [
        device,
        bytecode,
        size,
        entries,
        count,
        strides,
        stride_count,
        rasterized,
        linkage,
        out,
    ] = std::array::from_fn(|index| env.arg(index as u32));
    crate::run_service_with(env, |env| {
        status((|| {
            if count > 512 || stride_count > 4 {
                return Err(Error::InvalidArgument);
            }
            calls::validate_linkage(env, device, linkage)?;
            let entries = array::<D3D11_SO_DECLARATION_ENTRY>(env, entries, count)?
                .into_iter()
                .map(|entry| {
                    let name = (entry.SemanticName != 0)
                        .then(|| semantic_name(env, entry.SemanticName))
                        .transpose()?;
                    Ok((name, entry))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let bytes = array::<u8>(env, bytecode, size)?;
            let strides = array::<u32>(env, strides, stride_count)?;
            let shader = Shader::with_stream_output(
                &bytes,
                linkage != 0,
                report(env, device)?,
                &entries,
                &strides,
                rasterized,
            )?;
            output(env, out, |env| {
                calls::shader(env, device, "ID3D11GeometryShader", shader, linkage)
            })
        })())
    })
}

fn vertex_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Vertex, "ID3D11VertexShader")
}
fn pixel_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Pixel, "ID3D11PixelShader")
}
fn geometry_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Geometry, "ID3D11GeometryShader")
}
fn hull_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Hull, "ID3D11HullShader")
}
fn domain_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Domain, "ID3D11DomainShader")
}
fn compute_shader(env: &mut Env<'_>) -> Outcome {
    shader(env, Stage::Compute, "ID3D11ComputeShader")
}

fn pipeline<T: Pod>(
    env: &mut Env<'_>,
    validate: impl FnOnce(T, FeatureLevel) -> Result<PipelineState, super::super::desc::Error>,
) -> Outcome {
    let (device, description, out) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |env| {
        status((|| {
            let state = validate(read(env, description)?, report(env, device)?.level)?;
            output(env, out, |env| Ok(attach_pipeline(env, device, state)?))
        })())
    })
}

fn blend(env: &mut Env<'_>) -> Outcome {
    pipeline(env, PipelineState::blend)
}
fn blend1(env: &mut Env<'_>) -> Outcome {
    pipeline(env, PipelineState::blend1)
}
fn depth_stencil(env: &mut Env<'_>) -> Outcome {
    pipeline(env, |desc, _| PipelineState::depth_stencil(desc))
}
fn rasterizer(env: &mut Env<'_>) -> Outcome {
    pipeline(env, PipelineState::rasterizer)
}
fn rasterizer1(env: &mut Env<'_>) -> Outcome {
    pipeline(env, PipelineState::rasterizer1)
}
fn sampler(env: &mut Env<'_>) -> Outcome {
    pipeline(env, PipelineState::sampler)
}

fn format_support(env: &mut Env<'_>) -> Outcome {
    let (device, format, out) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |env| {
        call((|| {
            let support = report(env, device)?.check_format(format);
            write(env, out, support.unwrap_or(0))?;
            Ok(support.map(|_| ())?)
        })())
    })
}

fn multisample_quality(env: &mut Env<'_>) -> Outcome {
    let (device, format, count, out) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    sample_quality(env, device, format, count, false, out)
}

fn multisample_quality1(env: &mut Env<'_>) -> Outcome {
    let [device, format, count, flags, out] = std::array::from_fn(|i| env.arg(i as u32));
    sample_quality(env, device, format, count, flags & 1 != 0, out)
}

fn sample_quality(
    env: &mut Env<'_>,
    device: u32,
    format: u32,
    count: u32,
    tiled: bool,
    out: u32,
) -> Outcome {
    crate::run_service_with(env, |env| {
        call((|| {
            let quality = report(env, device)?.multisample_quality(format, count)?;
            write(env, out, if tiled { 0 } else { quality })
        })())
    })
}

fn resource_tiling(env: &mut Env<'_>) -> Outcome {
    let [tiles, packed, shape, count] = std::array::from_fn(|i| env.arg(i as u32 + 2));
    // Ordinary resources have no tile shape or subresource tilings.
    crate::run_service_with(env, |env| {
        call((|| {
            for out in [tiles, count] {
                if out != 0 {
                    write(env, out, 0u32)?;
                }
            }
            if packed != 0 {
                write(env, packed, D3D11_PACKED_MIP_DESC::default())?;
            }
            if shape != 0 {
                write(env, shape, D3D11_TILE_SHAPE::default())?;
            }
            Ok(())
        })())
    })
}

fn counter_info(env: &mut Env<'_>) -> Outcome {
    let (device, out) = (env.arg(0), env.arg(1));
    crate::run_service_with(env, |env| {
        call((|| {
            let info = report(env, device)?.counter_info();
            write(env, out, info)
        })())
    })
}

fn check_counter(env: &mut Env<'_>) -> Outcome {
    let (device, desc) = (env.arg(0), env.arg(1));
    crate::run_service_with(env, |env| {
        call((|| {
            read::<D3D11_COUNTER_DESC>(env, desc)?;
            Ok(report(env, device)?.check_counter()?)
        })())
    })
}

fn feature_support(env: &mut Env<'_>) -> Outcome {
    let (device, feature, data, size) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    crate::run_service_with(env, |env| {
        call((|| {
            let format = if matches!(feature, 2 | 3) {
                read(env, data)?
            } else {
                0
            };
            let answer = report(env, device)?.check_feature(feature, size as usize, format)?;
            env.vm
                .mem_mut()
                .write(u64::from(data), bytemuck::cast_slice(answer.words()))
                .map_err(|_| Error::InvalidArgument)
        })())
    })
}

fn feature_level(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| {
        status(report(env, device).map(|report| report.level as u32))
    })
}

fn creation_flags(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| {
        status(calls::state(env, device).map(|state| state.flags))
    })
}

fn removed_reason(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| call(calls::removed_reason(env, device)))
}

fn immediate_context(env: &mut Env<'_>) -> Outcome {
    related(env, Object::immediate)
}

fn set_exception_mode(env: &mut Env<'_>) -> Outcome {
    let (device, flags) = (env.arg(0), env.arg(1));
    crate::run_service_with(env, |env| {
        call(calls::set_exception_mode(env, device, flags))
    })
}

fn exception_mode(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| {
        status(calls::state(env, device).map(|state| state.exception_mode))
    })
}

#[cfg(not(feature = "gpu"))]
fn unsupported_output(env: &mut Env<'_>, slot: u32, error: u32) -> Outcome {
    let output = env.arg(slot);
    if output != 0 {
        env.with_service_env(|env| {
            let _ = write(env, output, 0u32);
        });
    }
    Outcome::Return(error)
}

fn open_shared(env: &mut Env<'_>) -> Outcome {
    let (device, handle, iid, out) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    crate::run_service_with(env, |env| {
        call((|| {
            write(env, out, 0u32)?;
            #[cfg(feature = "gpu")]
            {
                report(env, device)?;
                let iid = read(env, iid)?;
                let resource = dxgi::shared::open_legacy(env, device, handle, iid)?;
                write(env, out, resource)
            }
            #[cfg(not(feature = "gpu"))]
            {
                let _ = (device, handle, iid);
                Err(Error::InvalidArgument)
            }
        })())
    })
}
fn open_shared_nt(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    return dxgi::shared::open_shared_nt(env);
    #[cfg(not(feature = "gpu"))]
    unsupported_output(env, 3, 0x80070057)
}

fn open_shared_by_name(env: &mut Env<'_>) -> Outcome {
    #[cfg(feature = "gpu")]
    return dxgi::shared::open_shared_by_name(env);
    #[cfg(not(feature = "gpu"))]
    unsupported_output(env, 4, 0x80070057)
}

fn create_query(env: &mut Env<'_>) -> Outcome {
    new_query(env, false)
}

fn create_predicate(env: &mut Env<'_>) -> Outcome {
    new_query(env, true)
}

fn new_query(env: &mut Env<'_>, predicate: bool) -> Outcome {
    let (device, desc, out) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |env| {
        status((|| {
            report(env, device)?;
            let query = Query::new(read(env, desc)?, predicate)?;
            let face = if predicate {
                "ID3D11Predicate"
            } else {
                "ID3D11Query"
            };
            output(env, out, |env| calls::query(env, device, face, query))
        })())
    })
}

pub(super) fn query_size(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    crate::run_service_with(env, |env| {
        status(ops::object(env, table(env), this).and_then(|object| {
            object
                .query()
                .map(|query| query.kind.size())
                .ok_or(Error::InvalidArgument)
        }))
    })
}

pub(super) fn query_desc(env: &mut Env<'_>) -> Outcome {
    let (pointer, out) = (env.arg(0), env.arg(1));
    crate::run_service_with(env, |env| {
        call((|| {
            let query = ops::object(env, table(env), pointer)?
                .query()
                .ok_or(Error::InvalidArgument)?;
            write(env, out, query.desc)
        })())
    })
}

pub(super) const MULTITHREAD: (&str, &[Slot]) = (
    "ID3D11Multithread",
    &[
        (
            "ID3D11Multithread::QueryInterface",
            query,
            ImplementationLevel::Implement,
        ),
        (
            "ID3D11Multithread::AddRef",
            add_ref,
            ImplementationLevel::Implement,
        ),
        (
            "ID3D11Multithread::Release",
            release,
            ImplementationLevel::Implement,
        ),
        (
            "ID3D11Multithread::Enter",
            enter,
            ImplementationLevel::Implement,
        ),
        (
            "ID3D11Multithread::Leave",
            leave,
            ImplementationLevel::Implement,
        ),
        (
            "ID3D11Multithread::SetMultithreadProtected",
            set_protected,
            ImplementationLevel::State,
        ),
        (
            "ID3D11Multithread::GetMultithreadProtected",
            protected,
            ImplementationLevel::State,
        ),
    ],
);

fn enter(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| calls::enter(env, device))
}
fn leave(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| call(calls::leave(env, device)))
}
fn set_protected(env: &mut Env<'_>) -> Outcome {
    let (device, value) = (env.arg(0), env.arg(1) != 0);
    crate::run_service_with(env, |env| {
        status(calls::set_protected(env, device, value).map(u32::from))
    })
}
fn protected(env: &mut Env<'_>) -> Outcome {
    let device = env.arg(0);
    crate::run_service_with(env, |env| {
        status(calls::state(env, device).map(|state| u32::from(state.multithreaded)))
    })
}
