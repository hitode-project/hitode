//! Virtual path normalization, directory, attribute, find, copy/move, and temp-file thunks.

use super::*;
use std::{
    fs::{self, OpenOptions},
    path::PathBuf,
};

impl Kernel32Host {
    pub(super) fn normalize_virtual_path(&self, raw: &str) -> Result<(Vec<String>, bool), u32> {
        if raw.is_empty() || raw.contains('\0') {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let trailing_sep = raw.ends_with('\\') || raw.ends_with('/');
        let s = raw
            .strip_prefix("\\\\?\\")
            .or_else(|| raw.strip_prefix("//?/"))
            .unwrap_or(raw);
        if s.starts_with("\\\\") || s.starts_with("//") {
            return Err(ERROR_PATH_NOT_FOUND);
        }
        let bytes = s.as_bytes();
        let (mut parts, rest) = if bytes.len() >= 2 && bytes[1] == b':' {
            if !bytes[0].eq_ignore_ascii_case(&b'C') {
                return Err(ERROR_PATH_NOT_FOUND);
            }
            let after = &s[2..];
            if let Some(stripped) = after.strip_prefix('\\').or_else(|| after.strip_prefix('/')) {
                (Vec::new(), stripped)
            } else {
                (self.cwd.clone(), after)
            }
        } else if let Some(stripped) = s.strip_prefix('\\').or_else(|| s.strip_prefix('/')) {
            (Vec::new(), stripped)
        } else {
            (self.cwd.clone(), s)
        };
        for seg in rest.split(['\\', '/']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if parts.pop().is_none() {
                    return Err(ERROR_PATH_NOT_FOUND);
                }
            } else if seg.contains(':') {
                return Err(ERROR_INVALID_PARAMETER);
            } else {
                parts.push(seg.to_string());
            }
        }
        Ok((parts, trailing_sep))
    }

    pub(super) fn resolve_host_path(&self, parts: &[String]) -> Result<PathBuf, u32> {
        let Some(root) = &self.app_dir else {
            return Err(ERROR_ACCESS_DENIED);
        };
        let canon_root = fs::canonicalize(root).map_err(|_| ERROR_PATH_NOT_FOUND)?;
        let mut host = canon_root.clone();
        for seg in parts {
            host.push(seg);
        }
        let mut probe = host.as_path();
        while !probe.exists() {
            let Some(parent) = probe.parent() else {
                return Err(ERROR_PATH_NOT_FOUND);
            };
            probe = parent;
        }
        let canon_anc = fs::canonicalize(probe).map_err(|_| ERROR_PATH_NOT_FOUND)?;
        if !canon_anc.starts_with(&canon_root) {
            return Err(ERROR_ACCESS_DENIED);
        }
        Ok(host)
    }

    pub(super) fn delete_file(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        if parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if host_path.is_dir() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        if let Err(e) = fs::remove_file(&host_path) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn get_file_attributes(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(INVALID_FILE_ATTRIBUTES);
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
                return Ok(INVALID_FILE_ATTRIBUTES);
            }
        };
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(INVALID_FILE_ATTRIBUTES);
            }
        };
        match fs::metadata(&host_path) {
            Ok(meta) => Ok(metadata_file_attributes(&meta)),
            Err(e) => {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                Ok(INVALID_FILE_ATTRIBUTES)
            }
        }
    }

    pub(super) fn create_directory(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        if parts.is_empty() {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(0);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if let Err(e) = fs::create_dir(&host_path) {
            let code = if e.kind() == io::ErrorKind::NotFound {
                ERROR_PATH_NOT_FOUND
            } else {
                io_err_to_win32(&e)
            };
            self.set_last_error(memory, code)?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn get_current_directory(
        &self,
        memory: &mut GuestAddressSpace,
        buf_len: u32,
        buf_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        let path = format_virtual_path(&self.cwd);
        if wide {
            let units: Vec<u16> = path.encode_utf16().collect();
            let needed = units.len() + 1;
            if buf_len == 0 || (buf_len as usize) < needed {
                return Ok(needed as u64);
            }
            if buf_ptr == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            let mut out = Vec::with_capacity(needed * 2);
            for &u in &units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u16.to_le_bytes());
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            Ok(units.len() as u64)
        } else {
            let bytes = path.as_bytes();
            let needed = bytes.len() + 1;
            if buf_len == 0 || (buf_len as usize) < needed {
                return Ok(needed as u64);
            }
            if buf_ptr == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            let mut out = Vec::with_capacity(needed);
            out.extend_from_slice(bytes);
            out.push(0);
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            Ok(bytes.len() as u64)
        }
    }

    pub(super) fn set_current_directory(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        match fs::metadata(&host_path) {
            Ok(meta) if meta.is_dir() => {
                self.cwd = parts;
                Ok(1)
            }
            Ok(_) => {
                self.set_last_error(memory, ERROR_DIRECTORY)?;
                Ok(0)
            }
            Err(e) => {
                let code = if e.kind() == io::ErrorKind::NotFound {
                    ERROR_PATH_NOT_FOUND
                } else {
                    io_err_to_win32(&e)
                };
                self.set_last_error(memory, code)?;
                Ok(0)
            }
        }
    }

    pub(super) fn get_full_path_name(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        buf_len: u32,
        buf_ptr: u64,
        file_part_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let raw = if wide {
            read_utf16_z(memory, name_ptr, 1024)?
        } else {
            read_ascii_z(memory, name_ptr, 1024)?
        };
        let (parts, trailing_sep) = match self.normalize_virtual_path(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let mut full = format_virtual_path(&parts);
        if trailing_sep && !parts.is_empty() {
            full.push('\\');
        }
        if wide {
            let units: Vec<u16> = full.encode_utf16().collect();
            let needed = units.len() + 1;
            if buf_len == 0 || (buf_len as usize) < needed {
                return Ok(needed as u64);
            }
            if buf_ptr == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            let mut out = Vec::with_capacity(needed * 2);
            for &u in &units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u16.to_le_bytes());
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            if file_part_ptr != 0 {
                let va = if parts.is_empty() || trailing_sep {
                    0
                } else {
                    let slash = units.iter().rposition(|&u| u == u16::from(b'\\')).unwrap();
                    buf_ptr + ((slash + 1) as u64) * 2
                };
                write_u64(memory, file_part_ptr, va)?;
            }
            Ok(units.len() as u64)
        } else {
            let bytes = full.as_bytes();
            let needed = bytes.len() + 1;
            if buf_len == 0 || (buf_len as usize) < needed {
                return Ok(needed as u64);
            }
            if buf_ptr == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            let mut out = Vec::with_capacity(needed);
            out.extend_from_slice(bytes);
            out.push(0);
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            if file_part_ptr != 0 {
                let va = if parts.is_empty() || trailing_sep {
                    0
                } else {
                    let slash = bytes.iter().rposition(|&b| b == b'\\').unwrap();
                    buf_ptr + (slash + 1) as u64
                };
                write_u64(memory, file_part_ptr, va)?;
            }
            Ok(bytes.len() as u64)
        }
    }

    pub(super) fn collect_find_entries(&self, raw: &str) -> Result<Vec<FindEntry>, u32> {
        let (parts, trailing_sep) = self.normalize_virtual_path(raw)?;
        if parts.is_empty() || trailing_sep {
            return Err(ERROR_FILE_NOT_FOUND);
        }
        let Some((pattern, parent_parts)) = parts.split_last() else {
            return Err(ERROR_FILE_NOT_FOUND);
        };
        let host_parent = self.resolve_host_path(parent_parts)?;
        let read_dir = fs::read_dir(&host_parent).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                ERROR_PATH_NOT_FOUND
            } else {
                io_err_to_win32(&e)
            }
        })?;
        let mut entries = Vec::new();
        for item in read_dir {
            let Ok(entry) = item else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !win32_wildcard_match(pattern, &name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let is_dir = meta.is_dir();
            entries.push(FindEntry {
                name,
                is_dir,
                size: if is_dir { 0 } else { meta.len() },
                mtime: metadata_mtime_filetime(&meta),
            });
        }
        entries.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        if entries.is_empty() {
            return Err(ERROR_FILE_NOT_FOUND);
        }
        Ok(entries)
    }

    pub(super) fn find_first_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        pattern_ptr: u64,
        data_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if pattern_ptr == 0 || data_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(INVALID_HANDLE_VALUE);
        }
        let raw = if wide {
            read_utf16_z(memory, pattern_ptr, 1024)?
        } else {
            read_ascii_z(memory, pattern_ptr, 1024)?
        };
        let entries = match self.collect_find_entries(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(INVALID_HANDLE_VALUE);
            }
        };
        write_find_data(memory, data_ptr, &entries[0], wide)?;
        let handle = self.next_find_handle;
        self.next_find_handle = self.next_find_handle.wrapping_add(4);
        self.finds.insert(handle, FindState { entries, cursor: 1 });
        self.set_last_error(memory, 0)?;
        Ok(handle)
    }

    pub(super) fn find_next_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        data_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if data_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let next_entry = match self.finds.get_mut(&handle) {
            Some(state) => {
                if state.cursor >= state.entries.len() {
                    None
                } else {
                    let entry = state.entries[state.cursor].clone();
                    state.cursor += 1;
                    Some(entry)
                }
            }
            None => {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            }
        };
        let Some(entry) = next_entry else {
            self.set_last_error(memory, ERROR_NO_MORE_FILES)?;
            return Ok(0);
        };
        write_find_data(memory, data_ptr, &entry, wide)?;
        self.set_last_error(memory, 0)?;
        Ok(1)
    }

    pub(super) fn find_close(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        if self.finds.remove(&handle).is_some() {
            Ok(1)
        } else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            Ok(0)
        }
    }

    pub(super) fn remove_directory(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        if parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if let Err(e) = fs::remove_dir(&host_path) {
            let code = match e.kind() {
                io::ErrorKind::NotFound => ERROR_PATH_NOT_FOUND,
                io::ErrorKind::DirectoryNotEmpty => ERROR_DIR_NOT_EMPTY,
                _ => io_err_to_win32(&e),
            };
            self.set_last_error(memory, code)?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn move_file(
        &self,
        memory: &mut GuestAddressSpace,
        src_ptr: u64,
        dst_ptr: u64,
        flags: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if src_ptr == 0 || dst_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let (src_raw, dst_raw) = if wide {
            (
                read_utf16_z(memory, src_ptr, 1024)?,
                read_utf16_z(memory, dst_ptr, 1024)?,
            )
        } else {
            (
                read_ascii_z(memory, src_ptr, 1024)?,
                read_ascii_z(memory, dst_ptr, 1024)?,
            )
        };
        let (src_parts, _) = match self.normalize_virtual_path(&src_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let (dst_parts, _) = match self.normalize_virtual_path(&dst_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if src_parts.is_empty() || dst_parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let src_host = match self.resolve_host_path(&src_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let dst_host = match self.resolve_host_path(&dst_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if !src_host.exists() {
            self.set_last_error(memory, ERROR_FILE_NOT_FOUND)?;
            return Ok(0);
        }
        if dst_host.exists() && (flags & MOVEFILE_REPLACE_EXISTING) == 0 {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(0);
        }
        if let Err(e) = fs::rename(&src_host, &dst_host) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn get_temp_path(
        &self,
        memory: &mut GuestAddressSpace,
        buf_len: u32,
        buf_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        let temp_parts = vec!["temp".to_string()];
        let host_temp = match self.resolve_host_path(&temp_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if let Err(e) = fs::create_dir_all(&host_temp) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        let temp_path = "C:\\temp\\";
        let char_len = temp_path.len();
        let needed = char_len + 1;
        if buf_len == 0 || (buf_len as usize) < needed || buf_ptr == 0 {
            return Ok(needed as u64);
        }
        if wide {
            let mut bytes = Vec::with_capacity(needed * 2);
            for unit in temp_path.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&0u16.to_le_bytes());
            memory.write(buf_ptr, &bytes).map_err(runtime_error)?;
        } else {
            let mut bytes = Vec::with_capacity(needed);
            bytes.extend_from_slice(temp_path.as_bytes());
            bytes.push(0);
            memory.write(buf_ptr, &bytes).map_err(runtime_error)?;
        }
        Ok(char_len as u64)
    }

    pub(super) fn copy_file(
        &self,
        memory: &mut GuestAddressSpace,
        src_ptr: u64,
        dst_ptr: u64,
        fail_if_exists: bool,
        wide: bool,
    ) -> io::Result<u64> {
        if src_ptr == 0 || dst_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let (src_raw, dst_raw) = if wide {
            (
                read_utf16_z(memory, src_ptr, 1024)?,
                read_utf16_z(memory, dst_ptr, 1024)?,
            )
        } else {
            (
                read_ascii_z(memory, src_ptr, 1024)?,
                read_ascii_z(memory, dst_ptr, 1024)?,
            )
        };
        let (src_parts, _) = match self.normalize_virtual_path(&src_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let (dst_parts, _) = match self.normalize_virtual_path(&dst_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if src_parts.is_empty() || dst_parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let src_host = match self.resolve_host_path(&src_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let dst_host = match self.resolve_host_path(&dst_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if !src_host.exists() {
            self.set_last_error(memory, ERROR_FILE_NOT_FOUND)?;
            return Ok(0);
        }
        if fail_if_exists && dst_host.exists() {
            self.set_last_error(memory, ERROR_FILE_EXISTS)?;
            return Ok(0);
        }
        if let Err(e) = fs::copy(&src_host, &dst_host) {
            self.set_last_error(memory, io_err_to_win32(&e))?;
            return Ok(0);
        }
        Ok(1)
    }

    pub(super) fn set_file_attributes(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        attrs: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        if parts.is_empty() {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let meta = match fs::metadata(&host_path) {
            Ok(m) => m,
            Err(e) => {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                return Ok(0);
            }
        };
        if meta.is_file() {
            let mut perms = meta.permissions();
            perms.set_readonly((u64::from(attrs) & FILE_ATTRIBUTE_READONLY) != 0);
            if let Err(e) = fs::set_permissions(&host_path, perms) {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                return Ok(0);
            }
        }
        Ok(1)
    }

    pub(super) fn get_file_attributes_ex(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        info_level: u32,
        info_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 || info_ptr == 0 || info_level != 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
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
                return Ok(0);
            }
        };
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let meta = match fs::metadata(&host_path) {
            Ok(m) => m,
            Err(e) => {
                self.set_last_error(memory, io_err_to_win32(&e))?;
                return Ok(0);
            }
        };
        let attrs = metadata_file_attributes(&meta) as u32;
        let mtime = metadata_mtime_filetime(&meta);
        let size = if meta.is_dir() { 0 } else { meta.len() };
        let mut buf = [0u8; 36];
        buf[0x00..0x04].copy_from_slice(&attrs.to_le_bytes());
        buf[0x04..0x0c].copy_from_slice(&mtime.to_le_bytes());
        buf[0x0c..0x14].copy_from_slice(&mtime.to_le_bytes());
        buf[0x14..0x1c].copy_from_slice(&mtime.to_le_bytes());
        buf[0x1c..0x20].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
        buf[0x20..0x24].copy_from_slice(&(size as u32).to_le_bytes());
        memory.write(info_ptr, &buf).map_err(runtime_error)?;
        Ok(1)
    }

    pub(super) fn get_temp_file_name(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        prefix_ptr: u64,
        unique: u32,
        out_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 || prefix_ptr == 0 || out_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let (path_raw, prefix_raw) = if wide {
            (
                read_utf16_z(memory, path_ptr, 1024)?,
                read_utf16_z(memory, prefix_ptr, 64)?,
            )
        } else {
            (
                read_ascii_z(memory, path_ptr, 1024)?,
                read_ascii_z(memory, prefix_ptr, 64)?,
            )
        };
        let (dir_parts, _) = match self.normalize_virtual_path(&path_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        let host_dir = match self.resolve_host_path(&dir_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_last_error(memory, code)?;
                return Ok(0);
            }
        };
        if !host_dir.is_dir() {
            self.set_last_error(memory, ERROR_DIRECTORY)?;
            return Ok(0);
        }
        let mut prefix: String = prefix_raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(3)
            .collect();
        if prefix.is_empty() {
            prefix.push_str("tmp");
        }
        let chosen_id: u16;
        let file_name: String;
        if unique != 0 {
            chosen_id = (unique & 0xffff) as u16;
            file_name = format!("{prefix}{chosen_id:04X}.TMP");
        } else {
            let mut found = None;
            for _ in 0..=u16::MAX {
                let id = if self.next_temp_id == 0 {
                    1
                } else {
                    self.next_temp_id
                };
                self.next_temp_id = id.wrapping_add(1).max(1);
                let candidate = format!("{prefix}{id:04X}.TMP");
                let host_file = host_dir.join(&candidate);
                if !host_file.exists() {
                    if let Err(e) = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&host_file)
                    {
                        self.set_last_error(memory, io_err_to_win32(&e))?;
                        return Ok(0);
                    }
                    found = Some((id, candidate));
                    break;
                }
            }
            let Some((id, name)) = found else {
                self.set_last_error(memory, ERROR_FILE_EXISTS)?;
                return Ok(0);
            };
            chosen_id = id;
            file_name = name;
        }
        let mut full_parts = dir_parts;
        full_parts.push(file_name);
        let full_virtual = format_virtual_path(&full_parts);
        if wide {
            let mut bytes = Vec::with_capacity((full_virtual.len() + 1) * 2);
            for unit in full_virtual.encode_utf16().take(259) {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&0u16.to_le_bytes());
            memory.write(out_ptr, &bytes).map_err(runtime_error)?;
        } else {
            let mut bytes = Vec::with_capacity(full_virtual.len() + 1);
            bytes.extend_from_slice(&full_virtual.as_bytes()[..full_virtual.len().min(259)]);
            bytes.push(0);
            memory.write(out_ptr, &bytes).map_err(runtime_error)?;
        }
        self.set_last_error(memory, 0)?;
        Ok(u64::from(chosen_id))
    }
}

fn metadata_file_attributes(meta: &fs::Metadata) -> u64 {
    if meta.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else if meta.permissions().readonly() {
        FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_ARCHIVE
    }
}

fn write_find_data(
    memory: &mut GuestAddressSpace,
    data_ptr: u64,
    entry: &FindEntry,
    wide: bool,
) -> io::Result<()> {
    let attrs = if entry.is_dir {
        FILE_ATTRIBUTE_DIRECTORY as u32
    } else {
        FILE_ATTRIBUTE_ARCHIVE as u32
    };
    let total_len = if wide { 592 } else { 320 };
    let mut buf = vec![0u8; total_len];
    buf[0x00..0x04].copy_from_slice(&attrs.to_le_bytes());
    buf[0x04..0x0c].copy_from_slice(&entry.mtime.to_le_bytes());
    buf[0x0c..0x14].copy_from_slice(&entry.mtime.to_le_bytes());
    buf[0x14..0x1c].copy_from_slice(&entry.mtime.to_le_bytes());
    buf[0x1c..0x20].copy_from_slice(&((entry.size >> 32) as u32).to_le_bytes());
    buf[0x20..0x24].copy_from_slice(&(entry.size as u32).to_le_bytes());
    if wide {
        for (i, unit) in entry.name.encode_utf16().take(259).enumerate() {
            let off = 0x2c + i * 2;
            buf[off..off + 2].copy_from_slice(&unit.to_le_bytes());
        }
    } else {
        for (i, byte) in entry.name.as_bytes().iter().take(259).enumerate() {
            buf[0x2c + i] = *byte;
        }
    }
    memory.write(data_ptr, &buf).map_err(runtime_error)
}

fn win32_wildcard_match(pattern: &str, text: &str) -> bool {
    if pattern == "*.*" {
        return true;
    }
    let pat: Vec<u8> = pattern
        .as_bytes()
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    let txt: Vec<u8> = text.as_bytes().iter().map(u8::to_ascii_lowercase).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

pub(super) fn format_virtual_path(parts: &[String]) -> String {
    if parts.is_empty() {
        "C:\\".to_string()
    } else {
        format!("C:\\{}", parts.join("\\"))
    }
}
