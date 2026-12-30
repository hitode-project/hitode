//! Buffered synchronous reads of ordinary scoped game resources. This path
//! neither opens a file nor interprets its bytes.
use super::{Nt, file_information::write_io_status, read_u64, scoped_paths::Scope};
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_nt::{file::FILE_USE_FILE_POINTER_POSITION, status};
use std::{
    io::{ErrorKind, Seek, SeekFrom},
    ops::Range,
    os::unix::fs::FileExt,
};

const ACCESS_DENIED: u32 = 0xc000_0022;
const IO_DEVICE_ERROR: u32 = 0xc000_0185;
const MAX_READ: usize = 16 * 1024 * 1024;

pub(super) fn read(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    args: &[u64; 8],
    rsp: u64,
) -> Option<u32> {
    let [handle, event, apc, context, io, buffer, length, offset] = *args;
    let info = nt.file_information.get(&handle)?;
    let scope = nt.file_scopes.get(&handle);
    // This suffix check limits the rollout to resource API behavior. It is
    // not a security test of the contents. Scope and access checks are separate.
    if !info.resource_data_mode()
        || !info.name().is_some_and(resource_name)
        || scope == Some(&Scope::Distribution)
    {
        return None;
    }
    let result = (|| {
        if (scope != Some(&Scope::Prefix) && scope != Some(&Scope::Game))
            || !info.read_data_access()
        {
            return Err(ACCESS_DENIED);
        }
        let file = nt.files.get_mut(&handle).ok_or(status::INVALID_HANDLE)?;
        if !file
            .metadata()
            .map_err(|_| status::INVALID_HANDLE)?
            .is_file()
        {
            return Err(status::NOT_IMPLEMENTED);
        }
        // Key is the ninth optional argument. No locking/completion contract
        // is implied for nonzero keys, events or APC parameters.
        let key = rsp
            .checked_add(0x48)
            .and_then(|slot| read_u64(memory, slot).ok())
            .ok_or(status::ACCESS_VIOLATION)?;
        if event | apc | context | key != 0 {
            return Err(status::NOT_IMPLEMENTED);
        }

        let length = length as u32 as usize;
        if length > MAX_READ {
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
                .check(data.start, length, Access::Write)
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }

        let position = if offset == 0 {
            None
        } else {
            let pointer = range(offset, 8)?;
            if overlap(&pointer, &io) || overlap(&pointer, &data) {
                return Err(status::INVALID_PARAMETER);
            }
            let value =
                read_u64(memory, pointer.start).map_err(|_| status::ACCESS_VIOLATION)? as i64;
            match value {
                FILE_USE_FILE_POINTER_POSITION => None,
                value if value >= 0 => Some(value as u64),
                _ => return Err(status::INVALID_PARAMETER),
            }
        };
        let start = match position {
            Some(explicit) => explicit,
            None => file.stream_position().map_err(|_| IO_DEVICE_ERROR)?,
        };
        if start > i64::MAX as u64 - length as u64 {
            return Err(status::INVALID_PARAMETER);
        }

        // Stage reads at an offset without advancing the descriptor. After
        // validation the guest output ranges cannot change during this call.
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| status::NO_MEMORY)?;
        bytes.resize(length, 0);
        let mut count = 0;
        while count < length {
            match file.read_at(&mut bytes[count..], start + count as u64) {
                Ok(0) => break,
                Ok(n) => count += n,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Err(IO_DEVICE_ERROR),
            }
        }
        if position.is_some() || count != 0 {
            file.seek(SeekFrom::Start(start + count as u64))
                .map_err(|_| IO_DEVICE_ERROR)?;
        }
        if count != 0 {
            memory
                .write(data.start, &bytes[..count])
                .map_err(|_| status::ACCESS_VIOLATION)?;
        }
        let code = if count == 0 && length != 0 {
            status::END_OF_FILE
        } else {
            status::SUCCESS
        };
        write_io_status(memory, io.start, code, count)?;
        Ok(code)
    })();
    Some(result.unwrap_or_else(|status| status))
}

fn resource_name(name: &str) -> bool {
    scoped_data_name(name, &["arc", "dat", "ini", "txt", "g00"])
}

pub(super) fn scoped_data_name(name: &str, suffixes: &[&str]) -> bool {
    let Some(relative) = name.strip_prefix('\\') else {
        // Skip the legacy prefix-relative (non-drive) namespace.
        return false;
    };
    let mut components = relative.split('\\');
    let Some(first) = components.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("windows") {
        return false;
    }
    let leaf = components.next_back().unwrap_or(first);
    leaf.rsplit_once('.').is_some_and(|(_, extension)| {
        suffixes
            .iter()
            .any(|supported| extension.eq_ignore_ascii_case(supported))
    })
}

pub(super) fn range(address: u64, length: usize) -> Result<Range<u64>, u32> {
    let end = address
        .checked_add(length as u64)
        .ok_or(status::ACCESS_VIOLATION)?;
    Ok(address..end)
}

pub(super) fn overlap(a: &Range<u64>, b: &Range<u64>) -> bool {
    !a.is_empty() && !b.is_empty() && a.start < b.end && b.start < a.end
}

#[cfg(test)]
mod tests {
    use super::resource_name;

    // spec: EXEC-AMD64-70
    #[test]
    fn resource_read_subset_does_not_include_system_or_implicit_scopes() {
        assert!(resource_name(r"\Games\Data.ARc"));
        assert!(resource_name(r"\Game.ini"));
        for name in [
            r"\Windows\Resources\Config.INI",
            r"Games\Data.ARC",
            r"\Games\Data.ARC.dll",
            r"\Games\Data.ARC\other",
            r"\Games\unknown.bin",
        ] {
            assert!(!resource_name(name), "{name}");
        }
    }
}
