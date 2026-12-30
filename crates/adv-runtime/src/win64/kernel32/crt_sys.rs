//! CRT `setjmp`/`longjmp`, POSIX-style filesystem/stat, string tokenization,
//! error strings, wide number conversion, and wide scanning thunks.

use super::{
    crt::{
        CRT_EACCES, CRT_EBADF, CRT_EINVAL, CRT_ENOMEM, CRT_EOF, CRT_ERANGE, io_err_to_crt_errno,
        parse_c_signed, parse_c_unsigned, read_c_bytes, win32_err_to_crt_errno,
    },
    crt_extra::{parse_c_double, read_w_units, scan_int_token, write_w_units},
    crt_fmt::ArgSource,
    fs_path::format_virtual_path,
    *,
};
use std::fs;

const CRT_MAX_TOK: usize = 16 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WideScanLen {
    Default,
    Hh,
    H,
    L,
    Ll,
}

impl Kernel32Host {
    pub(super) fn crt_setjmp(
        &self,
        state: &ScalarState,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        frame: u64,
        caller_rsp: u64,
        caller_rip: u64,
    ) -> io::Result<u64> {
        if buf_ptr == 0 {
            return Err(runtime_error("_setjmp called with null jmp_buf"));
        }
        let mut buf = [0u8; 0x100];
        buf[0x00..0x08].copy_from_slice(&frame.to_le_bytes());
        buf[0x08..0x10].copy_from_slice(&state.regs[3].to_le_bytes()); // Rbx
        buf[0x10..0x18].copy_from_slice(&caller_rsp.to_le_bytes()); // Rsp
        buf[0x18..0x20].copy_from_slice(&state.regs[5].to_le_bytes()); // Rbp
        buf[0x20..0x28].copy_from_slice(&state.regs[6].to_le_bytes()); // Rsi
        buf[0x28..0x30].copy_from_slice(&state.regs[7].to_le_bytes()); // Rdi
        buf[0x30..0x38].copy_from_slice(&state.regs[12].to_le_bytes()); // R12
        buf[0x38..0x40].copy_from_slice(&state.regs[13].to_le_bytes()); // R13
        buf[0x40..0x48].copy_from_slice(&state.regs[14].to_le_bytes()); // R14
        buf[0x48..0x50].copy_from_slice(&state.regs[15].to_le_bytes()); // R15
        buf[0x50..0x58].copy_from_slice(&caller_rip.to_le_bytes()); // Rip
        buf[0x58..0x5c].copy_from_slice(&state.mxcsr.to_le_bytes());
        buf[0x5c..0x5e].copy_from_slice(&0x027fu16.to_le_bytes());
        for i in 0..10 {
            let off = 0x60 + i * 16;
            buf[off..off + 16].copy_from_slice(&state.xmm[6 + i]);
        }
        memory.write(buf_ptr, &buf).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn crt_longjmp(
        &self,
        state: &mut ScalarState,
        memory: &GuestAddressSpace,
        buf_ptr: u64,
        val: i32,
    ) -> io::Result<()> {
        if buf_ptr == 0 {
            return Err(runtime_error("longjmp called with null jmp_buf"));
        }
        let mut buf = [0u8; 0x100];
        memory.read(buf_ptr, &mut buf).map_err(runtime_error)?;
        let get_u64 = |off: usize| u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        let target_rip = get_u64(0x50);
        if !is_canonical(target_rip) {
            return Err(runtime_error("non-canonical longjmp RIP"));
        }
        state.regs[3] = get_u64(0x08); // Rbx
        state.regs[4] = get_u64(0x10); // Rsp
        state.regs[5] = get_u64(0x18); // Rbp
        state.regs[6] = get_u64(0x20); // Rsi
        state.regs[7] = get_u64(0x28); // Rdi
        state.regs[12] = get_u64(0x30); // R12
        state.regs[13] = get_u64(0x38); // R13
        state.regs[14] = get_u64(0x40); // R14
        state.regs[15] = get_u64(0x48); // R15
        state.rip = target_rip;
        state.mxcsr = u32::from_le_bytes(buf[0x58..0x5c].try_into().unwrap());
        for i in 0..10 {
            let off = 0x60 + i * 16;
            state.xmm[6 + i].copy_from_slice(&buf[off..off + 16]);
        }
        let ret = if val == 0 { 1 } else { val };
        state.regs[0] = u64::from(ret as u32);
        Ok(())
    }

    pub(super) fn crt_stat(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        stat_ptr: u64,
        wide: bool,
        size_64: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 || stat_ptr == 0 {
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
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        let meta = match fs::metadata(&host_path) {
            Ok(m) => m,
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                return Ok(CRT_EOF);
            }
        };
        write_crt_stat(memory, stat_ptr, &meta, size_64)?;
        Ok(0)
    }

    pub(super) fn crt_fstat(
        &mut self,
        memory: &mut GuestAddressSpace,
        fd: i32,
        stat_ptr: u64,
        size_64: bool,
    ) -> io::Result<u64> {
        if stat_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        if (0..=2).contains(&fd) {
            write_crt_stat_raw(memory, stat_ptr, 0o020666, 0, 0, size_64)?;
            return Ok(0);
        }
        let meta_res = self
            .crt_fds
            .get(&fd)
            .map(|f| f.file.metadata())
            .or_else(|| {
                self.crt_streams
                    .values()
                    .find(|s| s.fd == fd)
                    .map(|s| s.file.metadata())
            });
        let Some(res) = meta_res else {
            self.set_crt_errno(memory, CRT_EBADF)?;
            return Ok(CRT_EOF);
        };
        let meta = match res {
            Ok(m) => m,
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                return Ok(CRT_EOF);
            }
        };
        write_crt_stat(memory, stat_ptr, &meta, size_64)?;
        Ok(0)
    }

    pub(super) fn crt_fileno(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
    ) -> io::Result<u64> {
        if self.crt_state_page != 0 {
            if stream == self.crt_state_page {
                return Ok(0);
            }
            if stream == self.crt_state_page + 0x40 {
                return Ok(1);
            }
            if stream == self.crt_state_page + 0x80 {
                return Ok(2);
            }
        }
        if let Some(entry) = self.crt_streams.get(&stream) {
            Ok(u64::from(entry.fd as u32))
        } else {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_isatty(&self, fd: i32) -> u64 {
        u64::from((0..=2).contains(&fd))
    }

    pub(super) fn crt_access(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        mode: i32,
        wide: bool,
    ) -> io::Result<u64> {
        if path_ptr == 0 || (mode & !6) != 0 {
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
        let host_path = match self.resolve_host_path(&parts) {
            Ok(p) => p,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(CRT_EOF);
            }
        };
        let meta = match fs::metadata(&host_path) {
            Ok(m) => m,
            Err(e) => {
                self.set_crt_errno(memory, io_err_to_crt_errno(&e))?;
                return Ok(CRT_EOF);
            }
        };
        if (mode & 2) != 0 && !meta.is_dir() && meta.permissions().readonly() {
            self.set_crt_errno(memory, CRT_EACCES)?;
            return Ok(CRT_EOF);
        }
        Ok(0)
    }

    pub(super) fn crt_mkdir(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if self.create_directory(memory, path_ptr, wide)? != 0 {
            Ok(0)
        } else {
            let win_err = read_u32(memory, self.teb_base + 0x68)?;
            self.set_crt_errno(memory, win32_err_to_crt_errno(win_err))?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_rmdir(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if self.remove_directory(memory, path_ptr, wide)? != 0 {
            Ok(0)
        } else {
            let win_err = read_u32(memory, self.teb_base + 0x68)?;
            let code = if win_err == ERROR_DIR_NOT_EMPTY {
                41 // ENOTEMPTY
            } else {
                win32_err_to_crt_errno(win_err)
            };
            self.set_crt_errno(memory, code)?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_chdir(
        &mut self,
        memory: &mut GuestAddressSpace,
        path_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if self.set_current_directory(memory, path_ptr, wide)? != 0 {
            Ok(0)
        } else {
            let win_err = read_u32(memory, self.teb_base + 0x68)?;
            self.set_crt_errno(memory, win32_err_to_crt_errno(win_err))?;
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_getcwd(
        &mut self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        maxlen: i32,
        wide: bool,
    ) -> io::Result<u64> {
        let path = format_virtual_path(&self.cwd);
        self.write_crt_path_result(memory, &path, buf_ptr, maxlen, wide)
    }

    pub(super) fn crt_fullpath(
        &mut self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        rel_ptr: u64,
        maxlen: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if rel_ptr == 0 {
            return self.crt_getcwd(memory, buf_ptr, maxlen as i32, wide);
        }
        let raw = if wide {
            read_utf16_z(memory, rel_ptr, 1024)?
        } else {
            read_ascii_z(memory, rel_ptr, 1024)?
        };
        let (parts, trailing_sep) = match self.normalize_virtual_path(&raw) {
            Ok(v) => v,
            Err(code) => {
                self.set_crt_errno(memory, win32_err_to_crt_errno(code))?;
                return Ok(0);
            }
        };
        let mut full = format_virtual_path(&parts);
        if trailing_sep && !parts.is_empty() {
            full.push('\\');
        }
        let cap = if buf_ptr == 0 {
            0
        } else {
            i32::try_from(maxlen).unwrap_or(i32::MAX)
        };
        self.write_crt_path_result(memory, &full, buf_ptr, cap, wide)
    }

    fn write_crt_path_result(
        &mut self,
        memory: &mut GuestAddressSpace,
        path: &str,
        buf_ptr: u64,
        maxlen: i32,
        wide: bool,
    ) -> io::Result<u64> {
        if wide {
            let mut units: Vec<u16> = path.encode_utf16().collect();
            units.push(0);
            let needed = units.len();
            let dst = if buf_ptr == 0 {
                let alloc_chars = needed.max(maxlen.max(0) as usize);
                let va = self.heap_alloc(
                    memory,
                    PROCESS_HEAP_HANDLE,
                    HEAP_ZERO_MEMORY,
                    (alloc_chars * 2) as u64,
                )?;
                if va == 0 {
                    self.set_crt_errno(memory, CRT_ENOMEM)?;
                    return Ok(0);
                }
                va
            } else {
                if maxlen <= 0 || (maxlen as usize) < needed {
                    self.set_crt_errno(memory, CRT_ERANGE)?;
                    return Ok(0);
                }
                buf_ptr
            };
            write_w_units(memory, dst, &units)?;
            Ok(dst)
        } else {
            let mut bytes = path.as_bytes().to_vec();
            bytes.push(0);
            let needed = bytes.len();
            let dst = if buf_ptr == 0 {
                let alloc_bytes = needed.max(maxlen.max(0) as usize);
                let va = self.heap_alloc(
                    memory,
                    PROCESS_HEAP_HANDLE,
                    HEAP_ZERO_MEMORY,
                    alloc_bytes as u64,
                )?;
                if va == 0 {
                    self.set_crt_errno(memory, CRT_ENOMEM)?;
                    return Ok(0);
                }
                va
            } else {
                if maxlen <= 0 || (maxlen as usize) < needed {
                    self.set_crt_errno(memory, CRT_ERANGE)?;
                    return Ok(0);
                }
                buf_ptr
            };
            memory.write(dst, &bytes).map_err(runtime_error)?;
            Ok(dst)
        }
    }

    pub(super) fn crt_strtok(
        &mut self,
        memory: &mut GuestAddressSpace,
        str_ptr: u64,
        delim_ptr: u64,
        ctx_ptr: Option<u64>,
    ) -> io::Result<u64> {
        if delim_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let delim = read_c_bytes(memory, delim_ptr, 1024)?;
        let mut cur = if str_ptr != 0 {
            str_ptr
        } else if let Some(ctx) = ctx_ptr {
            if ctx == 0 {
                self.set_crt_errno(memory, CRT_EINVAL)?;
                return Ok(0);
            }
            read_u64(memory, ctx)?
        } else {
            self.crt_strtok_pos
        };
        if cur == 0 {
            return Ok(0);
        }
        // Skip leading delimiters.
        let mut scanned = 0usize;
        loop {
            if scanned >= CRT_MAX_TOK {
                return Ok(0);
            }
            let mut b = [0u8; 1];
            memory.read(cur, &mut b).map_err(runtime_error)?;
            if b[0] == 0 {
                self.store_strtok_pos(memory, ctx_ptr, 0)?;
                return Ok(0);
            }
            if !delim.contains(&b[0]) {
                break;
            }
            cur = cur.wrapping_add(1);
            scanned += 1;
        }
        let token_start = cur;
        loop {
            if scanned >= CRT_MAX_TOK {
                self.store_strtok_pos(memory, ctx_ptr, 0)?;
                return Ok(token_start);
            }
            let mut b = [0u8; 1];
            memory.read(cur, &mut b).map_err(runtime_error)?;
            if b[0] == 0 {
                self.store_strtok_pos(memory, ctx_ptr, 0)?;
                return Ok(token_start);
            }
            if delim.contains(&b[0]) {
                memory.write(cur, &[0]).map_err(runtime_error)?;
                self.store_strtok_pos(memory, ctx_ptr, cur.wrapping_add(1))?;
                return Ok(token_start);
            }
            cur = cur.wrapping_add(1);
            scanned += 1;
        }
    }

    fn store_strtok_pos(
        &mut self,
        memory: &mut GuestAddressSpace,
        ctx_ptr: Option<u64>,
        val: u64,
    ) -> io::Result<()> {
        if let Some(ctx) = ctx_ptr {
            write_u64(memory, ctx, val)?;
        } else {
            self.crt_strtok_pos = val;
        }
        Ok(())
    }

    pub(super) fn crt_wcstok(
        &mut self,
        memory: &mut GuestAddressSpace,
        str_ptr: u64,
        delim_ptr: u64,
        ctx_ptr: u64,
    ) -> io::Result<u64> {
        if delim_ptr == 0 || ctx_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(0);
        }
        let delim = read_w_units(memory, delim_ptr, 1024)?;
        let mut cur = if str_ptr != 0 {
            str_ptr
        } else {
            read_u64(memory, ctx_ptr)?
        };
        if cur == 0 {
            return Ok(0);
        }
        let mut scanned = 0usize;
        loop {
            if scanned >= CRT_MAX_TOK / 2 {
                return Ok(0);
            }
            let mut b = [0u8; 2];
            memory.read(cur, &mut b).map_err(runtime_error)?;
            let u = u16::from_le_bytes(b);
            if u == 0 {
                write_u64(memory, ctx_ptr, 0)?;
                return Ok(0);
            }
            if !delim.contains(&u) {
                break;
            }
            cur = cur.wrapping_add(2);
            scanned += 1;
        }
        let token_start = cur;
        loop {
            if scanned >= CRT_MAX_TOK / 2 {
                write_u64(memory, ctx_ptr, 0)?;
                return Ok(token_start);
            }
            let mut b = [0u8; 2];
            memory.read(cur, &mut b).map_err(runtime_error)?;
            let u = u16::from_le_bytes(b);
            if u == 0 {
                write_u64(memory, ctx_ptr, 0)?;
                return Ok(token_start);
            }
            if delim.contains(&u) {
                memory.write(cur, &[0, 0]).map_err(runtime_error)?;
                write_u64(memory, ctx_ptr, cur.wrapping_add(2))?;
                return Ok(token_start);
            }
            cur = cur.wrapping_add(2);
            scanned += 1;
        }
    }

    pub(super) fn crt_strerror(
        &mut self,
        memory: &mut GuestAddressSpace,
        errnum: i32,
    ) -> io::Result<u64> {
        if let Some(&va) = self.crt_strerror_cache.get(&errnum) {
            return Ok(va);
        }
        let msg = errno_message(errnum);
        let mut bytes = msg.as_bytes().to_vec();
        bytes.push(0);
        let va = self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, bytes.len() as u64)?;
        if va == 0 {
            return Ok(0);
        }
        memory.write(va, &bytes).map_err(runtime_error)?;
        self.crt_strerror_cache.insert(errnum, va);
        Ok(va)
    }

    pub(super) fn crt_strerror_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        buf_len: u64,
        errnum: i32,
    ) -> io::Result<u64> {
        if buf_ptr == 0 || buf_len == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let msg = errno_message(errnum).as_bytes();
        let cap = usize::try_from(buf_len).unwrap_or(usize::MAX);
        let copy_len = msg.len().min(cap - 1);
        let mut out = Vec::with_capacity(copy_len + 1);
        out.extend_from_slice(&msg[..copy_len]);
        out.push(0);
        memory.write(buf_ptr, &out).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn crt_perror(
        &mut self,
        memory: &mut GuestAddressSpace,
        prefix_ptr: u64,
    ) -> io::Result<u64> {
        let err_ptr = self.crt_errno_ptr(memory)?;
        let errnum = read_u32(memory, err_ptr)? as i32;
        let msg = errno_message(errnum);
        let prefix = if prefix_ptr != 0 {
            read_ascii_z(memory, prefix_ptr, 1024)?
        } else {
            String::new()
        };
        let line = if prefix.is_empty() {
            format!("{msg}\n")
        } else {
            format!("{prefix}: {msg}\n")
        };
        let stderr = self.crt_iob_func(memory, 2)?;
        let _ = self.crt_write_stream_bytes(memory, stderr, line.as_bytes())?;
        Ok(0)
    }

    pub(super) fn crt_wtoi(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        is_64: bool,
    ) -> io::Result<u64> {
        let units = read_w_units(memory, s, 256)?;
        let bytes = wide_units_to_ascii_bytes(&units);
        let (val, _, _) = parse_c_signed(
            &bytes,
            10,
            if is_64 { i64::MIN } else { i64::from(i32::MIN) },
            if is_64 { i64::MAX } else { i64::from(i32::MAX) },
        );
        if is_64 {
            Ok(val as u64)
        } else {
            Ok(u64::from(val as i32 as u32))
        }
    }

    pub(super) fn crt_wcstol(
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
        let units = read_w_units(memory, s, 256)?;
        let bytes = wide_units_to_ascii_bytes(&units);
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
            write_u64(memory, endptr, s.wrapping_add((consumed as u64) * 2))?;
        }
        if is_64 {
            Ok(val as u64)
        } else {
            Ok(u64::from(val as i32 as u32))
        }
    }

    pub(super) fn crt_wcstoul(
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
        let units = read_w_units(memory, s, 256)?;
        let bytes = wide_units_to_ascii_bytes(&units);
        let max_val = if is_64 { u64::MAX } else { u64::from(u32::MAX) };
        let (val, consumed, overflow) = parse_c_unsigned(&bytes, base, max_val);
        if overflow {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        if endptr != 0 {
            write_u64(memory, endptr, s.wrapping_add((consumed as u64) * 2))?;
        }
        if is_64 {
            Ok(val)
        } else {
            Ok(u64::from(val as u32))
        }
    }

    pub(super) fn crt_wcstod(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
    ) -> io::Result<f64> {
        let units = read_w_units(memory, s, 512)?;
        let bytes = wide_units_to_ascii_bytes(&units);
        let (val, consumed, range_err) = parse_c_double(&bytes);
        if range_err {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        if endptr != 0 {
            write_u64(memory, endptr, s.wrapping_add((consumed as u64) * 2))?;
        }
        Ok(val)
    }

    pub(super) fn crt_wcstof(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
    ) -> io::Result<f32> {
        let d = self.crt_wcstod(memory, s, endptr)?;
        let f = d as f32;
        if d != 0.0 && (f.is_infinite() && !d.is_infinite() || f == 0.0) {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        Ok(f)
    }

    pub(super) fn crt_swscanf(
        &self,
        memory: &mut GuestAddressSpace,
        input_ptr: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
    ) -> io::Result<u64> {
        if input_ptr == 0 || fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let input = read_w_units(memory, input_ptr, 0x10_000)?;
        let fmt = read_w_units(memory, fmt_ptr, 0x10_000)?;
        let assigned = run_c_swscanf(memory, &input, &fmt, &mut args)?;
        Ok(match assigned {
            Some(n) => n as u64,
            None => CRT_EOF,
        })
    }

    pub(super) fn crt_stdio_common_vswscanf(
        &self,
        memory: &mut GuestAddressSpace,
        input_ptr: u64,
        input_cap: u64,
        fmt_ptr: u64,
        va_list: u64,
    ) -> io::Result<u64> {
        if input_ptr == 0 || fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let max_len = usize::try_from(input_cap).unwrap_or(0x10_000).min(0x10_000);
        let input = read_w_units(memory, input_ptr, max_len)?;
        let fmt = read_w_units(memory, fmt_ptr, 0x10_000)?;
        let mut args = ArgSource::va_list(va_list);
        let assigned = run_c_swscanf(memory, &input, &fmt, &mut args)?;
        Ok(match assigned {
            Some(n) => n as u64,
            None => CRT_EOF,
        })
    }
}

fn write_crt_stat(
    memory: &mut GuestAddressSpace,
    stat_ptr: u64,
    meta: &fs::Metadata,
    size_64: bool,
) -> io::Result<()> {
    let mode: u16 = if meta.is_dir() {
        0o040777
    } else if meta.permissions().readonly() {
        0o100444
    } else {
        0o100666
    };
    let size = if meta.is_dir() { 0 } else { meta.len() };
    let mtime =
        metadata_mtime_filetime(meta).saturating_sub(FILETIME_UNIX_EPOCH_OFFSET) / 10_000_000;
    write_crt_stat_raw(memory, stat_ptr, mode, size, mtime, size_64)
}

fn write_crt_stat_raw(
    memory: &mut GuestAddressSpace,
    stat_ptr: u64,
    mode: u16,
    size: u64,
    unix_secs: u64,
    size_64: bool,
) -> io::Result<()> {
    let total = if size_64 { 0x38 } else { 0x30 };
    let mut buf = vec![0u8; total];
    buf[0x00..0x04].copy_from_slice(&2u32.to_le_bytes()); // st_dev = C:
    buf[0x06..0x08].copy_from_slice(&mode.to_le_bytes());
    buf[0x08..0x0a].copy_from_slice(&1i16.to_le_bytes()); // st_nlink = 1
    buf[0x10..0x14].copy_from_slice(&2u32.to_le_bytes()); // st_rdev = C:
    if size_64 {
        buf[0x18..0x20].copy_from_slice(&(size as i64).to_le_bytes());
        buf[0x20..0x28].copy_from_slice(&(unix_secs as i64).to_le_bytes());
        buf[0x28..0x30].copy_from_slice(&(unix_secs as i64).to_le_bytes());
        buf[0x30..0x38].copy_from_slice(&(unix_secs as i64).to_le_bytes());
    } else {
        buf[0x14..0x18].copy_from_slice(&(size as i32).to_le_bytes());
        buf[0x18..0x20].copy_from_slice(&(unix_secs as i64).to_le_bytes());
        buf[0x20..0x28].copy_from_slice(&(unix_secs as i64).to_le_bytes());
        buf[0x28..0x30].copy_from_slice(&(unix_secs as i64).to_le_bytes());
    }
    memory.write(stat_ptr, &buf).map_err(runtime_error)
}

fn errno_message(errnum: i32) -> &'static str {
    match errnum {
        0 => "No error",
        1 => "Operation not permitted",
        2 => "No such file or directory",
        9 => "Bad file descriptor",
        12 => "Not enough space",
        13 => "Permission denied",
        17 => "File exists",
        22 => "Invalid argument",
        34 => "Result too large",
        41 => "Directory not empty",
        _ => "Unknown error",
    }
}

fn wide_units_to_ascii_bytes(units: &[u16]) -> Vec<u8> {
    units
        .iter()
        .map(|&u| if u < 0x80 { u as u8 } else { 0xff })
        .collect()
}

fn is_wide_space(u: u16) -> bool {
    u < 0x80 && (u as u8).is_ascii_whitespace()
}

fn run_c_swscanf(
    memory: &mut GuestAddressSpace,
    input: &[u16],
    fmt: &[u16],
    args: &mut ArgSource,
) -> io::Result<Option<usize>> {
    let mut fi = 0usize;
    let mut ii = 0usize;
    let mut assigned = 0usize;
    let mut matched_any = false;

    while fi < fmt.len() {
        if is_wide_space(fmt[fi]) {
            while fi < fmt.len() && is_wide_space(fmt[fi]) {
                fi += 1;
            }
            while ii < input.len() && is_wide_space(input[ii]) {
                ii += 1;
            }
            continue;
        }
        if fmt[fi] != u16::from(b'%') {
            if ii >= input.len() {
                return Ok(if matched_any { Some(assigned) } else { None });
            }
            if input[ii] != fmt[fi] {
                return Ok(Some(assigned));
            }
            fi += 1;
            ii += 1;
            continue;
        }
        fi += 1;
        if fi >= fmt.len() {
            break;
        }
        if fmt[fi] == u16::from(b'%') {
            while ii < input.len() && is_wide_space(input[ii]) {
                ii += 1;
            }
            if ii >= input.len() {
                return Ok(if matched_any { Some(assigned) } else { None });
            }
            if input[ii] != u16::from(b'%') {
                return Ok(Some(assigned));
            }
            fi += 1;
            ii += 1;
            continue;
        }
        let suppress = if fmt[fi] == u16::from(b'*') {
            fi += 1;
            true
        } else {
            false
        };
        let mut width: Option<usize> = None;
        while fi < fmt.len() && fmt[fi] >= u16::from(b'0') && fmt[fi] <= u16::from(b'9') {
            let cur = width.unwrap_or(0);
            width = Some(
                cur.saturating_mul(10)
                    .saturating_add((fmt[fi] - u16::from(b'0')) as usize),
            );
            fi += 1;
        }
        let mut len_mod = WideScanLen::Default;
        if fi < fmt.len() {
            if fmt[fi..].starts_with(&[u16::from(b'l'), u16::from(b'l')]) {
                len_mod = WideScanLen::Ll;
                fi += 2;
            } else if fmt[fi..].starts_with(&[u16::from(b'h'), u16::from(b'h')]) {
                len_mod = WideScanLen::Hh;
                fi += 2;
            } else if fmt[fi..].starts_with(&[u16::from(b'I'), u16::from(b'6'), u16::from(b'4')]) {
                len_mod = WideScanLen::Ll;
                fi += 3;
            } else if fmt[fi] == u16::from(b'h') {
                len_mod = WideScanLen::H;
                fi += 1;
            } else if fmt[fi] == u16::from(b'l') {
                len_mod = WideScanLen::L;
                fi += 1;
            } else if matches!(fmt[fi], 0x7a | 0x74 | 0x6a) {
                len_mod = WideScanLen::Ll;
                fi += 1;
            }
        }
        if fi >= fmt.len() {
            break;
        }
        let conv = fmt[fi];
        fi += 1;
        if conv == u16::from(b'n') {
            if !suppress {
                let dst = args.next_u64(memory)?;
                write_wide_scan_int(memory, dst, ii as u64, len_mod)?;
            }
            continue;
        }
        if conv != u16::from(b'c') && conv != u16::from(b'[') {
            while ii < input.len() && is_wide_space(input[ii]) {
                ii += 1;
            }
        }
        if ii >= input.len() {
            return Ok(if matched_any { Some(assigned) } else { None });
        }
        let max_w = width.unwrap_or(usize::MAX);
        let avail = &input[ii..input.len().min(ii.saturating_add(max_w))];
        match conv as u8 {
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' if conv < 0x80 => {
                let base = match conv as u8 {
                    b'd' | b'u' => 10,
                    b'o' => 8,
                    b'x' | b'X' => 16,
                    b'i' => 0,
                    _ => unreachable!(),
                };
                let ascii = wide_units_to_ascii_bytes(avail);
                let (val, used) = scan_int_token(&ascii, base);
                if used == 0 {
                    return Ok(Some(assigned));
                }
                ii += used;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    write_wide_scan_int(memory, dst, val, len_mod)?;
                    assigned += 1;
                }
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' if conv < 0x80 => {
                let ascii = wide_units_to_ascii_bytes(avail);
                let (val, used, _) = parse_c_double(&ascii);
                if used == 0 {
                    return Ok(Some(assigned));
                }
                ii += used;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    if matches!(len_mod, WideScanLen::L | WideScanLen::Ll) {
                        write_u64(memory, dst, val.to_bits())?;
                    } else {
                        write_u32(memory, dst, (val as f32).to_bits())?;
                    }
                    assigned += 1;
                }
            }
            b's' if conv < 0x80 => {
                let mut end = 0usize;
                while end < avail.len() && !is_wide_space(avail[end]) {
                    end += 1;
                }
                if end == 0 {
                    return Ok(Some(assigned));
                }
                ii += end;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    if len_mod == WideScanLen::H {
                        let mut out: Vec<u8> = avail[..end].iter().map(|&u| u as u8).collect();
                        out.push(0);
                        memory.write(dst, &out).map_err(runtime_error)?;
                    } else {
                        let mut out = avail[..end].to_vec();
                        out.push(0);
                        write_w_units(memory, dst, &out)?;
                    }
                    assigned += 1;
                }
            }
            b'c' if conv < 0x80 => {
                let count = width.unwrap_or(1);
                if input.len() - ii < count {
                    return Ok(if matched_any { Some(assigned) } else { None });
                }
                let slice = &input[ii..ii + count];
                ii += count;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    if len_mod == WideScanLen::H {
                        let out: Vec<u8> = slice.iter().map(|&u| u as u8).collect();
                        memory.write(dst, &out).map_err(runtime_error)?;
                    } else {
                        write_w_units(memory, dst, slice)?;
                    }
                    assigned += 1;
                }
            }
            b'[' if conv < 0x80 => {
                let Some((ranges, invert, next_fi)) = parse_wide_scanset(fmt, fi) else {
                    return Ok(Some(assigned));
                };
                fi = next_fi;
                let mut end = 0usize;
                while end < avail.len() {
                    let u = avail[end];
                    let in_set = ranges.iter().any(|&(lo, hi)| u >= lo && u <= hi);
                    if in_set == invert {
                        break;
                    }
                    end += 1;
                }
                if end == 0 {
                    return Ok(Some(assigned));
                }
                ii += end;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    let mut out = avail[..end].to_vec();
                    out.push(0);
                    write_w_units(memory, dst, &out)?;
                    assigned += 1;
                }
            }
            _ => return Ok(Some(assigned)),
        }
    }
    Ok(Some(assigned))
}

fn write_wide_scan_int(
    memory: &mut GuestAddressSpace,
    dst: u64,
    val: u64,
    len_mod: WideScanLen,
) -> io::Result<()> {
    if dst == 0 {
        return Ok(());
    }
    match len_mod {
        WideScanLen::Hh => memory.write(dst, &[val as u8]).map_err(runtime_error),
        WideScanLen::H => memory
            .write(dst, &(val as u16).to_le_bytes())
            .map_err(runtime_error),
        WideScanLen::Default | WideScanLen::L => write_u32(memory, dst, val as u32),
        WideScanLen::Ll => write_u64(memory, dst, val),
    }
}

type WideScanset = (Vec<(u16, u16)>, bool, usize);

fn parse_wide_scanset(fmt: &[u16], mut i: usize) -> Option<WideScanset> {
    let mut ranges = Vec::new();
    let invert = if fmt.get(i) == Some(&u16::from(b'^')) {
        i += 1;
        true
    } else {
        false
    };
    if fmt.get(i) == Some(&u16::from(b']')) {
        ranges.push((u16::from(b']'), u16::from(b']')));
        i += 1;
    }
    while i < fmt.len() && fmt[i] != u16::from(b']') {
        if i + 2 < fmt.len() && fmt[i + 1] == u16::from(b'-') && fmt[i + 2] != u16::from(b']') {
            if fmt[i] <= fmt[i + 2] {
                ranges.push((fmt[i], fmt[i + 2]));
            }
            i += 3;
        } else {
            ranges.push((fmt[i], fmt[i]));
            i += 1;
        }
    }
    if i < fmt.len() && fmt[i] == u16::from(b']') {
        Some((ranges, invert, i + 1))
    } else {
        None
    }
}
