//! Best-effort import hints. Only read headers, descriptors and DLL names.
//! The ordinary loader still decides which image supplies each import.
use adv_pe::{Pe, Pe64Headers, dir};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Whether the program is a 64-bit one, and the DLLs it names.
pub(super) fn imports(path: &Path) -> (bool, Vec<String>) {
    let (mut wide, mut result) = (false, Vec::new());
    let Ok(file) = File::open(path) else {
        return (wide, result);
    };
    let mut header = Vec::new();
    if (&file).take(65536).read_to_end(&mut header).is_err() {
        return (wide, result);
    }
    let (sections, base, dirs);
    if let Ok(pe) = Pe::parse_headers(&header) {
        dirs = [dir::IMPORT, dir::DELAY_IMPORT].map(|kind| pe.dir(kind));
        (sections, base) = (pe.sections, pe.image_base);
    } else if let Ok(pe) = Pe64Headers::parse(&header) {
        wide = true;
        dirs = [dir::IMPORT, dir::DELAY_IMPORT].map(|kind| pe.dirs[kind]);
        // Delayed imports of 64-bit programs never use addresses.
        (sections, base) = (pe.sections, 0);
    } else {
        return (wide, result);
    }
    let offset = |rva: u32| {
        sections.iter().find_map(|s| {
            let delta = rva.checked_sub(s.virtual_address)?;
            (delta < s.raw_size).then_some(u64::from(s.raw_offset) + u64::from(delta))
        })
    };
    for (table, delayed, stride, field) in [(dirs[0], false, 20, 12), (dirs[1], true, 32, 4)] {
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
            if delayed && record[0] & 1 == 0 {
                let Some(rva) = name.checked_sub(base) else {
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
    (wide, result)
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
    let names = ["first.dll", "second.dll"].map(str::to_owned).to_vec();
    assert_eq!(imports(&path), (false, names));
    std::fs::write(&path, &bytes[..64]).unwrap();
    assert_eq!(imports(&path), (false, Vec::new()));
    std::fs::remove_file(path).unwrap();
}
