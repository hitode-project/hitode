//! Dynamic CRT (`ucrtbase.dll`, `vcruntime140.dll`, `msvcrt.dll`, `api-ms-win-crt-*`) thunks.

use super::*;
use std::{
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
};

pub(super) const CRT_MAX_BYTES: usize = 16 << 20;
pub(super) const CRT_FILE_SIZE: u64 = 0x40;
const CRT_OFF_STDIN: u64 = 0x000;
const CRT_OFF_STDOUT: u64 = 0x040;
const CRT_OFF_STDERR: u64 = 0x080;
const CRT_OFF_ERRNO: u64 = 0x100;
const CRT_OFF_ARGC: u64 = 0x110;
const CRT_OFF_ARGV_PTR: u64 = 0x118;
const CRT_OFF_WARGV_PTR: u64 = 0x120;
const CRT_OFF_ARGV_ARRAY: u64 = 0x140;
const CRT_OFF_WARGV_ARRAY: u64 = 0x160;
const CRT_OFF_ENV_EMPTY: u64 = 0x180;
const CRT_OFF_ARG0_A: u64 = 0x200;
const CRT_OFF_ARG0_W: u64 = 0x300;
pub(super) const CRT_EOF: u64 = (-1_i32 as u32) as u64;
pub(super) const CRT_WEOF: u64 = 0xffff;
pub(super) const CRT_NEG1_64: u64 = u64::MAX;

pub(super) const CRT_ENOENT: u32 = 2;
pub(super) const CRT_EBADF: u32 = 9;
pub(super) const CRT_ENOMEM: u32 = 12;
pub(super) const CRT_EACCES: u32 = 13;
pub(super) const CRT_EEXIST: u32 = 17;
pub(super) const CRT_EINVAL: u32 = 22;
pub(super) const CRT_ERANGE: u32 = 34;

pub(super) struct CrtStream {
    pub(super) fd: i32,
    pub(super) file: File,
    pub(super) readable: bool,
    pub(super) writable: bool,
    pub(super) append: bool,
    pub(super) eof: bool,
    pub(super) error: bool,
    pub(super) unget_buf: Option<u8>,
}

impl Kernel32Host {
    pub(super) fn ensure_crt_state(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        if self.crt_state_page != 0 {
            return Ok(self.crt_state_page);
        }
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let base = self
            .alloc_pages(memory, ALLOC_GRANULARITY, PAGE, rw)?
            .ok_or_else(|| runtime_error("AMD64 CRT state page allocation failed"))?;
        memory
            .write(base + CRT_OFF_ARG0_A, DEFAULT_EXE_PATH.as_bytes())
            .map_err(runtime_error)?;
        let wide: Vec<u8> = DEFAULT_EXE_PATH
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        memory
            .write(base + CRT_OFF_ARG0_W, &wide)
            .map_err(runtime_error)?;
        write_u32(memory, base + CRT_OFF_ARGC, 1)?;
        write_u64(memory, base + CRT_OFF_ARGV_ARRAY, base + CRT_OFF_ARG0_A)?;
        write_u64(memory, base + CRT_OFF_ARGV_PTR, base + CRT_OFF_ARGV_ARRAY)?;
        write_u64(memory, base + CRT_OFF_WARGV_ARRAY, base + CRT_OFF_ARG0_W)?;
        write_u64(memory, base + CRT_OFF_WARGV_PTR, base + CRT_OFF_WARGV_ARRAY)?;
        self.crt_state_page = base;
        Ok(base)
    }

    pub(super) fn crt_errno_ptr(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        Ok(self.ensure_crt_state(memory)? + CRT_OFF_ERRNO)
    }

    pub(super) fn set_crt_errno(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
    ) -> io::Result<()> {
        let ptr = self.crt_errno_ptr(memory)?;
        write_u32(memory, ptr, code)
    }

    pub(super) fn crt_iob_func(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
    ) -> io::Result<u64> {
        let base = self.ensure_crt_state(memory)?;
        Ok(match index {
            0 => base + CRT_OFF_STDIN,
            1 => base + CRT_OFF_STDOUT,
            2 => base + CRT_OFF_STDERR,
            _ => 0,
        })
    }

    pub(super) fn crt_p_argc(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        Ok(self.ensure_crt_state(memory)? + CRT_OFF_ARGC)
    }

    pub(super) fn crt_p_argv(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        Ok(self.ensure_crt_state(memory)? + CRT_OFF_ARGV_PTR)
    }

    pub(super) fn crt_p_wargv(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        Ok(self.ensure_crt_state(memory)? + CRT_OFF_WARGV_PTR)
    }

    pub(super) fn crt_initial_env(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        Ok(self.ensure_crt_state(memory)? + CRT_OFF_ENV_EMPTY)
    }

    pub(super) fn crt_malloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        size: u64,
    ) -> io::Result<u64> {
        self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, size)
    }

    pub(super) fn crt_calloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        nmemb: u64,
        size: u64,
    ) -> io::Result<u64> {
        let Some(total) = nmemb.checked_mul(size) else {
            return Ok(0);
        };
        self.heap_alloc(memory, PROCESS_HEAP_HANDLE, HEAP_ZERO_MEMORY, total)
    }

    pub(super) fn crt_realloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        ptr: u64,
        size: u64,
    ) -> io::Result<u64> {
        if ptr == 0 {
            return self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, size);
        }
        if size == 0 {
            let _ = self.heap_free(memory, PROCESS_HEAP_HANDLE, ptr)?;
            return Ok(0);
        }
        self.heap_realloc(memory, PROCESS_HEAP_HANDLE, 0, ptr, size)
    }

    pub(super) fn crt_free(&mut self, memory: &mut GuestAddressSpace, ptr: u64) -> io::Result<u64> {
        let _ = self.heap_free(memory, PROCESS_HEAP_HANDLE, ptr)?;
        Ok(0)
    }

    pub(super) fn crt_memcpy(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
        len: u64,
    ) -> io::Result<u64> {
        let n = usize::try_from(len)
            .ok()
            .filter(|&v| v <= CRT_MAX_BYTES)
            .ok_or_else(|| runtime_error("CRT memory copy exceeds limit"))?;
        if n > 0 && dst != src {
            let mut buf = vec![0u8; n];
            memory.read(src, &mut buf).map_err(runtime_error)?;
            memory.write(dst, &buf).map_err(runtime_error)?;
        }
        Ok(dst)
    }

    pub(super) fn crt_memset(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        val: u32,
        len: u64,
    ) -> io::Result<u64> {
        let n = usize::try_from(len)
            .ok()
            .filter(|&v| v <= CRT_MAX_BYTES)
            .ok_or_else(|| runtime_error("CRT memset exceeds limit"))?;
        if n > 0 {
            let buf = vec![val as u8; n];
            memory.write(dst, &buf).map_err(runtime_error)?;
        }
        Ok(dst)
    }

    pub(super) fn crt_memcmp(
        &self,
        memory: &GuestAddressSpace,
        a: u64,
        b: u64,
        len: u64,
    ) -> io::Result<u64> {
        let n = usize::try_from(len)
            .ok()
            .filter(|&v| v <= CRT_MAX_BYTES)
            .ok_or_else(|| runtime_error("CRT memcmp exceeds limit"))?;
        if n == 0 || a == b {
            return Ok(0);
        }
        let mut ba = vec![0u8; n];
        let mut bb = vec![0u8; n];
        memory.read(a, &mut ba).map_err(runtime_error)?;
        memory.read(b, &mut bb).map_err(runtime_error)?;
        let cmp: i32 = match ba.cmp(&bb) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        Ok(u64::from(cmp as u32))
    }

    pub(super) fn crt_memchr(
        &self,
        memory: &GuestAddressSpace,
        ptr: u64,
        ch: u32,
        len: u64,
    ) -> io::Result<u64> {
        let n = usize::try_from(len)
            .ok()
            .filter(|&v| v <= CRT_MAX_BYTES)
            .ok_or_else(|| runtime_error("CRT memchr exceeds limit"))?;
        let needle = ch as u8;
        let mut buf = vec![0u8; n];
        if n > 0 {
            memory.read(ptr, &mut buf).map_err(runtime_error)?;
        }
        if let Some(pos) = buf.iter().position(|&b| b == needle) {
            Ok(ptr + pos as u64)
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_strlen(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        max_len: usize,
    ) -> io::Result<u64> {
        let limit = max_len.min(CRT_MAX_BYTES);
        for i in 0..limit {
            let mut b = [0u8; 1];
            memory
                .read(s.wrapping_add(i as u64), &mut b)
                .map_err(runtime_error)?;
            if b[0] == 0 {
                return Ok(i as u64);
            }
        }
        Ok(limit as u64)
    }

    pub(super) fn crt_strcmp(
        &self,
        memory: &GuestAddressSpace,
        a: u64,
        b: u64,
        max_len: usize,
    ) -> io::Result<u64> {
        let limit = max_len.min(CRT_MAX_BYTES);
        for i in 0..limit {
            let mut ba = [0u8; 1];
            let mut bb = [0u8; 1];
            memory
                .read(a.wrapping_add(i as u64), &mut ba)
                .map_err(runtime_error)?;
            memory
                .read(b.wrapping_add(i as u64), &mut bb)
                .map_err(runtime_error)?;
            if ba[0] != bb[0] {
                let cmp: i32 = if ba[0] < bb[0] { -1 } else { 1 };
                return Ok(u64::from(cmp as u32));
            }
            if ba[0] == 0 {
                return Ok(0);
            }
        }
        Ok(0)
    }

    pub(super) fn crt_strchr(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        ch: u32,
        last: bool,
    ) -> io::Result<u64> {
        let needle = ch as u8;
        let mut found = 0u64;
        for i in 0..CRT_MAX_BYTES {
            let addr = s.wrapping_add(i as u64);
            let mut b = [0u8; 1];
            memory.read(addr, &mut b).map_err(runtime_error)?;
            if b[0] == needle {
                found = addr;
                if !last {
                    return Ok(found);
                }
            }
            if b[0] == 0 {
                return Ok(found);
            }
        }
        Ok(found)
    }

    pub(super) fn crt_strcpy(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
    ) -> io::Result<u64> {
        let mut bytes = read_c_bytes(memory, src, CRT_MAX_BYTES)?;
        bytes.push(0);
        memory.write(dst, &bytes).map_err(runtime_error)?;
        Ok(dst)
    }

    pub(super) fn crt_strncpy(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
        n: u64,
    ) -> io::Result<u64> {
        let limit = usize::try_from(n)
            .ok()
            .filter(|&v| v <= CRT_MAX_BYTES)
            .ok_or_else(|| runtime_error("CRT strncpy exceeds limit"))?;
        if limit == 0 {
            return Ok(dst);
        }
        let raw = read_c_bytes(memory, src, limit)?;
        let mut out = vec![0u8; limit];
        let copy_len = raw.len().min(limit);
        out[..copy_len].copy_from_slice(&raw[..copy_len]);
        memory.write(dst, &out).map_err(runtime_error)?;
        Ok(dst)
    }

    pub(super) fn crt_strcat(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
    ) -> io::Result<u64> {
        let dst_len = self.crt_strlen(memory, dst, CRT_MAX_BYTES)?;
        let mut bytes = read_c_bytes(memory, src, CRT_MAX_BYTES)?;
        bytes.push(0);
        memory
            .write(dst.wrapping_add(dst_len), &bytes)
            .map_err(runtime_error)?;
        Ok(dst)
    }

    pub(super) fn crt_strstr(
        &self,
        memory: &GuestAddressSpace,
        haystack: u64,
        needle: u64,
    ) -> io::Result<u64> {
        let needle_bytes = read_c_bytes(memory, needle, CRT_MAX_BYTES)?;
        if needle_bytes.is_empty() {
            return Ok(haystack);
        }
        let hay_bytes = read_c_bytes(memory, haystack, CRT_MAX_BYTES)?;
        if let Some(pos) = hay_bytes
            .windows(needle_bytes.len())
            .position(|w| w == needle_bytes.as_slice())
        {
            Ok(haystack.wrapping_add(pos as u64))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_atoi(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        is_64: bool,
    ) -> io::Result<u64> {
        let bytes = read_c_bytes(memory, s, 256)?;
        let (val, _, _) = parse_c_signed(
            &bytes,
            10,
            if is_64 { i64::MIN } else { i32::MIN as i64 },
            if is_64 { i64::MAX } else { i32::MAX as i64 },
        );
        if is_64 {
            Ok(val as u64)
        } else {
            Ok(u64::from(val as i32 as u32))
        }
    }

    pub(super) fn crt_strtol(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
        base: i32,
        is_64: bool,
    ) -> io::Result<u64> {
        if base != 0 && !(2..=36).contains(&base) {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            if endptr != 0 {
                write_u64(memory, endptr, s)?;
            }
            return Ok(0);
        }
        let bytes = read_c_bytes(memory, s, 256)?;
        let (min_val, max_val) = if is_64 {
            (i64::MIN, i64::MAX)
        } else {
            (i64::from(i32::MIN), i64::from(i32::MAX))
        };
        let (val, consumed, overflow) = parse_c_signed(&bytes, base, min_val, max_val);
        if overflow {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        if endptr != 0 {
            write_u64(memory, endptr, s.wrapping_add(consumed as u64))?;
        }
        if is_64 {
            Ok(val as u64)
        } else {
            Ok(u64::from(val as i32 as u32))
        }
    }

    pub(super) fn crt_strtoul(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
        base: i32,
        is_64: bool,
    ) -> io::Result<u64> {
        if base != 0 && !(2..=36).contains(&base) {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            if endptr != 0 {
                write_u64(memory, endptr, s)?;
            }
            return Ok(0);
        }
        let bytes = read_c_bytes(memory, s, 256)?;
        let max_val = if is_64 { u64::MAX } else { u64::from(u32::MAX) };
        let (val, consumed, overflow) = parse_c_unsigned(&bytes, base, max_val);
        if overflow {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        if endptr != 0 {
            write_u64(memory, endptr, s.wrapping_add(consumed as u64))?;
        }
        if is_64 {
            Ok(val)
        } else {
            Ok(u64::from(val as u32))
        }
    }

    pub(super) fn crt_wcslen(&self, memory: &GuestAddressSpace, s: u64) -> io::Result<u64> {
        for i in 0..(CRT_MAX_BYTES / 2) {
            let mut b = [0u8; 2];
            memory
                .read(s.wrapping_add((i as u64) * 2), &mut b)
                .map_err(runtime_error)?;
            if u16::from_le_bytes(b) == 0 {
                return Ok(i as u64);
            }
        }
        Ok((CRT_MAX_BYTES / 2) as u64)
    }

    pub(super) fn crt_wcscmp(&self, memory: &GuestAddressSpace, a: u64, b: u64) -> io::Result<u64> {
        for i in 0..(CRT_MAX_BYTES / 2) {
            let mut ba = [0u8; 2];
            let mut bb = [0u8; 2];
            let off = (i as u64) * 2;
            memory
                .read(a.wrapping_add(off), &mut ba)
                .map_err(runtime_error)?;
            memory
                .read(b.wrapping_add(off), &mut bb)
                .map_err(runtime_error)?;
            let ua = u16::from_le_bytes(ba);
            let ub = u16::from_le_bytes(bb);
            if ua != ub {
                let cmp: i32 = if ua < ub { -1 } else { 1 };
                return Ok(u64::from(cmp as u32));
            }
            if ua == 0 {
                return Ok(0);
            }
        }
        Ok(0)
    }

    fn crt_stream_is_stdin(&self, stream: u64) -> bool {
        self.crt_state_page != 0 && stream == self.crt_state_page + CRT_OFF_STDIN
    }

    fn crt_stream_is_stderr(&self, stream: u64) -> Option<bool> {
        if self.crt_state_page == 0 {
            return None;
        }
        if stream == self.crt_state_page + CRT_OFF_STDOUT {
            Some(false)
        } else if stream == self.crt_state_page + CRT_OFF_STDERR {
            Some(true)
        } else {
            None
        }
    }

    pub(super) fn write_host_stream(&self, is_stderr: bool, bytes: &[u8]) -> bool {
        if is_stderr {
            let mut err = io::stderr().lock();
            err.write_all(bytes).and_then(|()| err.flush()).is_ok()
        } else {
            let mut out = io::stdout().lock();
            out.write_all(bytes).and_then(|()| out.flush()).is_ok()
        }
    }

    pub(super) fn crt_write_stream_bytes(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        bytes: &[u8],
    ) -> io::Result<bool> {
        if let Some(is_stderr) = self.crt_stream_is_stderr(stream) {
            return Ok(self.write_host_stream(is_stderr, bytes));
        }
        let Some(entry) = self.crt_streams.get_mut(&stream) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(false);
        };
        if !entry.writable {
            entry.error = true;
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(false);
        }
        entry.unget_buf = None;
        if entry.append && entry.file.seek(SeekFrom::End(0)).is_err() {
            entry.error = true;
            return Ok(false);
        }
        if let Err(e) = entry.file.write_all(bytes) {
            entry.error = true;
            self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
            return Ok(false);
        }
        Ok(true)
    }

    fn crt_read_stream_bytes(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        max_bytes: usize,
    ) -> io::Result<Vec<u8>> {
        if self.crt_stream_is_stdin(stream) {
            self.crt_stdin_eof = true;
            return Ok(Vec::new());
        }
        let Some(entry) = self.crt_streams.get_mut(&stream) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(Vec::new());
        };
        if !entry.readable {
            entry.error = true;
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(max_bytes.min(4096));
        if max_bytes == 0 {
            return Ok(out);
        }
        if let Some(b) = entry.unget_buf.take() {
            out.push(b);
            if out.len() == max_bytes {
                return Ok(out);
            }
        }
        let remaining = max_bytes - out.len();
        let mut buf = vec![0u8; remaining];
        let mut total = 0usize;
        while total < remaining {
            match entry.file.read(&mut buf[total..]) {
                Ok(0) => {
                    entry.eof = true;
                    break;
                }
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    entry.error = true;
                    self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                    break;
                }
            }
        }
        out.extend_from_slice(&buf[..total]);
        Ok(out)
    }

    pub(super) fn crt_fopen(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        mode_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 || mode_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let raw_path = if wide {
            read_utf16_z(memory, path_ptr, 1024)?
        } else {
            read_ascii_z(memory, path_ptr, 1024)?
        };
        let raw_mode = if wide {
            read_utf16_z(memory, mode_ptr, 32)?
        } else {
            read_ascii_z(memory, mode_ptr, 32)?
        };
        let Some((readable, writable, append, create, truncate, create_new)) =
            parse_fopen_mode(&raw_mode)
        else {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        };
        let (parts, _) = match self.normalize_virtual_path(&raw_path) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(0);
            }
        };
        if parts.is_empty() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(0);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(0);
            }
        };
        if host_path.is_dir() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(0);
        }
        let mut opts = OpenOptions::new();
        opts.read(readable).write(writable).truncate(truncate);
        if create_new {
            opts.create_new(true);
        } else if create {
            opts.create(true);
        }
        let mut file = match opts.open(&host_path) {
            Ok(f) => f,
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                return Ok(0);
            }
        };
        if append && file.seek(SeekFrom::End(0)).is_err() {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let file_va =
            self.heap_alloc(memory, PROCESS_HEAP_HANDLE, HEAP_ZERO_MEMORY, CRT_FILE_SIZE)?;
        if file_va == 0 {
            self.set_crt_errno(memory, CRT_ENOMEM)?;
            return Ok(0);
        }
        let fd = self.next_crt_fd;
        self.next_crt_fd = self.next_crt_fd.saturating_add(1);
        self.crt_streams.insert(
            file_va,
            CrtStream {
                fd,
                file,
                readable,
                writable,
                append,
                eof: false,
                error: false,
                unget_buf: None,
            },
        );
        Ok(file_va)
    }

    pub(super) fn crt_fopen_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        out_ptr: u64,
        path_ptr: u64,
        mode_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if out_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        write_u64(memory, out_ptr, 0)?;
        let handle = self.crt_fopen(memory, path_ptr, mode_ptr, wide)?;
        if handle == 0 {
            let err_ptr = self.crt_errno_ptr(memory)?;
            let code = read_u32(memory, err_ptr)?;
            return Ok(u64::from(if code == 0 { CRT_EINVAL } else { code }));
        }
        write_u64(memory, out_ptr, handle)?;
        Ok(0)
    }

    pub(super) fn crt_fclose(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
    ) -> io::Result<u64> {
        if self.crt_stream_is_stdin(stream) || self.crt_stream_is_stderr(stream).is_some() {
            let _ = self.crt_fflush(stream);
            return Ok(0);
        }
        let Some(mut entry) = self.crt_streams.remove(&stream) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let flush_ok = entry.file.flush().is_ok();
        drop(entry);
        let _ = self.heap_free(memory, PROCESS_HEAP_HANDLE, stream)?;
        Ok(if flush_ok { 0 } else { CRT_EOF })
    }

    pub(super) fn crt_fread(
        &mut self,
        memory: &mut GuestAddressSpace,
        ptr: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> io::Result<u64> {
        let Some(total) = size.checked_mul(count) else {
            return Ok(0);
        };
        if total == 0 {
            return Ok(0);
        }
        let n = usize::try_from(total)
            .ok()
            .filter(|&v| v <= MAX_WRITE_CHUNK)
            .ok_or_else(|| runtime_error("CRT fread exceeds limit"))?;
        let data = self.crt_read_stream_bytes(memory, stream, n)?;
        if !data.is_empty() {
            memory.write(ptr, &data).map_err(runtime_error)?;
        }
        Ok((data.len() as u64) / size)
    }

    pub(super) fn crt_fwrite(
        &mut self,
        memory: &mut GuestAddressSpace,
        ptr: u64,
        size: u64,
        count: u64,
        stream: u64,
    ) -> io::Result<u64> {
        let Some(total) = size.checked_mul(count) else {
            return Ok(0);
        };
        if total == 0 {
            return Ok(count);
        }
        let n = usize::try_from(total)
            .ok()
            .filter(|&v| v <= MAX_WRITE_CHUNK)
            .ok_or_else(|| runtime_error("CRT fwrite exceeds limit"))?;
        let mut buf = vec![0u8; n];
        memory.read(ptr, &mut buf).map_err(runtime_error)?;
        if self.crt_write_stream_bytes(memory, stream, &buf)? {
            Ok(count)
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_fputs(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        stream: u64,
    ) -> io::Result<u64> {
        let text = read_ascii_z(memory, s, MAX_WRITE_CHUNK)?;
        if self.crt_write_stream_bytes(memory, stream, text.as_bytes())? {
            Ok(0)
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_fputc(
        &mut self,
        memory: &mut GuestAddressSpace,
        ch: u32,
        stream: u64,
    ) -> io::Result<u64> {
        let b = [ch as u8];
        if self.crt_write_stream_bytes(memory, stream, &b)? {
            Ok(u64::from(b[0]))
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_fgetc(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
    ) -> io::Result<u64> {
        let data = self.crt_read_stream_bytes(memory, stream, 1)?;
        if let Some(&b) = data.first() {
            Ok(u64::from(b))
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_fgets(
        &mut self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        num: i32,
        stream: u64,
    ) -> io::Result<u64> {
        if buf_ptr == 0 || num <= 0 {
            return Ok(0);
        }
        let max_chars = (num - 1) as usize;
        let mut line = Vec::with_capacity(max_chars.min(256));
        for _ in 0..max_chars {
            let chunk = self.crt_read_stream_bytes(memory, stream, 1)?;
            let Some(&b) = chunk.first() else {
                break;
            };
            line.push(b);
            if b == b'\n' {
                break;
            }
        }
        if line.is_empty() {
            return Ok(0);
        }
        line.push(0);
        memory.write(buf_ptr, &line).map_err(runtime_error)?;
        Ok(buf_ptr)
    }

    pub(super) fn crt_fputws(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        stream: u64,
    ) -> io::Result<u64> {
        let text = read_utf16_z(memory, s, MAX_WRITE_CHUNK / 2)?;
        if self.crt_write_stream_bytes(memory, stream, text.as_bytes())? {
            Ok(0)
        } else {
            Ok(CRT_WEOF)
        }
    }

    pub(super) fn crt_fputwc(
        &mut self,
        memory: &mut GuestAddressSpace,
        ch: u32,
        stream: u64,
    ) -> io::Result<u64> {
        let unit = ch as u16;
        let c = char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        let encoded = c.encode_utf8(&mut buf);
        if self.crt_write_stream_bytes(memory, stream, encoded.as_bytes())? {
            Ok(u64::from(unit))
        } else {
            Ok(CRT_WEOF)
        }
    }

    pub(super) fn crt_fgetwc(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
    ) -> io::Result<u64> {
        let first = self.crt_read_stream_bytes(memory, stream, 1)?;
        let Some(&b0) = first.first() else {
            return Ok(CRT_WEOF);
        };
        if b0 < 0x80 {
            return Ok(u64::from(b0));
        }
        let extra = if (b0 & 0xe0) == 0xc0 {
            1
        } else if (b0 & 0xf0) == 0xe0 {
            2
        } else if (b0 & 0xf8) == 0xf0 {
            3
        } else {
            return Ok(u64::from(b0));
        };
        let mut seq = vec![b0];
        seq.extend_from_slice(&self.crt_read_stream_bytes(memory, stream, extra)?);
        if let Ok(s) = std::str::from_utf8(&seq)
            && let Some(c) = s.chars().next()
        {
            return Ok(u64::from((c as u32) as u16));
        }
        Ok(u64::from(b0))
    }

    pub(super) fn crt_fgetws(
        &mut self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        num: i32,
        stream: u64,
    ) -> io::Result<u64> {
        if buf_ptr == 0 || num <= 0 {
            return Ok(0);
        }
        let max_chars = (num - 1) as usize;
        let mut units = Vec::with_capacity(max_chars.min(256));
        for _ in 0..max_chars {
            let ch = self.crt_fgetwc(memory, stream)?;
            if ch == CRT_WEOF {
                break;
            }
            let u = ch as u16;
            units.push(u);
            if u == u16::from(b'\n') {
                break;
            }
        }
        if units.is_empty() {
            return Ok(0);
        }
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        memory.write(buf_ptr, &bytes).map_err(runtime_error)?;
        Ok(buf_ptr)
    }

    pub(super) fn crt_ungetc(&mut self, ch: u32, stream: u64) -> u64 {
        if ch == CRT_EOF as u32 {
            return CRT_EOF;
        }
        let Some(entry) = self.crt_streams.get_mut(&stream) else {
            return CRT_EOF;
        };
        let b = ch as u8;
        entry.unget_buf = Some(b);
        entry.eof = false;
        u64::from(b)
    }

    pub(super) fn crt_fseek(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        offset: i64,
        origin: i32,
    ) -> io::Result<u64> {
        let whence = match origin {
            0 => SeekFrom::Start(match u64::try_from(offset) {
                Ok(v) => v,
                Err(_) => {
                    self.set_crt_errno(memory, CRT_EINVAL)?;
                    return Ok(CRT_EOF);
                }
            }),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => {
                self.set_crt_errno(memory, CRT_EINVAL)?;
                return Ok(CRT_EOF);
            }
        };
        let Some(entry) = self.crt_streams.get_mut(&stream) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        entry.unget_buf = None;
        entry.eof = false;
        if let Err(e) = entry.file.seek(whence) {
            entry.error = true;
            self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
            return Ok(CRT_EOF);
        }
        Ok(0)
    }

    pub(super) fn crt_ftell(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        is_64: bool,
    ) -> io::Result<u64> {
        let Some(entry) = self.crt_streams.get_mut(&stream) else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(if is_64 { CRT_NEG1_64 } else { CRT_EOF });
        };
        match entry.file.stream_position() {
            Ok(pos) => {
                let adj = if entry.unget_buf.is_some() {
                    pos.saturating_sub(1)
                } else {
                    pos
                };
                if is_64 {
                    Ok(adj)
                } else {
                    Ok(u64::from(adj as i32 as u32))
                }
            }
            Err(e) => {
                entry.error = true;
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                Ok(if is_64 { CRT_NEG1_64 } else { CRT_EOF })
            }
        }
    }

    pub(super) fn crt_rewind(&mut self, stream: u64) -> u64 {
        if let Some(entry) = self.crt_streams.get_mut(&stream) {
            entry.unget_buf = None;
            entry.eof = false;
            entry.error = false;
            let _ = entry.file.seek(SeekFrom::Start(0));
        }
        0
    }

    pub(super) fn crt_feof(&self, stream: u64) -> u64 {
        if self.crt_stream_is_stdin(stream) {
            return u64::from(self.crt_stdin_eof);
        }
        self.crt_streams
            .get(&stream)
            .map_or(0, |s| u64::from(s.eof))
    }

    pub(super) fn crt_ferror(&self, stream: u64) -> u64 {
        self.crt_streams
            .get(&stream)
            .map_or(0, |s| u64::from(s.error))
    }

    pub(super) fn crt_clearerr(&mut self, stream: u64) -> u64 {
        if self.crt_stream_is_stdin(stream) {
            self.crt_stdin_eof = false;
            return 0;
        }
        if let Some(entry) = self.crt_streams.get_mut(&stream) {
            entry.eof = false;
            entry.error = false;
        }
        0
    }

    pub(super) fn crt_setvbuf(&self, stream: u64) -> u64 {
        if self.crt_stream_is_stdin(stream)
            || self.crt_stream_is_stderr(stream).is_some()
            || self.crt_streams.contains_key(&stream)
        {
            0
        } else {
            CRT_EOF
        }
    }

    pub(super) fn crt_remove(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let raw = if wide {
            read_utf16_z(memory, path_ptr, 1024)?
        } else {
            read_ascii_z(memory, path_ptr, 1024)?
        };
        let (parts, _) = match self.normalize_virtual_path(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if parts.is_empty() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(CRT_EOF);
        }
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if let Err(e) = fs::remove_file(&host_path) {
            self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
            return Ok(CRT_EOF);
        }
        Ok(0)
    }

    pub(super) fn crt_rename(
        &mut self,
        memory: &mut GuestAddressSpace,
        old_ptr: u64,
        new_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if old_ptr == 0 || new_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let old_raw = if wide {
            read_utf16_z(memory, old_ptr, 1024)?
        } else {
            read_ascii_z(memory, old_ptr, 1024)?
        };
        let new_raw = if wide {
            read_utf16_z(memory, new_ptr, 1024)?
        } else {
            read_ascii_z(memory, new_ptr, 1024)?
        };
        let (old_parts, _) = match self.normalize_virtual_path(&old_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        let (new_parts, _) = match self.normalize_virtual_path(&new_raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if old_parts.is_empty() || new_parts.is_empty() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(CRT_EOF);
        }
        let old_host = match self.resolve_host_path(&old_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        let new_host = match self.resolve_host_path(&new_parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        if let Err(e) = fs::rename(&old_host, &new_host) {
            self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
            return Ok(CRT_EOF);
        }
        Ok(0)
    }

    pub(super) fn crt_puts(&self, memory: &GuestAddressSpace, s: u64) -> io::Result<u64> {
        let mut bytes = read_ascii_z(memory, s, MAX_WRITE_CHUNK)?.into_bytes();
        bytes.push(b'\n');
        if self.write_host_stream(false, &bytes) {
            Ok(0)
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_putchar(&self, ch: u32) -> u64 {
        let b = [ch as u8];
        if self.write_host_stream(false, &b) {
            u64::from(b[0])
        } else {
            CRT_EOF
        }
    }

    pub(super) fn crt_fflush(&mut self, stream: u64) -> u64 {
        if stream == 0 {
            let _ = io::stdout().lock().flush();
            let _ = io::stderr().lock().flush();
            for entry in self.crt_streams.values_mut() {
                let _ = entry.file.flush();
            }
            return 0;
        }
        if self.crt_stream_is_stdin(stream) {
            return 0;
        }
        if let Some(is_stderr) = self.crt_stream_is_stderr(stream) {
            if is_stderr {
                let _ = io::stderr().lock().flush();
            } else {
                let _ = io::stdout().lock().flush();
            }
            return 0;
        }
        if let Some(entry) = self.crt_streams.get_mut(&stream) {
            return if entry.file.flush().is_ok() {
                0
            } else {
                CRT_EOF
            };
        }
        CRT_EOF
    }

    pub(super) fn crt_read_initterm_callbacks(
        &self,
        memory: &GuestAddressSpace,
        start: u64,
        end: u64,
    ) -> io::Result<Vec<u64>> {
        if start == 0 || end <= start || (end - start) > 0x10_000 {
            return Ok(Vec::new());
        }
        let mut callbacks = Vec::new();
        let mut cur = start;
        while cur + 8 <= end {
            let cb = read_u64(memory, cur)?;
            if cb != 0 {
                callbacks.push(cb);
            }
            cur += 8;
        }
        Ok(callbacks)
    }

    pub(super) fn crt_init_onexit_table(
        &mut self,
        memory: &mut GuestAddressSpace,
        table_ptr: u64,
    ) -> io::Result<u64> {
        if table_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let zeros = [0u8; 24];
        memory.write(table_ptr, &zeros).map_err(runtime_error)?;
        self.onexit_tables.insert(table_ptr, Vec::new());
        Ok(0)
    }

    pub(super) fn crt_register_onexit_function(&mut self, table_ptr: u64, func: u64) -> u64 {
        if table_ptr == 0 {
            return CRT_EOF;
        }
        if func != 0 {
            self.onexit_tables.entry(table_ptr).or_default().push(func);
        }
        0
    }

    pub(super) fn crt_take_onexit_table(&mut self, table_ptr: u64) -> Vec<u64> {
        let mut list = self.onexit_tables.remove(&table_ptr).unwrap_or_default();
        list.reverse();
        list
    }

    pub(super) fn crt_register_atexit(&mut self, func: u64) -> u64 {
        if func != 0 {
            self.atexit_handlers.push(func);
        }
        0
    }

    pub(super) fn crt_take_atexit(&mut self) -> Vec<u64> {
        let mut list = std::mem::take(&mut self.atexit_handlers);
        list.reverse();
        list
    }
}

pub(super) fn read_c_bytes(
    memory: &GuestAddressSpace,
    addr: u64,
    max_len: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for i in 0..max_len {
        let mut b = [0u8; 1];
        memory
            .read(addr.wrapping_add(i as u64), &mut b)
            .map_err(runtime_error)?;
        if b[0] == 0 {
            break;
        }
        out.push(b[0]);
    }
    Ok(out)
}

pub(super) fn parse_fopen_mode(mode: &str) -> Option<(bool, bool, bool, bool, bool, bool)> {
    let bytes = mode.as_bytes();
    let base = *bytes.first()?;
    let plus = bytes[1..].contains(&b'+');
    let excl = bytes[1..].contains(&b'x');
    match base {
        b'r' => Some((true, plus, false, false, false, false)),
        b'w' => Some((plus, true, false, true, !excl, excl)),
        b'a' => Some((plus, true, true, true, false, false)),
        _ => None,
    }
}

pub(super) fn win32_err_to_crt_errno(code: u32) -> u32 {
    match code {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => CRT_ENOENT,
        ERROR_ACCESS_DENIED => CRT_EACCES,
        ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => CRT_EEXIST,
        ERROR_NOT_ENOUGH_MEMORY => CRT_ENOMEM,
        _ => CRT_EINVAL,
    }
}

pub(super) fn io_err_to_crt_errno(err: &io::Error) -> u32 {
    match err.kind() {
        io::ErrorKind::NotFound => CRT_ENOENT,
        io::ErrorKind::PermissionDenied => CRT_EACCES,
        io::ErrorKind::AlreadyExists => CRT_EEXIST,
        _ => CRT_EINVAL,
    }
}

fn digit_value(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 10),
        b'A'..=b'Z' => Some(u32::from(b - b'A') + 10),
        _ => None,
    }
}

fn parse_c_prefix(bytes: &[u8], base: i32) -> (usize, bool, u32, usize) {
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut neg = false;
    if i < bytes.len() {
        if bytes[i] == b'-' {
            neg = true;
            i += 1;
        } else if bytes[i] == b'+' {
            i += 1;
        }
    }
    let radix = if base == 0 {
        if bytes.get(i) == Some(&b'0') {
            if matches!(bytes.get(i + 1), Some(b'x' | b'X'))
                && bytes
                    .get(i + 2)
                    .and_then(|&b| digit_value(b))
                    .is_some_and(|d| d < 16)
            {
                i += 2;
                16
            } else {
                8
            }
        } else {
            10
        }
    } else if base == 16
        && bytes.get(i) == Some(&b'0')
        && matches!(bytes.get(i + 1), Some(b'x' | b'X'))
        && bytes
            .get(i + 2)
            .and_then(|&b| digit_value(b))
            .is_some_and(|d| d < 16)
    {
        i += 2;
        16
    } else {
        base as u32
    };
    (i, neg, radix, i)
}

pub(super) fn parse_c_signed(
    bytes: &[u8],
    base: i32,
    min_val: i64,
    max_val: i64,
) -> (i64, usize, bool) {
    let (mut i, neg, radix, start_digits) = parse_c_prefix(bytes, base);
    let mut acc: u128 = 0;
    let mut overflow = false;
    let limit = if neg {
        min_val.unsigned_abs() as u128
    } else {
        max_val as u128
    };
    while i < bytes.len() {
        let Some(d) = digit_value(bytes[i]).filter(|&d| d < radix) else {
            break;
        };
        if !overflow {
            acc = acc * u128::from(radix) + u128::from(d);
            if acc > limit {
                overflow = true;
            }
        }
        i += 1;
    }
    if i == start_digits {
        return (0, 0, false);
    }
    if overflow {
        return (if neg { min_val } else { max_val }, i, true);
    }
    let val = if neg {
        -(acc as i128) as i64
    } else {
        acc as i64
    };
    (val, i, false)
}

pub(super) fn parse_c_unsigned(bytes: &[u8], base: i32, max_val: u64) -> (u64, usize, bool) {
    let (mut i, neg, radix, start_digits) = parse_c_prefix(bytes, base);
    let mut acc: u128 = 0;
    let mut overflow = false;
    let limit = u128::from(max_val);
    while i < bytes.len() {
        let Some(d) = digit_value(bytes[i]).filter(|&d| d < radix) else {
            break;
        };
        if !overflow {
            acc = acc * u128::from(radix) + u128::from(d);
            if acc > limit {
                overflow = true;
            }
        }
        i += 1;
    }
    if i == start_digits {
        return (0, 0, false);
    }
    if overflow {
        return (max_val, i, true);
    }
    let val = if neg {
        (0u64).wrapping_sub(acc as u64) & max_val
    } else {
        acc as u64
    };
    (val, i, false)
}

const _: () = assert!(CRT_OFF_STDOUT == CRT_OFF_STDIN + CRT_FILE_SIZE);
const _: () = assert!(CRT_OFF_STDERR == CRT_OFF_STDOUT + CRT_FILE_SIZE);
