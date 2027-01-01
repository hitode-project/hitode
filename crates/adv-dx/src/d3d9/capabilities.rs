//! Queries describe the implemented guest device, never the physical adapter's
//! unrelated shader/texture capabilities. Keep unsupported paths discoverable.
use super::*;
use adv_abi::types::{
    D3DADAPTER_IDENTIFIER9, D3DCAPS9, D3DDISPLAYMODE, D3DPSHADERCAPS2_0, D3DVSHADERCAPS2_0,
};

pub(super) fn register(registry: &mut Registry) {
    for api in [
        identifier_ABI,
        display_ABI,
        mode_count_ABI,
        mode_ABI,
        adapter_monitor_ABI,
        check_type_ABI,
        check_format_ABI,
        check_multisample_ABI,
        check_depth_ABI,
        check_conversion_ABI,
        factory_caps_ABI,
        device_caps_ABI,
        device_display_ABI,
    ] {
        registry.register(api);
    }
}
pub(super) fn factory(env: &ServiceEnv<'_>, this: u32, adapter: u32) -> bool {
    adapter == 0
        && matches!(
            com(env).get::<Payload>(&env.services.objects, this.into()),
            Some(Payload::Factory(_))
        )
}
fn available(env: &ServiceEnv<'_>) -> bool {
    env.ext
        .get::<State>()
        .gpu
        .as_ref()
        .is_some_and(|g| g.check().is_ok())
}
fn supports(env: &ServiceEnv<'_>, format: u32, usage: format::Usage) -> bool {
    env.ext
        .get::<State>()
        .gpu
        .as_ref()
        .is_some_and(|gpu| format::storage(gpu, format, usage).is_some())
}
pub(super) fn adapter_modes(env: &ServiceEnv<'_>) -> Vec<D3DDISPLAYMODE> {
    let (width, height, refresh) = (env.ext.get::<State>().provider.display)(env.ext);
    crate::ddraw::front::modes::sizes((width, height))
        .into_iter()
        .map(|(width, height)| D3DDISPLAYMODE {
            Width: width,
            Height: height,
            RefreshRate: refresh,
            Format: 22,
        })
        .collect()
}
/// Effective display mode for a device: exclusive fullscreen uses the active
/// back-buffer dimensions and the advertised host refresh rate so
/// GetDisplayMode, GetRasterStatus and Present pacing always agree.
pub(super) fn effective_display(
    env: &ServiceEnv<'_>,
    parameters: D3DPRESENT_PARAMETERS,
) -> (u32, u32, u32) {
    let (width, height, refresh) = (env.ext.get::<State>().provider.display)(env.ext);
    if parameters.Windowed == 0
        && parameters.BackBufferWidth != 0
        && parameters.BackBufferHeight != 0
    {
        (
            parameters.BackBufferWidth,
            parameters.BackBufferHeight,
            refresh,
        )
    } else {
        (width, height, refresh)
    }
}
pub(super) fn mode_value(env: &ServiceEnv<'_>) -> D3DDISPLAYMODE {
    if let Some(d) = env
        .ext
        .get::<State>()
        .fullscreen
        .and_then(|owner| device(env, owner))
    {
        return device_mode(env, d.chain.parameters);
    }
    let (width, height, refresh) = (env.ext.get::<State>().provider.display)(env.ext);
    D3DDISPLAYMODE {
        Width: width,
        Height: height,
        RefreshRate: refresh,
        Format: 22,
    }
}
fn device_mode(env: &ServiceEnv<'_>, p: D3DPRESENT_PARAMETERS) -> D3DDISPLAYMODE {
    let (width, height, refresh) = effective_display(env, p);
    D3DDISPLAYMODE {
        Width: width,
        Height: height,
        RefreshRate: refresh,
        Format: 22,
    }
}
pub(super) fn put<T: bytemuck::Pod>(env: &mut Env<'_>, output: GuestPtr<T>, value: T) -> u32 {
    if output.write(env.cpu, value).is_ok() {
        0
    } else {
        INVALID
    }
}
fn ascii<const N: usize>(bytes: &[u8]) -> [i8; N] {
    let mut result = [0; N];
    for (to, &from) in result.iter_mut().take(N - 1).zip(bytes) {
        *to = from as i8;
    }
    result
}
pub(super) fn identifier_value(
    env: &ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    flags: u32,
) -> Result<D3DADAPTER_IDENTIFIER9, u32> {
    if !factory(env, this, adapter) || flags & !2 != 0 {
        return Err(INVALID);
    }
    Ok(D3DADAPTER_IDENTIFIER9 {
        Driver: ascii(b"adv-d3d9"),
        Description: ascii(b"ADV virtual D3D9 adapter"),
        DeviceName: ascii(b"\\\\.\\DISPLAY1"),
        DriverVersion: 1,
        DeviceIdentifier: [0x66445641, 0x4e87461b, 0x219a38aa, 0x015eda1e],
        ..D3DADAPTER_IDENTIFIER9::default()
    })
}
#[win32(d3d9,name="IDirect3D9::GetAdapterIdentifier",level=implement)]
pub(super) fn identifier(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    flags: u32,
    output: GuestPtr<D3DADAPTER_IDENTIFIER9>,
) -> u32 {
    match env.with_service_env(|env| identifier_value(env, this.addr(), adapter, flags)) {
        Ok(value) => put(env, output, value),
        Err(code) => code,
    }
}
#[win32(d3d9,name="IDirect3D9::GetAdapterDisplayMode",level=implement)]
fn display(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    output: GuestPtr<D3DDISPLAYMODE>,
) -> u32 {
    let Some(mode) =
        env.with_service_env(|env| factory(env, this.addr(), adapter).then(|| mode_value(env)))
    else {
        return INVALID;
    };
    put(env, output, mode)
}
pub(super) fn mode_count_op(env: &ServiceEnv<'_>, this: u32, adapter: u32, format: u32) -> u32 {
    if !factory(env, this, adapter) || format != 22 {
        return 0;
    }
    adapter_modes(env).len() as u32
}
#[win32(d3d9,name="IDirect3D9::GetAdapterModeCount",level=implement)]
pub(super) fn mode_count(env: &mut Env<'_>, this: GuestPtr<()>, adapter: u32, format: u32) -> u32 {
    env.with_service_env(|env| mode_count_op(env, this.addr(), adapter, format))
}
#[win32(d3d9,name="IDirect3D9::EnumAdapterModes",level=implement)]
pub(super) fn mode(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    format: u32,
    index: u32,
    output: GuestPtr<D3DDISPLAYMODE>,
) -> u32 {
    let Some(mode) = env.with_service_env(|env| {
        if !factory(env, this.addr(), adapter) || format != 22 {
            return None;
        }
        adapter_modes(env).get(index as usize).copied()
    }) else {
        return INVALID;
    };
    put(env, output, mode)
}
pub(super) fn adapter_monitor_op(env: &ServiceEnv<'_>, this: u32, adapter: u32) -> adv_abi::Handle {
    if !factory(env, this, adapter) {
        return adv_abi::Handle(0);
    }
    adv_abi::Handle(env.ext.get::<State>().provider.monitor)
}
#[win32(d3d9, name = "IDirect3D9::GetAdapterMonitor", level = implement)]
pub(super) fn adapter_monitor(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
) -> adv_abi::Handle {
    env.with_service_env(|env| adapter_monitor_op(env, this.addr(), adapter))
}
pub(super) fn device_display_value(
    env: &ServiceEnv<'_>,
    this: u32,
    swap: u32,
) -> Result<D3DDISPLAYMODE, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    if swap != 0 {
        return Err(INVALID);
    }
    Ok(if d.extended {
        mode_value(env)
    } else {
        device_mode(env, d.chain.parameters)
    })
}
#[win32(d3d9,name="IDirect3DDevice9::GetDisplayMode",level=implement)]
pub(super) fn device_display(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swap: u32,
    output: GuestPtr<D3DDISPLAYMODE>,
) -> u32 {
    match env.with_service_env(|env| device_display_value(env, this.addr(), swap)) {
        Ok(mode) => put(env, output, mode),
        Err(code) => code,
    }
}
pub(super) fn check_type_op(
    env: &ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    format: u32,
    back: u32,
    _windowed: i32,
) -> u32 {
    if !factory(env, this, adapter) || kind != 1 {
        return INVALID;
    }
    if available(env) && matches!(format, 21 | 22) && matches!(back, 0 | 21 | 22) {
        0
    } else {
        UNAVAILABLE
    }
}
#[win32(d3d9,name="IDirect3D9::CheckDeviceType",level=implement)]
pub(super) fn check_type(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    format: u32,
    back: u32,
    windowed: i32,
) -> u32 {
    env.with_service_env(|env| {
        check_type_op(env, this.addr(), adapter, kind, format, back, windowed)
    })
}
/// D3DOK_NOAUTOGEN: creation succeeds, but the texture gets no sublevels.
pub(super) const NO_AUTOGEN: u32 = 0x0876_086f;
pub(super) fn check_format_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    format: u32,
    usage: u32,
    resource: i32,
    check: u32,
) -> u32 {
    if !factory(env, this, adapter) || kind != 1 || check == 0 {
        return INVALID;
    }
    // QUERY_FILTER asks for filtering beyond point sampling, which every
    // sampled 2D format here has. QUERY_POSTPIXELSHADER_BLENDING asks whether
    // post-pixel-shader blending works on render-target color formats.
    if usage & resources::AUTOGEN != 0
        && matches!(
            com(env).get::<Payload>(&env.services.objects, this.into()),
            Some(Payload::Factory(Dialect::D3D8))
        )
    {
        return UNAVAILABLE;
    }
    let raw_usage = usage;
    let (filter, usage) = (usage & 0x20000 != 0, usage & !0x20000);
    let (post_ps_blend, usage) = (usage & 0x80000 != 0, usage & !0x80000);
    let vertex_texture_query = usage == 0x100000
        && resource == 3
        && matches!(check, 21 | 22)
        && env.ext.get::<State>().shader_caps.sm3;
    let target = supports(env, check, format::Usage::RenderTarget);
    let texture = env
        .ext
        .get::<State>()
        .gpu
        .as_ref()
        .and_then(|gpu| format::texture_storage(gpu, check, usage));
    let supported = vertex_texture_query
        || match (resource, usage) {
            (1, 0) => supports(env, check, format::Usage::Plain),
            (1 | 3, 2) => !filter && depth::format(check).is_some(),
            (3, 0 | 1 | 0x200 | 0x400 | 0x401 | 0x600) => texture.is_some(),
            (1, 1) => target,
            _ => false,
        };
    let supported = supported
        && (!filter || resource == 3 && !vertex_texture_query)
        && (!post_ps_blend || target && matches!(usage & !resources::AUTOGEN, 0 | 1));
    if available(env) && format == 22 && supported {
        if usage & resources::AUTOGEN != 0 && !texture.is_some_and(|s| s.generates_mips()) {
            NO_AUTOGEN
        } else {
            0
        }
    } else {
        adv_abi::record_probe_rejection_service(
            env,
            "d3d9.dll!IDirect3D9::CheckDeviceFormat",
            &format!("fmt={format} usage={raw_usage:#x} res={resource} check={check}"),
        );
        UNAVAILABLE
    }
}
#[win32(d3d9,name="IDirect3D9::CheckDeviceFormat",level=implement)]
pub(super) fn check_format(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    format: u32,
    usage: u32,
    resource: i32,
    check: u32,
) -> u32 {
    env.with_service_env(|env| {
        check_format_op(
            env,
            this.addr(),
            adapter,
            kind,
            format,
            usage,
            resource,
            check,
        )
    })
}
pub(super) fn check_multisample_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    format: u32,
    samples: i32,
) -> Result<u32, u32> {
    if !factory(env, this, adapter) || !(0..=16).contains(&samples) {
        return Err(INVALID);
    }
    if kind != 1 {
        return Err(0x8876086b);
    }
    if !available(env)
        || !(supports(env, format, format::Usage::RenderTarget) || depth::format(format).is_some())
        || samples != 0
    {
        adv_abi::record_probe_rejection_service(
            env,
            "d3d9.dll!IDirect3D9::CheckDeviceMultiSampleType",
            &format!("fmt={format} samples={samples}"),
        );
        return Err(UNAVAILABLE);
    }
    Ok(1)
}
#[win32(d3d9,name="IDirect3D9::CheckDeviceMultiSampleType",level=implement)]
pub(super) fn check_multisample(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    format: u32,
    _windowed: i32,
    samples: i32,
    quality: GuestPtr<u32>,
) -> u32 {
    match env.with_service_env(|env| {
        check_multisample_op(env, this.addr(), adapter, kind, format, samples)
    }) {
        Ok(levels) => {
            if quality.is_null() {
                0
            } else {
                put(env, quality, levels)
            }
        }
        Err(code) => code,
    }
}
pub(super) fn check_depth_op(
    env: &ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    format: u32,
    target: u32,
    depth: u32,
) -> u32 {
    if !factory(env, this, adapter) || kind != 1 {
        INVALID
    } else if available(env)
        && format == 22
        && supports(env, target, format::Usage::RenderTarget)
        && depth::format(depth).is_some()
    {
        0
    } else {
        UNAVAILABLE
    }
}
#[win32(d3d9,name="IDirect3D9::CheckDepthStencilMatch",level=implement)]
pub(super) fn check_depth(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    format: u32,
    target: u32,
    depth: u32,
) -> u32 {
    env.with_service_env(|env| {
        check_depth_op(env, this.addr(), adapter, kind, format, target, depth)
    })
}
pub(super) fn check_conversion_op(
    env: &ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    source: u32,
    target: u32,
) -> u32 {
    if !factory(env, this, adapter) || kind != 1 {
        return INVALID;
    }
    if available(env) && format::convertible(source, target) {
        0
    } else {
        UNAVAILABLE
    }
}
#[win32(d3d9,name="IDirect3D9::CheckDeviceFormatConversion",level=implement)]
pub(super) fn check_conversion(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    source: u32,
    target: u32,
) -> u32 {
    env.with_service_env(|env| check_conversion_op(env, this.addr(), adapter, kind, source, target))
}
// D3DPMISCCAPS_MRTINDEPENDENTBITDEPTHS and D3DPMISCCAPS_MRTPOSTPIXELSHADERBLENDING.
pub(super) const CAN_AUTOGEN_MIPMAP: u32 = 0x4000_0000;
pub(super) const MRT_CAPS: u32 = 0x40000 | 0x80000;

pub(super) fn caps(env: &ServiceEnv<'_>) -> Result<D3DCAPS9, u32> {
    let g = env.ext.get::<State>().gpu.as_ref().ok_or(UNAVAILABLE)?;
    g.check().map_err(|_| DEVICE_LOST)?;
    // 4096 is what D3D9-era hardware reported and titles test against; a full
    // square level fits the 64 MiB level budget. Drawing uses 40-byte neutral
    // vertices; 131072 triangles fit the 16 MiB bounded vertex upload.
    let texture_size = g.max_image_size().min(4096);
    let gates = env.ext.get::<State>().shader_caps;
    let model = if gates.sm3 {
        3
    } else if gates.sm2 {
        2
    } else {
        0
    };
    let shader = model != 0;
    Ok(D3DCAPS9 {
        DeviceType: 1,
        NumberOfAdaptersInGroup: 1,
        Caps2: 0x20000000 | CAN_AUTOGEN_MIPMAP, // dynamic textures and automatic mipmaps
        PresentationIntervals: 0x80000001,      // IMMEDIATE and ONE (DEFAULT also paces).
        DevCaps: 0x40 | 0x200 | 0x400 | 0x800,
        PrimitiveMiscCaps: 0x10 | 0x20 | 0x40 | 0x80 | 0x800 | 0x20000 | MRT_CAPS,
        RasterCaps: 0x01000010,
        ZCmpCaps: 0xff,
        StencilCaps: 0x1ff,
        AlphaCmpCaps: 0xff,
        SrcBlendCaps: 0x7ff,
        DestBlendCaps: 0x7ff,
        ShadeCaps: 0x8 | 0x4000,
        TextureCaps: 1 | 4 | 0x40 | 0x4000,
        TextureFilterCaps: stretch::FILTER_CAPS | 0x00030000,
        StretchRectFilterCaps: stretch::FILTER_CAPS,
        TextureAddressCaps: 1 | 2 | 4 | 8 | 0x10,
        LineCaps: 1 | 4 | 8,
        MaxTextureWidth: texture_size,
        MaxTextureHeight: texture_size,
        MaxTextureRepeat: 32768,
        MaxTextureAspectRatio: texture_size,
        MaxAnisotropy: 1,
        MaxVertexW: 1.0,
        MaxActiveLights: 8,
        VertexProcessingCaps: 0x2 | 0x8 | 0x10 | 0x20,
        FVFCaps: fixed::state_map::BLEND_STAGES,
        TextureOpCaps: fixed::state_map::TEXTURE_OPERATIONS,
        MaxTextureBlendStages: fixed::state_map::BLEND_STAGES,
        MaxSimultaneousTextures: fixed::state_map::BLEND_STAGES,
        MaxPointSize: if shader { 64.0 } else { 1.0 },
        MaxPrimitiveCount: 131072,
        MaxStreams: 16,
        MaxVertexIndex: 0x000f_ffff,
        MaxStreamStride: 2048,
        DevCaps2: 1 | 0x10, // STREAMOFFSET and CAN_STRETCHRECT_FROM_TEXTURES.
        NumSimultaneousRTs: 2,
        VertexShaderVersion: if shader { 0xfffe_0000 | model << 8 } else { 0 },
        PixelShaderVersion: if shader { 0xffff_0000 | model << 8 } else { 0 },
        MaxVertexShaderConst: if shader { 256 } else { 0 },
        PixelShader1xMaxValue: if shader { 8.0 } else { 0.0 },
        VS20Caps: D3DVSHADERCAPS2_0 {
            Caps: u32::from(model == 3),
            DynamicFlowControlDepth: if model == 3 { 24 } else { 0 },
            NumTemps: if shader { 32 } else { 0 },
            StaticFlowControlDepth: if shader { 4 } else { 0 },
        },
        PS20Caps: D3DPSHADERCAPS2_0 {
            Caps: if model == 3 { 0x1f } else { 0 },
            DynamicFlowControlDepth: if model == 3 { 24 } else { 0 },
            NumTemps: if shader { 32 } else { 0 },
            StaticFlowControlDepth: if model == 3 { 4 } else { 0 },
            NumInstructionSlots: if shader { 512 } else { 0 },
        },
        MaxVShaderInstructionsExecuted: if shader { 65536 } else { 0 },
        MaxPShaderInstructionsExecuted: if shader { 65536 } else { 0 },
        MaxVertexShader30InstructionSlots: if model == 3 { 512 } else { 0 },
        MaxPixelShader30InstructionSlots: if model == 3 { 512 } else { 0 },
        VertexTextureFilterCaps: if model == 3 { 0x03030300 } else { 0 },
        ..D3DCAPS9::default()
    })
}
#[win32(d3d9,name="IDirect3D9::GetDeviceCaps",level=implement)]
pub(super) fn factory_caps(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    output: GuestPtr<D3DCAPS9>,
) -> u32 {
    match env.with_service_env(|env| {
        if !factory(env, this.addr(), adapter) || kind != 1 {
            return Err(INVALID);
        }
        caps(env)
    }) {
        Ok(c) => put(env, output, c),
        Err(e) => e,
    }
}
pub(super) fn device_caps_value(env: &ServiceEnv<'_>, this: u32) -> Result<D3DCAPS9, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let mut c = caps(env)?;
    if d.creation.software() && c.VertexShaderVersion == 0xfffe_0300 {
        c.VertexShaderVersion = 0xfffe_0200;
        c.MaxVertexShader30InstructionSlots = 0;
        c.VertexTextureFilterCaps = 0;
        c.VS20Caps.Caps = 0;
        c.VS20Caps.DynamicFlowControlDepth = 0;
    }
    Ok(c)
}
#[win32(d3d9,name="IDirect3DDevice9::GetDeviceCaps",level=implement)]
pub(super) fn device_caps(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DCAPS9>,
) -> u32 {
    match env.with_service_env(|env| device_caps_value(env, this.addr())) {
        Ok(c) => put(env, output, c),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_backend_and_invalid_outputs_do_not_report_a_working_renderer() {
        let mut m = super::super::tests::machine();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, _) = env
            .with_service_env(|e| {
                object(
                    e,
                    "IDirect3D9",
                    IID_FACTORY,
                    Payload::Factory(Dialect::D3D9),
                )
            })
            .unwrap();
        let this = GuestPtr::new(pointer);
        let address = env.with_service_env(|e| alloc(e, 4096)).unwrap();
        let output = GuestPtr::<D3DCAPS9>::new(address);
        assert_eq!(factory_caps(&mut env, this, 0, 1, output), UNAVAILABLE);
        assert_eq!(check_type(&mut env, this, 0, 1, 22, 21, 1), UNAVAILABLE);
        assert_eq!(
            check_format(&mut env, this, 0, 1, 22, 0, 3, 21),
            UNAVAILABLE
        );
        assert_eq!(identifier(&mut env, this, 0, 0, GuestPtr::new(0)), INVALID);
        // Failed argument validation must not overwrite caller storage.
        env.cpu.write(address, &[0xa5; 1100]).unwrap();
        assert_eq!(
            identifier(&mut env, this, 1, 0, GuestPtr::new(address)),
            INVALID
        );
        let mut bytes = [0; 1100];
        env.cpu.read(address, &mut bytes).unwrap();
        assert_eq!(bytes, [0xa5; 1100]);
    }
    #[test]
    // spec: GFX-CAP-1, GFX-CAP-2, GFX-CAP-3
    fn capabilities_exclude_unimplemented_paths_and_bound_the_usable_upload() {
        let mut m = super::super::tests::machine();
        let gpu = Gpu::request(!cfg!(any(target_os = "macos", target_os = "android")))
            .expect("capability GPU fixture adapter");
        let target565 = if gpu.supports_color_target(adv_device::gpu::TexelFormat::B5g6r5) {
            0
        } else {
            UNAVAILABLE
        };
        set_gpu(&mut m.ext, gpu).unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, _) = env
            .with_service_env(|e| {
                object(
                    e,
                    "IDirect3D9",
                    IID_FACTORY,
                    Payload::Factory(Dialect::D3D9),
                )
            })
            .unwrap();
        let this = GuestPtr::new(pointer);
        let value = env.with_service_env(|e| caps(e)).unwrap();
        assert_eq!(value.TextureOpCaps, 0x1a7f);
        assert_eq!(value.FVFCaps & 0xffff, 2);
        assert_eq!(value.StretchRectFilterCaps, 0x03000300);
        assert_eq!(
            value.DevCaps & (0x10000 | 0x100000),
            0,
            "no hardware VP or pure device"
        );
        assert_eq!(
            (value.VertexShaderVersion, value.PixelShaderVersion),
            (0xfffe0200, 0xffff0200),
            "Shader Model 2 by default"
        );
        assert_eq!(value.MaxVertexShaderConst, 256);
        assert_eq!(value.MaxPointSize, 64.0);
        assert_eq!(value.MaxVertexShader30InstructionSlots, 0);
        set_shader_caps(
            env.ext,
            ShaderCaps {
                sm2: false,
                sm3: true,
            },
        );
        let sm3 = env.with_service_env(|e| caps(e)).unwrap();
        assert_eq!(
            (sm3.VertexShaderVersion, sm3.PixelShaderVersion),
            (0xfffe0300, 0xffff0300)
        );
        assert_eq!(sm3.MaxVertexShaderConst, 256);
        assert!(sm3.MaxVertexShader30InstructionSlots >= 512);
        assert_eq!(check_format(&mut env, this, 0, 1, 22, 0x100000, 3, 21), 0);
        assert_eq!(check_format(&mut env, this, 0, 1, 22, 0x100000, 3, 22), 0);
        assert_eq!(
            check_format(&mut env, this, 0, 1, 22, 0x100000, 1, 21),
            UNAVAILABLE
        );
        let (software, software_id, _, _) = super::super::tests::setup(&mut env);
        let software_output = GuestPtr::new(
            env.with_service_env(|e| alloc(e, std::mem::size_of::<D3DCAPS9>() as u32))
                .unwrap(),
        );
        assert_eq!(
            device_caps(&mut env, GuestPtr::new(software), software_output),
            0
        );
        let software_caps = software_output.read(env.cpu).unwrap();
        assert_eq!(
            (
                software_caps.VertexShaderVersion,
                software_caps.PixelShaderVersion
            ),
            (0xfffe0200, 0xffff0300)
        );
        assert_eq!(software_caps.VertexTextureFilterCaps, 0);
        if let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, software_id)
        {
            d.creation = creation::State::new(0, 1, 0, 0x42).unwrap();
        }
        assert_eq!(
            device_caps(&mut env, GuestPtr::new(software), software_output),
            0
        );
        assert_eq!(
            software_output.read(env.cpu).unwrap().VertexShaderVersion,
            0xfffe0300
        );
        set_shader_caps(env.ext, ShaderCaps::default());
        assert_eq!(
            check_format(&mut env, this, 0, 1, 22, 0x100000, 3, 21),
            UNAVAILABLE
        );
        assert_eq!(
            (value.CubeTextureFilterCaps, value.VolumeTextureFilterCaps,),
            (0, 0)
        );
        assert_eq!(value.StencilCaps, 0x1ff);
        assert_eq!(value.ZCmpCaps, 0xff);
        assert_eq!(value.TextureCaps & 0x4000, 0x4000, "manual mip chains");
        assert_eq!(
            value.TextureAddressCaps & 8,
            8,
            "portable arbitrary border color"
        );
        assert_eq!(
            value.TextureFilterCaps & 0x30000,
            0x30000,
            "point and linear mip filters"
        );
        assert_eq!(value.TextureCaps & (0x800 | 0x2000), 0);
        assert_eq!((value.MaxStreams, value.MaxVertexIndex), (16, 0x000f_ffff));
        assert_eq!(value.DevCaps2, 1 | 0x10, "stream offsets and texture blits");
        assert!(
            u64::from(value.MaxTextureWidth) * u64::from(value.MaxTextureHeight) * 4
                <= 64 * 1024 * 1024
        );
        assert!(u64::from(value.MaxPrimitiveCount) * 3 * 40 <= 16 * 1024 * 1024);
        for (usage, kind, format) in [
            (0, 3, 21),
            (0, 3, 26),
            (0x200, 3, 26),
            (0, 1, 26),
            (0, 3, 23),
            (0, 1, 23),
            (0x200, 3, 23),
            (0x200, 3, 22),
            (0x400, 3, 21),
            (0x401, 3, 21),
            (0xa0401, 3, 22),
            (0x600, 3, 22),
            (0x400, 3, super::super::format::DXT5),
            (0, 1, 21),
            (1, 3, 21),
            (1, 1, 22),
            (2, 1, 75),
            (2, 3, 75),
            (2, 1, 77),
            (2, 1, 80),
            (0x20000, 3, 21),
            (0x20000, 3, 22),
            (0x20000, 3, 23),
            (0x20200, 3, 26),
            (0x20000, 3, 28),
            (0x20000, 3, super::super::format::L8),
            (0, 3, super::super::format::DXT1),
            (0x200, 3, super::super::format::DXT1),
            (0x20000, 3, super::super::format::DXT3),
            (0x20000, 3, super::super::format::DXT5),
            (0x80000, 3, 21),
            (0x80000, 3, 22),
            (0x80000, 1, 21),
            (0x80001, 3, 21),
            (0xa0000, 3, 21),
        ] {
            assert_eq!(
                check_format(&mut env, this, 0, 1, 22, usage, kind, format),
                0
            );
        }
        for (usage, kind, format) in [
            (0x20002, 3, 75),
            (1, 3, 26),
            (1, 1, 26),
            (2, 1, 70),
            (0x400, 1, 21),
            (0, 4, 21),
            (0, 5, 21),
            (0x20000, 1, 22),
            (0x20001, 3, 26),
            (0x80000, 3, 26),
            (0x80000, 3, 28),
            (1, 3, super::super::format::DXT1),
            (0, 1, super::super::format::DXT5),
            (0x80000, 3, super::super::format::DXT5),
            (0x80200, 3, 21),
            (0x80002, 1, 75),
        ] {
            assert_eq!(
                check_format(&mut env, this, 0, 1, 22, usage, kind, format),
                UNAVAILABLE
            );
        }
        assert_eq!(check_depth(&mut env, this, 0, 1, 22, 21, 75), 0);
        for (usage, kind) in [(1, 1), (1, 3), (0x80000, 1), (0x80000, 3), (0x80001, 3)] {
            assert_eq!(
                check_format(&mut env, this, 0, 1, 22, usage, kind, 23),
                target565
            );
        }
        assert_eq!(check_depth(&mut env, this, 0, 1, 22, 23, 75), target565);
        assert_eq!(check_conversion(&mut env, this, 0, 1, 23, 23), 0);
        assert_eq!(check_conversion(&mut env, this, 0, 1, 23, 21), UNAVAILABLE);
        assert_eq!(
            check_multisample(&mut env, this, 0, 1, 23, 1, 0, GuestPtr::new(0)),
            target565
        );
        assert_eq!(check_type(&mut env, this, 0, 1, 22, 21, 0), 0);
        assert_eq!(check_type(&mut env, this, 0, 1, 99, 21, 0), UNAVAILABLE);
        assert_eq!(check_type(&mut env, this, 0, 1, 22, 26, 1), UNAVAILABLE);
        assert_eq!(
            check_multisample(&mut env, this, 0, 1, 21, 1, 2, GuestPtr::new(0)),
            UNAVAILABLE
        );
        assert_eq!(
            adapter_monitor(&mut env, this, 0),
            adv_abi::Handle(0x0001_0001)
        );
        assert_eq!(adapter_monitor(&mut env, this, 1), adv_abi::Handle(0));
        assert_eq!(
            adapter_monitor(&mut env, GuestPtr::new(0), 0),
            adv_abi::Handle(0)
        );
        let at = env.with_service_env(|e| alloc(e, 4096)).unwrap();
        assert_eq!(factory_caps(&mut env, this, 0, 1, GuestPtr::new(at)), 0);
        assert_eq!(GuestPtr::<D3DCAPS9>::new(at).read(env.cpu).unwrap(), value);
        assert_eq!(
            factory_caps(&mut env, this, 0, 1, GuestPtr::new(0)),
            INVALID
        );
    }

    // spec: GFX-CAP-1, WINE-GFX-9
    #[test]
    fn adapter_modes_expose_standard_resolutions_and_device_display_follows_fullscreen() {
        let mut m = super::super::tests::machine();
        let gpu = Gpu::request(!cfg!(any(target_os = "macos", target_os = "android")))
            .expect("capability GPU fixture adapter");
        set_gpu(&mut m.ext, gpu).unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, _) = env
            .with_service_env(|e| {
                object(
                    e,
                    "IDirect3D9",
                    IID_FACTORY,
                    Payload::Factory(Dialect::D3D9),
                )
            })
            .unwrap();
        let this = GuestPtr::new(pointer);
        let count = mode_count(&mut env, this, 0, 22);
        assert!(count >= 7, "expected standard mode catalog, got {count}");
        assert_eq!(mode_count(&mut env, this, 0, 21), 0);
        let out = GuestPtr::<D3DDISPLAYMODE>::new(env.with_service_env(|e| alloc(e, 64)).unwrap());
        let mut sizes = Vec::new();
        for index in 0..count {
            assert_eq!(mode(&mut env, this, 0, 22, index, out), 0);
            let item = out.read(env.cpu).unwrap();
            assert_eq!((item.Format, item.RefreshRate), (22, 60));
            sizes.push((item.Width, item.Height));
        }
        assert!(sizes.contains(&(1280, 720)));
        assert!(sizes.contains(&(1600, 900)));
        assert!(sizes.contains(&(1920, 1080)));
        assert_eq!(mode(&mut env, this, 0, 22, count, out), INVALID);

        let (dev_ptr, dev_id, _, _) = super::super::tests::setup(&mut env);
        if let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, dev_id)
        {
            d.chain.parameters.Windowed = 1;
        }
        assert_eq!(device_display(&mut env, GuestPtr::new(dev_ptr), 0, out), 0);
        let windowed = out.read(env.cpu).unwrap();
        assert_eq!((windowed.Width, windowed.Height), (16, 12));

        if let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, dev_id)
        {
            d.chain.parameters.Windowed = 0;
            d.chain.parameters.BackBufferWidth = 1600;
            d.chain.parameters.BackBufferHeight = 900;
            // Unsupported fullscreen refresh requests must fall back to the
            // advertised host refresh rate rather than drifting from pacing.
            d.chain.parameters.FullScreen_RefreshRateInHz = 75;
        }
        assert_eq!(device_display(&mut env, GuestPtr::new(dev_ptr), 0, out), 0);
        let fullscreen = out.read(env.cpu).unwrap();
        assert_eq!(
            (
                fullscreen.Width,
                fullscreen.Height,
                fullscreen.RefreshRate,
                fullscreen.Format
            ),
            (1600, 900, 60, 22)
        );

        // GetRasterStatus must use the active fullscreen height rather than a
        // larger desktop height.
        env.ext.get_mut::<State>().provider.display = |_| (2560, 1440, 60);
        let now = env.sys.clock.now_us();
        env.sys.clock.advance_to(now + 12_000); // ~72% through a 16.67 ms 60 Hz frame
        let raster_out = GuestPtr::<[u32; 2]>::new(env.with_service_env(|e| alloc(e, 16)).unwrap());
        assert!(matches!(
            super::super::raster_status(&mut env, GuestPtr::new(dev_ptr), 0, raster_out),
            Outcome::Return(0)
        ));
        let [in_vblank, scanline] = raster_out.read(env.cpu).unwrap();
        assert_eq!(in_vblank, 0);
        assert!(
            scanline < 900,
            "fullscreen 1600x900 scanline must stay below 900, got {scanline}"
        );
    }
}
