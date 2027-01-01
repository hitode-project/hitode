//! Direct3D 8 resource creation, descriptions and render-target binding.
//! Creation drops the Direct3D 9 shared handle and multisample quality.
use super::*;
use adv_abi::types::D3DSURFACE_DESC;

pub(super) fn register(registry: &mut Registry) {
    for api in [
        create_texture_ABI,
        create_volume_texture_ABI,
        create_cube_texture_ABI,
        create_vertex_ABI,
        create_index_ABI,
        create_render_target_ABI,
        create_depth_ABI,
        create_image_ABI,
        surface_desc_ABI,
        level_desc_ABI,
        with_private_releases!(set_render_target_ABI),
        get_render_target_ABI,
    ] {
        registry.register(api);
    }
}

#[win32(d3d8, name = "IDirect3DDevice8::CreateTexture", level = implement)]
fn create_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    levels: u32,
    usage: u32,
    format: u32,
    pool: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    // Compressed top levels hold whole blocks; smaller levels may not. Direct3D
    // 8 has no generated mipmaps.
    if format::is_compressed(format) && !(width.is_multiple_of(4) && height.is_multiple_of(4))
        || usage & resources::AUTOGEN != 0
    {
        let _ = output.write(env.cpu, 0);
        return Outcome::Return(INVALID);
    }
    let shared = GuestPtr::new(0);
    resources::create_texture(
        env, this, width, height, levels, usage, format, pool, output, shared,
    )
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateVolumeTexture", level = implement)]
fn create_volume_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _width: u32,
    _height: u32,
    _depth: u32,
    _levels: u32,
    _usage: u32,
    _format: u32,
    _pool: i32,
    output: GuestPtr<u32>,
) -> u32 {
    unavailable_texture(env, this, output, "IDirect3DDevice8::CreateVolumeTexture")
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateCubeTexture", level = implement)]
fn create_cube_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _edge: u32,
    _levels: u32,
    _usage: u32,
    _format: u32,
    _pool: i32,
    output: GuestPtr<u32>,
) -> u32 {
    unavailable_texture(env, this, output, "IDirect3DDevice8::CreateCubeTexture")
}
/// The Direct3D 9 front has no cube or volume textures to face.
fn unavailable_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u32>,
    api: &'static str,
) -> u32 {
    if output.write(env.cpu, 0).is_err()
        || !env.with_service_env(|env| device(env, this.addr()).is_some())
    {
        return INVALID;
    }
    adv_abi::warn_unavailable(env, api, "cube and volume textures are unsupported");
    UNAVAILABLE
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateVertexBuffer", level = implement)]
fn create_vertex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    len: u32,
    usage: u32,
    fvf: u32,
    pool: i32,
    output: GuestPtr<u32>,
) -> u32 {
    buffers::create_vertex(env, this, len, usage, fvf, pool, output, GuestPtr::new(0))
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateIndexBuffer", level = implement)]
fn create_index(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    len: u32,
    usage: u32,
    format: u32,
    pool: i32,
    output: GuestPtr<u32>,
) -> u32 {
    buffers::create_index(
        env,
        this,
        len,
        usage,
        format as i32,
        pool,
        output,
        GuestPtr::new(0),
    )
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateRenderTarget", level = implement)]
fn create_render_target(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    lockable: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    let shared = GuestPtr::new(0);
    targets::create(
        env, this, width, height, format, samples, 0, lockable, output, shared,
    )
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateDepthStencilSurface", level = implement)]
fn create_depth(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    output: GuestPtr<u32>,
) -> u32 {
    depth::create(
        env,
        this,
        width,
        height,
        format,
        samples,
        0,
        0,
        output,
        GuestPtr::new(0),
    )
}
/// Direct3D 8 image surfaces are lockable system-memory surfaces.
#[win32(d3d8, name = "IDirect3DDevice8::CreateImageSurface", level = implement)]
fn create_image(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    output: GuestPtr<u32>,
) -> Outcome {
    readback::create_offscreen(
        env,
        this,
        width,
        height,
        format,
        2,
        output,
        GuestPtr::new(0),
    )
}
#[win32(d3d8, name = "IDirect3DSurface8::GetDesc", level = implement)]
fn surface_desc(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<SurfaceDesc>) -> u32 {
    let Some(desc) = env.with_service_env(|env| {
        resources::resource(env, this.addr())
            .filter(|r| r.kind == resources::Kind::Surface)
            .map(|r| surface(r.desc))
    }) else {
        return INVALID;
    };
    output.write(env.cpu, desc).map_or(INVALID, |()| 0)
}
#[win32(d3d8, name = "IDirect3DTexture8::GetLevelDesc", level = implement)]
fn level_desc(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    level: u32,
    output: GuestPtr<SurfaceDesc>,
) -> u32 {
    let Some(desc) = env.with_service_env(|env| {
        resources::resource(env, this.addr())
            .filter(|r| r.kind == resources::Kind::Texture)
            .and_then(|r| r.levels.get(level as usize))
            .map(|selected| surface(selected.desc))
    }) else {
        return INVALID;
    };
    output.write(env.cpu, desc).map_or(INVALID, |()| 0)
}
/// The Direct3D 8 description, whose Size is the level's rows at a pitch
/// aligned to four bytes, as the Windows runtime reports it.
fn surface(nine: D3DSURFACE_DESC) -> SurfaceDesc {
    let (format, width, height) = (nine.Format, nine.Width, nine.Height);
    let depth_bytes = match depth::format(format) {
        Some(adv_device::gpu::DepthFormat::Unorm16) => Some(2u32),
        Some(_) => Some(4),
        None => None,
    };
    let size = format::pitch(format, width)
        .or_else(|| depth_bytes?.checked_mul(width))
        .and_then(|row| {
            row.next_multiple_of(4)
                .checked_mul(format::row_count(format, height))
        })
        .unwrap_or(0);
    SurfaceDesc {
        Format: format,
        Type: nine.Type,
        Usage: nine.Usage,
        Pool: nine.Pool,
        Size: size,
        MultiSampleType: nine.MultiSampleType,
        Width: width,
        Height: height,
    }
}
/// A null target keeps the bound one; a null depth surface unbinds depth.
#[win32(d3d8, name = "IDirect3DDevice8::SetRenderTarget", level = state)]
fn set_render_target(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    target: GuestPtr<()>,
    depth: GuestPtr<()>,
) -> u32 {
    if !target.is_null() {
        let code = targets::set(env, this, 0, target);
        if code != 0 {
            return code;
        }
    }
    depth::set(env, this, depth)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetRenderTarget", level = implement)]
fn get_render_target(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    targets::get(env, this, 0, output)
}
