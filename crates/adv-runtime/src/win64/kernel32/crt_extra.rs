//! Extended CRT thunks: `sscanf`, float conversion, time/calendar, environment,
//! `ctype`, case-insensitive string helpers, and wide-string utilities.

use super::{
    crt::{CRT_EINVAL, CRT_ENOENT, CRT_EOF, CRT_ERANGE, read_c_bytes},
    crt_fmt::ArgSource,
    *,
};

const CRT_MAX_STR: usize = 16 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanLen {
    Default,
    Hh,
    H,
    L,
    Ll,
}

impl Kernel32Host {
    pub(super) fn crt_sscanf(
        &self,
        memory: &mut GuestAddressSpace,
        input_ptr: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
    ) -> io::Result<u64> {
        if input_ptr == 0 || fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let input = read_c_bytes(memory, input_ptr, 0x10_000)?;
        let fmt = read_c_bytes(memory, fmt_ptr, 0x10_000)?;
        let assigned = run_c_sscanf(memory, &input, &fmt, &mut args)?;
        Ok(match assigned {
            Some(n) => n as u64,
            None => CRT_EOF,
        })
    }

    pub(super) fn crt_stdio_common_vsscanf(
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
        let input = read_c_bytes(memory, input_ptr, max_len)?;
        let fmt = read_c_bytes(memory, fmt_ptr, 0x10_000)?;
        let mut args = ArgSource::va_list(va_list);
        let assigned = run_c_sscanf(memory, &input, &fmt, &mut args)?;
        Ok(match assigned {
            Some(n) => n as u64,
            None => CRT_EOF,
        })
    }

    pub(super) fn crt_strtod(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
    ) -> io::Result<f64> {
        let bytes = read_c_bytes(memory, s, 512)?;
        let (val, consumed, range_err) = parse_c_double(&bytes);
        if range_err {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        if endptr != 0 {
            write_u64(memory, endptr, s.wrapping_add(consumed as u64))?;
        }
        Ok(val)
    }

    pub(super) fn crt_strtof(
        &mut self,
        memory: &mut GuestAddressSpace,
        s: u64,
        endptr: u64,
    ) -> io::Result<f32> {
        let d = self.crt_strtod(memory, s, endptr)?;
        let f = d as f32;
        if d != 0.0 && (f.is_infinite() && !d.is_infinite() || f == 0.0) {
            self.set_crt_errno(memory, CRT_ERANGE)?;
        }
        Ok(f)
    }

    pub(super) fn crt_time64(
        &self,
        memory: &mut GuestAddressSpace,
        timer_ptr: u64,
        is_32: bool,
    ) -> io::Result<u64> {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if timer_ptr != 0 {
            if is_32 {
                write_u32(memory, timer_ptr, secs as u32)?;
            } else {
                write_u64(memory, timer_ptr, secs)?;
            }
        }
        Ok(if is_32 { u64::from(secs as u32) } else { secs })
    }

    pub(super) fn crt_clock(&self) -> u64 {
        let ms = (self.started.elapsed().as_millis() as u64).saturating_add(self.sleep_offset_ms);
        u64::from(ms as u32)
    }

    pub(super) fn crt_gmtime64_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        tm_ptr: u64,
        timer_ptr: u64,
    ) -> io::Result<u64> {
        if tm_ptr == 0 || timer_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let secs = read_u64(memory, timer_ptr)? as i64;
        if secs < 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let tm = unix_secs_to_tm(secs as u64);
        let mut buf = [0u8; 36];
        for (i, field) in tm.iter().enumerate() {
            buf[i * 4..(i + 1) * 4].copy_from_slice(&field.to_le_bytes());
        }
        memory.write(tm_ptr, &buf).map_err(runtime_error)?;
        Ok(0)
    }

    pub(super) fn crt_getenv(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
    ) -> io::Result<u64> {
        if name_ptr == 0 {
            return Ok(0);
        }
        let name = read_ascii_z(memory, name_ptr, 1024)?;
        let found = self
            .env_vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
            .map(|(k, v)| (k.to_ascii_uppercase(), v.clone()));
        let Some((key, val)) = found else {
            return Ok(0);
        };
        if let Some((cached_val, cached_va)) = self.crt_env_cache.get(&key)
            && cached_val == &val
        {
            return Ok(*cached_va);
        }
        if let Some((_, old_va)) = self.crt_env_cache.remove(&key) {
            let _ = self.heap_free(memory, PROCESS_HEAP_HANDLE, old_va)?;
        }
        let mut bytes = val.as_bytes().to_vec();
        bytes.push(0);
        let va = self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, bytes.len() as u64)?;
        if va == 0 {
            return Ok(0);
        }
        memory.write(va, &bytes).map_err(runtime_error)?;
        self.crt_env_cache.insert(key, (val, va));
        Ok(va)
    }

    pub(super) fn crt_putenv_s(
        &mut self,
        memory: &mut GuestAddressSpace,
        name_ptr: u64,
        val_ptr: u64,
    ) -> io::Result<u64> {
        if name_ptr == 0 || val_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let name = read_ascii_z(memory, name_ptr, 1024)?;
        if name.is_empty() || name.contains('=') {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::from(CRT_EINVAL));
        }
        let val = read_ascii_z(memory, val_ptr, 4096)?;
        let existing_key = self
            .env_vars
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&name))
            .cloned();
        if let Some(old_k) = existing_key {
            self.env_vars.remove(&old_k);
        }
        let cache_key = name.to_ascii_uppercase();
        if let Some((_, old_va)) = self.crt_env_cache.remove(&cache_key) {
            let _ = self.heap_free(memory, PROCESS_HEAP_HANDLE, old_va)?;
        }
        if !val.is_empty() {
            self.env_vars.insert(name, val);
        }
        Ok(0)
    }

    pub(super) fn crt_stricmp(
        &self,
        memory: &GuestAddressSpace,
        a: u64,
        b: u64,
        max_len: usize,
    ) -> io::Result<u64> {
        let limit = max_len.min(CRT_MAX_STR);
        for i in 0..limit {
            let mut ba = [0u8; 1];
            let mut bb = [0u8; 1];
            memory
                .read(a.wrapping_add(i as u64), &mut ba)
                .map_err(runtime_error)?;
            memory
                .read(b.wrapping_add(i as u64), &mut bb)
                .map_err(runtime_error)?;
            let la = ba[0].to_ascii_lowercase();
            let lb = bb[0].to_ascii_lowercase();
            if la != lb {
                let cmp: i32 = if la < lb { -1 } else { 1 };
                return Ok(u64::from(cmp as u32));
            }
            if ba[0] == 0 {
                return Ok(0);
            }
        }
        Ok(0)
    }

    pub(super) fn crt_strdup(
        &mut self,
        memory: &mut GuestAddressSpace,
        src: u64,
    ) -> io::Result<u64> {
        if src == 0 {
            return Ok(0);
        }
        let mut bytes = read_c_bytes(memory, src, CRT_MAX_STR)?;
        bytes.push(0);
        let dst = self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, bytes.len() as u64)?;
        if dst != 0 {
            memory.write(dst, &bytes).map_err(runtime_error)?;
        }
        Ok(dst)
    }

    pub(super) fn crt_wcscpy(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
    ) -> io::Result<u64> {
        let mut units = read_w_units(memory, src, CRT_MAX_STR / 2)?;
        units.push(0);
        write_w_units(memory, dst, &units)?;
        Ok(dst)
    }

    pub(super) fn crt_wcsncpy(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
        n: u64,
    ) -> io::Result<u64> {
        let limit = usize::try_from(n)
            .ok()
            .filter(|&v| v <= CRT_MAX_STR / 2)
            .ok_or_else(|| runtime_error("CRT wcsncpy exceeds limit"))?;
        if limit == 0 {
            return Ok(dst);
        }
        let raw = read_w_units(memory, src, limit)?;
        let mut out = vec![0u16; limit];
        let copy_len = raw.len().min(limit);
        out[..copy_len].copy_from_slice(&raw[..copy_len]);
        write_w_units(memory, dst, &out)?;
        Ok(dst)
    }

    pub(super) fn crt_wcscat(
        &self,
        memory: &mut GuestAddressSpace,
        dst: u64,
        src: u64,
    ) -> io::Result<u64> {
        let dst_len = self.crt_wcslen(memory, dst)?;
        let mut units = read_w_units(memory, src, CRT_MAX_STR / 2)?;
        units.push(0);
        write_w_units(memory, dst.wrapping_add(dst_len * 2), &units)?;
        Ok(dst)
    }

    pub(super) fn crt_wcschr(
        &self,
        memory: &GuestAddressSpace,
        s: u64,
        ch: u32,
        last: bool,
    ) -> io::Result<u64> {
        let needle = ch as u16;
        let mut found = 0u64;
        for i in 0..(CRT_MAX_STR / 2) {
            let addr = s.wrapping_add((i as u64) * 2);
            let mut b = [0u8; 2];
            memory.read(addr, &mut b).map_err(runtime_error)?;
            let u = u16::from_le_bytes(b);
            if u == needle {
                found = addr;
                if !last {
                    return Ok(found);
                }
            }
            if u == 0 {
                return Ok(found);
            }
        }
        Ok(found)
    }

    pub(super) fn crt_wcsncmp(
        &self,
        memory: &GuestAddressSpace,
        a: u64,
        b: u64,
        max_len: usize,
    ) -> io::Result<u64> {
        let limit = max_len.min(CRT_MAX_STR / 2);
        for i in 0..limit {
            let off = (i as u64) * 2;
            let mut ba = [0u8; 2];
            let mut bb = [0u8; 2];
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

    pub(super) fn crt_wcsstr(
        &self,
        memory: &GuestAddressSpace,
        haystack: u64,
        needle: u64,
    ) -> io::Result<u64> {
        let needle_u = read_w_units(memory, needle, CRT_MAX_STR / 2)?;
        if needle_u.is_empty() {
            return Ok(haystack);
        }
        let hay_u = read_w_units(memory, haystack, CRT_MAX_STR / 2)?;
        if let Some(pos) = hay_u
            .windows(needle_u.len())
            .position(|w| w == needle_u.as_slice())
        {
            Ok(haystack.wrapping_add((pos as u64) * 2))
        } else {
            Ok(0)
        }
    }

    pub(super) fn crt_wcsdup(
        &mut self,
        memory: &mut GuestAddressSpace,
        src: u64,
    ) -> io::Result<u64> {
        if src == 0 {
            return Ok(0);
        }
        let mut units = read_w_units(memory, src, CRT_MAX_STR / 2)?;
        units.push(0);
        let dst = self.heap_alloc(memory, PROCESS_HEAP_HANDLE, 0, (units.len() * 2) as u64)?;
        if dst != 0 {
            write_w_units(memory, dst, &units)?;
        }
        Ok(dst)
    }

    pub(super) fn crt_findfirst(
        &mut self,
        memory: &mut GuestAddressSpace,
        pattern_ptr: u64,
        data_ptr: u64,
        size_64: bool,
    ) -> io::Result<u64> {
        if pattern_ptr == 0 || data_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(u64::MAX);
        }
        let raw = read_ascii_z(memory, pattern_ptr, 1024)?;
        let entries = match self.collect_find_entries(&raw) {
            Ok(v) => v,
            Err(_) => {
                self.set_crt_errno(memory, CRT_ENOENT)?;
                return Ok(u64::MAX);
            }
        };
        write_crt_finddata(memory, data_ptr, &entries[0], size_64)?;
        let handle = self.next_find_handle;
        self.next_find_handle = self.next_find_handle.wrapping_add(4);
        self.finds.insert(handle, FindState { entries, cursor: 1 });
        Ok(handle)
    }

    pub(super) fn crt_findnext(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        data_ptr: u64,
        size_64: bool,
    ) -> io::Result<u64> {
        if data_ptr == 0 {
            self.set_crt_errno(memory, CRT_EINVAL)?;
            return Ok(CRT_EOF);
        }
        let next_entry = match self.finds.get_mut(&handle) {
            Some(state) if state.cursor < state.entries.len() => {
                let e = state.entries[state.cursor].clone();
                state.cursor += 1;
                Some(e)
            }
            _ => None,
        };
        let Some(entry) = next_entry else {
            self.set_crt_errno(memory, CRT_ENOENT)?;
            return Ok(CRT_EOF);
        };
        write_crt_finddata(memory, data_ptr, &entry, size_64)?;
        Ok(0)
    }

    pub(super) fn crt_findclose(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        if self.finds.remove(&handle).is_some() {
            Ok(0)
        } else {
            self.set_crt_errno(memory, CRT_ENOENT)?;
            Ok(CRT_EOF)
        }
    }
}

fn write_crt_finddata(
    memory: &mut GuestAddressSpace,
    data_ptr: u64,
    entry: &FindEntry,
    size_64: bool,
) -> io::Result<()> {
    let attrib: u32 = if entry.is_dir { 0x10 } else { 0x20 };
    let unix_secs = entry.mtime.saturating_sub(FILETIME_UNIX_EPOCH_OFFSET) / 10_000_000;
    let total = if size_64 { 0x130 } else { 0x128 };
    let mut buf = vec![0u8; total];
    buf[0x00..0x04].copy_from_slice(&attrib.to_le_bytes());
    buf[0x08..0x10].copy_from_slice(&unix_secs.to_le_bytes());
    buf[0x10..0x18].copy_from_slice(&unix_secs.to_le_bytes());
    buf[0x18..0x20].copy_from_slice(&unix_secs.to_le_bytes());
    let name_off = if size_64 {
        buf[0x20..0x28].copy_from_slice(&entry.size.to_le_bytes());
        0x28
    } else {
        buf[0x20..0x24].copy_from_slice(&(entry.size as u32).to_le_bytes());
        0x24
    };
    for (i, &b) in entry.name.as_bytes().iter().take(259).enumerate() {
        buf[name_off + i] = b;
    }
    memory.write(data_ptr, &buf).map_err(runtime_error)
}

pub(super) fn crt_ctype(thunk: Thunk, ch: i32) -> u64 {
    let b = if (0..=255).contains(&ch) {
        Some(ch as u8)
    } else {
        None
    };
    match thunk {
        Thunk::CrtIsalpha => u64::from(b.is_some_and(|c| c.is_ascii_alphabetic())),
        Thunk::CrtIsdigit => u64::from(b.is_some_and(|c| c.is_ascii_digit())),
        Thunk::CrtIsalnum => u64::from(b.is_some_and(|c| c.is_ascii_alphanumeric())),
        Thunk::CrtIsspace => {
            u64::from(b.is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)))
        }
        Thunk::CrtIsupper => u64::from(b.is_some_and(|c| c.is_ascii_uppercase())),
        Thunk::CrtIslower => u64::from(b.is_some_and(|c| c.is_ascii_lowercase())),
        Thunk::CrtIsxdigit => u64::from(b.is_some_and(|c| c.is_ascii_hexdigit())),
        Thunk::CrtIsprint => u64::from(b.is_some_and(|c| (0x20..=0x7e).contains(&c))),
        Thunk::CrtIscntrl => u64::from(b.is_some_and(|c| c < 0x20 || c == 0x7f)),
        Thunk::CrtIspunct => u64::from(b.is_some_and(|c| c.is_ascii_punctuation())),
        Thunk::CrtIsgraph => u64::from(b.is_some_and(|c| (0x21..=0x7e).contains(&c))),
        Thunk::CrtTolower => {
            if let Some(c) = b {
                u64::from(c.to_ascii_lowercase())
            } else {
                u64::from(ch as u32)
            }
        }
        Thunk::CrtToupper => {
            if let Some(c) = b {
                u64::from(c.to_ascii_uppercase())
            } else {
                u64::from(ch as u32)
            }
        }
        _ => 0,
    }
}

pub(super) fn read_w_units(
    memory: &GuestAddressSpace,
    addr: u64,
    max_units: usize,
) -> io::Result<Vec<u16>> {
    let mut out = Vec::new();
    for i in 0..max_units {
        let mut b = [0u8; 2];
        memory
            .read(addr.wrapping_add((i as u64) * 2), &mut b)
            .map_err(runtime_error)?;
        let u = u16::from_le_bytes(b);
        if u == 0 {
            break;
        }
        out.push(u);
    }
    Ok(out)
}

pub(super) fn write_w_units(
    memory: &mut GuestAddressSpace,
    addr: u64,
    units: &[u16],
) -> io::Result<()> {
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    memory.write(addr, &bytes).map_err(runtime_error)
}

pub(super) fn unix_secs_to_tm(secs: u64) -> [i32; 9] {
    let sec = (secs % 60) as i32;
    let min = ((secs / 60) % 60) as i32;
    let hour = ((secs / 3600) % 24) as i32;
    let days = (secs / 86400) as i64;
    let wday = ((days + 4) % 7) as i32;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let mday = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let year = (y + i64::from(month <= 2)) as i32;
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    const CUM_DAYS: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = CUM_DAYS[(month - 1) as usize] + mday - 1 + i32::from(leap && month > 2);
    [sec, min, hour, mday, month - 1, year - 1900, wday, yday, 0]
}

pub(super) fn parse_c_double(bytes: &[u8]) -> (f64, usize, bool) {
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let sign_start = i;
    let mut neg = false;
    if i < bytes.len() {
        if bytes[i] == b'-' {
            neg = true;
            i += 1;
        } else if bytes[i] == b'+' {
            i += 1;
        }
    }
    let rest = &bytes[i..];
    if rest.len() >= 3 {
        let lower3 = [
            rest[0].to_ascii_lowercase(),
            rest[1].to_ascii_lowercase(),
            rest[2].to_ascii_lowercase(),
        ];
        if &lower3 == b"inf" {
            let mut end = i + 3;
            if rest.len() >= 8 && rest[3..8].eq_ignore_ascii_case(b"inity") {
                end = i + 8;
            }
            return (
                if neg {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                },
                end,
                false,
            );
        }
        if &lower3 == b"nan" {
            let mut end = i + 3;
            if bytes.get(end) == Some(&b'(') {
                let mut k = end + 1;
                while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                    k += 1;
                }
                if bytes.get(k) == Some(&b')') {
                    end = k + 1;
                }
            }
            return (if neg { -f64::NAN } else { f64::NAN }, end, false);
        }
    }
    let digit_start = i;
    let mut has_digits = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digits = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digits = true;
            i += 1;
        }
    }
    if !has_digits {
        return (0.0, 0, false);
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let exp_pos = i;
        let mut k = i + 1;
        if k < bytes.len() && matches!(bytes[k], b'+' | b'-') {
            k += 1;
        }
        let exp_digits = k;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k > exp_digits {
            i = k;
        } else {
            i = exp_pos;
        }
    }
    let slice = std::str::from_utf8(&bytes[sign_start..i]).unwrap_or("0");
    let val: f64 = slice.parse().unwrap_or(0.0);
    let range_err = val.is_infinite()
        || (val == 0.0
            && bytes[digit_start..i]
                .iter()
                .any(|&b| (b'1'..=b'9').contains(&b)));
    (val, i, range_err)
}

fn run_c_sscanf(
    memory: &mut GuestAddressSpace,
    input: &[u8],
    fmt: &[u8],
    args: &mut ArgSource,
) -> io::Result<Option<usize>> {
    let mut fi = 0usize;
    let mut ii = 0usize;
    let mut assigned = 0usize;
    let mut matched_any = false;

    while fi < fmt.len() {
        if fmt[fi].is_ascii_whitespace() {
            while fi < fmt.len() && fmt[fi].is_ascii_whitespace() {
                fi += 1;
            }
            while ii < input.len() && input[ii].is_ascii_whitespace() {
                ii += 1;
            }
            continue;
        }
        if fmt[fi] != b'%' {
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
        if fmt[fi] == b'%' {
            while ii < input.len() && input[ii].is_ascii_whitespace() {
                ii += 1;
            }
            if ii >= input.len() {
                return Ok(if matched_any { Some(assigned) } else { None });
            }
            if input[ii] != b'%' {
                return Ok(Some(assigned));
            }
            fi += 1;
            ii += 1;
            continue;
        }
        let suppress = if fmt[fi] == b'*' {
            fi += 1;
            true
        } else {
            false
        };
        let mut width: Option<usize> = None;
        while fi < fmt.len() && fmt[fi].is_ascii_digit() {
            let cur = width.unwrap_or(0);
            width = Some(
                cur.saturating_mul(10)
                    .saturating_add((fmt[fi] - b'0') as usize),
            );
            fi += 1;
        }
        let mut len_mod = ScanLen::Default;
        if fi < fmt.len() {
            if fmt[fi..].starts_with(b"ll") {
                len_mod = ScanLen::Ll;
                fi += 2;
            } else if fmt[fi..].starts_with(b"hh") {
                len_mod = ScanLen::Hh;
                fi += 2;
            } else if fmt[fi..].starts_with(b"I64") {
                len_mod = ScanLen::Ll;
                fi += 3;
            } else if fmt[fi] == b'h' {
                len_mod = ScanLen::H;
                fi += 1;
            } else if fmt[fi] == b'l' {
                len_mod = ScanLen::L;
                fi += 1;
            } else if matches!(fmt[fi], b'z' | b't' | b'j') {
                len_mod = ScanLen::Ll;
                fi += 1;
            }
        }
        if fi >= fmt.len() {
            break;
        }
        let conv = fmt[fi];
        fi += 1;
        if conv == b'n' {
            if !suppress {
                let dst = args.next_u64(memory)?;
                write_scan_int(memory, dst, ii as u64, len_mod)?;
            }
            continue;
        }
        if !matches!(conv, b'c' | b'[') {
            while ii < input.len() && input[ii].is_ascii_whitespace() {
                ii += 1;
            }
        }
        if ii >= input.len() {
            return Ok(if matched_any { Some(assigned) } else { None });
        }
        let max_w = width.unwrap_or(usize::MAX);
        let avail = &input[ii..input.len().min(ii.saturating_add(max_w))];
        match conv {
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => {
                let base = match conv {
                    b'd' | b'u' => 10,
                    b'o' => 8,
                    b'x' | b'X' => 16,
                    b'i' => 0,
                    _ => unreachable!(),
                };
                let (val, used) = scan_int_token(avail, base);
                if used == 0 {
                    return Ok(Some(assigned));
                }
                ii += used;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    write_scan_int(memory, dst, val, len_mod)?;
                    assigned += 1;
                }
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let (val, used, _) = parse_c_double(avail);
                if used == 0 {
                    return Ok(Some(assigned));
                }
                ii += used;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    if matches!(len_mod, ScanLen::L | ScanLen::Ll) {
                        write_u64(memory, dst, val.to_bits())?;
                    } else {
                        write_u32(memory, dst, (val as f32).to_bits())?;
                    }
                    assigned += 1;
                }
            }
            b's' => {
                let mut end = 0usize;
                while end < avail.len() && !avail[end].is_ascii_whitespace() {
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
                    memory.write(dst, &out).map_err(runtime_error)?;
                    assigned += 1;
                }
            }
            b'c' => {
                let count = width.unwrap_or(1);
                if input.len() - ii < count {
                    return Ok(if matched_any { Some(assigned) } else { None });
                }
                let slice = &input[ii..ii + count];
                ii += count;
                matched_any = true;
                if !suppress {
                    let dst = args.next_u64(memory)?;
                    memory.write(dst, slice).map_err(runtime_error)?;
                    assigned += 1;
                }
            }
            b'[' => {
                let Some((set, invert, next_fi)) = parse_scanset(fmt, fi) else {
                    return Ok(Some(assigned));
                };
                fi = next_fi;
                let mut end = 0usize;
                while end < avail.len() {
                    let in_set = set[avail[end] as usize];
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
                    memory.write(dst, &out).map_err(runtime_error)?;
                    assigned += 1;
                }
            }
            _ => return Ok(Some(assigned)),
        }
    }
    Ok(Some(assigned))
}

fn write_scan_int(
    memory: &mut GuestAddressSpace,
    dst: u64,
    val: u64,
    len_mod: ScanLen,
) -> io::Result<()> {
    if dst == 0 {
        return Ok(());
    }
    match len_mod {
        ScanLen::Hh => memory.write(dst, &[val as u8]).map_err(runtime_error),
        ScanLen::H => memory
            .write(dst, &(val as u16).to_le_bytes())
            .map_err(runtime_error),
        ScanLen::Default | ScanLen::L => write_u32(memory, dst, val as u32),
        ScanLen::Ll => write_u64(memory, dst, val),
    }
}

pub(super) fn scan_int_token(bytes: &[u8], base: i32) -> (u64, usize) {
    let mut i = 0usize;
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
                    .and_then(|&b| scan_digit(b))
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
            .and_then(|&b| scan_digit(b))
            .is_some_and(|d| d < 16)
    {
        i += 2;
        16
    } else {
        base as u32
    };
    let start = i;
    let mut acc: u64 = 0;
    while i < bytes.len() {
        let Some(d) = scan_digit(bytes[i]).filter(|&d| d < radix) else {
            break;
        };
        acc = acc
            .wrapping_mul(u64::from(radix))
            .wrapping_add(u64::from(d));
        i += 1;
    }
    if i == start {
        return (0, 0);
    }
    let val = if neg { 0u64.wrapping_sub(acc) } else { acc };
    (val, i)
}

fn scan_digit(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 10),
        b'A'..=b'Z' => Some(u32::from(b - b'A') + 10),
        _ => None,
    }
}

fn parse_scanset(fmt: &[u8], mut i: usize) -> Option<([bool; 256], bool, usize)> {
    let mut set = [false; 256];
    let invert = if fmt.get(i) == Some(&b'^') {
        i += 1;
        true
    } else {
        false
    };
    if fmt.get(i) == Some(&b']') {
        set[b']' as usize] = true;
        i += 1;
    }
    while i < fmt.len() && fmt[i] != b']' {
        if i + 2 < fmt.len() && fmt[i + 1] == b'-' && fmt[i + 2] != b']' {
            let start = fmt[i];
            let end = fmt[i + 2];
            if start <= end {
                for b in start..=end {
                    set[b as usize] = true;
                }
            }
            i += 3;
        } else {
            set[fmt[i] as usize] = true;
            i += 1;
        }
    }
    if i < fmt.len() && fmt[i] == b']' {
        Some((set, invert, i + 1))
    } else {
        None
    }
}
