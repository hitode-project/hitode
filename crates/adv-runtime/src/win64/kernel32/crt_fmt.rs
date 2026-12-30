//! C `printf`-family formatting and UCRT `__stdio_common_v*printf` thunks.

use super::{crt::CRT_EOF, *};

const CRT_FMT_MAX_OUT: usize = 1 << 20;
const UCRT_STANDARD_SNPRINTF: u64 = 0x02;

pub(super) enum ArgSource {
    Inline {
        regs: [u64; 4],
        next_reg: usize,
        stack_base: u64,
        stack_index: usize,
    },
    VaList {
        ptr: u64,
        index: usize,
    },
}

impl ArgSource {
    pub(super) fn inline(regs: [u64; 4], first_vararg_reg: usize, old_rsp: u64) -> Self {
        Self::Inline {
            regs,
            next_reg: first_vararg_reg,
            stack_base: old_rsp.wrapping_add(0x28),
            stack_index: 0,
        }
    }

    pub(super) fn va_list(ptr: u64) -> Self {
        Self::VaList { ptr, index: 0 }
    }

    pub(super) fn next_u64(&mut self, memory: &GuestAddressSpace) -> io::Result<u64> {
        match self {
            Self::Inline {
                regs,
                next_reg,
                stack_base,
                stack_index,
            } => {
                if *next_reg < 4 {
                    let val = regs[*next_reg];
                    *next_reg += 1;
                    Ok(val)
                } else {
                    let addr = stack_base.wrapping_add((*stack_index as u64) * 8);
                    *stack_index += 1;
                    read_u64(memory, addr)
                }
            }
            Self::VaList { ptr, index } => {
                if *ptr == 0 {
                    return Ok(0);
                }
                let addr = ptr.wrapping_add((*index as u64) * 8);
                *index += 1;
                read_u64(memory, addr)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LengthMod {
    Default,
    Hh,
    H,
    L,
    Ll,
}

#[derive(Default)]
struct FormatSpec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
    length: Option<LengthMod>,
}

impl Kernel32Host {
    pub(super) fn crt_printf_stream(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
    ) -> io::Result<u64> {
        if fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let formatted = format_c_printf(memory, fmt_ptr, &mut args, false)?;
        if self.crt_write_stream_bytes(memory, stream, &formatted)? {
            Ok(formatted.len() as u64)
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_wprintf_stream(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
    ) -> io::Result<u64> {
        if fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let formatted = format_c_printf(memory, fmt_ptr, &mut args, true)?;
        let text = String::from_utf8_lossy(&formatted);
        let wide_len = text.encode_utf16().count();
        if self.crt_write_stream_bytes(memory, stream, text.as_bytes())? {
            Ok(wide_len as u64)
        } else {
            Ok(CRT_EOF)
        }
    }

    pub(super) fn crt_printf_buf(
        &self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        cap: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
        standard_snprintf: bool,
    ) -> io::Result<u64> {
        if fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let formatted = format_c_printf(memory, fmt_ptr, &mut args, false)?;
        let cap_usize = usize::try_from(cap).unwrap_or(usize::MAX);
        if buf_ptr == 0 || cap_usize == 0 {
            return Ok(if standard_snprintf {
                formatted.len() as u64
            } else {
                CRT_EOF
            });
        }
        let copy_len = formatted.len().min(cap_usize - 1);
        if copy_len > 0 {
            memory
                .write(buf_ptr, &formatted[..copy_len])
                .map_err(runtime_error)?;
        }
        memory
            .write(buf_ptr.wrapping_add(copy_len as u64), &[0])
            .map_err(runtime_error)?;
        if !standard_snprintf && formatted.len() >= cap_usize {
            Ok(CRT_EOF)
        } else {
            Ok(formatted.len() as u64)
        }
    }

    pub(super) fn crt_wprintf_buf(
        &self,
        memory: &mut GuestAddressSpace,
        buf_ptr: u64,
        cap: u64,
        fmt_ptr: u64,
        mut args: ArgSource,
        standard_snprintf: bool,
    ) -> io::Result<u64> {
        if fmt_ptr == 0 {
            return Ok(CRT_EOF);
        }
        let formatted = format_c_printf(memory, fmt_ptr, &mut args, true)?;
        let units: Vec<u16> = String::from_utf8_lossy(&formatted).encode_utf16().collect();
        let cap_usize = usize::try_from(cap).unwrap_or(usize::MAX);
        if buf_ptr == 0 || cap_usize == 0 {
            return Ok(if standard_snprintf {
                units.len() as u64
            } else {
                CRT_EOF
            });
        }
        let copy_len = units.len().min(cap_usize - 1);
        let mut out = Vec::with_capacity((copy_len + 1) * 2);
        for &u in &units[..copy_len] {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        memory.write(buf_ptr, &out).map_err(runtime_error)?;
        if !standard_snprintf && units.len() >= cap_usize {
            Ok(CRT_EOF)
        } else {
            Ok(units.len() as u64)
        }
    }

    pub(super) fn crt_stdio_common_vfprintf(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        fmt_ptr: u64,
        va_list: u64,
    ) -> io::Result<u64> {
        self.crt_printf_stream(memory, stream, fmt_ptr, ArgSource::va_list(va_list))
    }

    pub(super) fn crt_stdio_common_vfwprintf(
        &mut self,
        memory: &mut GuestAddressSpace,
        stream: u64,
        fmt_ptr: u64,
        va_list: u64,
    ) -> io::Result<u64> {
        self.crt_wprintf_stream(memory, stream, fmt_ptr, ArgSource::va_list(va_list))
    }

    pub(super) fn crt_stdio_common_vsprintf(
        &self,
        memory: &mut GuestAddressSpace,
        options: u64,
        buf_ptr: u64,
        cap: u64,
        fmt_ptr: u64,
        va_list: u64,
    ) -> io::Result<u64> {
        let standard = (options & UCRT_STANDARD_SNPRINTF) != 0;
        let effective_cap = if cap == u64::MAX {
            CRT_FMT_MAX_OUT as u64
        } else {
            cap
        };
        self.crt_printf_buf(
            memory,
            buf_ptr,
            effective_cap,
            fmt_ptr,
            ArgSource::va_list(va_list),
            standard,
        )
    }

    pub(super) fn crt_stdio_common_vswprintf(
        &self,
        memory: &mut GuestAddressSpace,
        options: u64,
        buf_ptr: u64,
        cap: u64,
        fmt_ptr: u64,
        va_list: u64,
    ) -> io::Result<u64> {
        let standard = (options & UCRT_STANDARD_SNPRINTF) != 0;
        let effective_cap = if cap == u64::MAX {
            CRT_FMT_MAX_OUT as u64
        } else {
            cap
        };
        self.crt_wprintf_buf(
            memory,
            buf_ptr,
            effective_cap,
            fmt_ptr,
            ArgSource::va_list(va_list),
            standard,
        )
    }
}

fn format_c_printf(
    memory: &GuestAddressSpace,
    fmt_ptr: u64,
    args: &mut ArgSource,
    wide_fmt: bool,
) -> io::Result<Vec<u8>> {
    let fmt = if wide_fmt {
        read_utf16_z(memory, fmt_ptr, 0x10_000)?
    } else {
        read_ascii_z(memory, fmt_ptr, 0x10_000)?
    };
    let bytes = fmt.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 32);
    let mut i = 0usize;
    while i < bytes.len() && out.len() < CRT_FMT_MAX_OUT {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        let mut spec = FormatSpec::default();
        while i < bytes.len() {
            match bytes[i] {
                b'-' => spec.left = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.alt = true,
                b'0' => spec.zero = true,
                _ => break,
            }
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'*' {
            i += 1;
            let w = args.next_u64(memory)? as i32;
            if w < 0 {
                spec.left = true;
                spec.width = w.unsigned_abs() as usize;
            } else {
                spec.width = w as usize;
            }
        } else {
            let mut w = 0usize;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                w = w
                    .saturating_mul(10)
                    .saturating_add((bytes[i] - b'0') as usize);
                i += 1;
            }
            spec.width = w;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'*' {
                i += 1;
                let p = args.next_u64(memory)? as i32;
                if p >= 0 {
                    spec.precision = Some(p as usize);
                }
            } else {
                let mut p = 0usize;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    p = p
                        .saturating_mul(10)
                        .saturating_add((bytes[i] - b'0') as usize);
                    i += 1;
                }
                spec.precision = Some(p);
            }
        }
        if i < bytes.len() {
            if bytes[i..].starts_with(b"ll") {
                spec.length = Some(LengthMod::Ll);
                i += 2;
            } else if bytes[i..].starts_with(b"hh") {
                spec.length = Some(LengthMod::Hh);
                i += 2;
            } else if bytes[i..].starts_with(b"I64") {
                spec.length = Some(LengthMod::Ll);
                i += 3;
            } else if bytes[i..].starts_with(b"I32") {
                spec.length = Some(LengthMod::L);
                i += 3;
            } else {
                match bytes[i] {
                    b'h' => {
                        spec.length = Some(LengthMod::H);
                        i += 1;
                    }
                    b'l' => {
                        spec.length = Some(LengthMod::L);
                        i += 1;
                    }
                    b'z' | b't' | b'j' => {
                        spec.length = Some(LengthMod::Ll);
                        i += 1;
                    }
                    b'L' => {
                        spec.length = Some(LengthMod::Default);
                        i += 1;
                    }
                    _ => {}
                }
            }
        }
        if i >= bytes.len() {
            break;
        }
        let conv = bytes[i];
        i += 1;
        format_conversion(memory, conv, &spec, args, &mut out, wide_fmt)?;
    }
    if out.len() > CRT_FMT_MAX_OUT {
        out.truncate(CRT_FMT_MAX_OUT);
    }
    Ok(out)
}

fn format_conversion(
    memory: &GuestAddressSpace,
    conv: u8,
    spec: &FormatSpec,
    args: &mut ArgSource,
    out: &mut Vec<u8>,
    wide_fmt: bool,
) -> io::Result<()> {
    match conv {
        b'd' | b'i' => {
            let raw = args.next_u64(memory)?;
            let val: i128 = match spec.length.unwrap_or(LengthMod::Default) {
                LengthMod::Hh => i128::from(raw as i8),
                LengthMod::H => i128::from(raw as i16),
                LengthMod::Default | LengthMod::L => i128::from(raw as i32),
                LengthMod::Ll => i128::from(raw as i64),
            };
            let prefix = if val < 0 {
                "-"
            } else if spec.plus {
                "+"
            } else if spec.space {
                " "
            } else {
                ""
            };
            let digits = if val == 0 && spec.precision == Some(0) {
                String::new()
            } else {
                format!("{}", val.unsigned_abs())
            };
            push_number(out, prefix, &digits, spec);
        }
        b'u' | b'o' | b'x' | b'X' => {
            let raw = args.next_u64(memory)?;
            let val: u64 = match spec.length.unwrap_or(LengthMod::Default) {
                LengthMod::Hh => u64::from(raw as u8),
                LengthMod::H => u64::from(raw as u16),
                LengthMod::Default | LengthMod::L => u64::from(raw as u32),
                LengthMod::Ll => raw,
            };
            let digits = if val == 0 && spec.precision == Some(0) {
                String::new()
            } else {
                match conv {
                    b'u' => format!("{val}"),
                    b'o' => format!("{val:o}"),
                    b'x' => format!("{val:x}"),
                    b'X' => format!("{val:X}"),
                    _ => unreachable!(),
                }
            };
            let prefix = if spec.alt && val != 0 {
                match conv {
                    b'x' => "0x",
                    b'X' => "0X",
                    b'o' if !digits.starts_with('0') => "0",
                    _ => "",
                }
            } else if spec.alt && conv == b'o' && digits.is_empty() {
                "0"
            } else {
                ""
            };
            push_number(out, prefix, &digits, spec);
        }
        b'p' => {
            let val = args.next_u64(memory)?;
            let text = format!("{val:016X}");
            push_padded(out, text.as_bytes(), spec);
        }
        b'c' | b'C' => {
            let raw = args.next_u64(memory)?;
            let is_wide = match (wide_fmt, conv, spec.length) {
                (_, _, Some(LengthMod::L)) => true,
                (_, _, Some(LengthMod::H)) => false,
                (true, b'c', _) | (false, b'C', _) => true,
                _ => false,
            };
            if is_wide {
                let ch = char::from_u32(raw as u16 as u32).unwrap_or('\u{FFFD}');
                let mut buf = [0u8; 4];
                push_padded(out, ch.encode_utf8(&mut buf).as_bytes(), spec);
            } else {
                push_padded(out, &[raw as u8], spec);
            }
        }
        b's' | b'S' => {
            let ptr = args.next_u64(memory)?;
            let is_wide = match (wide_fmt, conv, spec.length) {
                (_, _, Some(LengthMod::L)) => true,
                (_, _, Some(LengthMod::H)) => false,
                (true, b's', _) | (false, b'S', _) => true,
                _ => false,
            };
            let text = if ptr == 0 {
                "(null)".to_string()
            } else {
                let limit = spec.precision.unwrap_or(0x10_000).min(0x10_000);
                if is_wide {
                    read_utf16_z(memory, ptr, limit)?
                } else {
                    read_ascii_z(memory, ptr, limit)?
                }
            };
            let slice = if let Some(prec) = spec.precision {
                let end = text
                    .char_indices()
                    .nth(prec)
                    .map_or(text.len(), |(idx, _)| idx);
                &text.as_bytes()[..end]
            } else {
                text.as_bytes()
            };
            push_padded(out, slice, spec);
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
            let val = f64::from_bits(args.next_u64(memory)?);
            format_float(out, val, conv, spec);
        }
        other => {
            out.push(b'%');
            out.push(other);
        }
    }
    Ok(())
}

fn push_number(out: &mut Vec<u8>, prefix: &str, digits: &str, spec: &FormatSpec) {
    let min_digits = spec.precision.unwrap_or(1);
    let zero_pad_prec = min_digits.saturating_sub(digits.len());
    let content_len = prefix.len() + zero_pad_prec + digits.len();
    let pad = spec.width.saturating_sub(content_len);
    let use_zero = spec.zero && !spec.left && spec.precision.is_none();
    if !spec.left && !use_zero {
        out.resize(out.len() + pad, b' ');
    }
    out.extend_from_slice(prefix.as_bytes());
    if use_zero {
        out.resize(out.len() + pad, b'0');
    }
    out.resize(out.len() + zero_pad_prec, b'0');
    out.extend_from_slice(digits.as_bytes());
    if spec.left {
        out.resize(out.len() + pad, b' ');
    }
}

fn push_padded(out: &mut Vec<u8>, content: &[u8], spec: &FormatSpec) {
    let pad = spec.width.saturating_sub(content.len());
    if !spec.left {
        out.resize(out.len() + pad, b' ');
    }
    out.extend_from_slice(content);
    if spec.left {
        out.resize(out.len() + pad, b' ');
    }
}

fn format_float(out: &mut Vec<u8>, val: f64, conv: u8, spec: &FormatSpec) {
    let upper = matches!(conv, b'F' | b'E' | b'G');
    let neg = val.is_sign_negative();
    let prefix = if neg {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    };
    if val.is_nan() || val.is_infinite() {
        let body = if val.is_nan() {
            if upper { "NAN" } else { "nan" }
        } else if upper {
            "INF"
        } else {
            "inf"
        };
        let mut combined = String::with_capacity(prefix.len() + body.len());
        combined.push_str(prefix);
        combined.push_str(body);
        push_padded(out, combined.as_bytes(), spec);
        return;
    }
    let abs = val.abs();
    let prec = spec.precision.unwrap_or(6).min(64);
    let body = match conv {
        b'f' | b'F' => {
            let mut s = format!("{abs:.prec$}");
            if spec.alt && prec == 0 && !s.contains('.') {
                s.push('.');
            }
            s
        }
        b'e' | b'E' => format_exp(abs, prec, upper, spec.alt),
        b'g' | b'G' => format_general(abs, prec, upper, spec.alt),
        _ => unreachable!(),
    };
    let content_len = prefix.len() + body.len();
    let pad = spec.width.saturating_sub(content_len);
    let use_zero = spec.zero && !spec.left;
    if !spec.left && !use_zero {
        out.resize(out.len() + pad, b' ');
    }
    out.extend_from_slice(prefix.as_bytes());
    if use_zero {
        out.resize(out.len() + pad, b'0');
    }
    out.extend_from_slice(body.as_bytes());
    if spec.left {
        out.resize(out.len() + pad, b' ');
    }
}

fn format_exp(abs: f64, prec: usize, upper: bool, alt: bool) -> String {
    let raw = format!("{abs:.prec$e}");
    let (mant, exp_str) = raw.split_once('e').unwrap_or((&raw, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let mut m = mant.to_string();
    if alt && prec == 0 && !m.contains('.') {
        m.push('.');
    }
    let e_ch = if upper { 'E' } else { 'e' };
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{m}{e_ch}{sign}{:02}", exp.unsigned_abs())
}

fn format_general(abs: f64, prec: usize, upper: bool, alt: bool) -> String {
    let sig = prec.max(1);
    let exp = if abs == 0.0 {
        0
    } else {
        abs.log10().floor() as i32
    };
    if exp < -4 || exp >= sig as i32 {
        let raw = format_exp(abs, sig - 1, upper, alt);
        if alt {
            raw
        } else {
            let e_ch = if upper { 'E' } else { 'e' };
            if let Some((mant, rest)) = raw.split_once(e_ch) {
                let trimmed = trim_trailing_zeros(mant);
                format!("{trimmed}{e_ch}{rest}")
            } else {
                raw
            }
        }
    } else {
        let frac = (sig as i32 - 1 - exp).max(0) as usize;
        let raw = format!("{abs:.frac$}");
        if alt {
            if frac == 0 && !raw.contains('.') {
                format!("{raw}.")
            } else {
                raw
            }
        } else {
            trim_trailing_zeros(&raw).to_string()
        }
    }
}

fn trim_trailing_zeros(s: &str) -> &str {
    if !s.contains('.') {
        return s;
    }
    let trimmed = s.trim_end_matches('0');
    trimmed.strip_suffix('.').unwrap_or(trimmed)
}
