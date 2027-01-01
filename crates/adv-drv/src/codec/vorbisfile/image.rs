//! What admission reads from a program and its libraries, in either PE width.
use std::collections::BTreeMap;

use adv_pe::{Export, ExportTarget, ImportName, Pe, Pe64Image, PeError, dir};

use super::EXPORTS;

/// A module and what is imported from it.
pub(super) type Imports = Vec<(String, Vec<ImportName>)>;

/// The names that `ordinals` of a provider's export table bind.
pub(super) type Layout = BTreeMap<u16, &'static str>;

/// The static and delay imports of the image `bytes`.
pub(super) fn imports(bytes: &[u8], wide: bool) -> Result<Imports, String> {
    let headers = |e| format!("PE headers/image unavailable: {e}");
    let normal = |e| format!("imports unavailable: {e}");
    let delayed = |e| format!("delay imports unavailable: {e}");
    let names = |imports: Vec<adv_pe::Import>| imports.into_iter().map(|i| i.name).collect();
    if wide {
        let pe = Pe64Image::parse(bytes).map_err(headers)?;
        let mut modules: Imports = pe
            .imports()
            .map_err(normal)?
            .into_iter()
            .map(|m| (m.dll, names(m.imports)))
            .collect();
        modules.extend(delay_imports64(&pe).map_err(delayed)?);
        return Ok(modules);
    }
    let pe = Pe::parse(bytes).map_err(headers)?;
    let static_imports = pe.imports().map_err(normal)?;
    let delay_imports = pe.delay_imports().map_err(delayed)?;
    Ok(static_imports
        .into_iter()
        .map(|m| (m.dll, names(m.imports)))
        .chain(delay_imports.into_iter().map(|m| (m.dll, names(m.imports))))
        .collect())
}

pub(super) fn exports(bytes: &[u8], wide: bool) -> Result<Vec<Export>, PeError> {
    if wide {
        Pe64Image::parse(bytes)?.exports()
    } else {
        Pe::parse(bytes)?.exports()
    }
}

/// The exports that the host replaces. Old i386 builds share one ordinal
/// table, which programs import by ordinal. The linker numbers AMD64 builds.
pub(super) fn layout(bytes: &[u8], wide: bool) -> Result<Layout, String> {
    let exports = exports(bytes, wide).map_err(|e| format!("invalid codec PE: {e}"))?;
    let find = |export: &Export| {
        let name = export.name.as_deref()?;
        let known = EXPORTS.iter().find(|known| known.0 == name)?;
        matches!(export.target, ExportTarget::Rva(_)).then_some((export.ordinal, known.0))
    };
    let found: Layout = exports.iter().filter_map(find).collect();
    if wide {
        for name in ["ov_clear", "ov_open_callbacks"] {
            if !found.values().any(|&found| found == name) {
                return Err(format!("{name} is not an exported function"));
            }
        }
        return Ok(found);
    }
    for &(name, _, ordinal) in EXPORTS {
        if found.get(&ordinal) != Some(&name) {
            let actual = exports.iter().find(|export| export.ordinal == ordinal);
            return Err(format!(
                "ordinal #{ordinal} expected {name}, actual {}",
                actual
                    .and_then(|e| e.name.as_deref())
                    .unwrap_or("<missing/unnamed>")
            ));
        }
    }
    Ok(found)
}

/// The export address table slot of each ordinal of `layout`, as an RVA.
pub(super) fn slots64(bytes: &[u8], layout: &Layout) -> Result<Vec<(&'static str, u32)>, PeError> {
    let pe = Pe64Image::parse(bytes)?;
    let mut directory = [0; 40];
    pe.read(pe.headers().dirs[dir::EXPORT].rva, &mut directory)?;
    let word = |at: usize| u32::from_le_bytes(directory[at..at + 4].try_into().unwrap());
    let (first, table) = (word(16), word(28));
    Ok(layout
        .iter()
        .map(|(&ordinal, &name)| (name, table + (u32::from(ordinal) - first) * 4))
        .collect())
}

/// Delay imports of a PE32+ image. Every field of its descriptors is an RVA.
fn delay_imports64(pe: &Pe64Image<'_>) -> Result<Imports, PeError> {
    let directory = pe.headers().dirs[dir::DELAY_IMPORT];
    let mut modules = Imports::new();
    if !directory.is_present() {
        return Ok(modules);
    }
    let malformed = |what: &str| PeError::Malformed(format!("PE32+ delay import {what}"));
    let next = |at: u32, step: u32| at.checked_add(step).ok_or_else(|| malformed("overflows"));
    let string = |mut at: u32| {
        let mut text = Vec::new();
        loop {
            let mut byte = [0];
            pe.read(at, &mut byte)?;
            if byte[0] == 0 {
                return Ok(String::from_utf8_lossy(&text).into_owned());
            }
            if text.len() == 4096 {
                return Err(malformed("name is not terminated"));
            }
            text.push(byte[0]);
            at = next(at, 1)?;
        }
    };
    let mut descriptor = directory.rva;
    for _ in 0..1024 {
        let mut fields = [0; 32];
        pe.read(descriptor, &mut fields)?;
        let word = |at: usize| u32::from_le_bytes(fields[at..at + 4].try_into().unwrap());
        let (attributes, name, mut thunk) = (word(0), word(4), word(16));
        if name == 0 {
            return Ok(modules);
        }
        if attributes != 1 {
            return Err(malformed(&format!("attributes {attributes:#x}")));
        }
        let mut symbols = Vec::new();
        loop {
            let mut value = [0; 8];
            pe.read(thunk, &mut value)?;
            let value = u64::from_le_bytes(value);
            if value == 0 {
                break;
            }
            if symbols.len() == usize::from(u16::MAX) {
                return Err(malformed("table is not terminated"));
            }
            symbols.push(if value >> 63 != 0 {
                ImportName::Ordinal(value as u16)
            } else {
                let at = u32::try_from(value).map_err(|_| malformed("name is not an RVA"))?;
                let mut hint = [0; 2];
                pe.read(at, &mut hint)?;
                ImportName::Name {
                    hint: u16::from_le_bytes(hint),
                    name: string(next(at, 2)?)?,
                }
            });
            thunk = next(thunk, 8)?;
        }
        modules.push((string(name)?, symbols));
        descriptor = next(descriptor, 32)?;
    }
    Err(malformed("directory lacks a terminator"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_pe::{Import, ImportModule, scn, write64::DllWriter64};

    const DATA: u32 = scn::MEM_READ | scn::CNT_CODE;

    /// A PE32+ library whose first section holds `text`, with `exports` of it.
    fn library(text: Vec<u8>, exports: &[(&str, u16)]) -> DllWriter64 {
        let mut writer = DllWriter64::new("vorbisfile.dll", 0x1_8000_0000);
        let size = text.len() as u32;
        let code = writer.section(".text", text, size, DATA).unwrap();
        let exports: Vec<_> = exports
            .iter()
            .map(|&(name, ordinal)| Export {
                name: Some(name.into()),
                ordinal,
                target: ExportTarget::Rva(code),
            })
            .collect();
        writer.exports(&exports).unwrap();
        writer
    }

    // spec: CODEC-MODULE-1
    #[test]
    fn an_amd64_library_binds_by_name_at_whatever_ordinals_it_has() {
        let exports = [
            ("ov_clear", 9),
            ("ov_open_callbacks", 4),
            ("ov_crosslap", 5),
        ];
        let bytes = library(vec![0xc3], &exports).finish().unwrap();
        let layout = layout(&bytes, true).unwrap();
        assert_eq!(
            layout,
            Layout::from([(4, "ov_open_callbacks"), (9, "ov_clear")])
        );
        let slots = slots64(&bytes, &layout).unwrap();
        assert_eq!(slots[1].1 - slots[0].1, 5 * 4);
        let pe = Pe64Image::parse(&bytes).unwrap();
        for (_, slot) in slots {
            let mut target = [0; 4];
            pe.read(slot, &mut target).unwrap();
            assert_eq!(u32::from_le_bytes(target), 0x1000);
        }
        let bytes = library(vec![0xc3], &exports[..1]).finish().unwrap();
        assert!(super::layout(&bytes, true).is_err());
        assert!(super::layout(&bytes, false).is_err());
    }

    // spec: CODEC-MODULE-1
    #[test]
    fn amd64_static_and_delay_imports_are_both_inspected() {
        // One descriptor for "a.dll" with a name and an ordinal, at RVA 0x1000.
        let mut text = vec![0; 256];
        let put = |text: &mut [u8], at: usize, bytes: &[u8]| {
            text[at..at + bytes.len()].copy_from_slice(bytes);
        };
        for (at, value) in [(0, 1u32), (4, 0x1080), (16, 0x1060)] {
            put(&mut text, at, &value.to_le_bytes());
        }
        put(&mut text, 0x60, &0x1090u64.to_le_bytes());
        put(&mut text, 0x68, &(1u64 << 63 | 7).to_le_bytes());
        put(&mut text, 0x80, b"a.dll\0");
        put(&mut text, 0x90, b"\x03\0delayed\0");
        let build = |text: Vec<u8>| {
            let mut writer = library(text, &[("ov_clear", 1)]);
            let name = ImportName::Name {
                hint: 0,
                name: "static".into(),
            };
            writer
                .imports(&[ImportModule {
                    dll: "b.dll".into(),
                    imports: vec![Import { name, iat_rva: 0 }],
                }])
                .unwrap();
            let mut bytes = writer.finish().unwrap();
            let headers = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
            let entry = headers + 24 + 112 + dir::DELAY_IMPORT * 8;
            put(&mut bytes, entry, &0x1000u32.to_le_bytes());
            put(&mut bytes, entry + 4, &64u32.to_le_bytes());
            bytes
        };
        let found = imports(&build(text.clone()), true).unwrap();
        let listed: Vec<_> = found
            .iter()
            .flat_map(|(dll, names)| names.iter().map(move |name| format!("{dll}!{name}")))
            .collect();
        assert_eq!(listed, ["b.dll!static", "a.dll!delayed", "a.dll!#7"]);
        // Fields that are no RVAs cannot be inspected.
        text[0] = 0;
        let error = imports(&build(text), true).unwrap_err();
        assert!(error.starts_with("delay imports unavailable"), "{error}");
    }
}
