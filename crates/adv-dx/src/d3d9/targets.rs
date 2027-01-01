//! Render-target bindings borrow identities in the common COM and surface stores.
use super::*;
use adv_abi::types::D3DSURFACE_DESC;
use resources::{Kind, Resource};

pub(super) fn register(registry: &mut Registry) {
    for api in [create_ABI, with_private_releases!(set_ABI), get_ABI] {
        registry.register(api);
    }
}

fn current(env: &ServiceEnv<'_>, this: u32) -> Result<Id, u32> {
    let d = device(env, this).ok_or(INVALID)?;
    d.render_target.or(d.chain.back_buffer).ok_or(INVALID)
}

pub(super) fn draw_target(env: &ServiceEnv<'_>, this: u32) -> Result<Target, u32> {
    let d = device(env, this).ok_or(INVALID)?;
    draw_target_of(env, d)
}

fn target_surface(env: &ServiceEnv<'_>, r: &Resource) -> Result<Target, u32> {
    // Authored native D3D9 permits Clear/draw while a lockable back buffer is
    // locked. Other default-pool resource locks still prohibit GPU drawing.
    if dc::leased(env, r)
        || (resources::locked(env, r) && !readback::lockable_back_buffer(env, r.pointer, r))
    {
        return Err(INVALID);
    }
    let provider = env.ext.get::<State>().provider;
    r.surface
        .and_then(|s| (provider.target)(env.ext, s))
        .ok_or(INVALID)
}

fn validate_surface(env: &ServiceEnv<'_>, device_id: Id, address: u32) -> Result<Id, u32> {
    let Some(r) = resources::resource(env, address) else {
        return Err(INVALID);
    };
    if r.kind != Kind::Surface || r.device != device_id || r.desc.Usage & 1 == 0 || r.desc.Pool != 0
    {
        return Err(INVALID);
    }
    Ok(com(env)
        .identity::<Payload>(&env.services.objects, address.into())
        .unwrap())
}

pub(super) fn draw_target_of(env: &ServiceEnv<'_>, d: &Device) -> Result<Target, u32> {
    let id = d.render_target.or(d.chain.back_buffer).ok_or(INVALID)?;
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return Err(INVALID);
    };
    let target = target_surface(env, r)?;
    let Some(secondary_id) = d.secondary_render_target else {
        return Ok(target);
    };
    let Some(Payload::Resource(sr)) = com(env).get_identity(&env.services.objects, secondary_id)
    else {
        return Err(INVALID);
    };
    let secondary = target_surface(env, sr)?;
    target
        .with_extra_colors([secondary.image])
        .map_err(|_| INVALID)
}

pub(super) fn release_binding(env: &mut ServiceEnv<'_>, binding: Option<Id>) {
    if let Some(id) = binding {
        let owner = resources::binding_owner(env, id);
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, owner) {
            super::destroy(env, dead);
        }
    }
}

pub(super) fn primary_size(env: &ServiceEnv<'_>, this: u32) -> Result<(u32, u32), u32> {
    let d = device(env, this).ok_or(INVALID)?;
    let id = d.render_target.or(d.chain.back_buffer).ok_or(INVALID)?;
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return Err(INVALID);
    };
    let target = target_surface(env, r)?;
    Ok((target.image.width(), target.image.height()))
}

pub(super) fn refresh_hot_id(env: &ServiceEnv<'_>, device_id: Id) {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, device_id) else {
        return;
    };
    d.hot.borrow_mut().target_size = primary_size(env, d.pointer).ok();
}

pub(super) fn reset_binding(env: &mut ServiceEnv<'_>, device: Id) {
    let (old, secondary) = match com(env).get_identity_mut(&mut env.services.objects, device) {
        Some(Payload::Device(d)) => (d.render_target.take(), d.secondary_render_target.take()),
        _ => (None, None),
    };
    release_binding(env, old);
    release_binding(env, secondary);
    refresh_hot_id(env, device);
}

/// Direct3D 9 GPU render targets and DEFAULT offscreen surfaces start zeroed.
/// Native GPU images begin with undefined contents (on Apple Silicon Metal,
/// unwritten lossless-compressed render targets decode as opaque #FF00FF), so
/// dispatch an initial clear for each newly allocated color level.
pub(super) fn clear_initial(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    mut views: Vec<Target>,
) -> ServiceOutcome {
    let Some(target) = views.pop() else {
        return ServiceOutcome::Return(0);
    };
    let rectangle = adv_device::surface::Rect {
        x: 0,
        y: 0,
        w: target.image.width(),
        h: target.image.height(),
    };
    let outcome = dispatch_now(
        env,
        owner,
        Operation::Clear {
            target,
            outputs: [None; 4],
            rectangle,
            color: Some([0.0; 4]),
            depth: None,
            stencil: None,
        },
    );
    if views.is_empty() {
        outcome
    } else {
        recording::follow(env, outcome, move |env| clear_initial(env, owner, views))
    }
}

pub(super) fn create_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    lockable: i32,
    shared: bool,
) -> Result<(u32, Id, Target), u32> {
    if device(env, this).is_none() {
        return Err(INVALID);
    }
    if width == 0
        || height == 0
        || width
            .checked_mul(height)
            .is_none_or(|n| n > 16 * 1024 * 1024)
    {
        return Err(INVALID);
    }
    if samples != 0 || quality != 0 || shared {
        return Err(UNAVAILABLE);
    }
    let Some(gpu) = env.ext.get::<State>().gpu.as_ref() else {
        return Err(UNAVAILABLE);
    };
    let Some(storage) = format::storage(gpu, format, format::Usage::RenderTarget) else {
        return Err(UNAVAILABLE);
    };
    let target = match storage.allocate(gpu, width, height, 1) {
        Ok(target) => target,
        Err(error) => {
            return Err(match gpu_error(error) {
                ServiceOutcome::Return(code) => code,
                _ => DEVICE_LOST,
            });
        }
    };
    let provider = env.ext.get::<State>().provider;
    let surface = match (provider.insert)(env.ext, target.clone()) {
        Ok(surface) => surface,
        Err(_) => return Err(OUT_OF_MEMORY),
    };
    let owner = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let Some((pointer, _)) = resources::make(
        env,
        Resource {
            pointer: 0,
            device: owner,
            kind: Kind::Surface,
            desc: D3DSURFACE_DESC {
                Format: format,
                Type: 1,
                Usage: 1,
                Pool: 0,
                MultiSampleType: 0,
                MultiSampleQuality: 0,
                Width: width,
                Height: height,
            },
            depth: None,
            surface: Some(surface),
            storage: 0,
            owns_surface: true,
            back_buffer: None,
            lockable: lockable != 0,
            lock: None,
            offscreen_shadow: None,
            container: None,
            levels: Vec::new(),
            level: 0,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        },
    ) else {
        return Err(OUT_OF_MEMORY);
    };
    Ok((pointer, owner, target))
}

#[win32(d3d9,name="IDirect3DDevice9::CreateRenderTarget",level=implement)]
pub(super) fn create(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    samples: i32,
    quality: u32,
    lockable: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, owner, target) = match env.with_service_env(|env| {
        create_op(
            env,
            this.addr(),
            width,
            height,
            format,
            samples,
            quality,
            lockable,
            !shared.is_null(),
        )
    }) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return Outcome::Return(INVALID);
    }
    crate::run_service_with(env, |env| clear_initial(env, owner, vec![target]))
}

#[win32(d3d9,name="IDirect3DDevice9::SetRenderTarget",level=state)]
pub(super) fn set(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, surface: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| set_op(env, this.addr(), index, surface.addr()))
}

pub(super) fn set_op(env: &mut ServiceEnv<'_>, this: u32, index: u32, surface: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    if index >= 4 || (index == 0 && surface == 0) {
        return INVALID;
    }
    if index >= 2 {
        // NumSimultaneousRTs is 2: still accept NULL on slots 2..=3 so engines
        // clearing all four D3D9 slots succeed, and reject non-null bindings.
        return if surface == 0 { 0 } else { INVALID };
    }
    if index == 1 {
        let old = d.secondary_render_target;
        let device_id = com(env)
            .identity::<Payload>(&env.services.objects, this.into())
            .unwrap();
        let new = if surface == 0 {
            None
        } else {
            match validate_surface(env, device_id, surface) {
                Ok(id) => Some(id),
                Err(error) => return error,
            }
        };
        if old != new {
            if let Some(new_id) = new {
                let owner = resources::binding_owner(env, new_id);
                if !com(env).retain_internal(&mut env.services.objects, owner) {
                    return OUT_OF_MEMORY;
                }
            }
            if let Some(Payload::Device(d)) =
                com(env).get_identity_mut(&mut env.services.objects, device_id)
            {
                d.secondary_render_target = new;
                d.hot.borrow_mut().target_version += 1;
            }
            release_binding(env, old);
        }
        return 0;
    }
    let old = d.render_target;
    let device_id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let new = match validate_surface(env, device_id, surface) {
        Ok(id) => id,
        Err(error) => return error,
    };
    let Some(r) = resources::resource(env, surface) else {
        return INVALID;
    };
    let (width, height) = (r.desc.Width, r.desc.Height);
    if old != Some(new) {
        let owner = resources::binding_owner(env, new);
        if !com(env).retain_internal(&mut env.services.objects, owner) {
            return OUT_OF_MEMORY;
        }
    }
    if let Some(Payload::Device(d)) =
        com(env).get_identity_mut(&mut env.services.objects, device_id)
    {
        d.render_target = Some(new);
        {
            let mut hot = d.hot.borrow_mut();
            if old.or(d.chain.back_buffer) != Some(new) {
                hot.target_version += 1;
            }
            let [viewport, scissor] = hot.fixed.state_mut().target_changed(width, height);
            if viewport {
                hot.touch(3);
            }
            if scissor {
                hot.touch(4);
            }
        }
    }
    if old != Some(new) {
        release_binding(env, old);
    }
    refresh_hot_id(env, device_id);
    0
}

pub(super) fn get_op(env: &mut ServiceEnv<'_>, this: u32, index: u32) -> Result<u32, u32> {
    if index >= 4 {
        return Err(INVALID);
    }
    let id = if index == 0 {
        current(env, this)?
    } else {
        let Some(d) = device(env, this) else {
            return Err(INVALID);
        };
        match (index, d.secondary_render_target) {
            (1, Some(id)) => id,
            _ => return Err(resources::NOT_FOUND),
        }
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

#[win32(d3d9,name="IDirect3DDevice9::GetRenderTarget",level=implement)]
pub(super) fn get(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_op(env, this.addr(), index)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
