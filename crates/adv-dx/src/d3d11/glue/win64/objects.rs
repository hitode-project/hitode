//! Microsoft x64 entries for Direct3D 11 child objects, DXGI device/resource/surface/mutex faces,
//! and Direct3D 10 / 10.1 interop faces.
use super::super::context::win64 as ctx64;
use super::super::device::win64 as dev64;
#[cfg(feature = "gpu")]
use super::super::win64::read_wide_string;
use super::super::win64::{
    Interfaces, Output, add_ref, array, check_write, found, get_private, interfaces, optional,
    output, output_array, query, read, related, release, retire64, set_private,
    set_private_interface, write,
};
use super::super::*;
use crate::d3d11::{
    desc::{Buffer, PipelineState, Shader, Texture, ViewDesc},
    object::ClassInstance,
    state::{Stage, VIEWPORTS},
};
use crate::dxgi as dxgi_front;
use crate::win64::{Call, Entry, Interface, entries};
#[cfg(feature = "gpu")]
use crate::win64::{handle, wide_handle};
use adv_abi::gfx_iids::*;
use adv_abi::guest::{GuestPtr64, Handle64, Usize64};
use adv_abi::types::*;
use adv_cpu::amd64::Access;

/// `D3D10_SO_DECLARATION_ENTRY` in 64-bit layout.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct StreamOutputEntry10_64 {
    semantic: GuestPtr64<u8>,
    index: u32,
    start: u8,
    count: u8,
    slot: u8,
    _padding: u8,
}

/// `SECURITY_ATTRIBUTES` in 64-bit layout.
#[cfg(feature = "gpu")]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SecurityAttributes64 {
    length: u32,
    _padding0: u32,
    descriptor: u64,
    inherit: i32,
    _padding1: u32,
}

/// `D3D10_MAPPED_TEXTURE3D` in 64-bit layout.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MappedTexture3D64 {
    data: u64,
    row_pitch: u32,
    depth_pitch: u32,
}

macro_rules! d3d11_child_entries {
    ($($face:literal { $($method:ident => $handler:ident $(($($given:expr),+))?),* $(,)? })+) => {
        mod d3d11_child_table {
            use super::*;
            entries!(pub(super) fn lookup {
                $($face {
                    QueryInterface => query,
                    AddRef => add_ref,
                    Release => release,
                    GetDevice => related(Object::device),
                    GetPrivateData => get_private,
                    SetPrivateData => set_private,
                    SetPrivateDataInterface => set_private_interface,
                    $($method => $handler $(($($given),+))?,)*
                })+
            });
        }
    };
}

d3d11_child_entries! {
    "ID3DDeviceContextState" {}
    "ID3D11CommandList" {
        GetContextFlags => list_flags,
    }
    "ID3D11VertexShader" {}
    "ID3D11PixelShader" {}
    "ID3D11ComputeShader" {}
    "ID3D11GeometryShader" {}
    "ID3D11HullShader" {}
    "ID3D11DomainShader" {}
    "ID3D11InputLayout" {}
    "ID3D11ClassLinkage" {
        GetClassInstance => get_class_instance,
        CreateClassInstance => create_class_instance,
    }
    "ID3D11ClassInstance" {
        GetClassLinkage => get_class_linkage,
        GetDesc => class_desc,
        GetInstanceName => instance_name,
        GetTypeName => type_name,
    }
    "ID3D11Query" {
        GetDataSize => query_size,
        GetDesc => query_desc,
    }
    "ID3D11Predicate" {
        GetDataSize => query_size,
        GetDesc => query_desc,
    }
    "ID3D11Buffer" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        GetDesc => resource_desc,
    }
    "ID3D11Texture1D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        GetDesc => resource_desc,
    }
    "ID3D11Texture2D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        GetDesc => resource_desc,
    }
    "ID3D11Texture3D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        GetDesc => resource_desc,
    }
    "ID3D11ShaderResourceView" {
        GetResource => get_resource,
        GetDesc => view_desc,
    }
    "ID3D11RenderTargetView" {
        GetResource => get_resource,
        GetDesc => view_desc,
    }
    "ID3D11DepthStencilView" {
        GetResource => get_resource,
        GetDesc => view_desc,
    }
    "ID3D11UnorderedAccessView" {
        GetResource => get_resource,
        GetDesc => view_desc,
    }
    "ID3D11BlendState1" {
        GetDesc => pipeline_desc(false),
        GetDesc1 => pipeline_desc(true),
    }
    "ID3D11DepthStencilState" {
        GetDesc => pipeline_desc(false),
    }
    "ID3D11RasterizerState1" {
        GetDesc => pipeline_desc(false),
        GetDesc1 => pipeline_desc(true),
    }
    "ID3D11SamplerState" {
        GetDesc => pipeline_desc(false),
    }
}

mod dxgi_face_table {
    use super::*;
    entries!(pub(super) fn lookup {
        "IDXGIDevice3" {
            QueryInterface => query,
            AddRef => add_ref,
            Release => release,
            SetPrivateData => set_private,
            SetPrivateDataInterface => set_private_interface,
            GetPrivateData => get_private,
            GetParent => dxgi_device_parent,
            GetAdapter => dxgi_device_adapter,
            CreateSurface => dxgi_create_surface,
            QueryResourceResidency => dxgi_residency,
            SetGPUThreadPriority => dxgi_set_priority,
            GetGPUThreadPriority => dxgi_get_priority,
            SetMaximumFrameLatency => dxgi_set_latency,
            GetMaximumFrameLatency => dxgi_get_latency,
            OfferResources => dxgi_offer_resources,
            ReclaimResources => dxgi_reclaim_resources,
            EnqueueSetEvent => dxgi_enqueue_event,
            Trim => dxgi_trim,
        }
        "IDXGISurface2" {
            QueryInterface => query,
            AddRef => add_ref,
            Release => release,
            SetPrivateData => set_private,
            SetPrivateDataInterface => set_private_interface,
            GetPrivateData => get_private,
            GetParent => dxgi_surface_device,
            GetDevice => dxgi_surface_device,
            GetDesc => dxgi_surface_desc,
            Map => dxgi_surface_map,
            Unmap => dxgi_surface_unmap,
            GetDC => dxgi_surface_get_dc,
            ReleaseDC => dxgi_surface_release_dc,
            GetResource => dxgi_surface_resource,
        }
        "IDXGIResource1" {
            QueryInterface => query,
            AddRef => add_ref,
            Release => release,
            SetPrivateData => set_private,
            SetPrivateDataInterface => set_private_interface,
            GetPrivateData => get_private,
            GetParent => dxgi_surface_device,
            GetDevice => dxgi_surface_device,
            GetSharedHandle => dxgi_resource_shared_handle,
            GetUsage => dxgi_resource_usage,
            SetEvictionPriority => set_eviction_priority,
            GetEvictionPriority => dxgi_eviction_priority,
            CreateSubresourceSurface => dxgi_subresource_surface,
            CreateSharedHandle => dxgi_create_shared_handle,
        }
        "IDXGIKeyedMutex" {
            QueryInterface => query,
            AddRef => add_ref,
            Release => release,
            SetPrivateData => set_private,
            SetPrivateDataInterface => set_private_interface,
            GetPrivateData => get_private,
            GetParent => dxgi_surface_device,
            GetDevice => dxgi_surface_device,
            AcquireSync => dxgi_acquire_sync,
            ReleaseSync => dxgi_release_sync,
        }
    });
}

macro_rules! d3d10_child_entries {
    ($($face:literal { $($method:ident => $handler:ident $(($($given:expr),+))?),* $(,)? })+) => {
        mod d3d10_child_table {
            use super::*;
            entries!(pub(super) fn lookup {
                $($face {
                    QueryInterface => query,
                    AddRef => add_ref,
                    Release => release,
                    GetDevice => d3d10_child_device,
                    GetPrivateData => get_private,
                    SetPrivateData => set_private,
                    SetPrivateDataInterface => set_private_interface,
                    $($method => $handler $(($($given),+))?,)*
                })+
            });
        }
    };
}

d3d10_child_entries! {
    "ID3D10Buffer" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        Map => d3d10_map_buffer,
        Unmap => d3d10_unmap_buffer,
        GetDesc => d3d10_resource_desc,
    }
    "ID3D10Texture1D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        Map => d3d10_map_texture1d,
        Unmap => d3d10_unmap_texture,
        GetDesc => d3d10_resource_desc,
    }
    "ID3D10Texture2D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        Map => d3d10_map_texture2d,
        Unmap => d3d10_unmap_texture,
        GetDesc => d3d10_resource_desc,
    }
    "ID3D10Texture3D" {
        GetType => resource_type,
        SetEvictionPriority => set_eviction_priority,
        GetEvictionPriority => get_eviction_priority,
        Map => d3d10_map_texture3d,
        Unmap => d3d10_unmap_texture,
        GetDesc => d3d10_resource_desc,
    }
    "ID3D10ShaderResourceView1" {
        GetResource => d3d10_child_resource,
        GetDesc => d3d10_view_desc,
        GetDesc1 => d3d10_view_desc,
    }
    "ID3D10RenderTargetView" {
        GetResource => d3d10_child_resource,
        GetDesc => d3d10_view_desc,
    }
    "ID3D10DepthStencilView" {
        GetResource => d3d10_child_resource,
        GetDesc => d3d10_view_desc,
    }
    "ID3D10InputLayout" {}
    "ID3D10VertexShader" {}
    "ID3D10GeometryShader" {}
    "ID3D10PixelShader" {}
    "ID3D10BlendState1" {
        GetDesc => d3d10_blend_desc,
        GetDesc1 => d3d10_blend_desc1,
    }
    "ID3D10DepthStencilState" {
        GetDesc => pipeline_desc(false),
    }
    "ID3D10SamplerState" {
        GetDesc => pipeline_desc(false),
    }
    "ID3D10RasterizerState" {
        GetDesc => pipeline_desc(false),
    }
    "ID3D10Query" {
        Begin => d3d10_query_begin,
        End => d3d10_query_end,
        GetData => d3d10_query_get_data,
        GetDataSize => query_size,
        GetDesc => query_desc,
    }
    "ID3D10Predicate" {
        Begin => d3d10_query_begin,
        End => d3d10_query_end,
        GetData => d3d10_query_get_data,
        GetDataSize => query_size,
        GetDesc => query_desc,
    }
}

mod d3d10_device_table {
    use super::*;
    entries!(pub(super) fn lookup {
        "ID3D10Device1" {
            QueryInterface => d3d10_device_query,
            AddRef => d3d10_device_add_ref,
            Release => d3d10_device_release,
            VSSetConstantBuffers => d3d10_set_constants(Stage::Vertex),
            PSSetShaderResources => d3d10_set_srvs(Stage::Pixel),
            PSSetShader => d3d10_set_shader(Stage::Pixel),
            PSSetSamplers => d3d10_set_samplers(Stage::Pixel),
            VSSetShader => d3d10_set_shader(Stage::Vertex),
            DrawIndexed => d3d10_draw_indexed,
            Draw => d3d10_draw,
            PSSetConstantBuffers => d3d10_set_constants(Stage::Pixel),
            IASetInputLayout => d3d10_set_layout,
            IASetVertexBuffers => d3d10_set_vertices,
            IASetIndexBuffer => d3d10_set_index,
            DrawIndexedInstanced => d3d10_draw_indexed_instanced,
            DrawInstanced => d3d10_draw_instanced,
            GSSetConstantBuffers => d3d10_set_constants(Stage::Geometry),
            GSSetShader => d3d10_set_shader(Stage::Geometry),
            IASetPrimitiveTopology => d3d10_set_topology,
            VSSetShaderResources => d3d10_set_srvs(Stage::Vertex),
            VSSetSamplers => d3d10_set_samplers(Stage::Vertex),
            SetPredication => d3d10_set_predication,
            GSSetShaderResources => d3d10_set_srvs(Stage::Geometry),
            GSSetSamplers => d3d10_set_samplers(Stage::Geometry),
            OMSetRenderTargets => d3d10_set_targets,
            OMSetBlendState => d3d10_set_blend,
            OMSetDepthStencilState => d3d10_set_depth,
            SOSetTargets => d3d10_set_stream_output,
            DrawAuto => d3d10_draw_auto,
            RSSetState => d3d10_set_rasterizer,
            RSSetViewports => d3d10_set_viewports,
            RSSetScissorRects => d3d10_set_scissors,
            CopySubresourceRegion => d3d10_copy_region,
            CopyResource => d3d10_copy_resource,
            ClearRenderTargetView => d3d10_clear_color,
            ClearDepthStencilView => d3d10_clear_depth,
            GenerateMips => d3d10_generate_mips,
            ResolveSubresource => d3d10_resolve,
            VSGetConstantBuffers => d3d10_get_constants(Stage::Vertex),
            PSGetShaderResources => d3d10_get_srvs(Stage::Pixel),
            PSGetShader => d3d10_get_shader(Stage::Pixel),
            PSGetSamplers => d3d10_get_samplers(Stage::Pixel),
            VSGetShader => d3d10_get_shader(Stage::Vertex),
            PSGetConstantBuffers => d3d10_get_constants(Stage::Pixel),
            IAGetInputLayout => d3d10_get_layout,
            IAGetVertexBuffers => d3d10_get_vertices,
            IAGetIndexBuffer => d3d10_get_index,
            GSGetConstantBuffers => d3d10_get_constants(Stage::Geometry),
            GSGetShader => d3d10_get_shader(Stage::Geometry),
            IAGetPrimitiveTopology => d3d10_get_topology,
            VSGetShaderResources => d3d10_get_srvs(Stage::Vertex),
            VSGetSamplers => d3d10_get_samplers(Stage::Vertex),
            GetPredication => d3d10_get_predication,
            GSGetShaderResources => d3d10_get_srvs(Stage::Geometry),
            GSGetSamplers => d3d10_get_samplers(Stage::Geometry),
            OMGetRenderTargets => d3d10_get_targets,
            OMGetBlendState => d3d10_get_blend,
            OMGetDepthStencilState => d3d10_get_depth,
            SOGetTargets => d3d10_get_stream_output,
            RSGetState => d3d10_get_rasterizer,
            RSGetViewports => d3d10_get_viewports,
            RSGetScissorRects => d3d10_get_scissors,
            GetDeviceRemovedReason => d3d10_removed_reason,
            SetExceptionMode => d3d10_set_exception_mode,
            GetExceptionMode => d3d10_exception_mode,
            GetPrivateData => get_private,
            SetPrivateData => set_private,
            SetPrivateDataInterface => set_private_interface,
            ClearState => d3d10_clear_state,
            Flush => d3d10_flush,
            CreateBuffer => d3d10_create_buffer,
            CreateTexture1D => d3d10_create_texture_1d,
            CreateTexture2D => d3d10_create_texture_2d,
            CreateTexture3D => d3d10_create_texture_3d,
            CreateShaderResourceView => d3d10_create_srv,
            CreateShaderResourceView1 => d3d10_create_srv,
            CreateRenderTargetView => d3d10_create_rtv,
            CreateDepthStencilView => d3d10_create_dsv,
            CreateInputLayout => d3d10_create_input_layout,
            CreateVertexShader => d3d10_create_shader(crate::shader::ir::Stage::Vertex, "ID3D11VertexShader"),
            CreateGeometryShader => d3d10_create_shader(crate::shader::ir::Stage::Geometry, "ID3D11GeometryShader"),
            CreateGeometryShaderWithStreamOutput => d3d10_create_so_shader,
            CreatePixelShader => d3d10_create_shader(crate::shader::ir::Stage::Pixel, "ID3D11PixelShader"),
            CreateBlendState => d3d10_create_blend,
            CreateBlendState1 => d3d10_create_blend1,
            CreateDepthStencilState => d3d10_create_depth_stencil,
            CreateRasterizerState => d3d10_create_rasterizer,
            CreateSamplerState => d3d10_create_sampler,
            CreateQuery => d3d10_create_query(false),
            CreatePredicate => d3d10_create_query(true),
            CreateCounter => d3d10_check_counter,
            CheckFormatSupport => d3d10_check_format_support,
            CheckMultisampleQualityLevels => d3d10_multisample_quality,
            CheckCounterInfo => d3d10_counter_info,
            CheckCounter => d3d10_check_counter,
            GetCreationFlags => d3d10_creation_flags,
            OpenSharedResource => d3d10_open_shared,
            SetTextFilterSize => d3d10_set_text_filter,
            GetTextFilterSize => d3d10_get_text_filter,
            GetFeatureLevel => d3d10_feature_level,
        }
    });
}

pub(super) fn lookup(name: &str) -> Option<Entry> {
    d3d11_child_table::lookup(name)
        .or_else(|| dxgi_face_table::lookup(name))
        .or_else(|| d3d10_device_table::lookup(name))
        .or_else(|| d3d10_child_table::lookup(name))
}

#[cfg(test)]
pub(super) fn method_tables() -> [&'static [&'static str]; 4] {
    [
        d3d11_child_table::METHODS,
        dxgi_face_table::METHODS,
        d3d10_device_table::METHODS,
        d3d10_child_table::METHODS,
    ]
}

// =========================================================================
// Direct3D 11 child object methods
// =========================================================================

fn list_flags(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let env = &call.env();
    let flags = table(env)
        .get(&env.services.objects, this.0)
        .and_then(Object::command_list)
        .map_or(0, |list| list.flags);
    ServiceOutcome::Return(flags)
}

fn get_class_instance(
    call: &mut Call<'_>,
    (linkage_iface, name, index, out): (Interface, GuestPtr64<u8>, u32, Output),
) -> ServiceOutcome {
    status((|| {
        {
            let env = &call.env();
            ops::object(env, table(env), linkage_iface.0)?
                .class_linkage()
                .ok_or(Error::InvalidArgument)?;
        }
        let name = dev64::semantic_name(call, name)?;
        let (device, instance) =
            linkage::declared_instance(&mut call.env(), linkage_iface.0, name, index)?;
        output(call, out, |env| {
            linkage::new_instance(env, device, instance)
        })
    })())
}

fn create_class_instance(
    call: &mut Call<'_>,
    (linkage_iface, name, cb, vector, texture, sampler, out): (
        Interface,
        GuestPtr64<u8>,
        u32,
        u32,
        u32,
        u32,
        Output,
    ),
) -> ServiceOutcome {
    status((|| {
        {
            let env = &call.env();
            ops::object(env, table(env), linkage_iface.0)?
                .class_linkage()
                .ok_or(Error::InvalidArgument)?;
        }
        let class = dev64::semantic_name(call, name)?;
        let bases = [cb, vector, texture, sampler];
        let (device, instance) =
            linkage::created_instance(&call.env(), linkage_iface.0, class, bases)?;
        output(call, out, |env| {
            linkage::new_instance(env, device, instance)
        })
    })())
}

fn get_class_linkage(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    found(call, out, |env| {
        ops::related(env, table(env), this.0, |object| {
            object.class_instance().map(|instance| instance.linkage)
        })
    })
}

fn class_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3D11_CLASS_INSTANCE_DESC>),
) -> ServiceOutcome {
    super::call((|| {
        let desc = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .class_instance()
                .ok_or(Error::InvalidArgument)?
                .desc
        };
        write(call, out, desc)
    })())
}

fn instance_name(
    call: &mut Call<'_>,
    args: (Interface, GuestPtr64<u8>, GuestPtr64<Usize64>),
) -> ServiceOutcome {
    class_name(call, args, |instance| &instance.name)
}

fn type_name(
    call: &mut Call<'_>,
    args: (Interface, GuestPtr64<u8>, GuestPtr64<Usize64>),
) -> ServiceOutcome {
    class_name(call, args, |instance| &instance.class)
}

fn class_name(
    call: &mut Call<'_>,
    (this, out, size): (Interface, GuestPtr64<u8>, GuestPtr64<Usize64>),
    select: impl FnOnce(&ClassInstance) -> &[u8],
) -> ServiceOutcome {
    super::call((|| {
        let mut bytes = {
            let env = &call.env();
            let value = select(
                ops::object(env, table(env), this.0)?
                    .class_instance()
                    .ok_or(Error::InvalidArgument)?,
            );
            [value, &[0]].concat()
        };
        let required = bytes.len() as u64;
        if !out.is_null() {
            let capacity = read(call, size)?.0.min(required) as usize;
            if capacity != 0 {
                bytes[capacity - 1] = 0;
                call.write_bytes(out, &bytes[..capacity])
                    .map_err(|_| Error::InvalidArgument)?;
            }
        }
        write(call, size, Usize64(required))
    })())
}

fn query_size(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let env = &call.env();
    status(ops::object(env, table(env), this.0).and_then(|object| {
        object
            .query()
            .map(|query| query.kind.size())
            .ok_or(Error::InvalidArgument)
    }))
}

fn query_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3D11_QUERY_DESC>),
) -> ServiceOutcome {
    super::call((|| {
        let desc = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .query()
                .ok_or(Error::InvalidArgument)?
                .desc
        };
        write(call, out, desc)
    })())
}

fn resource_type(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> ServiceOutcome {
    super::call((|| {
        let dim = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
                .dimension()
        };
        write(call, out, dim)
    })())
}

fn set_eviction_priority(call: &mut Call<'_>, (this, value): (Interface, u32)) -> ServiceOutcome {
    let env = &mut call.env();
    if let Ok(obj) = ops::object_mut(env, table(env), this.0) {
        obj.set_priority(value);
    }
    ServiceOutcome::Return(0)
}

fn get_eviction_priority(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let env = &call.env();
    ServiceOutcome::Return(
        ops::object(env, table(env), this.0)
            .ok()
            .and_then(Object::priority)
            .unwrap_or(0),
    )
}

fn resource_desc(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u8>)) -> ServiceOutcome {
    super::call((|| {
        let resource = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
        };
        match resource {
            Resource::Buffer(buffer) => write(call, out.cast(), buffer.desc()),
            Resource::Texture(texture) => match texture.kind() {
                TextureKind::D1 => write(call, out.cast(), texture.desc_1d()),
                TextureKind::D2 => write(call, out.cast(), texture.desc_2d()),
                TextureKind::D3 => write(call, out.cast(), texture.desc_3d()),
            },
        }
    })())
}

fn get_resource(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    found(call, out, |env| {
        ops::related(env, table(env), this.0, |obj| {
            obj.view().map(|(resource, _)| resource)
        })
    })
}

fn view_desc(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u8>)) -> ServiceOutcome {
    super::call((|| {
        let view = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .view()
                .ok_or(Error::InvalidArgument)?
                .1
                .clone()
        };
        match view.kind() {
            ViewKind::ShaderResource => write(call, out.cast(), view.srv_desc()),
            ViewKind::RenderTarget => write(call, out.cast(), view.rtv_desc()),
            ViewKind::DepthStencil => write(call, out.cast(), view.dsv_desc()),
            ViewKind::UnorderedAccess => write(call, out.cast(), view.uav_desc()),
        }
    })())
}

fn pipeline_desc(
    call: &mut Call<'_>,
    version1: bool,
    (this, out): (Interface, GuestPtr64<u8>),
) -> ServiceOutcome {
    super::call((|| {
        let pipeline = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .pipeline()
                .cloned()
                .ok_or(Error::InvalidArgument)?
        };
        match pipeline {
            PipelineState::Blend(desc) if version1 => write(call, out.cast(), *desc),
            PipelineState::Blend(desc) => write(
                call,
                out.cast(),
                D3D11_BLEND_DESC {
                    AlphaToCoverageEnable: desc.AlphaToCoverageEnable,
                    IndependentBlendEnable: desc.IndependentBlendEnable,
                    RenderTarget: desc
                        .RenderTarget
                        .map(|target| D3D11_RENDER_TARGET_BLEND_DESC {
                            BlendEnable: target.BlendEnable,
                            SrcBlend: target.SrcBlend,
                            DestBlend: target.DestBlend,
                            BlendOp: target.BlendOp,
                            SrcBlendAlpha: target.SrcBlendAlpha,
                            DestBlendAlpha: target.DestBlendAlpha,
                            BlendOpAlpha: target.BlendOpAlpha,
                            RenderTargetWriteMask: target.RenderTargetWriteMask,
                            _padding0: [0; 3],
                        }),
                },
            ),
            PipelineState::Rasterizer(desc) if version1 => write(call, out.cast(), desc),
            PipelineState::Rasterizer(desc) => write(
                call,
                out.cast(),
                bytemuck::pod_read_unaligned::<D3D11_RASTERIZER_DESC>(
                    &bytemuck::bytes_of(&desc)[..size_of::<D3D11_RASTERIZER_DESC>()],
                ),
            ),
            PipelineState::DepthStencil(desc) => write(call, out.cast(), desc),
            PipelineState::Sampler(desc) => write(call, out.cast(), desc),
        }
    })())
}

// =========================================================================
// DXGI faces on D3D11 objects
// =========================================================================

fn dxgi_device_state<'a>(
    env: &'a ServiceEnv<'_>,
    this: Interface,
) -> Result<&'a super::super::super::object::Device, Error> {
    ops::object(env, table(env), this.0)?
        .device_state()
        .ok_or(Error::InvalidArgument)
}

fn dxgi_retain_adapter(call: &mut Call<'_>, adapter: u32, iid: Iid, out: Output) -> ServiceOutcome {
    found(call, out, |env| {
        Ok(dxgi_front::query_adapter(env, adapter, iid)?)
    })
}

fn dxgi_device_adapter(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    match dxgi_device_state(&call.env(), this).map(|state| state.adapter) {
        Ok(pointer) => dxgi_retain_adapter(call, pointer, IID_IDXGIADAPTER, out),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn dxgi_device_parent(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let adapter = match dxgi_device_state(&call.env(), this) {
        Ok(state) => state.adapter,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    let iid = match read(call, iid) {
        Ok(iid) => iid,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    dxgi_retain_adapter(call, adapter, iid, out)
}

fn dxgi_create_surface(
    call: &mut Call<'_>,
    (face, desc, count, usage, shared, out): (
        Interface,
        GuestPtr64<DXGI_SURFACE_DESC>,
        u32,
        u32,
        GuestPtr64<u8>,
        Output,
    ),
) -> ServiceOutcome {
    super::call((|| {
        dxgi_device_state(&call.env(), face)?;
        if count == 0 || !shared.is_null() || usage & !(16 | 32 | 256 | 1024) != 0 {
            return Err(Error::Dxgi(dxgi_front::Error::InvalidCall));
        }
        let desc = read(call, desc)?;
        let bytes = (count as usize)
            .checked_mul(size_of::<u64>())
            .ok_or(Error::InvalidArgument)?;
        call.range(out, bytes, Access::Write)
            .map_err(|_| Error::InvalidArgument)?;
        let surfaces = dxgi::create_surface_op(&mut call.env(), face.0, desc, count, usage)?;
        let wide: Vec<u64> = surfaces.into_iter().map(u64::from).collect();
        call.write_bytes(out.cast(), bytemuck::cast_slice(&wide))
            .map_err(|_| Error::InvalidArgument)
    })())
}

fn dxgi_residency(
    call: &mut Call<'_>,
    (this, pointers, out, count): (Interface, Interfaces, GuestPtr64<u32>, u32),
) -> ServiceOutcome {
    super::call((|| {
        dxgi_device_state(&call.env(), this)?;
        let resources = interfaces(call, pointers, count)?;
        dxgi::validate_resources_slice(&call.env(), this.0, &resources)?;
        let resident = vec![1u32; count as usize];
        output_array(call, out, &resident)
    })())
}

fn dxgi_set_priority(call: &mut Call<'_>, (this, value): (Interface, i32)) -> ServiceOutcome {
    super::call((|| {
        if !(-7..=7).contains(&value) {
            return Err(Error::InvalidArgument);
        }
        let env = &mut call.env();
        let state = ops::object_mut(env, table(env), this.0)?
            .device_state_mut()
            .ok_or(Error::InvalidArgument)?;
        state.priority = value;
        Ok(())
    })())
}

fn dxgi_get_priority(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<i32>),
) -> ServiceOutcome {
    super::call((|| {
        let value = dxgi_device_state(&call.env(), this)?.priority;
        write(call, out, value)
    })())
}

fn dxgi_set_latency(call: &mut Call<'_>, (this, value): (Interface, u32)) -> ServiceOutcome {
    super::call((|| {
        if value > 16 {
            return Err(Error::InvalidArgument);
        }
        let env = &mut call.env();
        let state = ops::object_mut(env, table(env), this.0)?
            .device_state_mut()
            .ok_or(Error::InvalidArgument)?;
        state.latency = if value == 0 { 3 } else { value };
        Ok(())
    })())
}

fn dxgi_get_latency(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        let value = dxgi_device_state(&call.env(), this)?.latency;
        write(call, out, value)
    })())
}

fn dxgi_offer_resources(
    call: &mut Call<'_>,
    (this, count, pointers, priority): (Interface, u32, Interfaces, u32),
) -> ServiceOutcome {
    super::call((|| {
        dxgi_device_state(&call.env(), this)?;
        if !(1..=3).contains(&priority) {
            return Err(Error::InvalidArgument);
        }
        let resources = interfaces(call, pointers, count)?;
        dxgi::validate_resources_slice(&call.env(), this.0, &resources)
    })())
}

fn dxgi_reclaim_resources(
    call: &mut Call<'_>,
    (this, count, pointers, out): (Interface, u32, Interfaces, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        dxgi_device_state(&call.env(), this)?;
        let resources = interfaces(call, pointers, count)?;
        dxgi::validate_resources_slice(&call.env(), this.0, &resources)?;
        if !out.is_null() {
            let zeros = vec![0u32; count as usize];
            output_array(call, out, &zeros)?;
        }
        Ok(())
    })())
}

fn dxgi_enqueue_event(call: &mut Call<'_>, (this, event): (Interface, Handle64)) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    return super::call((|| {
        let event = handle(event);
        if event == 0 {
            return Err(Error::InvalidArgument);
        }
        let env = &mut call.env();
        if dxgi_device_state(env, this)?.null_device {
            let signal = env.ext.get::<State>().signal_event;
            return signal(env, event)
                .then_some(())
                .ok_or(Error::InvalidArgument);
        }
        gpu::enqueue_event(env.ext, event)
    })());
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, this, event);
        ServiceOutcome::Return(dxgi_front::Error::Unavailable.hresult())
    }
}

fn dxgi_trim(call: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    if let Ok(execution) = gpu::execution(call.env().ext) {
        execution.trim();
    }
    #[cfg(not(feature = "gpu"))]
    let _ = call;
    ServiceOutcome::Return(0)
}

fn dxgi_surface_device(
    call: &mut Call<'_>,
    (surface, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    let device = {
        let env = &call.env();
        ops::object(env, table(env), surface.0)
            .and_then(|object| object.device().ok_or(Error::InvalidArgument))
    };
    let iid = device.and_then(|device| Ok((device, read(call, iid)?)));
    found(call, out, |env| {
        let (device, iid) = iid?;
        Ok(table(env).query(&mut env.services.objects, device, iid)?)
    })
}

fn dxgi_surface_desc(
    call: &mut Call<'_>,
    (surface, out): (Interface, GuestPtr64<DXGI_SURFACE_DESC>),
) -> ServiceOutcome {
    super::call((|| {
        let desc = {
            let env = &call.env();
            let Resource::Texture(texture) = ops::object(env, table(env), surface.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
            else {
                return Err(Error::InvalidArgument);
            };
            let desc = texture.desc_2d();
            DXGI_SURFACE_DESC {
                Width: desc.Width,
                Height: desc.Height,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
            }
        };
        write(call, out, desc)
    })())
}

fn dxgi_surface_map(
    call: &mut Call<'_>,
    (surface, out, flags): (Interface, GuestPtr64<u8>, u32),
) -> ServiceOutcome {
    super::call((|| {
        let mode = match flags {
            1 => 1,
            2 => 2,
            3 => 3,
            6 => 4,
            _ => return Err(dxgi_front::Error::InvalidCall.into()),
        };
        let pointer = {
            let env = &call.env();
            table(env)
                .canonical(&env.services.objects, surface.0)
                .ok_or(Error::InvalidArgument)?
        };
        // DXGI_MAPPED_RECT in Win64: Pitch (i32 @ 0), pad (4 @ 4), pBits (u64 @ 8).
        call.range(out, 16, Access::Write)
            .map_err(|_| Error::InvalidArgument)?;
        let bits_at = out.offset(8).ok_or(Error::InvalidArgument)?.cast::<u64>();
        let mapped = context::map_subresource(&mut call.env(), pointer, 0, mode, 0);
        match mapped {
            Ok(mapped) => {
                write(call, out.cast::<i32>(), mapped.row_pitch as i32)?;
                write(call, bits_at, mapped.data)
            }
            Err(Error::Object(ObjectError::Exhausted)) => {
                let _ = write(call, out.cast::<i32>(), 0i32);
                let _ = write(call, bits_at, 0u64);
                Err(Error::Object(ObjectError::Exhausted))
            }
            Err(error) => Err(error),
        }
    })())
}

fn dxgi_surface_unmap(_call: &mut Call<'_>, (_surface,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn dxgi_surface_get_dc(
    call: &mut Call<'_>,
    (this, discard, out): (Interface, i32, GuestPtr64<Handle64>),
) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    {
        if call
            .env()
            .ext
            .try_get::<crate::interop::MemoryDc>()
            .is_none()
        {
            return ServiceOutcome::Return(dxgi_front::Error::Unavailable.hresult());
        }
        if let Err(error) = write(call, out, Handle64(0)) {
            return ServiceOutcome::Return(error.hresult());
        }
        dxgi::dc::get_op(&mut call.env(), this.0, discard != 0, move |env, result| {
            super::call(result.and_then(|dc| {
                env.vm
                    .mem_mut()
                    .write(out.addr(), bytemuck::bytes_of(&wide_handle(dc)))
                    .map_err(|_| Error::InvalidArgument)
            }))
        })
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, this, discard, out);
        ServiceOutcome::Return(dxgi_front::Error::Unavailable.hresult())
    }
}

fn dxgi_surface_release_dc(
    call: &mut Call<'_>,
    (this, _dirty): (Interface, GuestPtr64<RECT>),
) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    return dxgi::dc::release_op(&mut call.env(), this.0);
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, this, _dirty);
        ServiceOutcome::Return(dxgi_front::Error::Unavailable.hresult())
    }
}

fn dxgi_surface_resource(
    call: &mut Call<'_>,
    (surface, iid, out, subresource): (Interface, GuestPtr64<Iid>, Output, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        write(call, out, 0)?;
        optional(call, subresource, 0u32)?;
        let iid = read(call, iid)?;
        let env = &mut call.env();
        let resource = table(env).query(&mut env.services.objects, surface.0, iid)?;
        write(call, out, u64::from(resource))
    })())
}

fn dxgi_resource_shared_handle(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<Handle64>),
) -> ServiceOutcome {
    super::call((|| {
        use super::super::super::desc::Misc;
        let resource = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
        };
        if resource.misc().contains(Misc::SHARED_NTHANDLE) {
            return Err(Error::InvalidArgument);
        }
        if !resource.misc().shared() {
            return write(call, out, Handle64(0));
        }
        #[cfg(feature = "gpu")]
        {
            let handle = dxgi::shared::legacy_handle(&mut call.env(), this.0)?;
            write(call, out, wide_handle(handle))
        }
        #[cfg(not(feature = "gpu"))]
        Err(dxgi_front::Error::InvalidCall.into())
    })())
}

fn dxgi_resource_usage(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    use super::super::super::desc::Bind;
    super::call((|| {
        let desc = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
        };
        let mut usage = 0;
        for (bind, flag) in [
            (Bind::SHADER, 16),
            (Bind::RENDER_TARGET, 32),
            (Bind::UNORDERED, 1024),
        ] {
            if desc.bind().contains(bind) {
                usage |= flag;
            }
        }
        if desc.misc().shared() {
            usage |= 128;
        }
        write(call, out, usage)
    })())
}

fn dxgi_eviction_priority(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        let priority = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .priority()
                .ok_or(Error::InvalidArgument)?
        };
        write(call, out, priority)
    })())
}

fn dxgi_subresource_surface(
    call: &mut Call<'_>,
    (resource, subresource, out): (Interface, u32, Output),
) -> ServiceOutcome {
    found(call, out, |env| {
        if subresource != 0 {
            return Err(dxgi_front::Error::InvalidCall.into());
        }
        Ok(table(env).query(&mut env.services.objects, resource.0, IID_IDXGISURFACE2)?)
    })
}

fn dxgi_create_shared_handle(
    call: &mut Call<'_>,
    (resource, attributes, access, name, out): (
        Interface,
        GuestPtr64<u8>,
        u32,
        GuestPtr64<u16>,
        GuestPtr64<Handle64>,
    ),
) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    return super::call((|| {
        write(call, out, Handle64(0))?;
        if !dxgi::shared::valid_access(access) {
            return Err(Error::InvalidArgument);
        }
        let inherit = if attributes.is_null() {
            0
        } else {
            let attrs: SecurityAttributes64 = read(call, attributes.cast())?;
            u32::from(attrs.inherit != 0)
        };
        let name = (!name.is_null())
            .then(|| read_wide_string(call, name))
            .transpose()?;
        let handle = dxgi::shared::create_shared_handle_op(
            &mut call.env(),
            resource.0,
            inherit,
            access,
            name,
        )?;
        write(call, out, wide_handle(handle))
    })());
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, resource, attributes, access, name, out);
        ServiceOutcome::Return(dxgi_front::Error::InvalidCall.hresult())
    }
}

fn dxgi_acquire_sync(
    call: &mut Call<'_>,
    (this, key, ms): (Interface, u64, u32),
) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    return dxgi::shared::acquire_sync_op(&mut call.env(), this.0, key, ms);
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, this, key, ms);
        ServiceOutcome::Return(dxgi_front::Error::InvalidCall.hresult())
    }
}

fn dxgi_release_sync(call: &mut Call<'_>, (this, key): (Interface, u64)) -> ServiceOutcome {
    #[cfg(feature = "gpu")]
    return dxgi::shared::release_sync_op(&mut call.env(), this.0, key);
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (call, this, key);
        ServiceOutcome::Return(dxgi_front::Error::InvalidCall.hresult())
    }
}

// =========================================================================
// Direct3D 10 / 10.1 interop faces
// =========================================================================

/// Replace D3D11 interface pointers written to 64-bit guest `outputs` with their
/// D3D10 counterparts, retaining the D3D10 face and releasing the D3D11 one.
fn translate_outputs64(
    call: &mut Call<'_>,
    outputs: &[(Output, u32)],
    result: u32,
) -> ServiceOutcome {
    let mut retired = Release::default();
    for &(address, count) in outputs {
        if address.is_null() {
            continue;
        }
        for index in 0..count {
            let Some(at) = address.offset(u64::from(index)) else {
                break;
            };
            let Ok(wide) = call.read(at) else {
                break;
            };
            let pointer = wide as u32;
            if pointer == 0 {
                continue;
            }
            let target = {
                let env = &mut call.env();
                let table = table(env);
                let target = table
                    .get(&env.services.objects, pointer)
                    .unwrap()
                    .d3d10_face;
                if target == pointer {
                    continue;
                }
                if target != 0 && table.add_ref(&mut env.services.objects, target).is_err() {
                    continue;
                }
                target
            };
            let _ = call.write(at, u64::from(target));
            let env = &mut call.env();
            let released = table(env).release(&mut env.services.objects, pointer);
            retired.allocations.extend(released.allocations);
            retired
                .private_interfaces
                .extend(released.private_interfaces);
            retired
                .private_interfaces64
                .extend(released.private_interfaces64);
            #[cfg(feature = "gpu")]
            {
                retired.shared.extend(released.shared);
                retired.keyed_wakes.extend(released.keyed_wakes);
                retired.forgotten.extend(released.forgotten);
            }
        }
    }
    retired.references = result;
    retire64(call, retired)
}

/// Resolve the canonical D3D11 device behind an `ID3D10Device1` face.
fn canonical_device10(call: &mut Call<'_>, this: Interface) -> Result<Interface, Error> {
    let env = &call.env();
    let table = table(env);
    let device = table
        .canonical(&env.services.objects, this.0)
        .ok_or(Error::InvalidArgument)?;
    ops::object(env, table, device)?
        .device_state()
        .ok_or(Error::InvalidArgument)?;
    Ok(Interface(device))
}

fn d3d10_device_query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    if let Err(error) = canonical_device10(call, this) {
        return ServiceOutcome::Return(error.hresult());
    }
    query(call, (this, iid, out))
}

fn d3d10_device_add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    if canonical_device10(call, this).is_err() {
        return ServiceOutcome::Return(0);
    }
    add_ref(call, (this,))
}

fn d3d10_device_release(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    if canonical_device10(call, this).is_err() {
        return ServiceOutcome::Return(0);
    }
    release(call, (this,))
}

/// Run a D3D10 context method against the device's active immediate context.
fn with_active10(
    call: &mut Call<'_>,
    device: Interface,
    body: impl FnOnce(&mut Call<'_>, Interface) -> ServiceOutcome,
) -> ServiceOutcome {
    match d3d10::active_context(&call.env(), device.0) {
        Ok(Some(context)) => body(call, Interface(context)),
        Ok(None) => ServiceOutcome::Return(0),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

/// Run a D3D10 context getter and translate its output arrays to D3D10 faces.
fn with_active10_get(
    call: &mut Call<'_>,
    device: Interface,
    outputs: &[(Output, u32)],
    body: impl FnOnce(&mut Call<'_>, Interface) -> ServiceOutcome,
) -> ServiceOutcome {
    with_active10(call, device, |call, context| {
        let outcome = body(call, context);
        if matches!(outcome, ServiceOutcome::Return(0)) {
            translate_outputs64(call, outputs, 0)
        } else {
            outcome
        }
    })
}

/// Run a D3D10 device creator and translate its created output object to its
/// D3D10 face on `S_OK`.
fn with_device10_create(
    call: &mut Call<'_>,
    this: Interface,
    out: Output,
    body: impl FnOnce(&mut Call<'_>, Interface) -> ServiceOutcome,
) -> ServiceOutcome {
    let device = match canonical_device10(call, this) {
        Ok(device) => device,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    let outcome = body(call, device);
    if matches!(outcome, ServiceOutcome::Return(0)) && !out.is_null() {
        translate_outputs64(call, &[(out, 1)], 0)
    } else {
        outcome
    }
}

// --- ID3D10Device1 context setters & draws ---

fn d3d10_set_constants(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, buffers): (Interface, u32, u32, Interfaces),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_constants(call, stage, (ctx, first, count, buffers))
    })
}

fn d3d10_set_srvs(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, srvs): (Interface, u32, u32, Interfaces),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_srvs(call, stage, (ctx, first, count, srvs))
    })
}

fn d3d10_set_samplers(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, samplers): (Interface, u32, u32, Interfaces),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_samplers(call, stage, (ctx, first, count, samplers))
    })
}

fn d3d10_set_shader(
    call: &mut Call<'_>,
    stage: Stage,
    (device, shader): (Interface, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_shader(call, stage, (ctx, shader, Interfaces::default(), 0))
    })
}

fn d3d10_draw(
    call: &mut Call<'_>,
    (device, vertices, start): (Interface, u32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::draw(call, (ctx, vertices, start))
    })
}

fn d3d10_draw_indexed(
    call: &mut Call<'_>,
    (device, count, start, base): (Interface, u32, u32, i32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::draw_indexed(call, (ctx, count, start, base))
    })
}

fn d3d10_draw_instanced(
    call: &mut Call<'_>,
    (device, vertices, instances, start_v, start_i): (Interface, u32, u32, u32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::draw_instanced(call, (ctx, vertices, instances, start_v, start_i))
    })
}

fn d3d10_draw_indexed_instanced(
    call: &mut Call<'_>,
    (device, count, instances, start_i, base_v, start_inst): (Interface, u32, u32, u32, i32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::draw_indexed_instanced(call, (ctx, count, instances, start_i, base_v, start_inst))
    })
}

fn d3d10_draw_auto(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| ctx64::draw_auto(call, (ctx,)))
}

fn d3d10_set_layout(
    call: &mut Call<'_>,
    (device, layout): (Interface, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_layout(call, (ctx, layout))
    })
}

fn d3d10_set_vertices(
    call: &mut Call<'_>,
    (device, first, count, buffers, strides, offsets): (
        Interface,
        u32,
        u32,
        Interfaces,
        ctx64::Words,
        ctx64::Words,
    ),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_vertices(call, (ctx, first, count, buffers, strides, offsets))
    })
}

fn d3d10_set_index(
    call: &mut Call<'_>,
    (device, buffer, format, offset): (Interface, Interface, u32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_index(call, (ctx, buffer, format, offset))
    })
}

fn d3d10_set_topology(call: &mut Call<'_>, (device, topology): (Interface, u32)) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_topology(call, (ctx, topology))
    })
}

fn d3d10_set_predication(
    call: &mut Call<'_>,
    (device, predicate, value): (Interface, Interface, i32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_predication(call, (ctx, predicate, value))
    })
}

fn d3d10_set_targets(
    call: &mut Call<'_>,
    (device, count, targets, depth): (Interface, u32, Interfaces, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_targets(call, (ctx, count, targets, depth))
    })
}

fn d3d10_set_blend(
    call: &mut Call<'_>,
    (device, blend, factor, mask): (Interface, Interface, GuestPtr64<[f32; 4]>, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_blend(call, (ctx, blend, factor, mask))
    })
}

fn d3d10_set_depth(
    call: &mut Call<'_>,
    (device, state, reference): (Interface, Interface, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_depth(call, (ctx, state, reference))
    })
}

fn d3d10_set_stream_output(
    call: &mut Call<'_>,
    (device, count, targets, offsets): (Interface, u32, Interfaces, ctx64::Words),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_stream_output(call, (ctx, count, targets, offsets))
    })
}

fn d3d10_set_rasterizer(
    call: &mut Call<'_>,
    (device, state): (Interface, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_rasterizer(call, (ctx, state))
    })
}

fn d3d10_set_viewports(
    call: &mut Call<'_>,
    (device, count, viewports): (Interface, u32, GuestPtr64<D3D10_VIEWPORT>),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        if count > VIEWPORTS as u32 {
            return ServiceOutcome::Return(0);
        }
        let Ok(viewports) = array(call, viewports, count) else {
            return ServiceOutcome::Return(0);
        };
        let converted: Vec<D3D11_VIEWPORT> = viewports
            .into_iter()
            .map(|viewport| D3D11_VIEWPORT {
                TopLeftX: viewport.TopLeftX as f32,
                TopLeftY: viewport.TopLeftY as f32,
                Width: viewport.Width as f32,
                Height: viewport.Height as f32,
                MinDepth: viewport.MinDepth,
                MaxDepth: viewport.MaxDepth,
            })
            .collect();
        super::call((|| {
            context::bindings::state_mut(&mut call.env(), ctx.0)?.set_viewports(&converted);
            Ok(())
        })())
    })
}

fn d3d10_set_scissors(
    call: &mut Call<'_>,
    (device, count, scissors): (Interface, u32, GuestPtr64<RECT>),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::set_scissors(call, (ctx, count, scissors))
    })
}

#[allow(clippy::type_complexity)]
fn d3d10_copy_region(
    call: &mut Call<'_>,
    (device, dst, dst_sub, x, y, z, src, src_sub, area): (
        Interface,
        Interface,
        u32,
        u32,
        u32,
        u32,
        Interface,
        u32,
        GuestPtr64<D3D11_BOX>,
    ),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::copy_region(call, (ctx, dst, dst_sub, x, y, z, src, src_sub, area))
    })
}

fn d3d10_copy_resource(
    call: &mut Call<'_>,
    (device, dst, src): (Interface, Interface, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::copy_resource(call, (ctx, dst, src))
    })
}

fn d3d10_clear_color(
    call: &mut Call<'_>,
    (device, view, value): (Interface, Interface, GuestPtr64<[f32; 4]>),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::clear_color(call, (ctx, view, value))
    })
}

fn d3d10_clear_depth(
    call: &mut Call<'_>,
    (device, view, flags, depth, stencil): (Interface, Interface, u32, f32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::clear_depth(call, (ctx, view, flags, depth, stencil))
    })
}

fn d3d10_generate_mips(
    call: &mut Call<'_>,
    (device, view): (Interface, Interface),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::generate_mips(call, (ctx, view))
    })
}

fn d3d10_resolve(
    call: &mut Call<'_>,
    (device, dst, dst_sub, src, src_sub, format): (Interface, Interface, u32, Interface, u32, u32),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::resolve(call, (ctx, dst, dst_sub, src, src_sub, format))
    })
}

fn d3d10_clear_state(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| ctx64::clear(call, (ctx,)))
}

fn d3d10_flush(call: &mut Call<'_>, (device,): (Interface,)) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| ctx64::flush(call, (ctx,)))
}

// --- ID3D10Device1 context getters ---

fn d3d10_get_constants(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, out): (Interface, u32, u32, Output),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, count)], |call, ctx| {
        ctx64::get_constants(call, stage, (ctx, first, count, out))
    })
}

fn d3d10_get_srvs(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, out): (Interface, u32, u32, Output),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, count)], |call, ctx| {
        ctx64::get_srvs(call, stage, (ctx, first, count, out))
    })
}

fn d3d10_get_samplers(
    call: &mut Call<'_>,
    stage: Stage,
    (device, first, count, out): (Interface, u32, u32, Output),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, count)], |call, ctx| {
        ctx64::get_samplers(call, stage, (ctx, first, count, out))
    })
}

fn d3d10_get_shader(
    call: &mut Call<'_>,
    stage: Stage,
    (device, out): (Interface, Output),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_shader(
            call,
            stage,
            (ctx, out, Output::default(), ctx64::Words::default()),
        )
    })
}

fn d3d10_get_layout(call: &mut Call<'_>, (device, out): (Interface, Output)) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_layout(call, (ctx, out))
    })
}

fn d3d10_get_vertices(
    call: &mut Call<'_>,
    (device, first, count, buffers, strides, offsets): (
        Interface,
        u32,
        u32,
        Output,
        ctx64::Words,
        ctx64::Words,
    ),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(buffers, count)], |call, ctx| {
        ctx64::get_vertices(call, (ctx, first, count, buffers, strides, offsets))
    })
}

fn d3d10_get_index(
    call: &mut Call<'_>,
    (device, buffer, format, offset): (Interface, Output, ctx64::Words, ctx64::Words),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(buffer, 1)], |call, ctx| {
        ctx64::get_index(call, (ctx, buffer, format, offset))
    })
}

fn d3d10_get_topology(
    call: &mut Call<'_>,
    (device, out): (Interface, ctx64::Words),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::get_topology(call, (ctx, out))
    })
}

fn d3d10_get_predication(
    call: &mut Call<'_>,
    (device, out, value): (Interface, Output, GuestPtr64<i32>),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_predication(call, (ctx, out, value))
    })
}

fn d3d10_get_targets(
    call: &mut Call<'_>,
    (device, count, out, depth): (Interface, u32, Output, Output),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, count), (depth, 1)], |call, ctx| {
        ctx64::get_targets(call, (ctx, count, out, depth))
    })
}

fn d3d10_get_blend(
    call: &mut Call<'_>,
    (device, out, factor, mask): (Interface, Output, GuestPtr64<[f32; 4]>, ctx64::Words),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_blend(call, (ctx, out, factor, mask))
    })
}

fn d3d10_get_depth(
    call: &mut Call<'_>,
    (device, out, reference): (Interface, Output, ctx64::Words),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_depth(call, (ctx, out, reference))
    })
}

fn d3d10_get_stream_output(
    call: &mut Call<'_>,
    (device, count, out, offsets): (Interface, u32, Output, ctx64::Words),
) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, count)], |call, ctx| {
        if !offsets.is_null() {
            let values = {
                let env = &call.env();
                table(env)
                    .get(&env.services.objects, ctx.0)
                    .unwrap()
                    .context_data()
                    .unwrap()
                    .state
                    .groups()
                    .so
                    .offsets
            };
            let _ = output_array(call, offsets, &values[..count.min(4) as usize]);
        }
        ctx64::get_stream_output(call, (ctx, count, out))
    })
}

fn d3d10_get_rasterizer(call: &mut Call<'_>, (device, out): (Interface, Output)) -> ServiceOutcome {
    with_active10_get(call, device, &[(out, 1)], |call, ctx| {
        ctx64::get_rasterizer(call, (ctx, out))
    })
}

fn d3d10_get_viewports(
    call: &mut Call<'_>,
    (device, count, out): (Interface, ctx64::Words, GuestPtr64<D3D10_VIEWPORT>),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        super::call((|| {
            let rs = context::bindings::groups(&call.env(), ctx.0)?.rs.clone();
            let viewports: Vec<D3D10_VIEWPORT> = rs.viewports[..rs.viewport_count]
                .iter()
                .map(|viewport| D3D10_VIEWPORT {
                    TopLeftX: viewport.TopLeftX as i32,
                    TopLeftY: viewport.TopLeftY as i32,
                    Width: viewport.Width as u32,
                    Height: viewport.Height as u32,
                    MinDepth: viewport.MinDepth,
                    MaxDepth: viewport.MaxDepth,
                })
                .collect();
            if !out.is_null() {
                let capacity = (read(call, count)? as usize).min(VIEWPORTS);
                let mut data = [D3D10_VIEWPORT::default(); VIEWPORTS];
                let len = viewports.len().min(capacity);
                data[..len].copy_from_slice(&viewports[..len]);
                output_array(call, out, &data[..capacity])?;
            }
            write(call, count, viewports.len() as u32)
        })())
    })
}

fn d3d10_get_scissors(
    call: &mut Call<'_>,
    (device, count, out): (Interface, ctx64::Words, GuestPtr64<RECT>),
) -> ServiceOutcome {
    with_active10(call, device, |call, ctx| {
        ctx64::get_scissors(call, (ctx, count, out))
    })
}

// --- ID3D10Device1 device creators & queries ---

fn d3d10_create_buffer(
    call: &mut Call<'_>,
    (this, desc, initial, out): dev64::ResourceCall<D3D10_BUFFER_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::resource(
            call,
            (device, desc, initial, out),
            |desc, has_data, report, max_size| {
                Buffer::new(d3d10::buffer_11(desc), has_data, report, max_size)
                    .map(Resource::Buffer)
            },
        )
    })
}

fn d3d10_create_texture_1d(
    call: &mut Call<'_>,
    (this, desc, initial, out): dev64::ResourceCall<D3D11_TEXTURE1D_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::resource(
            call,
            (device, desc, initial, out),
            |mut desc, has_data, report, _| {
                desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
                Texture::new_1d(desc, has_data, report).map(Resource::Texture)
            },
        )
    })
}

fn d3d10_create_texture_2d(
    call: &mut Call<'_>,
    (this, desc, initial, out): dev64::ResourceCall<D3D11_TEXTURE2D_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::resource(
            call,
            (device, desc, initial, out),
            |mut desc, has_data, report, _| {
                desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
                Texture::new_2d(desc, has_data, report).map(Resource::Texture)
            },
        )
    })
}

fn d3d10_create_texture_3d(
    call: &mut Call<'_>,
    (this, desc, initial, out): dev64::ResourceCall<D3D11_TEXTURE3D_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::resource(
            call,
            (device, desc, initial, out),
            |mut desc, has_data, report, _| {
                desc.MiscFlags = d3d10::resource_flags_11(desc.MiscFlags);
                Texture::new_3d(desc, has_data, report).map(Resource::Texture)
            },
        )
    })
}

fn d3d10_create_srv(
    call: &mut Call<'_>,
    (this, resource, desc, out): dev64::ViewCall<D3D11_SHADER_RESOURCE_VIEW_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::view(
            call,
            ViewKind::ShaderResource,
            (device, resource, desc, out),
        )
    })
}

fn d3d10_create_rtv(
    call: &mut Call<'_>,
    (this, resource, desc, out): dev64::ViewCall<D3D11_RENDER_TARGET_VIEW_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::view(call, ViewKind::RenderTarget, (device, resource, desc, out))
    })
}

fn d3d10_create_dsv(
    call: &mut Call<'_>,
    (this, resource, desc, out): dev64::ViewCall<D3D10_DEPTH_STENCIL_VIEW_DESC>,
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        status((|| {
            let (resource, description) = device::calls::viewed(&call.env(), device.0, resource.0)?;
            let desc = (!desc.is_null())
                .then(|| {
                    let desc = read(call, desc)?;
                    Ok::<ViewDesc, Error>(
                        D3D11_DEPTH_STENCIL_VIEW_DESC {
                            Format: desc.Format,
                            ViewDimension: desc.ViewDimension,
                            Flags: 0,
                            Anonymous: desc.Anonymous,
                        }
                        .into(),
                    )
                })
                .transpose()?;
            let view = View::new(
                ViewKind::DepthStencil,
                description,
                desc,
                device::report(&call.env(), device.0)?,
            )?;
            output(call, out, |env| Ok(attach_view(env, resource, view)?))
        })())
    })
}

fn d3d10_create_input_layout(
    call: &mut Call<'_>,
    (this, elements, count, bytecode, size, out): (
        Interface,
        GuestPtr64<dev64::InputElement64>,
        u32,
        GuestPtr64<u8>,
        Usize64,
        Output,
    ),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::input_layout(call, (device, elements, count, bytecode, size, out))
    })
}

fn d3d10_create_shader(
    call: &mut Call<'_>,
    stage: crate::shader::ir::Stage,
    face: &'static str,
    (this, bytecode, size, out): (Interface, GuestPtr64<u8>, Usize64, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::shader(
            call,
            stage,
            face,
            (device, bytecode, size, Interface(0), out),
        )
    })
}

#[allow(clippy::type_complexity)]
fn d3d10_create_so_shader(
    call: &mut Call<'_>,
    (this, bytecode, size, entries, count, stride, out): (
        Interface,
        GuestPtr64<u8>,
        Usize64,
        GuestPtr64<StreamOutputEntry10_64>,
        u32,
        u32,
        Output,
    ),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        status((|| {
            if count > 512 {
                return Err(Error::InvalidArgument);
            }
            dev64::admit(call, device)?;
            let entries = array(call, entries, count)?
                .into_iter()
                .map(|entry| {
                    let name = (!entry.semantic.is_null())
                        .then(|| dev64::semantic_name(call, entry.semantic))
                        .transpose()?;
                    let entry = D3D11_SO_DECLARATION_ENTRY {
                        Stream: 0,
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
            let shader = Shader::with_stream_output(
                &bytecode,
                false,
                device::report(&call.env(), device.0)?,
                &entries,
                &[stride],
                0,
            )?;
            output(call, out, |env| {
                device::calls::shader(env, device.0, "ID3D11GeometryShader", shader, 0)
            })
        })())
    })
}

fn d3d10_create_blend(
    call: &mut Call<'_>,
    (this, desc, out): (Interface, GuestPtr64<D3D10_BLEND_DESC>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::pipeline(
            call,
            |desc: D3D10_BLEND_DESC, level| {
                PipelineState::blend(
                    D3D11_BLEND_DESC {
                        AlphaToCoverageEnable: desc.AlphaToCoverageEnable,
                        IndependentBlendEnable: 1,
                        RenderTarget: std::array::from_fn(|i| D3D11_RENDER_TARGET_BLEND_DESC {
                            BlendEnable: desc.BlendEnable[i],
                            SrcBlend: desc.SrcBlend,
                            DestBlend: desc.DestBlend,
                            BlendOp: desc.BlendOp,
                            SrcBlendAlpha: desc.SrcBlendAlpha,
                            DestBlendAlpha: desc.DestBlendAlpha,
                            BlendOpAlpha: desc.BlendOpAlpha,
                            RenderTargetWriteMask: desc.RenderTargetWriteMask[i],
                            _padding0: [0; 3],
                        }),
                    },
                    level,
                )
            },
            (device, desc, out),
        )
    })
}

fn d3d10_create_blend1(
    call: &mut Call<'_>,
    (this, desc, out): (Interface, GuestPtr64<D3D10_BLEND_DESC1>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::pipeline(
            call,
            |desc: D3D10_BLEND_DESC1, level| PipelineState::blend(bytemuck::cast(desc), level),
            (device, desc, out),
        )
    })
}

fn d3d10_create_depth_stencil(
    call: &mut Call<'_>,
    (this, desc, out): (Interface, GuestPtr64<D3D11_DEPTH_STENCIL_DESC>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::pipeline(
            call,
            |desc, _| PipelineState::depth_stencil(desc),
            (device, desc, out),
        )
    })
}

fn d3d10_create_rasterizer(
    call: &mut Call<'_>,
    (this, desc, out): (Interface, GuestPtr64<D3D11_RASTERIZER_DESC>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::pipeline(call, PipelineState::rasterizer, (device, desc, out))
    })
}

fn d3d10_create_sampler(
    call: &mut Call<'_>,
    (this, desc, out): (Interface, GuestPtr64<D3D11_SAMPLER_DESC>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::pipeline(call, PipelineState::sampler, (device, desc, out))
    })
}

fn d3d10_create_query(
    call: &mut Call<'_>,
    predicate: bool,
    (this, desc, out): (Interface, GuestPtr64<D3D11_QUERY_DESC>, Output),
) -> ServiceOutcome {
    with_device10_create(call, this, out, |call, device| {
        dev64::new_query(call, predicate, (device, desc, out))
    })
}

fn d3d10_check_counter(
    call: &mut Call<'_>,
    (this, desc): (Interface, GuestPtr64<D3D11_COUNTER_DESC>),
) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::check_counter(call, (device, desc)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_check_format_support(
    call: &mut Call<'_>,
    (this, format, out): (Interface, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    let device = match canonical_device10(call, this) {
        Ok(device) => device,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    let outcome = dev64::format_support(call, (device, format, out));
    if matches!(outcome, ServiceOutcome::Return(0)) {
        return super::call((|| {
            let flags = read(call, out)?;
            write(call, out, flags & 0x01ff_ffff)
        })());
    }
    outcome
}

fn d3d10_multisample_quality(
    call: &mut Call<'_>,
    (this, format, count, out): (Interface, u32, u32, GuestPtr64<u32>),
) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::multisample_quality(call, (device, format, count, out)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_counter_info(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3D11_COUNTER_INFO>),
) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::counter_info(call, (device, out)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_creation_flags(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let device = match canonical_device10(call, this) {
        Ok(device) => device,
        Err(error) => return ServiceOutcome::Return(error.hresult()),
    };
    match dev64::creation_flags(call, (device,)) {
        ServiceOutcome::Return(flags) => ServiceOutcome::Return(flags & !d3d10::CREATE_FLAGS),
        other => other,
    }
}

fn d3d10_open_shared(
    call: &mut Call<'_>,
    (this, shared_handle, iid, out): (Interface, Handle64, GuestPtr64<Iid>, Output),
) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::open_shared(call, (device, shared_handle, iid, out)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_set_text_filter(
    call: &mut Call<'_>,
    (this, width, height): (Interface, u32, u32),
) -> ServiceOutcome {
    super::call((|| {
        let device = canonical_device10(call, this)?;
        let env = &mut call.env();
        let state = table(env)
            .get_mut(&mut env.services.objects, device.0)
            .unwrap()
            .device_state_mut()
            .unwrap();
        state.text_filter = [width, height];
        Ok(())
    })())
}

fn d3d10_get_text_filter(
    call: &mut Call<'_>,
    (this, width, height): (Interface, GuestPtr64<u32>, GuestPtr64<u32>),
) -> ServiceOutcome {
    super::call((|| {
        let device = canonical_device10(call, this)?;
        let [w, h] = {
            let env = &call.env();
            table(env)
                .get(&env.services.objects, device.0)
                .unwrap()
                .device_state()
                .unwrap()
                .text_filter
        };
        optional(call, width, w)?;
        optional(call, height, h)
    })())
}

fn d3d10_feature_level(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::feature_level(call, (device,)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_removed_reason(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::removed_reason(call, (device,)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_set_exception_mode(
    call: &mut Call<'_>,
    (this, flags): (Interface, u32),
) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::set_exception_mode(call, (device, flags)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_exception_mode(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    match canonical_device10(call, this) {
        Ok(device) => dev64::exception_mode(call, (device,)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

// --- ID3D10 child faces ---

fn d3d10_child_device(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    found(call, out, |env| {
        let table = table(env);
        let device = ops::object(env, table, this.0)?
            .device()
            .ok_or(Error::InvalidArgument)?;
        Ok(table.query(&mut env.services.objects, device, IID_ID3D10DEVICE)?)
    })
}

fn d3d10_child_resource(call: &mut Call<'_>, (this, out): (Interface, Output)) -> ServiceOutcome {
    found(call, out, |env| {
        let table = table(env);
        let (resource, _) = ops::object(env, table, this.0)?
            .view()
            .ok_or(Error::InvalidArgument)?;
        Ok(table.query(&mut env.services.objects, resource, IID_ID3D10RESOURCE)?)
    })
}

fn d3d10_map_buffer(
    call: &mut Call<'_>,
    (this, mode, flags, out): (Interface, u32, u32, GuestPtr64<u64>),
) -> ServiceOutcome {
    d3d10_map_ptr(call, this, 0, mode, flags, out)
}

fn d3d10_map_texture1d(
    call: &mut Call<'_>,
    (this, subresource, mode, flags, out): (Interface, u32, u32, u32, GuestPtr64<u64>),
) -> ServiceOutcome {
    d3d10_map_ptr(call, this, subresource, mode, flags, out)
}

fn d3d10_map_ptr(
    call: &mut Call<'_>,
    this: Interface,
    subresource: u32,
    mode: u32,
    flags: u32,
    out: GuestPtr64<u64>,
) -> ServiceOutcome {
    super::call((|| {
        check_write(call, out)?;
        let mapped = context::map_subresource(&mut call.env(), this.0, subresource, mode, flags);
        match mapped {
            Ok(mapped) => write(call, out, mapped.data),
            Err(Error::Object(ObjectError::Exhausted)) => {
                let _ = write(call, out, 0u64);
                Err(Error::Object(ObjectError::Exhausted))
            }
            Err(error) => Err(error),
        }
    })())
}

fn d3d10_map_texture2d(
    call: &mut Call<'_>,
    (this, subresource, mode, flags, out): (Interface, u32, u32, u32, GuestPtr64<u8>),
) -> ServiceOutcome {
    super::call((|| {
        // D3D10_MAPPED_TEXTURE2D in Win64: pData (u64 @ 0), RowPitch (u32 @ 8).
        // Leave trailing 4-byte padding untouched.
        call.range(out, 12, Access::Write)
            .map_err(|_| Error::InvalidArgument)?;
        let pitch_at = out.offset(8).ok_or(Error::InvalidArgument)?.cast::<u32>();
        let mapped = context::map_subresource(&mut call.env(), this.0, subresource, mode, flags);
        match mapped {
            Ok(mapped) => {
                write(call, out.cast::<u64>(), mapped.data)?;
                write(call, pitch_at, mapped.row_pitch)
            }
            Err(Error::Object(ObjectError::Exhausted)) => {
                let _ = write(call, out.cast::<u64>(), 0u64);
                let _ = write(call, pitch_at, 0u32);
                Err(Error::Object(ObjectError::Exhausted))
            }
            Err(error) => Err(error),
        }
    })())
}

fn d3d10_map_texture3d(
    call: &mut Call<'_>,
    (this, subresource, mode, flags, out): (
        Interface,
        u32,
        u32,
        u32,
        GuestPtr64<MappedTexture3D64>,
    ),
) -> ServiceOutcome {
    super::call((|| {
        check_write(call, out)?;
        let mapped = context::map_subresource(&mut call.env(), this.0, subresource, mode, flags);
        match mapped {
            Ok(mapped) => write(
                call,
                out,
                MappedTexture3D64 {
                    data: mapped.data,
                    row_pitch: mapped.row_pitch,
                    depth_pitch: mapped.depth_pitch,
                },
            ),
            Err(Error::Object(ObjectError::Exhausted)) => {
                let _ = write(
                    call,
                    out,
                    MappedTexture3D64 {
                        data: 0,
                        row_pitch: 0,
                        depth_pitch: 0,
                    },
                );
                Err(Error::Object(ObjectError::Exhausted))
            }
            Err(error) => Err(error),
        }
    })())
}

fn d3d10_unmap_buffer(_call: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn d3d10_unmap_texture(
    _call: &mut Call<'_>,
    (_this, _subresource): (Interface, u32),
) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn d3d10_resource_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u8>),
) -> ServiceOutcome {
    super::call((|| {
        let resource = {
            let env = &call.env();
            ops::object(env, table(env), this.0)?
                .resource()
                .ok_or(Error::InvalidArgument)?
        };
        match resource {
            Resource::Buffer(buffer) => {
                let desc = buffer.desc();
                write(
                    call,
                    out.cast(),
                    D3D10_BUFFER_DESC {
                        ByteWidth: desc.ByteWidth,
                        Usage: desc.Usage,
                        BindFlags: desc.BindFlags,
                        CPUAccessFlags: desc.CPUAccessFlags,
                        MiscFlags: d3d10::resource_flags_10(desc.MiscFlags),
                    },
                )
            }
            Resource::Texture(texture) => match texture.kind() {
                TextureKind::D1 => {
                    let mut desc = texture.desc_1d();
                    desc.MiscFlags = d3d10::resource_flags_10(desc.MiscFlags);
                    write(call, out.cast(), desc)
                }
                TextureKind::D2 => {
                    let mut desc = texture.desc_2d();
                    desc.MiscFlags = d3d10::resource_flags_10(desc.MiscFlags);
                    write(call, out.cast(), desc)
                }
                TextureKind::D3 => {
                    let mut desc = texture.desc_3d();
                    desc.MiscFlags = d3d10::resource_flags_10(desc.MiscFlags);
                    write(call, out.cast(), desc)
                }
            },
        }
    })())
}

fn d3d10_view_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u8>),
) -> ServiceOutcome {
    let view = {
        let env = &call.env();
        match ops::object(env, table(env), this.0)
            .and_then(|object| object.view().ok_or(Error::InvalidArgument))
        {
            Ok((_, view)) => view.clone(),
            Err(error) => return ServiceOutcome::Return(error.hresult()),
        }
    };
    if view.kind() == ViewKind::DepthStencil {
        let desc = view.dsv_desc();
        super::call(write(
            call,
            out.cast(),
            D3D10_DEPTH_STENCIL_VIEW_DESC {
                Format: desc.Format,
                ViewDimension: desc.ViewDimension,
                Anonymous: desc.Anonymous,
            },
        ))
    } else {
        view_desc(call, (this, out))
    }
}

fn d3d10_blend_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3D10_BLEND_DESC>),
) -> ServiceOutcome {
    super::call((|| {
        let desc = {
            let env = &call.env();
            let Some(PipelineState::Blend(desc)) = ops::object(env, table(env), this.0)?.pipeline()
            else {
                return Err(Error::InvalidArgument);
            };
            let first = &desc.RenderTarget[0];
            D3D10_BLEND_DESC {
                AlphaToCoverageEnable: desc.AlphaToCoverageEnable,
                BlendEnable: desc.RenderTarget.map(|target| target.BlendEnable),
                SrcBlend: first.SrcBlend,
                DestBlend: first.DestBlend,
                BlendOp: first.BlendOp,
                SrcBlendAlpha: first.SrcBlendAlpha,
                DestBlendAlpha: first.DestBlendAlpha,
                BlendOpAlpha: first.BlendOpAlpha,
                RenderTargetWriteMask: desc.RenderTarget.map(|target| target.RenderTargetWriteMask),
            }
        };
        write(call, out, desc)
    })())
}

fn d3d10_blend_desc1(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3D10_BLEND_DESC1>),
) -> ServiceOutcome {
    super::call((|| {
        let desc = {
            let env = &call.env();
            let Some(PipelineState::Blend(desc)) = ops::object(env, table(env), this.0)?.pipeline()
            else {
                return Err(Error::InvalidArgument);
            };
            let targets = desc
                .RenderTarget
                .map(|target| D3D10_RENDER_TARGET_BLEND_DESC1 {
                    BlendEnable: target.BlendEnable,
                    SrcBlend: target.SrcBlend,
                    DestBlend: target.DestBlend,
                    BlendOp: target.BlendOp,
                    SrcBlendAlpha: target.SrcBlendAlpha,
                    DestBlendAlpha: target.DestBlendAlpha,
                    BlendOpAlpha: target.BlendOpAlpha,
                    RenderTargetWriteMask: target.RenderTargetWriteMask,
                    _padding0: [0; 3],
                });
            D3D10_BLEND_DESC1 {
                AlphaToCoverageEnable: desc.AlphaToCoverageEnable,
                IndependentBlendEnable: desc.IndependentBlendEnable,
                RenderTarget: targets,
            }
        };
        write(call, out, desc)
    })())
}

fn d3d10_query_immediate(call: &mut Call<'_>, query_obj: Interface) -> Result<Interface, Error> {
    let env = &call.env();
    let table = table(env);
    let device = ops::object(env, table, query_obj.0)?
        .device()
        .ok_or(Error::InvalidArgument)?;
    let immediate = ops::object(env, table, device)?
        .immediate()
        .ok_or(Error::InvalidArgument)?;
    Ok(Interface(immediate))
}

fn d3d10_query_begin(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    match d3d10_query_immediate(call, this) {
        Ok(ctx) => ctx64::begin_query(call, (ctx, this)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_query_end(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    match d3d10_query_immediate(call, this) {
        Ok(ctx) => ctx64::end_query(call, (ctx, this)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}

fn d3d10_query_get_data(
    call: &mut Call<'_>,
    (this, out, size, flags): (Interface, GuestPtr64<u8>, u32, u32),
) -> ServiceOutcome {
    match d3d10_query_immediate(call, this) {
        Ok(ctx) => ctx64::get_data(call, (ctx, this, out, size, flags)),
        Err(error) => ServiceOutcome::Return(error.hresult()),
    }
}
