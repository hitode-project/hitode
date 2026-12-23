//! SYSTEMMEM to DEFAULT updates over the existing mip layout and GPU uploads.
//! Each matched mip uploads only its dirty rectangle, preserving other texels.
use super::*;
use adv_device::surface::Rect;
use resources::{Kind, Lock};
use std::collections::VecDeque;

#[derive(Default)]
struct Transfers {
    active: Vec<Transfer>,
    scratch: Scratch,
}
// Retain one initialized CPU shadow buffer, independently of live transfers.
// Larger updates still work, but do not leave their allocations in the cache.
const MAX_SCRATCH: usize = 8 * 1024 * 1024;
#[derive(Default)]
struct Scratch {
    raw: Vec<u8>,
}
impl Scratch {
    fn keep(slot: &mut Vec<u8>, candidate: Vec<u8>) {
        if candidate.capacity() <= MAX_SCRATCH && candidate.capacity() > slot.capacity() {
            *slot = candidate;
        }
    }
}
struct Transfer {
    context: u32,
    device: Id,
    source: Id,
    destination: Id,
    source_dirty: Vec<Option<Rect>>,
    destination_dirty: Vec<Option<Rect>>,
    remaining: VecDeque<Upload>,
    current: Option<Commit>,
}
struct Upload {
    level: u32,
    target: Target,
    pixels: Pixels,
    pitch: u32,
    rectangle: Rect,
    guest: Option<adv_machine::text_records::Plane>,
    commit: Commit,
}
struct Commit {
    pitch: u32,
    row: u32,
    height: u32,
    level: u32,
    address: Option<u32>,
    raw: Vec<u8>,
}
pub(super) fn register(registry: &mut Registry) {
    registry.register(update_ABI);
}

/// The transaction reserves both complete textures, including borrowed views.
/// Upload completion clears an individual level lock before its continuation;
/// this reservation therefore lasts until the whole API call finishes.
pub(super) fn reserved(env: &Env<'_>, resource: &Resource) -> bool {
    let Some(transfers) = env.ext.try_get::<Transfers>() else {
        return false;
    };
    let owner = resource
        .container
        .or_else(|| com(env).identity::<Payload>(&env.sys.objects, resource.pointer));
    owner.is_some_and(|owner| {
        transfers
            .active
            .iter()
            .any(|t| t.source == owner || t.destination == owner)
    })
}

#[win32(d3d9, name = "IDirect3DDevice9::UpdateTexture", level = implement)]
fn update(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    destination: GuestPtr<()>,
) -> Outcome {
    let Some(device) = com(env)
        .identity::<Payload>(&env.sys.objects, this.addr())
        .filter(|_| super::device(env, this.addr()).is_some())
    else {
        return Outcome::Return(INVALID);
    };
    if let Some(dst_id) = com(env).identity::<Payload>(&env.sys.objects, destination.addr())
        && resources::resource(env, destination.addr()).is_some_and(|dst| {
            dst.device == device
                && dst.desc.Pool == 0
                && !resources::locked(env, dst)
                && dirty::needs_flush(env, dst_id, dst)
        })
    {
        let outcome = dirty::flush(env, destination.addr());
        return recording::follow(env, outcome, move |env| {
            update(env, this, source, destination)
        });
    }
    if env.ext.try_get::<Transfers>().is_none() {
        env.ext.insert(Transfers::default());
    }
    let mut scratch = std::mem::take(&mut env.ext.get_mut::<Transfers>().scratch);
    let prepared = prepare(env, device, source.addr(), destination.addr(), &mut scratch);
    let cached = &mut env.ext.get_mut::<Transfers>().scratch;
    Scratch::keep(&mut cached.raw, scratch.raw);
    let mut transfer = match prepared {
        Ok(Some(transfer)) => transfer,
        Ok(None) => return Outcome::Return(0),
        Err(error) => {
            if error == UNAVAILABLE {
                adv_abi::warn_unavailable(
                    env,
                    "IDirect3DDevice9::UpdateTexture",
                    "texture upload requires the installed GPU backend",
                );
            }
            return Outcome::Return(error);
        }
    };
    let identities = [device, transfer.source, transfer.destination];
    for (index, id) in identities.into_iter().enumerate() {
        if !com(env).retain_internal(&mut env.sys.objects, id) {
            for &retained in &identities[..index] {
                drop_ref(env, retained);
            }
            return Outcome::Return(OUT_OF_MEMORY);
        }
    }
    // Consume only the marks represented by this snapshot. Later AddDirtyRect
    // marks remain dirty through completion; failure restores these old marks.
    if let Some(Payload::Resource(r)) =
        com(env).get_identity_mut(&mut env.sys.objects, transfer.source)
    {
        for level in &mut r.levels {
            level.dirty = None;
        }
    }
    transfer.context = env.context;
    let destination = transfer.destination;
    env.ext.get_mut::<Transfers>().active.push(transfer);
    next(env, destination)
}

fn prepare(
    env: &mut Env<'_>,
    device: Id,
    source: u32,
    destination: u32,
    scratch: &mut Scratch,
) -> Result<Option<Transfer>, u32> {
    let namespace = com(env);
    let Some(Payload::Resource(src)) = namespace.get(&env.sys.objects, source) else {
        return Err(INVALID);
    };
    let Some(Payload::Resource(dst)) = namespace.get(&env.sys.objects, destination) else {
        return Err(INVALID);
    };
    if src.kind != Kind::Texture
        || dst.kind != Kind::Texture
        || src.device != device
        || dst.device != device
        || src.desc.Pool != 2
        || dst.desc.Pool != 0
        || src.desc.Format != dst.desc.Format
        || resources::locked(env, src)
        || resources::locked(env, dst)
        || src.levels.is_empty()
        || dst.levels.is_empty()
        || src.storage == 0
    {
        return Err(INVALID);
    }
    // Only level zero of an AUTOGENMIPMAP destination takes source pixels, so
    // the source chain may be shorter or longer than the generated one.
    let levels = dst.public_levels();
    let offset = if dst.desc.Usage & resources::AUTOGEN != 0 {
        src.levels
            .iter()
            .position(|s| (s.desc.Width, s.desc.Height) == (dst.desc.Width, dst.desc.Height))
    } else {
        src.levels.len().checked_sub(levels.len())
    }
    .ok_or(INVALID)?;
    for (s, d) in src.levels[offset..].iter().zip(levels) {
        if s.desc.Width != d.desc.Width
            || s.desc.Height != d.desc.Height
            || s.desc.Format != d.desc.Format
            || s.desc.Type != d.desc.Type
        {
            return Err(INVALID);
        }
    }
    if !src.levels.iter().any(|level| level.dirty.is_some()) {
        return Ok(None);
    }
    let state = env.ext.get::<State>();
    if state.gpu.is_none() {
        return Err(UNAVAILABLE);
    }
    let mut remaining = VecDeque::with_capacity(levels.len());
    // Snapshot and validate every matched level before any guest/GPU mutation.
    // A later unreadable mip must not cause an avoidable partial first upload.
    for (index, (s, d)) in src.levels[offset..].iter().zip(levels).enumerate() {
        let Some(rectangle) = s.dirty else {
            continue;
        };
        let pitch = format::pitch(s.desc.Format, s.desc.Width).ok_or(INVALID)?;
        let row = format::pitch(s.desc.Format, rectangle.w).ok_or(INVALID)?;
        let length = format::span(s.desc.Format, pitch, rectangle.w, rectangle.h).ok_or(INVALID)?;
        let at = format::offset(s.desc.Format, pitch, rectangle.x, rectangle.y).ok_or(INVALID)?;
        let source = src.storage.checked_add(s.offset + at).ok_or(INVALID)?;
        adv_abi::guest::check_range(env.cpu, source, length, Prot::READ).map_err(|_| INVALID)?;
        let address = if dst.storage != 0 {
            let address = dst.storage.checked_add(d.offset + at).ok_or(INVALID)?;
            adv_abi::guest::check_range(env.cpu, address, length, Prot::WRITE)
                .map_err(|_| INVALID)?;
            Some(address)
        } else {
            None
        };
        let target = d
            .surface
            .and_then(|surface| (env.ext.get::<State>().provider.target)(env.ext, surface))
            .ok_or(INVALID)?;
        let mut raw = Vec::new();
        if address.is_some() {
            raw = std::mem::take(&mut scratch.raw);
            raw.resize(length as usize, 0);
            env.cpu.read(source, &mut raw).map_err(|_| INVALID)?;
        }
        let raw_pitch = pitch;
        let guest = format::plane(s.desc.Format, source, pitch, (rectangle.w, rectangle.h));
        let state = env.ext.get_mut::<State>();
        let (pixels, pitch) = format::snapshot(
            env.cpu,
            state.gpu.as_mut().unwrap(),
            &mut state.upload_admission,
            &mut state.upload_scratch,
            (s.desc.Format, source, pitch),
            (rectangle.w, rectangle.h),
            (&target.image, rectangle),
        )
        .ok_or(INVALID)?;
        let level = index as u32;
        remaining.push_back(Upload {
            level,
            target,
            pixels,
            pitch,
            rectangle,
            guest,
            commit: Commit {
                pitch: raw_pitch,
                row,
                height: format::row_count(s.desc.Format, rectangle.h),
                level,
                address,
                raw,
            },
        });
    }
    Ok(Some(Transfer {
        context: 0,
        device,
        source: com(env)
            .identity::<Payload>(&env.sys.objects, src.pointer)
            .ok_or(INVALID)?,
        destination: com(env)
            .identity::<Payload>(&env.sys.objects, dst.pointer)
            .ok_or(INVALID)?,
        source_dirty: src.levels.iter().map(|l| l.dirty).collect(),
        destination_dirty: dst.levels.iter().map(|l| l.dirty).collect(),
        remaining,
        current: None,
    }))
}
fn index(env: &Env<'_>, destination: Id) -> usize {
    env.ext
        .get::<Transfers>()
        .active
        .iter()
        .position(|t| t.destination == destination)
        .expect("owned texture update")
}
fn next(env: &mut Env<'_>, destination: Id) -> Outcome {
    let index = index(env, destination);
    let transfer = &mut env.ext.get_mut::<Transfers>().active[index];
    let Some(upload) = transfer.remaining.pop_front() else {
        let outcome = resources::level_zero_written(env, destination);
        return generated(env, destination, outcome);
    };
    let device = transfer.device;
    transfer.current = Some(upload.commit);
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.sys.objects, destination)
    {
        r.levels[upload.level as usize].lock = Some(Lock {
            rectangle: upload.rectangle,
            flags: 0,
            ready: false,
        });
    }
    let outcome = dispatch(
        env,
        device,
        Operation::Upload {
            resource: destination,
            level: Some(upload.level),
            target: upload.target,
            pixels: upload.pixels,
            pitch: upload.pitch,
            rectangle: upload.rectangle,
            guest: upload.guest,
        },
    );
    uploaded(env, destination, outcome)
}
/// The transaction holds both textures until the sublevels are derived.
fn generated(env: &mut Env<'_>, destination: Id, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                generated(env, destination, outcome)
            }),
        },
        other => {
            retire(env, destination, matches!(other, Outcome::Return(0)));
            other
        }
    }
}
fn uploaded(env: &mut Env<'_>, destination: Id, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Return(0) => {
            let index = index(env, destination);
            let commit = env.ext.get::<Transfers>().active[index]
                .current
                .as_ref()
                .unwrap();
            if let Some(address) = commit.address {
                let valid = adv_abi::guest::check_range(
                    env.cpu,
                    address,
                    commit.raw.len() as u32,
                    Prot::WRITE,
                )
                .is_ok();
                if !valid
                    || (0..commit.height).any(|y| {
                        let at = (y * commit.pitch) as usize;
                        env.cpu
                            .write(
                                address + y * commit.pitch,
                                &commit.raw[at..at + commit.row as usize],
                            )
                            .is_err()
                    })
                {
                    retire(env, destination, false);
                    return Outcome::Return(INVALID);
                }
            }
            let level = commit.level;
            if let Some(Payload::Resource(r)) =
                com(env).get_identity_mut(&mut env.sys.objects, destination)
            {
                r.levels[level as usize].dirty = None;
                r.levels[level as usize].upload_probe = None;
            }
            let commit = env.ext.get_mut::<Transfers>().active[index]
                .current
                .take()
                .unwrap();
            let scratch = &mut env.ext.get_mut::<Transfers>().scratch;
            Scratch::keep(&mut scratch.raw, commit.raw);
            next(env, destination)
        }
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                uploaded(env, destination, outcome)
            }),
        },
        other => {
            retire(env, destination, false);
            other
        }
    }
}
fn drop_ref(env: &mut Env<'_>, id: Id) {
    if let Some(Some(dead)) = com(env).release_internal(&mut env.sys.objects, id) {
        destroy(env, dead);
    }
}
fn retire(env: &mut Env<'_>, destination: Id, success: bool) {
    let index = index(env, destination);
    let transfer = env.ext.get_mut::<Transfers>().active.swap_remove(index);
    if !success {
        if let Some(Payload::Resource(r)) =
            com(env).get_identity_mut(&mut env.sys.objects, transfer.source)
        {
            for (level, dirty) in r.levels.iter_mut().zip(transfer.source_dirty) {
                if let Some(rect) = dirty {
                    level.mark(rect);
                }
            }
        }
        if let Some(current) = transfer.current
            && let Some(Payload::Resource(r)) =
                com(env).get_identity_mut(&mut env.sys.objects, destination)
        {
            let level = &mut r.levels[current.level as usize];
            level.lock = None;
            level.dirty = transfer.destination_dirty[current.level as usize];
        }
    }
    // The device stays alive while either resource is being destroyed.
    for id in [transfer.source, transfer.destination, transfer.device] {
        drop_ref(env, id);
    }
}
pub(super) fn reap_cancelled(env: &mut Env<'_>) {
    let Some(transfers) = env.ext.try_get::<Transfers>() else {
        return;
    };
    let cancelled: Vec<_> = transfers
        .active
        .iter()
        .filter(|t| {
            env.sys
                .contexts
                .get(t.context as usize)
                .is_none_or(|c| c.is_done())
        })
        .map(|t| t.destination)
        .collect();
    for destination in cancelled {
        retire(env, destination, false);
    }
}
pub(super) fn cancel_all(env: &mut Env<'_>) {
    while let Some(destination) = env
        .ext
        .try_get::<Transfers>()
        .and_then(|t| t.active.last())
        .map(|t| t.destination)
    {
        retire(env, destination, false);
    }
}

#[cfg(test)]
mod tests;
