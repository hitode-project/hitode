//! File metadata for existing scoped descriptors. Queries neither reopen host
//! paths nor inspect a handle outside the file table created by scoped opens.
use super::{Nt, resource_write, scoped_paths};
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_nt::{
    file::{
        FILE_ATTRIBUTE_TAG_INFORMATION, FILE_CASE_PRESERVED_NAMES, FILE_DEVICE_DISK_FILE_SYSTEM,
        FILE_FS_ATTRIBUTE_INFORMATION, FILE_FS_DEVICE_INFORMATION, FILE_NETWORK_OPEN_INFORMATION,
        descriptor_attribute_tag_information, descriptor_basic_information,
        descriptor_network_open_information, descriptor_standard_information, host_file_error,
        network_open_information, volume_attribute_information, volume_device_information,
    },
    status,
};
use rustix::fs::{StatVfsMountFlags, fstatvfs};
use std::{
    fs::{File, FileTimes, Permissions},
    io::{Seek, SeekFrom},
    os::unix::fs::{MetadataExt, PermissionsExt},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ACCESS_DENIED: u32 = 0xc000_0022;
const DIRECTORY_NOT_EMPTY: u32 = 0xc000_0101;
const BUFFER_OVERFLOW: u32 = 0x8000_0005;

const BASIC: u32 = 4;
const STANDARD: u32 = 5;
const NAME: u32 = 9;
const RENAME: u32 = 10;
const DISPOSITION: u32 = 13;
const POSITION: u32 = 14;
const ALL: u32 = 18;
const END_OF_FILE: u32 = 20;
const DISPOSITION_EXTENDED: u32 = 64;
const FILE_STAT_INFORMATION: u32 = 68;

#[derive(Clone)]
pub(super) struct OpenInformation {
    name: Option<String>,
    desired_access: u32,
    options: u32,
    delete_on_close: bool,
}

impl OpenInformation {
    pub(super) fn new(name: Option<String>, desired_access: u32, options: u32) -> Self {
        Self {
            name,
            desired_access,
            options,
            delete_on_close: false,
        }
    }

    pub(super) fn delete_on_close(&self) -> bool {
        self.delete_on_close
    }

    pub(super) fn mark_delete_on_close(&mut self) {
        self.delete_on_close = true;
    }

    pub(super) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    fn data_access(&self) -> bool {
        // FILE_READ_DATA or FILE_WRITE_DATA, including their generic masks.
        self.desired_access & 0xd000_0003 != 0
    }

    fn read_attributes_access(&self) -> bool {
        // FILE_READ_ATTRIBUTES or a generic right that includes it.
        self.desired_access & 0xb000_0080 != 0
    }

    pub(super) fn read_data_access(&self) -> bool {
        self.desired_access & 0x8000_0001 != 0 // GENERIC_READ or FILE_READ_DATA
    }

    pub(super) fn write_data_access(&self) -> bool {
        self.desired_access & 0x4000_0002 != 0 // GENERIC_WRITE or FILE_WRITE_DATA
    }

    pub(super) fn append_only_access(&self) -> bool {
        self.desired_access & 0x4 != 0 && !self.write_data_access()
    }

    pub(super) fn delete_access(&self) -> bool {
        // DELETE or a generic right that includes it.
        self.desired_access & 0x1001_0000 != 0
    }

    pub(super) fn write_attributes_access(&self) -> bool {
        // FILE_WRITE_ATTRIBUTES or a generic right that includes it.
        self.desired_access & 0x5000_0100 != 0
    }

    pub(super) fn resource_data_mode(&self) -> bool {
        // Do not route code-capable or unknown-access opens here.
        self.desired_access & 0x3200_0020 == 0 && self.buffered_synchronous()
    }

    fn buffered_synchronous(&self) -> bool {
        const NO_INTERMEDIATE_BUFFERING: u32 = 0x08;
        const SYNCHRONOUS_IO_ALERT: u32 = 0x10;
        const SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
        self.options & NO_INTERMEDIATE_BUFFERING == 0
            && matches!(
                self.options & (SYNCHRONOUS_IO_ALERT | SYNCHRONOUS_IO_NONALERT),
                SYNCHRONOUS_IO_ALERT | SYNCHRONOUS_IO_NONALERT
            )
    }
}

pub(super) fn query(nt: &mut Nt, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> u32 {
    finish_query(memory, args, |handle, length, class| {
        let info = nt
            .file_information
            .get(&handle)
            .ok_or(status::INVALID_HANDLE)?;
        let file = nt.files.get_mut(&handle).ok_or(status::INVALID_HANDLE)?;
        if !nt.file_scopes.contains_key(&handle) {
            return Err(ACCESS_DENIED);
        }
        information(file, info, length, class)
    })
}

/// Only the cursor, end-of-file size or name of an existing scoped, buffered
/// synchronous regular file can be changed here. None of these paths opens a
/// host pathname or touches descriptors other than the addressed ones.
pub(super) fn set(nt: &mut Nt, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> u32 {
    let [handle, io, buffer, length, class, ..] = *args;
    let (length, class) = (length as u32, class as u32);
    match class {
        BASIC => set_basic(nt, memory, handle, io, buffer, length),
        POSITION | END_OF_FILE => set_size(nt, memory, handle, io, buffer, length, class),
        RENAME => set_rename(nt, memory, handle, io, buffer, length),
        DISPOSITION | DISPOSITION_EXTENDED => set_disposition(
            nt,
            memory,
            handle,
            io,
            buffer,
            length,
            class == DISPOSITION_EXTENDED,
        ),
        _ => status::NOT_IMPLEMENTED,
    }
}

fn filetime_system_time(ticks: i64) -> Result<Option<SystemTime>, u32> {
    if ticks == 0 || ticks == -1 {
        return Ok(None);
    }
    if ticks < 0 {
        return Err(status::INVALID_PARAMETER);
    }
    const EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    let nanos = (i128::from(ticks) - EPOCH_TICKS)
        .checked_mul(100)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or(status::INVALID_PARAMETER)?;
    let time = if nanos >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_nanos(nanos as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_nanos(nanos.unsigned_abs()))
    };
    time.map(Some).ok_or(status::INVALID_PARAMETER)
}

fn set_basic(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    buffer: u64,
    length: u32,
) -> u32 {
    const SIZE: usize = 40;
    const SUPPORTED_ATTRIBUTES: u32 = 0x1 | 0x20 | 0x80;
    let result = (|| {
        if (length as usize) < SIZE {
            return Err(status::INVALID_PARAMETER_3);
        }
        if io == 0 || buffer == 0 {
            return Err(status::ACCESS_VIOLATION);
        }
        let io_end = io.checked_add(16).ok_or(status::ACCESS_VIOLATION)?;
        let buffer_end = buffer
            .checked_add(SIZE as u64)
            .ok_or(status::ACCESS_VIOLATION)?;
        if buffer < io_end && io < buffer_end {
            return Err(status::INVALID_PARAMETER);
        }
        memory
            .check(io, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let mut raw = [0u8; SIZE];
        memory
            .read(buffer, &mut raw)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let creation = i64::from_le_bytes(raw[0..8].try_into().unwrap());
        let access = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        let write = i64::from_le_bytes(raw[16..24].try_into().unwrap());
        let change = i64::from_le_bytes(raw[24..32].try_into().unwrap());
        let attributes = u32::from_le_bytes(raw[32..36].try_into().unwrap());
        if !matches!(creation, 0 | -1) || !matches!(change, 0 | -1) {
            return Err(status::NOT_IMPLEMENTED);
        }
        if attributes & !SUPPORTED_ATTRIBUTES != 0 {
            return Err(status::NOT_IMPLEMENTED);
        }
        let access_time = filetime_system_time(access)?;
        let write_time = filetime_system_time(write)?;

        let info = nt
            .file_information
            .get(&handle)
            .ok_or(status::INVALID_HANDLE)?;
        if nt.file_scopes.get(&handle) != Some(&scoped_paths::Scope::Prefix) {
            return Err(ACCESS_DENIED);
        }
        if !resource_write::save_data(info) {
            return Err(status::NOT_IMPLEMENTED);
        }
        if !info.write_attributes_access() {
            return Err(ACCESS_DENIED);
        }
        let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
        let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
        if !metadata.is_file() {
            return Err(status::NOT_IMPLEMENTED);
        }

        let mut times = FileTimes::new();
        let mut change_times = false;
        if let Some(time) = access_time {
            times = times.set_accessed(time);
            change_times = true;
        }
        if let Some(time) = write_time {
            times = times.set_modified(time);
            change_times = true;
        }
        let mode = metadata.permissions().mode();
        let next_mode = if attributes & 0x1 != 0 {
            mode & !0o222
        } else {
            mode | 0o200
        };
        if change_times {
            file.set_times(times)
                .map_err(|error| host_file_error(&error))?;
        }
        if next_mode != mode {
            file.set_permissions(Permissions::from_mode(next_mode))
                .map_err(|error| host_file_error(&error))?;
        }
        write_io_status(memory, io, status::SUCCESS, 0)
    })();
    result.map_or_else(|status| status, |()| status::SUCCESS)
}

fn set_size(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    buffer: u64,
    length: u32,
    class: u32,
) -> u32 {
    let result = (|| {
        if length < 8 {
            return Err(status::INVALID_PARAMETER_3);
        }
        if io == 0 || buffer == 0 {
            return Err(status::ACCESS_VIOLATION);
        }
        let io_end = io.checked_add(16).ok_or(status::ACCESS_VIOLATION)?;
        let buffer_end = buffer.checked_add(8).ok_or(status::ACCESS_VIOLATION)?;
        if buffer < io_end && io < buffer_end {
            return Err(status::INVALID_PARAMETER);
        }
        // No pointer validation can be left until after the descriptor moves.
        memory
            .check(io, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let mut bytes = [0; 8];
        memory
            .read(buffer, &mut bytes)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        match class {
            POSITION => set_position(nt, memory, handle, io, bytes),
            END_OF_FILE => set_end_of_file(nt, memory, handle, io, bytes),
            _ => unreachable!(),
        }
    })();
    result.map_or_else(|status| status, |()| status::SUCCESS)
}

fn is_non_system_name(name: &str) -> bool {
    name.strip_prefix('\\')
        .and_then(|rest| rest.split('\\').next())
        .is_some_and(|first| !first.is_empty() && !first.eq_ignore_ascii_case("windows"))
}

fn set_rename(
    nt: &Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    buffer: u64,
    length: u32,
) -> u32 {
    const HEADER: usize = 20;
    let result = (|| {
        if (length as usize) < HEADER {
            return Err(status::INVALID_PARAMETER_3);
        }
        if io == 0 || buffer == 0 {
            return Err(status::ACCESS_VIOLATION);
        }
        let io_end = io.checked_add(16).ok_or(status::ACCESS_VIOLATION)?;
        let buffer_end = buffer
            .checked_add(u64::from(length))
            .ok_or(status::ACCESS_VIOLATION)?;
        if buffer < io_end && io < buffer_end {
            return Err(status::INVALID_PARAMETER);
        }
        memory
            .check(io, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        memory
            .check(buffer, length as usize, Access::Read)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let mut header = [0u8; HEADER];
        memory
            .read(buffer, &mut header)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let flags = u32::from_le_bytes(header[..4].try_into().unwrap());
        let root = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let name_len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
        if name_len == 0 || !name_len.is_multiple_of(2) || name_len > length as usize - HEADER {
            return Err(status::INVALID_PARAMETER);
        }
        let mut raw = vec![0u8; name_len];
        memory
            .read(buffer + HEADER as u64, &mut raw)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        let target = String::from_utf16(&units).map_err(|_| status::OBJECT_NAME_INVALID)?;
        let replace = (flags & 0xff) != 0;

        let info = nt
            .file_information
            .get(&handle)
            .ok_or(status::INVALID_HANDLE)?;
        if nt.file_scopes.get(&handle) != Some(&scoped_paths::Scope::Prefix) {
            return Err(ACCESS_DENIED);
        }
        if !info.delete_access() {
            return Err(ACCESS_DENIED);
        }
        let source_name = info.name().ok_or(status::NOT_IMPLEMENTED)?;
        if !is_non_system_name(source_name) {
            return Err(status::NOT_IMPLEMENTED);
        }
        let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
        let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
        if !metadata.is_file() {
            return Err(status::NOT_IMPLEMENTED);
        }
        let source =
            scoped_paths::rename_source(&nt.prefix, source_name, (metadata.dev(), metadata.ino()))?;
        let destination = if root == 0 {
            scoped_paths::rename_target(&nt.prefix, &nt.dist_windows, &target, replace)?
        } else {
            let root_file = nt.files.get(&root).ok_or(status::INVALID_HANDLE)?;
            let scope = *nt.file_scopes.get(&root).ok_or(status::INVALID_HANDLE)?;
            let parent = nt.file_information.get(&root).and_then(|info| info.name());
            scoped_paths::rename_target_relative(root_file, scope, &target, parent, replace)?
        };
        if destination.scope != scoped_paths::Scope::Prefix {
            return Err(ACCESS_DENIED);
        }
        let destination_name = destination.name.as_deref().ok_or(status::NOT_IMPLEMENTED)?;
        if !is_non_system_name(destination_name) {
            return Err(status::NOT_IMPLEMENTED);
        }
        source.rename_to(destination)?;
        write_io_status(memory, io, status::SUCCESS, 0)
    })();
    result.map_or_else(|status| status, |()| status::SUCCESS)
}

fn set_position(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    bytes: [u8; 8],
) -> Result<(), u32> {
    let offset = u64::try_from(i64::from_le_bytes(bytes)).map_err(|_| status::INVALID_PARAMETER)?;
    let info = nt
        .file_information
        .get(&handle)
        .ok_or(status::INVALID_HANDLE)?;
    let file = nt.files.get_mut(&handle).ok_or(status::INVALID_HANDLE)?;
    if !nt.file_scopes.contains_key(&handle) || !info.data_access() {
        return Err(ACCESS_DENIED);
    }
    if !info.buffered_synchronous()
        || !file
            .metadata()
            .map_err(|_| status::INVALID_HANDLE)?
            .is_file()
    {
        return Err(status::NOT_IMPLEMENTED);
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| status::INVALID_PARAMETER)?;
    write_io_status(memory, io, status::SUCCESS, 0)
}

fn set_disposition(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    buffer: u64,
    length: u32,
    extended: bool,
) -> u32 {
    let size = if extended { 4usize } else { 1 };
    let result = (|| {
        if (length as usize) < size {
            return Err(status::INVALID_PARAMETER_3);
        }
        if io == 0 || buffer == 0 {
            return Err(status::ACCESS_VIOLATION);
        }
        let io_end = io.checked_add(16).ok_or(status::ACCESS_VIOLATION)?;
        let buffer_end = buffer
            .checked_add(size as u64)
            .ok_or(status::ACCESS_VIOLATION)?;
        if buffer < io_end && io < buffer_end {
            return Err(status::INVALID_PARAMETER);
        }
        memory
            .check(io, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let mut raw = [0u8; 4];
        memory
            .read(buffer, &mut raw[..size])
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let delete = if extended {
            let flags = u32::from_le_bytes(raw);
            if flags & !1 != 0 {
                return Err(status::NOT_IMPLEMENTED);
            }
            flags & 1 != 0
        } else {
            raw[0] != 0
        };
        let info = nt
            .file_information
            .get(&handle)
            .ok_or(status::INVALID_HANDLE)?;
        if nt.file_scopes.get(&handle) != Some(&scoped_paths::Scope::Prefix) {
            return Err(ACCESS_DENIED);
        }
        let name = info.name().ok_or(status::NOT_IMPLEMENTED)?.to_owned();
        let non_system = is_non_system_name(&name);
        let delete_access = info.delete_access();
        let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
        let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
        let is_file = metadata.is_file();
        let is_dir = metadata.is_dir();
        if !is_file && !is_dir {
            return Err(status::NOT_IMPLEMENTED);
        }
        if !delete_access {
            return Err(ACCESS_DENIED);
        }
        if is_file && !non_system {
            return Err(status::NOT_IMPLEMENTED);
        }
        if delete {
            let identity = (metadata.dev(), metadata.ino());
            let shared = nt.files.iter().any(|(&other, file)| {
                other != handle
                    && file
                        .metadata()
                        .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == identity)
            });
            if shared {
                return Err(status::NOT_IMPLEMENTED);
            }
            if is_file {
                let _ = scoped_paths::rename_source(&nt.prefix, &name, identity)?;
            } else {
                let entry = scoped_paths::directory_entry(&nt.prefix, &name, identity)?;
                if !entry.is_empty()? {
                    return Err(DIRECTORY_NOT_EMPTY);
                }
            }
            nt.file_information
                .get_mut(&handle)
                .ok_or(status::INVALID_HANDLE)?
                .delete_on_close = true;
        } else {
            nt.file_information
                .get_mut(&handle)
                .ok_or(status::INVALID_HANDLE)?
                .delete_on_close = false;
        }
        write_io_status(memory, io, status::SUCCESS, 0)
    })();
    result.map_or_else(|status| status, |()| status::SUCCESS)
}

fn set_end_of_file(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    handle: u64,
    io: u64,
    bytes: [u8; 8],
) -> Result<(), u32> {
    let size = i64::from_le_bytes(bytes);
    if size < 0 {
        return Err(status::INVALID_PARAMETER);
    }
    let info = nt
        .file_information
        .get(&handle)
        .ok_or(status::INVALID_HANDLE)?;
    if nt.file_scopes.get(&handle) != Some(&scoped_paths::Scope::Prefix) {
        return Err(ACCESS_DENIED);
    }
    if !resource_write::save_data(info) {
        return Err(status::NOT_IMPLEMENTED);
    }
    if info.append_only_access() {
        return Err(status::NOT_IMPLEMENTED);
    }
    if !info.write_data_access() {
        return Err(ACCESS_DENIED);
    }
    let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
    let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
    if !metadata.is_file() || size as u64 > metadata.len() {
        return Err(status::NOT_IMPLEMENTED);
    }
    file.set_len(size as u64)
        .map_err(|error| host_file_error(&error))?;
    write_io_status(memory, io, status::SUCCESS, 0)
}

pub(super) fn query_volume(nt: &Nt, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> u32 {
    finish_query(memory, args, |handle, length, class| {
        let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
        let scope = *nt.file_scopes.get(&handle).ok_or(ACCESS_DENIED)?;
        volume_information(file, scope, length, class)
    })
}

fn volume_information(
    file: &File,
    scope: scoped_paths::Scope,
    length: usize,
    class: u32,
) -> Result<(u32, Vec<u8>), u32> {
    const FILE_READ_ONLY_DEVICE: u32 = 0x0000_0002;
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;

    let minimum = match class {
        FILE_FS_DEVICE_INFORMATION => 8,
        FILE_FS_ATTRIBUTE_INFORMATION => 16,
        // Known volume-information classes are not automatically implemented.
        // In particular host capacity and identity are not virtual volume data.
        1..=14 => return Err(status::NOT_IMPLEMENTED),
        _ => return Err(status::INVALID_INFO_CLASS),
    };
    if length < minimum {
        return Err(status::INFO_LENGTH_MISMATCH);
    }

    let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(status::INVALID_HANDLE);
    }
    // Only use per-descriptor capabilities, not the host's capacity, identity,
    // volume label or mount name. Distribution objects remain read-only even
    // when the underlying disk itself is writable.
    let backing = fstatvfs(file).map_err(|_| status::NOT_SUPPORTED)?;
    let read_only = matches!(
        scope,
        scoped_paths::Scope::Distribution | scoped_paths::Scope::Game
    ) || backing.f_flag.contains(StatVfsMountFlags::RDONLY);
    if class == FILE_FS_DEVICE_INFORMATION {
        let characteristics = if read_only { FILE_READ_ONLY_DEVICE } else { 0 };
        let bytes = volume_device_information(FILE_DEVICE_DISK_FILE_SYSTEM, characteristics);
        return Ok((status::SUCCESS, bytes.to_vec()));
    }

    let flags = FILE_CASE_PRESERVED_NAMES | if read_only { FILE_READ_ONLY_VOLUME } else { 0 };
    // The advertised ceiling agrees with scoped directory enumeration; the
    // backing filesystem can additionally limit encoded byte length.
    let max_component = backing.f_namemax.min(255) as u32;
    if max_component == 0 {
        return Err(status::NOT_SUPPORTED);
    }
    // The name identifies Hitode's projection, not a claimed NTFS volume.
    let name: Vec<u8> = "HITODE".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut bytes = volume_attribute_information(flags, max_component, &name);
    let code = if bytes.len() > length {
        bytes.truncate(length & !1);
        BUFFER_OVERFLOW
    } else {
        status::SUCCESS
    };
    Ok((code, bytes))
}

fn finish_query(
    memory: &mut GuestAddressSpace,
    args: &[u64; 8],
    read: impl FnOnce(u64, usize, u32) -> Result<(u32, Vec<u8>), u32>,
) -> u32 {
    let [handle, io, buffer, length, class, ..] = *args;
    let (length, class) = (length as u32 as usize, class as u32);
    if io == 0 || buffer == 0 || memory.check(io, 16, Access::Write).is_err() {
        return status::ACCESS_VIOLATION;
    }
    let (Some(io_end), Some(buffer_end)) = (io.checked_add(16), buffer.checked_add(length as u64))
    else {
        return status::ACCESS_VIOLATION;
    };
    if buffer < io_end && io < buffer_end {
        return status::INVALID_PARAMETER;
    }
    let (code, bytes) = read(handle, length, class).unwrap_or_else(|status| (status, Vec::new()));

    // A bad data destination cannot leave a successful or partial IO_STATUS_BLOCK.
    if !bytes.is_empty() && memory.write(buffer, &bytes).is_err() {
        return status::ACCESS_VIOLATION;
    }
    write_io_status(memory, io, code, bytes.len()).map_or_else(|status| status, |()| code)
}

pub(super) fn write_io_status(
    memory: &mut GuestAddressSpace,
    address: u64,
    code: u32,
    transferred: usize,
) -> Result<(), u32> {
    let mut iosb = [0u8; 16];
    iosb[..4].copy_from_slice(&code.to_le_bytes());
    iosb[8..].copy_from_slice(&(transferred as u64).to_le_bytes());
    memory
        .write(address, &iosb)
        .map_err(|_| status::ACCESS_VIOLATION)
}

pub(super) fn query_attributes(
    nt: &Nt,
    memory: &mut GuestAddressSpace,
    attributes: u64,
    output: u64,
    full: bool,
) -> u32 {
    let result = (|| {
        let length = if full { 56 } else { 40 };
        // There is no output size argument. Probe the entire fixed record
        // before touching the host filesystem, including any trailing padding.
        if output == 0 {
            return Err(status::ACCESS_VIOLATION);
        }
        memory
            .check(output, length, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let (name, _) = attributes_target(memory, attributes)?;
        let opened = nt.open_guest_path(
            memory,
            attributes,
            &name,
            scoped_paths::OpenSpec::read_only(),
        )?;
        let metadata = opened.file.metadata().map_err(|_| ACCESS_DENIED)?;
        let basic = descriptor_basic_information(&metadata);
        let network;
        let bytes: &[u8] = if full {
            network = network_open_information(
                &basic,
                metadata.blocks().saturating_mul(512),
                metadata.size(),
            );
            &network
        } else {
            &basic
        };
        memory
            .write(output, bytes)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        Ok(status::SUCCESS)
    })();
    result.unwrap_or_else(|status| status)
}

pub(super) fn attributes_target(
    memory: &GuestAddressSpace,
    attributes: u64,
) -> Result<(String, u64), u32> {
    // OBJECT_ATTRIBUTES and UNICODE_STRING both use native Win64 alignment.
    if attributes == 0 {
        return Err(status::ACCESS_VIOLATION);
    }
    let mut object = [0; 48];
    memory
        .read(attributes, &mut object)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    if u32::from_le_bytes(object[..4].try_into().unwrap()) != object.len() as u32 {
        return Err(status::INVALID_PARAMETER);
    }
    let root = u64::from_le_bytes(object[8..16].try_into().unwrap());
    let name = u64::from_le_bytes(object[16..24].try_into().unwrap());
    if name == 0 {
        return Err(status::INVALID_PARAMETER);
    }
    let mut string = [0; 16];
    memory
        .read(name, &mut string)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    let length = u16::from_le_bytes(string[..2].try_into().unwrap());
    let maximum = u16::from_le_bytes(string[2..4].try_into().unwrap());
    if length == 0 || length % 2 != 0 || length > maximum {
        return Err(status::OBJECT_NAME_INVALID);
    }
    let buffer = u64::from_le_bytes(string[8..16].try_into().unwrap());
    if buffer == 0 {
        return Err(status::ACCESS_VIOLATION);
    }
    let mut name = vec![0; length as usize];
    memory
        .read(buffer, &mut name)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    let units: Vec<u16> = name
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    let name = String::from_utf16(&units).map_err(|_| status::OBJECT_NAME_INVALID)?;
    Ok((name, root))
}

fn information(
    file: &mut File,
    info: &OpenInformation,
    length: usize,
    class: u32,
) -> Result<(u32, Vec<u8>), u32> {
    let minimum = match class {
        BASIC => 40,
        STANDARD => 24,
        NAME | POSITION | FILE_ATTRIBUTE_TAG_INFORMATION => 8,
        FILE_NETWORK_OPEN_INFORMATION => 56,
        FILE_STAT_INFORMATION => 72,
        // Requested access and options cannot stand in for the effective
        // access and mode, and this namespace has no virtual file IDs.
        ALL => return Err(status::NOT_IMPLEMENTED),
        _ => return Err(status::INVALID_INFO_CLASS),
    };
    if length < minimum {
        return Err(status::INFO_LENGTH_MISMATCH);
    }
    if matches!(
        class,
        BASIC
            | FILE_NETWORK_OPEN_INFORMATION
            | FILE_ATTRIBUTE_TAG_INFORMATION
            | FILE_STAT_INFORMATION
    ) && !info.read_attributes_access()
    {
        return Err(ACCESS_DENIED);
    }
    let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(status::INVALID_HANDLE);
    }
    let bytes = match class {
        BASIC => descriptor_basic_information(&metadata).to_vec(),
        FILE_STAT_INFORMATION => {
            let basic = descriptor_basic_information(&metadata);
            let standard = descriptor_standard_information(&metadata);
            let mut bytes = vec![0; 72];
            // Use the same file ID as directory queries. Scoped descriptors
            // never follow reparse points, so the tag at offset 60 stays zero.
            bytes[..8].copy_from_slice(&metadata.ino().to_le_bytes());
            bytes[8..40].copy_from_slice(&basic[..32]);
            bytes[40..56].copy_from_slice(&standard[..16]);
            bytes[56..60].copy_from_slice(&basic[32..36]);
            bytes[64..68].copy_from_slice(&standard[16..20]);
            // Report only supported read rights on this handle.
            const FILE_GENERIC_READ: u32 = 0x0012_0089;
            let access = if info.desired_access & 0x9000_0000 != 0 {
                FILE_GENERIC_READ
            } else {
                info.desired_access & FILE_GENERIC_READ
            };
            bytes[68..72].copy_from_slice(&access.to_le_bytes());
            bytes
        }
        FILE_NETWORK_OPEN_INFORMATION => descriptor_network_open_information(&metadata).to_vec(),
        FILE_ATTRIBUTE_TAG_INFORMATION => {
            // The scoped opener admits only ordinary files and directories.
            descriptor_attribute_tag_information(&metadata).to_vec()
        }
        STANDARD => descriptor_standard_information(&metadata).to_vec(),
        POSITION => {
            // The scoped file service has synchronous file cursors, not
            // directory-stream positions or Windows asynchronous I/O modes.
            if metadata.is_dir() {
                return Err(status::NOT_IMPLEMENTED);
            }
            if !info.data_access() {
                return Err(ACCESS_DENIED);
            }
            file.stream_position()
                .map_err(|_| status::INVALID_PARAMETER)?
                .to_le_bytes()
                .to_vec()
        }
        NAME => {
            let name = info.name().ok_or(status::NOT_IMPLEMENTED)?;
            let bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let actual_len = bytes.len().min((length - 4) & !1);
            let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
            out.extend_from_slice(&bytes[..actual_len]);
            let code = if actual_len < bytes.len() {
                BUFFER_OVERFLOW
            } else {
                status::SUCCESS
            };
            return Ok((code, out));
        }
        _ => unreachable!(),
    };
    Ok((status::SUCCESS, bytes))
}

#[cfg(test)]
mod tests {
    use super::super::{Permissions, R8, R9, RCX, RDX, RSP, SYSCALLS, SyscallEffect};
    use super::*;
    use adv_cpu::amd64::ScalarState;
    use std::{
        fs::{self, FileTimes},
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    const IO: u64 = 0x2100;
    const RESULT: u64 = 0x2200;
    const STACK: u64 = 0x2400;
    const READ: u64 = 0x8000_0000;

    const READ_ATTRIBUTES: u64 = 0x80;
    const NETWORK: u32 = FILE_NETWORK_OPEN_INFORMATION;
    const TAG: u32 = FILE_ATTRIBUTE_TAG_INFORMATION;

    struct Fixture {
        root: PathBuf,
        dir: PathBuf,
        dist: PathBuf,
        nt: Nt,
        memory: GuestAddressSpace,
    }

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "hitode-file-information-{}-{unique}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            let prefix = root.join("prefix");
            let dist = root.join("dist");
            let dir = prefix.join("drive_c/ResOurces");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&dist).unwrap();
            let nt = Nt::new(prefix, dist.clone());
            let mut memory = GuestAddressSpace::new(4);
            memory
                .map_zeroed(
                    0x2000,
                    8192,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .unwrap();
            Self {
                root,
                dir,
                dist,
                nt,
                memory,
            }
        }

        fn get<const N: usize>(&self, address: u64) -> [u8; N] {
            let mut bytes = [0; N];
            self.memory.read(address, &mut bytes).unwrap();
            bytes
        }

        fn word(&self, address: u64) -> u32 {
            u32::from_le_bytes(self.get(address))
        }

        fn qword(&self, address: u64) -> u64 {
            u64::from_le_bytes(self.get(address))
        }

        fn call(&mut self, name: &str, args: &[u64]) -> u32 {
            let mut state = ScalarState::new(0);
            state.regs[0] = SYSCALLS.iter().position(|entry| entry.0 == name).unwrap() as u64;
            state.regs[RSP] = STACK;
            for (index, arg) in args.iter().copied().enumerate() {
                match [RCX, RDX, R8, R9].get(index) {
                    Some(&reg) => state.regs[reg] = arg,
                    None => self
                        .memory
                        .write(STACK + 0x28 + ((index - 4) as u64) * 8, &arg.to_le_bytes())
                        .unwrap(),
                }
            }
            let SyscallEffect::Status(result) =
                self.nt.syscall(&mut self.memory, &mut state, None).unwrap()
            else {
                panic!("expected NTSTATUS");
            };
            result
        }

        fn set_attributes(&mut self, name: &str, root: u64) {
            let bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let length = (bytes.len() as u16).to_le_bytes();
            self.memory.write(0x2000, &48u32.to_le_bytes()).unwrap();
            self.memory.write(0x2008, &root.to_le_bytes()).unwrap();
            self.memory.write(0x2010, &0x2040u64.to_le_bytes()).unwrap();
            self.memory.write(0x2040, &length).unwrap();
            self.memory.write(0x2042, &length).unwrap();
            self.memory.write(0x2048, &0x2060u64.to_le_bytes()).unwrap();
            self.memory.write(0x2060, &bytes).unwrap();
        }

        fn create_with_options(
            &mut self,
            name: &str,
            access: u64,
            disposition: u64,
            options: u64,
        ) -> (u32, u64) {
            self.set_attributes(name, 0);
            self.memory.write(IO, &[0xee; 16]).unwrap();
            let status = self.call(
                "NtCreateFile",
                &[0x2080, access, 0x2000, IO, 0, 0, 0, disposition, options],
            );
            (
                status,
                if status == status::SUCCESS {
                    self.qword(0x2080)
                } else {
                    0
                },
            )
        }

        fn rename_bytes(&mut self, address: u64, flags: u32, root: u64, target: &str) -> u64 {
            let units: Vec<u16> = target.encode_utf16().collect();
            let name_len = units.len() * 2;
            let mut bytes = vec![0u8; 20 + name_len];
            bytes[..4].copy_from_slice(&flags.to_le_bytes());
            bytes[8..16].copy_from_slice(&root.to_le_bytes());
            bytes[16..20].copy_from_slice(&(name_len as u32).to_le_bytes());
            for (index, unit) in units.iter().enumerate() {
                bytes[20 + index * 2..22 + index * 2].copy_from_slice(&unit.to_le_bytes());
            }
            self.memory.write(address, &bytes).unwrap();
            bytes.len() as u64
        }

        fn rename(&mut self, handle: u64, flags: u32, root: u64, target: &str) -> u32 {
            let length = self.rename_bytes(0x2500, flags, root, target);
            self.call(
                "NtSetInformationFile",
                &[handle, IO, 0x2500, length, u64::from(RENAME)],
            )
        }

        fn basic(
            &mut self,
            handle: u64,
            creation: i64,
            access: i64,
            write: i64,
            change: i64,
            attributes: u32,
        ) -> u32 {
            let input = 0x2500;
            let mut bytes = [0u8; 40];
            bytes[0..8].copy_from_slice(&creation.to_le_bytes());
            bytes[8..16].copy_from_slice(&access.to_le_bytes());
            bytes[16..24].copy_from_slice(&write.to_le_bytes());
            bytes[24..32].copy_from_slice(&change.to_le_bytes());
            bytes[32..36].copy_from_slice(&attributes.to_le_bytes());
            self.memory.write(input, &bytes).unwrap();
            self.call(
                "NtSetInformationFile",
                &[handle, IO, input, 40, u64::from(BASIC)],
            )
        }

        fn disposition(&mut self, handle: u64, extended: bool, value: u32) -> u32 {
            let input = 0x2360;
            if extended {
                self.memory.write(input, &value.to_le_bytes()).unwrap();
                self.call(
                    "NtSetInformationFile",
                    &[handle, IO, input, 4, u64::from(DISPOSITION_EXTENDED)],
                )
            } else {
                self.memory.write(input, &[value as u8]).unwrap();
                self.call(
                    "NtSetInformationFile",
                    &[handle, IO, input, 1, u64::from(DISPOSITION)],
                )
            }
        }

        fn delete(&mut self, name: &str, root: u64) -> u32 {
            self.set_attributes(name, root);
            self.call("NtDeleteFile", &[0x2000])
        }

        fn open(&mut self, name: &str, access: u64, root: u64) -> u64 {
            self.open_with_options(name, access, root, 0x20)
        }

        fn open_with_options(&mut self, name: &str, access: u64, root: u64, options: u64) -> u64 {
            self.set_attributes(name, root);
            assert_eq!(
                self.call("NtOpenFile", &[0x2080, access, 0x2000, IO, 0, options]),
                status::SUCCESS
            );
            self.qword(0x2080)
        }

        fn create_open_existing(&mut self, name: &str, options: u64) -> u64 {
            self.set_attributes(name, 0);
            assert_eq!(
                self.call(
                    "NtCreateFile",
                    &[0x2080, READ, 0x2000, IO, 0, 0, 0, 1, options]
                ),
                status::SUCCESS
            );
            self.qword(0x2080)
        }

        fn seek(&mut self, handle: u64, offset: i64) -> u32 {
            let input = 0x2360;
            self.memory.write(input, &offset.to_le_bytes()).unwrap();
            let high = 0xaabb_ccdd_0000_0000;
            self.call(
                "NtSetInformationFile",
                &[handle, IO, input, high | 8, high | u64::from(POSITION)],
            )
        }

        fn set_eof(&mut self, handle: u64, size: i64) -> u32 {
            let input = 0x2360;
            self.memory.write(input, &size.to_le_bytes()).unwrap();
            let high = 0xaabb_ccdd_0000_0000;
            self.call(
                "NtSetInformationFile",
                &[handle, IO, input, high | 8, high | u64::from(END_OF_FILE)],
            )
        }

        fn query(&mut self, handle: u64, length: u32, class: u32) -> u32 {
            let high = 0xaabb_ccdd_0000_0000;
            self.call(
                "NtQueryInformationFile",
                &[
                    handle,
                    IO,
                    RESULT,
                    high | u64::from(length),
                    high | u64::from(class),
                ],
            )
        }

        fn name(&self) -> String {
            let mut bytes = vec![0; self.word(RESULT) as usize];
            self.memory.read(RESULT + 4, &mut bytes).unwrap();
            let units: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16(&units).unwrap()
        }
    }

    fn filetime(seconds: i64, nanoseconds: i64) -> i64 {
        116_444_736_000_000_000 + seconds * 10_000_000 + nanoseconds / 100
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn actual_metadata_and_regular_file_cursor_are_returned() {
        let mut f = Fixture::new();
        let path = f.dir.join("Movie.ARC");
        fs::write(&path, b"resource").unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::new(1_234_567_890, 200);
        let accessed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567_899);
        File::open(&path)
            .unwrap()
            .set_times(
                FileTimes::new()
                    .set_modified(modified)
                    .set_accessed(accessed),
            )
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        fs::hard_link(&path, f.dir.join("Alias.ARC")).unwrap();
        let handle = f.open(r"C:\resources\movie.arc", READ, 0);
        let other = f.open(r"C:\resources\movie.arc", READ, 0);
        // The opened descriptor, not a second lookup of its pathname, is the
        // query's source of truth (also on layered host filesystems).
        let host = f.nt.files[&handle].metadata().unwrap();
        f.memory.write(RESULT + 40, &[0x7e; 4]).unwrap();
        assert_eq!(f.query(handle, 128, BASIC), status::SUCCESS);
        let ticks = |seconds: u64, nanos: u64| {
            116_444_736_000_000_000u64 + seconds * 10_000_000 + nanos / 100
        };
        assert_eq!(
            f.qword(RESULT + 8),
            ticks(host.atime() as u64, host.atime_nsec() as u64)
        );
        assert_eq!(
            f.qword(RESULT + 16),
            ticks(host.mtime() as u64, host.mtime_nsec() as u64)
        );
        assert_eq!(host.mtime(), 1_234_567_890);
        assert_eq!(f.word(RESULT + 32), 0x21); // read-only archive
        assert_eq!(f.qword(IO + 8), 40);
        assert_eq!(f.get::<4>(RESULT + 40), [0x7e; 4]);

        assert_eq!(f.query(handle, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.qword(RESULT), host.blocks() * 512);
        assert_eq!(f.qword(RESULT + 8), 8);
        assert_eq!(f.word(RESULT + 16), 2);
        assert_eq!(f.get::<2>(RESULT + 20), [0, 0]);
        assert_eq!(f.qword(IO + 8), 24);

        assert_eq!(f.query(handle, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 0);
        assert_eq!(
            f.call("NtReadFile", &[handle, 0, 0, 0, IO, RESULT, 3, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<3>(RESULT), *b"res");
        assert_eq!(f.query(handle, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 3);
        assert_eq!(f.qword(IO + 8), 8);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 0);

        let dir = f.open(r"C:\resources", READ, 0);
        assert_eq!(f.query(dir, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.get::<16>(RESULT), [0; 16]);
        assert_eq!(f.get::<2>(RESULT + 20), [0, 1]);
        assert_eq!(f.query(dir, 8, POSITION), status::NOT_IMPLEMENTED);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn stat_information_uses_the_open_descriptor_for_resource_attributes() {
        let mut f = Fixture::new();
        let path = f.dir.join("Resource.arc");
        fs::write(&path, b"data").unwrap();
        let handle = f.open(r"C:\Resources\Resource.arc", 0x0010_0080, 0);
        let host = fs::metadata(&path).unwrap();
        fs::rename(&path, f.dir.join("old.arc")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert_eq!(f.query(handle, 72, FILE_STAT_INFORMATION), status::SUCCESS);
        assert_eq!(f.qword(IO + 8), 72);
        assert_eq!(f.qword(RESULT), host.ino());
        assert_eq!(f.qword(RESULT + 40), host.blocks() * 512);
        assert_eq!(f.qword(RESULT + 48), 4);
        assert_eq!(f.word(RESULT + 56), 0x20);
        assert_eq!(f.word(RESULT + 60), 0);
        assert_eq!(f.word(RESULT + 64), 1);
        assert_eq!(f.word(RESULT + 68), 0x0010_0080);
        let dir = f.open(r"C:\resources", READ, 0);
        assert_eq!(f.query(dir, 72, FILE_STAT_INFORMATION), status::SUCCESS);
        assert_eq!(f.get::<16>(RESULT + 40), [0; 16]);
        assert_eq!(f.word(RESULT + 56), 0x10);
        assert_eq!(f.word(RESULT + 68), 0x0012_0089);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn the_name_is_captured_in_the_guest_namespace_not_reopened() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Mixé.ARC"), b"authorized").unwrap();
        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        fs::write(f.dist.join("Pack/Builtin.DAT"), b"distribution").unwrap();
        let dir = f.open(r"\??\c:\resources\", READ, 0);
        let file = f.open("mIXÉ.arc", 1, dir);
        let c_root = f.open(r"C:\", READ, 0);
        let dist = f.open(r"C:\WINDOWS\SYSTEM32\pack", READ, 0);
        let builtin = f.open("builtin.dat", 1, dist);

        assert_eq!(f.query(c_root, 64, NAME), status::SUCCESS);
        assert_eq!(f.name(), r"\");
        assert_eq!(f.query(builtin, 128, NAME), status::SUCCESS);
        assert_eq!(f.name(), r"\windows\system32\Pack\Builtin.DAT");

        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Mixé.ARC"), b"unrelated replacement").unwrap();
        fs::rename(&f.dir, f.dir.with_file_name("Renamed")).unwrap();
        symlink(&outside, &f.dir).unwrap();
        assert_eq!(f.query(file, 128, NAME), status::SUCCESS);
        assert_eq!(f.name(), r"\ResOurces\Mixé.ARC");
        assert_eq!(f.query(file, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.qword(RESULT + 8), 10);
        assert_eq!(f.query(file, 40, BASIC), ACCESS_DENIED);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn file_information_bounds_iosb_and_unsupported_classes() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Name.ARC"), b"").unwrap();
        let handle = f.open(r"C:\resources\name.arc", READ, 0);
        f.memory.write(RESULT, &[0xa5; 64]).unwrap();
        for (class, len, expected) in [
            (BASIC, 39, status::INFO_LENGTH_MISMATCH),
            (STANDARD, 23, status::INFO_LENGTH_MISMATCH),
            (POSITION, 7, status::INFO_LENGTH_MISMATCH),
            (NAME, 7, status::INFO_LENGTH_MISMATCH),
            (ALL, 128, status::NOT_IMPLEMENTED),
            (0xffff, 128, status::INVALID_INFO_CLASS),
        ] {
            assert_eq!(f.query(handle, len, class), expected);
            assert_eq!(f.word(IO), expected);
            assert_eq!(f.qword(IO + 8), 0);
            assert_eq!(f.get::<64>(RESULT), [0xa5; 64]);
        }

        f.memory.write(IO, &[0x3e; 16]).unwrap();
        f.memory.write(0x3ffc, &[0xcd; 4]).unwrap();
        for (io, buffer) in [(IO, 0x3ffc), (0x3ffc, RESULT), (0, RESULT), (IO, 0)] {
            assert_eq!(
                f.call(
                    "NtQueryInformationFile",
                    &[handle, io, buffer, 8, u64::from(POSITION)]
                ),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<16>(IO), [0x3e; 16]);
            assert_eq!(f.get::<4>(0x3ffc), [0xcd; 4]);
            assert_eq!(f.get::<64>(RESULT), [0xa5; 64]);
        }

        assert_eq!(f.query(handle, 9, NAME), BUFFER_OVERFLOW);
        assert_eq!(f.word(RESULT), 38); // full counted UTF-16 name
        assert_eq!(f.get::<6>(RESULT + 4), [b'\\', 0, b'R', 0, 0xa5, 0xa5]);
        assert_eq!(f.word(IO), BUFFER_OVERFLOW);
        assert_eq!(f.qword(IO + 8), 8);
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert_eq!(f.query(handle, 24, STANDARD), status::INVALID_HANDLE);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn descriptor_metadata_network_open_and_tag_are_truthful() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.dat");
        fs::write(&path, b"authored config").unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::new(1_234_567_123, 1200);
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let file = f.open(r"C:\resources\config.dat", READ_ATTRIBUTES, 0);
        let dir = f.open(r"C:\resources", READ, 0);
        let allocation = f.nt.files[&file].metadata().unwrap().blocks() * 512;

        for (handle, attributes, allocated, size) in
            [(file, 0x21, allocation, 15), (dir, 0x10, 0, 0)]
        {
            assert_eq!(f.query(handle, 40, BASIC), status::SUCCESS);
            let ticks = f.get::<32>(RESULT);
            assert_eq!(f.word(RESULT + 32), attributes);
            f.memory.write(RESULT, &[0x9d; 64]).unwrap();
            assert_eq!(f.query(handle, 64, NETWORK), status::SUCCESS);
            assert_eq!(f.get::<32>(RESULT), ticks);
            assert_eq!(f.qword(RESULT + 32), allocated);
            assert_eq!(f.qword(RESULT + 40), size);
            assert_eq!(f.word(RESULT + 48), attributes);
            assert_eq!(f.word(RESULT + 52), 0);
            assert_eq!(f.word(IO), status::SUCCESS);
            assert_eq!(f.qword(IO + 8), 56);
            assert_eq!(f.get::<8>(RESULT + 56), [0x9d; 8]);

            f.memory.write(RESULT, &[0x9d; 16]).unwrap();
            assert_eq!(f.query(handle, 16, TAG), status::SUCCESS);
            assert_eq!(f.word(RESULT), attributes);
            assert_eq!(f.word(RESULT + 4), 0);
            assert_eq!(f.qword(IO + 8), 8);
            assert_eq!(f.get::<8>(RESULT + 8), [0x9d; 8]);
        }
        assert_eq!(f.query(file, 56, NETWORK), status::SUCCESS);
        assert_eq!(
            f.qword(RESULT + 16),
            116_444_736_000_000_000 + 1_234_567_123u64 * 10_000_000 + 12
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn descriptor_metadata_does_not_reopen_a_replaced_path_or_move_cursor() {
        let mut f = Fixture::new();
        let path = f.dir.join("Save.dat");
        fs::write(&path, b"opened data").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let file = f.open(r"C:\resources\save.dat", READ, 0);
        assert_eq!(f.seek(file, 3), status::SUCCESS);

        let outside = f.root.join("other.dat");
        fs::write(&outside, b"outside scope fixture").unwrap();
        fs::rename(&path, f.dir.join("Moved.dat")).unwrap();
        symlink(&outside, &path).unwrap();
        f.set_attributes(r"C:\resources\save.dat", 0);
        assert_eq!(
            f.call("NtOpenFile", &[0x2080, READ, 0x2000, IO, 0, 0x20]),
            ACCESS_DENIED
        );

        assert_eq!(f.query(file, 56, NETWORK), status::SUCCESS);
        assert_eq!(f.qword(RESULT + 40), 11);
        assert_eq!(f.word(RESULT + 48), 0x21);
        assert_eq!(f.query(file, 8, TAG), status::SUCCESS);
        assert_eq!(f.word(RESULT), 0x21);
        assert_eq!(f.word(RESULT + 4), 0);
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 3);
        assert_eq!(fs::read(&outside).unwrap(), b"outside scope fixture");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn descriptor_metadata_requires_scope_attributes_access_and_complete_buffers() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Config.dat"), b"data").unwrap();
        let file = f.open(r"C:\resources\config.dat", READ, 0);
        let data_only = f.open(r"C:\resources\config.dat", 1, 0);
        let write_only_request = f.open(r"C:\resources\config.dat", 0x4000_0000, 0);
        let unscoped = f.open(r"C:\resources\config.dat", READ, 0);
        f.nt.file_scopes.remove(&unscoped);
        let closed = f.open(r"C:\resources\config.dat", READ, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);

        f.memory.write(RESULT, &[0xaa; 64]).unwrap();
        f.memory.write(0x2ffc, &[0xdb; 56]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        for (class, size) in [(NETWORK, 56), (TAG, 8), (FILE_STAT_INFORMATION, 72)] {
            for (handle, length, expected) in [
                (file, size - 1, status::INFO_LENGTH_MISMATCH),
                (data_only, size, ACCESS_DENIED),
                (write_only_request, size, ACCESS_DENIED),
                (unscoped, size, ACCESS_DENIED),
                (closed, size, status::INVALID_HANDLE),
                (0, size, status::INVALID_HANDLE),
            ] {
                assert_eq!(f.query(handle, length, class), expected);
                assert_eq!(f.word(IO), expected);
                assert_eq!(f.qword(IO + 8), 0);
                assert_eq!(f.get::<64>(RESULT), [0xaa; 64]);
            }
            f.memory.write(IO, &[0xbc; 16]).unwrap();
            for (io, buffer, status) in [
                (IO, 0, status::ACCESS_VIOLATION),
                (IO, 0x2ffc, status::ACCESS_VIOLATION),
                (IO, 0x3000, status::ACCESS_VIOLATION),
                (0x2ffc, RESULT, status::ACCESS_VIOLATION),
                (IO, IO + 8, status::INVALID_PARAMETER),
            ] {
                assert_eq!(
                    f.call(
                        "NtQueryInformationFile",
                        &[file, io, buffer, u64::from(size), u64::from(class)],
                    ),
                    status
                );
                assert_eq!(f.get::<16>(IO), [0xbc; 16]);
                assert_eq!(f.get::<64>(RESULT), [0xaa; 64]);
                assert_eq!(f.get::<56>(0x2ffc), [0xdb; 56]);
            }
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn named_basic_and_network_attributes_report_scoped_descriptor_metadata() {
        let mut f = Fixture::new();
        let path = f.dir.join("Movie.ARC");
        fs::write(&path, b"real file metadata").unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_200_000_000);
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let host = fs::metadata(&path).unwrap();
        let stamp = 116_444_736_000_000_000 + 1_200_000_000u64 * 10_000_000;

        f.set_attributes(r"\??\C:\resources\movie.arc", 0);
        f.memory.write(RESULT, &[0x52; 64]).unwrap();
        assert_eq!(
            f.call("NtQueryAttributesFile", &[0x2000, RESULT]),
            status::SUCCESS
        );
        assert_eq!(f.qword(RESULT + 16), stamp);
        assert_eq!(f.word(RESULT + 32), 0x21);
        assert_eq!(f.get::<24>(RESULT + 40), [0x52; 24]);
        assert!(f.nt.files.is_empty());

        f.memory.write(RESULT, &[0xe1; 64]).unwrap();
        assert_eq!(
            f.call("NtQueryFullAttributesFile", &[0x2000, RESULT]),
            status::SUCCESS
        );
        assert_eq!(f.qword(RESULT + 16), stamp);
        assert_eq!(f.qword(RESULT + 32), host.blocks() * 512);
        assert_eq!(f.qword(RESULT + 40), host.size());
        assert_eq!(f.word(RESULT + 48), 0x21);
        assert_eq!(f.word(RESULT + 52), 0);
        assert_eq!(f.get::<8>(RESULT + 56), [0xe1; 8]);
        assert!(f.nt.files.is_empty());

        f.set_attributes(r"C:\RESOURCES\", 0);
        let dir = fs::metadata(&f.dir).unwrap();
        assert_eq!(
            f.call("NtQueryFullAttributesFile", &[0x2000, RESULT]),
            status::SUCCESS
        );
        assert_eq!(f.word(RESULT + 48), 0x10);
        assert_eq!(f.qword(RESULT + 32), dir.blocks() * 512);
        assert_eq!(f.qword(RESULT + 40), dir.size());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn named_attributes_keep_rooted_scope_and_reject_links_and_other_drives() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Data.ARC"), b"authorized").unwrap();
        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Data.ARC"), b"outside replacement").unwrap();
        symlink(outside.join("Data.ARC"), f.dir.join("Leaf.ARC")).unwrap();

        let root = f.open(r"C:\resources", READ, 0);
        fs::rename(&f.dir, f.dir.with_file_name("Renamed")).unwrap();
        symlink(&outside, &f.dir).unwrap();
        f.set_attributes("data.arc", root);
        assert_eq!(
            f.call("NtQueryFullAttributesFile", &[0x2000, RESULT]),
            status::SUCCESS
        );
        assert_eq!(f.qword(RESULT + 40), 10);
        assert_eq!(f.nt.files.len(), 1);

        // Synthetic guest drive, not a host path.
        let unmapped_drive = format!(r"{}:\Data.ARC", 'Z');
        for (name, root, expected) in [
            ("missing.arc", root, status::OBJECT_NAME_NOT_FOUND),
            ("leaf.arc", root, ACCESS_DENIED),
            (unmapped_drive.as_str(), 0, status::OBJECT_NAME_INVALID),
            (r"..\Outside\Data.ARC", root, status::OBJECT_NAME_INVALID),
            ("data.arc", u64::MAX - 1, status::INVALID_HANDLE),
        ] {
            f.set_attributes(name, root);
            f.memory.write(RESULT, &[0x9e; 56]).unwrap();
            assert_eq!(
                f.call("NtQueryFullAttributesFile", &[0x2000, RESULT]),
                expected
            );
            assert_eq!(f.get::<56>(RESULT), [0x9e; 56]);
        }
        f.set_attributes(r"C:\Resources\Data.ARC", 0);
        assert!(matches!(
            f.call("NtQueryAttributesFile", &[0x2000, RESULT]),
            status::OBJECT_PATH_NOT_FOUND | ACCESS_DENIED
        ));
        assert_eq!(f.get::<40>(RESULT), [0x9e; 40]);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn named_attributes_reject_short_read_only_and_malformed_buffers() {
        let mut f = Fixture::new();
        f.memory.write(0x3ff0, &[0xb7; 16]).unwrap();
        f.memory.write(0x2ff0, &[0xc8; 16]).unwrap();
        f.memory.write(RESULT, &[0x16; 56]).unwrap();

        // Both calls are fixed-size; a partially mapped or writable range must
        // be rejected before even looking up this nonexistent test file.
        f.set_attributes(r"C:\resources\missing.arc", 0);
        for syscall in ["NtQueryAttributesFile", "NtQueryFullAttributesFile"] {
            for address in [0, 0x3ff0, u64::MAX - 8] {
                assert_eq!(
                    f.call(syscall, &[0x2000, address]),
                    status::ACCESS_VIOLATION
                );
                assert_eq!(f.get::<16>(0x3ff0), [0xb7; 16]);
                assert_eq!(f.get::<16>(0x2ff0), [0xc8; 16]);
            }
        }
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        for syscall in ["NtQueryAttributesFile", "NtQueryFullAttributesFile"] {
            // The first page is writable; the second in this record is not.
            assert_eq!(f.call(syscall, &[0x2000, 0x2ff0]), status::ACCESS_VIOLATION);
            assert_eq!(f.get::<16>(0x2ff0), [0xc8; 16]);
        }
        for ptr in [0, 0x3ff8, u64::MAX - 16] {
            assert_eq!(
                f.call("NtQueryAttributesFile", &[ptr, RESULT]),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<56>(RESULT), [0x16; 56]);
        }

        f.memory.write(0x2000, &24u32.to_le_bytes()).unwrap();
        assert_eq!(
            f.call("NtQueryAttributesFile", &[0x2000, RESULT]),
            status::INVALID_PARAMETER
        );
        f.set_attributes(r"C:\resources\missing.arc", 0);
        f.memory.write(0x2040, &3u16.to_le_bytes()).unwrap();
        assert_eq!(
            f.call("NtQueryAttributesFile", &[0x2000, RESULT]),
            status::OBJECT_NAME_INVALID
        );
        assert_eq!(f.get::<56>(RESULT), [0x16; 56]);
        assert!(f.nt.files.is_empty());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn volume_info_reports_virtual_disk_capabilities_of_authorized_handles() {
        let mut f = Fixture::new();
        let asset = f.dir.join("Asset.ARC");
        fs::write(&asset, b"example").unwrap();
        fs::set_permissions(&asset, fs::Permissions::from_mode(0o444)).unwrap();
        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        fs::write(f.dist.join("Pack/Builtin.DAT"), b"distribution").unwrap();

        let prefix = f.open(r"C:\resources\asset.arc", READ, 0);
        let dist_dir = f.open(r"C:\Windows\System32\pack", READ, 0);
        let dist = f.open("builtin.dat", READ, dist_dir);
        let high = 0xaabb_ccdd_0000_0000;
        for (handle, distribution) in [(prefix, false), (dist_dir, true), (dist, true)] {
            let host_caps = fstatvfs(&f.nt.files[&handle]).unwrap();
            let read_only = distribution || host_caps.f_flag.contains(StatVfsMountFlags::RDONLY);
            f.memory.write(RESULT, &[0xa6; 32]).unwrap();
            assert_eq!(
                f.call(
                    "NtQueryVolumeInformationFile",
                    &[
                        handle,
                        IO,
                        RESULT,
                        high | 32,
                        high | u64::from(FILE_FS_DEVICE_INFORMATION)
                    ]
                ),
                status::SUCCESS
            );
            assert_eq!(f.word(RESULT), 8); // FILE_DEVICE_DISK_FILE_SYSTEM, not the raw disk device
            assert_eq!(f.word(RESULT + 4), if read_only { 2 } else { 0 });
            assert_eq!(f.word(IO), status::SUCCESS);
            assert_eq!(f.qword(IO + 8), 8);
            assert_eq!(f.get::<24>(RESULT + 8), [0xa6; 24]);

            assert_eq!(
                f.call(
                    "NtQueryVolumeInformationFile",
                    &[
                        handle,
                        IO,
                        RESULT,
                        u64::MAX, // ULONG capacity can be huge; only the record is written.
                        u64::from(FILE_FS_ATTRIBUTE_INFORMATION)
                    ]
                ),
                status::SUCCESS
            );
            assert_eq!(f.word(RESULT), 2 | if read_only { 0x0008_0000 } else { 0 });
            assert_eq!(f.word(RESULT + 4), host_caps.f_namemax.min(255) as u32);
            assert_eq!(f.word(RESULT + 8), 12);
            assert_eq!(
                f.get::<12>(RESULT + 12),
                [b'H', 0, b'I', 0, b'T', 0, b'O', 0, b'D', 0, b'E', 0]
            );
            assert_eq!(f.qword(IO + 8), 24);
            assert_eq!(f.get::<8>(RESULT + 24), [0xa6; 8]);
        }

        // Keep the declared name length on a partial result, but never copy
        // half of a wide character into the user buffer.
        f.memory.write(RESULT, &[0xc5; 32]).unwrap();
        assert_eq!(
            f.call(
                "NtQueryVolumeInformationFile",
                &[
                    dist_dir,
                    IO,
                    RESULT,
                    17,
                    u64::from(FILE_FS_ATTRIBUTE_INFORMATION)
                ]
            ),
            BUFFER_OVERFLOW
        );
        assert_eq!(f.word(RESULT + 8), 12);
        assert_eq!(f.get::<5>(RESULT + 12), [b'H', 0, b'I', 0, 0xc5]);
        assert_eq!(f.word(IO), BUFFER_OVERFLOW);
        assert_eq!(f.qword(IO + 8), 16);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn volume_info_rejects_unsupported_classes_invalid_handles_and_output_faults() {
        let mut f = Fixture::new();
        let dir = f.open(r"C:\resources", READ, 0);
        let unscoped = f.open(r"C:\resources", READ, 0);
        f.nt.file_scopes.remove(&unscoped);
        f.memory.write(RESULT, &[0xb2; 32]).unwrap();
        for (handle, class, length, expected) in [
            (dir, 4, 7, status::INFO_LENGTH_MISMATCH),
            (dir, 5, 15, status::INFO_LENGTH_MISMATCH),
            (dir, 1, 32, status::NOT_IMPLEMENTED), // no volume serial, label or creation time
            (dir, 3, 32, status::NOT_IMPLEMENTED), // no host space or fabricated quota
            (dir, 7, 32, status::NOT_IMPLEMENTED),
            (dir, 8, 32, status::NOT_IMPLEMENTED),
            (dir, 15, 32, status::INVALID_INFO_CLASS),
            (0, 4, 32, status::INVALID_HANDLE),
            (unscoped, 4, 32, ACCESS_DENIED),
        ] {
            assert_eq!(
                f.call(
                    "NtQueryVolumeInformationFile",
                    &[handle, IO, RESULT, length, class]
                ),
                expected
            );
            assert_eq!(f.word(IO), expected);
            assert_eq!(f.qword(IO + 8), 0);
            assert_eq!(f.get::<32>(RESULT), [0xb2; 32]);
        }

        f.memory.write(IO, &[0xc4; 16]).unwrap();
        f.memory.write(0x3ffc, &[0xd4; 4]).unwrap();
        // Short mapping, null pointers and overflow must not mutate the
        // valid portion or falsely complete the I/O status block.
        for (io, buffer) in [
            (0, RESULT),
            (IO, 0),
            (0x3ffc, RESULT),
            (IO, 0x3ffc),
            (IO, u64::MAX - 4),
        ] {
            assert_eq!(
                f.call("NtQueryVolumeInformationFile", &[dir, io, buffer, 8, 4]),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<16>(IO), [0xc4; 16]);
            assert_eq!(f.get::<4>(0x3ffc), [0xd4; 4]);
            assert_eq!(f.get::<32>(RESULT), [0xb2; 32]);
        }

        f.memory.write(0x2ffc, &[0xd5; 4]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        assert_eq!(
            f.call("NtQueryVolumeInformationFile", &[dir, IO, 0x2ffc, 8, 4]),
            status::ACCESS_VIOLATION
        );
        assert_eq!(f.get::<16>(IO), [0xc4; 16]);
        assert_eq!(f.get::<4>(0x2ffc), [0xd5; 4]);
        assert_eq!(
            f.call("NtQueryVolumeInformationFile", &[dir, IO, IO + 8, 8, 4]),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0xc4; 16]);

        assert_eq!(f.call("NtClose", &[dir]), status::SUCCESS);
        assert_eq!(
            f.call("NtQueryVolumeInformationFile", &[dir, IO, RESULT, 8, 4]),
            status::INVALID_HANDLE
        );
        assert_eq!(f.word(IO), status::INVALID_HANDLE);
        assert_eq!(f.qword(IO + 8), 0);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_position_affects_next_read_without_changing_contents_or_other_handles() {
        let mut f = Fixture::new();
        let path = f.dir.join("Asset.ARC");
        fs::write(&path, b"0123456789").unwrap();
        let file = f.open(r"C:\resources\asset.arc", READ, 0);
        let other = f.create_open_existing(r"C:\resources\asset.arc", 0xdead_beef_0000_0020);
        f.memory.write(IO, &[0xa3; 16]).unwrap();
        assert_eq!(f.seek(file, 3), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 3);
        assert_eq!(
            f.call("NtReadFile", &[file, 0, 0, 0, IO, RESULT, 3, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<3>(RESULT), *b"345");
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 6);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 0);

        // Beyond EOF only moves the cursor; it does not extend the file.
        assert_eq!(f.seek(other, 4096), status::SUCCESS);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 4096);
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 6);
        assert_eq!(fs::read(&path).unwrap(), b"0123456789");

        // Read-only scoped files use their own cursor too.
        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        let builtin_path = f.dist.join("Pack/ReadOnly.DAT");
        fs::write(&builtin_path, b"abcdef").unwrap();
        let root = f.open(r"C:\windows\system32\pack", READ, 0);
        let builtin = f.open("readonly.dat", READ, root);
        assert_eq!(f.seek(builtin, 1), status::SUCCESS);
        assert_eq!(
            f.call("NtReadFile", &[builtin, 0, 0, 0, IO, RESULT, 3, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<3>(RESULT), *b"bcd");
        assert_eq!(fs::read(builtin_path).unwrap(), b"abcdef");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_position_rejects_nonseek_operations_and_unqualified_handles() {
        let mut f = Fixture::new();
        let path = f.dir.join("Asset.ARC");
        fs::write(&path, b"resource").unwrap();
        let file = f.open(r"C:\resources\asset.arc", READ, 0);
        let directory = f.open(r"C:\resources", READ, 0);
        let attributes_only = f.open(r"C:\resources\asset.arc", 0x80, 0);
        let no_buffering = f.open_with_options(r"C:\resources\asset.arc", READ, 0, 0x28);
        let async_file = f.create_open_existing(r"C:\resources\asset.arc", 0);
        let unscoped = f.open(r"C:\resources\asset.arc", READ, 0);
        f.nt.file_scopes.remove(&unscoped);

        assert_eq!(f.seek(file, 3), status::SUCCESS);
        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for (handle, offset, expected) in [
            (file, -1, status::INVALID_PARAMETER),
            (file, i64::MIN, status::INVALID_PARAMETER),
            (directory, 1, status::NOT_IMPLEMENTED),
            (attributes_only, 1, ACCESS_DENIED),
            (no_buffering, 1, status::NOT_IMPLEMENTED),
            (async_file, 1, status::NOT_IMPLEMENTED),
            (unscoped, 1, ACCESS_DENIED),
            (0, 1, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.seek(handle, offset), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        }
        let input = 0x2360;
        f.memory.write(input, &1u64.to_le_bytes()).unwrap();
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[file, IO, input, 7, u64::from(POSITION)]
            ),
            status::INVALID_PARAMETER_3
        );
        for class in [11, 21, 30] {
            assert_eq!(
                f.call("NtSetInformationFile", &[file, IO, input, 8, class]),
                status::NOT_IMPLEMENTED
            );
        }
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        assert_eq!(f.get::<8>(input), 1u64.to_le_bytes());
        assert_eq!(
            f.nt.files
                .get_mut(&file)
                .unwrap()
                .stream_position()
                .unwrap(),
            3
        );
        assert_eq!(fs::read(&path).unwrap(), b"resource");
        assert_eq!(f.call("NtClose", &[file]), status::SUCCESS);
        assert_eq!(f.seek(file, 1), status::INVALID_HANDLE);
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_position_checks_all_memory_before_moving_the_cursor() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Asset.ARC"), b"resource").unwrap();
        let file = f.open(r"C:\resources\asset.arc", READ, 0);
        let input = 0x3100;
        f.memory.write(input, &5i64.to_le_bytes()).unwrap();
        f.memory.write(0x3ffc, &[0xba; 4]).unwrap();
        f.memory.write(0x2ffc, &[0xca; 4]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        f.memory.write(IO, &[0x91; 16]).unwrap();
        for (io, buffer) in [
            (0, input),
            (IO, 0),
            (0x2ffc, input),
            (0x3ffc, input),
            (IO, 0x3ffc),
            (IO, u64::MAX - 4),
        ] {
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[file, io, buffer, 8, u64::from(POSITION)]
                ),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<16>(IO), [0x91; 16]);
            assert_eq!(f.get::<4>(0x2ffc), [0xca; 4]);
            assert_eq!(f.get::<4>(0x3ffc), [0xba; 4]);
            assert_eq!(
                f.nt.files
                    .get_mut(&file)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                0
            );
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[file, IO, IO + 8, 8, u64::from(POSITION)]
            ),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0x91; 16]);
        assert_eq!(
            f.nt.files
                .get_mut(&file)
                .unwrap()
                .stream_position()
                .unwrap(),
            0
        );

        // Input need only be readable.
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[file, IO, input, 8, u64::from(POSITION)]
            ),
            status::SUCCESS
        );
        assert_eq!(f.get::<8>(input), 5i64.to_le_bytes());
        assert_eq!(
            f.nt.files
                .get_mut(&file)
                .unwrap()
                .stream_position()
                .unwrap(),
            5
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_end_of_file_trims_only_target_file_and_keeps_cursors() {
        let mut f = Fixture::new();
        let path = f.dir.join("Save.SAV");
        fs::write(&path, b"0123456789").unwrap();
        let file = f.open(r"C:\resources\save.sav", READ | 0x4000_0000, 0);
        let other = f.open(r"C:\resources\save.sav", READ, 0);
        assert_eq!(f.seek(file, 7), status::SUCCESS);
        assert_eq!(f.seek(other, 2), status::SUCCESS);

        f.memory.write(IO, &[0xa3; 16]).unwrap();
        assert_eq!(f.set_eof(file, 4), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert_eq!(fs::read(&path).unwrap(), b"0123");
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 7);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 2);

        assert_eq!(f.set_eof(file, 4), status::SUCCESS);
        assert_eq!(fs::read(&path).unwrap(), b"0123");
        assert_eq!(f.set_eof(file, 0), status::SUCCESS);
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(f.query(file, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 7);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 2);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_end_of_file_rejects_other_modes_scopes_and_extensions() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.ini");
        fs::write(&path, b"012345").unwrap();
        let handle = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        let read_only = f.open(r"C:\resources\config.ini", READ, 0);
        let append_only = f.open(r"C:\resources\config.ini", 4, 0);
        let attributes_only = f.open(r"C:\resources\config.ini", 0x80, 0);
        let unscoped = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        f.nt.file_scopes.remove(&unscoped);
        let distribution = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        f.nt.file_scopes
            .insert(distribution, scoped_paths::Scope::Distribution);
        let no_buffering =
            f.open_with_options(r"C:\resources\config.ini", READ | 0x4000_0000, 0, 0x28);
        let asynchronous = f.create_open_existing(r"C:\resources\config.ini", 0);
        fs::write(f.dir.join("Asset.ARC"), b"resource").unwrap();
        let unsupported_suffix = f.open(r"C:\resources\asset.arc", READ | 0x4000_0000, 0);
        fs::create_dir(f.dir.join("Store.sav")).unwrap();
        let directory = f.open(r"C:\resources\store.sav", READ, 0);
        f.nt.file_information
            .get_mut(&directory)
            .unwrap()
            .desired_access = (READ | 0x4000_0000) as u32;
        let closed = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);

        assert_eq!(f.seek(handle, 3), status::SUCCESS);
        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for (candidate, expected) in [
            (read_only, ACCESS_DENIED),
            (append_only, status::NOT_IMPLEMENTED),
            (attributes_only, ACCESS_DENIED),
            (unscoped, ACCESS_DENIED),
            (distribution, ACCESS_DENIED),
            (no_buffering, status::NOT_IMPLEMENTED),
            (asynchronous, status::NOT_IMPLEMENTED),
            (unsupported_suffix, status::NOT_IMPLEMENTED),
            (directory, status::NOT_IMPLEMENTED),
            (closed, status::INVALID_HANDLE),
            (0, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.set_eof(candidate, 4), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert_eq!(f.get::<8>(0x2360), 4i64.to_le_bytes());
            assert_eq!(fs::read(&path).unwrap(), b"012345");
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
        }
        for (size, expected) in [
            (7i64, status::NOT_IMPLEMENTED),
            (-1, status::INVALID_PARAMETER),
            (i64::MIN, status::INVALID_PARAMETER),
        ] {
            assert_eq!(f.set_eof(handle, size), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert_eq!(fs::read(&path).unwrap(), b"012345");
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[handle, IO, 0x2360, 7, u64::from(END_OF_FILE)]
            ),
            status::INVALID_PARAMETER_3
        );
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        assert_eq!(fs::read(&path).unwrap(), b"012345");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn set_file_end_of_file_checks_all_memory_before_trimming() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.ini");
        fs::write(&path, b"012345").unwrap();
        let file = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        assert_eq!(f.seek(file, 2), status::SUCCESS);
        let input = 0x3100;
        f.memory.write(input, &4i64.to_le_bytes()).unwrap();
        f.memory.write(0x3ffc, &[0xba; 4]).unwrap();
        f.memory.write(0x2ffc, &[0xca; 4]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        f.memory.write(IO, &[0x91; 16]).unwrap();
        for (io, buffer) in [
            (0, input),
            (IO, 0),
            (0x2ffc, input),
            (0x3ffc, input),
            (IO, 0x3ffc),
            (IO, u64::MAX - 4),
        ] {
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[file, io, buffer, 8, u64::from(END_OF_FILE)]
                ),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<16>(IO), [0x91; 16]);
            assert_eq!(f.get::<4>(0x2ffc), [0xca; 4]);
            assert_eq!(f.get::<4>(0x3ffc), [0xba; 4]);
            assert_eq!(fs::read(&path).unwrap(), b"012345");
            assert_eq!(
                f.nt.files
                    .get_mut(&file)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                2
            );
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[file, IO, IO + 8, 8, u64::from(END_OF_FILE)]
            ),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0x91; 16]);
        assert_eq!(fs::read(&path).unwrap(), b"012345");
        assert_eq!(
            f.nt.files
                .get_mut(&file)
                .unwrap()
                .stream_position()
                .unwrap(),
            2
        );

        // Input need only be readable.
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[file, IO, input, 8, u64::from(END_OF_FILE)]
            ),
            status::SUCCESS
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert_eq!(fs::read(&path).unwrap(), b"0123");
        assert_eq!(
            f.nt.files
                .get_mut(&file)
                .unwrap()
                .stream_position()
                .unwrap(),
            2
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_file_removes_only_authorized_save_data_in_scoped_prefix() {
        let mut f = Fixture::new();
        let save = f.dir.join("Save.SAV");
        let config = f.dir.join("Config.ini");
        let log = f.dir.join("Play.log");
        let data = f.dir.join("Data.dat");
        let sibling = f.dir.join("Keep.arc");
        for (path, body) in [
            (&save, &b"save"[..]),
            (&config, &b"config"[..]),
            (&log, b"log"),
            (&data, b"data"),
            (&sibling, b"keep"),
        ] {
            fs::write(path, body).unwrap();
        }
        assert_eq!(f.delete(r"\??\C:\RESOURCES\save.sav", 0), status::SUCCESS);
        assert!(!save.exists());
        assert!(config.exists() && log.exists() && data.exists() && sibling.exists());

        let root = f.open(r"C:\resources", READ, 0);
        assert_eq!(f.delete("CONFIG.INI", root), status::SUCCESS);
        assert!(!config.exists());
        assert_eq!(f.delete(r"C:\resources\data.dat", 0), status::SUCCESS);
        assert!(!data.exists());
        assert_eq!(f.delete("play.log", root), status::SUCCESS);
        assert!(!log.exists());
        assert!(sibling.exists());

        assert_eq!(
            f.delete(r"C:\resources\save.sav", 0),
            status::OBJECT_NAME_NOT_FOUND
        );
        assert!(f.nt.files.contains_key(&root));
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_file_keeps_rooted_scope_and_rejects_links_and_replaced_parents() {
        let mut f = Fixture::new();
        let real = f.dir.join("Save.sav");
        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(&real, b"real save").unwrap();
        fs::write(outside.join("Save.sav"), b"decoy").unwrap();
        let root = f.open(r"C:\resources", READ, 0);
        fs::rename(&f.dir, f.dir.with_file_name("Renamed")).unwrap();
        symlink(&outside, &f.dir).unwrap();

        assert_eq!(f.delete("SAVE.SAV", root), status::SUCCESS);
        assert!(fs::read(f.dir.with_file_name("Renamed/Save.sav")).is_err());
        assert_eq!(fs::read(outside.join("Save.sav")).unwrap(), b"decoy");

        fs::write(f.dir.with_file_name("Renamed/Next.ini"), b"next").unwrap();
        assert!(matches!(
            f.delete(r"C:\resources\Next.ini", 0),
            ACCESS_DENIED | status::OBJECT_PATH_NOT_FOUND
        ));
        assert!(f.dir.with_file_name("Renamed/Next.ini").exists());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_file_rejects_distribution_dirs_links_drives_and_unsupported_names() {
        let mut f = Fixture::new();
        let config = f.dir.join("Config.ini");
        let asset = f.dir.join("Asset.arc");
        let folder = f.dir.join("Folder.sav");
        let outside = f.root.join("Outside");
        fs::write(&config, b"config").unwrap();
        fs::write(&asset, b"asset").unwrap();
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Target.sav"), b"outside").unwrap();
        symlink(outside.join("Target.sav"), f.dir.join("Link.sav")).unwrap();
        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        fs::write(f.dist.join("Pack/ReadOnly.sav"), b"readonly").unwrap();
        fs::write(f.dist.join("Shared.sav"), b"shared").unwrap();

        let root = f.open(r"C:\resources", READ, 0);
        let root_file = f.open(r"C:\resources\config.ini", READ, 0);
        let dist_root = f.open(r"C:\windows\system32\pack", READ, 0);

        assert_eq!(f.call("NtDeleteFile", &[0]), status::ACCESS_VIOLATION);
        f.set_attributes("config.ini", 0);
        f.memory.write(0x2000, &40u32.to_le_bytes()).unwrap();
        assert_eq!(f.call("NtDeleteFile", &[0x2000]), status::INVALID_PARAMETER);

        let unmapped_drive = format!(r"{}:\Data.SAV", 'Z');
        for (name, root, expected) in [
            (r"C:\resources\asset.arc", 0, status::NOT_IMPLEMENTED),
            ("folder.sav", root, ACCESS_DENIED),
            ("link.sav", root, ACCESS_DENIED),
            ("missing.sav", root, status::OBJECT_NAME_NOT_FOUND),
            (r"C:\windows\system32\pack\readonly.sav", 0, ACCESS_DENIED),
            ("readonly.sav", dist_root, ACCESS_DENIED),
            ("shared.sav", 0, ACCESS_DENIED),
            (unmapped_drive.as_str(), 0, status::OBJECT_NAME_INVALID),
            (r"..\Outside\Target.sav", root, status::OBJECT_NAME_INVALID),
            ("config.ini", root_file, status::OBJECT_TYPE_MISMATCH),
            (r"C:\resources\config.ini\", 0, ACCESS_DENIED),
            ("config.ini", u64::MAX - 1, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.delete(name, root), expected);
            assert!(config.exists());
            assert!(asset.exists());
            assert!(folder.is_dir());
            assert!(f.dir.join("Link.sav").symlink_metadata().is_ok());
            assert_eq!(fs::read(outside.join("Target.sav")).unwrap(), b"outside");
            assert_eq!(
                fs::read(f.dist.join("Pack/ReadOnly.sav")).unwrap(),
                b"readonly"
            );
            assert_eq!(fs::read(f.dist.join("Shared.sav")).unwrap(), b"shared");
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn rename_file_moves_authorized_save_data_and_preserves_identity() {
        let mut f = Fixture::new();
        let old = f.dir.join("Old.sav");
        let new = f.dir.join("New.sav");
        fs::write(&old, b"save-data").unwrap();
        let delete = 0x0001_0000u64;
        let handle = f.open(r"C:\resources\old.sav", READ | 0x4000_0000 | delete, 0);
        f.memory.write(IO, &[0xa4; 16]).unwrap();
        assert_eq!(
            f.rename(handle, 0, 0, r"C:\resources\New.sav"),
            status::SUCCESS
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(!old.exists());
        assert_eq!(fs::read(&new).unwrap(), b"save-data");
        assert!(f.nt.files.contains_key(&handle));

        let config = f.dir.join("Config.ini");
        let existing = f.dir.join("Existing.ini");
        fs::write(&config, b"config").unwrap();
        fs::write(&existing, b"old").unwrap();
        let root = f.open(r"C:\resources", READ, 0);
        let config_handle = f.open(r"C:\resources\config.ini", READ | 0x4000_0000 | delete, 0);
        f.memory.write(IO, &[0xb5; 16]).unwrap();
        assert_eq!(
            f.rename(config_handle, 0, root, "existing.ini"),
            0xc000_0035
        );
        assert_eq!(f.get::<16>(IO), [0xb5; 16]);
        assert_eq!(fs::read(&existing).unwrap(), b"old");
        assert_eq!(fs::read(&config).unwrap(), b"config");
        assert_eq!(
            f.rename(config_handle, 1, root, "existing.ini"),
            status::SUCCESS
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(!config.exists());
        assert_eq!(fs::read(&existing).unwrap(), b"config");

        let log = f.dir.join("Play.log");
        let moved = f.dir.join("Moved.log");
        fs::write(&log, b"log").unwrap();
        let log_handle = f.open(r"C:\resources\play.log", READ | 0x4000_0000 | delete, 0);
        assert_eq!(f.rename(log_handle, 0, root, "Moved.log"), status::SUCCESS);
        assert_eq!(fs::read(&moved).unwrap(), b"log");
        assert!(!log.exists());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn rename_file_rejects_unauthorized_modes_scopes_and_targets() {
        let mut f = Fixture::new();
        let config = f.dir.join("Config.ini");
        let asset = f.dir.join("Asset.arc");
        fs::write(&config, b"config").unwrap();
        fs::write(&asset, b"asset").unwrap();
        let delete = 0x0001_0000u64;
        let read_only = f.open(r"C:\resources\config.ini", READ, 0);
        let write_without_delete = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        let append_only = f.open(r"C:\resources\config.ini", 4, 0);
        let unscoped = f.open(r"C:\resources\config.ini", READ | 0x4000_0000 | delete, 0);
        f.nt.file_scopes.remove(&unscoped);
        let distribution = f.open(r"C:\resources\config.ini", READ | 0x4000_0000 | delete, 0);
        f.nt.file_scopes
            .insert(distribution, scoped_paths::Scope::Distribution);
        let asynchronous = f.create_open_existing(r"C:\resources\config.ini", 0);
        fs::create_dir(f.dir.join("Store.sav")).unwrap();
        let directory = f.open(r"C:\resources\store.sav", READ | delete, 0);
        let closed = f.open(r"C:\resources\config.ini", READ | 0x4000_0000 | delete, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);

        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for (handle, expected) in [
            (read_only, ACCESS_DENIED),
            (write_without_delete, ACCESS_DENIED),
            (append_only, ACCESS_DENIED),
            (unscoped, ACCESS_DENIED),
            (distribution, ACCESS_DENIED),
            (asynchronous, ACCESS_DENIED),
            (directory, status::NOT_IMPLEMENTED),
            (closed, status::INVALID_HANDLE),
            (0, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.rename(handle, 0, 0, r"C:\resources\New.sav"), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert_eq!(fs::read(&config).unwrap(), b"config");
            assert_eq!(fs::read(&asset).unwrap(), b"asset");
            assert!(!f.dir.join("New.sav").exists());
        }

        let source = f.open(r"C:\resources\config.ini", READ | 0x4000_0000 | delete, 0);
        let root = f.open(r"C:\resources", READ, 0);
        let root_file = f.open(r"C:\resources\config.ini", READ, 0);
        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        fs::write(f.dist.join("Pack/ReadOnly.sav"), b"readonly").unwrap();
        fs::write(f.dist.join("Shared.sav"), b"shared").unwrap();
        let dist_root = f.open(r"C:\windows\system32\pack", READ, 0);
        fs::create_dir(f.dir.join("Folder.sav")).unwrap();
        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Target.sav"), b"outside").unwrap();
        symlink(outside.join("Target.sav"), f.dir.join("Link.sav")).unwrap();
        let unmapped_drive = format!(r"{}:\Data.SAV", 'Z');
        f.memory.write(IO, &[0xfe; 16]).unwrap();

        for (target, root, expected) in [
            (
                r"C:\windows\system32\pack\new.sav".to_string(),
                0,
                ACCESS_DENIED,
            ),
            ("new.sav".to_string(), dist_root, ACCESS_DENIED),
            ("shared.sav".to_string(), 0, ACCESS_DENIED),
            ("folder.sav".to_string(), root, ACCESS_DENIED),
            ("link.sav".to_string(), root, ACCESS_DENIED),
            (
                r"..\Outside\Target.sav".to_string(),
                root,
                status::OBJECT_NAME_INVALID,
            ),
            (unmapped_drive.clone(), 0, status::OBJECT_NAME_INVALID),
            (
                r"C:\resources\Missing\New.sav".to_string(),
                0,
                status::OBJECT_PATH_NOT_FOUND,
            ),
            (
                "config.ini".to_string(),
                root_file,
                status::OBJECT_TYPE_MISMATCH,
            ),
            ("new.sav".to_string(), u64::MAX - 1, status::INVALID_HANDLE),
            ("unrooted.sav".to_string(), 0, status::NOT_IMPLEMENTED),
            (r"C:\resources\New.sav\".to_string(), 0, ACCESS_DENIED),
        ] {
            assert_eq!(f.rename(source, 1, root, &target), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert_eq!(fs::read(&config).unwrap(), b"config");
            assert_eq!(fs::read(&asset).unwrap(), b"asset");
            assert!(f.dir.join("Store.sav").is_dir());
            assert!(f.dir.join("Folder.sav").is_dir());
            assert!(f.dir.join("Link.sav").symlink_metadata().is_ok());
            assert_eq!(fs::read(outside.join("Target.sav")).unwrap(), b"outside");
            assert_eq!(
                fs::read(f.dist.join("Pack/ReadOnly.sav")).unwrap(),
                b"readonly"
            );
            assert_eq!(fs::read(f.dist.join("Shared.sav")).unwrap(), b"shared");
            assert!(!f.dir.join("New.sav").exists());
            assert!(!f.dir.join("New.arc").exists());
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn rename_file_validates_inputs_before_moving() {
        let mut f = Fixture::new();
        let old = f.dir.join("Old.sav");
        let new = f.dir.join("New.sav");
        fs::write(&old, b"save").unwrap();
        let delete = 0x0001_0000u64;
        let handle = f.open(r"C:\resources\old.sav", READ | 0x4000_0000 | delete, 0);
        let input = 0x3100;
        let length = f.rename_bytes(input, 0, 0, r"C:\resources\New.sav");
        f.memory.write(IO, &[0x91; 16]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        for (io, buffer, len) in [
            (0, input, length),
            (IO, 0, length),
            (0x3ffc, input, length),
            (0x2ffc, input, length),
            (IO, 0x3ffc, length),
            (IO, u64::MAX - 4, length),
            (IO, input, 19),
        ] {
            let expected = if len < 20 {
                status::INVALID_PARAMETER_3
            } else {
                status::ACCESS_VIOLATION
            };
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[handle, io, buffer, len, u64::from(RENAME)]
                ),
                expected
            );
            assert_eq!(f.get::<16>(IO), [0x91; 16]);
            assert_eq!(fs::read(&old).unwrap(), b"save");
            assert!(!new.exists());
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[handle, IO, IO + 8, length, u64::from(RENAME)]
            ),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0x91; 16]);
        assert_eq!(fs::read(&old).unwrap(), b"save");

        let header = 0x2500;
        let _ = f.rename_bytes(header, 0, 0, r"C:\resources\New.sav");
        for (name_len, length, expected) in [
            (0u32, 24u64, status::INVALID_PARAMETER),
            (3, 24, status::INVALID_PARAMETER),
            (6, 24, status::INVALID_PARAMETER),
        ] {
            f.memory
                .write(header + 16, &name_len.to_le_bytes())
                .unwrap();
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[handle, IO, header, length, u64::from(RENAME)]
                ),
                expected
            );
            assert_eq!(f.get::<16>(IO), [0x91; 16]);
            assert_eq!(fs::read(&old).unwrap(), b"save");
            assert!(!new.exists());
        }
        let _ = f.rename_bytes(header, 0, 0, r"C:\resources\New.sav");
        f.memory.write(header + 16, &2u32.to_le_bytes()).unwrap();
        f.memory
            .write(header + 20, &0xd800u16.to_le_bytes())
            .unwrap();
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[handle, IO, header, 24, u64::from(RENAME)]
            ),
            status::OBJECT_NAME_INVALID
        );
        assert_eq!(f.get::<16>(IO), [0x91; 16]);
        assert_eq!(fs::read(&old).unwrap(), b"save");
        assert!(!new.exists());

        // Input need only be readable.
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[handle, IO, input, length, u64::from(RENAME)]
            ),
            status::SUCCESS
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(!old.exists());
        assert_eq!(fs::read(&new).unwrap(), b"save");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn rename_file_refuses_a_replaced_source_path() {
        let mut f = Fixture::new();
        let old = f.dir.join("Old.sav");
        fs::write(&old, b"original").unwrap();
        let delete = 0x0001_0000u64;
        let handle = f.open(r"C:\resources\old.sav", READ | 0x4000_0000 | delete, 0);
        fs::remove_file(&old).unwrap();
        fs::write(&old, b"replacement").unwrap();
        f.memory.write(IO, &[0xc6; 16]).unwrap();
        assert_eq!(
            f.rename(handle, 0, 0, r"C:\resources\New.sav"),
            status::OBJECT_NAME_NOT_FOUND
        );
        assert_eq!(f.get::<16>(IO), [0xc6; 16]);
        assert_eq!(fs::read(&old).unwrap(), b"replacement");
        assert!(!f.dir.join("New.sav").exists());

        let keep = f.dir.join("Keep.sav");
        fs::write(&keep, b"keep").unwrap();
        let keep_handle = f.open(r"C:\resources\keep.sav", READ | 0x4000_0000 | delete, 0);
        let root = f.open(r"C:\resources", READ, 0);
        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Keep.sav"), b"decoy").unwrap();
        fs::rename(&f.dir, f.dir.with_file_name("Renamed")).unwrap();
        symlink(&outside, &f.dir).unwrap();
        f.memory.write(IO, &[0xd7; 16]).unwrap();
        let result = f.rename(keep_handle, 0, root, "Moved.sav");
        assert!(matches!(
            result,
            ACCESS_DENIED | status::OBJECT_PATH_NOT_FOUND
        ));
        assert_eq!(f.get::<16>(IO), [0xd7; 16]);
        assert_eq!(
            fs::read(f.dir.with_file_name("Renamed/Keep.sav")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(outside.join("Keep.sav")).unwrap(), b"decoy");
        assert!(!f.dir.with_file_name("Renamed/Moved.sav").exists());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_on_close_removes_marked_save_data_on_close() {
        let mut f = Fixture::new();
        let save = f.dir.join("Save.sav");
        let data = f.dir.join("Data.dat");
        let keep = f.dir.join("Keep.ini");
        let sibling = f.dir.join("Sibling.arc");
        for (path, body) in [
            (&save, &b"save"[..]),
            (&data, b"data"),
            (&keep, b"keep"),
            (&sibling, b"sibling"),
        ] {
            fs::write(path, body).unwrap();
        }
        let delete = 0x0001_0000u64;
        let access = READ | 0x4000_0000 | delete;
        let save_handle = f.open(r"C:\resources\save.sav", access, 0);
        f.memory.write(IO, &[0xa4; 16]).unwrap();
        assert_eq!(f.disposition(save_handle, false, 1), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(save.exists());
        assert_eq!(f.call("NtClose", &[save_handle]), status::SUCCESS);
        assert!(!save.exists());
        assert!(sibling.exists());

        let data_handle = f.open(r"C:\resources\data.dat", access, 0);
        f.memory.write(IO, &[0xb5; 16]).unwrap();
        assert_eq!(f.disposition(data_handle, true, 1), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(data.exists());
        assert_eq!(f.call("NtClose", &[data_handle]), status::SUCCESS);
        assert!(!data.exists());

        let keep_handle = f.open(r"C:\resources\keep.ini", access, 0);
        assert_eq!(f.disposition(keep_handle, false, 1), status::SUCCESS);
        assert_eq!(f.disposition(keep_handle, false, 0), status::SUCCESS);
        assert_eq!(f.call("NtClose", &[keep_handle]), status::SUCCESS);
        assert!(keep.exists());
        assert_eq!(fs::read(&keep).unwrap(), b"keep");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_on_close_rejects_unauthorized_and_shared_handles() {
        let mut f = Fixture::new();
        let config = f.dir.join("Config.ini");
        let asset = f.dir.join("Asset.arc");
        fs::write(&config, b"config").unwrap();
        fs::write(&asset, b"asset").unwrap();
        let delete = 0x0001_0000u64;
        let access = READ | 0x4000_0000 | delete;
        let read_only = f.open(r"C:\resources\config.ini", READ, 0);
        let write_without_delete = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        let append_only = f.open(r"C:\resources\config.ini", 4, 0);
        let unscoped = f.open(r"C:\resources\config.ini", access, 0);
        f.nt.file_scopes.remove(&unscoped);
        let distribution = f.open(r"C:\resources\config.ini", access, 0);
        f.nt.file_scopes
            .insert(distribution, scoped_paths::Scope::Distribution);
        let asynchronous = f.create_open_existing(r"C:\resources\config.ini", 0);
        fs::create_dir(f.dir.join("Store.sav")).unwrap();
        let _directory = f.open(r"C:\resources\store.sav", READ | delete, 0);
        let closed = f.open(r"C:\resources\config.ini", access, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);

        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for (handle, expected) in [
            (read_only, ACCESS_DENIED),
            (write_without_delete, ACCESS_DENIED),
            (append_only, ACCESS_DENIED),
            (unscoped, ACCESS_DENIED),
            (distribution, ACCESS_DENIED),
            (asynchronous, ACCESS_DENIED),
            (closed, status::INVALID_HANDLE),
            (0, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.disposition(handle, false, 1), expected);
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert_eq!(fs::read(&config).unwrap(), b"config");
            assert_eq!(fs::read(&asset).unwrap(), b"asset");
        }

        let first = f.open(r"C:\resources\config.ini", access, 0);
        let second = f.open(r"C:\resources\config.ini", access, 0);
        f.memory.write(IO, &[0xfe; 16]).unwrap();
        assert_eq!(f.disposition(first, false, 1), status::NOT_IMPLEMENTED);
        assert_eq!(f.disposition(second, false, 1), status::NOT_IMPLEMENTED);
        assert_eq!(f.disposition(first, true, 1), status::NOT_IMPLEMENTED);
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        assert_eq!(f.call("NtClose", &[first]), status::SUCCESS);
        assert_eq!(f.call("NtClose", &[second]), status::SUCCESS);
        assert!(config.exists());

        let extended = f.open(r"C:\resources\config.ini", access, 0);
        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for flags in [2u32, 0x10] {
            assert_eq!(
                f.disposition(extended, true, flags),
                status::NOT_IMPLEMENTED
            );
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert!(config.exists());
        }
        let input = 0x2360;
        f.memory.write(input, &[1, 0, 0, 0]).unwrap();
        for (class, length) in [(DISPOSITION, 0u64), (DISPOSITION_EXTENDED, 3)] {
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[extended, IO, input, length, u64::from(class)]
                ),
                status::INVALID_PARAMETER_3
            );
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert!(config.exists());
        }
        for (io, buffer) in [
            (0, input),
            (IO, 0),
            (0x3ffc, input),
            (IO, 0x4000),
            (IO, u64::MAX),
        ] {
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[extended, io, buffer, 1, u64::from(DISPOSITION)]
                ),
                status::ACCESS_VIOLATION
            );
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            assert!(config.exists());
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[extended, IO, IO + 15, 1, u64::from(DISPOSITION)]
            ),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        assert_eq!(f.call("NtClose", &[extended]), status::SUCCESS);
        assert!(config.exists());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_on_close_keeps_replaced_paths() {
        let mut f = Fixture::new();
        let old = f.dir.join("Old.sav");
        fs::write(&old, b"original").unwrap();
        let delete = 0x0001_0000u64;
        let access = READ | 0x4000_0000 | delete;
        let handle = f.open(r"C:\resources\old.sav", access, 0);
        assert_eq!(f.disposition(handle, false, 1), status::SUCCESS);
        fs::remove_file(&old).unwrap();
        fs::write(&old, b"replacement").unwrap();
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert_eq!(fs::read(&old).unwrap(), b"replacement");

        let keep = f.dir.join("Keep.sav");
        fs::write(&keep, b"keep").unwrap();
        let keep_handle = f.open(r"C:\resources\keep.sav", access, 0);
        assert_eq!(f.disposition(keep_handle, false, 1), status::SUCCESS);
        let outside = f.root.join("Outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Keep.sav"), b"decoy").unwrap();
        fs::rename(&f.dir, f.dir.with_file_name("Renamed")).unwrap();
        symlink(&outside, &f.dir).unwrap();
        assert_eq!(f.call("NtClose", &[keep_handle]), status::SUCCESS);
        assert_eq!(
            fs::read(f.dir.with_file_name("Renamed/Keep.sav")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(outside.join("Keep.sav")).unwrap(), b"decoy");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn basic_information_updates_supported_timestamps_and_attributes() {
        let mut f = Fixture::new();
        let path = f.dir.join("Save.sav");
        fs::write(&path, b"save").unwrap();
        let handle = f.open(r"C:\resources\save.sav", READ | 0x100, 0);
        let access = filetime(1_700_000_000, 0);
        let write = filetime(1_700_000_100, 0);
        f.memory.write(IO, &[0xa9; 16]).unwrap();
        assert_eq!(f.basic(handle, 0, access, write, -1, 0), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.atime(), 1_700_000_000);
        assert_eq!(meta.mtime(), 1_700_000_100);
        assert!(meta.permissions().mode() & 0o200 != 0);

        f.memory.write(IO, &[0xba; 16]).unwrap();
        assert_eq!(f.basic(handle, 0, 0, 0, 0, 1), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o222, 0);
        assert_eq!(f.query(handle, 40, BASIC), status::SUCCESS);
        assert!(f.word(RESULT + 32) & 0x1 != 0);
        assert!(f.word(RESULT + 32) & 0x20 != 0);

        assert_eq!(f.basic(handle, -1, -1, -1, -1, 0x80), status::SUCCESS);
        let meta = fs::metadata(&path).unwrap();
        assert!(meta.permissions().mode() & 0o200 != 0);
        assert_eq!(
            f.basic(handle, 0, filetime(1_700_000_200, 0), -1, 0, 0),
            status::SUCCESS
        );
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.atime(), 1_700_000_200);
        assert_eq!(meta.mtime(), 1_700_000_100);
        assert_eq!(fs::read(&path).unwrap(), b"save");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn basic_information_rejects_unsupported_access_attributes_and_memory() {
        let mut f = Fixture::new();
        let config = f.dir.join("Config.ini");
        let asset = f.dir.join("Asset.arc");
        fs::write(&config, b"config").unwrap();
        fs::write(&asset, b"asset").unwrap();
        let access = READ | 0x4000_0000;
        let readable = f.open(r"C:\resources\config.ini", READ, 0);
        let data_only = f.open(r"C:\resources\config.ini", 2, 0);
        let append_only = f.open(r"C:\resources\config.ini", 4, 0);
        let unscoped = f.open(r"C:\resources\config.ini", access, 0);
        f.nt.file_scopes.remove(&unscoped);
        let distribution = f.open(r"C:\resources\config.ini", access, 0);
        f.nt.file_scopes
            .insert(distribution, scoped_paths::Scope::Distribution);
        let no_buffering = f.open_with_options(r"C:\resources\config.ini", access, 0, 0x28);
        let asynchronous = f.create_open_existing(r"C:\resources\config.ini", 0);
        let unsupported = f.open(r"C:\resources\asset.arc", access, 0);
        fs::create_dir(f.dir.join("Store.sav")).unwrap();
        let directory = f.open(r"C:\resources\store.sav", READ | 0x100, 0);
        let closed = f.open(r"C:\resources\config.ini", access, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);
        let valid = f.open(r"C:\resources\config.ini", access, 0);

        let start = fs::metadata(&config).unwrap();
        let first = filetime(1_700_000_000, 0);
        let second = filetime(1_700_000_100, 0);
        f.memory.write(IO, &[0xfe; 16]).unwrap();
        for (handle, creation, access_time, write_time, change, attributes, expected) in [
            (readable, 0, first, second, 0, 0, ACCESS_DENIED),
            (data_only, 0, first, second, 0, 0, ACCESS_DENIED),
            (append_only, 0, first, second, 0, 0, ACCESS_DENIED),
            (unscoped, 0, first, second, 0, 0, ACCESS_DENIED),
            (distribution, 0, first, second, 0, 0, ACCESS_DENIED),
            (
                no_buffering,
                0,
                first,
                second,
                0,
                0,
                status::NOT_IMPLEMENTED,
            ),
            (
                asynchronous,
                0,
                first,
                second,
                0,
                0,
                status::NOT_IMPLEMENTED,
            ),
            (unsupported, 0, first, second, 0, 0, status::NOT_IMPLEMENTED),
            (directory, 0, first, second, 0, 0, status::NOT_IMPLEMENTED),
            (closed, 0, first, second, 0, 0, status::INVALID_HANDLE),
            (0, 0, first, second, 0, 0, status::INVALID_HANDLE),
            (valid, first, 0, 0, 0, 0, status::NOT_IMPLEMENTED),
            (valid, 0, 0, 0, first, 0, status::NOT_IMPLEMENTED),
            (valid, 0, 0, 0, 0, 0x2, status::NOT_IMPLEMENTED),
            (valid, 0, 0, 0, 0, 0x4, status::NOT_IMPLEMENTED),
            (valid, 0, -5, 0, 0, 0, status::INVALID_PARAMETER),
            (valid, 0, i64::MAX, 0, 0, 0, status::INVALID_PARAMETER),
        ] {
            assert_eq!(
                f.basic(
                    handle,
                    creation,
                    access_time,
                    write_time,
                    change,
                    attributes
                ),
                expected
            );
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            let meta = fs::metadata(&config).unwrap();
            assert_eq!(meta.mtime(), start.mtime());
            assert_eq!(meta.permissions().mode(), start.permissions().mode());
            assert_eq!(meta.len(), 6);
        }

        let input = 0x2500;
        f.memory.write(input, &[0u8; 40]).unwrap();
        for (io, buffer, length) in [
            (0, input, 40u64),
            (IO, 0, 40),
            (0x3ffc, input, 40),
            (IO, 0x3ffc, 40),
            (IO, u64::MAX - 4, 40),
            (IO, input, 39),
        ] {
            let expected = if length < 40 {
                status::INVALID_PARAMETER_3
            } else {
                status::ACCESS_VIOLATION
            };
            assert_eq!(
                f.call(
                    "NtSetInformationFile",
                    &[valid, io, buffer, length, u64::from(BASIC)]
                ),
                expected
            );
            assert_eq!(f.get::<16>(IO), [0xfe; 16]);
            let meta = fs::metadata(&config).unwrap();
            assert_eq!(meta.mtime(), start.mtime());
            assert_eq!(meta.permissions().mode(), start.permissions().mode());
        }
        assert_eq!(
            f.call(
                "NtSetInformationFile",
                &[valid, IO, IO + 8, 40, u64::from(BASIC)]
            ),
            status::INVALID_PARAMETER
        );
        assert_eq!(f.get::<16>(IO), [0xfe; 16]);
        let meta = fs::metadata(&config).unwrap();
        assert_eq!(meta.mtime(), start.mtime());
        assert_eq!(meta.permissions().mode(), start.permissions().mode());
        assert_eq!(f.call("NtClose", &[valid]), status::SUCCESS);
        assert_eq!(f.basic(valid, 0, first, 0, 0, 0), status::INVALID_HANDLE);
        assert_eq!(fs::read(&config).unwrap(), b"config");
        assert_eq!(fs::read(&asset).unwrap(), b"asset");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn create_directory_handles_scoped_and_rejects_conflicts() {
        let mut f = Fixture::new();
        let access = READ | 0x4000_0000;
        let options = 0x21;
        let (status, handle) = f.create_with_options(r"C:\resources\NewDir", access, 2, options);
        assert_eq!(status, status::SUCCESS);
        assert!(f.dir.join("NewDir").is_dir());
        assert_ne!(handle, 0);
        assert_eq!(f.query(handle, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.get::<2>(RESULT + 20), [0, 1]);

        let existing = f.open_with_options(r"C:\resources\newdir", READ, 0, options);
        assert_ne!(existing, 0);
        assert_eq!(f.query(existing, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.get::<2>(RESULT + 20), [0, 1]);

        let (status, _) = f.create_with_options(r"C:\resources\NewDir", access, 2, options);
        assert_eq!(status, 0xc000_0035);
        let (status, open_if) = f.create_with_options(r"C:\resources\NewDir", access, 3, options);
        assert_eq!(status, status::SUCCESS);
        assert_ne!(open_if, 0);

        let (status, trailing) =
            f.create_with_options("C:\\resources\\Trailing\\", access, 2, options);
        assert_eq!(status, status::SUCCESS);
        assert_ne!(trailing, 0);
        assert!(f.dir.join("Trailing").is_dir());

        fs::write(f.dir.join("Config.ini"), b"config").unwrap();
        let (status, _) = f.create_with_options(r"C:\resources\Config.ini", access, 3, options);
        assert_eq!(status, ACCESS_DENIED);
        let (status, _) = f.create_with_options(r"C:\resources\Missing", READ, 1, options);
        assert_eq!(status, status::OBJECT_NAME_NOT_FOUND);
        let (status, _) = f.create_with_options(r"C:\resources\Overwrite", access, 5, options);
        assert_eq!(status, ACCESS_DENIED);
        assert!(!f.dir.join("Overwrite").exists());

        let (status, plain) = f.create_with_options(r"C:\resources\NewFile.sav", access, 2, 0x20);
        assert_eq!(status, status::SUCCESS);
        assert_ne!(plain, 0);
        assert!(f.dir.join("NewFile.sav").is_file());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_on_close_create_option_requires_access_and_removes_prefix_files() {
        let mut f = Fixture::new();
        let access = READ | 0x4000_0000 | 0x0001_0000;
        let options = 0x1020;
        let (status, handle) =
            f.create_with_options(r"C:\resources\Created.sav", access, 2, options);
        assert_eq!(status, status::SUCCESS);
        let created = f.dir.join("Created.sav");
        assert!(created.is_file());
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert!(!created.exists());

        let scratch = f.dir.join("Scratch.tmp");
        fs::write(&scratch, b"temp").unwrap();
        let (status, handle) =
            f.create_with_options(r"C:\resources\Scratch.tmp", access, 1, options);
        assert_eq!(status, status::SUCCESS);
        assert!(scratch.is_file());
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert!(!scratch.exists());

        let (status, _) =
            f.create_with_options(r"C:\resources\Denied.sav", READ | 0x4000_0000, 2, options);
        assert_eq!(status, ACCESS_DENIED);
        assert!(!f.dir.join("Denied.sav").exists());

        let (status, _) = f.create_with_options(r"C:\resources\DirCombo", access, 2, 0x1021);
        assert_eq!(status, ACCESS_DENIED);
        assert!(!f.dir.join("DirCombo").exists());

        fs::create_dir(f.dir.join("Folder.tmp")).unwrap();
        let (status, _) =
            f.create_with_options(r"C:\resources\Folder.tmp", READ | 0x0001_0000, 1, options);
        assert_eq!(status, status::NOT_IMPLEMENTED);
        assert!(f.dir.join("Folder.tmp").is_dir());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn delete_on_close_removes_empty_directories_and_rejects_nonempty() {
        let mut f = Fixture::new();
        let delete = 0x0001_0000u64;
        let access = READ | delete;
        let dir = f.dir.join("SaveData");
        fs::create_dir(&dir).unwrap();
        let handle = f.open(r"C:\resources\SaveData", access, 0);
        f.memory.write(IO, &[0xa1; 16]).unwrap();
        assert_eq!(f.disposition(handle, false, 1), status::SUCCESS);
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert!(dir.is_dir());
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert!(!dir.exists());

        let extended_dir = f.dir.join("ExtDir");
        fs::create_dir(&extended_dir).unwrap();
        let extended = f.open(r"C:\resources\ExtDir", access, 0);
        assert_eq!(f.disposition(extended, true, 1), status::SUCCESS);
        assert_eq!(f.call("NtClose", &[extended]), status::SUCCESS);
        assert!(!extended_dir.exists());

        let keep = f.dir.join("KeepDir");
        fs::create_dir(&keep).unwrap();
        let keep_handle = f.open(r"C:\resources\KeepDir", access, 0);
        assert_eq!(f.disposition(keep_handle, false, 1), status::SUCCESS);
        assert_eq!(f.disposition(keep_handle, false, 0), status::SUCCESS);
        assert_eq!(f.call("NtClose", &[keep_handle]), status::SUCCESS);
        assert!(keep.is_dir());

        let full = f.dir.join("FullDir");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("Child.sav"), b"child").unwrap();
        let full_handle = f.open(r"C:\resources\FullDir", access, 0);
        f.memory.write(IO, &[0xab; 16]).unwrap();
        assert_eq!(f.disposition(full_handle, false, 1), DIRECTORY_NOT_EMPTY);
        assert_eq!(f.get::<16>(IO), [0xab; 16]);
        assert_eq!(f.call("NtClose", &[full_handle]), status::SUCCESS);
        assert!(full.is_dir());
        assert_eq!(fs::read(full.join("Child.sav")).unwrap(), b"child");

        let read_only = f.open(r"C:\resources\KeepDir", READ, 0);
        assert_eq!(f.disposition(read_only, false, 1), ACCESS_DENIED);
        assert_eq!(f.call("NtClose", &[read_only]), status::SUCCESS);
        let first = f.open(r"C:\resources\KeepDir", access, 0);
        let second = f.open(r"C:\resources\KeepDir", access, 0);
        assert_eq!(f.disposition(first, false, 1), status::NOT_IMPLEMENTED);
        assert_eq!(f.call("NtClose", &[first]), status::SUCCESS);
        assert_eq!(f.call("NtClose", &[second]), status::SUCCESS);
        assert!(keep.is_dir());

        fs::create_dir_all(f.dist.join("Pack")).unwrap();
        let dist = f.open(r"C:\windows\system32\pack", access, 0);
        assert_eq!(f.disposition(dist, false, 1), ACCESS_DENIED);
        assert_eq!(f.call("NtClose", &[dist]), status::SUCCESS);
        assert!(f.dist.join("Pack").is_dir());

        let swap = f.dir.join("SwapDir");
        fs::create_dir(&swap).unwrap();
        let swap_handle = f.open(r"C:\resources\SwapDir", access, 0);
        assert_eq!(f.disposition(swap_handle, false, 1), status::SUCCESS);
        fs::remove_dir(&swap).unwrap();
        fs::create_dir(&swap).unwrap();
        assert_eq!(f.call("NtClose", &[swap_handle]), status::SUCCESS);
        assert!(swap.is_dir());
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn game_root_serves_read_only_assets_without_mutating_them() {
        let mut f = Fixture::new();
        let game = f.root.join("Game");
        fs::create_dir_all(game.join("Assets")).unwrap();
        fs::write(game.join("Assets/Data.arc"), b"asset-data").unwrap();
        fs::write(game.join("Config.ini"), b"game-config").unwrap();
        fs::write(game.join("Write.ini"), b"write-data").unwrap();
        fs::create_dir_all(game.join("Windows/System32")).unwrap();
        fs::write(game.join("Windows/System32/Fake.dll"), b"fake").unwrap();
        f.nt.set_game_root(game.clone());

        let arc = f.open(r"C:\Assets\Data.arc", READ, 0);
        assert_eq!(f.query(arc, 128, NAME), status::SUCCESS);
        assert_eq!(f.name(), r"\Assets\Data.arc");
        assert_eq!(
            f.call("NtReadFile", &[arc, 0, 0, 0, IO, RESULT, 10, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<10>(RESULT), *b"asset-data");

        let dir = f.open(r"C:\Assets", READ, 0);
        assert_eq!(f.query(dir, 24, STANDARD), status::SUCCESS);
        assert_eq!(f.get::<2>(RESULT + 20), [0, 1]);
        let child = f.open("data.arc", READ, dir);
        assert_eq!(
            f.call("NtReadFile", &[child, 0, 0, 0, IO, RESULT, 10, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<10>(RESULT), *b"asset-data");

        let config = f.open(r"C:\Config.ini", READ | 0x0001_0000, 0);
        f.memory.write(IO, &[0xaa; 16]).unwrap();
        assert_eq!(
            f.call("NtWriteFile", &[config, 0, 0, 0, IO, 0x3100, 1, 0, 0]),
            ACCESS_DENIED
        );
        assert_eq!(f.get::<16>(IO), [0xaa; 16]);
        assert_eq!(f.disposition(config, false, 1), ACCESS_DENIED);
        assert_eq!(fget_config_prefix(&mut f), b"prefix-config");

        let drive = f.dir.parent().unwrap().to_path_buf();
        f.set_attributes(r"C:\Write.ini", 0);
        f.memory.write(IO, &[0xee; 16]).unwrap();
        assert_eq!(
            f.call(
                "NtOpenFile",
                &[0x2080, READ | 0x4000_0000, 0x2000, IO, 0, 0x20]
            ),
            status::SUCCESS
        );
        assert_eq!(fs::read(drive.join("Write.ini")).unwrap(), b"write-data");
        assert_eq!(fs::read(game.join("Write.ini")).unwrap(), b"write-data");
        let handle = f.qword(0x2080);
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);

        f.set_attributes(r"C:\windows\system32\Fake.dll", 0);
        f.memory.write(IO, &[0; 16]).unwrap();
        assert!(matches!(
            f.call("NtOpenFile", &[0x2080, READ, 0x2000, IO, 0, 0x20]),
            status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND
        ));
    }

    fn fget_config_prefix(f: &mut Fixture) -> Vec<u8> {
        let drive = f.dir.parent().unwrap().to_path_buf();
        fs::write(drive.join("Config.ini"), b"prefix-config").unwrap();
        let both = f.open(r"C:\Config.ini", READ, 0);
        assert_eq!(
            f.call("NtReadFile", &[both, 0, 0, 0, IO, RESULT, 13, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<13>(RESULT), *b"prefix-config");
        fs::read(drive.join("Config.ini")).unwrap()
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn game_root_mutations_copy_on_write_and_preserve_original_assets() {
        let mut f = Fixture::new();
        let game = f.root.join("Game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("Config.ini"), b"game-config").unwrap();
        fs::write(game.join("NewGame.ini"), b"new-game").unwrap();
        fs::write(game.join("Overwrite.ini"), b"original").unwrap();
        fs::write(game.join("ReadOnlyIf.ini"), b"ro").unwrap();
        f.nt.set_game_root(game.clone());
        let drive = f.dir.parent().unwrap().to_path_buf();

        let handle = f.open(r"C:\Config.ini", READ | 0x4000_0000, 0);
        let copied = drive.join("Config.ini");
        assert_eq!(fs::read(&copied).unwrap(), b"game-config");
        f.memory.write(0x3100, b"UP").unwrap();
        assert_eq!(
            f.call("NtWriteFile", &[handle, 0, 0, 0, IO, 0x3100, 2, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(fs::read(&copied).unwrap(), b"UPme-config");
        assert_eq!(fs::read(game.join("Config.ini")).unwrap(), b"game-config");
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);

        let (status, _) = f.create_with_options(r"C:\NewGame.ini", READ | 0x4000_0000, 2, 0x20);
        assert_eq!(status, 0xc000_0035);
        assert!(!drive.join("NewGame.ini").exists());

        let (status, overwrite_handle) =
            f.create_with_options(r"C:\Overwrite.ini", READ | 0x4000_0000, 5, 0x20);
        assert_eq!(status, status::SUCCESS);
        assert_eq!(fs::read(drive.join("Overwrite.ini")).unwrap(), b"");
        assert_eq!(fs::read(game.join("Overwrite.ini")).unwrap(), b"original");
        assert_eq!(f.call("NtClose", &[overwrite_handle]), status::SUCCESS);

        let (status, ro_handle) = f.create_with_options(r"C:\ReadOnlyIf.ini", READ, 3, 0x20);
        assert_eq!(status, status::SUCCESS);
        assert!(!drive.join("ReadOnlyIf.ini").exists());
        assert_eq!(
            f.call("NtReadFile", &[ro_handle, 0, 0, 0, IO, RESULT, 2, 0, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<2>(RESULT), *b"ro");
        assert_eq!(f.disposition(ro_handle, false, 1), ACCESS_DENIED);
        assert_eq!(f.call("NtClose", &[ro_handle]), status::SUCCESS);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_reads_use_explicit_and_current_offsets_and_report_eof() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Data.ARC"), b"abcdefgh").unwrap();
        let handle = f.open(r"C:\resources\data.arc", READ, 0);
        let other = f.open(r"C:\resources\data.arc", READ, 0);
        let pointer = 0x2360;
        for (position, length, expected, next) in [
            (None, 3, &b"abc"[..], 3),
            (Some(2i64), 3, &b"cde"[..], 5),
            (
                Some(adv_nt::file::FILE_USE_FILE_POINTER_POSITION),
                2,
                &b"fg"[..],
                7,
            ),
            (None, 3, &b"h"[..], 8),
        ] {
            let offset = position.map_or(0, |offset| {
                f.memory.write(pointer, &offset.to_le_bytes()).unwrap();
                pointer
            });
            f.memory.write(RESULT, &[0x6e; 8]).unwrap();
            f.memory.write(IO, &[0x7a; 16]).unwrap();
            assert_eq!(
                f.call(
                    "NtReadFile",
                    &[
                        handle,
                        0,
                        0,
                        0,
                        IO,
                        RESULT,
                        0xdead_beef_0000_0000 | length,
                        offset,
                        0
                    ]
                ),
                status::SUCCESS
            );
            assert_eq!(&f.get::<8>(RESULT)[..expected.len()], expected);
            assert!(
                f.get::<8>(RESULT)[expected.len()..]
                    .iter()
                    .all(|&b| b == 0x6e)
            );
            assert_eq!(f.word(IO), status::SUCCESS);
            assert_eq!(f.qword(IO + 8), expected.len() as u64);
            assert_eq!(f.query(handle, 8, POSITION), status::SUCCESS);
            assert_eq!(f.qword(RESULT), next);
        }

        f.memory.write(RESULT, &[0x61; 8]).unwrap();
        assert_eq!(
            f.call("NtReadFile", &[handle, 0, 0, 0, IO, RESULT, 2, 0, 0]),
            status::END_OF_FILE
        );
        assert_eq!(f.word(IO), status::END_OF_FILE);
        assert_eq!(f.qword(IO + 8), 0);
        assert_eq!(f.get::<8>(RESULT), [0x61; 8]);
        assert_eq!(
            f.nt.files
                .get_mut(&handle)
                .unwrap()
                .stream_position()
                .unwrap(),
            8
        );

        f.memory.write(pointer, &16i64.to_le_bytes()).unwrap();
        assert_eq!(
            f.call("NtReadFile", &[handle, 0, 0, 0, IO, RESULT, 2, pointer, 0]),
            status::END_OF_FILE
        );
        assert_eq!(f.word(IO), status::END_OF_FILE);
        assert_eq!(f.qword(IO + 8), 0);
        assert_eq!(f.get::<8>(RESULT), [0x61; 8]);
        assert_eq!(
            f.nt.files
                .get_mut(&handle)
                .unwrap()
                .stream_position()
                .unwrap(),
            16
        );

        f.memory.write(pointer, &4i64.to_le_bytes()).unwrap();
        assert_eq!(
            f.call("NtReadFile", &[handle, 0, 0, 0, IO, 0, 0, pointer, 0]),
            status::SUCCESS
        );
        assert_eq!(f.get::<16>(IO), [0; 16]);
        assert_eq!(f.query(handle, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 4);
        assert_eq!(f.query(other, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 0);
        assert_eq!(fs::read(f.dir.join("Data.ARC")).unwrap(), b"abcdefgh");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_read_rejection_does_not_touch_data_iosb_or_file_cursor() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("Data.ARC"), b"0123456789").unwrap();
        let handle = f.open(r"C:\resources\data.arc", READ, 0);
        let no_read_access = f.open(r"C:\resources\data.arc", 0x80, 0);
        let unscoped = f.open(r"C:\resources\data.arc", READ, 0);
        f.nt.file_scopes.remove(&unscoped);
        let pointer = 0x2360;
        assert_eq!(f.seek(handle, 3), status::SUCCESS);
        f.memory.write(pointer, &1i64.to_le_bytes()).unwrap();
        f.memory.write(RESULT, &[0xbb; 16]).unwrap();
        f.memory.write(IO, &[0xe3; 16]).unwrap();
        f.memory.write(0x3ffc, &[0xf8; 4]).unwrap();
        f.memory.write(0x2ffc, &[0xc7; 4]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        let base = [handle, 0, 0, 0, IO, RESULT, 8, pointer, 0];
        for (slot, value, expected) in [
            (0, no_read_access, ACCESS_DENIED),
            (0, unscoped, ACCESS_DENIED),
            (1, 1, status::NOT_IMPLEMENTED),
            (2, 1, status::NOT_IMPLEMENTED),
            (3, 1, status::NOT_IMPLEMENTED),
            (4, 0, status::ACCESS_VIOLATION),
            (4, 0x3ffc, status::ACCESS_VIOLATION),
            (5, 0, status::ACCESS_VIOLATION),
            (5, 0x2ffc, status::ACCESS_VIOLATION),
            (5, 0x3ffc, status::ACCESS_VIOLATION),
            (5, IO + 4, status::INVALID_PARAMETER),
            (6, (16 << 20) + 1, status::INVALID_PARAMETER),
            (7, 0x3ffc, status::ACCESS_VIOLATION),
            (7, u64::MAX - 3, status::ACCESS_VIOLATION),
            (7, RESULT + 1, status::INVALID_PARAMETER),
            (8, 1, status::NOT_IMPLEMENTED),
        ] {
            let mut args = base;
            args[slot] = value;
            assert_eq!(f.call("NtReadFile", &args), expected);
            assert_eq!(f.get::<16>(IO), [0xe3; 16]);
            assert_eq!(f.get::<16>(RESULT), [0xbb; 16]);
            assert_eq!(f.get::<4>(0x2ffc), [0xc7; 4]);
            assert_eq!(f.get::<4>(0x3ffc), [0xf8; 4]);
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
        }
        for offset in [-1i64, i64::MIN, i64::MAX] {
            f.memory.write(pointer, &offset.to_le_bytes()).unwrap();
            assert_eq!(f.call("NtReadFile", &base), status::INVALID_PARAMETER);
            assert_eq!(f.get::<16>(IO), [0xe3; 16]);
            assert_eq!(f.get::<16>(RESULT), [0xbb; 16]);
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
        }
        assert_eq!(
            f.nt.files
                .get_mut(&no_read_access)
                .unwrap()
                .stream_position()
                .unwrap(),
            0
        );
        assert_eq!(
            f.nt.files
                .get_mut(&unscoped)
                .unwrap()
                .stream_position()
                .unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_writes_update_only_requested_bytes_and_own_cursor() {
        let mut f = Fixture::new();
        let path = f.dir.join("Save.SAV");
        fs::write(&path, b"0123456789").unwrap();
        let handle = f.open(r"C:\resources\save.sav", READ | 0x4000_0000, 0);
        let independent = f.open(r"C:\resources\save.sav", READ, 0);
        let offset = 0x2360;
        let data = 0x3100;
        f.memory.write(data, b"XYUVQ!").unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();

        for (explicit, source, count, contents, cursor) in [
            (Some(2i64), data, 2, &b"01XY456789"[..], 4),
            (None, data + 2, 2, &b"01XYUV6789"[..], 6),
            (
                Some(adv_nt::file::FILE_USE_FILE_POINTER_POSITION),
                data + 4,
                1,
                &b"01XYUVQ789"[..],
                7,
            ),
            (Some(10), data + 5, 1, &b"01XYUVQ789!"[..], 11),
            (Some(5), 0, 0, &b"01XYUVQ789!"[..], 5),
        ] {
            let offset_pointer = explicit.map_or(0, |value| {
                f.memory.write(offset, &value.to_le_bytes()).unwrap();
                offset
            });
            f.memory.write(IO, &[0xab; 16]).unwrap();
            assert_eq!(
                f.call(
                    "NtWriteFile",
                    &[
                        handle,
                        0,
                        0,
                        0,
                        IO,
                        source,
                        0xabcd_0000_0000_0000 | count,
                        offset_pointer,
                        0
                    ]
                ),
                status::SUCCESS
            );
            assert_eq!(f.word(IO), status::SUCCESS);
            assert_eq!(f.qword(IO + 8), count);
            assert_eq!(f.get::<6>(data), *b"XYUVQ!");
            assert_eq!(fs::read(&path).unwrap(), contents);
            assert_eq!(f.query(handle, 8, POSITION), status::SUCCESS);
            assert_eq!(f.qword(RESULT), cursor);
        }
        assert_eq!(f.query(independent, 8, POSITION), status::SUCCESS);
        assert_eq!(f.qword(RESULT), 0);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn rejected_resource_writes_leave_file_cursor_and_guest_memory_unchanged() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.ini");
        fs::write(&path, b"012345").unwrap();
        let handle = f.open(r"C:\resources\config.ini", READ | 0x4000_0000, 0);
        let read_only = f.open(r"C:\resources\config.ini", READ, 0);
        let append_only = f.open(r"C:\resources\config.ini", 4, 0);
        let unscoped = f.open(r"C:\resources\config.ini", 2, 0);
        f.nt.file_scopes.remove(&unscoped);
        let data = 0x2300;
        let offset = 0x2360;
        assert_eq!(f.seek(handle, 3), status::SUCCESS);
        f.memory.write(data, b"ABCD").unwrap();
        f.memory.write(offset, &0i64.to_le_bytes()).unwrap();
        f.memory.write(IO, &[0x7e; 16]).unwrap();
        f.memory.write(0x2ffc, &[0xbc; 4]).unwrap();
        f.memory.write(0x3ffc, &[0xca; 4]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        let base = [handle, 0, 0, 0, IO, data, 4, offset, 0];

        for (slot, value, expected) in [
            (0, read_only, ACCESS_DENIED),
            (0, append_only, status::NOT_IMPLEMENTED),
            (0, unscoped, ACCESS_DENIED),
            (1, 1, status::NOT_IMPLEMENTED),
            (2, 1, status::NOT_IMPLEMENTED),
            (3, 1, status::NOT_IMPLEMENTED),
            (4, 0, status::ACCESS_VIOLATION),
            (4, 0x2ffc, status::ACCESS_VIOLATION),
            (4, 0x3ffc, status::ACCESS_VIOLATION),
            (5, 0, status::ACCESS_VIOLATION),
            (5, 0x3ffd, status::ACCESS_VIOLATION),
            (5, IO + 2, status::INVALID_PARAMETER),
            (6, (16 << 20) + 1, status::INVALID_PARAMETER),
            (7, 0x3ffc, status::ACCESS_VIOLATION),
            (7, IO + 4, status::INVALID_PARAMETER),
            (8, 1, status::NOT_IMPLEMENTED),
        ] {
            let mut args = base;
            args[slot] = value;
            assert_eq!(f.call("NtWriteFile", &args), expected);
            assert_eq!(fs::read(&path).unwrap(), b"012345");
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
            assert_eq!(f.get::<16>(IO), [0x7e; 16]);
            assert_eq!(f.get::<4>(data), *b"ABCD");
            assert_eq!(f.get::<4>(0x2ffc), [0xbc; 4]);
            assert_eq!(f.get::<4>(0x3ffc), [0xca; 4]);
        }
        for (value, expected) in [
            (-1i64, status::NOT_IMPLEMENTED),
            (-3, status::INVALID_PARAMETER),
            (7, status::INVALID_PARAMETER),
            (i64::MAX, status::INVALID_PARAMETER),
        ] {
            f.memory.write(offset, &value.to_le_bytes()).unwrap();
            assert_eq!(f.call("NtWriteFile", &base), expected);
            assert_eq!(f.get::<8>(offset), value.to_le_bytes());
            assert_eq!(f.get::<16>(IO), [0x7e; 16]);
            assert_eq!(fs::read(&path).unwrap(), b"012345");
            assert_eq!(
                f.nt.files
                    .get_mut(&handle)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
        }

        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert_eq!(f.call("NtWriteFile", &base), status::INVALID_HANDLE);
        assert_eq!(f.get::<16>(IO), [0x7e; 16]);
        assert_eq!(fs::read(&path).unwrap(), b"012345");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_write_host_error_restores_the_provisional_seek_when_fd_remains_live() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.log");
        fs::write(&path, b"012345").unwrap();
        let handle = f.open(r"C:\resources\config.log", 2, 0);
        // Inject a live read-only descriptor for the same fixture file to make
        // the host write fail after a validated explicit seek.
        let mut descriptor = File::open(&path).unwrap();
        descriptor.seek(SeekFrom::Start(4)).unwrap();
        f.nt.files.insert(handle, descriptor);
        let data = 0x2300;
        let offset = 0x2360;
        f.memory.write(data, b"ABCD").unwrap();
        f.memory.write(offset, &1i64.to_le_bytes()).unwrap();
        f.memory.write(IO, &[0xa9; 16]).unwrap();
        assert_eq!(
            f.call("NtWriteFile", &[handle, 0, 0, 0, IO, data, 4, offset, 0]),
            status::INVALID_HANDLE
        );
        assert_eq!(
            f.nt.files
                .get_mut(&handle)
                .unwrap()
                .stream_position()
                .unwrap(),
            4
        );
        assert_eq!(f.get::<16>(IO), [0xa9; 16]);
        assert_eq!(fs::read(path).unwrap(), b"012345");
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_flush_preserves_file_bytes_and_cursors() {
        let mut f = Fixture::new();
        let path = f.dir.join("Save.SAV");
        fs::write(&path, b"012345").unwrap();
        let save = f.open(r"C:\resources\save.sav", 2, 0);
        let append = f.open(r"C:\resources\save.sav", 4, 0);
        assert_eq!(f.seek(save, 2), status::SUCCESS);
        f.memory.write(RESULT, b"XY").unwrap();
        assert_eq!(
            f.call("NtWriteFile", &[save, 0, 0, 0, IO, RESULT, 2, 0, 0]),
            status::SUCCESS
        );
        for handle in [save, append, save] {
            f.memory.write(IO - 4, &[0xca; 24]).unwrap();
            assert_eq!(f.call("NtFlushBuffersFile", &[handle, IO]), status::SUCCESS);
            assert_eq!(f.get::<16>(IO), [0; 16]);
            assert_eq!(f.get::<4>(IO - 4), [0xca; 4]);
            assert_eq!(f.get::<4>(IO + 16), [0xca; 4]);
            assert_eq!(fs::read(&path).unwrap(), b"01XY45");
            assert_eq!(f.query(save, 8, POSITION), status::SUCCESS);
            assert_eq!(f.qword(RESULT), 4);
            assert_eq!(
                f.nt.files
                    .get_mut(&append)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                0
            );
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn refused_resource_flushes_retain_status_block_and_data() {
        let mut f = Fixture::new();
        let path = f.dir.join("Config.INI");
        fs::write(&path, b"authored text").unwrap();
        fs::write(f.dir.join("Other.txt"), b"other subset").unwrap();
        fs::create_dir(f.dir.join("Folder.ini")).unwrap();
        fs::write(f.dist.join("Builtin.dat"), b"distribution data").unwrap();
        let save = f.open(r"C:\resources\config.ini", 2, 0);
        let read_only = f.open(r"C:\resources\config.ini", READ, 0);
        let async_open = f.open_with_options(r"C:\resources\config.ini", 2, 0, 0);
        let unbuffered = f.open_with_options(r"C:\resources\config.ini", 2, 0, 0x28);
        let exec_capable_request = f.open(r"C:\resources\config.ini", 0x22, 0);
        let other = f.open(r"C:\resources\other.txt", 2, 0);
        let distribution = f.open(r"C:\windows\system32\builtin.dat", READ, 0);
        let unscoped = f.open(r"C:\resources\config.ini", 2, 0);
        f.nt.file_scopes.remove(&unscoped);
        let folder = f.open(r"C:\resources\folder.ini", READ, 0);
        let closed = f.open(r"C:\resources\config.ini", 2, 0);
        assert_eq!(f.call("NtClose", &[closed]), status::SUCCESS);
        assert_eq!(f.seek(save, 3), status::SUCCESS);
        f.memory.write(IO, &[0x84; 16]).unwrap();
        f.memory.write(0x2ffc, &[0xcc; 16]).unwrap();
        f.memory
            .protect(
                0x3000,
                4096,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        for (handle, io, expected) in [
            (save, 0, status::ACCESS_VIOLATION),
            (save, 0x2ffc, status::ACCESS_VIOLATION),
            (save, 0x3000, status::ACCESS_VIOLATION),
            (save, u64::MAX - 8, status::ACCESS_VIOLATION),
            (read_only, IO, ACCESS_DENIED),
            (async_open, IO, status::NOT_IMPLEMENTED),
            (unbuffered, IO, status::NOT_IMPLEMENTED),
            (exec_capable_request, IO, status::NOT_IMPLEMENTED),
            (other, IO, status::NOT_IMPLEMENTED),
            (distribution, IO, ACCESS_DENIED),
            (unscoped, IO, ACCESS_DENIED),
            (folder, IO, ACCESS_DENIED),
            (closed, IO, status::INVALID_HANDLE),
        ] {
            assert_eq!(f.call("NtFlushBuffersFile", &[handle, io]), expected);
            assert_eq!(f.get::<16>(IO), [0x84; 16]);
            assert_eq!(f.get::<16>(0x2ffc), [0xcc; 16]);
            assert_eq!(
                f.nt.files
                    .get_mut(&save)
                    .unwrap()
                    .stream_position()
                    .unwrap(),
                3
            );
            assert_eq!(fs::read(&path).unwrap(), b"authored text");
        }
        assert_eq!(
            f.call("NtFlushBuffersFileEx", &[save, 0, 0, 0, IO]),
            status::NOT_IMPLEMENTED
        );
        assert_eq!(f.get::<16>(IO), [0x84; 16]);
        assert_eq!(
            fs::read(f.dist.join("Builtin.dat")).unwrap(),
            b"distribution data"
        );
    }

    // spec: EXEC-AMD64-70
    #[cfg(target_os = "linux")]
    #[test]
    fn resource_flush_reports_real_host_failure_in_status_block() {
        use rustix::fs::{Mode, OFlags, open};

        let mut f = Fixture::new();
        let path = f.dir.join("Save.sav");
        fs::write(&path, b"fixture").unwrap();
        let save = f.open(r"C:\resources\save.sav", 2, 0);
        // On the same authored regular file, O_PATH permits fstat but not
        // fsync. This exercises a real descriptor errno after preflight.
        let fd = open(&path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap();
        f.nt.files.insert(save, File::from(fd));
        f.memory.write(IO, &[0xfb; 16]).unwrap();
        assert_eq!(
            f.call("NtFlushBuffersFile", &[save, IO]),
            status::INVALID_HANDLE
        );
        assert_eq!(f.word(IO), status::INVALID_HANDLE);
        assert_eq!(f.qword(IO + 8), 0);
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
    }
}
