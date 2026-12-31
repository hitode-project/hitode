//! Static hints for the shared x86 runtime. A missing import is not proof that
//! an application avoids loading a particular graphics API at runtime.

use super::protocol::Readiness;
use crate::library;
use adv_pe::Pe;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

const MAX_IMAGE: u64 = 32 * 1024 * 1024;
const HEADER_BYTES: u64 = 64 * 1024;

/// The program tag tracks executable identity, times and the selected code page.
/// Recheck adjacent files independently so installing a disc or a registry
/// file never needs an executable change.
#[derive(Default)]
pub(super) struct Checks(Mutex<HashMap<String, Readiness>>);

impl Checks {
    pub(super) fn assess(
        &self,
        path: &Path,
        file: &File,
        program_tag: &str,
        codepage: u32,
    ) -> Readiness {
        let cached = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(program_tag)
            .cloned();
        let mut result = cached.unwrap_or_else(|| {
            let result = program(path, file, codepage);
            let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 1024 {
                cache.clear();
            }
            cache.insert(program_tag.to_owned(), result.clone());
            result
        });
        if let Some(folder) = path.parent()
            && let Ok(files) = fs::read_dir(folder)
        {
            for item in files.flatten() {
                let path = item.path();
                let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                    continue;
                };
                let disc = matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "cue" | "iso" | "mds" | "ccd"
                );
                let registry = ext.eq_ignore_ascii_case("reg");
                if (disc || registry)
                    && item
                        .metadata()
                        .is_ok_and(|m| m.is_file() && !crate::saves::windows::reparse(&m))
                {
                    result.disc |= disc;
                    result.registry |= registry;
                }
                if result.disc && result.registry {
                    break;
                }
            }
        }
        result
    }
}

fn program(path: &Path, mut file: &File, codepage: u32) -> Readiness {
    let mut result = Readiness {
        machine: library::machine(path).to_owned(),
        codepage,
        ..Readiness::default()
    };
    if result.machine != "x86" {
        return result;
    }
    let mut bytes = Vec::new();
    if (&mut file)
        .take(HEADER_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        result.machine = "other".into();
        return result;
    }
    let Ok(header) = Pe::parse_headers(&bytes) else {
        result.machine = "other".into();
        return result;
    };
    if header.is_dll() {
        result.machine = "other".into();
        return result;
    }
    let end = header
        .sections
        .iter()
        .map(|s| u64::from(s.raw_offset) + u64::from(s.raw_size))
        .max()
        .unwrap_or_default();
    let full_image = end <= MAX_IMAGE
        && u64::from(header.size_of_image) <= MAX_IMAGE
        && file
            .take(end.saturating_sub(bytes.len() as u64))
            .read_to_end(&mut bytes)
            .is_ok()
        && (bytes.len() as u64) >= end;
    if result.codepage == 0 {
        result.codepage = adv_codepage::detect(
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref(),
            &bytes,
        );
    }
    // OpenGL detection is advisory only. Large, packed or patched x86 images
    // whose import tables cannot be parsed statically remain valid x86 programs.
    // Multi-backend engines (such as Unity or SDL) often link OpenGL32.dll for
    // an optional fallback while loading Direct3D dynamically at runtime.
    if full_image {
        let imports = Pe::parse(&bytes).map(|pe| {
            let gl = |name: &str| {
                name.rsplit(['/', '\\'])
                    .next()
                    .is_some_and(|dll| dll.eq_ignore_ascii_case("opengl32.dll"))
            };
            let direct = pe
                .imports()
                .map(|list| list.iter().any(|m| gl(&m.dll)))
                .unwrap_or(false);
            let delayed = pe
                .delay_imports()
                .map(|list| list.iter().any(|m| gl(&m.dll)))
                .unwrap_or(false);
            (direct || delayed) && !has_direct3d_backend(&pe, &bytes)
        });
        if let Ok(gl) = imports {
            result.opengl = gl;
        }
    }
    result
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn contains_utf16le_ci(haystack: &[u8], needle: &[u8]) -> bool {
    let len = needle.len() * 2;
    haystack.windows(len).any(|window| {
        needle
            .iter()
            .enumerate()
            .all(|(i, &b)| window[i * 2 + 1] == 0 && window[i * 2].eq_ignore_ascii_case(&b))
    })
}

fn has_direct3d_backend(pe: &Pe, bytes: &[u8]) -> bool {
    const D3D_DLLS: &[&[u8]] = &[
        b"d3d9.dll",
        b"d3d8.dll",
        b"d3d11.dll",
        b"ddraw.dll",
        b"dxgi.dll",
    ];
    let is_d3d = |name: &str| {
        name.rsplit(['/', '\\']).next().is_some_and(|dll| {
            D3D_DLLS
                .iter()
                .any(|target| dll.as_bytes().eq_ignore_ascii_case(target))
        })
    };
    let imported = pe
        .imports()
        .map(|list| list.iter().any(|m| is_d3d(&m.dll)))
        .unwrap_or(false)
        || pe
            .delay_imports()
            .map(|list| list.iter().any(|m| is_d3d(&m.dll)))
            .unwrap_or(false);
    imported
        || D3D_DLLS
            .iter()
            .any(|dll| contains_ascii_ci(bytes, dll) || contains_utf16le_ci(bytes, dll))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // Synthetic PE headers with an optional ordinary or delayed OpenGL import.
    pub(in crate::sharing) fn image(import: Option<bool>) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x400];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c] = 0x80;
        bytes[0x80..0x82].copy_from_slice(b"PE");
        bytes[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        bytes[0x94] = 0xe0;
        bytes[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
        bytes[0x98 + 56..0x98 + 60].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes[0x98 + 60..0x98 + 64].copy_from_slice(&0x400u32.to_le_bytes());
        bytes[0x98 + 92] = 16;
        if let Some(delay) = import {
            let dir = 0x98 + 96 + 8 * if delay { 13 } else { 1 };
            bytes[dir..dir + 4].copy_from_slice(&0x200u32.to_le_bytes());
            bytes[dir + 4] = 64;
            let name = if delay {
                bytes[0x200] = 1;
                bytes[0x210..0x214].copy_from_slice(&0x380u32.to_le_bytes());
                0x204
            } else {
                0x20c
            };
            bytes[name..name + 4].copy_from_slice(&0x300u32.to_le_bytes());
            bytes[0x300..0x30c].copy_from_slice(b"OpenGL32.dll");
            if !delay {
                bytes[0x210..0x214].copy_from_slice(&0x380u32.to_le_bytes());
            }
        }
        bytes
    }

    // spec: HOST-NET-14
    #[test]
    fn imports_sidecars_and_selected_codepage_are_independent() {
        let dir = std::env::temp_dir().join(crate::save_sets::new_random_id("readiness"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample_chs.exe");
        let checks = Checks::default();
        let inspect =
            |id: &str, codepage| checks.assess(&path, &File::open(&path).unwrap(), id, codepage);
        fs::write(&path, image(None)).unwrap();
        let x86 = inspect("first", 0);
        assert_eq!(x86.machine, "x86");
        assert_eq!(x86.codepage, 936);
        assert!(!x86.opengl && !x86.disc && !x86.registry);
        fs::write(dir.join("audio.CUE"), b"").unwrap();
        fs::write(dir.join("setup.Reg"), b"").unwrap();
        let with_files = inspect("first", 0);
        assert!(with_files.disc && with_files.registry);
        for delay in [false, true] {
            fs::write(&path, image(Some(delay))).unwrap();
            let assessed = inspect(if delay { "delayed" } else { "normal" }, 950);
            assert!(assessed.opengl);
            assert_eq!(assessed.codepage, 950);
        }
        // Multi-backend engines that link OpenGL32.dll as a fallback while
        // loading Direct3D dynamically must not trigger the OpenGL warning.
        let mut unity_like = image(Some(false));
        unity_like[0x340..0x348].copy_from_slice(b"D3D9.DLL");
        fs::write(&path, &unity_like).unwrap();
        assert!(!inspect("d3d9-ascii", 932).opengl);
        let mut wide_d3d = image(Some(false));
        for (i, b) in b"d3d11.dll".iter().enumerate() {
            wide_d3d[0x340 + i * 2] = *b;
            wide_d3d[0x340 + i * 2 + 1] = 0;
        }
        fs::write(&path, &wide_d3d).unwrap();
        assert!(!inspect("d3d11-wide", 932).opengl);
        let mut image_64 = image(None);
        image_64[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        fs::write(&path, image_64).unwrap();
        assert_eq!(inspect("64", 932).machine, "x64");

        // Large x86 images (> 32 MiB) and x86 images with unparseable import
        // directories remain supported x86 programs.
        let mut large = image(None);
        large[0x98 + 56..0x98 + 60].copy_from_slice(&(64u32 * 1024 * 1024).to_le_bytes());
        fs::write(&path, large).unwrap();
        let large_res = inspect("large", 0);
        assert_eq!(large_res.machine, "x86");
        assert_eq!(large_res.codepage, 936);
        assert!(large_res.supported());

        let mut bad_imports = image(Some(false));
        let import_dir = 0x98 + 96 + 8;
        bad_imports[import_dir..import_dir + 4].copy_from_slice(&0x7fff_0000u32.to_le_bytes());
        fs::write(&path, bad_imports).unwrap();
        let bad_res = inspect("bad-imports", 932);
        assert_eq!(bad_res.machine, "x86");
        assert!(!bad_res.opengl);
        assert!(bad_res.supported());

        let mut dll = image(None);
        dll[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
        fs::write(&path, dll).unwrap();
        assert_eq!(inspect("dll", 932).machine, "other");

        fs::write(&path, b"bad").unwrap();
        assert_eq!(inspect("invalid", 932).machine, "other");
        fs::remove_dir_all(dir).unwrap();
    }
}
