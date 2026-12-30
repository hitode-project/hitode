//! Buffered synchronous writes and explicit flushes of scoped configuration/save data.
//! Only the requested bytes on an existing writable descriptor may change.
use super::{
    Nt,
    file_information::{OpenInformation, write_io_status},
    read_u64,
    resource_read::{overlap, range, scoped_data_name},
    scoped_paths::Scope,
};
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_nt::{
    file::{
        FILE_USE_FILE_POINTER_POSITION, FILE_WRITE_TO_END_OF_FILE, host_file_error, sync_descriptor,
    },
    status,
};
use std::{
    io::{ErrorKind, Seek, SeekFrom, Write},
    os::fd::AsFd,
};

const ACCESS_DENIED: u32 = 0xc000_0022;
const IO_DEVICE_ERROR: u32 = 0xc000_0185;
const MAX_WRITE: usize = 16 * 1024 * 1024;

pub(super) fn save_data_name(name: &str) -> bool {
    // Suffixes select the ordinary API subset, not a security boundary. The
    // authority comes only from the already-scoped, mode-checked descriptor.
    scoped_data_name(name, &["ini", "log", "sav", "dat"])
}

pub(super) fn save_data(info: &OpenInformation) -> bool {
    info.resource_data_mode() && info.name().is_some_and(save_data_name)
}

pub(super) fn flush(nt: &Nt, memory: &mut GuestAddressSpace, handle: u64, io: u64) -> u32 {
    let result = (|| {
        if io == 0 || memory.check(io, 16, Access::Write).is_err() {
            return Err(status::ACCESS_VIOLATION);
        }
        let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
        let info = nt
            .file_information
            .get(&handle)
            .ok_or(status::INVALID_HANDLE)?;
        if nt.file_scopes.get(&handle) != Some(&Scope::Prefix) {
            return Err(ACCESS_DENIED);
        }
        if !save_data(info) {
            return Err(status::NOT_IMPLEMENTED);
        }
        if !info.write_data_access() && !info.append_only_access() {
            return Err(ACCESS_DENIED);
        }
        let metadata = file.metadata().map_err(|error| host_file_error(&error))?;
        if !metadata.is_file() {
            return Err(status::NOT_IMPLEMENTED);
        }

        // The validated status block is the only guest output. Synchronizing
        // the live descriptor does not seek, reopen, or edit file bytes.
        let code = sync_descriptor(file.as_fd(), true)
            .map_or_else(|error| host_file_error(&error), |()| status::SUCCESS);
        write_io_status(memory, io, code, 0)?;
        Ok(code)
    })();
    result.unwrap_or_else(|status| status)
}

pub(super) fn write(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    args: &[u64; 8],
    rsp: u64,
) -> Option<u32> {
    let [handle, event, apc, context, io, buffer, length, offset] = *args;
    let info = nt.file_information.get(&handle)?;
    let scope = nt.file_scopes.get(&handle);
    if scope == Some(&Scope::Game) {
        return Some(ACCESS_DENIED);
    }
    if !save_data(info) || scope == Some(&Scope::Distribution) {
        return None;
    }

    let result = (|| {
        if scope != Some(&Scope::Prefix) {
            return Err(ACCESS_DENIED);
        }
        if info.append_only_access() {
            // An append-only handle must never be treated as an overwrite.
            return Err(status::NOT_IMPLEMENTED);
        }
        if !info.write_data_access() {
            return Err(ACCESS_DENIED);
        }
        let file = nt.files.get_mut(&handle).ok_or(status::INVALID_HANDLE)?;
        let metadata = file.metadata().map_err(|_| status::INVALID_HANDLE)?;
        if !metadata.is_file() {
            return Err(status::NOT_IMPLEMENTED);
        }
        let key = rsp
            .checked_add(0x48)
            .and_then(|slot| read_u64(memory, slot).ok())
            .ok_or(status::ACCESS_VIOLATION)?;
        if event | apc | context | key != 0 {
            return Err(status::NOT_IMPLEMENTED);
        }

        let length = length as u32 as usize;
        if length > MAX_WRITE {
            return Err(status::INVALID_PARAMETER);
        }
        if io == 0 || (length != 0 && buffer == 0) {
            return Err(status::ACCESS_VIOLATION);
        }
        let io = range(io, 16)?;
        let data = range(buffer, length)?;
        if overlap(&io, &data) {
            return Err(status::INVALID_PARAMETER);
        }
        memory
            .check(io.start, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        if length != 0 {
            memory
                .check(data.start, length, Access::Read)
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }
        let position = if offset == 0 {
            None
        } else {
            let pointer = range(offset, 8)?;
            if overlap(&pointer, &io) {
                return Err(status::INVALID_PARAMETER);
            }
            let value =
                read_u64(memory, pointer.start).map_err(|_| status::ACCESS_VIOLATION)? as i64;
            match value {
                FILE_USE_FILE_POINTER_POSITION => None,
                FILE_WRITE_TO_END_OF_FILE => return Err(status::NOT_IMPLEMENTED),
                value if value >= 0 => Some(value as u64),
                _ => return Err(status::INVALID_PARAMETER),
            }
        };

        let original = file
            .stream_position()
            .map_err(|error| host_file_error(&error))?;
        let start = position.unwrap_or(original);
        if start > i64::MAX as u64 - length as u64 || (length != 0 && start > metadata.len()) {
            // No sparse gap creation via this narrow save/config write path.
            return Err(status::INVALID_PARAMETER);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| status::NO_MEMORY)?;
        bytes.resize(length, 0);
        if length != 0 {
            memory
                .read(data.start, &mut bytes)
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }

        // Inputs and IO_STATUS_BLOCK were validated before touching the
        // descriptor cursor or file. No guest mapping changes during the call.
        if start != original {
            file.seek(SeekFrom::Start(start))
                .map_err(|error| host_file_error(&error))?;
        }
        let count = if bytes.is_empty() {
            0
        } else {
            loop {
                // Use the descriptor cursor so the host advances it by exactly
                // the bytes it reports, including a valid short write.
                match file.write(&bytes) {
                    Ok(count) => break count,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => {
                        // On an error without a write count, restore a
                        // provisional explicit seek on the still-live fd.
                        if start != original && file.seek(SeekFrom::Start(original)).is_err() {
                            return Err(IO_DEVICE_ERROR);
                        }
                        return Err(host_file_error(&error));
                    }
                }
            }
        };
        write_io_status(memory, io.start, status::SUCCESS, count)
    })();
    Some(result.map_or_else(|status| status, |()| status::SUCCESS))
}
