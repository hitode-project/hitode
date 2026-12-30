//! Module, console, codepage, system info, time, environment, version, locale, and handle-duplication thunks.

use super::*;
use adv_pe::ExportTarget;
use std::{
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

impl Kernel32Host {
    pub(super) fn get_module_handle(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            return Ok(self.exe_base);
        }
        let raw = if wide {
            read_utf16_z(memory, name_ptr, 260)?
        } else {
            read_ascii_z(memory, name_ptr, 260)?
        };
        let query = raw.to_ascii_lowercase();
        let with_dll = if query.ends_with(".dll") {
            query.clone()
        } else {
            format!("{query}.dll")
        };
        for module in &self.modules {
            if module.name == query || module.name == with_dll {
                return Ok(module.base);
            }
        }
        if let Some(handle) = builtin_module_handle(&with_dll) {
            return Ok(handle);
        }
        write_u32(memory, self.teb_base + 0x68, ERROR_MOD_NOT_FOUND)?;
        Ok(0)
    }

    pub(super) fn get_proc_address(
        &mut self,
        memory: &mut GuestAddressSpace,
        thunks: &mut ThunkTable,
        hmodule: u64,
        proc_name_or_ord: u64,
    ) -> io::Result<u64> {
        if proc_name_or_ord == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let is_ordinal = (proc_name_or_ord >> 16) == 0;
        let query = if is_ordinal {
            super::super::ExportLookup::Ordinal(proc_name_or_ord as u16)
        } else {
            super::super::ExportLookup::Name(read_ascii_z(memory, proc_name_or_ord, 260)?)
        };
        if let Some(builtin_dll) = builtin_dll_for_handle(hmodule) {
            if let super::super::ExportLookup::Name(ref name) = query
                && let Some(thunk) = Thunk::resolve(builtin_dll, name)
            {
                return thunks.register(thunk);
            }
            self.set_last_error(memory, ERROR_PROC_NOT_FOUND)?;
            return Ok(0);
        }
        let Some(start_idx) = self.modules.iter().position(|m| m.base == hmodule) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        let mut cur_dll = self.modules[start_idx].name.clone();
        let mut cur_sym = query;
        for _ in 0..super::super::MAX_FORWARDER_DEPTH {
            if let Some(module) = self.modules.iter().find(|m| m.name == cur_dll) {
                let export = match &cur_sym {
                    super::super::ExportLookup::Name(name) => module
                        .exports
                        .iter()
                        .find(|e| e.name.as_deref() == Some(name.as_str())),
                    super::super::ExportLookup::Ordinal(ord) => {
                        module.exports.iter().find(|e| e.ordinal == *ord)
                    }
                };
                let Some(entry) = export else {
                    break;
                };
                match &entry.target {
                    ExportTarget::Rva(rva) => return Ok(module.base + u64::from(*rva)),
                    ExportTarget::Forwarder(fwd) => {
                        let Ok((next_dll, next_sym)) = super::super::parse_forwarder(fwd) else {
                            break;
                        };
                        cur_dll = next_dll;
                        cur_sym = next_sym;
                    }
                }
            } else if Thunk::is_builtin_dll(&cur_dll) {
                if let super::super::ExportLookup::Name(ref name) = cur_sym
                    && let Some(thunk) = Thunk::resolve(&cur_dll, name)
                {
                    return thunks.register(thunk);
                }
                break;
            } else {
                break;
            }
        }
        self.set_last_error(memory, ERROR_PROC_NOT_FOUND)?;
        Ok(0)
    }

    pub(super) fn ensure_crt_strings(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        if self.crt_strings_page != 0 {
            return Ok(self.crt_strings_page);
        }
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let base = self
            .alloc_pages(memory, ALLOC_GRANULARITY, PAGE, rw)?
            .ok_or_else(|| runtime_error("AMD64 CRT strings allocation failed"))?;
        // +0x000: GetCommandLineA, +0x100: GetCommandLineW,
        // +0x300: GetEnvironmentStringsA (double NUL), +0x310: GetEnvironmentStringsW (double NUL).
        memory
            .write(base, DEFAULT_EXE_PATH.as_bytes())
            .map_err(runtime_error)?;
        let wide: Vec<u8> = DEFAULT_EXE_PATH
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write(base + 0x100, &wide).map_err(runtime_error)?;
        self.crt_strings_page = base;
        Ok(base)
    }

    pub(super) fn get_module_file_name(
        &self,
        memory: &mut GuestAddressSpace,
        hmodule: u64,
        buf_ptr: u64,
        size: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if buf_ptr == 0 || size == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let path = if hmodule == 0 || hmodule == self.exe_base {
            DEFAULT_EXE_PATH.to_string()
        } else if let Some(builtin) = builtin_dll_for_handle(hmodule) {
            format!("C:\\Windows\\System32\\{builtin}")
        } else if let Some(m) = self.modules.iter().find(|m| m.base == hmodule) {
            format!("C:\\{}", m.name)
        } else {
            self.set_last_error(memory, ERROR_MOD_NOT_FOUND)?;
            return Ok(0);
        };
        let cap = size as usize;
        if wide {
            let units: Vec<u16> = path.encode_utf16().collect();
            let truncated = units.len() >= cap;
            let copy_len = units.len().min(cap - 1);
            let mut out = Vec::with_capacity((copy_len + 1) * 2);
            for &u in &units[..copy_len] {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u16.to_le_bytes());
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            if truncated {
                self.set_last_error(memory, ERROR_INSUFFICIENT_BUFFER)?;
                Ok(u64::from(size))
            } else {
                self.set_last_error(memory, 0)?;
                Ok(copy_len as u64)
            }
        } else {
            let bytes = path.as_bytes();
            let truncated = bytes.len() >= cap;
            let copy_len = bytes.len().min(cap - 1);
            let mut out = Vec::with_capacity(copy_len + 1);
            out.extend_from_slice(&bytes[..copy_len]);
            out.push(0);
            memory.write(buf_ptr, &out).map_err(runtime_error)?;
            if truncated {
                self.set_last_error(memory, ERROR_INSUFFICIENT_BUFFER)?;
                Ok(u64::from(size))
            } else {
                self.set_last_error(memory, 0)?;
                Ok(copy_len as u64)
            }
        }
    }

    pub(super) fn get_console_mode(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        mode_ptr: u64,
    ) -> io::Result<u64> {
        if mode_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let idx = match handle {
            HANDLE_STDIN => 0,
            HANDLE_STDOUT => 1,
            HANDLE_STDERR => 2,
            _ => {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            }
        };
        write_u32(memory, mode_ptr, self.console_modes[idx])?;
        Ok(1)
    }

    pub(super) fn set_console_mode(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        mode: u32,
    ) -> io::Result<u64> {
        let idx = match handle {
            HANDLE_STDIN => 0,
            HANDLE_STDOUT => 1,
            HANDLE_STDERR => 2,
            _ => {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            }
        };
        self.console_modes[idx] = mode;
        Ok(1)
    }

    pub(super) fn write_console_w(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        buf_ptr: u64,
        chars: u32,
        written_ptr: u64,
        reserved: u64,
    ) -> io::Result<u64> {
        if reserved != 0 || !matches!(handle, HANDLE_STDOUT | HANDLE_STDERR) {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        let count = chars as usize;
        if count > MAX_WRITE_CHUNK / 2 {
            self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        }
        let mut raw = vec![0u8; count * 2];
        if count > 0 {
            memory.read(buf_ptr, &mut raw).map_err(runtime_error)?;
        }
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        let text = String::from_utf16_lossy(&units);
        let res = if handle == HANDLE_STDOUT {
            let mut out = io::stdout().lock();
            out.write_all(text.as_bytes()).and_then(|()| out.flush())
        } else {
            let mut err = io::stderr().lock();
            err.write_all(text.as_bytes()).and_then(|()| err.flush())
        };
        if res.is_err() {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        if written_ptr != 0 {
            write_u32(memory, written_ptr, chars)?;
        }
        Ok(1)
    }

    pub(super) fn get_cp_info(
        &self,
        memory: &mut GuestAddressSpace,
        code_page: u32,
        info_ptr: u64,
    ) -> io::Result<u64> {
        if info_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let max_char_size = match code_page {
            0 | 1 | 3 | 65001 => 4u32,
            1252 | 20127 | 28591 => 1u32,
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
        };
        let mut info = [0u8; 20];
        info[..4].copy_from_slice(&max_char_size.to_le_bytes());
        info[4] = b'?';
        memory.write(info_ptr, &info).map_err(runtime_error)?;
        Ok(1)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn multi_byte_to_wide_char(
        &self,
        memory: &mut GuestAddressSpace,
        code_page: u32,
        flags: u32,
        src_ptr: u64,
        src_len: i32,
        dst_ptr: u64,
        dst_cap: i32,
    ) -> io::Result<u64> {
        const MB_ERR_INVALID_CHARS: u32 = 0x08;
        if src_ptr == 0 || src_len == 0 || dst_cap < 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let input = if src_len < 0 {
            let mut bytes = Vec::new();
            for i in 0..MAX_WRITE_CHUNK {
                let mut b = [0u8; 1];
                memory
                    .read(src_ptr + i as u64, &mut b)
                    .map_err(runtime_error)?;
                bytes.push(b[0]);
                if b[0] == 0 {
                    break;
                }
            }
            bytes
        } else {
            let count = (src_len as usize).min(MAX_WRITE_CHUNK);
            let mut bytes = vec![0u8; count];
            memory.read(src_ptr, &mut bytes).map_err(runtime_error)?;
            bytes
        };
        let units: Vec<u16> = match code_page {
            0 | 1 | 3 | 65001 => {
                if flags & MB_ERR_INVALID_CHARS != 0 {
                    let Ok(s) = std::str::from_utf8(&input) else {
                        self.set_last_error(memory, ERROR_NO_UNICODE_TRANSLATION)?;
                        return Ok(0);
                    };
                    s.encode_utf16().collect()
                } else {
                    String::from_utf8_lossy(&input).encode_utf16().collect()
                }
            }
            1252 | 20127 | 28591 => input.into_iter().map(u16::from).collect(),
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
        };
        if dst_cap == 0 {
            return Ok(units.len() as u64);
        }
        if dst_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        if (dst_cap as usize) < units.len() {
            self.set_last_error(memory, ERROR_INSUFFICIENT_BUFFER)?;
            return Ok(0);
        }
        let mut out = Vec::with_capacity(units.len() * 2);
        for u in &units {
            out.extend_from_slice(&u.to_le_bytes());
        }
        memory.write(dst_ptr, &out).map_err(runtime_error)?;
        Ok(units.len() as u64)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn wide_char_to_multi_byte(
        &self,
        memory: &mut GuestAddressSpace,
        code_page: u32,
        flags: u32,
        src_ptr: u64,
        src_len: i32,
        dst_ptr: u64,
        dst_cap: i32,
        default_ptr: u64,
        used_default_ptr: u64,
    ) -> io::Result<u64> {
        const WC_ERR_INVALID_CHARS: u32 = 0x80;
        if src_ptr == 0 || src_len == 0 || dst_cap < 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        if code_page == 65001 && (default_ptr != 0 || used_default_ptr != 0) {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let units = if src_len < 0 {
            let mut list = Vec::new();
            for i in 0..(MAX_WRITE_CHUNK / 2) {
                let mut b = [0u8; 2];
                memory
                    .read(src_ptr + (i as u64) * 2, &mut b)
                    .map_err(runtime_error)?;
                let u = u16::from_le_bytes(b);
                list.push(u);
                if u == 0 {
                    break;
                }
            }
            list
        } else {
            let count = (src_len as usize).min(MAX_WRITE_CHUNK / 2);
            let mut raw = vec![0u8; count * 2];
            memory.read(src_ptr, &mut raw).map_err(runtime_error)?;
            raw.as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect()
        };
        let mut used_default = false;
        let bytes: Vec<u8> = match code_page {
            0 | 1 | 3 | 65001 => {
                if flags & WC_ERR_INVALID_CHARS != 0 {
                    let Ok(s) = String::from_utf16(&units) else {
                        self.set_last_error(memory, ERROR_NO_UNICODE_TRANSLATION)?;
                        return Ok(0);
                    };
                    s.into_bytes()
                } else {
                    String::from_utf16_lossy(&units).into_bytes()
                }
            }
            1252 | 20127 | 28591 => {
                let default_ch = if default_ptr != 0 {
                    let mut b = [0u8; 1];
                    memory.read(default_ptr, &mut b).map_err(runtime_error)?;
                    b[0]
                } else {
                    b'?'
                };
                let max_val = if code_page == 20127 { 0x7fu16 } else { 0xffu16 };
                units
                    .into_iter()
                    .map(|u| {
                        if u <= max_val {
                            u as u8
                        } else {
                            used_default = true;
                            default_ch
                        }
                    })
                    .collect()
            }
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
        };
        if dst_cap == 0 {
            if used_default_ptr != 0 {
                write_u32(memory, used_default_ptr, u32::from(used_default))?;
            }
            return Ok(bytes.len() as u64);
        }
        if dst_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        if (dst_cap as usize) < bytes.len() {
            self.set_last_error(memory, ERROR_INSUFFICIENT_BUFFER)?;
            return Ok(0);
        }
        memory.write(dst_ptr, &bytes).map_err(runtime_error)?;
        if used_default_ptr != 0 {
            write_u32(memory, used_default_ptr, u32::from(used_default))?;
        }
        Ok(bytes.len() as u64)
    }

    pub(super) fn get_string_type_w(
        &self,
        memory: &mut GuestAddressSpace,
        info_type: u32,
        src_ptr: u64,
        src_len: i32,
        out_ptr: u64,
    ) -> io::Result<u64> {
        if info_type != 1 || src_ptr == 0 || out_ptr == 0 || src_len == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let units = if src_len < 0 {
            let mut list = Vec::new();
            for i in 0..(MAX_WRITE_CHUNK / 2) {
                let mut b = [0u8; 2];
                memory
                    .read(src_ptr + (i as u64) * 2, &mut b)
                    .map_err(runtime_error)?;
                let u = u16::from_le_bytes(b);
                list.push(u);
                if u == 0 {
                    break;
                }
            }
            list
        } else {
            let count = (src_len as usize).min(MAX_WRITE_CHUNK / 2);
            let mut raw = vec![0u8; count * 2];
            memory.read(src_ptr, &mut raw).map_err(runtime_error)?;
            raw.as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect()
        };
        let mut out = Vec::with_capacity(units.len() * 2);
        for u in units {
            let mut mask = 0u16;
            if let Some(ch) = char::from_u32(u32::from(u)) {
                if ch.is_uppercase() {
                    mask |= 0x0001; // C1_UPPER
                }
                if ch.is_lowercase() {
                    mask |= 0x0002; // C1_LOWER
                }
                if ch.is_ascii_digit() {
                    mask |= 0x0004; // C1_DIGIT
                }
                if ch.is_whitespace() {
                    mask |= 0x0008; // C1_SPACE
                }
                if ch.is_ascii_punctuation() {
                    mask |= 0x0010; // C1_PUNCT
                }
                if ch.is_control() {
                    mask |= 0x0020; // C1_CNTRL
                }
                if matches!(ch, ' ' | '\t') {
                    mask |= 0x0040; // C1_BLANK
                }
                if ch.is_ascii_hexdigit() {
                    mask |= 0x0080; // C1_XDIGIT
                }
                if ch.is_alphabetic() {
                    mask |= 0x0100; // C1_ALPHA
                }
            }
            out.extend_from_slice(&mask.to_le_bytes());
        }
        memory.write(out_ptr, &out).map_err(runtime_error)?;
        Ok(1)
    }

    pub(super) fn get_system_info(
        &self,
        memory: &mut GuestAddressSpace,
        out_ptr: u64,
    ) -> io::Result<u64> {
        if out_ptr == 0 {
            return Ok(0);
        }
        let mut buf = [0u8; 48];
        buf[0x00..0x02].copy_from_slice(&9u16.to_le_bytes()); // PROCESSOR_ARCHITECTURE_AMD64
        buf[0x04..0x08].copy_from_slice(&(PAGE as u32).to_le_bytes());
        buf[0x08..0x10].copy_from_slice(&ALLOC_GRANULARITY.to_le_bytes());
        buf[0x10..0x18].copy_from_slice(&self.module_limit.saturating_sub(1).to_le_bytes());
        buf[0x18..0x20].copy_from_slice(&1u64.to_le_bytes()); // dwActiveProcessorMask
        buf[0x20..0x24].copy_from_slice(&1u32.to_le_bytes()); // dwNumberOfProcessors
        buf[0x24..0x28].copy_from_slice(&8664u32.to_le_bytes()); // PROCESSOR_AMD_X8664
        buf[0x28..0x2c].copy_from_slice(&(ALLOC_GRANULARITY as u32).to_le_bytes());
        buf[0x2c..0x2e].copy_from_slice(&6u16.to_le_bytes()); // wProcessorLevel
        memory.write(out_ptr, &buf).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn get_system_time(
        &self,
        memory: &mut GuestAddressSpace,
        out_ptr: u64,
    ) -> io::Result<u64> {
        if out_ptr == 0 {
            return Ok(0);
        }
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let total_secs = dur.as_secs();
        let millis = (dur.subsec_millis()) as u16;
        let days = (total_secs / 86_400) as i64;
        let sod = total_secs % 86_400;
        let hour = (sod / 3_600) as u16;
        let minute = ((sod % 3_600) / 60) as u16;
        let second = (sod % 60) as u16;
        let dow = ((days + 4).rem_euclid(7)) as u16; // 1970-01-01 was Thursday (4)
        let (year, month, day) = civil_from_days(days);
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&year.to_le_bytes());
        buf[2..4].copy_from_slice(&month.to_le_bytes());
        buf[4..6].copy_from_slice(&dow.to_le_bytes());
        buf[6..8].copy_from_slice(&day.to_le_bytes());
        buf[8..10].copy_from_slice(&hour.to_le_bytes());
        buf[10..12].copy_from_slice(&minute.to_le_bytes());
        buf[12..14].copy_from_slice(&second.to_le_bytes());
        buf[14..16].copy_from_slice(&millis.to_le_bytes());
        memory.write(out_ptr, &buf).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn get_environment_variable(
        &self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        buf_ptr: u64,
        buf_size: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let name = if wide {
            read_utf16_z(memory, name_ptr, 256)?
        } else {
            read_ascii_z(memory, name_ptr, 256)?
        };
        let Some(value) = self.env_vars.get(&name.to_ascii_uppercase()) else {
            self.set_last_error(memory, ERROR_ENVVAR_NOT_FOUND)?;
            return Ok(0);
        };
        write_win32_string_query(memory, buf_ptr, buf_size, value, wide, false)
    }

    pub(super) fn set_environment_variable(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        value_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let name = if wide {
            read_utf16_z(memory, name_ptr, 256)?
        } else {
            read_ascii_z(memory, name_ptr, 256)?
        };
        if name.is_empty() || name.contains('=') {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let key = name.to_ascii_uppercase();
        if value_ptr == 0 {
            self.env_vars.remove(&key);
        } else {
            let value = if wide {
                read_utf16_z(memory, value_ptr, 4096)?
            } else {
                read_ascii_z(memory, value_ptr, 4096)?
            };
            self.env_vars.insert(key, value);
        }
        Ok(1)
    }

    pub(super) fn expand_environment_strings(
        &self,
        memory: &mut GuestAddressSpace,
        src_ptr: u64,
        dst_ptr: u64,
        buf_size: u32,
        wide: bool,
    ) -> io::Result<u64> {
        if src_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let src = if wide {
            read_utf16_z(memory, src_ptr, 4096)?
        } else {
            read_ascii_z(memory, src_ptr, 4096)?
        };
        let mut out = String::with_capacity(src.len());
        let mut rest = src.as_str();
        while let Some(start) = rest.find('%') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            if let Some(end) = after.find('%') {
                let var = &after[..end];
                if !var.is_empty() {
                    if let Some(val) = self.env_vars.get(&var.to_ascii_uppercase()) {
                        out.push_str(val);
                    } else {
                        out.push('%');
                        out.push_str(var);
                        out.push('%');
                    }
                } else {
                    out.push_str("%%");
                }
                rest = &after[end + 1..];
            } else {
                out.push('%');
                rest = after;
            }
        }
        out.push_str(rest);
        write_win32_string_query(memory, dst_ptr, buf_size, &out, wide, true)
    }

    pub(super) fn get_version_ex(
        &self,
        memory: &mut GuestAddressSpace,
        info_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if info_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let mut sz_bytes = [0u8; 4];
        memory
            .read(info_ptr, &mut sz_bytes)
            .map_err(runtime_error)?;
        let sz = u32::from_le_bytes(sz_bytes) as usize;
        let (base_sz, ex_sz) = if wide { (276, 284) } else { (148, 156) };
        if sz != base_sz && sz != ex_sz {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let mut buf = vec![0u8; sz];
        buf[0x00..0x04].copy_from_slice(&(sz as u32).to_le_bytes());
        buf[0x04..0x08].copy_from_slice(&10u32.to_le_bytes()); // dwMajorVersion
        buf[0x08..0x0c].copy_from_slice(&0u32.to_le_bytes()); // dwMinorVersion
        buf[0x0c..0x10].copy_from_slice(&19045u32.to_le_bytes()); // dwBuildNumber
        buf[0x10..0x14].copy_from_slice(&2u32.to_le_bytes()); // VER_PLATFORM_WIN32_NT
        if sz == ex_sz {
            buf[sz - 2] = 1; // VER_NT_WORKSTATION
        }
        memory.write(info_ptr, &buf).map_err(runtime_error)?;
        Ok(1)
    }

    pub(super) fn get_locale_info(
        &self,
        memory: &mut GuestAddressSpace,
        lc_type: u32,
        data_ptr: u64,
        cch_data: i32,
        wide: bool,
    ) -> io::Result<u64> {
        if cch_data < 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let value = match lc_type & 0x1fff {
            0x000b => "437",
            0x000e => ".",
            0x000f => ",",
            0x0014 => "$",
            0x001d => "/",
            0x001e => ":",
            0x0059 => "en",
            0x005a => "US",
            0x005c => "en-US",
            0x1004 => "1252",
            _ => {
                self.set_last_error(memory, ERROR_INVALID_FLAGS)?;
                return Ok(0);
            }
        };
        let needed = if wide {
            value.encode_utf16().count() + 1
        } else {
            value.len() + 1
        };
        if cch_data == 0 {
            return Ok(needed as u64);
        }
        if (cch_data as usize) < needed || data_ptr == 0 {
            self.set_last_error(memory, ERROR_INSUFFICIENT_BUFFER)?;
            return Ok(0);
        }
        write_win32_string_query(memory, data_ptr, cch_data as u32, value, wide, true)
    }

    pub(super) fn duplicate_handle(
        &mut self,
        memory: &mut GuestAddressSpace,
        src_proc: u64,
        src_handle: u64,
        dst_proc: u64,
        dst_ptr: u64,
        options: u32,
    ) -> io::Result<u64> {
        if src_proc != u64::MAX || dst_proc != u64::MAX {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        if dst_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let close_src = (options & DUPLICATE_CLOSE_SOURCE) != 0;
        let new_handle = if matches!(src_handle, HANDLE_STDIN | HANDLE_STDOUT | HANDLE_STDERR) {
            src_handle
        } else if let Some(open) = self.files.get(&src_handle) {
            let cloned = match open.file.try_clone() {
                Ok(f) => f,
                Err(e) => {
                    self.set_last_error(memory, io_err_to_win32(&e))?;
                    return Ok(0);
                }
            };
            let dup = OpenFile {
                file: cloned,
                readable: open.readable,
                writable: open.writable,
                append: open.append,
                pos: open.pos,
                size: open.size,
                ctime: open.ctime,
                atime: open.atime,
                mtime: open.mtime,
            };
            let h = self.next_file_handle;
            self.next_file_handle = self.next_file_handle.wrapping_add(4);
            self.files.insert(h, dup);
            if close_src {
                self.files.remove(&src_handle);
                self.file_locks.retain(|l| l.handle != src_handle);
            }
            h
        } else if let Some(ev) = self.events.get(&src_handle).cloned() {
            let h = self.next_event_handle;
            self.next_event_handle = self.next_event_handle.wrapping_add(4);
            self.events.insert(h, ev);
            if close_src {
                self.events.remove(&src_handle);
            }
            h
        } else if let Some(mtx) = self.mutexes.get(&src_handle).cloned() {
            let h = self.next_mutex_handle;
            self.next_mutex_handle = self.next_mutex_handle.wrapping_add(4);
            self.mutexes.insert(h, mtx);
            if close_src {
                self.mutexes.remove(&src_handle);
            }
            h
        } else if let Some(sem) = self.semaphores.get(&src_handle).cloned() {
            let h = self.next_semaphore_handle;
            self.next_semaphore_handle = self.next_semaphore_handle.wrapping_add(4);
            self.semaphores.insert(h, sem);
            if close_src {
                self.semaphores.remove(&src_handle);
            }
            h
        } else if let Some(map) = self.mappings.get(&src_handle).cloned() {
            let h = self.next_mapping_handle;
            self.next_mapping_handle = self.next_mapping_handle.wrapping_add(4);
            self.mappings.insert(h, map);
            if close_src {
                self.mappings.remove(&src_handle);
            }
            h
        } else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        write_u64(memory, dst_ptr, new_handle)?;
        Ok(1)
    }
}

pub(super) fn default_env_vars() -> HashMap<String, String> {
    HashMap::from([
        ("TEMP".to_string(), "C:\\temp".to_string()),
        ("TMP".to_string(), "C:\\temp".to_string()),
        ("SYSTEMDRIVE".to_string(), "C:".to_string()),
        ("SYSTEMROOT".to_string(), "C:\\Windows".to_string()),
        ("WINDIR".to_string(), "C:\\Windows".to_string()),
        ("USERPROFILE".to_string(), "C:\\".to_string()),
    ])
}

fn write_win32_string_query(
    memory: &mut GuestAddressSpace,
    buf_ptr: u64,
    buf_size: u32,
    value: &str,
    wide: bool,
    include_nul_on_success: bool,
) -> io::Result<u64> {
    if wide {
        let units: Vec<u16> = value.encode_utf16().collect();
        let needed = units.len() + 1;
        if buf_size == 0 || (buf_size as usize) < needed || buf_ptr == 0 {
            return Ok(needed as u64);
        }
        let mut bytes = Vec::with_capacity(needed * 2);
        for u in &units {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        bytes.extend_from_slice(&0u16.to_le_bytes());
        memory.write(buf_ptr, &bytes).map_err(runtime_error)?;
        Ok(if include_nul_on_success {
            needed
        } else {
            units.len()
        } as u64)
    } else {
        let needed = value.len() + 1;
        if buf_size == 0 || (buf_size as usize) < needed || buf_ptr == 0 {
            return Ok(needed as u64);
        }
        let mut bytes = Vec::with_capacity(needed);
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
        memory.write(buf_ptr, &bytes).map_err(runtime_error)?;
        Ok(if include_nul_on_success {
            needed
        } else {
            value.len()
        } as u64)
    }
}

fn civil_from_days(days: i64) -> (u16, u16, u16) {
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as u16, m as u16, d as u16)
}
