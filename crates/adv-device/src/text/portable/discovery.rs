//! System discovery only needs name, OS/2 and post tables for fontdb metadata.
//! Keep original file sources and collection indices for full glyph loading.
use super::MAX_SYSTEM_FONT_BYTES;
#[cfg(any(target_os = "macos", target_os = "ios", test))]
use super::{Database, Source};
#[cfg(target_os = "ios")]
use objc2_core_foundation::{CFArray, CFRetained, CFString, CFURL};
#[cfg(target_os = "ios")]
use objc2_core_text::{
    CTFontCollection, CTFontDescriptor, kCTFontFamilyNameAttribute, kCTFontURLAttribute,
};
use std::collections::BTreeMap;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use std::collections::BTreeSet;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::sync::Arc;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

fn read(file: &mut File, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    if length > MAX_SYSTEM_FONT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; length];
    file.read_exact(&mut data)?;
    Ok(data)
}
fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}
fn metadata(file: &mut File, offset: u64, charmap: bool) -> io::Result<Vec<u8>> {
    let header = read(file, offset, 12)?;
    if &header[..4] == b"ttcf" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let count = u16::from_be_bytes([header[4], header[5]]) as usize;
    let directory = read(file, offset + 12, count * 16)?;
    let tables: Vec<_> = directory
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|entry| {
            matches!(&entry[..4], b"name" | b"OS/2" | b"post") || charmap && &entry[..4] == b"cmap"
        })
        .collect();
    if tables.len() > 4 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let count = tables.len() as u16;
    let power: u16 = if count == 0 { 0 } else { 1 << count.ilog2() };
    let mut data = header;
    data[4..6].copy_from_slice(&count.to_be_bytes());
    data[6..8].copy_from_slice(&(power * 16).to_be_bytes());
    data[8..10].copy_from_slice(&(if power == 0 { 0 } else { power.ilog2() as u16 }).to_be_bytes());
    data[10..12].copy_from_slice(&(count * 16 - power * 16).to_be_bytes());
    data.resize(12 + tables.len() * 16, 0);
    for (index, table) in tables.into_iter().enumerate() {
        let length = u32_at(table, 12) as usize;
        if data.len() + length > MAX_SYSTEM_FONT_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let start = data.len() as u32;
        let content = read(file, u64::from(u32_at(table, 8)), length)?;
        let entry = &mut data[12 + index * 16..12 + (index + 1) * 16];
        entry.copy_from_slice(table);
        entry[8..12].copy_from_slice(&start.to_be_bytes());
        data.extend_from_slice(&content);
        data.resize(data.len().next_multiple_of(4), 0);
    }
    Ok(data)
}
/// The naming tables of one face, with its character map when `charmap` is
/// set, and whether it has TrueType outlines.
pub(super) fn face_metadata(path: &Path, index: u32, charmap: bool) -> io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let header = read(&mut file, 0, 12)?;
    let offset = if &header[..4] == b"ttcf" {
        if index >= u32_at(&header, 8) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        u64::from(u32_at(&read(&mut file, 12 + u64::from(index) * 4, 4)?, 0))
    } else {
        0
    };
    let header = read(&mut file, offset, 12)?;
    let count = u16::from_be_bytes([header[4], header[5]]) as usize;
    let directory = read(&mut file, offset + 12, count * 16)?;
    let truetype = directory
        .as_chunks::<16>()
        .0
        .iter()
        .any(|entry| &entry[..4] == b"glyf");
    Ok((metadata(&mut file, offset, charmap)?, truetype))
}
/// Minimal single-table sfnt buffers containing only `cmap` for every face in
/// `path`, deduplicated across TTC faces that share the same table offset.
pub(super) fn file_cmaps(path: &Path) -> io::Result<Vec<Option<Arc<[u8]>>>> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() > MAX_SYSTEM_FONT_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system font exceeds data limit",
        ));
    }
    let header = read(&mut file, 0, 12)?;
    let offsets = if &header[..4] == b"ttcf" {
        let count = u32_at(&header, 8) as usize;
        read(
            &mut file,
            12,
            count.checked_mul(4).ok_or(io::ErrorKind::InvalidData)?,
        )?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32_at(bytes, 0))
        .collect()
    } else {
        vec![0]
    };
    let mut unique: BTreeMap<(u32, u32), Arc<[u8]>> = BTreeMap::new();
    let mut result = Vec::with_capacity(offsets.len());
    for offset in offsets {
        let sfnt = read(&mut file, u64::from(offset), 12)?;
        if !matches!(&sfnt[..4], [0, 1, 0, 0] | b"OTTO" | b"true" | b"typ1") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let count = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let directory = read(&mut file, u64::from(offset) + 12, count * 16)?;
        let Some(entry) = directory
            .as_chunks::<16>()
            .0
            .iter()
            .find(|entry| &entry[..4] == b"cmap")
        else {
            result.push(None);
            continue;
        };
        let table_offset = u32_at(entry, 8);
        let table_length = u32_at(entry, 12);
        if let Some(cached) = unique.get(&(table_offset, table_length)) {
            result.push(Some(Arc::clone(cached)));
            continue;
        }
        let content = read(&mut file, u64::from(table_offset), table_length as usize)?;
        let padded = content.len().next_multiple_of(4);
        let mut data = Vec::with_capacity(28 + padded);
        data.extend_from_slice(&sfnt[..4]);
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&16u16.to_be_bytes());
        data.extend_from_slice(&0u16.to_be_bytes());
        data.extend_from_slice(&0u16.to_be_bytes());
        let mut record = *entry;
        record[8..12].copy_from_slice(&28u32.to_be_bytes());
        data.extend_from_slice(&record);
        data.extend_from_slice(&content);
        data.resize(28 + padded, 0);
        let arc: Arc<[u8]> = Arc::from(data);
        unique.insert((table_offset, table_length), Arc::clone(&arc));
        result.push(Some(arc));
    }
    Ok(result)
}
#[cfg(any(target_os = "macos", test))]
fn load_file(db: &mut Database, path: &Path) -> io::Result<()> {
    load_file_with_limit(db, path, None)
}
#[cfg(any(target_os = "macos", target_os = "ios", test))]
fn load_file_with_limit(db: &mut Database, path: &Path, limit: Option<u64>) -> io::Result<()> {
    let mut file = File::open(path)?;
    if let Some(limit) = limit
        && file.metadata()?.len() > limit
    {
        return Ok(());
    }
    let header = read(&mut file, 0, 12)?;
    let offsets = if &header[..4] == b"ttcf" {
        let count = u32_at(&header, 8) as usize;
        read(
            &mut file,
            12,
            count.checked_mul(4).ok_or(io::ErrorKind::InvalidData)?,
        )?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32_at(bytes, 0))
        .collect()
    } else {
        vec![0]
    };
    for (index, offset) in offsets.into_iter().enumerate() {
        let Ok(data) = metadata(&mut file, u64::from(offset), false) else {
            continue;
        };
        let mut probe = Database::new();
        probe.load_font_source(Source::Binary(Arc::new(data)));
        for mut face in probe.faces().cloned() {
            face.source = Source::File(path.to_owned());
            face.index = index as u32;
            db.push_face_info(face);
        }
    }
    Ok(())
}
#[cfg(target_os = "macos")]
fn load_directory(db: &mut Database, directory: &Path, seen: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = if kind.is_symlink() {
            let Ok(path) = entry.path().canonicalize() else {
                continue;
            };
            path
        } else {
            entry.path()
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        if path.is_dir() {
            load_directory(db, &path, seen);
        } else if matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("ttf" | "ttc" | "otf" | "otc" | "TTF" | "TTC" | "OTF" | "OTC")
        ) {
            let _ = load_file(db, &path);
        }
    }
}
#[cfg(target_os = "macos")]
pub(super) fn load_system_fonts(db: &mut Database) {
    // Match fontdb's macOS directories and discovery order.
    let mut seen = BTreeSet::new();
    for directory in ["/Library/Fonts", "/System/Library/Fonts"] {
        load_directory(db, Path::new(directory), &mut seen);
    }
    if let Ok(entries) = std::fs::read_dir("/System/Library/AssetsV2") {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("com_apple_MobileAsset_Font")
            {
                load_directory(db, &entry.path(), &mut seen);
            }
        }
    }
    load_directory(db, Path::new("/Network/Library/Fonts"), &mut seen);
    if let Some(home) = std::env::var_os("HOME") {
        load_directory(db, &PathBuf::from(home).join("Library/Fonts"), &mut seen);
    }
}
#[cfg(any(target_os = "ios", test))]
const IOS_CORE_FAMILIES: &[&str] = &[
    "PingFang SC",
    "PingFang TC",
    "PingFang HK",
    "PingFang MO",
    "苹方-简",
    "苹方-繁",
    "苹方-港",
    "苹方-澳",
    "蘋方-簡",
    "蘋方-繁",
    "Hiragino Sans GB",
    "Heiti SC",
    "Heiti TC",
    "Songti SC",
    "Songti TC",
    "STHeiti",
    "STSong",
    "STKaiti",
    "Kaiti SC",
    "Hiragino Sans",
    "Hiragino Kaku Gothic ProN",
    "Hiragino Mincho ProN",
    "Hiragino Maru Gothic ProN",
    "Apple SD Gothic Neo",
    "AppleMyungjo",
    "Arial",
    "Courier New",
    "Times New Roman",
    "Times",
    "Helvetica",
    "Helvetica Neue",
    "Menlo",
    "Georgia",
    "Trebuchet MS",
    "Verdana",
    "Impact",
    "Symbol",
];
#[cfg(any(target_os = "ios", test))]
fn wanted_ios_font(family: Option<&str>, path: &Path) -> bool {
    let system = path.to_string_lossy().contains("/System/Library/");
    !system
        || family.is_some_and(|name| {
            IOS_CORE_FAMILIES
                .iter()
                .any(|wanted| wanted.eq_ignore_ascii_case(name))
        })
}
#[cfg(target_os = "ios")]
pub(super) fn load_system_fonts(db: &mut Database) {
    // CoreText exposes system CJK collections outside /System/Library/Fonts
    // (such as FontServices' PingFangUI.ttc). Restrict system paths to the
    // families Windows games and fallbacks actually select, while keeping any
    // user-installed fonts outside /System/Library/.
    // SAFETY: kCTFontURLAttribute and kCTFontFamilyNameAttribute are static CoreText keys.
    let (url_key, family_key) = unsafe { (kCTFontURLAttribute, kCTFontFamilyNameAttribute) };
    // SAFETY: passing None builds the system-wide available font collection.
    let collection = unsafe { CTFontCollection::from_available_fonts(None) };
    // SAFETY: matching_font_descriptors queries the system collection created above.
    let Some(descriptors) = (unsafe { collection.matching_font_descriptors() }) else {
        db.load_system_fonts();
        return;
    };
    // SAFETY: matching_font_descriptors returns a CFArray of CTFontDescriptor objects.
    let descriptors =
        unsafe { CFRetained::cast_unchecked::<CFArray<CTFontDescriptor>>(descriptors) };
    let mut seen = BTreeSet::new();
    for descriptor in descriptors.iter() {
        // SAFETY: url_key is the static kCTFontURLAttribute key.
        let Some(url) = (unsafe { descriptor.attribute(url_key) })
            .and_then(|value| value.downcast::<CFURL>().ok())
        else {
            continue;
        };
        let Some(path) = url.to_file_path() else {
            continue;
        };
        if seen.contains(&path) {
            continue;
        }
        // SAFETY: family_key is the static kCTFontFamilyNameAttribute key.
        let family = unsafe { descriptor.attribute(family_key) }
            .and_then(|value| value.downcast::<CFString>().ok())
            .map(|name| name.to_string());
        if wanted_ios_font(family.as_deref(), &path) && seen.insert(path.clone()) {
            let _ = load_file_with_limit(db, &path, Some(MAX_SYSTEM_FONT_BYTES as u64));
        }
    }
    if db.faces().next().is_none() {
        db.load_system_fonts();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn compare(expected: &Database, actual: &Database) {
        assert_eq!(expected.faces().count(), actual.faces().count());
        for (a, b) in expected.faces().zip(actual.faces()) {
            assert_eq!(a.index, b.index);
            assert_eq!(a.families, b.families);
            assert_eq!(a.post_script_name, b.post_script_name);
            assert_eq!(
                (a.style, a.weight, a.stretch, a.monospaced),
                (b.style, b.weight, b.stretch, b.monospaced)
            );
            let (Source::File(a), Source::File(b)) = (&a.source, &b.source) else {
                panic!("original file source lost")
            };
            assert_eq!(a, b);
        }
    }
    // spec: DEV-FONT-1
    #[test]
    #[cfg_attr(target_os = "android", ignore = "reads host fixture files")]
    fn metadata_matches_full_font_and_collection_discovery() {
        for name in ["font-resource.ttf", "font-resource.ttc"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let mut expected = Database::new();
            expected.load_font_file(&path).unwrap();
            let mut actual = Database::new();
            load_file(&mut actual, &path).unwrap();
            compare(&expected, &actual);
            for info in actual.faces() {
                let (data, truetype) = face_metadata(&path, info.index, false).unwrap();
                assert!(truetype);
                let mut metadata = Database::new();
                metadata.load_font_data(data);
                assert_eq!(metadata.faces().next().unwrap().families, info.families);
            }
        }
    }
    // spec: DEV-FONT-1
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "compares metadata for all installed macOS fonts"]
    fn installed_metadata_matches_full_discovery() {
        let mut expected = Database::new();
        expected.load_system_fonts();
        let mut actual = Database::new();
        load_system_fonts(&mut actual);
        compare(&expected, &actual);
    }
    // spec: DEV-FONT-1 DEV-FONT-5
    #[test]
    fn ios_filter_keeps_core_system_and_non_system_fonts() {
        let pingfang = Path::new(
            "/System/Library/PrivateFrameworks/FontServices.framework/CorePrivate/PingFangUI.ttc",
        );
        assert!(wanted_ios_font(Some("PingFang SC"), pingfang));
        assert!(!wanted_ios_font(Some(".PingFang UI SC"), pingfang));
        assert!(!wanted_ios_font(
            Some("Devanagari Sangam MN"),
            Path::new("/System/Library/Fonts/AppFonts/DevanagariSangamMN.ttc")
        ));
        assert!(wanted_ios_font(
            Some("Custom User Font"),
            Path::new("/private/var/mobile/Library/Fonts/Custom.ttf")
        ));
        assert!(wanted_ios_font(
            None,
            Path::new("/private/var/mobile/Library/Fonts/Custom.ttf")
        ));
    }
    // spec: DEV-FONT-1 DEV-FONT-5
    #[test]
    #[cfg(target_os = "ios")]
    fn ios_coretext_discovery_finds_simplified_chinese_and_skips_private_faces() {
        let text = super::super::super::Text::default();
        let entries = text
            .enumerate(
                None,
                super::super::super::FontEnumeration::FamiliesEx(
                    super::super::super::Encoding::SimplifiedChinese,
                ),
            )
            .unwrap();
        assert!(
            entries.iter().any(|entry| entry.font.face == "PingFang SC"),
            "expected PingFang SC in SimplifiedChinese enumeration"
        );
        assert!(
            entries
                .iter()
                .all(|entry| !entry.font.face.starts_with('.')),
            "private dot-prefixed families must stay excluded"
        );
    }
}
