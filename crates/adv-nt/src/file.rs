//! File system calls, after Wine's `unix/file.c`: the platform finds the
//! host file and the server opens it and holds the handle.

pub mod bundled;
pub(crate) mod information;
mod io;
pub mod network;
pub(crate) mod nsi;
mod probes;
mod recent;
mod socket;
pub(crate) mod state;
pub mod volume;

pub use information::{FILE_ATTRIBUTE_TAG_INFORMATION, FILE_NETWORK_OPEN_INFORMATION, query, set};
pub use io::{
    cancel, cancel_ex, cancel_sync, complete_async, create_mailslot, create_named_pipe,
    device_control, flush, flush_ex, lock, notify_change, read, read_scatter, sync_descriptor,
    unlock, write_gather,
};
pub(crate) use probes::{invalidate_request, invalidate_syscall, revision as probe_revision};
pub use recent::{ReadSource, RecentReads};

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use adv_machine::{Env, Outcome};

use crate::object::{Attributes, write_bytes, write_u32};
use crate::path::{self, Lookup};
use crate::protocol::{CreateFileRequest, OpenFileObjectRequest};
use crate::server;
use crate::status::{self, Error};

const FILE_OPEN: u32 = 1;
const FILE_OVERWRITE: u32 = 4;
const FILE_OPEN_BY_FILE_ID: u32 = 0x2000;

/// IO_STATUS_BLOCK.Information after a create.
const FILE_SUPERSEDED: u32 = 0;
const FILE_OPENED: u32 = 1;
const FILE_CREATED: u32 = 2;
const FILE_OVERWRITTEN: u32 = 3;

/// The host side of the process's drives.
pub struct Files {
    /// `<prefix>/dosdevices`, where each drive is a link.
    pub dosdevices: PathBuf,
}

const FILE_SYNCHRONOUS_IO: u32 = 0x30;
const FD_TYPE_FILE: i32 = 1;
pub const FILE_USE_FILE_POINTER_POSITION: i64 = -2;
pub const FILE_WRITE_TO_END_OF_FILE: i64 = -1;

/// NtWriteFile(handle, event, apc, apc_context, *io, *buffer, length,
/// *offset, *key), synchronous writes only.
pub fn write(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[
        handle,
        event,
        apc,
        apc_context,
        io,
        buffer,
        length,
        offset,
        _key,
    ] = args
    else {
        unreachable!()
    };
    let fd = match server::handle_fd(env, handle) {
        Ok(fd) => fd,
        Err(Error::Status(status::BAD_DEVICE_TYPE)) => return io::server_write(env, args),
        Err(error) => return status::finish(Err(error)),
    };
    if volume::mounts(env).info(fd.fd).is_some() {
        return Outcome::Return(volume::WRITE_PROTECTED);
    }
    if let Some(outcome) = network::guest::before_change(env, fd.fd, args, write) {
        return outcome;
    }
    let result = (|| {
        let asynchronous = fd.options & FILE_SYNCHRONOUS_IO == 0;
        let mut position = None;
        if fd.kind == FD_TYPE_FILE && offset != 0 {
            let mut bytes = [0; 8];
            env.cpu
                .read(offset, &mut bytes)
                .map_err(|_| status::ACCESS_VIOLATION)?;
            let off = i64::from_le_bytes(bytes);
            if off != FILE_USE_FILE_POINTER_POSITION {
                position = Some(off);
            }
        }
        if asynchronous && fd.kind == FD_TYPE_FILE && position.is_none() {
            if event != 0 {
                io::event_op(env, event, 2)?;
            }
            return Err(status::INVALID_PARAMETER.into());
        }
        let mut fallback = None;
        let bytes = match env.cpu.shared_bytes(buffer, length as usize) {
            Some(bytes) => bytes,
            None => {
                let scratch = fallback.insert(vec![0; length as usize]);
                env.cpu
                    .read(buffer, scratch)
                    .map_err(|_| status::ACCESS_VIOLATION)?;
                scratch.as_slice()
            }
        };
        let mut file_id = None;
        let result = (|| {
            if position == Some(FILE_WRITE_TO_END_OF_FILE) {
                // SAFETY: a zeroed stat is a valid buffer for fstat to fill.
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: a descriptor the server gave the process and a valid buffer.
                if unsafe { libc::fstat(fd.fd, &mut stat) } != 0 {
                    return Err(write_error());
                }
                file_id = Some((stat.st_dev as u64, stat.st_ino as u64));
                position = Some(stat.st_size);
            }
            loop {
                // SAFETY: the descriptor is valid for this call, and bytes holds length bytes.
                let count = unsafe {
                    match position {
                        Some(off) => libc::pwrite(fd.fd, bytes.as_ptr().cast(), bytes.len(), off),
                        None if fd.file.is_some() => libc::pwrite(
                            fd.fd,
                            bytes.as_ptr().cast(),
                            bytes.len(),
                            fd.file.as_ref().unwrap().position.get(),
                        ),
                        None => libc::write(fd.fd, bytes.as_ptr().cast(), bytes.len()),
                    }
                };
                if count >= 0 {
                    if let Some(file) = &fd.file {
                        if !asynchronous {
                            file.position.set(
                                position.unwrap_or_else(|| file.position.get()) + count as i64,
                            );
                        }
                    } else if let Some(off) = position
                        && !asynchronous
                    {
                        // SAFETY: the same regular file; Wine advances its synchronous position.
                        unsafe { libc::lseek(fd.fd, off + count as i64, libc::SEEK_SET) };
                    }
                    return Ok(count as u32);
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return Err(write_error());
                }
            }
        })();
        let regular_file = fd.kind == FD_TYPE_FILE;
        if regular_file && result.is_ok() {
            let id = file_id.or_else(|| crate::journal::fd_file_id(fd.fd));
            if let Some((dev, ino)) = id {
                probes::invalidate_file(dev, ino);
            } else {
                probes::invalidate_all();
            }
        }
        drop(fd);
        write_u32(
            env,
            io,
            result.as_ref().err().copied().unwrap_or(status::SUCCESS),
        )?;
        write_u32(env, io + 4, result.as_ref().copied().unwrap_or(0))?;
        let status = result.as_ref().err().copied().unwrap_or(status::SUCCESS);
        let count = result?;
        if regular_file && count > 0 {
            crate::journal::on_write(env, handle);
        }
        if event != 0 {
            io::event_op(env, event, 1)?;
        }
        if apc != 0 {
            let outcome = crate::sync::queue_apc(env, &[u32::MAX - 1, apc, apc_context, io, 0]);
            if let Outcome::Return(code) = outcome {
                status::check(code)?;
            } else {
                return Err(Error::Unsupported("queuing file write APC".into()));
            }
        }
        if apc == 0 && apc_context != 0 && asynchronous {
            io::add_completion(env, handle, apc_context, status, count, true)?;
        }
        Ok(if asynchronous { 0x103 } else { status })
    })();
    match result {
        Ok(status) => Outcome::Return(status),
        Err(error) => status::finish(Err(error)),
    }
}

fn write_error() -> status::Status {
    host_file_error(&std::io::Error::last_os_error())
}

/// Wine's errno_to_status for host file operations.
pub fn host_file_error(error: &std::io::Error) -> status::Status {
    match error.raw_os_error() {
        Some(libc::EAGAIN) => 0xc000_0043, // STATUS_SHARING_VIOLATION
        Some(libc::EBADF) => status::INVALID_HANDLE,
        Some(libc::EBUSY) => 0x8000_0011,  // STATUS_DEVICE_BUSY
        Some(libc::ENOSPC) => 0xc000_007f, // STATUS_DISK_FULL
        Some(libc::EPERM | libc::EROFS | libc::EACCES) => 0xc000_0022, // STATUS_ACCESS_DENIED
        Some(libc::ENOTDIR) => status::OBJECT_PATH_NOT_FOUND,
        Some(libc::ENOENT) => status::OBJECT_NAME_NOT_FOUND,
        Some(libc::EMFILE | libc::ENFILE) => 0xc000_011f, // STATUS_TOO_MANY_OPENED_FILES
        Some(libc::ENOTEMPTY) => 0xc000_0101,             // STATUS_DIRECTORY_NOT_EMPTY
        Some(libc::ELOOP) => 0xc000_0280,                 // STATUS_REPARSE_POINT_NOT_RESOLVED
        Some(libc::EISDIR) => 0xc000_0010,                // STATUS_INVALID_DEVICE_REQUEST
        Some(libc::EINVAL) => status::INVALID_PARAMETER,
        Some(libc::EPIPE | libc::ECONNRESET) => 0xc000_00b0, // STATUS_PIPE_DISCONNECTED
        Some(libc::EIO) => 0xc000_00a3,                      // STATUS_DEVICE_NOT_READY
        Some(libc::ENXIO) => 0xc000_000e,                    // STATUS_NO_SUCH_DEVICE
        Some(libc::ENOTTY | libc::EOPNOTSUPP) => 0xc000_00bb, // STATUS_NOT_SUPPORTED
        Some(libc::EFAULT) => status::ACCESS_VIOLATION,
        Some(libc::ESPIPE) => 0xc000_00af, // STATUS_ILLEGAL_FUNCTION
        Some(libc::ETIME) => 0xc000_00b5,  // STATUS_IO_TIMEOUT
        _ => 0xc000_0001,                  // STATUS_UNSUCCESSFUL
    }
}

/// NtCreateFile(*handle, access, *attributes, *io, *allocation_size,
/// file_attributes, sharing, disposition, options, ea_buffer, ea_length)
pub fn create(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[
        handle,
        access,
        attributes,
        io,
        _,
        file_attributes,
        sharing,
        disposition,
        options,
        _,
        _,
    ] = args
    else {
        unreachable!()
    };
    let open = Open {
        handle,
        access,
        attributes,
        io,
        file_attributes,
        sharing,
        disposition,
        options,
    };
    status::finish(open.run(env))
}

/// NtOpenFile(*handle, access, *attributes, *io, sharing, options)
pub fn open(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[handle, access, attributes, io, sharing, options] = args else {
        unreachable!()
    };
    let open = Open {
        handle,
        access,
        attributes,
        io,
        file_attributes: 0,
        sharing,
        disposition: FILE_OPEN,
        options,
    };
    status::finish(open.run(env))
}

/// Opens an existing file by NT name for the platform itself.
pub fn open_path(
    env: &mut Env<'_>,
    name: Vec<u16>,
    access: u32,
    sharing: u32,
    options: u32,
) -> Result<u32, Error> {
    let attributes = Attributes {
        security: Vec::new(),
        root: 0,
        attributes: OBJ_CASE_INSENSITIVE,
        name: Some(name),
    };
    let host = match lookup_name(env, attributes.name.as_deref().unwrap_or_default())? {
        Lookup::Found(host) => host,
        Lookup::Missing(_) => return Err(status::OBJECT_NAME_NOT_FOUND.into()),
        Lookup::Device => return Err(Error::Unsupported("opening a device".into())),
    };
    if volume::mounts(env).read_only(&host) && access & 0x5001_0156 != 0 {
        return Err(volume::WRITE_PROTECTED.into());
    }
    let mut request = CreateFileRequest {
        access,
        sharing,
        create: FILE_OPEN as i32,
        options,
        ..Default::default()
    };
    let objattr = attributes.wire();
    if options & 0x1000 != 0 {
        path::invalidate(&host);
    }
    let reply = create_request(env, &mut request, &objattr, &host)?;
    status::check(reply.header.error)?;
    Ok(reply.handle)
}

const OBJ_CASE_INSENSITIVE: u32 = 0x40;

fn may_modify_file(request: &CreateFileRequest) -> bool {
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const DELETE_ON_CLOSE: u32 = 0x1000;
    // Generic write/all, maximum allowed, delete, file writes and security changes.
    const MUTATING_ACCESS: u32 = 0x5201_0156 | WRITE_DAC | WRITE_OWNER;
    request.create != FILE_OPEN as i32
        || request.access & MUTATING_ACCESS != 0
        || request.options & DELETE_ON_CLOSE != 0
}

// spec: HOST-SES-15
#[test]
fn security_changes_prepare_deferred_files_before_open() {
    let mut request = CreateFileRequest {
        create: FILE_OPEN as i32,
        access: 0x8002_0081, // GENERIC_READ | READ_CONTROL | READ_ATTRIBUTES | READ_DATA
        ..Default::default()
    };
    assert!(!may_modify_file(&request));
    for access in [0x0004_0000, 0x0008_0000, 0x4000_0000, 0x0000_0002] {
        request.access = access;
        assert!(may_modify_file(&request));
    }
}

/// Ordinary reads get the original one server request with no additional stat.
/// A deferred inode rejects read access. Resolve it before retrying, or before
/// any operation that might mutate the file without ever reading it.
fn create_request(
    env: &mut Env<'_>,
    request: &mut CreateFileRequest,
    attributes: &[u8],
    host: &std::path::Path,
) -> Result<crate::protocol::CreateFileReply, Error> {
    let error = |err: std::io::Error| match err.raw_os_error() {
        Some(libc::ENOSPC) => Error::Status(0xc000_007f),
        _ => Error::Unsupported(format!("preparing Wine module: {err}")),
    };
    let check_first = may_modify_file(request) || *bundled::PRIVILEGED;
    if check_first {
        bundled::ensure(host).map_err(error)?;
    }
    let data = [attributes, host.as_os_str().as_bytes()];
    let (reply, _) = server::request(env, request, &data, &mut [])?;
    if !check_first && reply.header.error == 0xc000_0022 && bundled::denied(host).map_err(error)? {
        return server::request(env, request, &data, &mut []).map(|(r, _)| r);
    }
    Ok(reply)
}

struct Open {
    handle: u32,
    access: u32,
    attributes: u32,
    io: u32,
    file_attributes: u32,
    sharing: u32,
    disposition: u32,
    options: u32,
}

impl Open {
    fn run(&self, env: &mut Env<'_>) -> Result<(), Error> {
        write_u32(env, self.handle, 0)?;
        let result = self.open(env);
        // Like Wine, the status block carries the status of every attempt.
        let status = match &result {
            Ok(_) => status::SUCCESS,
            Err(Error::Status(status)) => *status,
            Err(Error::Unsupported(_)) => return result.map(drop),
        };
        write_u32(env, self.io, status)?;
        let information = result?;
        write_u32(env, self.io + 4, information)?;
        Ok(())
    }

    /// Opens the file and returns the Information value.
    fn open(&self, env: &mut Env<'_>) -> Result<u32, Error> {
        let mut attributes = Attributes::read(env, self.attributes)?;
        let name = attributes
            .name
            .as_deref()
            .ok_or(status::INVALID_PARAMETER)?;
        if self.options & FILE_OPEN_BY_FILE_ID != 0 {
            return Err(Error::Unsupported("opening a file by its id".into()));
        }
        let read_only = self.disposition == FILE_OPEN
            && self.access & 0x5001_0156 == 0
            && self.options & 0x1000 == 0;
        let lookup = if read_only && attributes.root == 0 {
            volume::mounts(env).read_path(name, || lookup_name(env, name))?
        } else {
            lookup_attributes(env, &attributes)?
        };
        if let Lookup::Found(host) | Lookup::Missing(host) = &lookup
            && !read_only
            && volume::mounts(env).read_only(host)
        {
            return Err(volume::WRITE_PROTECTED.into());
        }
        let (host, created) = match lookup {
            Lookup::Found(host) => (host, false),
            Lookup::Missing(_) if matches!(self.disposition, FILE_OPEN | FILE_OVERWRITE) => {
                return Err(status::OBJECT_NAME_NOT_FOUND.into());
            }
            Lookup::Missing(host) => (host, true),
            Lookup::Device => {
                if attributes.root == 0
                    && let Some(device) = nsi::attach(env, name)?
                {
                    attributes.name = Some(device);
                }
                let mut request = OpenFileObjectRequest {
                    access: self.access,
                    attributes: attributes.attributes,
                    rootdir: attributes.root,
                    sharing: self.sharing,
                    options: self.options,
                    ..Default::default()
                };
                let (reply, _) =
                    server::request(env, &mut request, &[&attributes.name_bytes()], &mut [])?;
                status::check(reply.header.error)?;
                nsi::serve(env)?;
                write_u32(env, self.handle, reply.handle)?;
                return Ok(FILE_OPENED);
            }
        };

        let mut request = CreateFileRequest {
            access: self.access,
            sharing: self.sharing,
            create: self.disposition as i32,
            options: self.options,
            attrs: self.file_attributes,
            ..Default::default()
        };
        let attributes = if attributes.root != 0 {
            Attributes {
                security: attributes.security,
                root: 0,
                attributes: attributes.attributes,
                name: Some(nt_name(env, &host).encode_utf16().collect()),
            }
        } else {
            attributes
        };
        let objattr = attributes.wire();
        if created || self.options & 0x1000 != 0 || matches!(self.disposition, 0 | 2 | 4 | 5) {
            path::invalidate(&host);
            probes::invalidate_all();
        }
        let mounts = volume::mounts(env);
        let cut = matches!(self.disposition, 0 | 4 | 5);
        let network = if cut || self.options & 0x1000 != 0 {
            network::guest::before_replace(&mounts, &host)?
        } else {
            None
        };
        let reply = create_request(env, &mut request, &objattr, &host)?;
        status::check(reply.header.error)?;
        if cut && let Some(file) = network {
            network::guest::cut(&mounts, &file)?;
        }
        write_u32(env, self.handle, reply.handle)?;
        let information = match self.disposition {
            _ if created => FILE_CREATED,
            0 => FILE_SUPERSEDED,
            2 => FILE_CREATED,
            4 | 5 => FILE_OVERWRITTEN,
            _ => FILE_OPENED,
        };
        if crate::journal::active(env) && !volume::mounts(env).read_only(&host) {
            crate::journal::on_open(
                env,
                reply.handle,
                &host,
                information,
                self.access,
                self.options,
            );
        }
        Ok(information)
    }
}

const FILE_FS_VOLUME_INFORMATION: u32 = 1;
pub const FILE_FS_DEVICE_INFORMATION: u32 = 4;
pub const FILE_FS_ATTRIBUTE_INFORMATION: u32 = 5;
pub const FILE_CASE_PRESERVED_NAMES: u32 = 0x02;
const FILE_PERSISTENT_ACLS: u32 = 0x08;
/// Every volume's serial number, fixed as the machine's identity is.
const VOLUME_SERIAL: u32 = 0x4854_4f44;
pub const FILE_DEVICE_DISK_FILE_SYSTEM: u32 = 0x08;
const FILE_DEVICE_NAMED_PIPE: u32 = 0x11;
const FILE_DEVICE_NULL: u32 = 0x15;
const FILE_DEVICE_UNKNOWN: u32 = 0x22;

/// Encode the two ULONG fields of FILE_FS_DEVICE_INFORMATION.
pub fn volume_device_information(device: u32, characteristics: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&device.to_le_bytes());
    bytes[4..].copy_from_slice(&characteristics.to_le_bytes());
    bytes
}

/// Encode FILE_FS_ATTRIBUTE_INFORMATION and its counted UTF-16LE name.
pub fn volume_attribute_information(flags: u32, max_component: u32, name: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + name.len());
    for word in [flags, max_component, name.len() as u32] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(name);
    bytes
}

/// NtQueryVolumeInformationFile(handle, *io, *buffer, length, class)
pub fn query_volume(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[handle, io, buffer, length, class] = args else {
        unreachable!()
    };
    status::finish(query_volume_in(env, handle, io, buffer, length, class))
}

fn query_volume_in(
    env: &mut Env<'_>,
    handle: u32,
    io: u32,
    buffer: u32,
    length: u32,
    class: u32,
) -> Result<(), Error> {
    let mounts = volume::mounts(env);
    if mounts.has_discs() {
        let fd = server::handle_fd(env, handle)?;
        if let Some(info) = mounts.info(fd.fd) {
            let (bytes, result) = volume::information(&info, class, length)?;
            write_bytes(env, buffer, &bytes)?;
            write_u32(env, io, result)?;
            write_u32(env, io + 4, bytes.len() as u32)?;
            return status::check(result);
        }
    }
    let bytes = match class {
        // A session has no mount manager, so every drive is the volume one
        // reports for a directory: NTFS, without a label.
        FILE_FS_VOLUME_INFORMATION => {
            if length < 24 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            server::handle_fd(env, handle)?;
            let mut bytes = [0u8; 18];
            bytes[8..12].copy_from_slice(&VOLUME_SERIAL.to_le_bytes());
            bytes.to_vec()
        }
        FILE_FS_ATTRIBUTE_INFORMATION => {
            if length < 16 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            server::handle_fd(env, handle)?;
            let name: Vec<u8> = "NTFS".encode_utf16().flat_map(u16::to_le_bytes).collect();
            let name = &name[..name.len().min(length as usize - 12)];
            volume_attribute_information(
                FILE_CASE_PRESERVED_NAMES | FILE_PERSISTENT_ACLS,
                255,
                name,
            )
        }
        3 | 7 => {
            let size = if class == 3 { 24 } else { 32 };
            if length < size {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            server::handle_fd(env, handle)?;
            // The virtual disk profile is independent of host storage: 64 GiB
            // available out of 256 GiB, with 4 KiB allocation units.
            let total = (256u64 << 30) / 4096;
            let available = (64u64 << 30) / 4096;
            let mut bytes = vec![0; size as usize];
            bytes[..8].copy_from_slice(&total.to_le_bytes());
            bytes[8..16].copy_from_slice(&available.to_le_bytes());
            if class == 7 {
                bytes[16..24].copy_from_slice(&available.to_le_bytes());
            }
            let end = bytes.len();
            bytes[end - 8..end - 4].copy_from_slice(&8u32.to_le_bytes());
            bytes[end - 4..].copy_from_slice(&512u32.to_le_bytes());
            bytes
        }
        FILE_FS_DEVICE_INFORMATION => {
            if length < 8 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let fd = server::handle_fd(env, handle)?;
            let device = device_type(fd.fd);
            drop(fd);
            // No removable or read-only media.
            volume_device_information(device, 0).to_vec()
        }
        _ => {
            return Err(Error::Unsupported(format!(
                "volume information class {class}"
            )));
        }
    };
    write_bytes(env, buffer, &bytes)?;
    write_u32(env, io, status::SUCCESS)?;
    write_u32(env, io + 4, bytes.len() as u32)?;
    Ok(())
}

/// The NT device type of a host descriptor, as Wine's `get_device_info`
/// decides it on macOS.
fn device_type(fd: std::os::fd::RawFd) -> u32 {
    // SAFETY: a zeroed stat is a valid buffer for fstat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a descriptor the server gave the process, and a valid buffer.
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return FILE_DEVICE_UNKNOWN;
    }
    match stat.st_mode & libc::S_IFMT {
        // /dev/null is character device 3, 2.
        libc::S_IFCHR if stat.st_rdev == libc::makedev(3, 2) => FILE_DEVICE_NULL,
        libc::S_IFCHR => FILE_DEVICE_UNKNOWN,
        libc::S_IFIFO | libc::S_IFSOCK => FILE_DEVICE_NAMED_PIPE,
        _ => FILE_DEVICE_DISK_FILE_SYSTEM,
    }
}

const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Seconds from 1601, where NT time starts, to 1970.
const SECONDS_1601_TO_1970: i64 = 11_644_473_600;

/// NtQueryAttributesFile(*attributes, *info): FILE_BASIC_INFORMATION of a
/// named file, as Wine's `get_file_info`.
pub fn query_attributes(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[attributes, info] = args else {
        unreachable!()
    };
    status::finish((|| {
        let (host, link, metadata) = named_file(env, attributes)?;
        let bytes = volume::mounts(env).metadata(&metadata).map_or_else(
            || basic_information(&host, &link, &metadata),
            |entry| entry.basic(),
        );
        write_bytes(env, info, &bytes)?;
        Ok(())
    })())
}

/// NtQueryFullAttributesFile(*attributes, *info):
/// FILE_NETWORK_OPEN_INFORMATION, the times, sizes and attributes.
pub fn query_full_attributes(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[attributes, info] = args else {
        unreachable!()
    };
    status::finish((|| {
        use std::os::unix::fs::MetadataExt;
        let (host, link, metadata) = named_file(env, attributes)?;
        let basic = volume::mounts(env).metadata(&metadata).map_or_else(
            || basic_information(&host, &link, &metadata),
            |entry| entry.basic(),
        );
        let (allocated, size) = volume::mounts(env).metadata(&metadata).map_or_else(
            || (bundled::allocated(&metadata), metadata.size()),
            |entry| (entry.allocated, entry.size),
        );
        let bytes = network_open_information(&basic, allocated, size);
        write_bytes(env, info, &bytes)?;
        Ok(())
    })())
}

/// Encode FILE_NETWORK_OPEN_INFORMATION using existing basic times and
/// attributes alongside the queried allocation size and end-of-file offset.
pub fn network_open_information(basic: &[u8; 40], allocated: u64, size: u64) -> [u8; 56] {
    let mut bytes = [0; 56];
    bytes[..32].copy_from_slice(&basic[..32]);
    bytes[32..40].copy_from_slice(&allocated.to_le_bytes());
    bytes[40..48].copy_from_slice(&size.to_le_bytes());
    bytes[48..52].copy_from_slice(&basic[32..36]);
    bytes
}

/// Encode FILE_ATTRIBUTE_TAG_INFORMATION from the Windows attributes and tag.
fn attribute_tag_information(attributes: u32, reparse_tag: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&attributes.to_le_bytes());
    bytes[4..].copy_from_slice(&reparse_tag.to_le_bytes());
    bytes
}

/// The host file the OBJECT_ATTRIBUTES at `attributes` name, with its own
/// and its target's metadata.
fn named_file(
    env: &mut Env<'_>,
    attributes: u32,
) -> Result<(PathBuf, std::fs::Metadata, std::fs::Metadata), Error> {
    let attributes = Attributes::read(env, attributes)?;
    let Some(name) = &attributes.name else {
        return Err(status::INVALID_PARAMETER.into());
    };
    let key = (attributes.root, attributes.attributes, name.clone());
    if let Some(found) = env.ext.get_or_default::<probes::Probes>().get(&key) {
        return Ok(found?);
    }
    let since = probes::revision();
    let found = probe(env, &attributes, name);
    let cached = match &found {
        Ok(found) => Some(Ok(found.clone())),
        Err(Error::Status(status)) => Some(Err(*status)),
        Err(Error::Unsupported(_)) => None,
    };
    if let Some(cached) = cached {
        env.ext
            .get_or_default::<probes::Probes>()
            .insert(since, key, cached);
    }
    found
}

fn probe(
    env: &mut Env<'_>,
    attributes: &Attributes,
    name: &[u16],
) -> Result<(PathBuf, std::fs::Metadata, std::fs::Metadata), Error> {
    let host = match lookup_attributes(env, attributes)? {
        Lookup::Found(host) => host,
        Lookup::Missing(_) => return Err(status::OBJECT_NAME_NOT_FOUND.into()),
        Lookup::Device => {
            return Err(Error::Unsupported(format!(
                "querying device {}",
                String::from_utf16_lossy(name)
            )));
        }
    };
    let link = std::fs::symlink_metadata(&host).map_err(|_| status::OBJECT_NAME_NOT_FOUND)?;
    let metadata = std::fs::metadata(&host).map_err(|_| status::OBJECT_NAME_NOT_FOUND)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(status::INVALID_INFO_CLASS.into());
    }
    Ok((host, link, metadata))
}

/// Ordinary FILE_BASIC_INFORMATION derived only from an open descriptor's metadata.
/// Path-only attributes and reparse information are deliberately not inferred.
pub fn descriptor_basic_information(metadata: &std::fs::Metadata) -> [u8; 40] {
    use std::os::unix::fs::MetadataExt;
    let ticks = |seconds: i64, nanoseconds: i64| {
        let seconds = i128::from(seconds) + i128::from(SECONDS_1601_TO_1970);
        i64::try_from(seconds * 10_000_000 + i128::from(nanoseconds) / 100).unwrap_or(0)
    };
    let write = ticks(metadata.mtime(), metadata.mtime_nsec());
    let creation = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(write, |since| {
            ticks(since.as_secs() as i64, i64::from(since.subsec_nanos()))
        });
    let times = [
        creation,
        ticks(metadata.atime(), metadata.atime_nsec()),
        write,
        ticks(metadata.ctime(), metadata.ctime_nsec()),
    ];
    let attributes = descriptor_attributes(metadata);
    let mut bytes = [0u8; 40];
    for (index, time) in times.into_iter().enumerate() {
        bytes[8 * index..8 * index + 8].copy_from_slice(&time.to_le_bytes());
    }
    bytes[32..36].copy_from_slice(&attributes.to_le_bytes());
    bytes
}

fn descriptor_attributes(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let mut attributes = if metadata.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_ARCHIVE
    };
    if metadata.permissions().mode() & 0o222 == 0 {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    attributes
}

fn descriptor_data_sizes(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    if metadata.is_dir() {
        // No regular data stream or EOF is reported for a directory.
        (0, 0)
    } else {
        (metadata.blocks().saturating_mul(512), metadata.size())
    }
}

/// FILE_NETWORK_OPEN_INFORMATION for an existing ordinary file or directory.
pub fn descriptor_network_open_information(metadata: &std::fs::Metadata) -> [u8; 56] {
    let (allocated, size) = descriptor_data_sizes(metadata);
    network_open_information(&descriptor_basic_information(metadata), allocated, size)
}

/// FILE_ATTRIBUTE_TAG_INFORMATION for a descriptor known not to be a reparse point.
pub fn descriptor_attribute_tag_information(metadata: &std::fs::Metadata) -> [u8; 8] {
    attribute_tag_information(descriptor_attributes(metadata), 0)
}

/// Ordinary FILE_STANDARD_INFORMATION; no volume-specific storage estimate or
/// pending deletion is inferred from a Unix fd.
pub fn descriptor_standard_information(metadata: &std::fs::Metadata) -> [u8; 24] {
    use std::os::unix::fs::MetadataExt;
    let mut bytes = [0; 24];
    let directory = metadata.is_dir();
    let links = if directory {
        1
    } else {
        metadata.nlink() as u32
    };
    let (allocated, size) = descriptor_data_sizes(metadata);
    bytes[..8].copy_from_slice(&allocated.to_le_bytes());
    bytes[8..16].copy_from_slice(&size.to_le_bytes());
    bytes[16..20].copy_from_slice(&links.to_le_bytes());
    bytes[21] = u8::from(directory);
    bytes
}

pub(crate) fn basic_information(
    host: &std::path::Path,
    link: &std::fs::Metadata,
    metadata: &std::fs::Metadata,
) -> [u8; 40] {
    let mut bytes = descriptor_basic_information(metadata);
    let mut attributes = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
    // A link to a directory is a reparse point.
    if link.file_type().is_symlink() && metadata.is_dir() {
        attributes |= FILE_ATTRIBUTE_REPARSE_POINT;
    }
    if let Some(dos) = information::path_dos_attributes(host) {
        attributes |= dos;
    } else if host
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(b".") && name != "." && name != "..")
    {
        attributes |= FILE_ATTRIBUTE_HIDDEN;
    }
    bytes[32..36].copy_from_slice(&attributes.to_le_bytes());
    bytes
}

const FSCTL_LOCK_VOLUME: u32 = 0x9_0018;
const FSCTL_UNLOCK_VOLUME: u32 = 0x9_001c;
const FSCTL_IS_VOLUME_MOUNTED: u32 = 0x9_0028;
const FSCTL_GET_OBJECT_ID: u32 = 0x9_009c;
const FSCTL_SET_SPARSE: u32 = 0x9_00c4;
/// FILE_OBJECTID_BUFFER: the object id and three more ids.
const OBJECT_ID_BUFFER_SIZE: u32 = 64;

/// NtFsControlFile(handle, event, apc, apc_context, *io, code, *in, in_size,
/// *out, out_size)
pub fn control(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[handle, _, _, _, io, code, _, _, out, out_size] = args else {
        unreachable!()
    };
    if io == 0 {
        return Outcome::Return(status::INVALID_PARAMETER);
    }
    let mounts = volume::mounts(env);
    if code == FSCTL_SET_SPARSE && mounts.has_discs() {
        match server::handle_fd(env, handle) {
            Ok(fd) if mounts.info(fd.fd).is_some() => {
                return Outcome::Return(volume::WRITE_PROTECTED);
            }
            Err(error) => return status::finish(Err(error)),
            _ => {}
        }
    }
    let (status, size) = match code {
        FSCTL_GET_OBJECT_ID if out_size < OBJECT_ID_BUFFER_SIZE => {
            return Outcome::Return(status::BUFFER_TOO_SMALL);
        }
        FSCTL_GET_OBJECT_ID => match object_id(env, handle, out) {
            Ok(()) => (status::SUCCESS, OBJECT_ID_BUFFER_SIZE),
            Err(error) => return status::finish(Err(error)),
        },
        // Wine succeeds without doing anything.
        FSCTL_LOCK_VOLUME | FSCTL_UNLOCK_VOLUME | FSCTL_IS_VOLUME_MOUNTED | FSCTL_SET_SPARSE => {
            (status::SUCCESS, 0)
        }
        _ => return io::server_ioctl(env, args),
    };
    status::finish((|| {
        write_u32(env, io, status)?;
        write_u32(env, io + 4, size)?;
        Ok(())
    })())
}

/// The host device and inode identify the file, as in Wine.
fn object_id(env: &mut Env<'_>, handle: u32, out: u32) -> Result<(), Error> {
    let fd = server::handle_fd(env, handle)?;
    // SAFETY: a zeroed stat is a valid buffer for fstat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a descriptor the server gave the process, and a valid buffer.
    if unsafe { libc::fstat(fd.fd, &mut stat) } != 0 {
        return Err(Error::Unsupported("fstat failed on a server file".into()));
    }
    drop(fd);
    let mut bytes = [0u8; OBJECT_ID_BUFFER_SIZE as usize];
    let device = stat.st_dev.to_le_bytes();
    bytes[..device.len()].copy_from_slice(&device);
    bytes[8..16].copy_from_slice(&stat.st_ino.to_le_bytes());
    Ok(write_bytes(env, out, &bytes)?)
}

/// Reverse host redirects before naming paths through the drive links.
pub(crate) fn nt_name(env: &Env<'_>, host: &std::path::Path) -> String {
    volume::mounts(env).nt_name(&env.ext.get::<Files>().dosdevices, host)
}

/// Resolve DOS device links held by the server when no host drive resolves the name.
pub(crate) fn lookup_name(env: &mut Env<'_>, name: &[u16]) -> Result<Lookup, Error> {
    let mut name = name.to_vec();
    // Wine's object namespace limits symbolic-link recursion to 32 levels.
    for _ in 0..=32 {
        let devices = &env.ext.get::<Files>().dosdevices;
        let result = volume::mounts(env)
            .lookup(devices, &name)
            .unwrap_or_else(|| path::lookup(devices, &name));
        match result {
            Ok(Lookup::Device) | Err(status::OBJECT_PATH_NOT_FOUND) => {}
            Ok(Lookup::Found(host)) => {
                let replacement = volume::mounts(env).replacement(&host);
                return Ok(Lookup::Found(replacement.unwrap_or(host)));
            }
            result => return Ok(result?),
        }
        let text = String::from_utf16(&name).map_err(|_| status::OBJECT_NAME_INVALID)?;
        let Some(rest) = text.strip_prefix(r"\??\") else {
            return Ok(result?);
        };
        let device_len = rest.find('\\').unwrap_or(rest.len()) + 4;
        // A missing component on an existing host drive is a file lookup failure.
        if result.is_err()
            && env
                .ext
                .get::<Files>()
                .dosdevices
                .join(text[4..device_len].to_ascii_lowercase())
                .is_dir()
        {
            return Ok(result?);
        }
        let device: Vec<u8> = text[..device_len]
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut open = crate::protocol::OpenSymlinkRequest {
            access: 1, // SYMBOLIC_LINK_QUERY
            attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let (link, _) = server::request(env, &mut open, &[&device], &mut [])?;
        if link.header.error != status::SUCCESS {
            return Ok(result?);
        }
        let mut query = crate::protocol::QuerySymlinkRequest {
            handle: link.handle,
            ..Default::default()
        };
        let mut target = vec![0; 65534]; // UNICODE_STRING's maximum byte length.
        let queried = server::request(env, &mut query, &[], &mut target);
        server::close(env, link.handle)?;
        let (reply, size) = queried?;
        status::check(reply.header.error)?;
        name = target[..size]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        // A target may already end in the separator supplied by the caller.
        let tail = &text[device_len..];
        let tail = if name.last() == Some(&92) {
            tail.strip_prefix('\\').unwrap_or(tail)
        } else {
            tail
        };
        name.extend(tail.encode_utf16());
    }
    Err(status::INVALID_PARAMETER.into())
}

fn lookup_attributes(env: &mut Env<'_>, attributes: &Attributes) -> Result<Lookup, Error> {
    let name = attributes.name.as_deref().unwrap_or_default();
    if attributes.root == 0 {
        return lookup_name(env, name);
    }
    if name.first() == Some(&(b'\\' as u16)) {
        return Err(status::INVALID_PARAMETER.into());
    }
    path::validate_components(&String::from_utf16_lossy(name), false)?;
    let root = match information::unix_name(env, attributes.root) {
        // Wine resolves relative names on device handles in the server.
        Err(Error::Status(status::OBJECT_TYPE_MISMATCH)) => return Ok(Lookup::Device),
        result => result?,
    };
    let mut full = nt_name(env, &root).encode_utf16().collect::<Vec<_>>();
    if full.last() != Some(&(b'\\' as u16)) {
        full.push(b'\\' as u16);
    }
    full.extend_from_slice(name);
    lookup_name(env, &full)
}

/// Opens NtLoadKey's hive with Wine's read access and sharing mode.
pub(crate) fn open_registry_file(env: &mut Env<'_>, address: u32) -> Result<u32, Error> {
    let mut attributes = Attributes::read(env, address)?;
    let host = match lookup_attributes(env, &attributes)? {
        Lookup::Found(host) => host,
        Lookup::Missing(_) => return Err(status::OBJECT_NAME_NOT_FOUND.into()),
        Lookup::Device => return Err(status::BAD_DEVICE_TYPE.into()),
    };
    if attributes.root != 0 {
        attributes.root = 0;
        attributes.name = Some(nt_name(env, &host).encode_utf16().collect());
    }
    let mut request = CreateFileRequest {
        access: 0x8010_0000, // GENERIC_READ | SYNCHRONIZE
        create: FILE_OPEN as i32,
        ..Default::default()
    };
    let reply = create_request(env, &mut request, &attributes.wire(), &host)?;
    status::check(reply.header.error)?;
    Ok(reply.handle)
}

/// NtDeleteFile(*attributes): open with delete-on-close, then close.
pub fn delete(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let attributes = Attributes::read(env, args[0])?;
        let host = match lookup_attributes(env, &attributes)? {
            Lookup::Found(host) => host,
            Lookup::Missing(_) => return Err(status::OBJECT_NAME_NOT_FOUND.into()),
            Lookup::Device => return Err(status::BAD_DEVICE_TYPE.into()),
        };
        if volume::mounts(env).read_only(&host) {
            return Err(volume::WRITE_PROTECTED.into());
        }
        network::guest::before_replace(&volume::mounts(env), &host)?;
        let mut request = CreateFileRequest {
            access: 0xc001_0000, // GENERIC_READ | GENERIC_WRITE | DELETE
            sharing: 7,
            create: FILE_OPEN as i32,
            options: 0x1000, // FILE_DELETE_ON_CLOSE
            ..Default::default()
        };
        let attributes = Attributes {
            root: 0,
            name: Some(nt_name(env, &host).encode_utf16().collect()),
            ..attributes
        };
        let reply = create_request(env, &mut request, &attributes.wire(), &host)?;
        status::check(reply.header.error)?;
        path::invalidate(&host);
        crate::journal::on_delete_path(env, host);
        server::close(env, reply.handle)
    })())
}

/// Wine's EA query semi-stub validates the handle and clears the buffer.
pub fn query_ea(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let result = (|| {
        server::handle_fd(env, args[0])?;
        if args[2] != 0 && args[3] != 0 {
            write_bytes(env, args[2], &vec![0; args[3] as usize])?;
        }
        Err(0xc000_0052u32.into()) // STATUS_NO_EAS_ON_FILE
    })();
    status::finish(result)
}

/// Wine's NtSetEaFile stub.
pub fn set_ea(_: &mut Env<'_>, _: &[u32]) -> Outcome {
    Outcome::Return(0xc000_0022) // STATUS_ACCESS_DENIED
}

/// Wine's NtSetVolumeInformationFile stub leaves the status block untouched.
pub fn set_volume(_: &mut Env<'_>, _: &[u32]) -> Outcome {
    Outcome::Return(status::SUCCESS)
}

/// Names each drive under `dosdevices` in the server's `\??` directory, as
/// mountmgr does: `GetLogicalDrives` lists drives from these links alone.
pub(crate) fn mount_drives(env: &mut Env<'_>) -> Result<(), Error> {
    if env
        .ext
        .try_get::<volume::Mounts>()
        .is_some_and(volume::Mounts::begin_registration)
    {
        // Permanent DOS links belong to the prior mount namespace, not the server.
        for letter in b'A'..=b'Z' {
            let name: Vec<u8> = format!(r"\??\{}:", letter as char)
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            let mut open = crate::protocol::OpenSymlinkRequest {
                access: 0x10000, // DELETE
                attributes: OBJ_CASE_INSENSITIVE,
                ..Default::default()
            };
            let (link, _) = server::request(env, &mut open, &[&name], &mut [])?;
            if link.header.error == status::OBJECT_NAME_NOT_FOUND {
                continue;
            }
            status::check(link.header.error)?;
            let mut remove = crate::protocol::SetObjectPermanenceRequest {
                handle: link.handle,
                permanent: 0,
                ..Default::default()
            };
            let removed = server::request(env, &mut remove, &[], &mut []);
            server::close(env, link.handle)?;
            status::check(removed?.0.header.error)?;
        }
    }
    let mut drives: Vec<u8> = std::fs::read_dir(&env.ext.get::<Files>().dosdevices)
        .map_err(|_| status::OBJECT_PATH_NOT_FOUND)?
        .filter_map(|entry| match entry.ok()?.file_name().as_bytes() {
            &[letter, b':'] if letter.is_ascii_alphabetic() => Some(letter.to_ascii_uppercase()),
            _ => None,
        })
        .collect();
    drives.sort_unstable();
    for (index, letter) in drives.into_iter().enumerate() {
        let attributes = Attributes {
            root: 0,
            attributes: 0x10 | 0x40 | 0x80, // OBJ_PERMANENT | OBJ_CASE_INSENSITIVE | OBJ_OPENIF
            name: Some(format!(r"\??\{}:", letter as char).encode_utf16().collect()),
            security: Vec::new(),
        };
        let target: Vec<u8> = volume::mounts(env)
            .device_name(letter as char)
            .unwrap_or_else(|| format!(r"\Device\HarddiskVolume{}", index + 1))
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut request = crate::protocol::CreateSymlinkRequest {
            access: 0xf0001, // SYMBOLIC_LINK_ALL_ACCESS
            ..Default::default()
        };
        let (reply, _) =
            server::request(env, &mut request, &[&attributes.wire(), &target], &mut [])?;
        if reply.header.error != status::OBJECT_NAME_EXISTS {
            status::check(reply.header.error)?;
        }
        server::close(env, reply.handle)?;
    }
    Ok(())
}
