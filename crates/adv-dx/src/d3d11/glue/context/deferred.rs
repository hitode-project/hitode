//! Deferred command lists and immediate-context state objects.
use super::*;
use crate::d3d11::{caps::FeatureLevel, object::CommandList};
use adv_abi::gfx_iids::*;

pub(in crate::d3d11::glue) fn create_deferred(env: &mut Env<'_>) -> Outcome {
    let (device, flags, out) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |env| {
        call((|| {
            write(env, out, 0u32)?;
            let context = new_deferred(env, device, flags)?;
            write(env, out, context)
        })())
    })
}

pub(in crate::d3d11::glue) fn new_deferred(
    env: &mut ServiceEnv<'_>,
    device: u32,
    flags: u32,
) -> Result<u32, Error> {
    if flags != 0 {
        return Err(Error::InvalidArgument);
    }
    if device::state(env, device)?.flags & 1 != 0 {
        return Err(crate::dxgi::Error::InvalidCall.into());
    }
    let context = alloc(env, FACE.0)?;
    if let Err(error) =
        table(env).attach_deferred(&mut env.services.objects, context, device, flags)
    {
        free(env, context);
        return Err(error.into());
    }
    Ok(context)
}

pub(in crate::d3d11::glue) fn create_state_op(
    env: &mut ServiceEnv<'_>,
    device: u32,
    flags: u32,
    levels: &[u32],
    sdk: u32,
    interface: Iid,
    wants_object: bool,
) -> Result<(FeatureLevel, Option<u32>), Error> {
    let d3d10 = match interface {
        IID_ID3D10DEVICE | IID_ID3D10DEVICE1 => true,
        IID_ID3D11DEVICE | IID_ID3D11DEVICE1 => false,
        _ => return Err(Error::InvalidArgument),
    };
    if flags & !1 != 0 || levels.is_empty() || sdk != 7 {
        return Err(Error::InvalidArgument);
    }
    let level = device::report(env, device)?.level;
    let selected = state_level(env, level, levels)?;
    let new_report = env.ext.get::<State>().devices.reports[selected.column()].clone();
    if !wants_object {
        return Ok((selected, None));
    }
    let object = new_state(env, device, selected, d3d10)?;
    if selected > level
        && let Some(report) = new_report
    {
        ops::object_mut(env, table(env), device)?
            .device_state_mut()
            .unwrap()
            .report = report;
    }
    Ok((selected, Some(object)))
}

pub(in crate::d3d11::glue) fn create_state(env: &mut Env<'_>) -> Outcome {
    let [device, flags, levels, count, sdk, interface, chosen, out] =
        std::array::from_fn(|i| env.arg(i as u32));
    crate::run_service_with(env, |env| {
        status((|| {
            device::report(env, device)?;
            optional(env, out, 0u32)?;
            let interface: Iid = read(env, interface)?;
            let levels = if count == 0 {
                Vec::new()
            } else {
                array::<u32>(env, levels, count)?
            };
            let (selected, object) =
                create_state_op(env, device, flags, &levels, sdk, interface, out != 0)?;
            optional(env, chosen, selected as u32)?;
            match object {
                Some(object) => {
                    write(env, out, object)?;
                    Ok(0)
                }
                None => Ok(1),
            }
        })())
    })
}

/// The first of `levels` a state object of a device at `level` can run at.
fn state_level(
    env: &ServiceEnv<'_>,
    level: FeatureLevel,
    levels: &[u32],
) -> Result<FeatureLevel, Error> {
    let configured = &env.ext.get::<State>().devices.reports;
    levels
        .iter()
        .find_map(|&requested| {
            FeatureLevel::ALL.into_iter().find(|candidate| {
                *candidate as u32 == requested
                    && (*candidate == level || configured[candidate.column()].is_some())
            })
        })
        .ok_or(crate::d3d11::caps::Error::Unsupported.into())
}

fn new_state(
    env: &mut ServiceEnv<'_>,
    device: u32,
    level: FeatureLevel,
    d3d10: bool,
) -> Result<u32, Error> {
    let pointer = alloc(env, "ID3DDeviceContextState")?;
    if let Err(error) =
        table(env).attach_context_state(&mut env.services.objects, pointer, device, level, d3d10)
    {
        free(env, pointer);
        return Err(error.into());
    }
    Ok(pointer)
}

pub(super) fn swap_state(env: &mut Env<'_>) -> Outcome {
    let (context, next, out) = (env.arg(0), env.arg(1), env.arg(2));
    crate::run_service_with(env, |env| {
        let mut released = Release::default();
        let result = (|| {
            if next == 0 {
                return Ok(());
            }
            optional(env, out, 0u32)?;
            let previous = activate_state(env, context, next, out != 0, &mut released)?;
            optional(env, out, previous)
        })();
        released.references = result.map_or_else(Error::hresult, |()| 0);
        retire(env, released)
    })
}

/// Run an immediate context on the state object `next`. With `keep`, return the
/// state it ran on with a reference for the caller.
pub(super) fn activate_state(
    env: &mut ServiceEnv<'_>,
    context: u32,
    next: u32,
    keep: bool,
    released: &mut Release,
) -> Result<u32, Error> {
    let table = table(env);
    let device = bindings::owner(env, context)?;
    let immediate = table
        .get(&env.services.objects, context)
        .and_then(Object::context_data)
        .filter(|context| context.deferred.is_none())
        .ok_or(Error::InvalidArgument)?;
    let current = immediate.active_state;
    let previous_level = immediate.level.unwrap();
    let previous_d3d10 = immediate.d3d10;
    if next == current {
        if keep {
            table.add_ref(&mut env.services.objects, current)?;
        }
        return Ok(current);
    }
    let next_object = table
        .get_mut(&mut env.services.objects, next)
        .filter(|object| object.device() == Some(device))
        .and_then(Object::context_state)
        .filter(|state| state.state.is_some())
        .ok_or(Error::InvalidArgument)?;
    let (next_level, next_d3d10) = (next_object.level, next_object.d3d10);
    table.retain_bound(&mut env.services.objects, next)?;
    let previous_object = match (current, keep) {
        (0, false) => Ok(0),
        (0, true) => new_state(env, device, previous_level, previous_d3d10),
        (_, false) => Ok(current),
        (_, true) => table
            .add_ref(&mut env.services.objects, current)
            .map(|_| current)
            .map_err(Error::from),
    };
    let previous_object = match previous_object {
        Ok(pointer) => pointer,
        Err(error) => {
            table.drop_binding(&mut env.services.objects, next, released);
            return Err(error);
        }
    };
    let next_state = table
        .get_mut(&mut env.services.objects, next)
        .unwrap()
        .context_state()
        .unwrap()
        .state
        .take()
        .unwrap();
    let context = table
        .get_mut(&mut env.services.objects, context)
        .unwrap()
        .context_data_mut()
        .unwrap();
    let previous = std::mem::replace(&mut context.state, next_state);
    context.active_state = next;
    context.level = Some(next_level);
    context.d3d10 = next_d3d10;
    if previous_object == 0 {
        previous.groups().for_each_binding(|pointer| {
            table.drop_binding(&mut env.services.objects, pointer, released)
        });
    } else {
        table
            .get_mut(&mut env.services.objects, previous_object)
            .unwrap()
            .context_state()
            .unwrap()
            .state = Some(previous);
    }
    table.drop_binding(&mut env.services.objects, current, released);
    Ok(previous_object)
}

pub(super) fn get_type(env: &mut Env<'_>) -> Outcome {
    let context = env.arg(0);
    Outcome::Return(u32::from(
        env.with_service_env(|env| current(env, context).is_some()),
    ))
}

pub(super) fn get_context_flags(env: &mut Env<'_>) -> Outcome {
    let context = env.arg(0);
    Outcome::Return(env.with_service_env(|env| current(env, context).map_or(0, |list| list.flags)))
}

pub(in crate::d3d11::glue) fn list_flags(env: &mut Env<'_>) -> Outcome {
    let this = env.arg(0);
    let flags = env
        .ext
        .get::<State>()
        .table
        .get(&env.sys.objects, this)
        .and_then(Object::command_list)
        .map_or(0, |list| list.flags);
    Outcome::Return(flags)
}

pub(super) fn current<'a>(env: &'a ServiceEnv<'_>, context: u32) -> Option<&'a CommandList> {
    table(env)
        .get(&env.services.objects, context)?
        .context_data()?
        .deferred
        .as_ref()
}

pub(super) fn finish_list(env: &mut Env<'_>) -> Outcome {
    let (context, restore, out) = (env.arg(0), env.arg(1) != 0, env.arg(2));
    crate::run_service_with(env, |env| {
        let mut released = Release::default();
        let result = (|| {
            optional(env, out, 0u32)?;
            let pointer = close_list(env, context, out != 0, &mut released)?;
            optional(env, out, pointer)?;
            if !restore {
                bindings::clear_bindings(env, context, &mut released)?;
            }
            #[cfg(feature = "gpu")]
            if restore {
                recording::retain_current_bindings(env, context)?;
            }
            Ok(())
        })();
        released.references = result.map_or_else(Error::hresult, |()| 0);
        retire(env, released)
    })
}

/// End a deferred context's recording and start an empty one. With `keep`,
/// return the recording as a command list; otherwise discard it.
pub(super) fn close_list(
    env: &mut ServiceEnv<'_>,
    context: u32,
    keep: bool,
    released: &mut Release,
) -> Result<u32, Error> {
    let table = table(env);
    let Some(flags) = current(env, context).map(|list| list.flags) else {
        return Err(crate::dxgi::Error::InvalidCall.into());
    };
    #[cfg(feature = "gpu")]
    recording::finish(env, context)?;
    // Only a front that records has more fields.
    #[cfg_attr(not(feature = "gpu"), allow(clippy::needless_update))]
    let empty = || CommandList {
        flags,
        ..Default::default()
    };
    let pointer = if keep {
        let device = bindings::owner(env, context)?;
        let pointer = alloc(env, "ID3D11CommandList")?;
        if let Err(error) =
            table.attach_command_list(&mut env.services.objects, pointer, device, empty())
        {
            free(env, pointer);
            return Err(error.into());
        }
        pointer
    } else {
        0
    };
    let deferred = table
        .get_mut(&mut env.services.objects, context)
        .unwrap()
        .context_data_mut()
        .unwrap()
        .deferred
        .as_mut()
        .unwrap();
    let list = std::mem::replace(deferred, empty());
    if pointer == 0 {
        table.destroy_list(&mut env.services.objects, list, released);
    } else {
        *table
            .get_mut(&mut env.services.objects, pointer)
            .unwrap()
            .command_list_mut()
            .unwrap() = list;
    }
    Ok(pointer)
}

pub(super) fn execute_list(env: &mut Env<'_>) -> Outcome {
    let (context, pointer, restore) = (env.arg(0), env.arg(1), env.arg(2) != 0);
    crate::run_service_with(env, |env| {
        if bindings::owned(env, context, pointer)
            .and_then(Object::command_list)
            .is_none()
        {
            return ServiceOutcome::Return(0);
        }
        #[cfg(feature = "gpu")]
        if let Err(error) = with_context(env, context, |env| replay(env, context, pointer)) {
            return ServiceOutcome::Return(error.hresult());
        }
        if !restore {
            bindings::clear(env, context)
        } else {
            ServiceOutcome::Return(0)
        }
    })
}

#[cfg(feature = "gpu")]
mod recording;
#[cfg(feature = "gpu")]
pub(in crate::d3d11) use recording::Recording;
#[cfg(feature = "gpu")]
pub(super) use recording::{
    map_resource, record, record_args, record_counters, record_update, replay, retain_binding,
    retain_current_bindings, unmap_resource,
};
