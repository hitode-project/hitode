//! Descriptor I/O and server file requests, after Wine's `unix/file.c`.

use adv_cpu::backend::Prot;

use super::*;
use crate::host::World;
use crate::object::{read_bytes, read_i64};
use crate::protocol::{
    AddFdCompletionRequest, CreateNamedPipeRequest, IoctlRequest, ReadRequest, WriteRequest,
};

const PENDING: u32 = 0x103;
const END_OF_FILE: u32 = 0xc000_0011;

/// NtReadFile(handle, event, apc, context, *io, *buffer, length, *offset, *key).
pub fn read<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[
        handle,
        event,
        apc,
        context,
        io,
        buffer,
        length,
        offset,
        _key,
    ] = args
    else {
        unreachable!()
    };
    let [handle, event, length] = [handle, event, length].map(|arg| arg as u32);
    if env.is_64() && apc != 0 {
        return status::done(status::NOT_SUPPORTED);
    }
    if io == 0 {
        return status::done(status::ACCESS_VIOLATION);
    }
    let fd = match server::handle_fd(env, handle) {
        Ok(fd) => fd,
        Err(Error::Status(status::BAD_DEVICE_TYPE)) => return server_read(env, args),
        Err(error) => return status::finish(Err(error)),
    };
    let _hold =
        match super::network::guest::before_read(env, &fd, offset, length, args, |env, args| {
            read(env, args)
        }) {
            Ok(hold) => hold,
            Err(outcome) => return outcome,
        };
    let result = (|| {
        if fd.access & 1 == 0 {
            return Err(0xc000_0022u32.into());
        }
        if !env.accessible(buffer, length, Prot::WRITE) {
            return Err(status::ACCESS_VIOLATION.into());
        }
        let asynchronous = fd.options & FILE_SYNCHRONOUS_IO == 0;
        let position = if offset != 0 {
            Some(read_i64(env, offset)?)
        } else {
            None
        };
        if matches!(fd.kind, FD_TYPE_FILE | 4 | 6)
            && asynchronous
            && position.is_none_or(|off| off < 0)
        {
            drop(fd);
            if event != 0 {
                event_op(env, event, 2)?;
            }
            if apc == 0 && context != 0 {
                add_completion(env, handle, context, status::INVALID_PARAMETER, 0, false)?;
            }
            return Err(status::INVALID_PARAMETER.into());
        }
        let reader = env
            .ext()
            .try_get::<volume::Mounts>()
            .and_then(|mounts| mounts.reader(fd.fd));
        let recent = reader.is_none()
            && fd.kind == FD_TYPE_FILE
            && env.ext().try_get::<RecentReads>().is_some();
        let mut fallback = None;
        let bytes = match env.writable_bytes(buffer, length as usize) {
            Some(bytes) => bytes,
            None => fallback.insert(vec![0; length as usize]).as_mut_slice(),
        };
        let position = if fd.kind == FD_TYPE_FILE {
            position.filter(|off| *off != FILE_USE_FILE_POINTER_POSITION)
        } else {
            None
        };
        let observed = recent.then(|| {
            position.unwrap_or_else(|| {
                fd.file.as_ref().map_or_else(
                    // SAFETY: the server descriptor is live.
                    || unsafe { libc::lseek(fd.fd, 0, libc::SEEK_CUR) },
                    |file| file.position.get(),
                )
            })
        });
        let mut total = 0;
        let count = loop {
            // SAFETY: a live server descriptor and a writable buffer of length bytes.
            let count = if let Some(reader) = &reader {
                let reader = reader.as_ref().map_err(|_| 0xc000_0185u32)?;
                let at = position.unwrap_or_else(|| {
                    fd.file.as_ref().map_or_else(
                        || unsafe { libc::lseek(fd.fd, 0, libc::SEEK_CUR) },
                        |file| file.position.get(),
                    )
                }) + if fd.file.is_some() || position.is_some() {
                    total as i64
                } else {
                    0
                };
                let at_unsigned = u64::try_from(at).map_err(|_| status::INVALID_PARAMETER)?;
                let count = reader
                    .read_at(at_unsigned, &mut bytes[total..])
                    .map_err(|_| 0xc000_0185u32)?;
                if position.is_none() && fd.file.is_none() {
                    unsafe {
                        libc::lseek(fd.fd, at + count as i64, libc::SEEK_SET);
                    }
                }
                count as isize
            } else {
                unsafe {
                    match position {
                        Some(off) => {
                            libc::pread(fd.fd, bytes.as_mut_ptr().cast(), bytes.len(), off)
                        }
                        None if fd.file.is_some() => libc::pread(
                            fd.fd,
                            bytes[total..].as_mut_ptr().cast(),
                            bytes.len() - total,
                            fd.file.as_ref().unwrap().position.get() + total as i64,
                        ),
                        None => libc::read(
                            fd.fd,
                            bytes[total..].as_mut_ptr().cast(),
                            bytes.len() - total,
                        ),
                    }
                }
            };
            if count >= 0 {
                total += count as usize;
                if position.is_none()
                    && fd.kind == FD_TYPE_FILE
                    && count != 0
                    && total < bytes.len()
                {
                    continue;
                }
                break total as u32;
            }
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if total != 0 {
                break total as u32;
            }
            let status = write_error();
            drop(fd);
            if event != 0 {
                event_op(env, event, 2)?;
            }
            if position.is_some() && asynchronous && apc == 0 && context != 0 {
                add_completion(env, handle, context, status, 0, false)?;
            }
            return Err(status.into());
        };
        if let Some(at) = observed.and_then(|at| u64::try_from(at).ok())
            && count != 0
            && let Some(recent) = env.ext_mut().try_get_mut::<RecentReads>()
            && let Some(file) = RecentReads::source(&fd)
        {
            recent.record(file, buffer, at, count);
        }
        if let Some(file) = &fd.file {
            if !asynchronous {
                file.position
                    .set(position.unwrap_or_else(|| file.position.get()) + i64::from(count));
            }
        } else if let Some(off) = position
            && !asynchronous
        {
            // SAFETY: the same live regular file; Wine advances its synchronous position.
            unsafe {
                libc::lseek(fd.fd, off + i64::from(count), libc::SEEK_SET);
            }
        }
        let kind = fd.kind;
        drop(fd);
        let status = if count != 0 || length == 0 {
            status::SUCCESS
        } else if matches!(kind, FD_TYPE_FILE | 5 | 6) {
            END_OF_FILE
        } else {
            return Err(0xc000_014bu32.into());
        }; // STATUS_PIPE_BROKEN
        if let Some(bytes) = fallback {
            write_bytes(env, buffer, &bytes[..count as usize])?;
        }
        write_u32(env, io, status)?;
        write_information(env, io, count)?;
        if event != 0 {
            event_op(env, event, 1)?;
        }
        if apc != 0 && (status == status::SUCCESS || asynchronous) {
            let queued = crate::sync::queue_user_apc(env, u32::MAX - 1, apc, [context, io, 0]);
            if let Err(Error::Unsupported(what)) = queued {
                return Err(Error::Unsupported(what));
            }
        }
        let ret = if asynchronous && kind == FD_TYPE_FILE {
            PENDING
        } else {
            status
        };
        if apc == 0 && context != 0 && asynchronous {
            add_completion(env, handle, context, status, count, ret == PENDING)?;
        }
        Ok(ret)
    })();
    match result {
        Ok(status) => status::done(status),
        Err(error) => status::finish(Err(error)),
    }
}

pub(super) fn add_completion(
    env: &mut impl Caller,
    handle: u32,
    value: u64,
    status: u32,
    count: u32,
    asynchronous: bool,
) -> Result<(), Error> {
    let mut request = AddFdCompletionRequest {
        handle,
        cvalue: value,
        status,
        information: u64::from(count),
        r#async: i32::from(asynchronous),
        ..Default::default()
    };
    server::request(env, &mut request, &[], &mut [])?;
    Ok(())
}

/// Signal an I/O event as NtSetEvent and NtResetEvent would; like the
/// server's own reply, an event that rejects the operation is no I/O failure.
pub(crate) fn event_op(env: &mut impl Caller, handle: u32, op: i32) -> Result<(), Error> {
    match crate::sync::signal(env, handle, op) {
        Ok(_) | Err(Error::Status(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

fn server_read<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let result = (|| {
        let &[handle, event, apc, context, io, buffer, length, offset, _] = args else {
            unreachable!()
        };
        let [handle, event, length] = [handle, event, length].map(|arg| arg as u32);
        if !env.accessible(buffer, length, Prot::WRITE) {
            return Err(status::ACCESS_VIOLATION.into());
        }
        let mut request = ReadRequest {
            r#async: async_data(handle, event, apc, context, io),
            pos: if offset == 0 {
                0
            } else {
                read_i64(env, offset)? as u64
            },
            ..Default::default()
        };
        let mut bytes = vec![0; length as usize];
        let (reply, size) = server::request(env, &mut request, &[], &mut bytes)?;
        if reply.header.error == PENDING {
            env.ext_mut()
                .get_or_default::<AsyncReads>()
                .0
                .insert(io, (buffer, length));
            device::serve(env)?;
        }
        write_bytes(env, buffer, &bytes[..size])?;
        if reply.wait != 0 && reply.header.error != PENDING {
            write_u32(env, io, reply.header.error)?;
            write_information(env, io, size as u32)?;
        }
        Ok((reply.header.error, reply.wait, reply.options))
    })();
    match result {
        Ok((status, 0, _)) => status::done(status),
        Ok((_, wait, options)) => {
            crate::sync::wait_single(env, &[wait.into(), u64::from(options & 0x10 != 0), 0])
        }
        Err(error) => status::finish(Err(error)),
    }
}

pub(super) fn server_write<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let result = (|| {
        let &[handle, event, apc, context, io, buffer, length, offset, _] = args else {
            unreachable!()
        };
        let [handle, event, length] = [handle, event, length].map(|arg| arg as u32);
        if io == 0 {
            return Err(status::ACCESS_VIOLATION.into());
        }
        let mut request = WriteRequest {
            r#async: async_data(handle, event, apc, context, io),
            pos: if offset == 0 {
                0
            } else {
                read_i64(env, offset)? as u64
            },
            ..Default::default()
        };
        let mut bytes = vec![0; length as usize];
        if env.load(buffer, &mut bytes).is_err() {
            return Err(super::invalid_write_buffer(env, event));
        }
        let (reply, _) = server::request(env, &mut request, &[&bytes], &mut [])?;
        if reply.header.error == PENDING {
            device::serve(env)?;
        } else if reply.wait != 0 && reply.header.error == 0 {
            write_u32(env, io, reply.header.error)?;
            write_information(env, io, reply.size)?;
        }
        Ok((reply.header.error, reply.wait, reply.options))
    })();
    match result {
        Ok((status, 0, _)) => status::done(status),
        Ok((_, wait, options)) => {
            crate::sync::wait_single(env, &[wait.into(), u64::from(options & 0x10 != 0), 0])
        }
        Err(error) => status::finish(Err(error)),
    }
}

/// NtCreateNamedPipeFile(*handle, access, *attributes, *io, sharing,
/// disposition, options, type, read_mode, completion_mode, max_instances,
/// inbound_quota, outbound_quota, *timeout).
pub fn create_named_pipe<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[
        handle,
        access,
        attributes,
        io,
        sharing,
        disposition,
        options,
        kind,
        read_mode,
        completion_mode,
        maxinstances,
        insize,
        outsize,
        timeout,
    ] = args
    else {
        unreachable!()
    };
    let [
        access,
        sharing,
        disposition,
        options,
        maxinstances,
        insize,
        outsize,
    ] = [
        access,
        sharing,
        disposition,
        options,
        maxinstances,
        insize,
        outsize,
    ]
    .map(|arg| arg as u32);
    let [kind, read_mode, completion_mode] =
        [kind, read_mode, completion_mode].map(|arg| arg as u32);
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attributes = Attributes::read(env, attributes)?;
        let mut request = CreateNamedPipeRequest {
            access,
            options,
            sharing,
            disposition,
            maxinstances,
            insize,
            outsize,
            timeout: if timeout == 0 {
                0
            } else {
                read_i64(env, timeout)?
            },
            flags: u32::from(kind != 0)
                | (u32::from(read_mode != 0) << 1)
                | (u32::from(completion_mode != 0) << 2),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attributes.wire()], &mut [])?;
        write_u32(env, io, reply.header.error)?;
        status::check(reply.header.error)?;
        write_handle(env, handle, reply.handle)?;
        write_information(
            env,
            io,
            if reply.created != 0 {
                FILE_CREATED
            } else {
                FILE_OPENED
            },
        )?;
        Ok(())
    })())
}

/// A control the server carries out, as Wine's `server_ioctl_file`:
/// `args` are NtFsControlFile's or NtDeviceIoControlFile's.
pub(super) fn server_ioctl<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let result = (|| {
        let &[
            handle,
            event,
            apc,
            context,
            io,
            code,
            input,
            input_size,
            out,
            out_size,
        ] = args
        else {
            unreachable!()
        };
        let [handle, event, code, input_size, out_size] =
            [handle, event, code, input_size, out_size].map(|arg| arg as u32);
        let mut request = IoctlRequest {
            code,
            r#async: async_data(handle, event, apc, context, io),
            ..Default::default()
        };
        let input = read_bytes(env, input, input_size)?;
        // Only METHOD_BUFFERED leaves the output buffer out of the request.
        let output = if code & 3 != 0 {
            read_bytes(env, out, out_size)?
        } else {
            Vec::new()
        };
        let mut bytes = vec![0; out_size as usize];
        let (reply, size) = server::request(env, &mut request, &[&input, &output], &mut bytes)?;
        if reply.header.error == PENDING {
            env.ext_mut()
                .get_or_default::<AsyncReads>()
                .0
                .insert(io, (out, out_size));
            device::serve(env)?;
        }
        write_bytes(env, out, &bytes[..size])?;
        if reply.wait != 0 && reply.header.error != PENDING {
            write_u32(env, io, reply.header.error)?;
            write_information(env, io, size as u32)?;
        }
        Ok((reply.header.error, reply.wait, reply.options))
    })();
    match result {
        Ok((status, 0, _)) => status::done(status),
        Ok((_, wait, options)) => {
            crate::sync::wait_single(env, &[wait.into(), u64::from(options & 0x10 != 0), 0])
        }
        Err(error) => status::finish(Err(error)),
    }
}

#[derive(Default)]
struct AsyncReads(std::collections::HashMap<u64, (u64, u32)>);

/// The requests of AMD64 threads the server still holds, by status block. A
/// thread that ended leaves `None`. Directory notifications can share one
/// status block, so [`DirectoryChanges`] keeps the owner of each.
#[derive(Default)]
struct Owners(std::collections::HashMap<u64, Option<adv_machine::CtxId>>);

/// Notes that the calling thread's request on status block `io` is pending.
pub(crate) fn note_pending(env: &mut impl Caller, io: u64) {
    let context = env.context();
    env.ext_mut()
        .get_or_default::<Owners>()
        .0
        .insert(io, Some(context));
}

/// Gives up the requests of a thread that ended. Any thread of the process
/// may run their completion, and must not write to buffers that were on the
/// ended thread's stack.
pub fn abandon(env: &mut impl Caller, context: adv_machine::CtxId) {
    if let Some(owners) = env.ext_mut().try_get_mut::<Owners>() {
        for owner in owners.0.values_mut().filter(|o| **o == Some(context)) {
            *owner = None;
        }
    }
    if let Some(changes) = env.ext_mut().try_get_mut::<DirectoryChanges>() {
        for change in changes.pending.values_mut() {
            if change.owner == Some(context) {
                change.owner = None;
            }
        }
    }
}

/// The system APC completing server-side I/O or a directory notification.
pub fn complete_async(env: &mut impl Host, call: &[u8; 64]) -> Result<[u8; 40], Error> {
    let word = |offset| u32::from_le_bytes(call[offset..offset + 4].try_into().unwrap());
    let mut status = word(4);
    let user = u64::from_le_bytes(call[8..16].try_into().unwrap());
    let iosb = u64::from_le_bytes(call[16..24].try_into().unwrap());
    let mut total = word(24);
    let change = env
        .ext_mut()
        .try_get_mut::<DirectoryChanges>()
        .and_then(|changes| changes.pending.remove(&user));
    let (owner, abandoned) = if let Some(change) = &change {
        (None, change.owner.is_none())
    } else {
        let owners = env.ext_mut().try_get_mut::<Owners>();
        let owner = owners.and_then(|owners| owners.0.remove(&iosb));
        (owner, owner == Some(None))
    };
    if abandoned {
        const CANCELLED: u32 = 0xc000_0120;
        status = CANCELLED;
    }
    if let Some((code, count)) = socket::complete(env, user, status)? {
        status = code;
        total = count;
    } else if let Some(change) = change {
        total = 0;
        if status == 0x101 {
            (status, total) = read_changes(env, change.handle, change.buffer, change.length)?;
        }
    } else {
        let read = env.ext_mut().get_or_default::<AsyncReads>().0.remove(&user);
        if status == 0x101 {
            let (buffer, length) = read.unwrap_or_default();
            let mut bytes = vec![0; length as usize];
            let mut request = crate::protocol::GetAsyncResultRequest {
                user_arg: user,
                ..Default::default()
            };
            let (reply, size) = server::request(env, &mut request, &[], &mut bytes)?;
            status = reply.header.error;
            write_bytes(env, buffer, &bytes[..size])?;
        }
    }
    if status == PENDING {
        if let Some(owner) = owner {
            env.ext_mut().get_mut::<Owners>().0.insert(iosb, owner);
        }
    } else if iosb != 0 && !abandoned {
        set_iosb(env, iosb, status, total)?;
    }
    let mut result = [0; 40];
    result[..4].copy_from_slice(&2u32.to_le_bytes());
    result[4..8].copy_from_slice(&status.to_le_bytes());
    result[8..12].copy_from_slice(&total.to_le_bytes());
    Ok(result)
}

/// NtCreateMailslotFile(*handle, access, *attributes, *io, options,
/// quota, max_message_size, *timeout). Wine leaves the status block alone.
pub fn create_mailslot<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_handle(env, args[0], 0)?;
        let attributes = Attributes::read(env, args[2])?;
        let mut request = crate::protocol::CreateMailslotRequest {
            access: args[1] as u32,
            options: args[4] as u32,
            max_msgsize: args[6] as u32,
            read_timeout: if args[7] == 0 {
                -1
            } else {
                read_i64(env, args[7])?
            },
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attributes.wire()], &mut [])?;
        status::check(reply.header.error)?;
        write_handle(env, args[0], reply.handle)?;
        Ok(())
    })())
}

pub(super) fn set_iosb(env: &mut impl Host, io: u64, code: u32, count: u32) -> Result<(), Error> {
    write_information(env, io, count)?;
    write_u32(env, io, code)?;
    Ok(())
}

/// NtCancelIoFile(handle, *io).
pub fn cancel<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    cancel_io(env, args[0] as u32, 0, args[1], true)
}

/// NtCancelIoFileEx(handle, *request_io, *io).
pub fn cancel_ex<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    cancel_io(env, args[0] as u32, args[1], args[2], false)
}

fn cancel_io<H: Host>(
    env: &mut H,
    handle: u32,
    io: u64,
    output: u64,
    only_thread: bool,
) -> Reply<H> {
    let mut request = crate::protocol::CancelAsyncRequest {
        handle,
        iosb: io,
        only_thread: i32::from(only_thread),
        ..Default::default()
    };
    let reply = match server::request(env, &mut request, &[], &mut []) {
        Ok((reply, _)) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    let code = reply.header.error;
    if code == status::INVALID_HANDLE {
        return status::done(code);
    }
    if let Err(error) = device::serve(env) {
        return status::finish(Err(error));
    }
    if code == 0 && reply.cancel_handle != 0 {
        return crate::sync::wait_then_alertable(
            env,
            reply.cancel_handle,
            true,
            Box::new(move |env, _| {
                status::finish((|| {
                    server::close(env, reply.cancel_handle)?;
                    set_iosb(env, output, code, 0)
                })())
            }),
        );
    }
    match set_iosb(env, output, code, 0) {
        Ok(()) => status::done(code),
        Err(error) => status::finish(Err(error)),
    }
}

/// NtCancelSynchronousIoFile(thread, *request_io, *io).
pub fn cancel_sync<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let result = (|| {
        let mut request = crate::protocol::CancelSyncRequest {
            handle: args[0] as u32,
            iosb: args[1],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        device::serve(env)?;
        set_iosb(env, args[2], reply.header.error, 0)?;
        status::check(reply.header.error)
    })();
    status::finish(result)
}

/// Wine checks descriptor access even when the host descriptor permits more.
fn fd_access(env: &mut impl Host, handle: u32, wanted: u32) -> Result<server::HandleFd, Error> {
    let fd = server::handle_fd(env, handle)?;
    if fd.access & wanted != wanted {
        return Err(0xc000_0022u32.into());
    }
    Ok(fd)
}

pub(crate) fn flush_fd(fd: std::os::fd::RawFd, kind: i32) -> u32 {
    #[cfg(not(target_os = "macos"))]
    let _ = kind;
    // HOST-SAVE-3: on macOS, explicit NtFlushBuffersFile on regular files
    // requests F_FULLFSYNC (falling back to fsync only if unsupported).
    #[cfg(target_os = "macos")]
    let ok = if kind == 1 {
        // SAFETY: `fd` is a live regular file descriptor; F_FULLFSYNC takes no arg.
        if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } != -1 {
            true
        } else {
            let err = std::io::Error::last_os_error().raw_os_error();
            matches!(err, Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY))
                && unsafe { libc::fsync(fd) } == 0
        }
    } else {
        // SAFETY: the server descriptor is live for this call.
        unsafe { libc::fsync(fd) == 0 }
    };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: the server descriptor is live for this call.
    let ok = unsafe { libc::fsync(fd) == 0 };
    if ok { 0 } else { write_error() }
}

/// NtFlushBuffersFile(handle, *io).
pub fn flush<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    flush_ex(env, &[args[0], 0, 0, 0, args[1]])
}

/// NtFlushBuffersFileEx(handle, flags, params, size, *io).
/// Wine ignores flags and parameters.
pub fn flush_ex<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let handle = args[0] as u32;
    let io = args[4];
    if io == 0 || !env.accessible(io, 2 * env.pointer() as u32, Prot::WRITE) {
        return status::done(status::ACCESS_VIOLATION);
    }
    let fd = match fd_access(env, handle, 2) {
        Err(Error::Status(0xc000_0022)) => fd_access(env, handle, 4),
        other => other,
    };
    match fd {
        Ok(fd) if matches!(fd.kind, 1 | 2 | 5) => {
            let code = flush_fd(fd.fd, fd.kind);
            drop(fd);
            match set_iosb(env, io, code, 0) {
                Ok(()) => status::done(code),
                Err(error) => status::finish(Err(error)),
            }
        }
        Err(Error::Status(0xc000_0022)) => status::done(0xc000_0022),
        Err(Error::Unsupported(what)) => status::fail(what),
        _ => {
            let result = (|| {
                let mut request = crate::protocol::FlushRequest {
                    r#async: async_data(handle, 0, 0, 0, io),
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                if reply.header.error == PENDING {
                    device::serve(env)?;
                } else if reply.event != 0 {
                    set_iosb(env, io, reply.header.error, 0)?;
                }
                Ok((reply.header.error, reply.event))
            })();
            match result {
                Ok((code, 0)) => status::done(code),
                Ok((_, event)) => crate::sync::wait_single(env, &[event.into(), 0, 0]),
                Err(error) => status::finish(Err(error)),
            }
        }
    }
}

pub(super) fn async_data(handle: u32, event: u32, apc: u64, context: u64, io: u64) -> [u8; 40] {
    let mut data = [0; 40];
    data[..4].copy_from_slice(&handle.to_le_bytes());
    data[4..8].copy_from_slice(&event.to_le_bytes());
    for (offset, value) in [(8, io), (16, io), (24, apc), (32, context)] {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    data
}

/// NtDeviceIoControlFile: disk-family requests first try Wine's CD-ROM path.
pub fn device_control<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let (handle, code) = (args[0] as u32, args[5] as u32);
    if env.is_64() && args[2] != 0 {
        return status::done(status::NOT_SUPPORTED);
    }
    if handle == u32::MAX {
        return status::done(status::INVALID_HANDLE);
    }
    match code {
        socket::RECVMSG => return socket::transfer(env, args, false),
        socket::SENDMSG => return socket::transfer(env, args, true),
        socket::FIONREAD => return socket::available(env, args),
        _ => {}
    }
    if let Ok(fd) = server::handle_fd(env, handle)
        && volume::mounts(env).info(fd.fd).is_some()
    {
        return status::done(status::NOT_SUPPORTED);
    }
    if matches!(code >> 16, 2 | 4 | 7 | 0x2d | 0x33) {
        let result = (|| {
            let fd = server::handle_fd(env, handle)?;
            // CDROM_Open fstats first. With no host disk devices, Apple's
            // get_parent_device rejects ordinary descriptors before dispatch.
            // SAFETY: a live descriptor and a writable stat buffer.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd.fd, &mut stat) } != 0 {
                return Err(write_error().into());
            }
            let devices = &mut env.ext_mut().get_or_default::<CdromDevices>().0;
            let identity = (stat.st_dev as u64, stat.st_ino);
            let mut empty = None;
            let mut found = false;
            for (index, value) in devices.iter().enumerate() {
                if empty.is_none() && *value == (0, 0) {
                    empty = Some(index);
                } else if *value == identity {
                    found = true;
                    break;
                }
            }
            if !found {
                let Some(empty) = empty else {
                    return Err(status::NOT_IMPLEMENTED.into());
                };
                devices[empty] = identity;
            }
            if stat.st_mode & libc::S_IFMT != libc::S_IFCHR {
                return Err(status::OBJECT_TYPE_MISMATCH.into());
            }
            Err(status::NO_SUCH_FILE.into())
        })();
        match result {
            Err(Error::Status(status::NOT_SUPPORTED | status::BAD_DEVICE_TYPE)) => {}
            other => return status::finish(other),
        }
    }
    server_ioctl(env, args)
}

#[derive(Default)]
struct CdromDevices([(u64, u64); 5]);

/// NtLockFile(file, event, apc, context, *io, *offset, *count, *key,
/// dont_wait, exclusive).
pub fn lock<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    if args[2] != 0 || args[4] != 0 || args[7] != 0 {
        return status::done(status::NOT_IMPLEMENTED);
    }
    let result = (|| {
        Ok(crate::protocol::LockFileRequest {
            handle: args[0] as u32,
            offset: read_i64(env, args[5])? as u64,
            count: read_i64(env, args[6])? as u64,
            shared: i32::from(args[9] as u8 == 0),
            wait: i32::from(args[8] as u8 == 0),
            ..Default::default()
        })
    })();
    match result {
        Ok(request) => lock_request(env, request, args[1] as u32),
        Err(error) => status::finish(Err(error)),
    }
}

fn lock_request<H: Host>(
    env: &mut H,
    mut request: crate::protocol::LockFileRequest,
    event: u32,
) -> Reply<H> {
    let reply = match server::request(env, &mut request, &[], &mut []) {
        Ok((reply, _)) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    if reply.header.error != PENDING {
        if reply.header.error == 0 && event != 0 {
            return status::finish(event_op(env, event, 1));
        }
        return status::done(reply.header.error);
    }
    if reply.overlapped != 0 {
        if reply.handle != 0 {
            let _ = server::close(env, reply.handle);
        }
        return status::done(PENDING);
    }
    if reply.handle != 0 {
        crate::sync::wait_then(env, reply.handle, move |env, _| {
            if let Err(error) = server::close(env, reply.handle) {
                return status::finish(Err(error));
            }
            lock_request(env, request, event)
        })
    } else {
        // Wine retries a host Unix lock conflict after 100 ms. There is no
        // server wake for that conflict; the delay belongs to the machine.
        let deadline = env.services_mut().clock.now_us().saturating_add(100_000);
        H::World::block(adv_machine::Wait::Until(deadline), false, move |env, _| {
            lock_request(env, request, event)
        })
    }
}

/// NtUnlockFile(handle, *io, *offset, *count, *key).
pub fn unlock<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_information(env, args[1], 0)?;
        let code = if args[4] != 0 {
            status::NOT_IMPLEMENTED
        } else {
            let mut request = crate::protocol::UnlockFileRequest {
                handle: args[0] as u32,
                offset: read_i64(env, args[2])? as u64,
                count: read_i64(env, args[3])? as u64,
                ..Default::default()
            };
            server::request(env, &mut request, &[], &mut [])?
                .0
                .header
                .error
        };
        write_u32(env, args[1], code)?;
        status::check(code)
    })())
}

/// NtNotifyChangeDirectoryFile(handle, event, apc, context, *io, buffer,
/// size, filter, subtree).
pub fn notify_change<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    if env.is_64() && args[2] != 0 {
        return status::done(status::NOT_SUPPORTED);
    }
    if args[4] == 0 {
        return status::done(status::ACCESS_VIOLATION);
    }
    let filter = args[7] as u32;
    if filter == 0 || filter & !0x17f != 0 {
        return status::done(status::INVALID_PARAMETER);
    }
    let result = (|| {
        // Wine allocates separate async state even when FindFirstChangeNotification
        // shares its dummy IOSB. Tokens above the guest address space stay distinct.
        let changes = env.ext_mut().get_or_default::<DirectoryChanges>();
        let user = DIRECTORY_TOKEN + changes.next;
        changes.next += 1;
        let mut data = async_data(args[0] as u32, args[1] as u32, args[2], args[3], args[4]);
        data[16..24].copy_from_slice(&user.to_le_bytes());
        let mut request = crate::protocol::ReadDirectoryChangesRequest {
            filter,
            subtree: i32::from(args[8] as u8 != 0),
            want_data: i32::from(args[5] != 0),
            r#async: data,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        if reply.header.error == PENDING {
            let change = DirectoryChange {
                handle: args[0] as u32,
                buffer: args[5],
                length: args[6] as u32,
                owner: Some(env.context()),
            };
            env.ext_mut()
                .get_or_default::<DirectoryChanges>()
                .pending
                .insert(user, change);
        }
        status::check(reply.header.error)
    })();
    status::finish(result)
}

/// Above every user address of either architecture.
const DIRECTORY_TOKEN: u64 = 1 << 63;

#[derive(Default)]
struct DirectoryChanges {
    next: u64,
    /// By the token that names the request to the server.
    pending: std::collections::HashMap<u64, DirectoryChange>,
}

struct DirectoryChange {
    handle: u32,
    buffer: u64,
    length: u32,
    /// The calling thread, or `None` once it ended.
    owner: Option<adv_machine::CtxId>,
}

fn read_changes(
    env: &mut impl Host,
    handle: u32,
    buffer: u64,
    length: u32,
) -> Result<(u32, u32), Error> {
    let mut request = crate::protocol::ReadChangeRequest {
        handle,
        ..Default::default()
    };
    let mut data = vec![0; length.max(4096) as usize];
    let (reply, size) = server::request(env, &mut request, &[], &mut data)?;
    if reply.header.error != 0 || buffer == 0 {
        return Ok((0x10c, 0)); // STATUS_NOTIFY_ENUM_DIR
    }
    let mut offset = 0;
    let mut used = 0;
    let mut last = None;
    while offset < size && length - used >= 16 {
        let action = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
        let count = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let name =
            String::from_utf8_lossy(&data[offset + 8..offset + 8 + count]).replace('/', "\\");
        let available = (length - used - 12) / 2;
        let name: Vec<u8> = name
            .encode_utf16()
            .take(available as usize)
            .flat_map(u16::to_le_bytes)
            .collect();
        let chars = name.len() as u32 / 2;
        write_u32(env, buffer + u64::from(used) + 4, action)?;
        write_u32(env, buffer + u64::from(used) + 8, chars)?;
        write_bytes(env, buffer + u64::from(used) + 12, &name)?;
        if chars == available {
            break;
        }
        let entry_size = 12 + name.len() as u32;
        write_u32(env, buffer + u64::from(used) + 8, chars * 2)?;
        write_u32(env, buffer + u64::from(used), entry_size)?;
        last = Some(buffer + u64::from(used));
        used += entry_size;
        offset += (8 + count).next_multiple_of(4);
    }
    if offset != size {
        return Ok((0x10c, 0));
    }
    if let Some(last) = last {
        write_u32(env, last, 0)?;
    }
    Ok((0, used))
}

/// NtReadFileScatter and NtWriteFileGather use one guest page per segment.
pub fn read_scatter<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    segmented_io(env, args, false)
}

pub fn write_gather<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    segmented_io(env, args, true)
}

fn segmented_io<H: Host>(env: &mut H, args: &[u64], writing: bool) -> Reply<H> {
    let &[handle, event, apc, context, io, segments, length, offset, _] = args else {
        unreachable!()
    };
    let [handle, event, length] = [handle, event, length].map(|arg| arg as u32);
    if writing && !length.is_multiple_of(4096) {
        return status::done(status::INVALID_PARAMETER);
    }
    if io == 0 {
        return status::done(status::ACCESS_VIOLATION);
    }
    let fd = match fd_access(env, handle, if writing { 2 } else { 1 }) {
        Ok(fd) => fd,
        Err(error) => return status::finish(Err(error)),
    };
    let _hold = if writing {
        if let Some(outcome) =
            super::network::guest::before_change(env, fd.fd, args, |env, args| {
                write_gather(env, args)
            })
        {
            return outcome;
        }
        None
    } else {
        use super::network::guest::before_read;
        match before_read(env, &fd, offset, length, args, |env, args| {
            read_scatter(env, args)
        }) {
            Ok(hold) => hold,
            Err(outcome) => return outcome,
        }
    };
    let result = (|| {
        if fd.kind != FD_TYPE_FILE || fd.options & FILE_SYNCHRONOUS_IO != 0 || fd.options & 8 == 0 {
            if event != 0 {
                event_op(env, event, 2)?;
            }
            return Ok(status::INVALID_PARAMETER);
        }
        let position = if offset == 0 {
            None
        } else {
            Some(read_i64(env, offset)?)
        }
        .filter(|off| *off != FILE_USE_FILE_POINTER_POSITION);
        let mut remaining = length;
        let mut pos = 0;
        let mut total = 0;
        let mut segment = segments;
        let mut code = 0;
        while remaining != 0 {
            let address = crate::object::read_i64(env, segment)? as u64;
            let address = if env.is_64() {
                address
            } else {
                address & 0xffff_ffff
            } + u64::from(pos);
            let count = if writing {
                4096 - pos
            } else {
                remaining.wrapping_sub(pos).min(4096 - pos)
            };
            if !writing && !env.accessible(address, count, Prot::WRITE) {
                code = status::ACCESS_VIOLATION;
                break;
            }
            let mut fallback = None;
            let bytes = if writing {
                let bytes = fallback.insert(vec![0; count as usize]);
                if env.load(address, bytes).is_err() {
                    code = 0xc000_00e8; // STATUS_INVALID_USER_BUFFER
                    break;
                }
                bytes.as_mut_slice()
            } else {
                match env.writable_bytes(address, count as usize) {
                    Some(bytes) => bytes,
                    None => fallback.insert(vec![0; count as usize]).as_mut_slice(),
                }
            };
            // SAFETY: a live regular file and a buffer of count bytes.
            let result = unsafe {
                match (writing, position) {
                    (true, Some(off)) => libc::pwrite(
                        fd.fd,
                        bytes.as_ptr().cast(),
                        bytes.len(),
                        off + i64::from(total),
                    ),
                    (true, None) if fd.file.is_some() => libc::pwrite(
                        fd.fd,
                        bytes.as_ptr().cast(),
                        bytes.len(),
                        fd.file.as_ref().unwrap().position.get(),
                    ),
                    (true, None) => libc::write(fd.fd, bytes.as_ptr().cast(), bytes.len()),
                    (false, Some(off)) => libc::pread(
                        fd.fd,
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                        off + i64::from(total),
                    ),
                    (false, None) if fd.file.is_some() => libc::pread(
                        fd.fd,
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                        fd.file.as_ref().unwrap().position.get(),
                    ),
                    (false, None) => libc::read(fd.fd, bytes.as_mut_ptr().cast(), bytes.len()),
                }
            };
            if result < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                code = write_error();
                break;
            }
            if result == 0 {
                if writing {
                    code = 0xc000_007f;
                }
                break;
            }
            let result = result as u32;
            if !writing && let Some(bytes) = fallback {
                write_bytes(env, address, &bytes[..result as usize])?;
            }
            if position.is_none()
                && let Some(file) = &fd.file
            {
                file.position.set(file.position.get() + i64::from(result));
            }
            total += result;
            remaining = remaining.wrapping_sub(result);
            pos += result;
            if pos == 4096 {
                pos = 0;
                segment += 8;
            }
        }
        if !writing && total == 0 {
            code = END_OF_FILE;
        }
        let wrote_regular = writing && total > 0 && fd.kind == FD_TYPE_FILE;
        drop(fd);
        if wrote_regular {
            crate::journal::on_write(env, handle);
        }
        if !writing || code == 0 {
            set_iosb(env, io, code, total)?;
            if event != 0 {
                event_op(env, event, 1)?;
            }
            if apc != 0 {
                crate::sync::queue_user_apc(env, u32::MAX - 1, apc, [context, io, 0])?;
            } else if context != 0 {
                add_completion(env, handle, context, code, total, !writing)?;
            }
        } else if event != 0 {
            event_op(env, event, 2)?;
        }
        Ok(if writing { code } else { PENDING })
    })();
    match result {
        Ok(code) => status::done(code),
        Err(error) => status::finish(Err(error)),
    }
}

#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
mod tests {
    use super::*;
    use crate::protocol::{GetFileInfoRequest, Request};
    use adv_cpu::{
        Cpu,
        backend::{GuestExt, Prot},
    };
    use adv_machine::{Clock, Machine, Outcome, layout::PARK_ADDR};

    // spec: NT-FILE-1
    #[test]
    fn cached_read_access_skips_get_file_info_and_invalidates_on_close() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "file::io::tests::cached_read_access_subprocess",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn subprocess fixture");
        assert!(
            output.status.success(),
            "subprocess failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    #[ignore = "subprocess fixture: one Wine server per process"]
    fn cached_read_access_subprocess() {
        let root = std::env::temp_dir().join(format!("adv-nt-read-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = root.join("install");
        let nls = install.join("share/wine/nls");
        std::fs::create_dir_all(&nls).unwrap();
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        std::fs::copy(
            manifest.join("../../vendor/wine/nls/l_intl.nls"),
            nls.join("l_intl.nls"),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        let file_path = root.join("sample.bin");
        std::fs::write(&file_path, b"hello cached access!").unwrap();

        struct Runtime(adv_wineserver::Server);
        struct Time;
        impl adv_wineserver::Clock for Time {
            fn monotonic(&self) -> u64 {
                0
            }
            fn unix(&self) -> u64 {
                0
            }
        }
        impl server::Progress for Runtime {
            fn run_server(&mut self, _: server::Time) {
                self.0.step(&Time);
            }
        }

        let srv = adv_wineserver::Server::start(
            &adv_wineserver::Config {
                prefix: root.clone(),
                server_dir: root.join("server"),
                install,
                debug: 0,
            },
            &Time,
        )
        .unwrap();
        let socket = srv.socket_dir().unwrap();
        let mut runtime = Runtime(srv);
        let (connection, first) =
            server::Connection::connect(&socket, &mut runtime, server::Time::default()).unwrap();
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let main = machine.spawn("io", PARK_ADDR, &[], 0x10000).unwrap();
        let scratch = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 0x2000, Prot::RW)
            .unwrap();
        machine.ext.insert(Files {
            dosdevices: root.join("dosdevices"),
        });
        let link = server::Link::new(
            connection,
            Box::new(runtime),
            server::Time::default(),
            main,
            first.tid,
            &mut machine.sys,
        );
        machine.sys.stats.enabled = true;
        machine.ext.insert(link);

        let nt_path: Vec<u16> = format!(
            r"\??\unix{}",
            file_path.to_string_lossy().replace('/', "\\")
        )
        .encode_utf16()
        .collect();

        machine
            .visit_context(Some(main), |env| {
                server::set_time(env);
                // Open with FILE_READ_DATA (0x1) | SYNCHRONIZE (0x100000), synchronous I/O (0x20).
                let h_read = open_path(env, nt_path.clone(), 0x0010_0001, 7, 0x20).unwrap();
                let io_addr = u64::from(scratch);
                let buf_addr = io_addr + 0x100;

                // First read populates cached fd + access; MUST NOT send GetFileInfoRequest.
                assert!(matches!(
                    read(env, &[h_read.into(), 0, 0, 0, io_addr, buf_addr, 5, 0, 0]),
                    Outcome::Return(0)
                ));
                let mut out = [0u8; 5];
                env.load(buf_addr, &mut out).unwrap();
                assert_eq!(&out, b"hello");
                assert!(
                    !env.ext
                        .get::<server::Link>()
                        .requests
                        .contains_key(&GetFileInfoRequest::NUMBER),
                    "NtReadFile must not send GetFileInfoRequest"
                );

                // Second read uses cached fd + access: zero server requests at all!
                let requests_before: u64 = env
                    .ext
                    .get::<server::Link>()
                    .requests
                    .values()
                    .map(|t| t.calls)
                    .sum();
                assert!(matches!(
                    read(env, &[h_read.into(), 0, 0, 0, io_addr, buf_addr, 7, 0, 0]),
                    Outcome::Return(0)
                ));
                let mut out2 = [0u8; 7];
                env.load(buf_addr, &mut out2).unwrap();
                assert_eq!(&out2, b" cached");
                let requests_after: u64 = env
                    .ext
                    .get::<server::Link>()
                    .requests
                    .values()
                    .map(|t| t.calls)
                    .sum();
                assert_eq!(
                    requests_after, requests_before,
                    "cached NtReadFile should make zero wineserver requests"
                );

                // Close handle -> invalidates cached fd + access.
                server::close(env, h_read).unwrap();

                // Reopen write-only (FILE_WRITE_DATA = 0x2, no FILE_READ_DATA) which may reuse handle slot.
                let h_write = open_path(env, nt_path.clone(), 0x0010_0002, 7, 0x20).unwrap();
                // NtReadFile on write-only handle MUST fail with STATUS_ACCESS_DENIED (0xc000_0022).
                assert!(matches!(
                    read(env, &[h_write.into(), 0, 0, 0, io_addr, buf_addr, 4, 0, 0]),
                    Outcome::Return(0xc000_0022)
                ));
                // NtWriteFile fast path (shared_bytes) writes cleanly without allocating fallback.
                env.store(buf_addr, b"WXYZ").unwrap();
                assert!(matches!(
                    write(env, &[h_write.into(), 0, 0, 0, io_addr, buf_addr, 4, 0, 0]),
                    Outcome::Return(0)
                ));
                assert_eq!(env.cpu.read_u32(scratch + 4).unwrap(), 4);
                server::close(env, h_write).unwrap();
            })
            .unwrap();

        assert_eq!(&std::fs::read(&file_path).unwrap()[..4], b"WXYZ");
        let _ = std::fs::remove_dir_all(&root);
    }
}
