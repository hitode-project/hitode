//! Texture dirtiness lives in the shared mip metadata as each level's bounding
//! rectangle; repeated `UnlockRect` / `AddDirtyRect` updates coalesce into each
//! level's bounding rectangle and upload once on bind, draw, copy, or present.
use super::*;
use adv_device::surface::Rect;
use resources::{Kind, Lock};

/// Per-device set of Pool 0/1 textures with deferred dirty levels awaiting
/// upload at the next bind, draw, copy, or present boundary.
#[derive(Default)]
struct PendingDirty(Vec<(Id, Vec<Id>)>);

pub(super) fn register(registry: &mut Registry) {
    registry.register(add_ABI);
}

pub(super) fn mark_pending(env: &mut ServiceEnv<'_>, device: Id, id: Id) {
    if env.ext.try_get::<PendingDirty>().is_none() {
        env.ext.insert(PendingDirty::default());
    }
    let pending = &mut env.ext.get_mut::<PendingDirty>().0;
    if let Some((_, list)) = pending.iter_mut().find(|(owner, _)| *owner == device) {
        if !list.contains(&id) {
            list.push(id);
        }
    } else {
        pending.push((device, vec![id]));
    }
}

fn clear_pending(env: &mut ServiceEnv<'_>, device: Id, id: Id) {
    if let Some(pending) = env.ext.try_get_mut::<PendingDirty>()
        && let Some(pos) = pending.0.iter().position(|(owner, _)| *owner == device)
    {
        let list = &mut pending.0[pos].1;
        list.retain(|&entry| entry != id);
        if list.is_empty() {
            pending.0.swap_remove(pos);
        }
    }
}

pub(super) fn is_pending(env: &ServiceEnv<'_>, device: Id, id: Id) -> bool {
    env.ext
        .try_get::<PendingDirty>()
        .and_then(|p| p.0.iter().find(|(owner, _)| *owner == device))
        .is_some_and(|(_, list)| list.contains(&id))
}

pub(super) fn needs_flush(env: &ServiceEnv<'_>, id: Id, r: &Resource) -> bool {
    if !resources::has_cpu_dirty_storage(r) || !r.levels.iter().any(|l| l.dirty.is_some()) {
        return false;
    }
    r.desc.Pool == 1 || is_pending(env, r.device, id)
}

fn has_pending(env: &ServiceEnv<'_>, device: Id) -> bool {
    env.ext
        .try_get::<PendingDirty>()
        .and_then(|p| p.0.iter().find(|(owner, _)| *owner == device))
        .is_some_and(|(_, list)| !list.is_empty())
}

pub(super) fn add_rect(env: &mut ServiceEnv<'_>, this: u32, rectangle: Option<RECT>) -> u32 {
    let Some(r) = resources::resource(env, this)
        .filter(|r| r.kind == Kind::Texture && matches!(r.desc.Pool, 1 | 2))
    else {
        return INVALID;
    };
    let region = match rectangle {
        Some(rectangle) => {
            if rectangle.left < 0
                || rectangle.top < 0
                || rectangle.right <= rectangle.left
                || rectangle.bottom <= rectangle.top
                || rectangle.right as u32 > r.desc.Width
                || rectangle.bottom as u32 > r.desc.Height
            {
                return INVALID;
            }
            Some(Rect {
                x: rectangle.left as u32,
                y: rectangle.top as u32,
                w: (rectangle.right - rectangle.left) as u32,
                h: (rectangle.bottom - rectangle.top) as u32,
            })
        }
        None => None,
    };
    let pool = r.desc.Pool;
    let owner = r.device;
    let Some(Payload::Resource(r)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return INVALID;
    };
    for (index, level) in r.public_levels_mut().iter_mut().enumerate() {
        match region {
            Some(rect) => level.mark_scaled(rect, index as u32),
            None => level.mark_all(),
        }
    }
    if let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into()) {
        resources::invalidate_hot_texture(env, id);
        if pool < 2 {
            mark_pending(env, owner, id);
        }
    }
    0
}

#[win32(d3d9, name = "IDirect3DTexture9::AddDirtyRect", level = implement)]
fn add(env: &mut Env<'_>, this: GuestPtr<()>, rectangle: GuestPtr<RECT>) -> Outcome {
    let rect = if rectangle.is_null() {
        None
    } else {
        match rectangle.read(env.cpu) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    Outcome::Return(env.with_service_env(|env| add_rect(env, this.addr(), rect)))
}

pub(super) fn flush(env: &mut ServiceEnv<'_>, pointer: u32) -> ServiceOutcome {
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
        return ServiceOutcome::Return(INVALID);
    };
    next(env, id)
}

pub(super) fn flush_if_container(
    env: &mut ServiceEnv<'_>,
    surface_ptr: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let Some(container) = resources::container_pointer(env, surface_ptr) else {
        return then(env);
    };
    let Some(container_id) = com(env).identity::<Payload>(&env.services.objects, container.into())
    else {
        return then(env);
    };
    let should_flush = resources::resource(env, container)
        .is_some_and(|r| !resources::locked(env, r) && needs_flush(env, container_id, r));
    if !should_flush {
        return then(env);
    }
    let outcome = flush(env, container);
    recording::follow(env, outcome, then)
}

pub(super) fn flush_bound(
    env: &mut ServiceEnv<'_>,
    device_ptr: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let Some((owner, d)) = device_with_id(env, device_ptr) else {
        return then(env);
    };
    let uploads = has_pending(env, owner);
    if !uploads && d.stale_mips.is_empty() {
        return then(env);
    }
    let mut to_flush = Vec::new();
    // Draw preparation owns shader validation and reports its failure.
    let hot = d.hot.borrow();
    if let Ok(mask) = programmable::sample_mask(env, &hot) {
        for (slot, id) in hot.sampled_textures(mask) {
            let generate = d.stale_mips.get(&id.key()) == Some(&true)
                && hot
                    .fixed
                    .program_sampler(slot)
                    .is_ok_and(|s| s.mip.is_some());
            if (uploads || generate)
                && !to_flush.contains(&id)
                && let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id)
                && !resources::locked(env, r)
                && (generate || needs_flush(env, id, r))
            {
                to_flush.push(id);
            }
        }
    }
    drop(hot);
    flush_list(env, to_flush, then)
}

pub(super) fn flush_all(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    if !has_pending(env, owner) {
        return then(env);
    }
    let candidates = env
        .ext
        .try_get::<PendingDirty>()
        .and_then(|p| p.0.iter().find(|(d, _)| *d == owner))
        .map(|(_, list)| list.clone())
        .unwrap_or_default();
    let mut to_flush = Vec::new();
    let mut stale = Vec::new();
    for id in candidates {
        match com(env).get_identity(&env.services.objects, id) {
            Some(Payload::Resource(r)) if resources::has_cpu_dirty_storage(r) => {
                if !r.levels.iter().any(|l| l.dirty.is_some()) {
                    stale.push(id);
                } else if !resources::locked(env, r) {
                    to_flush.push(id);
                }
            }
            _ => stale.push(id),
        }
    }
    for id in stale {
        clear_pending(env, owner, id);
    }
    flush_list(env, to_flush, then)
}

fn flush_list(
    env: &mut ServiceEnv<'_>,
    mut ids: Vec<Id>,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let Some(id) = ids.pop() else {
        return then(env);
    };
    let outcome = match com(env).get_identity(&env.services.objects, id) {
        Some(Payload::Resource(r)) if !needs_flush(env, id, r) => {
            resources::level_zero_written(env, id)
        }
        _ => next(env, id),
    };
    recording::follow(env, outcome, move |env| flush_list(env, ids, then))
}

fn next(env: &mut ServiceEnv<'_>, id: Id) -> ServiceOutcome {
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return ServiceOutcome::Return(INVALID);
    };
    if r.kind != Kind::Texture {
        return ServiceOutcome::Return(INVALID);
    }
    let owner = r.device;
    // Only managed and dynamic textures own CPU shadow storage that uploads
    // dirty levels to a GPU image.
    if !resources::has_cpu_dirty_storage(r) || r.levels.iter().any(|level| level.lock.is_some()) {
        return ServiceOutcome::Return(0);
    }
    let pointer = r.pointer;
    let restored = residency::ensure(env, pointer);
    if restored != 0 {
        return ServiceOutcome::Return(restored);
    }
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some((index, selected, rectangle)) = r
        .levels
        .iter()
        .enumerate()
        .find_map(|(index, level)| Some((index as u32, *level, level.dirty?)))
    else {
        clear_pending(env, owner, id);
        return ServiceOutcome::Return(0);
    };
    let state = env.ext.get::<State>();
    if state.gpu.is_none() {
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DTexture9::AddDirtyRect",
            "dirty texture synchronization requires the installed GPU backend",
        );
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    let Some(target) = selected
        .surface
        .and_then(|surface| (state.provider.target)(env.ext, surface))
    else {
        return ServiceOutcome::Return(INVALID);
    };
    // Read only the dirty rows, from the first dirty texel of the first row
    // to the last of the final one.
    let format = selected.desc.Format;
    let Some(pitch) = format::pitch(format, selected.desc.Width) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (Some(size), Some(offset)) = (
        format::span(format, pitch, rectangle.w, rectangle.h),
        format::offset(format, pitch, rectangle.x, rectangle.y),
    ) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(address) = r
        .storage
        .checked_add(u64::from(selected.offset) + u64::from(offset))
        .filter(|_| r.storage != 0)
    else {
        return ServiceOutcome::Return(INVALID);
    };
    if env.vm.mem().check_read(address, u64::from(size)).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let whole = format::covers(rectangle, &target.image);
    let state = env.ext.get_mut::<State>();
    let probe = if whole {
        format::sample_probe(
            env.vm.mem(),
            &mut state.upload_scratch,
            (format, address, pitch),
            (rectangle.w, rectangle.h),
        )
    } else {
        None
    };
    let hash_whole = match (selected.upload_probe, probe) {
        (Some(prev), Some(now)) => prev == now,
        _ => true,
    };
    let guest = format::plane(format, address, pitch, (rectangle.w, rectangle.h));
    let Some((pixels, pitch)) = format::snapshot_with_hash(
        env.vm.mem(),
        state.gpu.as_mut().unwrap(),
        &mut state.upload_admission,
        &mut state.upload_scratch,
        (format, address, pitch),
        (rectangle.w, rectangle.h),
        (&target.image, rectangle),
        hash_whole,
    ) else {
        return ServiceOutcome::Return(INVALID);
    };
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        // Clear before submission so a later AddDirtyRect cannot be erased by
        // this upload's completion. Its original bytes already belong to the op.
        r.levels[index as usize].dirty = None;
        r.levels[index as usize].upload_probe = if whole { probe } else { None };
        r.levels[index as usize].lock = Some(Lock {
            rectangle,
            flags: 0,
            ready: false,
        });
    }
    let outcome = dispatch(
        env,
        id,
        Operation::Upload {
            resource: id,
            level: Some(index),
            target,
            pixels,
            pitch,
            rectangle,
            guest,
        },
    );
    uploaded(env, id, index, rectangle, outcome)
}

/// Upload all of level zero again before its next use, when it has CPU storage.
pub(super) fn retry_level_zero(env: &mut ServiceEnv<'_>, id: Id) {
    let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id)
    else {
        return;
    };
    if !resources::has_cpu_dirty_storage(r) {
        return;
    }
    let owner = r.device;
    let whole = r.levels[0].whole();
    r.levels[0].mark(whole);
    r.levels[0].upload_probe = None;
    mark_pending(env, owner, id);
    resources::invalidate_hot_texture(env, id);
}

fn uploaded(
    env: &mut ServiceEnv<'_>,
    id: Id,
    index: u32,
    rectangle: Rect,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) if index == 0 => {
            let outcome = resources::level_zero_written(env, id);
            recording::follow(env, outcome, move |env| next(env, id))
        }
        ServiceOutcome::Return(0) => next(env, id),
        ServiceOutcome::Return(error) => {
            let mut owner = None;
            if let Some(Payload::Resource(r)) =
                com(env).get_identity_mut(&mut env.services.objects, id)
            {
                r.levels[index as usize].mark(rectangle);
                r.levels[index as usize].upload_probe = None;
                r.levels[index as usize].lock = None;
                if r.desc.Pool < 2 {
                    owner = Some(r.device);
                }
            }
            if let Some(owner) = owner {
                mark_pending(env, owner, id);
            }
            resources::invalidate_hot_texture(env, id);
            ServiceOutcome::Return(error)
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                uploaded(env, id, index, rectangle, outcome)
            }),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests;
