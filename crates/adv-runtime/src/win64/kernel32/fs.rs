//! Handle-based file I/O, timestamps, and byte-range lock thunks for Win64 kernel32.

use super::*;
use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
    time::{Duration, UNIX_EPOCH},
};

impl Kernel32Host {
    pub(super) fn write_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        buf_ptr: u64,
        len: u32,
        written_ptr: u64,
        overlapped: u64,
    ) -> io::Result<u64> {
        if overlapped != 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let count = len as usize;
        if count > MAX_WRITE_CHUNK {
            self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        }
        if matches!(handle, HANDLE_STDOUT | HANDLE_STDERR) {
            let mut buf = vec![0u8; count];
            if count > 0 {
                memory.read(buf_ptr, &mut buf).map_err(runtime_error)?;
            }
            let write_res = if handle == HANDLE_STDOUT {
                let mut out = io::stdout().lock();
                out.write_all(&buf).and_then(|()| out.flush())
            } else {
                let mut err = io::stderr().lock();
                err.write_all(&buf).and_then(|()| err.flush())
            };
            if write_res.is_err() {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            }
            if written_ptr != 0 {
                write_u32(memory, written_ptr, len)?;
            }
            return Ok(1);
        }
        let Some(open) = self.files.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if !open.writable {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let mut buf = vec![0u8; count];
        if count > 0 {
            memory.read(buf_ptr, &mut buf).map_err(runtime_error)?;
        }
        if open.append && open.pos != open.size {
            if let Err(e) = open.file.seek(SeekFrom::End(0)) {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                return Ok(0);
            }
            open.pos = open.size;
        }
        if let Err(e) = open.file.write_all(&buf) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        open.pos = open.pos.saturating_add(count as u64);
        open.size = open.size.max(open.pos);
        if written_ptr != 0 {
            write_u32(memory, written_ptr, len)?;
        }
        Ok(1)
    }

    pub(super) fn flush_file_buffers(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        let res = match handle {
            HANDLE_STDOUT => io::stdout().lock().flush(),
            HANDLE_STDERR => io::stderr().lock().flush(),
            _ => {
                let Some(open) = self.files.get_mut(&handle) else {
                    self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                    return Ok(0);
                };
                open.file.flush()
            }
        };
        if let Err(e) = res {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn read_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        buf_ptr: u64,
        len: u32,
        read_ptr: u64,
        overlapped: u64,
    ) -> io::Result<u64> {
        if overlapped != 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        if handle == HANDLE_STDIN {
            // Headless console mode reports immediate EOF rather than blocking on host stdin.
            if read_ptr != 0 {
                write_u32(memory, read_ptr, 0)?;
            }
            return Ok(1);
        }
        let Some(open) = self.files.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if !open.readable {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let count = len as usize;
        if count > MAX_WRITE_CHUNK {
            self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        }
        let mut buf = vec![0u8; count];
        let mut total = 0usize;
        while total < count {
            match open.file.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.set_last_error(memory, io_err_to_win32(&e))?;
                    return Ok(0);
                }
            }
        }
        if total > 0 {
            memory
                .write(buf_ptr, &buf[..total])
                .map_err(runtime_error)?;
            open.pos = open.pos.saturating_add(total as u64);
        }
        if read_ptr != 0 {
            write_u32(memory, read_ptr, total as u32)?;
        }
        Ok(1)
    }

    pub(super) fn create_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        access: u32,
        disposition: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(INVALID_HANDLE_VALUE);
        }
        let raw = if wide {
            read_utf16_z(memory, name_ptr, 1024)?
        } else {
            read_ascii_z(memory, name_ptr, 1024)?
        };
        let (parts, _) = match self.normalize_virtual_path(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(INVALID_HANDLE_VALUE);
            }
        };
        if parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(INVALID_HANDLE_VALUE);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(INVALID_HANDLE_VALUE);
            }
        };
        if host_path.is_dir() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(INVALID_HANDLE_VALUE);
        }
        let readable = (access & (0x8000_0000 | 0x1000_0000 | 0x0001)) != 0;
        let writable = (access & (0x4000_0000 | 0x1000_0000 | 0x0002 | 0x0004)) != 0;
        let append = (access & 0x0004) != 0 && (access & (0x4000_0000 | 0x1000_0000 | 0x0002)) == 0;
        let existed = host_path.exists();
        let mut opts = OpenOptions::new();
        match disposition {
            1 => {
                opts.create_new(true).write(true).read(readable);
            }
            2 => {
                opts.create(true).truncate(true).write(true).read(readable);
            }
            3 => {
                opts.read(readable || !writable).write(writable);
            }
            4 => {
                opts.create(true)
                    .write(writable || !existed)
                    .read(readable || !writable);
            }
            5 => {
                if !writable {
                    self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                    return Ok(INVALID_HANDLE_VALUE);
                }
                if !existed {
                    self.set_last_error(memory, ERROR_FILE_NOT_FOUND)?;
                    return Ok(INVALID_HANDLE_VALUE);
                }
                opts.truncate(true).write(true).read(readable);
            }
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(INVALID_HANDLE_VALUE);
            }
        }
        let file = match opts.open(&host_path) {
            Ok(f) => f,
            Err(e) => {
                let code = if disposition == 1 && e.kind() == io::ErrorKind::AlreadyExists {
                    ERROR_FILE_EXISTS
                } else {
                    io_err_to_win32(&e)
                };
                self.set_last_error(memory, code)?;
                return Ok(INVALID_HANDLE_VALUE);
            }
        };
        let (size, mtime) = file
            .metadata()
            .map(|m| (m.len(), metadata_mtime_filetime(&m)))
            .unwrap_or((0, FILETIME_UNIX_EPOCH_OFFSET));
        let handle = self.next_file_handle;
        self.next_file_handle = self.next_file_handle.wrapping_add(4);
        self.files.insert(
            handle,
            OpenFile {
                file,
                readable,
                writable,
                append,
                pos: 0,
                size,
                ctime: mtime,
                atime: mtime,
                mtime,
            },
        );
        let err = if matches!(disposition, 2 | 4) && existed {
            ERROR_ALREADY_EXISTS
        } else {
            0
        };
        self.set_last_error(memory, err)?;
        Ok(handle)
    }

    pub(super) fn set_file_pointer_ex(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        distance: i64,
        new_pos_ptr: u64,
        method: u32,
    ) -> io::Result<u64> {
        let Some(open) = self.files.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        let base = match method {
            0 => 0i128,
            1 => i128::from(open.pos),
            2 => i128::from(open.size),
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
        };
        let target = base + i128::from(distance);
        if target < 0 {
            self.set_last_error(memory, ERROR_NEGATIVE_SEEK)?;
            return Ok(0);
        }
        let Ok(new_pos) = u64::try_from(target) else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        if new_pos != open.pos {
            if let Err(e) = open.file.seek(SeekFrom::Start(new_pos)) {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                return Ok(0);
            }
            open.pos = new_pos;
        }
        if new_pos_ptr != 0 {
            write_u64(memory, new_pos_ptr, open.pos)?;
        }
        Ok(1)
    }

    pub(super) fn get_file_size_ex(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        size_ptr: u64,
    ) -> io::Result<u64> {
        if size_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(open) = self.files.get(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        write_u64(memory, size_ptr, open.size)?;
        Ok(1)
    }

    pub(super) fn set_end_of_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        let Some(open) = self.files.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if !open.writable {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        if let Err(e) = open.file.set_len(open.pos) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        open.size = open.pos;
        Ok(1)
    }

    pub(super) fn get_file_information_by_handle(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        info_ptr: u64,
    ) -> io::Result<u64> {
        if info_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(open) = self.files.get(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        let mut buf = [0u8; 52];
        buf[0x00..0x04].copy_from_slice(&(FILE_ATTRIBUTE_ARCHIVE as u32).to_le_bytes());
        buf[0x04..0x0c].copy_from_slice(&open.ctime.to_le_bytes());
        buf[0x0c..0x14].copy_from_slice(&open.atime.to_le_bytes());
        buf[0x14..0x1c].copy_from_slice(&open.mtime.to_le_bytes());
        buf[0x1c..0x20].copy_from_slice(&VOLUME_SERIAL.to_le_bytes());
        buf[0x20..0x24].copy_from_slice(&((open.size >> 32) as u32).to_le_bytes());
        buf[0x24..0x28].copy_from_slice(&(open.size as u32).to_le_bytes());
        buf[0x28..0x2c].copy_from_slice(&1u32.to_le_bytes());
        buf[0x2c..0x30].copy_from_slice(&((handle >> 32) as u32).to_le_bytes());
        buf[0x30..0x34].copy_from_slice(&(handle as u32).to_le_bytes());
        memory.write(info_ptr, &buf).map_err(runtime_error)?;
        Ok(1)
    }

    pub(super) fn get_file_time(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        creation_ptr: u64,
        access_ptr: u64,
        write_ptr: u64,
    ) -> io::Result<u64> {
        let Some(open) = self.files.get(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if creation_ptr != 0 {
            write_u64(memory, creation_ptr, open.ctime)?;
        }
        if access_ptr != 0 {
            write_u64(memory, access_ptr, open.atime)?;
        }
        if write_ptr != 0 {
            write_u64(memory, write_ptr, open.mtime)?;
        }
        Ok(1)
    }

    pub(super) fn set_file_time(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        creation_ptr: u64,
        access_ptr: u64,
        write_ptr: u64,
    ) -> io::Result<u64> {
        let ctime = if creation_ptr != 0 {
            Some(read_u64(memory, creation_ptr)?)
        } else {
            None
        };
        let atime = if access_ptr != 0 {
            Some(read_u64(memory, access_ptr)?)
        } else {
            None
        };
        let mtime = if write_ptr != 0 {
            Some(read_u64(memory, write_ptr)?)
        } else {
            None
        };
        let Some(open) = self.files.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if let Some(t) = ctime {
            open.ctime = t;
        }
        if let Some(t) = atime {
            open.atime = t;
        }
        if let Some(t) = mtime {
            open.mtime = t;
            if let Some(delta_100ns) = t.checked_sub(FILETIME_UNIX_EPOCH_OFFSET) {
                let secs = delta_100ns / 10_000_000;
                let nanos = ((delta_100ns % 10_000_000) * 100) as u32;
                let _ = open
                    .file
                    .set_modified(UNIX_EPOCH + Duration::new(secs, nanos));
            }
        }
        Ok(1)
    }

    pub(super) fn lock_file_range(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        offset: u64,
        len: u64,
        exclusive: bool,
    ) -> io::Result<u64> {
        if !self.files.contains_key(&handle) {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        if len == 0 {
            return Ok(1);
        }
        let end = offset.saturating_add(len);
        let conflict = self
            .file_locks
            .iter()
            .any(|l| (l.exclusive || exclusive) && l.start < end && offset < l.end);
        if conflict {
            self.set_last_error(memory, ERROR_LOCK_VIOLATION)?;
            return Ok(0);
        }
        self.file_locks.push(FileLock {
            handle,
            start: offset,
            end,
            exclusive,
        });
        Ok(1)
    }

    pub(super) fn unlock_file_range(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        offset: u64,
        len: u64,
    ) -> io::Result<u64> {
        if !self.files.contains_key(&handle) {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        if len == 0 {
            return Ok(1);
        }
        let end = offset.saturating_add(len);
        let Some(pos) = self
            .file_locks
            .iter()
            .position(|l| l.handle == handle && l.start == offset && l.end == end)
        else {
            self.set_last_error(memory, ERROR_NOT_LOCKED)?;
            return Ok(0);
        };
        self.file_locks.remove(pos);
        Ok(1)
    }

    pub(super) fn lock_file_ex(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        flags: u32,
        len: u64,
        overlapped_ptr: u64,
    ) -> io::Result<u64> {
        if overlapped_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let mut off_bytes = [0u8; 8];
        memory
            .read(overlapped_ptr.wrapping_add(0x10), &mut off_bytes)
            .map_err(runtime_error)?;
        let off_lo = u32::from_le_bytes(off_bytes[0..4].try_into().unwrap());
        let off_hi = u32::from_le_bytes(off_bytes[4..8].try_into().unwrap());
        let offset = (u64::from(off_hi) << 32) | u64::from(off_lo);
        let exclusive = (flags & LOCKFILE_EXCLUSIVE_LOCK) != 0;
        self.lock_file_range(memory, handle, offset, len, exclusive)
    }

    pub(super) fn unlock_file_ex(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        len: u64,
        overlapped_ptr: u64,
    ) -> io::Result<u64> {
        if overlapped_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let mut off_bytes = [0u8; 8];
        memory
            .read(overlapped_ptr.wrapping_add(0x10), &mut off_bytes)
            .map_err(runtime_error)?;
        let off_lo = u32::from_le_bytes(off_bytes[0..4].try_into().unwrap());
        let off_hi = u32::from_le_bytes(off_bytes[4..8].try_into().unwrap());
        let offset = (u64::from(off_hi) << 32) | u64::from(off_lo);
        self.unlock_file_range(memory, handle, offset, len)
    }
}
