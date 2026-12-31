//! Best-effort import hints. Only read headers, descriptors and DLL names.
//! The ordinary loader still decides which image supplies each import.
use adv_pe::{Pe, dir};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;

pub(super) fn imports(path: &Path) -> Vec<String> {
    let mut result = Vec::new();
    let Ok(file) = File::open(path) else {
        return result;
    };
    let mut header = Vec::new();
    if (&file).take(65536).read_to_end(&mut header).is_err() {
        return result;
    }
    let Ok(pe) = Pe::parse_headers(&header) else {
        return result;
    };
    let offset = |rva: u32| {
        pe.sections.iter().find_map(|s| {
            let delta = rva.checked_sub(s.virtual_address)?;
            (delta < s.raw_size).then_some(u64::from(s.raw_offset) + u64::from(delta))
        })
    };
    for (kind, stride, field) in [(dir::IMPORT, 20, 12), (dir::DELAY_IMPORT, 32, 4)] {
        let table = pe.dir(kind);
        if !table.is_present() {
            continue;
        }
        let Some(start) = offset(table.rva) else {
            continue;
        };
        for idx in 0..512 {
            let mut record = [0; 32];
            if file
                .read_exact_at(&mut record[..stride], start + (idx * stride) as u64)
                .is_err()
            {
                break;
            }
            let mut name = u32::from_le_bytes(record[field..field + 4].try_into().unwrap());
            if name == 0 {
                break;
            }
            if kind == dir::DELAY_IMPORT && record[0] & 1 == 0 {
                let Some(rva) = name.checked_sub(pe.image_base) else {
                    continue;
                };
                name = rva;
            }
            let Some(at) = offset(name) else { continue };
            let mut buf = [0; 256];
            let Ok(len) = file.read_at(&mut buf, at) else {
                continue;
            };
            if let Some(end) = buf[..len].iter().position(|&b| b == 0)
                && let Ok(dll) = std::str::from_utf8(&buf[..end])
            {
                result.push(dll.to_ascii_lowercase());
            }
        }
    }
    result
}

// spec: HOST-SES-15
#[test]
fn imports_are_hints_for_normal_and_delayed_dlls() {
    use adv_pe::{Import, ImportModule, ImportName, write::DllWriter};
    let path = std::env::temp_dir().join(format!("wine-imports-{}.dll", std::process::id()));
    let mut writer = DllWriter::new("example.dll", 0x400000);
    writer
        .imports(&[ImportModule {
            dll: "First.DLL".into(),
            imports: vec![Import {
                name: ImportName::Ordinal(1),
                iat_rva: 0,
            }],
        }])
        .unwrap();
    let mut delayed = vec![0u8; 64];
    let start = writer.next_rva();
    delayed[0] = 1;
    delayed[4..8].copy_from_slice(&(start + 64).to_le_bytes());
    delayed.extend_from_slice(b"Second.DLL\0");
    writer
        .section(".delay", delayed, 128, adv_pe::scn::MEM_READ)
        .unwrap();
    let mut bytes = writer.finish().unwrap();
    let header = Pe::parse_headers(&bytes).unwrap();
    let dir = header.nt_headers as usize + 24 + 96 + dir::DELAY_IMPORT * 8;
    bytes[dir..dir + 4].copy_from_slice(&start.to_le_bytes());
    bytes[dir + 4..dir + 8].copy_from_slice(&64u32.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(imports(&path), ["first.dll", "second.dll"]);
    std::fs::write(&path, &bytes[..64]).unwrap();
    assert!(imports(&path).is_empty());
    std::fs::remove_file(path).unwrap();
}
