//! Read-only caching for Wine `kernel32.dll` private profile (`.ini`) queries.
//!
//! Many engines poll `GetPrivateProfileInt*` / `GetPrivateProfileString*` every
//! frame or main-loop tick without caching values in memory. Wine's
//! `PROFILE_Open` checks `IniFileMapping` in the registry and opens, stats, and
//! closes the `.ini` file on every call, burning host filesystem/wineserver CPU
//! and preventing productive-polling idle detection (`PROC-CLOCK-5`/`7`).
//!
//! We memoize single-key read results returned by Wine itself, keyed by all
//! inputs (plus current working directory for relative paths), and invalidate
//! the entire cache whenever any filesystem mutation (`file::probe_revision`),
//! registry content mutation (`registry::content_revision`), or profile write
//! (`WritePrivateProfile*` / `WriteProfile*`) occurs on this execution owner.

use std::cell::Cell;
use std::collections::HashMap;

use adv_cpu::backend::{Guest, GuestExt, Prot};
use adv_machine::{Conv, Env, Observation, Outcome, Resume};

use super::Body;

const TEB_LAST_ERROR: u32 = 0x34;
const PEB_PROCESS_PARAMETERS: u32 = 0x10;
/// `RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath` (`UNICODE_STRING`) on i386.
const PARAMS_CURRENT_DIRECTORY: u32 = 0x24;
const ERROR_SUCCESS: u32 = 0;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
/// Distinct non-Win32 sentinels written to `TEB.LastError` across a cache-miss
/// trampoline call so we can distinguish "Wine preserved LastError" from
/// "Wine explicitly called SetLastError with the same value".
const LAST_ERROR_SENTINEL_A: u32 = 0x5E47_19E1;
const LAST_ERROR_SENTINEL_B: u32 = 0x5E47_19E2;

const MAX_STR_BYTES: usize = 1024;
const MAX_OUT_CHARS: u32 = 4096;
const MAX_CACHE_ENTRIES: usize = 512;

thread_local! {
    static WRITE_REVISION: Cell<u64> = const { Cell::new(0) };
}

fn bump_write_revision() {
    WRITE_REVISION.set(WRITE_REVISION.get().wrapping_add(1));
}

type Revision = ((u64, u64, u64), u64, u64);

fn current_revision() -> Revision {
    (
        crate::file::probe_revision(),
        crate::registry::content_revision(),
        WRITE_REVISION.get(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum QueryKind {
    IntA,
    IntW,
    StringA,
    StringW,
}

impl QueryKind {
    fn unit_bytes(self) -> usize {
        match self {
            Self::IntA | Self::StringA => 1,
            Self::IntW | Self::StringW => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    kind: QueryKind,
    /// Current working directory UTF-16LE bytes for relative filenames; empty
    /// for absolute paths.
    cwd: Vec<u8>,
    filename: Option<Vec<u8>>,
    section: Vec<u8>,
    key: Vec<u8>,
    default_int: u32,
    default_str: Option<Vec<u8>>,
    out_size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheEntry {
    result: u32,
    /// Output bytes written to `lpReturnedString` for `StringA`/`StringW`.
    data: Vec<u8>,
    /// `TEB.LastError` to replay if Wine updated it on the miss.
    last_error: Option<u32>,
}

#[derive(Default)]
struct ProfileCache {
    revision: Revision,
    entries: HashMap<CacheKey, CacheEntry>,
}

impl ProfileCache {
    fn sync(&mut self, revision: Revision) {
        if self.revision != revision {
            self.entries.clear();
            self.revision = revision;
        }
    }

    fn get(&mut self, revision: Revision, key: &CacheKey) -> Option<&CacheEntry> {
        self.sync(revision);
        self.entries.get(key)
    }

    fn insert(&mut self, revision: Revision, key: CacheKey, entry: CacheEntry) {
        self.sync(revision);
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            self.entries.clear();
        }
        self.entries.insert(key, entry);
    }
}

pub(super) fn bodies() -> Vec<Body> {
    vec![
        Body {
            name: "kernel32.dll!GetPrivateProfileIntA".into(),
            conv: Conv::Stdcall { argc: 4 },
            body: None,
            handler: get_private_profile_int_a,
            direct: None,
        },
        Body {
            name: "kernel32.dll!GetPrivateProfileIntW".into(),
            conv: Conv::Stdcall { argc: 4 },
            body: None,
            handler: get_private_profile_int_w,
            direct: None,
        },
        Body {
            name: "kernel32.dll!GetPrivateProfileStringA".into(),
            conv: Conv::Stdcall { argc: 6 },
            body: None,
            handler: get_private_profile_string_a,
            direct: None,
        },
        Body {
            name: "kernel32.dll!GetPrivateProfileStringW".into(),
            conv: Conv::Stdcall { argc: 6 },
            body: None,
            handler: get_private_profile_string_w,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileStringA".into(),
            conv: Conv::Stdcall { argc: 4 },
            body: None,
            handler: write_profile_4,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileStringW".into(),
            conv: Conv::Stdcall { argc: 4 },
            body: None,
            handler: write_profile_4,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileSectionA".into(),
            conv: Conv::Stdcall { argc: 3 },
            body: None,
            handler: write_profile_3,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileSectionW".into(),
            conv: Conv::Stdcall { argc: 3 },
            body: None,
            handler: write_profile_3,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileStructA".into(),
            conv: Conv::Stdcall { argc: 5 },
            body: None,
            handler: write_profile_5,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WritePrivateProfileStructW".into(),
            conv: Conv::Stdcall { argc: 5 },
            body: None,
            handler: write_profile_5,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WriteProfileStringA".into(),
            conv: Conv::Stdcall { argc: 3 },
            body: None,
            handler: write_profile_3,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WriteProfileStringW".into(),
            conv: Conv::Stdcall { argc: 3 },
            body: None,
            handler: write_profile_3,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WriteProfileSectionA".into(),
            conv: Conv::Stdcall { argc: 2 },
            body: None,
            handler: write_profile_2,
            direct: None,
        },
        Body {
            name: "kernel32.dll!WriteProfileSectionW".into(),
            conv: Conv::Stdcall { argc: 2 },
            body: None,
            handler: write_profile_2,
            direct: None,
        },
    ]
}

fn read_nul_terminated(cpu: &dyn Guest, mut addr: u32, wide: bool) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut page_buf = [0u8; 256];
    while out.len() < MAX_STR_BYTES {
        let page_rem = (4096 - (addr & 4095)) as usize;
        let max_rem = MAX_STR_BYTES - out.len();
        let chunk = page_rem.min(page_buf.len()).min(max_rem);
        // Align chunk to unit boundary when wide, except if straddling a page boundary.
        let chunk = if wide && chunk >= 2 {
            chunk & !1
        } else {
            chunk
        };
        if chunk == 0 {
            return None;
        }
        cpu.read(addr, &mut page_buf[..chunk]).ok()?;
        if !wide {
            if let Some(pos) = page_buf[..chunk].iter().position(|&b| b == 0) {
                out.extend_from_slice(&page_buf[..pos]);
                return Some(out);
            }
            out.extend_from_slice(&page_buf[..chunk]);
        } else if chunk == 1 {
            // Odd page-boundary byte: read one more byte from the next page to complete the u16.
            let mut second = [0u8; 1];
            cpu.read(addr.checked_add(1)?, &mut second).ok()?;
            if page_buf[0] == 0 && second[0] == 0 {
                return Some(out);
            }
            out.push(page_buf[0]);
            out.push(second[0]);
            addr = addr.checked_add(2)?;
            continue;
        } else {
            let mut i = 0;
            while i + 1 < chunk {
                if page_buf[i] == 0 && page_buf[i + 1] == 0 {
                    out.extend_from_slice(&page_buf[..i]);
                    return Some(out);
                }
                i += 2;
            }
            out.extend_from_slice(&page_buf[..chunk]);
        }
        addr = addr.checked_add(chunk as u32)?;
    }
    None
}

fn is_absolute_path(bytes: &[u8], wide: bool) -> bool {
    if !wide {
        (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
            || (bytes.len() >= 2
                && matches!(bytes[0], b'\\' | b'/')
                && matches!(bytes[1], b'\\' | b'/'))
    } else {
        let u16_at = |i: usize| -> Option<u16> {
            let off = i * 2;
            let lo = *bytes.get(off)?;
            let hi = *bytes.get(off + 1)?;
            Some(u16::from_le_bytes([lo, hi]))
        };
        let is_sep = |c: u16| c == b'\\' as u16 || c == b'/' as u16;
        if let (Some(c0), Some(c1), Some(c2)) = (u16_at(0), u16_at(1), u16_at(2))
            && c0 <= 0x7f
            && (c0 as u8).is_ascii_alphabetic()
            && c1 == b':' as u16
            && is_sep(c2)
        {
            return true;
        }
        matches!((u16_at(0), u16_at(1)), (Some(c0), Some(c1)) if is_sep(c0) && is_sep(c1))
    }
}

fn read_process_cwd(env: &Env<'_>) -> Option<Vec<u8>> {
    let peb = env.sys.peb;
    if peb == 0 {
        return None;
    }
    let params = env.cpu.read_u32(peb + PEB_PROCESS_PARAMETERS).ok()?;
    if params == 0 {
        return None;
    }
    let len = env.cpu.read_u16(params + PARAMS_CURRENT_DIRECTORY).ok()? as usize;
    let buf = env
        .cpu
        .read_u32(params + PARAMS_CURRENT_DIRECTORY + 4)
        .ok()?;
    if len == 0 || len > MAX_STR_BYTES || buf == 0 {
        return None;
    }
    let mut cwd = vec![0u8; len];
    env.cpu.read(buf, &mut cwd).ok()?;
    Some(cwd)
}

fn resolve_cwd_for_filename(env: &Env<'_>, filename: Option<&[u8]>, wide: bool) -> Option<Vec<u8>> {
    match filename {
        None => Some(Vec::new()),
        Some(bytes) if is_absolute_path(bytes, wide) => Some(Vec::new()),
        Some(_) => read_process_cwd(env),
    }
}

fn pick_sentinel(err_before: u32) -> u32 {
    if err_before == LAST_ERROR_SENTINEL_A {
        LAST_ERROR_SENTINEL_B
    } else {
        LAST_ERROR_SENTINEL_A
    }
}

/// Only cache results whose `LastError` reflects deterministic success or a
/// missing file/path/key. Transient open failures such as
/// `ERROR_SHARING_VIOLATION` (32), `ERROR_LOCK_VIOLATION` (33), or
/// `ERROR_ACCESS_DENIED` (5) must never be memoized because closing an
/// exclusive handle does not bump `file::probe_revision()`.
fn is_cacheable_error(written_error: Option<u32>) -> bool {
    matches!(
        written_error,
        None | Some(ERROR_SUCCESS) | Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND)
    )
}

fn prepare_last_error_probe(env: &mut Env<'_>) -> Option<(u32, u32)> {
    let addr = env.ctx().teb.checked_add(TEB_LAST_ERROR)?;
    let err_before = env.cpu.read_u32(addr).ok()?;
    let sentinel = pick_sentinel(err_before);
    env.cpu.write_u32(addr, sentinel).ok()?;
    Some((err_before, sentinel))
}

/// Restores `TEB.LastError` if Wine left our sentinel untouched, and returns
/// `(cacheable, written_last_error)`.
fn finish_last_error_probe(env: &mut Env<'_>, probe: Option<(u32, u32)>) -> (bool, Option<u32>) {
    let Some((err_before, sentinel)) = probe else {
        return (false, None);
    };
    let Some(addr) = env.ctx().teb.checked_add(TEB_LAST_ERROR) else {
        return (false, None);
    };
    let Ok(err_after) = env.cpu.read_u32(addr) else {
        return (false, None);
    };
    if err_after == sentinel {
        let _ = env.cpu.write_u32(addr, err_before);
        (true, None)
    } else {
        (is_cacheable_error(Some(err_after)), Some(err_after))
    }
}

fn restore_last_error_probe(env: &mut Env<'_>, probe: Option<(u32, u32)>) {
    let Some((err_before, sentinel)) = probe else {
        return;
    };
    let Some(addr) = env.ctx().teb.checked_add(TEB_LAST_ERROR) else {
        return;
    };
    if env.cpu.read_u32(addr).ok() == Some(sentinel) {
        let _ = env.cpu.write_u32(addr, err_before);
    }
}

fn get_private_profile_int(env: &mut Env<'_>, kind: QueryKind) -> Outcome {
    let wide = kind == QueryKind::IntW;
    let section_ptr = env.arg(0);
    let key_ptr = env.arg(1);
    let default_int = env.arg(2);
    let filename_ptr = env.arg(3);
    if section_ptr == 0 || key_ptr == 0 {
        return super::resume_original(env);
    }
    let (Some(section), Some(key)) = (
        read_nul_terminated(env.cpu, section_ptr, wide),
        read_nul_terminated(env.cpu, key_ptr, wide),
    ) else {
        return super::resume_original(env);
    };
    let filename = if filename_ptr == 0 {
        None
    } else {
        let Some(name) = read_nul_terminated(env.cpu, filename_ptr, wide) else {
            return super::resume_original(env);
        };
        Some(name)
    };
    let Some(cwd) = resolve_cwd_for_filename(env, filename.as_deref(), wide) else {
        return super::resume_original(env);
    };
    let cache_key = CacheKey {
        kind,
        cwd,
        filename,
        section,
        key,
        default_int,
        default_str: None,
        out_size: 0,
    };
    let rev = current_revision();
    if let Some(hit) = env
        .ext
        .get_or_default::<ProfileCache>()
        .get(rev, &cache_key)
        .cloned()
    {
        if let Some(err) = hit.last_error {
            let _ = env.cpu.write_u32(env.ctx().teb + TEB_LAST_ERROR, err);
        }
        env.sys.poll_observation(Observation::Event);
        return Outcome::Return(hit.result);
    }
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let last_error_probe = prepare_last_error_probe(env);
    Outcome::call(
        trampoline,
        [section_ptr, key_ptr, default_int, filename_ptr],
        move |env, resume| match resume {
            Resume::Returned(ret) => {
                let (cacheable, last_error) = finish_last_error_probe(env, last_error_probe);
                if cacheable && current_revision() == rev {
                    env.ext.get_or_default::<ProfileCache>().insert(
                        rev,
                        cache_key,
                        CacheEntry {
                            result: ret,
                            data: Vec::new(),
                            last_error,
                        },
                    );
                }
                Outcome::Return(ret)
            }
            _ => {
                restore_last_error_probe(env, last_error_probe);
                Outcome::Return(default_int)
            }
        },
    )
}

fn get_private_profile_string(env: &mut Env<'_>, kind: QueryKind) -> Outcome {
    let wide = kind == QueryKind::StringW;
    let unit = kind.unit_bytes();
    let section_ptr = env.arg(0);
    let key_ptr = env.arg(1);
    let default_ptr = env.arg(2);
    let out_buf = env.arg(3);
    let out_size = env.arg(4);
    let filename_ptr = env.arg(5);
    if section_ptr == 0 || key_ptr == 0 || out_buf == 0 || out_size == 0 || out_size > MAX_OUT_CHARS
    {
        return super::resume_original(env);
    }
    let (Some(section), Some(key)) = (
        read_nul_terminated(env.cpu, section_ptr, wide),
        read_nul_terminated(env.cpu, key_ptr, wide),
    ) else {
        return super::resume_original(env);
    };
    let default_str = if default_ptr == 0 {
        None
    } else {
        let Some(s) = read_nul_terminated(env.cpu, default_ptr, wide) else {
            return super::resume_original(env);
        };
        Some(s)
    };
    let filename = if filename_ptr == 0 {
        None
    } else {
        let Some(name) = read_nul_terminated(env.cpu, filename_ptr, wide) else {
            return super::resume_original(env);
        };
        Some(name)
    };
    let Some(cwd) = resolve_cwd_for_filename(env, filename.as_deref(), wide) else {
        return super::resume_original(env);
    };
    let cache_key = CacheKey {
        kind,
        cwd,
        filename,
        section,
        key,
        default_int: 0,
        default_str,
        out_size,
    };
    let rev = current_revision();
    if let Some(hit) = env
        .ext
        .get_or_default::<ProfileCache>()
        .get(rev, &cache_key)
        .cloned()
    {
        if !hit.data.is_empty()
            && !env
                .cpu
                .accessible(out_buf, hit.data.len() as u32, Prot::WRITE)
        {
            return super::resume_original(env);
        }
        if !hit.data.is_empty() && env.cpu.write(out_buf, &hit.data).is_err() {
            return super::resume_original(env);
        }
        if let Some(err) = hit.last_error {
            let _ = env.cpu.write_u32(env.ctx().teb + TEB_LAST_ERROR, err);
        }
        env.sys.poll_observation(Observation::Event);
        return Outcome::Return(hit.result);
    }
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let last_error_probe = prepare_last_error_probe(env);
    Outcome::call(
        trampoline,
        [
            section_ptr,
            key_ptr,
            default_ptr,
            out_buf,
            out_size,
            filename_ptr,
        ],
        move |env, resume| match resume {
            Resume::Returned(ret) => {
                let (cacheable, last_error) = finish_last_error_probe(env, last_error_probe);
                if cacheable && current_revision() == rev {
                    let units = (ret as usize).saturating_add(1).min(out_size as usize);
                    let byte_len = units * unit;
                    let mut data = vec![0u8; byte_len];
                    if env.cpu.read(out_buf, &mut data).is_ok() {
                        env.ext.get_or_default::<ProfileCache>().insert(
                            rev,
                            cache_key,
                            CacheEntry {
                                result: ret,
                                data,
                                last_error,
                            },
                        );
                    }
                }
                Outcome::Return(ret)
            }
            _ => {
                restore_last_error_probe(env, last_error_probe);
                Outcome::Return(0)
            }
        },
    )
}

fn get_private_profile_int_a(env: &mut Env<'_>) -> Outcome {
    get_private_profile_int(env, QueryKind::IntA)
}

fn get_private_profile_int_w(env: &mut Env<'_>) -> Outcome {
    get_private_profile_int(env, QueryKind::IntW)
}

fn get_private_profile_string_a(env: &mut Env<'_>) -> Outcome {
    get_private_profile_string(env, QueryKind::StringA)
}

fn get_private_profile_string_w(env: &mut Env<'_>) -> Outcome {
    get_private_profile_string(env, QueryKind::StringW)
}

fn wrap_write(env: &mut Env<'_>, argc: usize) -> Outcome {
    bump_write_revision();
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let args: Vec<u32> = (0..argc).map(|i| env.arg(i as u32)).collect();
    Outcome::call(trampoline, args, move |_, resume| {
        bump_write_revision();
        match resume {
            Resume::Returned(ret) => Outcome::Return(ret),
            _ => Outcome::Return(0),
        }
    })
}

fn write_profile_2(env: &mut Env<'_>) -> Outcome {
    wrap_write(env, 2)
}

fn write_profile_3(env: &mut Env<'_>) -> Outcome {
    wrap_write(env, 3)
}

fn write_profile_4(env: &mut Env<'_>) -> Outcome {
    wrap_write(env, 4)
}

fn write_profile_5(env: &mut Env<'_>) -> Outcome {
    wrap_write(env, 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_path_detection_handles_ansi_and_utf16() {
        assert!(is_absolute_path(b"C:\\app\\config.ini", false));
        assert!(is_absolute_path(b"c:/app/config.ini", false));
        assert!(is_absolute_path(b"\\\\server\\share\\a.ini", false));
        assert!(!is_absolute_path(b"config.ini", false));
        assert!(!is_absolute_path(b".\\config.ini", false));

        let to_utf16 = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        assert!(is_absolute_path(&to_utf16("C:\\config.ini"), true));
        assert!(is_absolute_path(&to_utf16("\\\\?\\C:\\a.ini"), true));
        assert!(!is_absolute_path(&to_utf16("config.ini"), true));
        assert!(!is_absolute_path(&to_utf16(".\\config.ini"), true));
    }

    #[test]
    fn cache_invalidates_on_write_revision_bump() {
        let mut cache = ProfileCache::default();
        let key = CacheKey {
            kind: QueryKind::IntA,
            cwd: Vec::new(),
            filename: Some(b"C:\\config.ini".to_vec()),
            section: b"Video".to_vec(),
            key: b"VSync".to_vec(),
            default_int: 1,
            default_str: None,
            out_size: 0,
        };
        let rev0 = current_revision();
        cache.insert(
            rev0,
            key.clone(),
            CacheEntry {
                result: 1,
                data: Vec::new(),
                last_error: None,
            },
        );
        assert_eq!(cache.get(rev0, &key).map(|e| e.result), Some(1));

        bump_write_revision();
        let rev1 = current_revision();
        assert_ne!(rev0, rev1);
        assert!(cache.get(rev1, &key).is_none());
    }

    #[test]
    fn cache_separates_relative_paths_by_cwd() {
        let mut cache = ProfileCache::default();
        let rev = current_revision();
        let key_a = CacheKey {
            kind: QueryKind::IntA,
            cwd: b"C\0:\0\\\0a\0".to_vec(),
            filename: Some(b".\\cfg.ini".to_vec()),
            section: b"S".to_vec(),
            key: b"K".to_vec(),
            default_int: 0,
            default_str: None,
            out_size: 0,
        };
        let key_b = CacheKey {
            cwd: b"C\0:\0\\\0b\0".to_vec(),
            ..key_a.clone()
        };
        cache.insert(
            rev,
            key_a.clone(),
            CacheEntry {
                result: 42,
                data: Vec::new(),
                last_error: None,
            },
        );
        assert_eq!(cache.get(rev, &key_a).map(|e| e.result), Some(42));
        assert!(cache.get(rev, &key_b).is_none());
    }

    #[test]
    fn cache_rejects_transient_open_errors_and_uses_distinct_sentinels() {
        assert!(is_cacheable_error(None));
        assert!(is_cacheable_error(Some(ERROR_SUCCESS)));
        assert!(is_cacheable_error(Some(ERROR_FILE_NOT_FOUND)));
        assert!(is_cacheable_error(Some(ERROR_PATH_NOT_FOUND)));

        // Transient / permission failures must not be cached.
        assert!(!is_cacheable_error(Some(5))); // ERROR_ACCESS_DENIED
        assert!(!is_cacheable_error(Some(32))); // ERROR_SHARING_VIOLATION
        assert!(!is_cacheable_error(Some(33))); // ERROR_LOCK_VIOLATION

        // Sentinel must never collide with the caller's pre-existing LastError.
        assert_ne!(pick_sentinel(0), 0);
        assert_ne!(pick_sentinel(ERROR_FILE_NOT_FOUND), ERROR_FILE_NOT_FOUND);
        assert_ne!(pick_sentinel(LAST_ERROR_SENTINEL_A), LAST_ERROR_SENTINEL_A);
        assert_ne!(pick_sentinel(LAST_ERROR_SENTINEL_B), LAST_ERROR_SENTINEL_B);
    }
}
