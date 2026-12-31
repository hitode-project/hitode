//! Portable save archive encoding/decoding (`.htsave.zip` and raw `.zip`) and
//! smart alignment for external wild/full-CG save imports (HOST-SAVE-7).
//!
//! Uses `miniz_oxide` and `sha2` directly with zero extra crate dependencies.

use crate::saves::{
    Anchor, LocationKind, SaveProfile, normalize_nfc, resolve_host_path, sanitize_rel_path,
    static_candidates,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const PACKAGE_MANIFEST_NAME: &str = "hitode-save.json";
pub const PACKAGE_VERSION: u32 = 1;

pub(crate) const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_ZIP_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_ZIP_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const LARGE_IMPORT_WARN_BYTES: u64 = 100 * 1024 * 1024;

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub fn decode_codepage(bytes: &[u8], codepage: u32) -> String {
    adv_shell::decode_codepage_text(bytes, codepage)
}

/// Match the Wine reader's BOM and UTF-8 precedence before falling back to
/// Windows' own legacy filename and REGEDIT4 codecs.
#[cfg(windows)]
pub fn decode_codepage(bytes: &[u8], codepage: u32) -> String {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    if let [0xff, 0xfe, rest @ ..] | [0xfe, 0xff, rest @ ..] = bytes {
        let decode = if bytes[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let units: Vec<_> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(decode)
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    if let Ok(len) = i32::try_from(bytes.len()) {
        let mut units = vec![0u16; bytes.len()];
        // SAFETY: both buffers are live for len input bytes and len output units.
        let written = unsafe {
            MultiByteToWideChar(codepage, 0, bytes.as_ptr(), len, units.as_mut_ptr(), len)
        };
        if written > 0 {
            return String::from_utf16_lossy(&units[..written as usize]);
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "android", target_os = "ios")))]
pub fn decode_codepage(bytes: &[u8], _codepage: u32) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Portable registry value stored inside manifests, revisions and archives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableRegValue {
    pub name: String,
    pub kind: u32,
    /// Base64-encoded raw registry value bytes.
    pub data_b64: String,
}

impl PortableRegValue {
    pub fn from_raw(name: String, kind: u32, data: &[u8]) -> Self {
        Self {
            name,
            kind,
            data_b64: base64::engine::general_purpose::STANDARD.encode(data),
        }
    }

    pub fn decode_data(&self) -> Result<Vec<u8>, String> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.data_b64)
            .map_err(|e| format!("invalid registry value base64: {e}"))
    }
}

/// Portable registry subtree keyed by relative subkey (`""` for the root).
pub type PortableRegTree = BTreeMap<String, Vec<PortableRegValue>>;

/// Hint for where a logical group normally lives on a host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupHint {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFile {
    /// Path relative to the group's base (for `Directory` groups, relative to
    /// the directory; for `File` groups, the filename itself).
    pub rel: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotGroup {
    pub group_id: String,
    pub hint: GroupHint,
    #[serde(default)]
    pub files: Vec<SnapshotFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRegistryGroup {
    pub group_id: String,
    pub hint_key: String,
    #[serde(default)]
    pub tree: PortableRegTree,
}

/// Manifest stored as `hitode-save.json` inside `.htsave.zip` packages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageManifest {
    pub version: u32,
    pub set_id: String,
    pub set_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_key: Option<String>,
    pub game_title: String,
    pub created_at: u64,
    #[serde(default)]
    pub groups: Vec<SnapshotGroup>,
    #[serde(default)]
    pub registry_groups: Vec<SnapshotRegistryGroup>,
}

#[derive(Clone, Debug)]
pub struct ZipWriteEntry {
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ZipReadEntry {
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportSourceKind {
    HitodePackage,
    ExternalArchive,
    ExternalDirectory,
    ExternalFiles,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlignmentConfidence {
    High,
    Medium,
    Low,
    NeedsTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportMode {
    /// Overlay selected files onto the target without deleting unrelated slots.
    Merge,
    /// Clear safe target directory entries before writing imported files.
    Replace,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedImportEntry {
    pub source_rel: String,
    pub dest_anchor: Anchor,
    pub dest_path: String,
    pub size: u64,
    pub will_overwrite: bool,
    pub existing_size: Option<u64>,
    pub selected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedRegFile {
    pub source_rel: String,
    pub keys: Vec<String>,
    #[serde(default)]
    pub rejected_keys: Vec<String>,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPlan {
    pub source_kind: ImportSourceKind,
    pub confidence: AlignmentConfidence,
    pub suggested_mode: ImportMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_set_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_work_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_game_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_anchor: Option<Anchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<LocationKind>,
    pub strip_prefix: String,
    pub entries: Vec<PlannedImportEntry>,
    pub reg_files: Vec<PlannedRegFile>,
    pub package_registry_keys: Vec<String>,
    pub total_selected_bytes: u64,
    pub warnings: Vec<String>,
}

/// Materialized input payload produced by loading a ZIP, directory, or file list.
pub struct LoadedImportSource {
    pub kind: ImportSourceKind,
    pub package: Option<PackageManifest>,
    /// Files keyed by sanitized normalized relative path.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Raw `.reg` files discovered inside an external import source.
    pub reg_files: BTreeMap<String, Vec<u8>>,
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn should_compress_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return true;
    };
    !matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "zip"
            | "gz"
            | "xz"
            | "7z"
            | "rar"
            | "ogg"
            | "mp3"
            | "opus"
            | "flac"
            | "mp4"
            | "webm"
    )
}

// ---------------------------------------------------------------------------
// Minimal standards-compliant ZIP writer and reader (STORED + DEFLATE, CRC32)
// ---------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    !bytes
        .iter()
        .fold(!0, |crc, &b| (crc >> 8) ^ TABLE[usize::from(crc as u8 ^ b)])
}

pub fn write_zip(entries: &[ZipWriteEntry]) -> io::Result<Vec<u8>> {
    if entries.len() > u16::MAX as usize {
        return Err(io::Error::other(
            "too many entries for standard ZIP archive",
        ));
    }
    let total_uncompressed: u64 = entries
        .iter()
        .try_fold(0u64, |acc, e| acc.checked_add(e.data.len() as u64))
        .ok_or_else(|| io::Error::other("archive exceeds maximum export size"))?;
    if total_uncompressed > MAX_ZIP_TOTAL_BYTES {
        return Err(io::Error::other(format!(
            "archive total size ({total_uncompressed} bytes) exceeds importable limit ({MAX_ZIP_TOTAL_BYTES} bytes)"
        )));
    }
    let mut out = Vec::new();
    let mut central = Vec::new();

    for entry in entries {
        let name_bytes = entry.path.as_bytes();
        let crc = crc32(&entry.data);
        let uncomp_len = u32::try_from(entry.data.len())
            .map_err(|_| io::Error::other("entry exceeds 4 GiB ZIP limit"))?;

        let (method, payload): (u16, Vec<u8>) =
            if entry.data.len() >= 64 && should_compress_name(&entry.path) {
                let deflated = miniz_oxide::deflate::compress_to_vec(&entry.data, 6);
                if deflated.len() * 10 < entry.data.len() * 9 {
                    (8, deflated)
                } else {
                    (0, entry.data.clone())
                }
            } else {
                (0, entry.data.clone())
            };
        let comp_len = u32::try_from(payload.len())
            .map_err(|_| io::Error::other("compressed entry exceeds 4 GiB ZIP limit"))?;
        let local_offset = u32::try_from(out.len())
            .map_err(|_| io::Error::other("archive exceeds 4 GiB ZIP limit"))?;
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| io::Error::other("ZIP entry name too long"))?;
        let flags: u16 = 0x0800; // UTF-8 filename

        // Local file header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date (2022-01-01)
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        // Central directory file header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // version made by (Unix)
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x5421u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&comp_len.to_le_bytes());
        central.extend_from_slice(&uncomp_len.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // external attrs (regular file)
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| io::Error::other("archive exceeds 4 GiB ZIP limit"))?;
    let cd_size = u32::try_from(central.len())
        .map_err(|_| io::Error::other("central directory exceeds 4 GiB"))?;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, String> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| "truncated ZIP archive".to_owned())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| "truncated ZIP archive".to_owned())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// A file in a ZIP archive, not yet unpacked.
pub(crate) struct ZipFile {
    pub path: String,
    pub size: u64,
    method: u16,
    crc: u32,
    packed: usize,
    offset: usize,
}

impl ZipFile {
    /// Unpack the file from the archive it was listed in.
    pub fn read(&self, bytes: &[u8], limit: usize) -> Result<Vec<u8>, String> {
        let path = &self.path;
        let offset = self.offset;
        // Read local file header to find payload start.
        if offset + 30 > bytes.len() || read_u32_le(bytes, offset)? != 0x0403_4B50 {
            return Err(format!("corrupt local header for {path}"));
        }
        let local_name_len = read_u16_le(bytes, offset + 26)? as usize;
        let local_extra_len = read_u16_le(bytes, offset + 28)? as usize;
        let data_start = offset
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(|| "invalid ZIP local data offset".to_owned())?;
        let data_end = data_start
            .checked_add(self.packed)
            .ok_or_else(|| "invalid ZIP compressed size".to_owned())?;
        if data_end > bytes.len() {
            return Err(format!("truncated payload for {path}"));
        }
        let packed = &bytes[data_start..data_end];
        let data = match self.method {
            0 => packed.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(packed, limit)
                .map_err(|e| format!("failed to inflate {path}: {e:?}"))?,
            other => {
                return Err(format!(
                    "unsupported ZIP compression method {other} for {path}"
                ));
            }
        };
        if data.len() as u64 != self.size {
            return Err(format!("size mismatch inflating {path}"));
        }
        if crc32(&data) != self.crc {
            return Err(format!("CRC32 checksum mismatch for {path}"));
        }
        Ok(data)
    }
}

/// List the files of an archive without unpacking them.
pub(crate) fn list_zip(
    bytes: &[u8],
    codepage: u32,
    max_entries: usize,
) -> Result<Vec<ZipFile>, String> {
    if bytes.len() < 22 {
        return Err("file is not a valid ZIP archive".into());
    }
    // Locate End of Central Directory (EOCD) backwards (comment max 65535).
    let min_eocd = bytes.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=bytes.len() - 22).rev() {
        if read_u32_le(bytes, pos)? == 0x0605_4B50 {
            let comment_len = read_u16_le(bytes, pos + 20)? as usize;
            if pos + 22 + comment_len == bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd =
        eocd_pos.ok_or_else(|| "ZIP end-of-central-directory record not found".to_owned())?;
    let total_entries = read_u16_le(bytes, eocd + 10)? as usize;
    if total_entries > max_entries {
        return Err(format!(
            "ZIP archive has too many entries ({total_entries} > {max_entries})"
        ));
    }
    let cd_size = read_u32_le(bytes, eocd + 12)? as usize;
    let cd_offset = read_u32_le(bytes, eocd + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "invalid ZIP central directory range".to_owned())?;
    if cd_end > bytes.len() {
        return Err("ZIP central directory extends past end of file".into());
    }

    let mut out = Vec::new();
    let mut cursor = cd_offset;

    for _ in 0..total_entries {
        if cursor + 46 > cd_end || read_u32_le(bytes, cursor)? != 0x0201_4B50 {
            return Err("corrupt ZIP central directory entry".into());
        }
        let version_made_by = read_u16_le(bytes, cursor + 4)?;
        let flags = read_u16_le(bytes, cursor + 8)?;
        let method = read_u16_le(bytes, cursor + 10)?;
        let expected_crc = read_u32_le(bytes, cursor + 16)?;
        let comp_size = read_u32_le(bytes, cursor + 20)? as usize;
        let uncomp_size = u64::from(read_u32_le(bytes, cursor + 24)?);
        let name_len = read_u16_le(bytes, cursor + 28)? as usize;
        let extra_len = read_u16_le(bytes, cursor + 30)? as usize;
        let comment_len = read_u16_le(bytes, cursor + 32)? as usize;
        let external_attrs = read_u32_le(bytes, cursor + 38)?;
        let local_offset = read_u32_le(bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "corrupt ZIP entry name length".to_owned())?;
        if name_end + extra_len + comment_len > cd_end {
            return Err("ZIP entry metadata overflows central directory".into());
        }
        let raw_name = &bytes[name_start..name_end];
        cursor = name_end + extra_len + comment_len;

        if flags & 0x0001 != 0 {
            return Err("encrypted ZIP archives are not supported".into());
        }
        // Reject Unix symlinks (S_IFLNK = 0o120000).
        let is_unix = (version_made_by >> 8) == 3;
        if is_unix && ((external_attrs >> 16) & 0o170000) == 0o120000 {
            return Err("ZIP archive contains a symbolic link".into());
        }

        let decoded_name = if flags & 0x0800 != 0 {
            String::from_utf8_lossy(raw_name).into_owned()
        } else if let Ok(utf8) = std::str::from_utf8(raw_name) {
            utf8.to_owned()
        } else {
            decode_codepage(raw_name, codepage)
        };
        let normalized_raw = decoded_name.replace('\\', "/");
        if normalized_raw.ends_with('/') {
            continue; // Directory entry
        }
        if normalized_raw.starts_with('/') || normalized_raw.as_bytes().get(1) == Some(&b':') {
            return Err(format!(
                "ZIP archive contains absolute path: {decoded_name}"
            ));
        }
        let clean_path = sanitize_rel_path(&normalized_raw)?;

        out.push(ZipFile {
            path: clean_path,
            size: uncomp_size,
            method,
            crc: expected_crc,
            packed: comp_size,
            offset: local_offset,
        });
    }

    Ok(out)
}

pub fn read_zip(bytes: &[u8], codepage: u32) -> Result<Vec<ZipReadEntry>, String> {
    let files = list_zip(bytes, codepage, MAX_ZIP_ENTRIES)?;
    let mut total_uncompressed = 0u64;
    for file in &files {
        if file.size > MAX_ZIP_FILE_BYTES {
            return Err(format!(
                "ZIP entry {} exceeds single-file limit ({} bytes)",
                file.path, file.size
            ));
        }
        total_uncompressed = total_uncompressed.saturating_add(file.size);
        if total_uncompressed > MAX_ZIP_TOTAL_BYTES {
            return Err(format!(
                "ZIP archive exceeds total uncompressed limit ({MAX_ZIP_TOTAL_BYTES} bytes)"
            ));
        }
    }
    files
        .into_iter()
        .map(|file| {
            let data = file.read(bytes, MAX_ZIP_FILE_BYTES as usize)?;
            Ok(ZipReadEntry {
                path: file.path,
                data,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// `.reg` export formatter and external `.reg` key preview
// ---------------------------------------------------------------------------

pub fn format_registry_v5(groups: &[SnapshotRegistryGroup]) -> Vec<u8> {
    let mut text = String::from("Windows Registry Editor Version 5.00\r\n");
    for group in groups {
        let Some(win_root) = logical_to_regedit_root(&group.hint_key) else {
            continue;
        };
        for (subkey, values) in &group.tree {
            let full = if subkey.is_empty() {
                win_root.clone()
            } else {
                format!("{win_root}\\{subkey}")
            };
            text.push_str("\r\n[");
            text.push_str(&full);
            text.push_str("]\r\n");
            for val in values {
                let Ok(raw) = val.decode_data() else {
                    continue;
                };
                if val.name.is_empty() {
                    text.push('@');
                } else {
                    text.push('"');
                    text.push_str(&escape_reg_str(&val.name));
                    text.push('"');
                }
                text.push('=');
                text.push_str(&format_reg_value(val.kind, &raw));
                text.push_str("\r\n");
            }
        }
    }
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]); // UTF-16LE BOM
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn logical_to_regedit_root(logical: &str) -> Option<String> {
    if let Some(rest) = logical
        .strip_prefix("HKCU\\")
        .or_else(|| logical.strip_prefix("hkcu\\"))
    {
        Some(format!("HKEY_CURRENT_USER\\{rest}"))
    } else if let Some(rest) = logical
        .strip_prefix("HKLM\\")
        .or_else(|| logical.strip_prefix("hklm\\"))
    {
        Some(format!("HKEY_LOCAL_MACHINE\\{rest}"))
    } else if logical.starts_with("HKEY_CURRENT_USER\\")
        || logical.starts_with("HKEY_LOCAL_MACHINE\\")
    {
        Some(logical.to_owned())
    } else {
        None
    }
}

fn escape_reg_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

fn format_reg_value(kind: u32, data: &[u8]) -> String {
    use std::fmt::Write as _;
    match kind {
        // A multiline string must remain one value in the .reg file.
        // Use the lossless hex(1) form below for line breaks or odd lengths.
        1 if data.len().is_multiple_of(2)
            && !data
                .as_chunks::<2>()
                .0
                .iter()
                .any(|u| matches!(u, [10 | 13, 0])) =>
        {
            // REG_SZ (UTF-16LE with optional trailing NUL)
            let units: Vec<u16> = data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            let trimmed = units.strip_suffix(&[0]).unwrap_or(&units);
            let s = String::from_utf16_lossy(trimmed);
            format!("\"{}\"", escape_reg_str(&s))
        }
        4 if data.len() == 4 => {
            let v = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            format!("dword:{v:08x}")
        }
        3 => {
            let mut s = String::from("hex:");
            for (i, b) in data.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        }
        other => {
            let mut s = format!("hex({other:x}):");
            for (i, b) in data.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        }
    }
}

const SKIPPED_REG_SUBKEYS: &[&str] = &[
    "classes",
    "clients",
    "microsoft",
    "odbc",
    "policies",
    "registeredapplications",
    "wine",
    "wow6432node",
];

/// Returns true iff `logical` names a safe non-system vendor key under
/// `HKCU\Software\<vendor>` or `HKLM\Software\<vendor>` (or their WOW6432Node
/// 32-bit view when targeting a non-skipped vendor).
pub fn is_safe_save_registry_key(logical: &str) -> bool {
    let parts: Vec<&str> = logical.split('\\').filter(|p| !p.is_empty()).collect();
    if parts.len() < 3 {
        return false;
    }
    let is_hkcu =
        parts[0].eq_ignore_ascii_case("hkcu") || parts[0].eq_ignore_ascii_case("hkey_current_user");
    let is_hklm = parts[0].eq_ignore_ascii_case("hklm")
        || parts[0].eq_ignore_ascii_case("hkey_local_machine");
    if !is_hkcu && !is_hklm {
        return false;
    }
    if !parts[1].eq_ignore_ascii_case("software") {
        return false;
    }
    let rest = if is_hklm && parts[2].eq_ignore_ascii_case("wow6432node") {
        &parts[3..]
    } else {
        &parts[2..]
    };
    let Some(&first_sub) = rest.first() else {
        return false;
    };
    !SKIPPED_REG_SUBKEYS
        .iter()
        .any(|skip| first_sub.eq_ignore_ascii_case(skip))
}

/// Returns true if `path` has an executable, library, or script extension that
/// save imports MUST NEVER write or delete.
pub fn is_blocked_executable_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "exe"
            | "dll"
            | "ocx"
            | "sys"
            | "msi"
            | "so"
            | "dylib"
            | "bat"
            | "cmd"
            | "com"
            | "scr"
            | "vbs"
            | "ps1"
            | "sh"
    )
}

/// Returns true if `path` names a game asset archive or font, which save
/// operations MUST NEVER overwrite or delete.
pub fn is_protected_asset_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "ttf"
                | "otf"
                | "ttc"
                | "fon"
                | "woff"
                | "woff2"
                | "xp3"
                | "arc"
                | "ypf"
                | "cpk"
                | "rpa"
                | "pck"
                | "pak"
                | "nsa"
                | "sar"
                | "ns2"
                | "pfs"
                | "pack"
                | "int"
        )
    })
}

/// Returns true if writing a save file to `(anchor, rel_path)` would touch an
/// executable, a game asset, or a system/temporary prefix location.
pub fn is_unsafe_import_target(anchor: Anchor, rel_path: &str) -> bool {
    if rel_path.is_empty()
        || is_blocked_executable_path(rel_path)
        || is_protected_asset_path(rel_path)
    {
        return true;
    }
    let lower = rel_path.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    match anchor {
        Anchor::DriveCRoot => matches!(
            parts[0],
            "windows" | "program files" | "program files (x86)"
        ),
        Anchor::ProgramData => matches!(parts[0], "microsoft" | "wine"),
        Anchor::UserProfile => {
            let trimmed = if parts[0] == "public" {
                &parts[1..]
            } else {
                &parts[..]
            };
            matches!(trimmed.first().copied(), Some("temp"))
                || matches!(
                    trimmed.get(..3),
                    Some(["appdata", "local", "temp"])
                        | Some(["appdata", "local", "microsoft"])
                        | Some(["appdata", "roaming", "microsoft"])
                        | Some(["appdata", "local", "wine"])
                        | Some(["appdata", "roaming", "wine"])
                )
        }
        Anchor::GameDir | Anchor::ProgramFiles => false,
    }
}

pub struct FilteredRegFile {
    pub safe_reg_bytes: Vec<u8>,
    pub allowed_keys: Vec<String>,
    pub rejected_keys: Vec<String>,
}

/// Filters an external `.reg` file to keep ONLY sections targeting safe
/// non-system vendor subtrees (`HKCU\Software\<vendor>` / `HKLM\Software\<vendor>`).
pub fn filter_safe_reg_bytes(bytes: &[u8], codepage: u32) -> FilteredRegFile {
    let text = decode_codepage(bytes, codepage);
    let mut allowed_keys = BTreeSet::new();
    let mut rejected_keys = BTreeSet::new();
    let mut out = String::from("Windows Registry Editor Version 5.00\r\n");
    let mut in_allowed_section = false;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("Windows Registry Editor Version 5.00")
            || trimmed.eq_ignore_ascii_case("REGEDIT4")
        {
            continue;
        }
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let is_delete = inner.starts_with('-');
            let key_raw = inner.strip_prefix('-').unwrap_or(inner).trim();
            if let Some(norm) = normalize_reg_preview_key(key_raw) {
                if is_safe_save_registry_key(&norm) {
                    in_allowed_section = true;
                    // Normalize WOW6432Node out of the canonical backup key name.
                    let canonical = normalize_wow64_preview_key(&norm);
                    allowed_keys.insert(canonical);
                    out.push_str("\r\n");
                    if is_delete {
                        out.push_str(&format!("[-{key_raw}]\r\n"));
                    } else {
                        out.push_str(&format!("[{key_raw}]\r\n"));
                    }
                } else {
                    in_allowed_section = false;
                    rejected_keys.insert(norm);
                }
            } else {
                in_allowed_section = false;
                if !key_raw.is_empty() {
                    rejected_keys.insert(key_raw.to_owned());
                }
            }
            continue;
        }
        if in_allowed_section {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }

    let mut encoded = Vec::with_capacity(2 + out.len() * 2);
    encoded.extend_from_slice(&[0xFF, 0xFE]);
    for unit in out.encode_utf16() {
        encoded.extend_from_slice(&unit.to_le_bytes());
    }
    FilteredRegFile {
        safe_reg_bytes: encoded,
        allowed_keys: allowed_keys.into_iter().collect(),
        rejected_keys: rejected_keys.into_iter().collect(),
    }
}

fn normalize_wow64_preview_key(logical: &str) -> String {
    let parts: Vec<&str> = logical.split('\\').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 4
        && parts[0].eq_ignore_ascii_case("hklm")
        && parts[1].eq_ignore_ascii_case("software")
        && parts[2].eq_ignore_ascii_case("wow6432node")
    {
        format!("HKLM\\Software\\{}", parts[3..].join("\\"))
    } else {
        logical.to_owned()
    }
}

fn normalize_reg_preview_key(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split('\\').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let hive = if parts[0].eq_ignore_ascii_case("hkey_current_user")
        || parts[0].eq_ignore_ascii_case("hkcu")
    {
        "HKCU"
    } else if parts[0].eq_ignore_ascii_case("hkey_local_machine")
        || parts[0].eq_ignore_ascii_case("hklm")
    {
        "HKLM"
    } else {
        return None;
    };
    Some(format!("{hive}\\{}", parts[1..].join("\\")))
}

// ---------------------------------------------------------------------------
// Package encoding (Hitode standard `.htsave.zip` and raw shareable `.zip`)
// ---------------------------------------------------------------------------

pub fn encode_hitode_package(
    manifest: &PackageManifest,
    file_bytes: &BTreeMap<(String, String), Vec<u8>>,
) -> io::Result<Vec<u8>> {
    let mut entries = Vec::new();
    let manifest_json = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
    entries.push(ZipWriteEntry {
        path: PACKAGE_MANIFEST_NAME.to_owned(),
        data: manifest_json,
    });
    for group in &manifest.groups {
        for file in &group.files {
            if let Some(data) = file_bytes.get(&(group.group_id.clone(), file.rel.clone())) {
                entries.push(ZipWriteEntry {
                    path: format!("files/{}/{}", group.group_id, file.rel),
                    data: data.clone(),
                });
            }
        }
    }
    if !manifest.registry_groups.is_empty() {
        entries.push(ZipWriteEntry {
            path: "registry.reg".to_owned(),
            data: format_registry_v5(&manifest.registry_groups),
        });
    }
    write_zip(&entries)
}

pub fn encode_raw_zip(
    groups: &[SnapshotGroup],
    registry_groups: &[SnapshotRegistryGroup],
    file_bytes: &BTreeMap<(String, String), Vec<u8>>,
) -> io::Result<Vec<u8>> {
    let mut entries = Vec::new();
    let single_dir_only = groups.len() == 1 && groups[0].hint.kind == LocationKind::Directory;
    for group in groups {
        for file in &group.files {
            let Some(data) = file_bytes.get(&(group.group_id.clone(), file.rel.clone())) else {
                continue;
            };
            let zip_path = if single_dir_only {
                let leaf = group
                    .hint
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&group.hint.path);
                format!("{leaf}/{}", file.rel)
            } else {
                let anchor_dir = match group.hint.anchor {
                    Anchor::GameDir => "GameDir",
                    Anchor::UserProfile => "UserProfile",
                    Anchor::ProgramData => "ProgramData",
                    Anchor::ProgramFiles => "ProgramFiles",
                    Anchor::DriveCRoot => "DriveC",
                };
                match group.hint.kind {
                    LocationKind::Directory => {
                        format!("{anchor_dir}/{}/{}", group.hint.path, file.rel)
                    }
                    LocationKind::File => format!("{anchor_dir}/{}", group.hint.path),
                }
            };
            entries.push(ZipWriteEntry {
                path: zip_path,
                data: data.clone(),
            });
        }
    }
    if !registry_groups.is_empty() {
        entries.push(ZipWriteEntry {
            path: "registry.reg".to_owned(),
            data: format_registry_v5(registry_groups),
        });
    }
    write_zip(&entries)
}

// ---------------------------------------------------------------------------
// Loading import sources (ZIP, directory, loose files) & smart alignment
// ---------------------------------------------------------------------------

pub fn load_import_source(paths: &[PathBuf], codepage: u32) -> Result<LoadedImportSource, String> {
    if paths.is_empty() {
        return Err("no import path specified".into());
    }
    if paths.len() == 1 {
        let path = &paths[0];
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("cannot access {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err("importing symbolic links is not allowed".into());
        }
        if meta.is_dir() {
            return load_directory_source(path);
        }
        if meta.is_file() && is_zip_path(path) {
            let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
            return load_zip_bytes(&bytes, codepage);
        }
    }
    load_loose_files_source(paths)
}

fn is_zip_path(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    lower.ends_with(".zip") || lower.ends_with(".htsave")
}

pub fn load_zip_bytes(bytes: &[u8], codepage: u32) -> Result<LoadedImportSource, String> {
    let entries = read_zip(bytes, codepage)?;
    if let Some(manifest_entry) = entries.iter().find(|e| e.path == PACKAGE_MANIFEST_NAME) {
        let manifest: PackageManifest = serde_json::from_slice(&manifest_entry.data)
            .map_err(|e| format!("invalid hitode-save.json manifest: {e}"))?;
        if manifest.version != PACKAGE_VERSION {
            return Err(format!(
                "unsupported save package version {}",
                manifest.version
            ));
        }
        let mut by_path: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for entry in entries {
            by_path.insert(entry.path, entry.data);
        }
        // Verify SHA-256 of every declared package file right up front.
        let mut files = BTreeMap::new();
        for group in &manifest.groups {
            for file in &group.files {
                let archive_path = format!("files/{}/{}", group.group_id, file.rel);
                let data = by_path
                    .remove(&archive_path)
                    .ok_or_else(|| format!("missing file in save package: {archive_path}"))?;
                let actual = sha256_hex(&data);
                if actual != file.sha256 {
                    return Err(format!(
                        "checksum mismatch for {archive_path} (corrupt package)"
                    ));
                }
                files.insert(archive_path, data);
            }
        }
        return Ok(LoadedImportSource {
            kind: ImportSourceKind::HitodePackage,
            package: Some(manifest),
            files,
            reg_files: BTreeMap::new(),
        });
    }

    let mut files = BTreeMap::new();
    let mut reg_files = BTreeMap::new();
    for entry in entries {
        if is_reg_filename(&entry.path) {
            reg_files.insert(entry.path, entry.data);
        } else {
            files.insert(entry.path, entry.data);
        }
    }
    Ok(LoadedImportSource {
        kind: ImportSourceKind::ExternalArchive,
        package: None,
        files,
        reg_files,
    })
}

fn load_directory_source(dir: &Path) -> Result<LoadedImportSource, String> {
    let mut files = BTreeMap::new();
    let mut reg_files = BTreeMap::new();
    let mut total_bytes = 0u64;
    let mut count = 0usize;
    let mut stack: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), String::new())];

    while let Some((cur, rel_prefix)) = stack.pop() {
        let entries = fs::read_dir(&cur).map_err(|e| format!("read {}: {e}", cur.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_symlink() {
                continue;
            }
            let name = normalize_nfc(&entry.file_name().to_string_lossy());
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            if kind.is_dir() {
                stack.push((entry.path(), rel));
            } else if kind.is_file() {
                count += 1;
                if count > MAX_ZIP_ENTRIES {
                    return Err(format!(
                        "import folder has too many files (> {MAX_ZIP_ENTRIES})"
                    ));
                }
                let meta = entry.metadata().map_err(|e| e.to_string())?;
                if meta.len() > MAX_ZIP_FILE_BYTES {
                    return Err(format!("import file {rel} exceeds single-file limit"));
                }
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > MAX_ZIP_TOTAL_BYTES {
                    return Err("import folder exceeds total size limit".into());
                }
                let data = fs::read(entry.path()).map_err(|e| format!("read {rel}: {e}"))?;
                let clean = sanitize_rel_path(&rel)?;
                if is_reg_filename(&clean) {
                    reg_files.insert(clean, data);
                } else {
                    files.insert(clean, data);
                }
            }
        }
    }

    Ok(LoadedImportSource {
        kind: ImportSourceKind::ExternalDirectory,
        package: None,
        files,
        reg_files,
    })
}

fn load_loose_files_source(paths: &[PathBuf]) -> Result<LoadedImportSource, String> {
    let mut files = BTreeMap::new();
    let mut reg_files = BTreeMap::new();
    let mut total_bytes = 0u64;
    for path in paths {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("cannot access {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("expected regular file: {}", path.display()));
        }
        if meta.len() > MAX_ZIP_FILE_BYTES {
            return Err(format!("import file exceeds limit: {}", path.display()));
        }
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_ZIP_TOTAL_BYTES {
            return Err("selected import files exceed total size limit".into());
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("invalid file name: {}", path.display()))?;
        let clean = sanitize_rel_path(name)?;
        let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        if is_reg_filename(&clean) {
            reg_files.insert(clean, data);
        } else {
            files.insert(clean, data);
        }
    }
    Ok(LoadedImportSource {
        kind: ImportSourceKind::ExternalFiles,
        package: None,
        files,
        reg_files,
    })
}

fn is_reg_filename(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".reg")
}

/// Identifies common non-save companion files bundled inside wild full-CG
/// archives so they are unselected by default in the import preview.
pub fn noise_skip_reason(rel: &str) -> Option<&'static str> {
    let lower = rel.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    if parts.contains(&"__macosx") {
        return Some("macos_metadata");
    }
    let name = *parts.last().unwrap_or(&"");
    if matches!(name, ".ds_store" | "thumbs.db" | "desktop.ini" | "icon\r")
        || name.starts_with("._")
    {
        return Some("os_metadata");
    }
    if let Some((_, ext)) = name.rsplit_once('.')
        && matches!(
            ext,
            "url" | "lnk" | "html" | "htm" | "pdf" | "doc" | "docx" | "exe" | "dll" | "bat" | "cmd"
        )
    {
        return Some("non_save_file");
    }
    if name.ends_with(".txt") || name.ends_with(".md") {
        let stem = name.rsplit_once('.').map_or(name, |(s, _)| s).trim();
        let is_readme = stem.contains("readme")
            || stem.contains("read_me")
            || stem.contains("read me")
            || stem.contains("说明")
            || stem.contains("必看")
            || stem.contains("攻略")
            || stem.contains("密码")
            || stem.contains("注意")
            || stem.contains("关于")
            || stem.contains("お読み")
            || stem.contains("説明")
            || stem.contains("ヒント");
        if is_readme {
            return Some("readme_or_note");
        }
    }
    None
}

/// Attempts to recognize an embedded Windows save anchor path inside a wild
/// archive path (e.g. `FullCG/AppData/Roaming/Brand/Game/global.sav`).
fn detect_embedded_anchor(rel: &str) -> Option<(Anchor, String)> {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..parts.len() {
        let p = parts[i];
        if p.eq_ignore_ascii_case("appdata")
            && let Some(sub) = parts.get(i + 1)
            && (sub.eq_ignore_ascii_case("roaming")
                || sub.eq_ignore_ascii_case("local")
                || sub.eq_ignore_ascii_case("locallow"))
            && i + 2 < parts.len()
        {
            let sub_norm = if sub.eq_ignore_ascii_case("roaming") {
                "Roaming"
            } else if sub.eq_ignore_ascii_case("local") {
                "Local"
            } else {
                "LocalLow"
            };
            let tail = parts[i + 2..].join("/");
            return Some((Anchor::UserProfile, format!("AppData/{sub_norm}/{tail}")));
        }
        if p.eq_ignore_ascii_case("application data") && i + 1 < parts.len() {
            return Some((
                Anchor::UserProfile,
                format!("AppData/Roaming/{}", parts[i + 1..].join("/")),
            ));
        }
        if p.eq_ignore_ascii_case("local settings")
            && parts
                .get(i + 1)
                .is_some_and(|s| s.eq_ignore_ascii_case("application data"))
            && i + 2 < parts.len()
        {
            return Some((
                Anchor::UserProfile,
                format!("AppData/Local/{}", parts[i + 2..].join("/")),
            ));
        }
        if (p.eq_ignore_ascii_case("documents") || p.eq_ignore_ascii_case("my documents"))
            && i + 1 < parts.len()
        {
            return Some((
                Anchor::UserProfile,
                format!("Documents/{}", parts[i + 1..].join("/")),
            ));
        }
        if p.eq_ignore_ascii_case("saved games") && i + 1 < parts.len() {
            return Some((
                Anchor::UserProfile,
                format!("Saved Games/{}", parts[i + 1..].join("/")),
            ));
        }
        if p.eq_ignore_ascii_case("programdata") && i + 1 < parts.len() {
            return Some((Anchor::ProgramData, parts[i + 1..].join("/")));
        }
    }
    None
}

/// Computes the longest meaningless outer single-folder wrapper prefix across
/// non-noise files (e.g. `【汉化】全CG存档/`), stopping before any folder whose
/// name matches `stop_dir_names` (such as `savedata` when aligning to GameDir).
fn compute_wrapper_prefix(paths: &[&str], stop_dir_names: &BTreeSet<String>) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let split: Vec<Vec<&str>> = paths.iter().map(|p| p.split('/').collect()).collect();
    let mut prefix_parts: Vec<&str> = Vec::new();
    loop {
        let depth = prefix_parts.len();
        // Every path must still have at least one directory segment + filename left.
        if split.iter().any(|parts| parts.len() <= depth + 1) {
            break;
        }
        let candidate = split[0][depth];
        if !split
            .iter()
            .all(|parts| parts[depth].eq_ignore_ascii_case(candidate))
        {
            break;
        }
        if stop_dir_names.contains(&candidate.to_ascii_lowercase()) {
            break;
        }
        prefix_parts.push(candidate);
    }
    prefix_parts.join("/")
}

/// Context needed to plan an import (either Hitode package or external full-CG save).
pub struct PlanContext<'a> {
    pub profile: &'a SaveProfile,
    pub game_folder: &'a Path,
    pub exe: &'a str,
    pub drive_c: &'a Path,
    pub program_files: Option<&'a Path>,
    pub work_key: Option<&'a str>,
    pub codepage: u32,
    pub override_target: Option<(Anchor, String, LocationKind)>,
    pub override_strip_prefix: Option<&'a str>,
}

/// Builds a dry-run [`ImportPlan`] showing exact destination paths, overwrite
/// status, skipped noise files and warnings before touching any file on disk.
pub fn build_import_plan(
    source: &LoadedImportSource,
    ctx: &PlanContext<'_>,
) -> Result<ImportPlan, String> {
    if let Some(manifest) = &source.package {
        return build_package_import_plan(manifest, source, ctx);
    }
    build_external_import_plan(source, ctx)
}

fn build_package_import_plan(
    manifest: &PackageManifest,
    source: &LoadedImportSource,
    ctx: &PlanContext<'_>,
) -> Result<ImportPlan, String> {
    let mut warnings = Vec::new();
    if let (Some(pkg_work), Some(cur_work)) = (manifest.work_key.as_deref(), ctx.work_key)
        && !pkg_work.eq_ignore_ascii_case(cur_work)
    {
        warnings.push(format!(
            "package work key ({pkg_work}) differs from this game ({cur_work})"
        ));
    }

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let mut primary_target = None;

    for group in &manifest.groups {
        let (dest_anchor, dest_base, dest_kind) =
            resolve_package_group_target(group, ctx, &mut warnings)?;
        if primary_target.is_none() {
            primary_target = Some((dest_anchor, dest_base.clone(), dest_kind));
        }
        for file in &group.files {
            let clean_rel = sanitize_rel_path(&file.rel)?;
            let source_rel = format!("files/{}/{}", group.group_id, file.rel);
            let dest_path = match dest_kind {
                LocationKind::Directory => format!("{dest_base}/{clean_rel}"),
                LocationKind::File => dest_base.clone(),
            };
            if is_unsafe_import_target(dest_anchor, &dest_path) {
                return Err(format!(
                    "save package targets blocked or unsafe path {:?}/{dest_path}",
                    dest_anchor
                ));
            }
            let existing = resolve_host_path(
                dest_anchor,
                &dest_path,
                ctx.game_folder,
                ctx.drive_c,
                ctx.program_files,
            )
            .and_then(|p| fs::symlink_metadata(p).ok())
            .filter(|m| !m.file_type().is_symlink() && m.is_file())
            .map(|m| m.len());
            let size = source
                .files
                .get(&source_rel)
                .map_or(file.size, |b| b.len() as u64);
            total_bytes = total_bytes.saturating_add(size);
            entries.push(PlannedImportEntry {
                source_rel,
                dest_anchor,
                dest_path,
                size,
                will_overwrite: existing.is_some(),
                existing_size: existing,
                selected: true,
                skip_reason: None,
            });
        }
    }

    if total_bytes > LARGE_IMPORT_WARN_BYTES {
        warnings.push(format!(
            "import payload is large ({} MiB); please verify before confirming",
            total_bytes / (1024 * 1024)
        ));
    }

    let (target_anchor, target_path, target_kind) = match primary_target {
        Some((a, p, k)) => (Some(a), Some(p), Some(k)),
        None => (None, None, None),
    };
    let mut package_registry_keys = Vec::new();
    for g in &manifest.registry_groups {
        if is_safe_save_registry_key(&g.hint_key) {
            package_registry_keys.push(g.hint_key.clone());
        } else {
            warnings.push(format!(
                "blocked unsafe registry root in package: {}",
                g.hint_key
            ));
        }
    }

    Ok(ImportPlan {
        source_kind: ImportSourceKind::HitodePackage,
        confidence: AlignmentConfidence::High,
        suggested_mode: ImportMode::Replace,
        suggested_set_name: Some(manifest.set_name.clone()),
        package_work_key: manifest.work_key.clone(),
        package_game_title: Some(manifest.game_title.clone()),
        target_anchor,
        target_path,
        target_kind,
        strip_prefix: String::new(),
        entries,
        reg_files: Vec::new(),
        package_registry_keys,
        total_selected_bytes: total_bytes,
        warnings,
    })
}

fn resolve_package_group_target(
    group: &SnapshotGroup,
    ctx: &PlanContext<'_>,
    warnings: &mut Vec<String>,
) -> Result<(Anchor, String, LocationKind), String> {
    if let Some((anchor, path, kind)) = &ctx.override_target {
        let clean = sanitize_rel_path(path)?;
        return Ok((*anchor, clean, *kind));
    }
    let clean_hint = sanitize_rel_path(&group.hint.path)?;
    // 1. Exact match in current SaveProfile.
    if let Some(exact) = ctx.profile.locations.iter().find(|loc| {
        loc.enabled && loc.anchor == group.hint.anchor && loc.path.eq_ignore_ascii_case(&clean_hint)
    }) {
        return Ok((exact.anchor, exact.path.clone(), exact.kind));
    }
    // A native package must pass validation at its own mapped location.
    // Guessing a different folder could bypass a local ignore rule.
    #[cfg(windows)]
    if crate::saves::windows::native(ctx.drive_c) {
        return Ok((group.hint.anchor, clean_hint, group.hint.kind));
    }
    // 2. Cross-edition redirect detection (e.g. JP UserProfile -> CN GameDir/savedata).
    let enabled_dirs: Vec<_> = ctx
        .profile
        .locations
        .iter()
        .filter(|loc| loc.enabled && loc.kind == LocationKind::Directory)
        .collect();
    if enabled_dirs.len() == 1 && group.hint.kind == LocationKind::Directory {
        let local = enabled_dirs[0];
        warnings.push(format!(
            "remapped {:?}/{clean_hint} to local tracked location {:?}/{}",
            group.hint.anchor, local.anchor, local.path
        ));
        return Ok((local.anchor, local.path.clone(), local.kind));
    }
    if matches!(group.hint.anchor, Anchor::DriveCRoot | Anchor::ProgramFiles) {
        warnings.push(format!(
            "package targets untracked {:?}/{clean_hint}; verify before importing",
            group.hint.anchor
        ));
    }
    Ok((group.hint.anchor, clean_hint, group.hint.kind))
}

fn build_external_import_plan(
    source: &LoadedImportSource,
    ctx: &PlanContext<'_>,
) -> Result<ImportPlan, String> {
    let mut warnings = Vec::new();
    let mut reg_files = Vec::new();
    for (rel, data) in &source.reg_files {
        let filtered = filter_safe_reg_bytes(data, ctx.codepage);
        if !filtered.rejected_keys.is_empty() {
            warnings.push(format!(
                "blocked unsafe registry keys in {rel}: {}",
                filtered.rejected_keys.join(", ")
            ));
        }
        reg_files.push(PlannedRegFile {
            source_rel: rel.clone(),
            keys: filtered.allowed_keys,
            rejected_keys: filtered.rejected_keys,
            // External `.reg` files are ALWAYS unselected by default until the
            // player explicitly reviews and opts into them.
            selected: false,
        });
    }

    let non_noise_paths: Vec<&str> = source
        .files
        .keys()
        .filter(|p| noise_skip_reason(p).is_none() && !is_blocked_executable_path(p))
        .map(String::as_str)
        .collect();

    // Check whether every non-noise file carries an embedded Windows anchor path
    // (e.g. `FullCG/AppData/Roaming/Brand/Game/global.sav`).
    let embedded_all = !non_noise_paths.is_empty()
        && ctx.override_target.is_none()
        && non_noise_paths
            .iter()
            .all(|p| detect_embedded_anchor(p).is_some());

    // If the local game already tracks a redirected directory (e.g. GameDir/savedata)
    // and NOT the embedded UserProfile path, prefer aligning into the local tracked
    // directory while flagging the redirect!
    if embedded_all {
        let mut embedded_dirs = BTreeSet::new();
        for p in &non_noise_paths {
            if let Some((anchor, rel)) = detect_embedded_anchor(p)
                && !is_unsafe_import_target(anchor, &rel)
                && let Some((dir, _)) = rel.rsplit_once('/')
            {
                embedded_dirs.insert((anchor, dir.to_owned()));
            }
        }
        let local_matches_embedded = embedded_dirs.iter().any(|(a, d)| {
            ctx.profile
                .locations
                .iter()
                .any(|l| l.enabled && l.anchor == *a && l.path.eq_ignore_ascii_case(d))
        });
        let enabled_dirs: Vec<_> = ctx
            .profile
            .locations
            .iter()
            .filter(|l| l.enabled && l.kind == LocationKind::Directory)
            .collect();
        if !embedded_dirs.is_empty() && (local_matches_embedded || enabled_dirs.is_empty()) {
            let first = embedded_dirs.iter().next().cloned();
            let mut entries = Vec::new();
            let mut total_bytes = 0u64;
            for (rel, data) in &source.files {
                let mut skip = noise_skip_reason(rel);
                let (dest_anchor, dest_path) = if let Some((a, p)) = detect_embedded_anchor(rel) {
                    (a, p)
                } else if let Some((a, d)) = &first {
                    let leaf = rel.rsplit('/').next().unwrap_or(rel);
                    (*a, format!("{d}/{leaf}"))
                } else {
                    (Anchor::GameDir, rel.clone())
                };
                if is_unsafe_import_target(dest_anchor, &dest_path) {
                    skip = Some("blocked_path");
                }
                let existing = resolve_host_path(
                    dest_anchor,
                    &dest_path,
                    ctx.game_folder,
                    ctx.drive_c,
                    ctx.program_files,
                )
                .and_then(|p| fs::symlink_metadata(p).ok())
                .filter(|m| !m.file_type().is_symlink() && m.is_file())
                .map(|m| m.len());
                let selected = skip.is_none();
                let size = data.len() as u64;
                if selected {
                    total_bytes = total_bytes.saturating_add(size);
                }
                entries.push(PlannedImportEntry {
                    source_rel: rel.clone(),
                    dest_anchor,
                    dest_path,
                    size,
                    will_overwrite: existing.is_some(),
                    existing_size: existing,
                    selected,
                    skip_reason: skip.map(str::to_owned),
                });
            }
            if total_bytes > LARGE_IMPORT_WARN_BYTES {
                warnings.push(format!(
                    "import payload is large ({} MiB); please verify before confirming",
                    total_bytes / (1024 * 1024)
                ));
            }
            return Ok(ImportPlan {
                source_kind: source.kind,
                confidence: AlignmentConfidence::High,
                suggested_mode: ImportMode::Merge,
                suggested_set_name: None,
                package_work_key: None,
                package_game_title: None,
                target_anchor: first.as_ref().map(|(a, _)| *a),
                target_path: first.map(|(_, d)| d),
                target_kind: Some(LocationKind::Directory),
                strip_prefix: String::new(),
                entries,
                reg_files,
                package_registry_keys: Vec::new(),
                total_selected_bytes: total_bytes,
                warnings,
            });
        }
    }

    // Score candidate target directories from SaveProfile (and static probes on cold start).
    let (target_anchor, target_path, target_kind, confidence, strip_prefix) =
        align_external_target(&non_noise_paths, ctx, &mut warnings);

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let effective_anchor = target_anchor.unwrap_or(Anchor::GameDir);

    for (rel, data) in &source.files {
        let mut skip = noise_skip_reason(rel);
        let stripped = strip_rel_prefix(rel, &strip_prefix);
        let dest_path = match (&target_path, target_kind) {
            (Some(base), Some(LocationKind::Directory)) if !base.is_empty() => {
                // Avoid double-nesting `savedata/savedata/slot01.sav` if base leaf matches.
                let base_leaf = base.rsplit('/').next().unwrap_or(base);
                let deduped = stripped
                    .split_once('/')
                    .filter(|(head, _)| head.eq_ignore_ascii_case(base_leaf))
                    .map_or(stripped.as_str(), |(_, tail)| tail);
                format!("{base}/{deduped}")
            }
            (Some(base), Some(LocationKind::File))
                if non_noise_paths.len() == 1 && skip.is_none() =>
            {
                base.clone()
            }
            _ => stripped,
        };
        if confidence == AlignmentConfidence::NeedsTarget && skip.is_none() {
            skip = Some("target_required");
        } else if is_unsafe_import_target(effective_anchor, &dest_path) {
            skip = Some("blocked_path");
        }
        let existing = if confidence == AlignmentConfidence::NeedsTarget {
            None
        } else {
            resolve_host_path(
                effective_anchor,
                &dest_path,
                ctx.game_folder,
                ctx.drive_c,
                ctx.program_files,
            )
            .and_then(|p| fs::symlink_metadata(p).ok())
            .filter(|m| !m.file_type().is_symlink() && m.is_file())
            .map(|m| m.len())
        };
        let selected = skip.is_none();
        let size = data.len() as u64;
        if selected {
            total_bytes = total_bytes.saturating_add(size);
        }
        entries.push(PlannedImportEntry {
            source_rel: rel.clone(),
            dest_anchor: effective_anchor,
            dest_path,
            size,
            will_overwrite: existing.is_some(),
            existing_size: existing,
            selected,
            skip_reason: skip.map(str::to_owned),
        });
    }

    if total_bytes > LARGE_IMPORT_WARN_BYTES {
        warnings.push(format!(
            "import payload is large ({} MiB); please verify before confirming",
            total_bytes / (1024 * 1024)
        ));
    }

    Ok(ImportPlan {
        source_kind: source.kind,
        confidence,
        suggested_mode: ImportMode::Merge,
        suggested_set_name: None,
        package_work_key: None,
        package_game_title: None,
        target_anchor,
        target_path,
        target_kind,
        strip_prefix,
        entries,
        reg_files,
        package_registry_keys: Vec::new(),
        total_selected_bytes: total_bytes,
        warnings,
    })
}

fn align_external_target(
    non_noise_paths: &[&str],
    ctx: &PlanContext<'_>,
    warnings: &mut Vec<String>,
) -> (
    Option<Anchor>,
    Option<String>,
    Option<LocationKind>,
    AlignmentConfidence,
    String,
) {
    let stop_names: BTreeSet<String> = ctx
        .profile
        .locations
        .iter()
        .filter(|l| l.enabled && l.kind == LocationKind::Directory)
        .filter_map(|l| l.path.rsplit('/').next().map(|s| s.to_ascii_lowercase()))
        .collect();
    let auto_strip = compute_wrapper_prefix(non_noise_paths, &stop_names);
    let strip = ctx.override_strip_prefix.map_or(auto_strip, str::to_owned);

    if let Some((anchor, path, kind)) = &ctx.override_target {
        return (
            Some(*anchor),
            Some(path.clone()),
            Some(*kind),
            AlignmentConfidence::High,
            strip,
        );
    }

    let stripped_names: Vec<String> = non_noise_paths
        .iter()
        .map(|p| strip_rel_prefix(p, &strip))
        .collect();
    let leaf_names: BTreeSet<String> = stripped_names
        .iter()
        .filter_map(|p| p.rsplit('/').next().map(|s| s.to_ascii_lowercase()))
        .collect();
    let exts: BTreeSet<String> = leaf_names
        .iter()
        .filter_map(|n| n.rsplit_once('.').map(|(_, e)| e.to_owned()))
        .collect();

    // 1. Score enabled SaveProfile locations.
    let mut best: Option<(i32, Anchor, String, LocationKind)> = None;
    for loc in ctx.profile.locations.iter().filter(|l| l.enabled) {
        let mut score = 0i32;
        if loc.kind == LocationKind::File {
            let loc_leaf = loc
                .path
                .rsplit('/')
                .next()
                .unwrap_or(&loc.path)
                .to_ascii_lowercase();
            if leaf_names.contains(&loc_leaf) {
                score += 100;
            }
            if let Some((_, ext)) = loc_leaf.rsplit_once('.')
                && exts.contains(ext)
            {
                score += 20;
            }
        } else {
            // Check observed_files and live host directory filenames.
            let mut known_files: BTreeSet<String> = loc
                .observed_files
                .iter()
                .filter_map(|f| f.rsplit('/').next().map(|s| s.to_ascii_lowercase()))
                .collect();
            if let Some(host) = resolve_host_path(
                loc.anchor,
                &loc.path,
                ctx.game_folder,
                ctx.drive_c,
                ctx.program_files,
            ) && let Ok(rd) = fs::read_dir(&host)
            {
                for entry in rd.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_file()) {
                        known_files.insert(
                            normalize_nfc(&entry.file_name().to_string_lossy())
                                .to_ascii_lowercase(),
                        );
                    }
                }
            }
            let exact_hits = leaf_names.intersection(&known_files).count() as i32;
            score += exact_hits * 50;
            let known_exts: BTreeSet<String> = known_files
                .iter()
                .filter_map(|n| n.rsplit_once('.').map(|(_, e)| e.to_owned()))
                .collect();
            let ext_hits = exts.intersection(&known_exts).count() as i32;
            score += ext_hits * 15;
            if let Some(loc_leaf) = loc.path.rsplit('/').next()
                && stripped_names.iter().any(|p| {
                    p.split('/')
                        .next()
                        .is_some_and(|head| head.eq_ignore_ascii_case(loc_leaf))
                })
            {
                score += 30;
            }
            score += 5; // Base preference for a tracked directory
        }
        if best.as_ref().is_none_or(|(b, ..)| score > *b) {
            best = Some((score, loc.anchor, loc.path.clone(), loc.kind));
        }
    }

    if let Some((score, anchor, path, kind)) = best {
        let confidence = if score >= 50 {
            AlignmentConfidence::High
        } else {
            AlignmentConfidence::Medium
        };
        // If best match is a single tracked File and we are importing multiple
        // files, target its parent directory instead.
        if kind == LocationKind::File && non_noise_paths.len() > 1 {
            let parent = path
                .rsplit_once('/')
                .map_or_else(String::new, |(p, _)| p.to_owned());
            return (
                Some(anchor),
                Some(parent),
                Some(LocationKind::Directory),
                confidence,
                strip,
            );
        }
        return (Some(anchor), Some(path), Some(kind), confidence, strip);
    }

    // 2. Cold start (empty SaveProfile): fall back to static candidates.
    let probed = static_candidates(ctx.game_folder, ctx.exe, ctx.drive_c, 0);
    if let Some(first) = probed.first() {
        warnings.push(
            "no tracked save path yet; matched static candidate directory (run the game once to confirm)"
                .into(),
        );
        return (
            Some(first.anchor),
            Some(first.path.clone()),
            Some(first.kind),
            AlignmentConfidence::Low,
            strip,
        );
    }

    warnings.push(
        "save location unknown; run the game once to the title screen so Hitode detects it, or choose a target folder manually"
            .into(),
    );
    (None, None, None, AlignmentConfidence::NeedsTarget, strip)
}

fn strip_rel_prefix(rel: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return rel.to_owned();
    }
    let with_slash = format!("{prefix}/");
    if rel.len() > with_slash.len() && rel[..with_slash.len()].eq_ignore_ascii_case(&with_slash) {
        rel[with_slash.len()..].to_owned()
    } else {
        rel.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saves::{TrackSource, TrackedLocation};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hitode-archive-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    // spec: HOST-SAVE-7
    #[test]
    fn zip_round_trip_compresses_compressible_and_verifies_crc() {
        let compressible = b"SAVE_HEADER_0000".repeat(200);
        let tiny = b"abc".to_vec();
        let bytes = write_zip(&[
            ZipWriteEntry {
                path: "savedata/global.sav".into(),
                data: compressible.clone(),
            },
            ZipWriteEntry {
                path: "savedata/tiny.png".into(),
                data: tiny.clone(),
            },
        ])
        .unwrap();
        assert!(bytes.len() < compressible.len());

        let decoded = read_zip(&bytes, 932).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].path, "savedata/global.sav");
        assert_eq!(decoded[0].data, compressible);
        assert_eq!(decoded[1].path, "savedata/tiny.png");
        assert_eq!(decoded[1].data, tiny);

        // Corrupt a payload byte -> CRC mismatch MUST fail.
        let mut tampered = bytes.clone();
        tampered[55] ^= 0xFF;
        assert!(read_zip(&tampered, 932).is_err());
    }

    // spec: HOST-SAVE-7
    #[test]
    fn zip_rejects_path_traversal_and_decodes_shift_jis_filenames() {
        // Construct a ZIP with a Shift-JIS entry name (no UTF-8 flag bit 11).
        let sjis_name = b"\x83\x5A\x81\x5B\x83\x75/slot01.dat"; // セーブ/slot01.dat
        let payload = b"ok";
        let crc = crc32(payload);
        let mut zip = Vec::new();
        // Local header
        zip.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // NO UTF-8 flag!
        zip.extend_from_slice(&0u16.to_le_bytes()); // stored
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(sjis_name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(sjis_name);
        zip.extend_from_slice(payload);
        let cd_off = zip.len() as u32;
        // Central directory
        let mut cd = Vec::new();
        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(sjis_name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(sjis_name);
        let cd_len = cd.len() as u32;
        zip.extend_from_slice(&cd);
        // EOCD
        zip.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_len.to_le_bytes());
        zip.extend_from_slice(&cd_off.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let entries = read_zip(&zip, 932).unwrap();
        assert_eq!(entries.len(), 1);
        #[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
        assert_eq!(entries[0].path, "セーブ/slot01.dat");

        // Traversal entry MUST be rejected.
        let evil = write_zip(&[ZipWriteEntry {
            path: "../escape.sav".into(),
            data: b"bad".to_vec(),
        }])
        .unwrap();
        assert!(read_zip(&evil, 932).is_err());
    }

    // spec: HOST-SAVE-7
    #[test]
    fn full_cg_import_strips_wrapper_skips_readme_and_aligns_to_tracked_profile() {
        let root = unique_dir("fullcg");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game.join("savedata/global.sav"), b"old-global").unwrap();

        let archive = write_zip(&[
            ZipWriteEntry {
                path: "【汉化组】全CG存档/savedata/global.sav".into(),
                data: b"full-cg-global".to_vec(),
            },
            ZipWriteEntry {
                path: "【汉化组】全CG存档/savedata/slot01.sav".into(),
                data: b"full-cg-slot01".to_vec(),
            },
            ZipWriteEntry {
                path: "【汉化组】全CG存档/说明.txt".into(),
                data: b"readme".to_vec(),
            },
            ZipWriteEntry {
                path: "【汉化组】全CG存档/cg.reg".into(),
                data: concat!(
                    "Windows Registry Editor Version 5.00\r\n\r\n",
                    "[HKEY_CURRENT_USER\\Software\\Brand\\Game]\r\n",
                    "\"CG\"=dword:00000001\r\n\r\n",
                    "[HKEY_CURRENT_USER\\Software\\Wine\\DllOverrides]\r\n",
                    "\"ddraw\"=\"native\"\r\n",
                )
                .as_bytes()
                .to_vec(),
            },
        ])
        .unwrap();

        let loaded = load_zip_bytes(&archive, 936).unwrap();
        assert_eq!(loaded.kind, ImportSourceKind::ExternalArchive);

        let mut profile = SaveProfile::default();
        profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "savedata".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["savedata/global.sav".into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });

        let plan = build_import_plan(
            &loaded,
            &PlanContext {
                profile: &profile,
                game_folder: &game,
                exe: "game_cn.exe",
                drive_c: &drive_c,
                program_files: None,
                work_key: Some("vndb:v17"),
                codepage: 936,
                override_target: None,
                override_strip_prefix: None,
            },
        )
        .unwrap();

        assert_eq!(plan.confidence, AlignmentConfidence::High);
        assert_eq!(plan.suggested_mode, ImportMode::Merge);
        assert_eq!(plan.target_anchor, Some(Anchor::GameDir));
        assert_eq!(plan.target_path.as_deref(), Some("savedata"));
        assert_eq!(plan.reg_files.len(), 1);
        assert!(!plan.reg_files[0].selected);
        assert_eq!(plan.reg_files[0].keys, vec![r"HKCU\Software\Brand\Game"]);
        assert_eq!(
            plan.reg_files[0].rejected_keys,
            vec![r"HKCU\Software\Wine\DllOverrides"]
        );
        let filtered = filter_safe_reg_bytes(&loaded.reg_files[&plan.reg_files[0].source_rel], 936);
        let filtered_text = decode_codepage(&filtered.safe_reg_bytes, 936);
        assert!(filtered_text.contains("Brand\\Game"));
        assert!(!filtered_text.contains("Wine"));

        let global = plan
            .entries
            .iter()
            .find(|e| e.dest_path == "savedata/global.sav")
            .unwrap();
        assert!(global.selected);
        assert!(global.will_overwrite);
        assert_eq!(global.existing_size, Some(10));

        let slot1 = plan
            .entries
            .iter()
            .find(|e| e.dest_path == "savedata/slot01.sav")
            .unwrap();
        assert!(slot1.selected);
        assert!(!slot1.will_overwrite);

        let readme = plan
            .entries
            .iter()
            .find(|e| e.source_rel.ends_with("说明.txt"))
            .unwrap();
        assert!(!readme.selected);
        assert_eq!(readme.skip_reason.as_deref(), Some("readme_or_note"));

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn hitode_package_remaps_jp_c_drive_hint_to_cn_game_dir_redirect() {
        let root = unique_dir("pkg-remap");
        let game = root.join("game_cn");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let payload = b"jp-save-data".to_vec();
        let manifest = PackageManifest {
            version: PACKAGE_VERSION,
            set_id: "set_jp".into(),
            set_name: "日文原版".into(),
            work_key: Some("vndb:v17".into()),
            game_title: "Demo".into(),
            created_at: 100,
            groups: vec![SnapshotGroup {
                group_id: "primary".into(),
                hint: GroupHint {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/Brand/Game".into(),
                    kind: LocationKind::Directory,
                },
                files: vec![SnapshotFile {
                    rel: "global.sav".into(),
                    sha256: sha256_hex(&payload),
                    size: payload.len() as u64,
                    mtime_ms: 100,
                }],
            }],
            registry_groups: vec![],
        };
        let mut bytes_map = BTreeMap::new();
        bytes_map.insert(("primary".into(), "global.sav".into()), payload);
        let zip_bytes = encode_hitode_package(&manifest, &bytes_map).unwrap();

        let loaded = load_zip_bytes(&zip_bytes, 936).unwrap();
        assert_eq!(loaded.kind, ImportSourceKind::HitodePackage);

        let mut cn_profile = SaveProfile::default();
        cn_profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "savedata".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["savedata/global.sav".into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });

        let plan = build_import_plan(
            &loaded,
            &PlanContext {
                profile: &cn_profile,
                game_folder: &game,
                exe: "game_cn.exe",
                drive_c: &drive_c,
                program_files: None,
                work_key: Some("vndb:v17"),
                codepage: 936,
                override_target: None,
                override_strip_prefix: None,
            },
        )
        .unwrap();

        assert_eq!(plan.target_anchor, Some(Anchor::GameDir));
        assert_eq!(plan.target_path.as_deref(), Some("savedata"));
        assert_eq!(plan.entries[0].dest_anchor, Anchor::GameDir);
        assert_eq!(plan.entries[0].dest_path, "savedata/global.sav");
        assert!(!plan.warnings.is_empty());

        let _ = fs::remove_dir_all(root);
    }
}
