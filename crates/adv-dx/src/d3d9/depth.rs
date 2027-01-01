//! Depth surfaces use the same Resource/Com owner as color surfaces. The device
//! image has no color allocation and is attached without any pixel copy.
use super::*;
use adv_abi::types::D3DSURFACE_DESC;
use adv_device::gpu::DepthFormat;
use resources::{Kind, Resource};
#[cfg(test)]
mod tests;

pub(super) fn format(value: u32) -> Option<DepthFormat> {
    match value {
        75 | 77 => Some(DepthFormat::Depth24Stencil8),
        80 => Some(DepthFormat::Unorm16),
        _ => None,
    }
}
pub(super) fn register(registry: &mut Registry) {
    for api in [create_ABI, with_private_releases!(set_ABI), get_ABI] {
        registry.register(api);
    }
}
pub(super) fn make(
    env: &mut ServiceEnv<'_>,
    device: Id,
    width: u32,
    height: u32,
    value: u32,
    kind: Kind,
) -> Result<(u32, Id), u32> {
    let format = format(value).ok_or(UNAVAILABLE)?;
    if width == 0
        || height == 0
        || width
            .checked_mul(height)
            .is_none_or(|n| n > 16 * 1024 * 1024)
    {
        return Err(INVALID);
    }
    let gpu = env.ext.get::<State>().gpu.as_ref().ok_or(UNAVAILABLE)?;
    let depth = gpu
        .depth(width, height, format)
        .map_err(|error| match error {
            Error::Invalid(_) => INVALID,
            Error::Busy => OUT_OF_MEMORY,
            _ => DEVICE_LOST,
        })?;
    let mut resource = Resource::new_depth(
        device,
        D3DSURFACE_DESC {
            Format: value,
            Type: 1,
            Usage: 2,
            Pool: 0,
            MultiSampleType: 0,
            MultiSampleQuality: 0,
            Width: width,
            Height: height,
        },
        depth,
    );
    if kind == Kind::Texture {
        resource.kind = kind;
        resource.levels.push(resources::Level {
            desc: resource.desc,
            offset: 0,
            surface: None,
            interface: None,
            lock: None,
            dirty: None,
            upload_probe: None,
        });
    }
    resources::make(env, resource).ok_or(OUT_OF_MEMORY)
}
pub(super) fn implicit(
    env: &mut ServiceEnv<'_>,
    device: Id,
    p: D3DPRESENT_PARAMETERS,
) -> Result<Option<Id>, u32> {
    if p.EnableAutoDepthStencil == 0 {
        return Ok(None);
    }
    let (pointer, id) = make(
        env,
        device,
        p.BackBufferWidth,
        p.BackBufferHeight,
        p.AutoDepthStencilFormat,
        Kind::Surface,
    )?;
    if !com(env).retain_internal(&mut env.services.objects, id) {
        release(env, pointer);
        return Err(OUT_OF_MEMORY);
    }
    release(env, pointer);
    Ok(Some(id))
}
/// Bind the original depth owner, including a larger D3D depth image. The
/// shared renderer clips commands to the logical color view without resizing Z.
pub(super) fn attach(env: &ServiceEnv<'_>, this: u32, target: Target) -> Result<Target, u32> {
    let device = device(env, this).ok_or(INVALID)?;
    let Some(id) = device.depth_stencil else {
        return Ok(target);
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return Err(INVALID);
    };
    target.with_depth(r.depth.clone()).map_err(|_| UNAVAILABLE)
}
pub(super) fn has_stencil(env: &ServiceEnv<'_>, this: u32) -> bool {
    device(env, this)
        .and_then(|d| d.depth_stencil)
        .and_then(|id| com(env).get_identity(&env.services.objects, id))
        .is_some_and(|p| matches!(p, Payload::Resource(r) if r.desc.Format == 75))
}

pub(super) fn create_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    shared: bool,
) -> Result<u32, u32> {
    if device(env, this).is_none() {
        return Err(INVALID);
    }
    if samples != 0 || quality != 0 || shared {
        return Err(UNAVAILABLE);
    }
    let device = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    make(env, device, width, height, format, Kind::Surface).map(|(pointer, _)| pointer)
}
#[win32(d3d9,name="IDirect3DDevice9::CreateDepthStencilSurface",level=implement)]
pub(super) fn create(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    _discard: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| {
        create_op(
            env,
            this.addr(),
            width,
            height,
            format,
            samples,
            quality,
            !shared.is_null(),
        )
    }) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DDevice9::SetDepthStencilSurface",level=state)]
pub(super) fn set(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| set_op(env, this.addr(), pointer.addr()))
}
pub(super) fn set_op(env: &mut ServiceEnv<'_>, this: u32, pointer: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let old = d.depth_stencil;
    let owner = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let new = if pointer == 0 {
        None
    } else {
        let Some(r) = resources::resource(env, pointer) else {
            return INVALID;
        };
        if r.device != owner || r.kind != Kind::Surface || r.depth.is_none() {
            return INVALID;
        }
        com(env).identity::<Payload>(&env.services.objects, pointer.into())
    };
    if old == new {
        return 0;
    }
    if let Some(id) = new.map(|id| resources::binding_owner(env, id))
        && !com(env).retain_internal(&mut env.services.objects, id)
    {
        return OUT_OF_MEMORY;
    }
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, owner) {
        d.depth_stencil = new;
        d.hot.borrow_mut().target_version += 1;
    }
    targets::release_binding(env, old);
    refresh_zbias(env, owner);
    0
}
/// A Direct3D 8 ZBIAS step is one unit of the bound depth format.
pub(super) fn refresh_zbias(env: &ServiceEnv<'_>, device: Id) {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, device) else {
        return;
    };
    let format =
        d.depth_stencil.and_then(
            |id| match com(env).get_identity(&env.services.objects, id) {
                Some(Payload::Resource(r)) => format(r.desc.Format),
                _ => None,
            },
        );
    let scale = match format {
        _ if d.dialect == Dialect::D3D9 => None,
        Some(DepthFormat::Unorm16) => Some(1. / 65535.),
        Some(_) => Some(1. / 16_777_215.),
        None => None,
    };
    d.hot.borrow_mut().zbias_scale = scale;
}
pub(super) fn get_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let Some(id) = d.depth_stencil else {
        return Err(0x88760866);
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return Err(INVALID);
    };
    let pointer = r.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9,name="IDirect3DDevice9::GetDepthStencilSurface",level=implement)]
pub(super) fn get(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
