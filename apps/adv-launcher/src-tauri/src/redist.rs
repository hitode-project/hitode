//! On-demand installation of components for Windows programs: Windows
//! redistributable DLLs that Wine does not ship (such as Microsoft's MFC
//! runtime), Wine Mono for .NET programs and the Win64 half of Wine.
//!
//! Each is fetched over HTTPS from its own publisher's hosts or chosen from a
//! local file. Of a redistributable installer, only the missing non-Wine DLLs
//! are extracted into the prefix's system directory on the host. Leaving Wine's
//! own CRT symlinks untouched keeps native-body identity bindings intact and
//! avoids running heavy Windows bootstrapper installers across macOS, iOS and
//! Android. The others are archives that [`components`] unpacks beside Wine.
pub(crate) mod archive;
pub(crate) mod components;
pub(crate) mod win64;

use components::Package;
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{
    DecompressorOxide, decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
};
use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_BUNDLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DLL_BYTES: usize = 32 * 1024 * 1024;
const MAX_CAB_DEPTH: usize = 3;
const CAB_SIGNATURE: &[u8; 8] = b"MSCF\0\0\0\0";

const MICROSOFT_HOSTS: &[&str] = &[
    "aka.ms",
    "download.visualstudio.microsoft.com",
    "download.microsoft.com",
    "visualstudio.microsoft.com",
];
const WINEHQ_HOSTS: &[&str] = &["dl.winehq.org"];
/// GitHub Releases, which redirect to a storage host.
const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// The published archive of `tools/wine/win64_dist.py pack-x64` and its
/// SHA-256. A build may name another one (docs/configuration.md).
const WINE_X64_URL: &str = match option_env!("HITODE_WINE_X64_URL") {
    Some(url) => url,
    None => {
        "https://github.com/hitode-project/hitode-wine/releases/download/wine-x64-11.0-1/hitode-wine-x64-11.0.tar.xz"
    }
};
const WINE_X64_SHA256: &str = match option_env!("HITODE_WINE_X64_SHA256") {
    Some(digest) => digest,
    None => "7662920ac2918088d47c3507174ca7543337b8506f7ede722eadc5b5fe20ffb6",
};

/// How often a download reports how far it is.
const REPORT_EVERY: Duration = Duration::from_millis(100);
/// What a download that the player stopped fails with.
const CANCELLED: &str = "cancelled";

/// How far the installation of a component is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "stage", rename_all = "camelCase")]
pub enum Progress {
    /// `total` is what the server announced, if it did.
    Download { bytes: u64, total: Option<u64> },
    /// Everything has arrived and is being checked and unpacked.
    Install,
}

/// What a download answers to: who watches it and who may stop it.
struct Watch<'a> {
    cancelled: &'a AtomicBool,
    report: &'a dyn Fn(Progress),
}

/// A runtime component the launcher can install.
#[derive(Clone, Copy, Debug)]
pub struct Component {
    pub id: &'static str,
    pub url: &'static str,
    /// The only hosts the download may come from, redirects included.
    hosts: &'static [&'static str],
    payload: Payload,
}

#[derive(Clone, Copy, Debug)]
enum Payload {
    Dlls(Dlls),
    /// An archive that must have this SHA-256 when downloaded.
    Archive(Package, &'static str),
}

/// The DLLs of a redistributable installer that are missing from Wine.
#[derive(Clone, Copy, Debug)]
pub struct Dlls {
    /// Lowercase DLL that must be present in an extracted bundle.
    pub required: &'static str,
    /// Lowercase filename prefixes extracted from installer cabinets.
    /// Trailing `_x86` suffixes inside Microsoft's VC++ cabinets are stripped.
    pub extract_prefixes: &'static [&'static str],
}

const COMPONENTS: &[Component] = &[
    Component {
        id: "vc140-mfc",
        url: "https://aka.ms/vs/17/release/vc_redist.x86.exe",
        hosts: MICROSOFT_HOSTS,
        payload: Payload::Dlls(Dlls {
            required: "mfc140u.dll",
            extract_prefixes: &["mfc140", "mfcm140"],
        }),
    },
    Component {
        id: "wine-mono",
        url: "https://dl.winehq.org/wine/wine-mono/10.4.1/wine-mono-10.4.1-x86.tar.xz",
        hosts: WINEHQ_HOSTS,
        payload: Payload::Archive(
            Package::Mono,
            "a16606ef0724202e6a6848ece6e0cbba64d11e2f11aefe744af1d93c6d9f99bb",
        ),
    },
    Component {
        id: "wine-x64",
        url: WINE_X64_URL,
        hosts: GITHUB_HOSTS,
        payload: Payload::Archive(Package::WineX64, WINE_X64_SHA256),
    },
];

pub fn component(id: &str) -> Option<&'static Component> {
    COMPONENTS.iter().find(|entry| entry.id == id)
}

impl Component {
    fn allows(&self, url: &reqwest::Url) -> bool {
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| self.hosts.contains(&host))
    }

    fn client(&self) -> Result<reqwest::blocking::Client, String> {
        let component = *self;
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            if !component.allows(attempt.url()) {
                return attempt.error("redirected outside the component's download hosts");
            }
            attempt.follow()
        });
        let builder = reqwest::blocking::Client::builder()
            // Of each read, not of the whole download.
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Hitode/", env!("CARGO_PKG_VERSION")))
            .redirect(policy);
        #[cfg(target_os = "android")]
        let builder = builder.tls_certs_only(crate::metadata::system_certificates()?);
        builder.build().map_err(|e| e.to_string())
    }

    fn request(&self) -> Result<reqwest::blocking::Response, String> {
        let url = reqwest::Url::parse(self.url).map_err(|e| e.to_string())?;
        if !self.allows(&url) {
            return Err("unsupported download host".into());
        }
        let response = self
            .client()?
            .get(url)
            .send()
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        if !self.allows(response.url()) {
            return Err("download ended outside the component's hosts".into());
        }
        Ok(response)
    }

    /// Downloads the component to `output`; returns its SHA-256.
    fn download(&self, limit: u64, output: impl Write, watch: &Watch) -> Result<String, String> {
        (watch.report)(Progress::Download {
            bytes: 0,
            total: None,
        });
        let response = self.request()?;
        let total = response.content_length();
        let digest = fetch(response, limit, total, output, watch)?;
        (watch.report)(Progress::Install);
        Ok(digest)
    }

    /// Downloads the component and installs it. Only the download can be
    /// stopped.
    fn install(&self, data: &Path, system: &Path, watch: &Watch) -> Result<Vec<String>, String> {
        match &self.payload {
            Payload::Dlls(dlls) => {
                let mut bundle = Vec::new();
                self.download(MAX_BUNDLE_BYTES as u64, &mut bundle, watch)?;
                install_from_bundle(dlls, &bundle, system)
            }
            Payload::Archive(package, digest) => {
                std::fs::create_dir_all(data.join(components::DIR)).map_err(|e| e.to_string())?;
                let path = components::download(data, self.id);
                let result = (|| {
                    let mut file = std::fs::File::options()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&path)
                        .map_err(|e| e.to_string())?;
                    let actual = self.download(MAX_ARCHIVE_BYTES, &mut file, watch)?;
                    if actual != *digest {
                        return Err(format!(
                            "the downloaded archive has an unexpected SHA-256: {actual}"
                        ));
                    }
                    file.rewind().map_err(|e| e.to_string())?;
                    package.install(data, file)
                })();
                let _ = std::fs::remove_file(&path);
                result
            }
        }
    }

    /// Installs the component from a file the player has.
    fn import(&self, source: &Path, data: &Path, system: &Path) -> Result<Vec<String>, String> {
        match &self.payload {
            Payload::Dlls(dlls) => import_from_path(dlls, source, system),
            Payload::Archive(package, _) => {
                // Opening a pipe would wait for its writer.
                let regular = |meta: std::io::Result<std::fs::Metadata>| {
                    let meta = meta.map_err(|e| e.to_string())?;
                    if !meta.is_file() {
                        return Err("the selection is not a file".to_owned());
                    }
                    if meta.len() > MAX_ARCHIVE_BYTES {
                        return Err("selected file is too large".into());
                    }
                    Ok(())
                };
                regular(std::fs::metadata(source))?;
                let file = std::fs::File::open(source).map_err(|e| e.to_string())?;
                regular(file.metadata())?;
                // It may still grow, so read no more than that.
                package.install(data, file.take(MAX_ARCHIVE_BYTES + 1))
            }
        }
    }
}

/// Writes at most `limit` bytes of `input` to `output`; returns their SHA-256.
/// `expected` is the length to report, which binds nothing.
fn fetch(
    input: impl Read,
    limit: u64,
    expected: Option<u64>,
    mut output: impl Write,
    watch: &Watch,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut input = input.take(limit + 1);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut total = 0;
    let mut reported: Option<Instant> = None;
    loop {
        if watch.cancelled.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        if reported.is_none_or(|at| at.elapsed() >= REPORT_EVERY) {
            reported = Some(Instant::now());
            (watch.report)(Progress::Download {
                bytes: total,
                total: expected,
            });
        }
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
        total += n as u64;
        if total > limit {
            return Err("the download is unexpectedly large".into());
        }
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
    }
    Ok(components::hex(&hash.finalize()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeArch {
    X86,
    X64,
    Other,
    NotPe,
}

fn pe_arch(bytes: &[u8]) -> PeArch {
    if bytes.len() < 0x40 || &bytes[..2] != b"MZ" {
        return PeArch::NotPe;
    }
    let pe_offset = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    if pe_offset
        .checked_add(24)
        .is_none_or(|end| end > bytes.len())
    {
        return PeArch::NotPe;
    }
    if &bytes[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return PeArch::NotPe;
    }
    match u16::from_le_bytes(bytes[pe_offset + 4..pe_offset + 6].try_into().unwrap()) {
        0x014c => PeArch::X86,
        0x8664 => PeArch::X64,
        _ => PeArch::Other,
    }
}

/// Normalizes an archive or file name into a safe lowercase `system32` DLL
/// name when it belongs to `component`. Rejects x64/arm64 variants and paths.
fn matching_dll_name(raw: &str, component: &Dlls) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?;
    let lower = base.to_ascii_lowercase();
    if lower.ends_with("_x64") || lower.ends_with("_arm64") {
        return None;
    }
    let normalized = lower.strip_suffix("_x86").unwrap_or(&lower);
    if !normalized.ends_with(".dll") {
        return None;
    }
    if normalized.contains("..")
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    if !component
        .extract_prefixes
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return None;
    }
    Some(normalized.to_owned())
}

// --- Minimal Microsoft Cabinet (NONE + MSZIP) reader ---

struct CabFolder {
    data_offset: usize,
    data_count: usize,
    compression: u16,
}

struct CabFile {
    name: String,
    folder: usize,
    offset: usize,
    size: usize,
}

struct Cabinet<'a> {
    data: &'a [u8],
    data_reserve: usize,
    folders: Vec<CabFolder>,
    files: Vec<CabFile>,
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn skip_cstr(bytes: &[u8], offset: usize) -> Option<usize> {
    let rel = bytes.get(offset..)?.iter().position(|&b| b == 0)?;
    offset.checked_add(rel + 1)
}

impl<'a> Cabinet<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < 36 || &data[..8] != CAB_SIGNATURE {
            return None;
        }
        let cab_size = read_u32(data, 8)? as usize;
        if cab_size < 36 || cab_size > data.len() {
            return None;
        }
        let data = &data[..cab_size];
        let files_offset = read_u32(data, 16)? as usize;
        let folder_count = read_u16(data, 26)? as usize;
        let file_count = read_u16(data, 28)? as usize;
        let flags = read_u16(data, 30)?;

        let mut cursor = 36usize;
        let mut folder_reserve = 0usize;
        let mut data_reserve = 0usize;
        if flags & 0x0004 != 0 {
            let header_reserve = read_u16(data, cursor)? as usize;
            folder_reserve = usize::from(*data.get(cursor + 2)?);
            data_reserve = usize::from(*data.get(cursor + 3)?);
            cursor = cursor.checked_add(4)?.checked_add(header_reserve)?;
        }
        if flags & 0x0001 != 0 {
            cursor = skip_cstr(data, cursor)?;
            cursor = skip_cstr(data, cursor)?;
        }
        if flags & 0x0002 != 0 {
            cursor = skip_cstr(data, cursor)?;
            cursor = skip_cstr(data, cursor)?;
        }

        let mut folders = Vec::with_capacity(folder_count);
        for _ in 0..folder_count {
            let data_offset = read_u32(data, cursor)? as usize;
            let data_count = read_u16(data, cursor + 4)? as usize;
            let compression = read_u16(data, cursor + 6)? & 0x000f;
            cursor = cursor.checked_add(8)?.checked_add(folder_reserve)?;
            folders.push(CabFolder {
                data_offset,
                data_count,
                compression,
            });
        }

        let mut files = Vec::with_capacity(file_count);
        let mut fcursor = files_offset;
        for _ in 0..file_count {
            let size = read_u32(data, fcursor)? as usize;
            let offset = read_u32(data, fcursor + 4)? as usize;
            let folder = read_u16(data, fcursor + 8)? as usize;
            let name_start = fcursor.checked_add(16)?;
            let name_end_incl = skip_cstr(data, name_start)?;
            let name = String::from_utf8_lossy(&data[name_start..name_end_incl - 1]).into_owned();
            fcursor = name_end_incl;
            if folder < folders.len() {
                files.push(CabFile {
                    name,
                    folder,
                    offset,
                    size,
                });
            }
        }

        Some(Self {
            data,
            data_reserve,
            folders,
            files,
        })
    }

    fn decompress_folder(&self, folder_index: usize, limit: usize) -> Result<Vec<u8>, String> {
        let folder = self
            .folders
            .get(folder_index)
            .ok_or("cabinet folder out of range")?;
        let mut cursor = folder.data_offset;
        let mut out = Vec::new();
        let mut window = vec![0u8; 65_536];
        let mut hist_len = 0usize;

        for _ in 0..folder.data_count {
            let cb_data = read_u16(self.data, cursor + 4).ok_or("truncated CFDATA")? as usize;
            let cb_uncomp = read_u16(self.data, cursor + 6).ok_or("truncated CFDATA")? as usize;
            let payload_start = cursor
                .checked_add(8)
                .and_then(|v| v.checked_add(self.data_reserve))
                .ok_or("CFDATA offset overflow")?;
            let payload_end = payload_start
                .checked_add(cb_data)
                .ok_or("CFDATA length overflow")?;
            let payload = self
                .data
                .get(payload_start..payload_end)
                .ok_or("truncated CFDATA payload")?;
            cursor = payload_end;

            if cb_uncomp > 32_768 || out.len().saturating_add(cb_uncomp) > limit {
                return Err("cabinet folder exceeds size limit".into());
            }

            match folder.compression {
                0 => {
                    if payload.len() < cb_uncomp {
                        return Err("truncated uncompressed CAB block".into());
                    }
                    out.extend_from_slice(&payload[..cb_uncomp]);
                }
                1 => {
                    if payload.len() < 2 || &payload[..2] != b"CK" {
                        return Err("invalid MSZIP block header".into());
                    }
                    let mut decompressor = DecompressorOxide::new();
                    let (status, _, written) = decompress(
                        &mut decompressor,
                        &payload[2..],
                        &mut window,
                        hist_len,
                        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
                    );
                    if status != TINFLStatus::Done || written != cb_uncomp {
                        return Err(format!("MSZIP decompression failed ({status:?})"));
                    }
                    out.extend_from_slice(&window[hist_len..hist_len + written]);
                    let end = hist_len + written;
                    let keep = end.min(32_768);
                    window.copy_within(end - keep..end, 0);
                    hist_len = keep;
                }
                kind => return Err(format!("unsupported CAB compression type {kind}")),
            }
        }
        Ok(out)
    }
}

fn extract_from_bundle(data: &[u8], component: &Dlls) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut extracted = BTreeMap::new();
    let mut offset = 0usize;
    while offset + 36 <= data.len() {
        let Some(rel) = data[offset..]
            .windows(CAB_SIGNATURE.len())
            .position(|window| window == CAB_SIGNATURE)
        else {
            break;
        };
        let pos = offset + rel;
        let Some(size) = read_u32(data, pos + 8).map(|n| n as usize) else {
            break;
        };
        if size >= 36 && pos.checked_add(size).is_some_and(|end| end <= data.len()) {
            let slice = &data[pos..pos + size];
            if extract_from_cabinet(slice, component, 0, &mut extracted)? {
                offset = pos + size;
                if extracted.contains_key(component.required) {
                    break;
                }
                continue;
            }
        }
        offset = pos + 4;
    }
    Ok(extracted)
}

fn extract_from_cabinet(
    slice: &[u8],
    component: &Dlls,
    depth: usize,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<bool, String> {
    let Some(cabinet) = Cabinet::parse(slice) else {
        return Ok(false);
    };

    // Pass 1: decompress only folders that directly contain matching DLLs.
    let mut matching_folders: Vec<usize> = cabinet
        .files
        .iter()
        .filter(|file| matching_dll_name(&file.name, component).is_some())
        .map(|file| file.folder)
        .collect();
    matching_folders.sort_unstable();
    matching_folders.dedup();

    let mut matched_here = false;
    for folder_idx in matching_folders {
        let stream = cabinet.decompress_folder(folder_idx, MAX_BUNDLE_BYTES)?;
        for file in cabinet.files.iter().filter(|f| f.folder == folder_idx) {
            let Some(dll_name) = matching_dll_name(&file.name, component) else {
                continue;
            };
            if file.size > MAX_DLL_BYTES {
                continue;
            }
            let Some(end) = file.offset.checked_add(file.size) else {
                continue;
            };
            let Some(bytes) = stream.get(file.offset..end) else {
                continue;
            };
            if pe_arch(bytes) == PeArch::X86 {
                out.insert(dll_name, bytes.to_vec());
                matched_here = true;
            }
        }
    }

    if matched_here || depth >= MAX_CAB_DEPTH || out.contains_key(component.required) {
        return Ok(true);
    }

    // Pass 2: inspect nested cabinets inside WiX Burn payloads (e.g. a0..a11).
    let mut nested = Vec::new();
    for folder_idx in 0..cabinet.folders.len() {
        let Ok(stream) = cabinet.decompress_folder(folder_idx, MAX_BUNDLE_BYTES) else {
            continue;
        };
        for file in cabinet.files.iter().filter(|f| f.folder == folder_idx) {
            if file.size < 36 || file.size > MAX_BUNDLE_BYTES {
                continue;
            }
            let Some(end) = file.offset.checked_add(file.size) else {
                continue;
            };
            let Some(bytes) = stream.get(file.offset..end) else {
                continue;
            };
            if bytes.starts_with(CAB_SIGNATURE) {
                nested.push(bytes.to_vec());
            }
        }
    }

    // Check inner cabinet headers first so matching payloads extract without
    // decompressing unrelated update cabinets.
    nested.sort_by_key(|buf| {
        let has_match = Cabinet::parse(buf).is_some_and(|inner| {
            inner
                .files
                .iter()
                .any(|entry| matching_dll_name(&entry.name, component).is_some())
        });
        !has_match
    });

    for buf in nested {
        extract_from_cabinet(&buf, component, depth + 1, out)?;
        if out.contains_key(component.required) {
            break;
        }
    }

    Ok(true)
}

fn install_files(system: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(system).map_err(|e| e.to_string())?;
    let pid = std::process::id();
    let mut installed = Vec::with_capacity(files.len());
    for (name, bytes) in files {
        let target = system.join(name);
        let temp = system.join(format!(".{name}.{pid}.tmp"));
        if let Err(error) = std::fs::write(&temp, bytes) {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("failed to write {name}: {error}"));
        }
        if let Err(error) = std::fs::rename(&temp, &target) {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("failed to install {name}: {error}"));
        }
        installed.push(name.clone());
    }
    Ok(installed)
}

pub fn install_from_bundle(
    component: &Dlls,
    bundle: &[u8],
    system: &Path,
) -> Result<Vec<String>, String> {
    let files = extract_from_bundle(bundle, component)?;
    if !files.contains_key(component.required) {
        return Err(format!(
            "installer does not contain 32-bit {}",
            component.required
        ));
    }
    install_files(system, &files)
}

pub fn import_from_path(
    component: &Dlls,
    source: &Path,
    system: &Path,
) -> Result<Vec<String>, String> {
    let meta = std::fs::metadata(source).map_err(|e| e.to_string())?;
    if meta.len() as usize > MAX_BUNDLE_BYTES {
        return Err("selected file is too large".into());
    }
    let bytes = std::fs::read(source).map_err(|e| e.to_string())?;
    let is_dll = source
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"));
    if is_dll {
        let raw_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("selected file has no name")?;
        let name = matching_dll_name(raw_name, component).ok_or_else(|| {
            format!(
                "expected 32-bit {} or vc_redist.x86.exe",
                component.required
            )
        })?;
        match pe_arch(&bytes) {
            PeArch::X86 => {}
            PeArch::X64 => {
                return Err(format!(
                    "{raw_name} is 64-bit; choose the 32-bit (x86) DLL or vc_redist.x86.exe"
                ));
            }
            PeArch::Other | PeArch::NotPe => {
                return Err(format!("{raw_name} is not a valid 32-bit Windows DLL"));
            }
        }
        let mut files = BTreeMap::new();
        files.insert(name, bytes);
        return install_files(system, &files);
    }
    install_from_bundle(component, &bytes, system)
}

/// Where 32-bit DLLs go. A win32 prefix from an earlier version takes them
/// from there when it next starts and becomes win64.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
fn system_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let drive = crate::drive::drive(app).map_err(|e| e.to_string())?;
    Ok(drive.join("windows/syswow64"))
}

/// Stops the download that runs. One at most does, as it holds the activity
/// lease.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
static STOP: AtomicBool = AtomicBool::new(false);

/// Whether component `id` is ready to use. Only the ones that are archives
/// can tell.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn runtime_component_installed(
    app: tauri::AppHandle,
    id: String,
) -> Result<bool, String> {
    use tauri::Manager;
    let Some(Component {
        payload: Payload::Archive(package, _),
        ..
    }) = component(&id)
    else {
        return Err(format!("unknown runtime component: {id}"));
    };
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(match package {
        Package::WineX64 => win64::for_launch(&data).is_some(),
        Package::Mono => package.version(&data).is_some(),
    })
}

/// Stops the download of a component; its installation then fails with
/// `cancelled`. One that is being unpacked already still finishes.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[tauri::command]
pub fn cancel_runtime_component() {
    STOP.store(true, Ordering::Release);
}

/// Downloads component `id` from its publisher and installs it: DLLs into the
/// prefix's system directory, others beside the bundled Wine.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn install_runtime_component(
    app: tauri::AppHandle,
    id: String,
    progress: tauri::ipc::Channel<Progress>,
) -> Result<Vec<String>, String> {
    use tauri::Manager;
    let component = component(&id).ok_or_else(|| format!("unknown runtime component: {id}"))?;
    let activity = app.state::<crate::game_storage::Activity>().acquire()?;
    STOP.store(false, Ordering::Release);
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let system = system_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        // The work goes on when its caller does not wait for it.
        let _activity = activity;
        let report = |step| {
            let _ = progress.send(step);
        };
        let watch = Watch {
            cancelled: &STOP,
            report: &report,
        };
        component.install(&data, &system, &watch)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Installs a runtime component from a local file: its archive, its installer
/// or, for a redistributable, one 32-bit `.dll`.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn import_runtime_component(
    app: tauri::AppHandle,
    id: String,
    path: String,
) -> Result<Vec<String>, String> {
    use tauri::Manager;
    let component = component(&id).ok_or_else(|| format!("unknown runtime component: {id}"))?;
    let activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let system = system_dir(&app)?;
    let source = std::path::PathBuf::from(path);
    tauri::async_runtime::spawn_blocking(move || {
        let _activity = activity;
        let imported = component.import(&source, &data, &system);
        #[cfg(mobile)]
        crate::settings::cleanup_rejected_pick(
            &data.join("files"),
            &source,
            cfg!(target_os = "ios"),
        );
        imported
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Removes an installed component. Prefixes keep their files, saves included.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn remove_runtime_component(app: tauri::AppHandle, id: String) -> Result<(), String> {
    use tauri::Manager;
    let Some(Component {
        payload: Payload::Archive(package, _),
        ..
    }) = component(&id)
    else {
        return Err(format!("not a removable runtime component: {id}"));
    };
    let activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _activity = activity;
        package.uninstall(&data).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::compress_to_vec;

    fn dlls(id: &str) -> &'static Dlls {
        match &component(id).unwrap().payload {
            Payload::Dlls(dlls) => dlls,
            Payload::Archive(..) => panic!("{id} is an archive"),
        }
    }

    fn fake_pe(machine: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x80];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        bytes[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
        bytes
    }

    /// Builds a valid MSZIP CAB (with header reserve bytes, as Microsoft's
    /// VC++ cabinets carry) for self-contained tests.
    fn build_mszip_cab(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut folder_stream = Vec::new();
        let mut file_offsets = Vec::with_capacity(entries.len());
        for (_, data) in entries {
            file_offsets.push(folder_stream.len() as u32);
            folder_stream.extend_from_slice(data);
        }

        let mut blocks: Vec<(Vec<u8>, u16)> = Vec::new();
        for chunk in folder_stream.chunks(32_768) {
            let mut payload = b"CK".to_vec();
            payload.extend_from_slice(&compress_to_vec(chunk, 6));
            blocks.push((payload, chunk.len() as u16));
        }
        if blocks.is_empty() {
            let mut payload = b"CK".to_vec();
            payload.extend_from_slice(&compress_to_vec(&[], 6));
            blocks.push((payload, 0));
        }

        let header_reserve = 20u16;
        let coff_files = 36 + 4 + header_reserve as u32 + 8;
        let mut file_table = Vec::new();
        for ((name, data), offset) in entries.iter().zip(file_offsets) {
            file_table.extend_from_slice(&(data.len() as u32).to_le_bytes());
            file_table.extend_from_slice(&offset.to_le_bytes());
            file_table.extend_from_slice(&0u16.to_le_bytes());
            file_table.extend_from_slice(&0u16.to_le_bytes());
            file_table.extend_from_slice(&0u16.to_le_bytes());
            file_table.extend_from_slice(&0u16.to_le_bytes());
            file_table.extend_from_slice(name.as_bytes());
            file_table.push(0);
        }
        let coff_data = coff_files + file_table.len() as u32;
        let mut data_section = Vec::new();
        for (payload, uncomp) in &blocks {
            data_section.extend_from_slice(&0u32.to_le_bytes());
            data_section.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            data_section.extend_from_slice(&uncomp.to_le_bytes());
            data_section.extend_from_slice(payload);
        }
        let total_size = coff_data + data_section.len() as u32;

        let mut cab = Vec::with_capacity(total_size as usize);
        cab.extend_from_slice(CAB_SIGNATURE);
        cab.extend_from_slice(&total_size.to_le_bytes());
        cab.extend_from_slice(&0u32.to_le_bytes());
        cab.extend_from_slice(&coff_files.to_le_bytes());
        cab.extend_from_slice(&0u32.to_le_bytes());
        cab.push(3);
        cab.push(1);
        cab.extend_from_slice(&1u16.to_le_bytes()); // cFolders
        cab.extend_from_slice(&(entries.len() as u16).to_le_bytes()); // cFiles
        cab.extend_from_slice(&0x0004u16.to_le_bytes()); // RESERVE_PRESENT
        cab.extend_from_slice(&0u16.to_le_bytes());
        cab.extend_from_slice(&0u16.to_le_bytes());
        cab.extend_from_slice(&header_reserve.to_le_bytes());
        cab.push(0);
        cab.push(0);
        cab.resize(cab.len() + header_reserve as usize, 0);
        // CFFOLDER
        cab.extend_from_slice(&coff_data.to_le_bytes());
        cab.extend_from_slice(&(blocks.len() as u16).to_le_bytes());
        cab.extend_from_slice(&1u16.to_le_bytes()); // MSZIP
        cab.extend_from_slice(&file_table);
        cab.extend_from_slice(&data_section);
        cab
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hitode-redist-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // spec: HOST-LIB-9
    #[test]
    fn extracts_only_x86_mfc_dlls_from_nested_bundle_without_touching_crt() {
        let vc140 = dlls("vc140-mfc");
        let mfc_u = fake_pe(0x014c);
        let mfc_chs = fake_pe(0x014c);
        let mfc_x64 = fake_pe(0x8664);
        let crt = fake_pe(0x014c);

        let inner_crt =
            build_mszip_cab(&[("vcruntime140.dll_x86", &crt), ("msvcp140.dll_x86", &crt)]);
        let inner_mfc = build_mszip_cab(&[
            ("mfc140u.dll_x86", &mfc_u),
            ("mfc140chs.dll_x86", &mfc_chs),
            ("mfc140u.dll_x64", &mfc_x64),
            ("../escape.dll_x86", &mfc_u),
        ]);
        let outer = build_mszip_cab(&[("a10", &inner_crt), ("a11", &inner_mfc)]);

        let mut bundle = fake_pe(0x014c);
        bundle.extend_from_slice(&outer);

        let root = temp_dir("nested");
        let system32 = root.join("system32");
        let installed = install_from_bundle(vc140, &bundle, &system32).unwrap();

        assert_eq!(installed, vec!["mfc140chs.dll", "mfc140u.dll"]);
        assert_eq!(std::fs::read(system32.join("mfc140u.dll")).unwrap(), mfc_u);
        assert_eq!(
            std::fs::read(system32.join("mfc140chs.dll")).unwrap(),
            mfc_chs
        );
        assert!(!system32.join("vcruntime140.dll").exists());
        assert!(!system32.join("msvcp140.dll").exists());
        assert!(!root.join("escape.dll").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    // spec: HOST-LIB-9
    #[test]
    fn local_dll_import_validates_name_and_architecture() {
        let vc140 = dlls("vc140-mfc");
        let root = temp_dir("local-dll");
        let system32 = root.join("system32");

        let x64_path = root.join("mfc140u.dll");
        std::fs::write(&x64_path, fake_pe(0x8664)).unwrap();
        let err = import_from_path(vc140, &x64_path, &system32).unwrap_err();
        assert!(err.contains("64-bit"), "{err}");

        let wrong_name = root.join("vcruntime140.dll");
        std::fs::write(&wrong_name, fake_pe(0x014c)).unwrap();
        assert!(import_from_path(vc140, &wrong_name, &system32).is_err());

        let x86_path = root.join("MFC140U.DLL");
        let x86_bytes = fake_pe(0x014c);
        std::fs::write(&x86_path, &x86_bytes).unwrap();
        let installed = import_from_path(vc140, &x86_path, &system32).unwrap();
        assert_eq!(installed, vec!["mfc140u.dll"]);
        assert_eq!(
            std::fs::read(system32.join("mfc140u.dll")).unwrap(),
            x86_bytes
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // spec: HOST-LIB-17
    #[test]
    fn each_component_downloads_over_https_from_its_own_publisher() {
        let mfc = "https://aka.ms/vs/17/release/vc_redist.x86.exe";
        let mono = "https://dl.winehq.org/wine/wine-mono/10.4.1/wine-mono-10.4.1-x86.tar.xz";
        let urls = [
            ("vc140-mfc", mfc),
            (
                "vc140-mfc",
                "https://download.visualstudio.microsoft.com/download/pr/test/VC_redist.x86.exe",
            ),
            ("wine-mono", mono),
            (
                "wine-x64",
                "https://github.com/a/b/releases/download/c/d.tar.xz",
            ),
            ("wine-x64", "https://objects.githubusercontent.com/d"),
            ("wine-x64", "https://release-assets.githubusercontent.com/d"),
            ("", "https://evil.example/vc_redist.x86.exe"),
            ("", "https://dl.winehq.org.evil.example/wine-mono.tar.xz"),
            ("", "https://github.com.evil.example/d"),
        ];
        for component in COMPONENTS {
            let url = reqwest::Url::parse(component.url).unwrap();
            assert!(component.allows(&url), "{url}");
            for (owner, url) in urls {
                let parsed = reqwest::Url::parse(url).unwrap();
                assert_eq!(component.allows(&parsed), owner == component.id, "{url}");
                let plain = reqwest::Url::parse(&url.replace("https:", "http:")).unwrap();
                assert!(!component.allows(&plain), "{plain}");
            }
            if let Payload::Archive(package, digest) = component.payload {
                assert_eq!(package.id(), component.id);
                assert_eq!(digest.len(), 64);
                assert!(
                    digest
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                );
            }
        }
    }

    static NEVER: AtomicBool = AtomicBool::new(false);
    const UNWATCHED: Watch = Watch {
        cancelled: &NEVER,
        report: &|_| {},
    };

    // spec: HOST-LIB-17
    #[test]
    fn a_download_reports_its_progress_and_can_be_stopped() {
        let seen = std::cell::RefCell::new(Vec::new());
        let cancelled = AtomicBool::new(false);
        let report = |step| {
            seen.borrow_mut().push(step);
            cancelled.store(true, Ordering::Release);
        };
        let watch = Watch {
            cancelled: &cancelled,
            report: &report,
        };
        // The player stops it at the first report, so the rest never arrives.
        let mut out = Vec::new();
        let input = std::io::repeat(7).take(1 << 20);
        let error = fetch(input, 1 << 20, Some(1 << 20), &mut out, &watch).unwrap_err();
        assert_eq!(error, CANCELLED);
        assert!(!out.is_empty() && out.len() < 1 << 20);
        let first = Progress::Download {
            bytes: 0,
            total: Some(1 << 20),
        };
        assert_eq!(*seen.borrow(), [first]);
        assert_eq!(
            serde_json::to_string(&[first, Progress::Install]).unwrap(),
            r#"[{"stage":"download","bytes":0,"total":1048576},{"stage":"install"}]"#
        );
    }

    // spec: HOST-LIB-17
    #[test]
    fn a_download_is_bounded_and_hashed() {
        let mut out = Vec::new();
        assert_eq!(
            fetch(&b"abc"[..], 3, None, &mut out, &UNWATCHED).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(out, b"abc");
        assert!(fetch(&b"abcd"[..], 3, None, &mut Vec::new(), &UNWATCHED).is_err());
    }

    // spec: HOST-LIB-17
    #[test]
    fn an_archive_is_only_read_from_a_regular_file() {
        let data = temp_dir("irregular");
        let mono = component("wine-mono").unwrap();
        // Nothing writes to the pipe: opening it would never return.
        let pipe = data.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        for source in [&pipe, &data, std::path::Path::new("/dev/zero")] {
            let error = mono.import(source, &data, &data).unwrap_err();
            assert!(error.contains("not a file"), "{error}");
        }
        let large = data.join("large.tar.xz");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
        let error = mono.import(&large, &data, &data).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// Set to a folder with the published archives to check them as well.
    #[test]
    #[ignore = "needs HITODE_COMPONENT_ARCHIVES, a folder with the real archives"]
    fn published_archives_install() {
        let folder = std::path::PathBuf::from(std::env::var("HITODE_COMPONENT_ARCHIVES").unwrap());
        let data = temp_dir("published");
        for component in COMPONENTS {
            let Payload::Archive(package, digest) = component.payload else {
                continue;
            };
            let source = folder.join(component.url.rsplit('/').next().unwrap());
            let file = std::fs::File::open(&source).unwrap();
            let actual = fetch(file, MAX_ARCHIVE_BYTES, None, std::io::sink(), &UNWATCHED).unwrap();
            assert_eq!(actual, digest, "{}", component.id);
            let start = std::time::Instant::now();
            component.import(&source, &data, &data).unwrap();
            eprintln!("{}: {:?}", component.id, start.elapsed());
            assert!(package.version(&data).is_some());
        }
        eprintln!("{:?}", components::installed(&data).unwrap());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn decompresses_multi_block_mszip_folder_over_32kib() {
        let vc140 = dlls("vc140-mfc");
        let mut big_pe = fake_pe(0x014c);
        // Span two 32 KiB MSZIP blocks to exercise sliding-window carry-over.
        for i in 0..40_000u32 {
            big_pe.push((i.wrapping_mul(31) & 0xff) as u8);
        }
        let cab = build_mszip_cab(&[("mfc140u.dll_x86", &big_pe)]);
        let root = temp_dir("multiblock");
        let system32 = root.join("system32");
        let installed = install_from_bundle(vc140, &cab, &system32).unwrap();
        assert_eq!(installed, vec!["mfc140u.dll"]);
        assert_eq!(std::fs::read(system32.join("mfc140u.dll")).unwrap(), big_pe);
        let _ = std::fs::remove_dir_all(&root);
    }
}
