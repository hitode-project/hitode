//! GDI leases use the surface CPU mapping and ordered upload paths.
//! A lease owns its controlling resource and device, including across waits.
use super::*;
use crate::interop::DcSurface;
use adv_device::surface::PixelFormat;
use adv_device::surface::Rect;
use resources::{Kind, Lock};
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Acquiring,
    Active,
    Releasing,
}
#[derive(Clone, Copy)]
pub(super) enum DcOutput {
    Win32(GuestPtr<u32>),
    Win64(adv_abi::guest::GuestPtr64<adv_abi::guest::Handle64>),
}

impl DcOutput {
    fn writable(self, env: &ServiceEnv<'_>) -> bool {
        match self {
            Self::Win32(out) => env.vm.mem().check_write(u64::from(out.addr()), 4).is_ok(),
            Self::Win64(out) => env.vm.mem().check_write(out.addr(), 8).is_ok(),
        }
    }

    fn write(self, env: &mut ServiceEnv<'_>, dc: u32) -> bool {
        match self {
            Self::Win32(out) => env
                .vm
                .mem_mut()
                .write_u32(u64::from(out.addr()), dc)
                .is_ok(),
            Self::Win64(out) => env
                .vm
                .mem_mut()
                .write_u64(out.addr(), crate::win64::wide_handle(dc).0)
                .is_ok(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Lease {
    context: u32,
    pointer: u32,
    owner: Id,
    device: Id,
    level: Option<u32>,
    width: u32,
    height: u32,
    output: DcOutput,
    dc: u32,
    phase: Phase,
}
pub(super) fn register(registry: &mut Registry) {
    registry.register(get_ABI);
    registry.register(release_ABI);
}
pub(super) fn leased(env: &ServiceEnv<'_>, r: &Resource) -> bool {
    let owner = r
        .container
        .or_else(|| com(env).identity::<Payload>(&env.services.objects, r.pointer.into()));
    owner.is_some_and(|owner| env.ext.get::<State>().dcs.iter().any(|l| l.owner == owner))
}

#[win32(d3d9, name = "IDirect3DSurface9::GetDC", level = implement)]
fn get(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> Outcome {
    crate::run_service_with(env, |env| get_op(env, this.addr(), DcOutput::Win32(output)))
}
pub(super) fn get_op(env: &mut ServiceEnv<'_>, this: u32, output: DcOutput) -> ServiceOutcome {
    if let Some(r) = resources::resource(env, this) {
        let owner = r.device;
        if recording::has_work(env, owner) {
            return recording::barrier(env, owner, recording::Reason::Dc, move |env| {
                get_op(env, this, output)
            });
        }
    }
    if !output.writable(env) {
        return ServiceOutcome::Return(INVALID);
    }
    let Some(r) = resources::resource(env, this).filter(|r| r.kind == Kind::Surface) else {
        return ServiceOutcome::Return(INVALID);
    };
    // X8R8G8B8 is the currently implemented non-alpha color format. SCRATCH,
    // depth and multisample surfaces cannot lend a GDI DC. Other supported
    // color resources (21/26) contain alpha and are explicitly ineligible.
    if r.desc.Format != 22
        || r.desc.Pool == 3
        || r.depth.is_some()
        || r.desc.MultiSampleType != 0
        || r.desc.MultiSampleQuality != 0
        || resources::locked(env, r)
    {
        return ServiceOutcome::Return(INVALID);
    }
    let id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let owner = resources::binding_owner(env, id);
    if let Some(Payload::Resource(parent)) = com(env).get_identity(&env.services.objects, owner)
        && (parent.lock.is_some() || parent.levels.iter().any(|l| l.lock.is_some()))
    {
        return ServiceOutcome::Return(INVALID);
    }
    let device = r.device;
    let level = r.container.map(|_| r.level);
    let (width, height) = (r.desc.Width, r.desc.Height);
    if !com(env).retain_internal(&mut env.services.objects, device) {
        return ServiceOutcome::Return(OUT_OF_MEMORY);
    }
    if !com(env).retain_internal(&mut env.services.objects, owner) {
        drop_ref(env, device);
        return ServiceOutcome::Return(OUT_OF_MEMORY);
    }
    // Admission above guarantees there is no other lock. Insert the lease
    // after the internal lock call so its ordinary admission can be reused.
    readback::invalidate_offscreen_shadow(env, id);
    let locked = Rc::new(Cell::new(None));
    let outcome = readback::lock_op(
        env,
        this,
        readback::LockOutput::Internal(Rc::clone(&locked)),
        None,
        0,
        true,
    );
    env.ext.get_mut::<State>().dcs.push(Lease {
        context: env.context,
        pointer: this,
        owner,
        device,
        level,
        width,
        height,
        output,
        dc: 0,
        phase: Phase::Acquiring,
    });
    super::targets::refresh_hot_id(env, device);
    acquired(env, owner, locked, outcome)
}
fn acquired(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    locked: Rc<Cell<Option<(i32, u64)>>>,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) => {
            let lease = *env
                .ext
                .get::<State>()
                .dcs
                .iter()
                .find(|l| l.owner == owner)
                .unwrap();
            publish(env, lease, locked.get())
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
                acquired(env, owner, locked, outcome)
            }),
        },
        other => {
            retire(env, owner);
            other
        }
    }
}
fn publish(env: &mut ServiceEnv<'_>, lease: Lease, locked: Option<(i32, u64)>) -> ServiceOutcome {
    if !lease.output.writable(env) {
        return failed_acquire(env, lease.owner, INVALID);
    }
    let Some((pitch, bits)) = locked else {
        return failed_acquire(env, lease.owner, INVALID);
    };
    let Some(length) = (pitch as u32).checked_mul(lease.height) else {
        return failed_acquire(env, lease.owner, INVALID);
    };
    if pitch <= 0 || env.vm.mem().check_read(bits, u64::from(length)).is_err() {
        return failed_acquire(env, lease.owner, INVALID);
    }
    let provider = env.ext.get::<State>().provider;
    let surface = DcSurface {
        surface: None,
        pixels: bits,
        width: lease.width,
        height: lease.height,
        pitch: pitch as u32,
        format: PixelFormat::Bgra32,
    };
    (provider.dc.create)(
        env,
        surface,
        Box::new(move |env, result| {
            let dc = match result {
                Ok(dc) if dc != 0 => dc,
                result => {
                    adv_abi::warn_unavailable_service(
                        env,
                        "IDirect3DSurface9::GetDC",
                        &format!("GDI canvas allocation failed: {result:?}"),
                    );
                    return failed_acquire(env, lease.owner, OUT_OF_MEMORY);
                }
            };
            env.ext
                .get_mut::<State>()
                .dcs
                .iter_mut()
                .find(|l| l.owner == lease.owner)
                .unwrap()
                .dc = dc;
            if !lease.output.write(env, dc) {
                return failed_acquire(env, lease.owner, INVALID);
            }
            env.ext
                .get_mut::<State>()
                .dcs
                .iter_mut()
                .find(|l| l.owner == lease.owner)
                .unwrap()
                .phase = Phase::Active;
            ServiceOutcome::Return(0)
        }),
    )
}
fn failed_acquire(env: &mut ServiceEnv<'_>, owner: Id, error: u32) -> ServiceOutcome {
    close(
        env,
        owner,
        Box::new(move |_, _| ServiceOutcome::Return(error)),
    )
}

#[win32(d3d9, name = "IDirect3DSurface9::ReleaseDC", level = implement)]
pub(super) fn release(env: &mut Env<'_>, this: GuestPtr<()>, dc: Handle) -> Outcome {
    crate::run_service_with(env, |env| release_op(env, this.addr(), dc.0))
}

pub(super) fn release_op(env: &mut ServiceEnv<'_>, this: u32, dc: u32) -> ServiceOutcome {
    let Some(lease) = env
        .ext
        .get::<State>()
        .dcs
        .iter()
        .find(|l| l.pointer == this && l.dc == dc && l.phase == Phase::Active)
        .copied()
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(r) = resources::resource(env, this) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(storage) = resources::storage(env, r) else {
        return ServiceOutcome::Return(INVALID);
    };
    let pitch = format::pitch(22, lease.width).unwrap();
    let length = pitch * lease.height;
    if env
        .vm
        .mem()
        .check_write(storage, u64::from(length))
        .is_err()
    {
        return ServiceOutcome::Return(INVALID);
    }
    let provider = env.ext.get::<State>().provider;
    let surface = DcSurface {
        surface: None,
        pixels: storage,
        width: lease.width,
        height: lease.height,
        pitch,
        format: PixelFormat::Bgra32,
    };
    let selected = env
        .ext
        .get_mut::<State>()
        .dcs
        .iter_mut()
        .find(|l| l.owner == lease.owner)
        .unwrap();
    selected.phase = Phase::Releasing;
    selected.context = env.context;
    (provider.dc.flush)(
        env,
        dc,
        surface,
        Box::new(move |env, result| {
            if result.is_err() {
                env.ext
                    .get_mut::<State>()
                    .dcs
                    .iter_mut()
                    .find(|l| l.owner == lease.owner)
                    .unwrap()
                    .phase = Phase::Active;
                return ServiceOutcome::Return(INVALID);
            }
            let outcome = readback::unlock_internal(env, this);
            let outcome = recording::follow(env, outcome, move |env| {
                if let Some(container) = resources::container_pointer(env, this) {
                    dirty::flush(env, container)
                } else {
                    ServiceOutcome::Return(0)
                }
            });
            released(env, lease.owner, outcome)
        }),
    )
}

fn released(env: &mut ServiceEnv<'_>, owner: Id, outcome: ServiceOutcome) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) => close(
            env,
            owner,
            Box::new(|_, result| ServiceOutcome::Return(if result.is_ok() { 0 } else { INVALID })),
        ),
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                released(env, owner, outcome)
            }),
        },
        ServiceOutcome::Return(error) => {
            let lease = *env
                .ext
                .get::<State>()
                .dcs
                .iter()
                .find(|l| l.owner == owner)
                .unwrap();
            reserve(env, lease, true);
            env.ext
                .get_mut::<State>()
                .dcs
                .iter_mut()
                .find(|l| l.owner == owner)
                .unwrap()
                .phase = Phase::Active;
            ServiceOutcome::Return(error)
        }
        other => {
            retire(env, owner);
            other
        }
    }
}
fn reserve(env: &mut ServiceEnv<'_>, lease: Lease, locked: bool) {
    let lock = locked.then_some(Lock {
        rectangle: Rect {
            x: 0,
            y: 0,
            w: lease.width,
            h: lease.height,
        },
        flags: 0,
        ready: true,
    });
    if let Some(Payload::Resource(r)) =
        com(env).get_identity_mut(&mut env.services.objects, lease.owner)
    {
        if let Some(level) = lease.level {
            r.levels[level as usize].lock = lock;
        } else {
            r.lock = lock;
        }
    }
}
fn drop_ref(env: &mut ServiceEnv<'_>, id: Id) {
    if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
        destroy(env, dead);
    }
}
fn close(env: &mut ServiceEnv<'_>, owner: Id, then: crate::interop::DcFinished) -> ServiceOutcome {
    let lease = *env
        .ext
        .get::<State>()
        .dcs
        .iter()
        .find(|l| l.owner == owner)
        .unwrap();
    if lease.dc == 0 {
        retire(env, owner);
        return then(env, Ok(()));
    }
    let provider = env.ext.get::<State>().provider;
    (provider.dc.release)(
        env,
        lease.dc,
        Box::new(move |env, result| {
            env.ext
                .get_mut::<State>()
                .dcs
                .iter_mut()
                .find(|l| l.owner == owner)
                .unwrap()
                .dc = 0;
            retire(env, owner);
            then(env, result)
        }),
    )
}
fn retire(env: &mut ServiceEnv<'_>, owner: Id) {
    let Some(index) = env
        .ext
        .get::<State>()
        .dcs
        .iter()
        .position(|l| l.owner == owner)
    else {
        return;
    };
    let lease = env.ext.get_mut::<State>().dcs.swap_remove(index);
    reserve(env, lease, false);
    if lease.dc != 0 {
        let provider = env.ext.get::<State>().provider;
        (provider.dc.discard)(env, lease.dc);
    }
    super::targets::refresh_hot_id(env, lease.device);
    drop_ref(env, lease.owner);
    drop_ref(env, lease.device);
}
pub(super) fn reap_cancelled(env: &mut ServiceEnv<'_>, ended: impl Fn(u32) -> bool) {
    let cancelled: Vec<_> = env
        .ext
        .get::<State>()
        .dcs
        .iter()
        .filter(|l| l.phase != Phase::Active && ended(l.context))
        .map(|l| l.owner)
        .collect();
    for owner in cancelled {
        retire(env, owner);
    }
}
pub(super) fn cancel_all(env: &mut ServiceEnv<'_>) {
    while let Some(owner) = env.ext.get::<State>().dcs.last().map(|l| l.owner) {
        retire(env, owner);
    }
}

#[cfg(test)]
mod tests;
