//! Wine's wait_suspend and abort_thread at machine scheduling boundaries.
use crate::{
    context, protocol, server,
    status::{self, Error},
};
use adv_cpu::backend::{ArchitecturalState, GuestExt};
use adv_machine::{CtxId, Env, Machine};
use std::collections::BTreeMap;

/// Cookie used by Wine's `wait_suspend` select requests, distinct from every
/// user stack address (`u32`) used by normal `sync::select` waits.
pub(crate) const COOKIE: u64 = u64::MAX - 1;

struct Suspended {
    image: [u8; context::SIZE],
    state: ArchitecturalState,
    initial: Option<(u32, u32)>,
    sent: bool,
}
#[derive(Default)]
struct Signals(BTreeMap<CtxId, Suspended>);
#[derive(Default)]
struct Pending(Vec<CtxId>);
pub(crate) fn queue(env: &mut Env<'_>, id: CtxId) {
    env.ext.get_or_default::<Pending>().0.push(id);
    env.sys.suspend_context(id);
}

pub(crate) fn forget(env: &mut Env<'_>, id: CtxId) {
    env.ext.get_or_default::<Signals>().0.remove(&id);
    env.ext
        .get_or_default::<Pending>()
        .0
        .retain(|&context| context != id);
}

pub fn suspend(env: &mut Env<'_>) -> Result<(), Error> {
    if env
        .ext
        .get_or_default::<Signals>()
        .0
        .contains_key(&env.context)
    {
        return Ok(());
    }
    let state = env
        .cpu
        .capture_architecture()
        .map_err(|e| Error::Unsupported(e.to_string()))?;
    let initial = (env.sys.set_initial_registers(env.context, &[])
        || env.ext.get::<super::Ntdll>().get("LdrInitializeThunk")
            == Some(env.cpu.reg(adv_cpu::backend::Reg::Eip)))
    .then(|| {
        let esp = env.cpu.reg(adv_cpu::backend::Reg::Esp);
        let return_address = env.cpu.read_u32(esp).unwrap_or(0);
        let at = env.cpu.read_u32(esp + 4).unwrap_or_else(|_| {
            env.sys.contexts[env.context as usize].stack_hi - 16 - context::SIZE as u32
        });
        (at, return_address)
    });
    let mut image = context::encode(&state);
    if let Some((at, _)) = initial {
        env.cpu
            .read(at, &mut image)
            .map_err(|_| status::ACCESS_VIOLATION)?;
    }
    env.ext.get_mut::<Signals>().0.insert(
        env.context,
        Suspended {
            image,
            state,
            initial,
            sent: false,
        },
    );
    select(env)
}

/// Writes the resumed start `CONTEXT` and `LdrInitializeThunk` call frame
/// below the resumed `CONTEXT`'s `Esp`, as Wine's `call_init_thunk` does.
/// A parent that wrote below the initial `Esp` and lowered `Esp` via
/// `SetThreadContext` neither clobbers the init frame nor has its stack
/// payload overwritten.
fn place_initial_frame(
    env: &mut Env<'_>,
    context: CtxId,
    image: &[u8; context::SIZE],
    return_address: u32,
) -> Result<(), Error> {
    let esp = u32::from_le_bytes(image[0xc4..0xc8].try_into().unwrap());
    let at = (esp & !3).wrapping_sub(context::SIZE as u32);
    let frame = at.wrapping_sub(20);
    env.cpu
        .write(at, image)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    for (index, value) in [return_address, at, 0, 0, 0].into_iter().enumerate() {
        env.cpu
            .write_u32(frame + 4 * index as u32, value)
            .map_err(|_| status::ACCESS_VIOLATION)?;
    }
    env.cpu.set_reg(adv_cpu::backend::Reg::Esp, frame);
    env.sys.set_start_stack(context, frame);
    Ok(())
}

/// Places the startup frame, or ends `context` when that write faults.
/// The `Esp` is guest state from `SetThreadContext`. A fault belongs to this
/// thread, as a killed suspend does. Returning it through `wake` would stop
/// every process. A guest exception is not a substitute: dispatch writes
/// another frame under the same `Esp`, and that failure stops the session.
fn resume_initial_frame(
    env: &mut Env<'_>,
    context: CtxId,
    image: &[u8; context::SIZE],
    return_address: u32,
) -> Result<(), Error> {
    match place_initial_frame(env, context, image, return_address) {
        Ok(()) => Ok(()),
        Err(Error::Status(code)) => {
            server::end_thread(env, context);
            env.sys.terminate_context_stopped(context, code);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn select(env: &mut Env<'_>) -> Result<(), Error> {
    let context = env.context;
    let mut suspended = env.ext.get_mut::<Signals>().0.remove(&context).unwrap();
    let mut previous = 0;
    let mut result = [0; 40];
    loop {
        let wire = context::to_server(&suspended.image);
        let data = if suspended.sent { &[][..] } else { &wire[..] };
        let mut request = protocol::SelectRequest {
            prev_apc: previous,
            flags: 2,
            cookie: COOKIE,
            timeout: 0,
            ..Default::default()
        };
        let mut reply_data = vec![0; 64 + 3440];
        let (reply, size) = server::request(env, &mut request, &[&result, data], &mut reply_data)?;
        suspended.sent = true;
        if reply.header.error == 0x100 {
            result = crate::apc::invoke(env, &reply_data[..64], false)?;
            previous = reply.apc_handle;
            continue;
        }
        if reply.signaled == 0 {
            server::begin_suspend_wait(env)?;
            if env.sys.contexts[context as usize].suspend_count == 0 {
                env.sys.suspend_context(context);
            }
            env.ext.get_mut::<Signals>().0.insert(context, suspended);
        } else {
            if size >= 64 + 1720 {
                context::from_server(&reply_data[64..], &mut suspended.image);
            }
            if let Some((_, return_address)) = suspended.initial {
                resume_initial_frame(env, context, &suspended.image, return_address)?;
            } else {
                // A signal can interrupt either guest code or a parked host call.
                // Only register parts the server changed replace that saved state.
                context::decode(&suspended.image, &mut suspended.state)
                    .map_err(Error::Unsupported)?;
                env.cpu
                    .restore_architecture(&suspended.state)
                    .map_err(|e| Error::Unsupported(e.to_string()))?;
            }
            if env.sys.contexts[context as usize].suspend_count != 0 {
                env.sys.resume_context(context);
            }
        }
        return Ok(());
    }
}

pub fn deliver(machine: &mut Machine<adv_cpu::Cpu>, tid: i32, sig: i32) -> Result<(), String> {
    let ids: Vec<_> = machine
        .sys
        .contexts
        .iter()
        .filter(|c| !c.is_done() && (tid < 0 || c.id as i32 + 1 == tid))
        .map(|c| c.id)
        .collect();
    for id in ids {
        machine
            .visit_context(Some(id), |env| {
                if sig == libc::SIGQUIT || sig == libc::SIGKILL {
                    server::end_thread(env, id);
                    env.sys.terminate_context_stopped(id, 0);
                    Ok(())
                } else if sig == libc::SIGUSR1 {
                    suspend(env)
                } else {
                    Ok(())
                }
            })?
            .map_err(|e| format!("Wine signal: {e:?}"))?;
    }
    Ok(())
}

pub fn wake(machine: &mut Machine<adv_cpu::Cpu>) -> Result<bool, String> {
    if let Some(pending) = machine.ext.try_get_mut::<Pending>() {
        for id in std::mem::take(&mut pending.0) {
            machine
                .visit_context(Some(id), suspend)?
                .map_err(|e| format!("initial suspend: {e:?}"))?;
        }
    }
    let Some(signals) = machine.ext.try_get::<Signals>().filter(|s| !s.0.is_empty()) else {
        return Ok(false);
    };
    let ids: Vec<_> = signals.0.keys().copied().collect();
    let mut changed = false;
    for id in ids {
        changed |= machine
            .visit_context(Some(id), |env| match server::poll_wake(env) {
                Ok(Some(wake)) if wake.cookie == 0 => {
                    server::end_thread(env, id);
                    env.sys.terminate_context_stopped(id, wake.signaled);
                    Ok(true)
                }
                Ok(Some(_)) => select(env).map(|_| true),
                Ok(None) => Ok(false),
                Err(e) => Err(e),
            })?
            .map_err(|e| format!("Wine signal wake: {e:?}"))?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::{
        Cpu,
        backend::{Guest, Reg},
    };
    use adv_machine::{Clock, layout::PARK_ADDR};

    // spec: PROC-CREATE-4
    #[test]
    fn initial_resume_relocates_init_frame_below_lowered_esp() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let entry = 0x7bc1_37b0;
        let id = machine.spawn("child", entry, &[], 0x10_000).unwrap();
        let stack_hi = machine.sys.contexts[id as usize].stack_hi;
        let initial_esp = stack_hi - 16;
        let payload_base = initial_esp - 0x480;
        let payload = [0x5au8; 0x480];
        let return_address = 0xdead_beef;

        // Simulate a parent writing payload bytes below the initial Esp
        // (clobbering the original init frame area) and lowering Esp in the
        // suspended thread's CONTEXT.
        machine.cpu.write(payload_base, &payload).unwrap();
        let mut state = machine.cpu.capture_architecture().unwrap();
        state.eip = payload_base;
        state.regs[4] = payload_base;
        let image = context::encode(&state);

        machine
            .visit_context(Some(id), |env| {
                place_initial_frame(env, id, &image, return_address)
            })
            .unwrap()
            .unwrap();

        let expected_at = (payload_base & !3) - context::SIZE as u32;
        let expected_frame = expected_at - 20;
        machine
            .visit_context(Some(id), |env| {
                assert_eq!(env.cpu.reg(Reg::Esp), expected_frame);
                assert_eq!(env.cpu.read_u32(expected_frame).unwrap(), return_address);
                assert_eq!(env.cpu.read_u32(expected_frame + 4).unwrap(), expected_at);
                assert_eq!(env.cpu.read_u32(expected_frame + 8).unwrap(), 0);
                assert_eq!(env.cpu.read_u32(expected_frame + 12).unwrap(), 0);
                assert_eq!(env.cpu.read_u32(expected_frame + 16).unwrap(), 0);

                let mut stored_context = [0u8; context::SIZE];
                env.cpu.read(expected_at, &mut stored_context).unwrap();
                assert_eq!(stored_context, image);

                let mut stored_payload = [0u8; 0x480];
                env.cpu.read(payload_base, &mut stored_payload).unwrap();
                assert_eq!(stored_payload, payload);
            })
            .unwrap();
    }

    // spec: PROC-CREATE-5
    #[test]
    fn unwritable_startup_frame_ends_only_that_thread() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let entry = 0x7bc1_37b0;
        let child = machine.spawn("child", entry, &[], 0x10_000).unwrap();
        let sibling = machine.spawn("sibling", entry, &[], 0x10_000).unwrap();
        let sibling_before = {
            let context = machine.sys.context(sibling);
            (
                context.suspend_count,
                context.stack_lo,
                context.stack_hi,
                context.state_name(),
            )
        };
        // Below the lowest user allocation, so the 736-byte startup region
        // under Esp is unmapped.
        let mut state = machine.cpu.capture_architecture().unwrap();
        state.regs[4] = 0x1000;
        let image = context::encode(&state);

        machine
            .visit_context(Some(child), |env| {
                resume_initial_frame(env, child, &image, 0xdead_beef)
            })
            .expect("visit child")
            .expect("startup fault stays with the thread");

        assert_eq!(
            machine.sys.context(child).exit_code(),
            Some(status::ACCESS_VIOLATION)
        );
        let sibling_after = machine.sys.context(sibling);
        assert_eq!(
            (
                sibling_after.suspend_count,
                sibling_after.stack_lo,
                sibling_after.stack_hi,
                sibling_after.state_name(),
            ),
            sibling_before
        );
        assert!(
            machine
                .sys
                .process_identity
                .completion
                .exit_code()
                .is_none()
        );
        machine
            .visit_context(Some(sibling), |env| assert_eq!(env.context, sibling))
            .expect("sibling remains visitable");
    }
}
