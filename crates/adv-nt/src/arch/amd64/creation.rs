//! Native process parameters and attributes around the shared Wine startup handshake.
use super::*;
use crate::host::Host;
use crate::object::Attributes;
use crate::process::creation::{self, Children, Launch};
use adv_machine::ServiceEnv;

fn text(mem: &SparseMemory, at: u64, size: usize) -> Result<String, Status> {
    if size > u16::MAX as usize || size & 1 != 0 {
        return Err(status::INVALID_PARAMETER);
    }
    let mut bytes = vec![0; size];
    mem.read(at, &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
    Ok(String::from_utf16_lossy(
        &bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>(),
    ))
}

pub(super) fn create(
    env: &mut NtCtx<'_>,
    process: &mut Process64,
    vm: &mut Vm64,
    thread: &Thread64,
    a: &Args,
) -> Result<Action, Error> {
    let mem = &mut vm.memory;
    let children = env.ext.try_get::<Children>().ok_or(status::NOT_SUPPORTED)?;
    let params = a[8];
    let normalized = word(mem, params.wrapping_add(8))? & 1 != 0;
    let string = |field| -> Result<String, Status> {
        let at = params.wrapping_add(field);
        let ptr = wide(mem, at.wrapping_add(8))?;
        text(
            mem,
            if normalized {
                ptr
            } else {
                ptr.wrapping_add(params)
            },
            (word(mem, at)? & 0xffff) as usize,
        )
    };
    let mut image = string(0x60)?;
    let command = string(0x70)?;
    if image.to_ascii_lowercase().ends_with("\\explorer.exe") && command.ends_with(" /desktop") {
        return Ok(Action::Desktop);
    }
    if crate::process::auto_debugger(&image, &command, env.services.pid) {
        env.ext.insert(crate::exception::Postmortem);
        if let Some(record) = thread.postmortem(mem) {
            env.ext.insert(record);
        }
        return Err(status::NOT_SUPPORTED.into());
    }
    if !children.available() {
        return Err(status::NO_MEMORY.into());
    }
    let [process_out, thread_out] = [a[0], a[1]];
    write(mem, process_out, &[0; 8])?;
    write(mem, thread_out, &[0; 8])?;
    let list = a[10];
    let len = wide(mem, list)?;
    if a[7] as u32 & !1 != 0 || len < 8 || !(len - 8).is_multiple_of(32) {
        return Err(status::INVALID_PARAMETER.into());
    }
    mem.check(list, len as usize, Access::Read)
        .map_err(|_| ACCESS_VIOLATION)?;
    let (mut parent, mut token) = (0, 0);
    let mut outputs = Vec::new();
    for offset in (8..len).step_by(32) {
        let at = list + offset;
        let kind = wide(mem, at)?;
        let size = wide(mem, at + 8)? as usize;
        let ptr = wide(mem, at + 16)?;
        match kind {
            0x20000 => parent = ptr as u32,
            0x60002 => token = ptr as u32,
            0x20005 => image = text(mem, ptr, size)?,
            0x60001 => return Err(status::NOT_SUPPORTED.into()),
            0x10003 | 6 => {
                let n = size.min(if kind == 6 { 64 } else { 16 });
                let returned = wide(mem, at + 24)?;
                output(mem, ptr, n)?;
                if returned != 0 {
                    output(mem, returned, 8)?;
                }
                outputs.push((kind, ptr, n, returned));
            }
            _ => (),
        }
    }
    let pe = creation::inspect(env, &mut image)?;
    let mut attributes =
        |index: usize| env.within(process, vm, |env| Attributes::wire_at(env, a[index]));
    let (process_attr, thread_attr) = (attributes(4)?, attributes(5)?);
    let mem = &mut vm.memory;
    let (startup, environment) = crate::params::serialize_startup64(mem, params, &image)?;
    let request = Launch {
        process_access: a[2] as u32,
        thread_access: a[3] as u32,
        flags: a[6] as u32,
        thread_flags: a[7] as u32,
        parent,
        token,
        process_attr,
        thread_attr,
        startup,
        environment,
    };
    let created = creation::start(env, image, pe, &request)?;
    let mut writes = Vec::new();
    let client = [u64::from(created.pid), u64::from(created.tid)].map(u64::to_le_bytes);
    let info = section::image_information(&created.pe_info);
    for (kind, ptr, n, returned) in outputs {
        let data = if kind == 6 {
            &info[..]
        } else {
            client.as_flattened()
        };
        writes.push((ptr, data[..n].to_vec()));
        if returned != 0 {
            writes.push((returned, (n as u64).to_le_bytes().to_vec()));
        }
    }
    for (ptr, handle) in [(process_out, created.process), (thread_out, created.thread)] {
        writes.push((ptr, u64::from(handle).to_le_bytes().to_vec()));
    }
    Ok(Action::Wait(
        adv_machine::Wait::Yield,
        Box::new(move |env, _| {
            crate::sync::wait_then(env, created.info, move |env: &mut ServiceEnv<'_>, code| {
                let result = creation::check_startup(env, created.info, code).and_then(|()| {
                    for (ptr, bytes) in &writes {
                        env.store(*ptr, bytes)?;
                    }
                    Ok(())
                });
                let _ = server::close(env, created.info);
                if result.is_err() {
                    let _ = server::close(env, created.process);
                    let _ = server::close(env, created.thread);
                }
                status::finish(result)
            })
        }),
        false,
    ))
}
