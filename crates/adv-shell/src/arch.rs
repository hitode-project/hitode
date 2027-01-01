//! Guest PE32 vs PE32+ architecture classification and shell launch routing.
//!
//! Reads only the bounded PE header window and section table so executables with
//! large appended game archives are inspected without mapping the full file.
//! Header validation mirrors `adv_pe::Pe::parse_headers` (PE32 / x86) and
//! `adv_pe::Pe64Headers::parse` (PE32+ / AMD64).

use std::collections::BTreeMap;
use std::fmt;
#[cfg(not(host_view))]
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
#[cfg(host_view)]
use std::path::PathBuf;

use crate::{Options, Program, ProgramImage};

const MACHINE_I386: u16 = 0x014c;
const MACHINE_AMD64: u16 = 0x8664;
const MAGIC_PE32: u16 = 0x010b;
const MAGIC_PE32_PLUS: u16 = 0x020b;
const FILE_FLAG_DLL: u16 = 0x2000;
const PE32_FIXED_OPTIONAL_SIZE: usize = 96;
const PE32_PLUS_FIXED_OPTIONAL_SIZE: usize = 112;
/// `IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR`.
const CLR_DIRECTORY: usize = 14;
const PE32_MAX_IMAGE_SIZE: u32 = 0x4000_0000;
const INITIAL_HEADER_READ: usize = 64 * 1024;
/// Upper bound on the PE NT header + optional header + section table span read from disk.
const MAX_HEADER_SPAN: usize = 1024 * 1024;

/// Guest executable architecture recognized by the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuestArch {
    /// 32-bit x86 PE32 (`IMAGE_FILE_MACHINE_I386`, optional header magic `0x010b`).
    X86,
    /// 64-bit AMD64 PE32+ (`IMAGE_FILE_MACHINE_AMD64`, optional header magic `0x020b`).
    Amd64,
}

impl GuestArch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::Amd64 => "amd64",
        }
    }

    pub const fn pe_format(self) -> &'static str {
        match self {
            Self::X86 => "PE32",
            Self::Amd64 => "PE32+",
        }
    }

    pub const fn machine(self) -> u16 {
        match self {
            Self::X86 => MACHINE_I386,
            Self::Amd64 => MACHINE_AMD64,
        }
    }

    pub const fn optional_magic(self) -> u16 {
        match self {
            Self::X86 => MAGIC_PE32,
            Self::Amd64 => MAGIC_PE32_PLUS,
        }
    }
}

impl fmt::Display for GuestArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X86 => f.write_str("x86 (PE32)"),
            Self::Amd64 => f.write_str("AMD64 (PE32+)"),
        }
    }
}

/// Windows subsystem declared in the PE optional header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeSubsystem {
    Gui,
    Cui,
    Other(u16),
}

impl PeSubsystem {
    const fn from_raw(raw: u16) -> Self {
        match raw {
            2 => Self::Gui,
            3 => Self::Cui,
            other => Self::Other(other),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Cui => "cui",
            Self::Other(_) => "other",
        }
    }
}

impl fmt::Display for PeSubsystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gui => f.write_str("gui"),
            Self::Cui => f.write_str("cui"),
            Self::Other(code) => write!(f, "other({code})"),
        }
    }
}

/// Parsed PE32 or PE32+ header metadata for launch diagnostics and routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeMetadata {
    pub arch: GuestArch,
    pub machine: u16,
    pub optional_magic: u16,
    pub characteristics: u16,
    pub subsystem: PeSubsystem,
    pub image_base: u64,
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub sections: u16,
    pub is_dll: bool,
    /// The image names a CLR header, so it starts on the .NET runtime.
    pub dotnet: bool,
}

impl PeMetadata {
    /// Path-free diagnostic summary suitable for errors and anonymous reports.
    pub fn diagnostic_summary(&self) -> String {
        format!(
            "arch={}, format={}, machine={:#06x}, magic={:#06x}, subsystem={}, image_base={:#x}, image_size={:#x}, sections={}",
            self.arch.as_str(),
            self.arch.pe_format(),
            self.machine,
            self.optional_magic,
            self.subsystem,
            self.image_base,
            self.size_of_image,
            self.sections,
        )
    }
}

/// Why a file could not be classified as a supported x86 or AMD64 PE image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeInspectionError {
    /// Input lacks a valid DOS `MZ` stub or `PE\0\0` signature.
    NotPe,
    /// Valid PE header targeting an architecture Hitode does not execute.
    UnsupportedMachine {
        machine: u16,
        optional_magic: Option<u16>,
    },
    /// Truncated or internally inconsistent PE32 / PE32+ headers.
    Malformed(String),
}

impl fmt::Display for PeInspectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPe => f.write_str("not a PE executable"),
            Self::UnsupportedMachine {
                machine,
                optional_magic: _,
            } => write!(
                f,
                "unsupported PE architecture {} (machine {machine:#06x})",
                machine_name(*machine)
            ),
            Self::Malformed(reason) => write!(f, "malformed PE header: {reason}"),
        }
    }
}

impl std::error::Error for PeInspectionError {}

/// Routing decision for a shell launch target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetRoute {
    /// 32-bit x86 PE32 executable (or script / guest disc path handled by the Win32 session).
    Win32(Option<PeMetadata>),
    /// 64-bit AMD64 PE32+ executable destined for the Win64 session.
    Win64(PeMetadata),
}

pub(crate) fn machine_name(machine: u16) -> &'static str {
    match machine {
        MACHINE_I386 => "x86",
        MACHINE_AMD64 => "AMD64",
        0xaa64 => "ARM64",
        0x01c0 | 0x01c4 => "ARM",
        0x0200 => "IA-64",
        0x5032 => "RISC-V 32",
        0x5064 => "RISC-V 64",
        _ => "unknown",
    }
}

fn le16(bytes: &[u8], off: usize) -> Option<u16> {
    bytes
        .get(off..off.checked_add(2)?)
        .and_then(|chunk| chunk.try_into().ok())
        .map(u16::from_le_bytes)
}

fn le32(bytes: &[u8], off: usize) -> Option<u32> {
    bytes
        .get(off..off.checked_add(4)?)
        .and_then(|chunk| chunk.try_into().ok())
        .map(u32::from_le_bytes)
}

fn le64(bytes: &[u8], off: usize) -> Option<u64> {
    bytes
        .get(off..off.checked_add(8)?)
        .and_then(|chunk| chunk.try_into().ok())
        .map(u64::from_le_bytes)
}

/// Classifies a PE image from its header bytes as x86 PE32 or AMD64 PE32+.
pub fn inspect_pe_bytes(bytes: &[u8]) -> Result<PeMetadata, PeInspectionError> {
    if bytes.get(0..2) != Some(b"MZ") {
        return Err(PeInspectionError::NotPe);
    }
    let nt = le32(bytes, 0x3c).ok_or(PeInspectionError::NotPe)? as usize;
    let nt_bytes = bytes.get(nt..).ok_or(PeInspectionError::NotPe)?;
    inspect_pe_from_nt(nt_bytes)
}

fn inspect_pe_from_nt(bytes: &[u8]) -> Result<PeMetadata, PeInspectionError> {
    const OPTIONAL_START: usize = 24;
    let coff = bytes
        .get(..OPTIONAL_START)
        .ok_or(PeInspectionError::NotPe)?;
    if &coff[..4] != b"PE\0\0" {
        return Err(PeInspectionError::NotPe);
    }

    let machine = le16(coff, 4).ok_or(PeInspectionError::NotPe)?;
    let sections = le16(coff, 6).ok_or(PeInspectionError::NotPe)?;
    let optional_size = le16(coff, 20).ok_or(PeInspectionError::NotPe)? as usize;
    let characteristics = le16(coff, 22).ok_or(PeInspectionError::NotPe)?;
    let optional_magic = (optional_size >= 2)
        .then(|| le16(bytes, OPTIONAL_START))
        .flatten();

    match machine {
        MACHINE_I386 => {
            let opt_end = OPTIONAL_START
                .checked_add(optional_size)
                .ok_or_else(|| PeInspectionError::Malformed("optional header overflows".into()))?;
            let oh = bytes
                .get(OPTIONAL_START..)
                .filter(|oh| oh.len() >= PE32_FIXED_OPTIONAL_SIZE)
                .ok_or_else(|| {
                    PeInspectionError::Malformed("PE32 optional header truncated".into())
                })?;
            let magic = le16(oh, 0).ok_or_else(|| {
                PeInspectionError::Malformed("PE32 optional header truncated".into())
            })?;
            if magic != MAGIC_PE32 {
                return Err(PeInspectionError::Malformed(format!(
                    "x86 COFF machine {machine:#06x} does not match optional header magic {magic:#06x}"
                )));
            }
            let entry_rva = le32(oh, 16).ok_or_else(|| {
                PeInspectionError::Malformed("PE32 optional header truncated".into())
            })?;
            let image_base = u64::from(le32(oh, 28).ok_or_else(|| {
                PeInspectionError::Malformed("PE32 optional header truncated".into())
            })?);
            let size_of_image = le32(oh, 56).ok_or_else(|| {
                PeInspectionError::Malformed("PE32 optional header truncated".into())
            })?;
            let subsystem = le16(oh, 68).ok_or_else(|| {
                PeInspectionError::Malformed("PE32 optional header truncated".into())
            })?;
            if size_of_image == 0 || size_of_image > PE32_MAX_IMAGE_SIZE {
                return Err(PeInspectionError::Malformed(format!(
                    "invalid PE32 SizeOfImage {size_of_image:#x}"
                )));
            }
            validate_section_table(bytes, opt_end, sections)?;
            Ok(PeMetadata {
                arch: GuestArch::X86,
                machine,
                optional_magic: magic,
                characteristics,
                subsystem: PeSubsystem::from_raw(subsystem),
                image_base,
                entry_rva,
                size_of_image,
                sections,
                is_dll: characteristics & FILE_FLAG_DLL != 0,
                dotnet: has_clr_header(oh, PE32_FIXED_OPTIONAL_SIZE),
            })
        }
        MACHINE_AMD64 => {
            let opt_end = OPTIONAL_START
                .checked_add(optional_size)
                .ok_or_else(|| PeInspectionError::Malformed("optional header overflows".into()))?;
            let oh = bytes
                .get(OPTIONAL_START..opt_end)
                .filter(|oh| oh.len() >= PE32_PLUS_FIXED_OPTIONAL_SIZE)
                .ok_or_else(|| {
                    PeInspectionError::Malformed("PE32+ optional header truncated".into())
                })?;
            let magic = le16(oh, 0).ok_or_else(|| {
                PeInspectionError::Malformed("PE32+ optional header truncated".into())
            })?;
            if magic != MAGIC_PE32_PLUS {
                return Err(PeInspectionError::Malformed(format!(
                    "AMD64 COFF machine {machine:#06x} does not match optional header magic {magic:#06x}"
                )));
            }
            let entry_rva = le32(oh, 16).ok_or_else(|| {
                PeInspectionError::Malformed("PE32+ optional header truncated".into())
            })?;
            let image_base = le64(oh, 24).ok_or_else(|| {
                PeInspectionError::Malformed("PE32+ optional header truncated".into())
            })?;
            let size_of_image = le32(oh, 56).ok_or_else(|| {
                PeInspectionError::Malformed("PE32+ optional header truncated".into())
            })?;
            let subsystem = le16(oh, 68).ok_or_else(|| {
                PeInspectionError::Malformed("PE32+ optional header truncated".into())
            })?;
            if size_of_image == 0 || image_base.checked_add(u64::from(size_of_image)).is_none() {
                return Err(PeInspectionError::Malformed(
                    "invalid PE32+ image range".into(),
                ));
            }
            validate_section_table(bytes, opt_end, sections)?;
            Ok(PeMetadata {
                arch: GuestArch::Amd64,
                machine,
                optional_magic: magic,
                characteristics,
                subsystem: PeSubsystem::from_raw(subsystem),
                image_base,
                entry_rva,
                size_of_image,
                sections,
                is_dll: characteristics & FILE_FLAG_DLL != 0,
                dotnet: has_clr_header(oh, PE32_PLUS_FIXED_OPTIONAL_SIZE),
            })
        }
        other => Err(PeInspectionError::UnsupportedMachine {
            machine: other,
            optional_magic,
        }),
    }
}

/// Whether the optional header `oh`, whose data directories start at `dirs`,
/// has a CLR header entry.
fn has_clr_header(oh: &[u8], dirs: usize) -> bool {
    le32(oh, dirs - 4).is_some_and(|count| count as usize > CLR_DIRECTORY)
        && le32(oh, dirs + CLR_DIRECTORY * 8).is_some_and(|rva| rva != 0)
}

fn validate_section_table(
    bytes: &[u8],
    table_start: usize,
    sections: u16,
) -> Result<(), PeInspectionError> {
    let table_len = usize::from(sections)
        .checked_mul(40)
        .ok_or_else(|| PeInspectionError::Malformed("section table range overflows".into()))?;
    let table_end = table_start
        .checked_add(table_len)
        .ok_or_else(|| PeInspectionError::Malformed("section table range overflows".into()))?;
    if sections > 0 && bytes.get(table_start..table_end).is_none() {
        return Err(PeInspectionError::Malformed(
            "section table truncated".into(),
        ));
    }
    Ok(())
}

/// Inspects a host executable file's PE headers without loading appended payloads.
///
/// For typical images whose NT headers and section table fit within the initial
/// 64 KiB read, no additional seek is required. When `e_lfanew` or the section
/// table extends past that window, seeks directly to `e_lfanew`, reads the 24-byte
/// PE signature + COFF header first, computes the exact optional-header + section
/// table span, and reads only those required bytes.
pub fn inspect_pe_file(path: &Path) -> std::io::Result<Result<PeMetadata, PeInspectionError>> {
    #[cfg(host_view)]
    let file = adv_runtime::wine::session::open_system_file(path)?;
    #[cfg(not(host_view))]
    let file = File::open(path)?;
    inspect_pe(file)
}

fn inspect_pe(
    mut file: impl Read + Seek,
) -> std::io::Result<Result<PeMetadata, PeInspectionError>> {
    let mut buffer = Vec::new();
    (&mut file)
        .take(INITIAL_HEADER_READ as u64)
        .read_to_end(&mut buffer)?;
    if buffer.get(0..2) != Some(b"MZ") {
        return Ok(Err(PeInspectionError::NotPe));
    }
    let Some(nt) = le32(&buffer, 0x3c).map(u64::from) else {
        return Ok(Err(PeInspectionError::NotPe));
    };

    // Fast path: NT signature, COFF header, optional header and section table all fit in `buffer`.
    if let Ok(nt_usize) = usize::try_from(nt)
        && let Some(nt_slice) = buffer.get(nt_usize..)
        && let Some(span) = nt_header_span(nt_slice)
        && span <= nt_slice.len()
    {
        return Ok(inspect_pe_from_nt(nt_slice));
    }

    // Slow path for large `e_lfanew` or large section tables: read the exact 24-byte
    // PE signature + COFF header at `e_lfanew`, compute the exact required span, and
    // read only `[e_lfanew .. e_lfanew + span)` without allocating the DOS stub gap.
    file.seek(SeekFrom::Start(nt))?;
    let mut coff = [0u8; 24];
    match file.read_exact(&mut coff) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok(Err(PeInspectionError::NotPe));
        }
        Err(err) => return Err(err),
    }
    if &coff[..4] != b"PE\0\0" {
        return Ok(Err(PeInspectionError::NotPe));
    }
    let Some(span) = nt_header_span(&coff) else {
        return Ok(Err(PeInspectionError::Malformed(
            "PE header range overflows".into(),
        )));
    };
    if span > MAX_HEADER_SPAN {
        return Ok(Err(PeInspectionError::Malformed(format!(
            "PE header span {span:#x} exceeds inspection limit"
        ))));
    }
    let mut nt_buf = Vec::with_capacity(span);
    nt_buf.extend_from_slice(&coff);
    let remaining = span - coff.len();
    (&mut file)
        .take(remaining as u64)
        .read_to_end(&mut nt_buf)?;
    Ok(inspect_pe_from_nt(&nt_buf))
}

fn nt_header_span(coff: &[u8]) -> Option<usize> {
    if coff.len() < 24 || &coff[..4] != b"PE\0\0" {
        return None;
    }
    let machine = le16(coff, 4)?;
    let sections = usize::from(le16(coff, 6)?);
    let optional_size = usize::from(le16(coff, 20)?);
    let section_end = 24usize
        .checked_add(optional_size)?
        .checked_add(sections.checked_mul(40)?)?;
    // Match `Pe::parse_headers`'s tolerance for short declared PE32 optional headers
    // whose physical bytes still hold the 96-byte fixed optional header.
    let min_optional = if machine == MACHINE_I386 {
        24 + PE32_FIXED_OPTIONAL_SIZE
    } else {
        24
    };
    Some(section_end.max(min_optional))
}

fn is_shell_script(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

pub(crate) fn host_target_path(options: &Options) -> Option<&Path> {
    match &options.program {
        Some(program) => match &program.image {
            ProgramImage::Host(path) if !is_shell_script(path) => Some(path.as_path()),
            ProgramImage::Host(_) | ProgramImage::Guest(_) => None,
        },
        None => options.exe.as_deref(),
    }
}

/// The host file of a program on a drive other than a disc: on drive C:, or
/// beside the game when its path is relative. Names match in any case.
#[cfg(host_view)]
fn guest_host_path(options: &Options, path: &str) -> Option<PathBuf> {
    match path.get(..3) {
        Some(drive) if drive.eq_ignore_ascii_case(r"C:\") => {
            let prefix = match &options.wine_prefix {
                Some(prefix) => prefix.clone(),
                None => options
                    .data_dir
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join("wine"),
            };
            let drive = options
                .wine_drive
                .clone()
                .unwrap_or_else(|| prefix.join("drive_c"));
            adv_runtime::wine::session::resolve_guest_c_path(
                &prefix,
                &drive,
                options.install_dir.as_deref(),
                &path[3..],
            )
        }
        _ if path.contains(':') || path.starts_with('\\') => None,
        _ => {
            let mut found = options.exe.as_ref()?.parent()?.to_owned();
            for part in path.split('\\').filter(|part| !part.is_empty()) {
                found = adv_runtime::wine::session::find_ci_child(&found, part)?;
            }
            Some(found)
        }
    }
}

/// Reads the headers of a program that the guest names, such as a disc's setup.
#[cfg(host_view)]
fn inspect_guest(options: &Options, path: &str) -> Option<PeMetadata> {
    let disc = path.as_bytes().get(1) == Some(&b':');
    let image = options.cdroms.iter().find(|(letter, _)| {
        disc && path.starts_with(|first: char| first.eq_ignore_ascii_case(letter))
    });
    let inspected = match image {
        Some((letter, image)) => {
            let letter = letter.to_ascii_uppercase();
            let disc = adv_runtime::disc::Disc::open(image, letter).ok()?;
            inspect_pe(disc.file(path).ok()?)
        }
        None => inspect_pe_file(&guest_host_path(options, path)?),
    };
    inspected.ok()?.ok()
}

#[cfg(not(host_view))]
fn inspect_guest(_: &Options, _: &str) -> Option<PeMetadata> {
    None
}

/// Classifies the executable configured in `options` and selects the session route.
///
/// Missing files and batch scripts remain on the existing Win32 path so their
/// error handling and `cmd.exe` behavior stay unchanged. So does every guest
/// path but that of a 64-bit program: the guest's loader reports the others.
pub fn route_target(options: &Options) -> Result<TargetRoute, String> {
    let Some(path) = host_target_path(options) else {
        return Ok(match inspect_target_pe(options) {
            Some(meta) if meta.arch == GuestArch::Amd64 && !meta.is_dll => TargetRoute::Win64(meta),
            _ => TargetRoute::Win32(None),
        });
    };
    let inspection = match inspect_pe_file(path) {
        Ok(result) => result,
        Err(_) => return Ok(TargetRoute::Win32(None)),
    };
    match inspection {
        Ok(meta) if meta.is_dll => Err(format!(
            "cannot launch DLL image ({}): expected an executable (.exe), not a dynamic library",
            meta.diagnostic_summary()
        )),
        Ok(meta) => match meta.arch {
            GuestArch::X86 => Ok(TargetRoute::Win32(Some(meta))),
            GuestArch::Amd64 => Ok(TargetRoute::Win64(meta)),
        },
        Err(PeInspectionError::NotPe) => Ok(TargetRoute::Win32(None)),
        Err(PeInspectionError::UnsupportedMachine { machine, .. }) => Err(format!(
            "unsupported PE architecture {} (machine {machine:#06x}): Hitode supports x86 (PE32) and AMD64 (PE32+) executables",
            machine_name(machine)
        )),
        Err(PeInspectionError::Malformed(reason)) => {
            Err(format!("malformed PE executable: {reason}"))
        }
    }
}

/// Best-effort PE metadata inspection of the configured launch target for diagnostics and reports.
pub(crate) fn inspect_target_pe(options: &Options) -> Option<PeMetadata> {
    if let Some(Program {
        image: ProgramImage::Guest(path),
        ..
    }) = &options.program
    {
        return inspect_guest(options, path);
    }
    inspect_pe_file(host_target_path(options)?).ok()?.ok()
}

/// The architecture of the program that `options` start; None when its file
/// does not tell.
pub fn launch_arch(options: &Options) -> Option<GuestArch> {
    inspect_target_pe(options).map(|meta| meta.arch)
}

/// Whether the program that `options` start needs the .NET runtime and the
/// session would find no Wine Mono. An unreadable file does not tell.
#[cfg(host_view)]
pub fn lacks_dotnet(options: &Options) -> bool {
    if !inspect_target_pe(options).is_some_and(|meta| meta.dotnet) {
        return false;
    }
    let drive = options.wine_drive.clone().or_else(|| {
        let prefix = options.wine_prefix.as_ref()?;
        Some(prefix.join("drive_c"))
    });
    adv_runtime::wine::session::mono_runtime(
        options.mono_dir.as_deref(),
        options.wine.as_deref(),
        drive.as_deref(),
    )
    .is_none()
}

/// Relative path of the Wine64 distribution manifest generated by `tools/wine/win64_dist.py`.
pub const WIN64_DIST_MANIFEST_PATH: &str = "share/hitode/win64-dist.json";
const WIN64_DIST_MANIFEST_FALLBACK: &str = "win64-dist.json";
const MAX_WIN64_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 32;

const MANIFEST_REQUIRED_DIRS: [(&str, &[&str]); 6] = [
    (
        "lib/wine/x86_64-windows",
        &["ntdll.dll", "kernel32.dll", "kernelbase.dll", "win32u.dll"],
    ),
    (
        "lib/wine/i386-windows",
        &[
            "ntdll.dll",
            "apisetschema.dll",
            "wineboot.exe",
            "kernel32.dll",
            "kernelbase.dll",
            "win32u.dll",
        ],
    ),
    ("lib/wine/x86_64-unix", &["ntdll.so", "win32u.so"]),
    (
        "lib/wine/i386-unix",
        &["ntdll.so", "win32u.so", "ws2_32.so"],
    ),
    ("share/wine/nls", &["l_intl.nls", "locale.nls"]),
    (
        "share/hitode/prefix",
        &["system.reg", "user.reg", "userdef.reg", "links.tsv"],
    ),
];

/// Validates that `dist` provides both `x86_64-windows` and `i386-windows`
/// Wine modules required to launch a PE32+ executable on a unified Win64+WoW64
/// installation. When a Wine64 distribution manifest (`share/hitode/win64-dist.json`
/// or `win64-dist.json`) is present, strictly parses the manifest JSON, rejects
/// template-free or non-unified declarations, and verifies real directories and
/// regular files (no symlinks) for all required Win64/WoW64/Unix/NLS/prefix
/// startup resources. Error messages stay path-free for safe diagnostics and reports.
pub fn check_win64_wine_dist(dist: &Path, meta: &PeMetadata) -> Result<(), String> {
    let has_win64 = dist.join("lib/wine/x86_64-windows/ntdll.dll").is_file();
    let has_i386 = dist.join("lib/wine/i386-windows/ntdll.dll").is_file();
    if !(has_win64 && has_i386) {
        return Err(win64_dist_error(meta, has_i386 && !has_win64));
    }
    if let Some(manifest_rel) = inspect_win64_manifest(dist, meta)? {
        for (dir_rel, required_files) in MANIFEST_REQUIRED_DIRS {
            verify_real_dir_chain(dist, dir_rel, manifest_rel, meta)?;
            let dir_path = dist.join(dir_rel);
            let mut missing = Vec::new();
            let mut non_regular = Vec::new();
            for &name in required_files {
                match std::fs::symlink_metadata(dir_path.join(name)) {
                    Ok(file_meta) if file_meta.file_type().is_file() => {}
                    Ok(_) => non_regular.push(name),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => missing.push(name),
                    Err(_) => non_regular.push(name),
                }
            }
            if !non_regular.is_empty() {
                return Err(format!(
                    "AMD64 (PE32+) executable ({}) requires regular files under {dir_rel} in this unified Win64+WoW64 Wine distribution (invalid or symlinked {} required by {manifest_rel})",
                    meta.diagnostic_summary(),
                    non_regular.join(", ")
                ));
            }
            if !missing.is_empty() {
                return Err(format!(
                    "AMD64 (PE32+) executable ({}) requires {dir_rel} modules in this unified Win64+WoW64 Wine distribution (missing {} required by {manifest_rel})",
                    meta.diagnostic_summary(),
                    missing.join(", ")
                ));
            }
        }
    }
    Ok(())
}

fn verify_real_dir_chain(
    dist: &Path,
    dir_rel: &str,
    manifest_rel: &str,
    meta: &PeMetadata,
) -> Result<(), String> {
    let mut cursor = dist.to_path_buf();
    let mut built = String::new();
    for component in dir_rel.split('/') {
        cursor.push(component);
        if !built.is_empty() {
            built.push('/');
        }
        built.push_str(component);
        match std::fs::symlink_metadata(&cursor) {
            Ok(dir_meta) if dir_meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "AMD64 (PE32+) executable ({}) requires a real directory at {built} in this unified Win64+WoW64 Wine distribution (expected directory, not symlink or file, required by {manifest_rel})",
                    meta.diagnostic_summary()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "AMD64 (PE32+) executable ({}) requires {dir_rel} modules in this unified Win64+WoW64 Wine distribution (missing {dir_rel} directory required by {manifest_rel})",
                    meta.diagnostic_summary()
                ));
            }
            Err(_) => {
                return Err(format!(
                    "AMD64 (PE32+) executable ({}) could not inspect {built} in this unified Win64+WoW64 Wine distribution (required by {manifest_rel})",
                    meta.diagnostic_summary()
                ));
            }
        }
    }
    Ok(())
}

fn inspect_win64_manifest(dist: &Path, meta: &PeMetadata) -> Result<Option<&'static str>, String> {
    // Check primary `share/hitode/win64-dist.json` first, rejecting symlinked parents
    // whenever a manifest is reachable through `share/hitode`.
    let primary_path = dist.join(WIN64_DIST_MANIFEST_PATH);
    match std::fs::symlink_metadata(&primary_path) {
        Ok(_) => {
            verify_real_dir_chain(dist, "share/hitode", WIN64_DIST_MANIFEST_PATH, meta)?;
            validate_manifest_file(&primary_path, WIN64_DIST_MANIFEST_PATH, meta)?;
            return Ok(Some(WIN64_DIST_MANIFEST_PATH));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(format!(
                "AMD64 (PE32+) executable ({}) could not inspect unified Win64+WoW64 Wine distribution manifest {WIN64_DIST_MANIFEST_PATH}",
                meta.diagnostic_summary()
            ));
        }
    }

    // Fallback root `win64-dist.json`.
    let fallback_path = dist.join(WIN64_DIST_MANIFEST_FALLBACK);
    match std::fs::symlink_metadata(&fallback_path) {
        Ok(_) => {
            validate_manifest_file(&fallback_path, WIN64_DIST_MANIFEST_FALLBACK, meta)?;
            Ok(Some(WIN64_DIST_MANIFEST_FALLBACK))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(format!(
            "AMD64 (PE32+) executable ({}) could not inspect unified Win64+WoW64 Wine distribution manifest {WIN64_DIST_MANIFEST_FALLBACK}",
            meta.diagnostic_summary()
        )),
    }
}

fn validate_manifest_file(path: &Path, rel: &'static str, meta: &PeMetadata) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| {
        format!(
            "AMD64 (PE32+) executable ({}) could not inspect unified Win64+WoW64 Wine distribution manifest {rel}",
            meta.diagnostic_summary()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "AMD64 (PE32+) executable ({}) found an invalid unified Win64+WoW64 Wine distribution manifest at {rel} (expected a regular file)",
            meta.diagnostic_summary()
        ));
    }
    if metadata.len() == 0 || metadata.len() > MAX_WIN64_MANIFEST_BYTES {
        return Err(format!(
            "AMD64 (PE32+) executable ({}) found a malformed unified Win64+WoW64 Wine distribution manifest at {rel}",
            meta.diagnostic_summary()
        ));
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Err(format!(
            "AMD64 (PE32+) executable ({}) found an unreadable unified Win64+WoW64 Wine distribution manifest at {rel}",
            meta.diagnostic_summary()
        ));
    };
    validate_win64_manifest_json(&text, rel, meta)
}

fn validate_win64_manifest_json(
    text: &str,
    rel: &'static str,
    meta: &PeMetadata,
) -> Result<(), String> {
    let malformed = |detail: &str| {
        format!(
            "AMD64 (PE32+) executable ({}) found a malformed unified Win64+WoW64 Wine distribution manifest at {rel} ({detail})",
            meta.diagnostic_summary()
        )
    };
    let root = parse_json(text).map_err(malformed)?;
    let JsonValue::Object(map) = root else {
        return Err(malformed("expected a JSON object"));
    };

    match map.get("schema") {
        Some(JsonValue::Int(1)) => {}
        Some(JsonValue::Int(_)) => return Err(malformed("unsupported manifest schema version")),
        _ => return Err(malformed("missing or invalid schema version")),
    }

    match map.get("layout") {
        Some(JsonValue::String(layout)) if layout == "unified-win64-wow64" => {}
        Some(JsonValue::String(layout)) if layout == "win64-only" => {
            return Err(format!(
                "AMD64 (PE32+) executable ({}) requires a unified Win64+WoW64 Wine distribution, but {rel} declares win64-only layout",
                meta.diagnostic_summary()
            ));
        }
        _ => return Err(malformed("missing or unsupported layout")),
    }

    if let Some(artifact) = map.get("artifact") {
        match artifact {
            JsonValue::String(name) if name == "hitode-wine64-wow64" => {}
            _ => return Err(malformed("contradictory artifact declaration")),
        }
    }

    if let Some(guest_arch) = map.get("guest_arch") {
        match guest_arch {
            JsonValue::String(arch) if arch == "x86_64" => {}
            _ => return Err(malformed("contradictory guest_arch declaration")),
        }
    }

    if let Some(guest_archs) = map.get("guest_archs") {
        let JsonValue::Array(items) = guest_archs else {
            return Err(malformed("guest_archs must be an array"));
        };
        let mut has_x64 = false;
        let mut has_i386 = false;
        for item in items {
            match item {
                JsonValue::String(arch) if arch == "x86_64" => has_x64 = true,
                JsonValue::String(arch) if arch == "i386" => has_i386 = true,
                _ => return Err(malformed("contradictory guest_archs entry")),
            }
        }
        if items.len() != 2 || !(has_x64 && has_i386) {
            return Err(malformed(
                "guest_archs must declare both x86_64 and i386 for unified layout",
            ));
        }
    }

    match map.get("prefix_template") {
        Some(JsonValue::Bool(true)) => {}
        Some(JsonValue::Bool(false)) => {
            return Err(format!(
                "AMD64 (PE32+) executable ({}) requires a prefix template in this unified Win64+WoW64 Wine distribution, but {rel} declares prefix_template=false",
                meta.diagnostic_summary()
            ));
        }
        _ => return Err(malformed("missing or invalid prefix_template flag")),
    }

    if let Some(files) = map.get("files") {
        let JsonValue::Array(entries) = files else {
            return Err(malformed("files must be an array"));
        };
        if !entries.iter().all(|v| matches!(v, JsonValue::Object(_))) {
            return Err(malformed("files entries must be JSON objects"));
        }
    }

    Ok(())
}

/// Self-contained RFC 8259 JSON parser for Wine64 distribution manifests so
/// `adv-shell` performs strict manifest parsing without introducing extra crate
/// dependencies or touching `Cargo.lock`.
#[derive(Debug)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float,
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

struct JsonParser<'a> {
    input: &'a str,
    pos: usize,
    depth: usize,
}

fn parse_json(input: &str) -> Result<JsonValue, &'static str> {
    let mut parser = JsonParser {
        input,
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.input.len() {
        return Err("unexpected trailing tokens");
    }
    Ok(value)
}

impl JsonParser<'_> {
    fn bytes(&self) -> &[u8] {
        self.input.as_bytes()
    }

    fn skip_ws(&mut self) {
        let bytes = self.input.as_bytes();
        while let Some(&b) = bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes().get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, &'static str> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.parse_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonValue::Bool(false)),
            Some(b'n') => self.parse_literal(b"null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err("invalid JSON value"),
        }
    }

    fn parse_literal(
        &mut self,
        expected: &[u8],
        value: JsonValue,
    ) -> Result<JsonValue, &'static str> {
        if self.bytes().get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err("invalid JSON literal")
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, &'static str> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded");
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected object key string");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':' after object key");
            }
            self.pos += 1;
            let value = self.parse_value()?;
            if map.insert(key, value).is_some() {
                return Err("duplicate object key");
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err("expected ',' or '}' in object"),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, &'static str> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded");
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value()?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err("expected ',' or ']' in array"),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        self.pos += 1; // '"'
        let bytes = self.input.as_bytes();
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(&b) = bytes.get(self.pos) {
            if b == b'"' {
                out.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("unescaped control character in JSON string");
            }
            if b == b'\\' {
                out.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1;
                let esc = *bytes.get(self.pos).ok_or("unterminated JSON escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("unpaired high surrogate in JSON string");
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate in JSON string");
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            let ch = char::from_u32(combined)
                                .ok_or("invalid surrogate scalar in JSON string")?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unpaired low surrogate in JSON string");
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or("invalid unicode escape in JSON string")?;
                            out.push(ch);
                        }
                    }
                    _ => return Err("invalid JSON escape sequence"),
                }
                chunk_start = self.pos;
            } else {
                // `self.input` is already valid UTF-8, and ASCII control/quote/backslash
                // bytes (< 0x80) never appear inside multi-byte UTF-8 sequences, so every
                // chunk boundary sits on an exact UTF-8 character boundary in O(N) total time.
                self.pos += 1;
            }
        }
        Err("unterminated JSON string")
    }

    fn parse_hex4(&mut self) -> Result<u16, &'static str> {
        let slice = self
            .bytes()
            .get(self.pos..self.pos + 4)
            .ok_or("truncated \\u escape")?;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return Err("invalid \\u hex digits");
        }
        let text = &self.input[self.pos..self.pos + 4];
        let val = u16::from_str_radix(text, 16).map_err(|_| "invalid \\u hex digits")?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue, &'static str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number"),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON fraction");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON exponent");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if is_float {
            Ok(JsonValue::Float)
        } else {
            let text = &self.input[start..self.pos];
            Ok(text.parse::<i64>().map_or(JsonValue::Float, JsonValue::Int))
        }
    }
}

/// What an error starts with when only the optional Win64 layer is missing, so
/// a launcher can offer to install it. A description follows.
pub const MISSING_WINE_X64: &str = "missing_component:wine-x64: ";

/// What an error starts with when the program needs .NET and no Wine Mono is
/// installed. A description follows.
pub const MISSING_WINE_MONO: &str = "missing_component:wine-mono: ";

/// A program whose width only the server learned is a 64-bit one, on an
/// i386-only distribution: a guest path, or what a 32-bit program started.
#[cfg(any(host_view, test))]
pub(crate) fn wide_child_error() -> String {
    format!(
        "{MISSING_WINE_X64}the session started an AMD64 (PE32+) executable, which requires a unified Win64+WoW64 Wine distribution (this Wine distribution is i386-only)"
    )
}

/// Path-free diagnostic error explaining that PE32+ launch requires a unified
/// Win64+WoW64 Wine distribution.
pub(crate) fn win64_dist_error(meta: &PeMetadata, i386_only: bool) -> String {
    let (prefix, suffix) = if i386_only {
        (MISSING_WINE_X64, " (this Wine distribution is i386-only)")
    } else {
        ("", "")
    };
    format!(
        "{prefix}AMD64 (PE32+) executable ({}) requires a unified Win64+WoW64 Wine distribution with both lib/wine/x86_64-windows and lib/wine/i386-windows modules{suffix}",
        meta.diagnostic_summary()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(host_view)]
    mod optical {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../adv-runtime/tests/fixtures/optical.rs"
        ));
    }

    fn synthetic_pe32(machine: u16, magic: u16, subsystem: u16, characteristics: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x200];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        bytes[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&0xe0u16.to_le_bytes());
        bytes[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
        let oh = 0x98;
        bytes[oh..oh + 2].copy_from_slice(&magic.to_le_bytes());
        bytes[oh + 16..oh + 20].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes[oh + 28..oh + 32].copy_from_slice(&0x0040_0000u32.to_le_bytes());
        bytes[oh + 56..oh + 60].copy_from_slice(&0x4000u32.to_le_bytes());
        bytes[oh + 68..oh + 70].copy_from_slice(&subsystem.to_le_bytes());
        let sec = oh + 0xe0;
        bytes[sec..sec + 5].copy_from_slice(b".text");
        bytes
    }

    fn synthetic_pe64(machine: u16, magic: u16, subsystem: u16, characteristics: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x240];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        bytes[0x86..0x88].copy_from_slice(&2u16.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&0xf0u16.to_le_bytes());
        bytes[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
        let oh = 0x98;
        bytes[oh..oh + 2].copy_from_slice(&magic.to_le_bytes());
        bytes[oh + 16..oh + 20].copy_from_slice(&0x1200u32.to_le_bytes());
        bytes[oh + 24..oh + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
        bytes[oh + 56..oh + 60].copy_from_slice(&0x2_0000u32.to_le_bytes());
        bytes[oh + 68..oh + 70].copy_from_slice(&subsystem.to_le_bytes());
        let sec = oh + 0xf0;
        bytes[sec..sec + 5].copy_from_slice(b".text");
        bytes[sec + 40..sec + 46].copy_from_slice(b".rdata");
        bytes
    }

    #[test]
    fn classifies_pe32_x86_and_pe32_plus_amd64_images() {
        let pe32 = inspect_pe_bytes(&synthetic_pe32(MACHINE_I386, MAGIC_PE32, 2, 0x0102)).unwrap();
        assert_eq!(pe32.arch, GuestArch::X86);
        assert_eq!(pe32.machine, MACHINE_I386);
        assert_eq!(pe32.optional_magic, MAGIC_PE32);
        assert_eq!(pe32.subsystem, PeSubsystem::Gui);
        assert_eq!(pe32.image_base, 0x0040_0000);
        assert_eq!(pe32.entry_rva, 0x1000);
        assert_eq!(pe32.size_of_image, 0x4000);
        assert_eq!(pe32.sections, 1);
        assert!(!pe32.is_dll);
        assert_eq!(pe32.arch.to_string(), "x86 (PE32)");

        let pe64 =
            inspect_pe_bytes(&synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 3, 0x2022)).unwrap();
        assert_eq!(pe64.arch, GuestArch::Amd64);
        assert_eq!(pe64.machine, MACHINE_AMD64);
        assert_eq!(pe64.optional_magic, MAGIC_PE32_PLUS);
        assert_eq!(pe64.subsystem, PeSubsystem::Cui);
        assert_eq!(pe64.image_base, 0x1_4000_0000);
        assert_eq!(pe64.entry_rva, 0x1200);
        assert_eq!(pe64.size_of_image, 0x2_0000);
        assert_eq!(pe64.sections, 2);
        assert!(pe64.is_dll);
        assert_eq!(pe64.arch.to_string(), "AMD64 (PE32+)");
        let summary = pe64.diagnostic_summary();
        assert!(summary.contains("arch=amd64"));
        assert!(summary.contains("format=PE32+"));
        assert!(summary.contains("machine=0x8664"));
        assert!(summary.contains("magic=0x020b"));
        assert!(summary.contains("image_base=0x140000000"));
    }

    #[test]
    fn rejects_arm64_and_invalid_or_malformed_pe_headers() {
        let arm64 =
            inspect_pe_bytes(&synthetic_pe64(0xaa64, MAGIC_PE32_PLUS, 2, 0x0022)).unwrap_err();
        assert_eq!(
            arm64,
            PeInspectionError::UnsupportedMachine {
                machine: 0xaa64,
                optional_magic: Some(MAGIC_PE32_PLUS),
            }
        );
        assert_eq!(
            arm64.to_string(),
            "unsupported PE architecture ARM64 (machine 0xaa64)"
        );

        assert_eq!(inspect_pe_bytes(b""), Err(PeInspectionError::NotPe));
        assert_eq!(
            inspect_pe_bytes(b"not a pe image"),
            Err(PeInspectionError::NotPe)
        );
        let mut bad_sig = synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022);
        bad_sig[0x80..0x84].copy_from_slice(b"NE\0\0");
        assert_eq!(inspect_pe_bytes(&bad_sig), Err(PeInspectionError::NotPe));

        let mismatched_amd64 =
            inspect_pe_bytes(&synthetic_pe64(MACHINE_AMD64, MAGIC_PE32, 2, 0x0022)).unwrap_err();
        assert!(matches!(mismatched_amd64, PeInspectionError::Malformed(_)));

        let mismatched_x86 =
            inspect_pe_bytes(&synthetic_pe32(MACHINE_I386, MAGIC_PE32_PLUS, 2, 0x0102))
                .unwrap_err();
        assert!(matches!(mismatched_x86, PeInspectionError::Malformed(_)));

        let mut short_opt = synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022);
        short_opt[0x94..0x96].copy_from_slice(&80u16.to_le_bytes());
        assert!(matches!(
            inspect_pe_bytes(&short_opt),
            Err(PeInspectionError::Malformed(_))
        ));

        let mut zero_size = synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022);
        zero_size[0x98 + 56..0x98 + 60].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            inspect_pe_bytes(&zero_size),
            Err(PeInspectionError::Malformed(_))
        ));

        let mut overflow_base = synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022);
        overflow_base[0x98 + 24..0x98 + 32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(
            inspect_pe_bytes(&overflow_base),
            Err(PeInspectionError::Malformed(_))
        ));

        let truncated_sections =
            &synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022)[..0x98 + 0xf0 + 20];
        assert!(matches!(
            inspect_pe_bytes(truncated_sections),
            Err(PeInspectionError::Malformed(_))
        ));
    }

    // spec: HOST-LIB-9
    #[cfg(host_view)]
    #[test]
    fn a_dotnet_program_needs_an_installed_wine_mono() {
        let root = std::env::temp_dir().join(format!("adv-shell-dotnet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mono = |folder: std::path::PathBuf| {
            std::fs::create_dir_all(folder.join("lib/mono/4.5")).unwrap();
            std::fs::create_dir_all(folder.join("bin")).unwrap();
            for dll in ["libmono-2.0-x86.dll", "libmono-2.0-x86_64.dll"] {
                std::fs::write(folder.join("bin").join(dll), b"").unwrap();
            }
        };
        let pe32 = synthetic_pe32(MACHINE_I386, MAGIC_PE32, 2, 0x0102);
        let pe64 = synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022);
        for (name, mut image, dirs) in [("32", pe32, 0x98 + 96), ("64", pe64, 0x98 + 112)] {
            let root = root.join(name);
            std::fs::create_dir_all(&root).unwrap();
            let exe = root.join("game.exe");
            let mut options = Options::new(exe.clone(), root.join("data"));
            options.mono_dir = Some(root.join("mono"));
            options.wine_prefix = Some(root.join("wine"));
            image[dirs + 14 * 8..][..4].copy_from_slice(&0x2000u32.to_le_bytes());
            // The entry counts only within the directories the header declares.
            for (count, lacks) in [(14u32, false), (16, true)] {
                image[dirs - 4..dirs].copy_from_slice(&count.to_le_bytes());
                std::fs::write(&exe, &image).unwrap();
                assert_eq!(lacks_dotnet(&options), lacks, "{name} {count}");
            }
            // The prefix's own package, then the launcher's.
            mono(root.join("wine/drive_c/windows/mono/mono-2.0"));
            assert!(!lacks_dotnet(&options));
            options.wine_prefix = Some(root.join("other"));
            assert!(lacks_dotnet(&options));
            mono(root.join("mono/wine-mono-10.4.1"));
            assert!(!lacks_dotnet(&options));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn route_target_handles_win32_win64_arm64_scripts_and_guest_paths() {
        let dir = std::env::temp_dir().join(format!("adv-shell-arch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let x86_path = dir.join("game32.exe");
        let mut x86_bytes = synthetic_pe32(MACHINE_I386, MAGIC_PE32, 2, 0x0102);
        x86_bytes.extend(std::iter::repeat_n(0xabu8, 128 * 1024));
        std::fs::write(&x86_path, x86_bytes).unwrap();
        let x86_opts = Options::new(x86_path.clone(), dir.join("data"));
        assert!(matches!(
            route_target(&x86_opts).unwrap(),
            TargetRoute::Win32(Some(meta)) if meta.arch == GuestArch::X86
        ));

        let amd64_path = dir.join("game64.exe");
        std::fs::write(
            &amd64_path,
            synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022),
        )
        .unwrap();
        let amd64_opts = Options::new(amd64_path.clone(), dir.join("data"));
        match route_target(&amd64_opts).unwrap() {
            TargetRoute::Win64(meta) => {
                assert_eq!(meta.arch, GuestArch::Amd64);
                let empty_dist = dir.join("empty-wine");
                std::fs::create_dir_all(&empty_dist).unwrap();
                let msg = check_win64_wine_dist(&empty_dist, &meta).unwrap_err();
                assert!(msg.contains("AMD64 (PE32+)"), "{msg}");
                assert!(msg.contains("0x8664"), "{msg}");
                assert!(msg.contains("0x020b"), "{msg}");
                assert!(msg.contains("unified Win64+WoW64"), "{msg}");
                assert!(!msg.contains("i386-only"), "{msg}");
                assert!(!msg.contains(MISSING_WINE_X64), "{msg}");
                assert!(!msg.contains(&amd64_path.display().to_string()), "{msg}");
                assert!(!msg.contains(&empty_dist.display().to_string()), "{msg}");

                let i386_dist = dir.join("i386-wine");
                std::fs::create_dir_all(i386_dist.join("lib/wine/i386-windows")).unwrap();
                std::fs::write(i386_dist.join("lib/wine/i386-windows/ntdll.dll"), b"mz").unwrap();
                let i386_msg = check_win64_wine_dist(&i386_dist, &meta).unwrap_err();
                assert!(i386_msg.contains("unified Win64+WoW64"), "{i386_msg}");
                assert!(i386_msg.contains("i386-only"), "{i386_msg}");
                assert!(i386_msg.starts_with(MISSING_WINE_X64), "{i386_msg}");
                assert!(wide_child_error().starts_with(MISSING_WINE_X64));
                assert!(
                    !i386_msg.contains(&i386_dist.display().to_string()),
                    "{i386_msg}"
                );

                let win64_only = dir.join("win64-only-wine");
                std::fs::create_dir_all(win64_only.join("lib/wine/x86_64-windows")).unwrap();
                std::fs::write(win64_only.join("lib/wine/x86_64-windows/ntdll.dll"), b"mz")
                    .unwrap();
                let win64_only_msg = check_win64_wine_dist(&win64_only, &meta).unwrap_err();
                assert!(
                    win64_only_msg.contains("unified Win64+WoW64"),
                    "{win64_only_msg}"
                );
                assert!(!win64_only_msg.contains("i386-only"), "{win64_only_msg}");

                std::fs::create_dir_all(i386_dist.join("lib/wine/x86_64-windows")).unwrap();
                std::fs::write(i386_dist.join("lib/wine/x86_64-windows/ntdll.dll"), b"mz").unwrap();
                assert!(check_win64_wine_dist(&i386_dist, &meta).is_ok());
            }
            other => panic!("expected Win64 route, got {other:?}"),
        }

        let arm64_path = dir.join("game_arm64.exe");
        std::fs::write(
            &arm64_path,
            synthetic_pe64(0xaa64, MAGIC_PE32_PLUS, 2, 0x0022),
        )
        .unwrap();
        let arm64_opts = Options::new(arm64_path, dir.join("data"));
        let err = route_target(&arm64_opts).unwrap_err();
        assert!(err.contains("ARM64"));
        assert!(err.contains("0xaa64"));

        let bat_path = dir.join("restore.bat");
        std::fs::write(&bat_path, b"@echo off\r\n").unwrap();
        let bat_opts = Options::program(
            Program {
                image: ProgramImage::Host(bat_path),
                arguments: String::new(),
            },
            dir.join("data"),
        );
        assert_eq!(route_target(&bat_opts).unwrap(), TargetRoute::Win32(None));

        let guest_opts = Options::program(
            Program {
                image: ProgramImage::Guest(r"D:\SETUP.EXE".into()), // privacy: allow authored guest path
                arguments: String::new(),
            },
            dir.join("data"),
        );
        assert_eq!(route_target(&guest_opts).unwrap(), TargetRoute::Win32(None));

        #[cfg(host_view)]
        {
            // The width of a program the guest names shows as soon as a file does.
            let drive = dir.join("drive");
            std::fs::create_dir_all(drive.join("Tools")).unwrap();
            std::fs::copy(&amd64_path, drive.join("Tools/Wide.exe")).unwrap();
            std::fs::copy(&x86_path, drive.join("Tools/Narrow.exe")).unwrap();
            for (path, wide) in [
                (r"C:\tools\WIDE.EXE", true),
                (r"C:\tools\narrow.exe", false),
                (r"C:\tools\absent.exe", false),
                (r"E:\tools\wide.exe", false), // privacy: allow authored guest path
                ("GAME64.EXE", true),
                ("game32.exe", false),
            ] {
                let mut opts = Options::new(x86_path.clone(), dir.join("data"));
                opts.wine_drive = Some(drive.clone());
                opts.program = Some(Program {
                    image: ProgramImage::Guest(path.into()),
                    arguments: String::new(),
                });
                let route = route_target(&opts).unwrap();
                assert_eq!(matches!(route, TargetRoute::Win64(_)), wide, "{path}");
                assert_eq!(launch_arch(&opts) == Some(GuestArch::Amd64), wide, "{path}");
            }

            // Default prefix beside `data_dir` and `--install-dir` resolve identically.
            let default_drive = dir.join("wine/drive_c/Tools");
            std::fs::create_dir_all(&default_drive).unwrap();
            std::fs::copy(&amd64_path, default_drive.join("Wide.exe")).unwrap();
            let mut default_opts = Options::program(
                Program {
                    image: ProgramImage::Guest(r"C:\Tools\Wide.exe".into()),
                    arguments: String::new(),
                },
                dir.join("data"),
            );
            assert!(matches!(
                route_target(&default_opts).unwrap(),
                TargetRoute::Win64(_)
            ));
            let chosen = dir.join("chosen");
            std::fs::create_dir_all(chosen.join("App")).unwrap();
            std::fs::copy(&amd64_path, chosen.join("App/Wide.exe")).unwrap();
            default_opts.install_dir = Some(chosen);
            default_opts.program = Some(Program {
                image: ProgramImage::Guest(r"C:\Program Files\App\Wide.exe".into()),
                arguments: String::new(),
            });
            assert!(matches!(
                route_target(&default_opts).unwrap(),
                TargetRoute::Win64(_)
            ));

            let disc = dir.join("setup.iso");
            std::fs::write(
                &disc,
                optical::with_modules(&[
                    ("SETUP.EXE", std::fs::read(&amd64_path).unwrap()),
                    ("OLD.EXE", std::fs::read(&x86_path).unwrap()),
                ]),
            )
            .unwrap();
            for (path, wide) in [
                (r"E:\setup.exe", true),   // privacy: allow authored guest path
                (r"e:\SETUP.EXE", true),   // privacy: allow authored guest path
                (r"E:\old.exe", false),    // privacy: allow authored guest path
                (r"E:\absent.exe", false), // privacy: allow authored guest path
                (r"D:\setup.exe", false),  // privacy: allow authored guest path
            ] {
                let setup = Program {
                    image: ProgramImage::Guest(path.into()),
                    arguments: String::new(),
                };
                let mut opts = Options::program(setup, dir.join("data"));
                opts.cdroms = vec![('E', disc.clone())];
                let route = route_target(&opts).unwrap();
                assert_eq!(matches!(route, TargetRoute::Win64(_)), wide, "{path}");
            }
        }

        let missing_opts = Options::new(dir.join("missing.exe"), dir.join("data"));
        assert_eq!(
            route_target(&missing_opts).unwrap(),
            TargetRoute::Win32(None)
        );

        // DLL launch targets must be rejected explicitly (not misrouted as Win64/Win32 exes),
        // while `inspect_pe_file` still reports their parsed metadata.
        let amd64_dll_path = dir.join("library64.dll");
        std::fs::write(
            &amd64_dll_path,
            synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x2022),
        )
        .unwrap();
        let dll_meta = inspect_pe_file(&amd64_dll_path).unwrap().unwrap();
        assert!(dll_meta.is_dll);
        assert_eq!(dll_meta.arch, GuestArch::Amd64);
        let dll_opts = Options::new(amd64_dll_path, dir.join("data"));
        let dll_err = route_target(&dll_opts).unwrap_err();
        assert!(dll_err.contains("cannot launch DLL image"), "{dll_err}");
        assert!(dll_err.contains("machine=0x8664"), "{dll_err}");
        assert!(!dll_err.contains("Win64 Wine session"), "{dll_err}");

        let x86_dll_path = dir.join("library32.dll");
        std::fs::write(
            &x86_dll_path,
            synthetic_pe32(MACHINE_I386, MAGIC_PE32, 2, 0x2102),
        )
        .unwrap();
        let x86_dll_err = route_target(&Options::new(x86_dll_path, dir.join("data"))).unwrap_err();
        assert!(
            x86_dll_err.contains("cannot launch DLL image"),
            "{x86_dll_err}"
        );

        // Large `e_lfanew` (e.g. 0xff800 where header ends at 0xff930) must read the exact
        // COFF + optional + section table span instead of failing a speculative cap check.
        let large_lfanew_path = dir.join("large_lfanew64.exe");
        let lfanew: usize = 0xff800;
        let mut large = vec![0u8; lfanew + 24 + 0xf0 + 40];
        large[..2].copy_from_slice(b"MZ");
        large[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
        large[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        large[lfanew + 4..lfanew + 6].copy_from_slice(&MACHINE_AMD64.to_le_bytes());
        large[lfanew + 6..lfanew + 8].copy_from_slice(&1u16.to_le_bytes());
        large[lfanew + 20..lfanew + 22].copy_from_slice(&0xf0u16.to_le_bytes());
        large[lfanew + 22..lfanew + 24].copy_from_slice(&0x0022u16.to_le_bytes());
        let oh = lfanew + 24;
        large[oh..oh + 2].copy_from_slice(&MAGIC_PE32_PLUS.to_le_bytes());
        large[oh + 16..oh + 20].copy_from_slice(&0x1000u32.to_le_bytes());
        large[oh + 24..oh + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
        large[oh + 56..oh + 60].copy_from_slice(&0x2_0000u32.to_le_bytes());
        large[oh + 68..oh + 70].copy_from_slice(&2u16.to_le_bytes());
        large[oh + 0xf0..oh + 0xf5].copy_from_slice(b".text");
        std::fs::write(&large_lfanew_path, large).unwrap();
        let large_opts = Options::new(large_lfanew_path, dir.join("data"));
        assert!(matches!(
            route_target(&large_opts).unwrap(),
            TargetRoute::Win64(meta) if meta.arch == GuestArch::Amd64 && meta.sections == 1
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn populate_complete_manifested_dist(dist: &Path) {
        for (dir_rel, files) in MANIFEST_REQUIRED_DIRS {
            let dir = dist.join(dir_rel);
            std::fs::create_dir_all(&dir).unwrap();
            for name in files {
                std::fs::write(dir.join(name), b"fixture").unwrap();
            }
        }
        let manifest = dist.join(WIN64_DIST_MANIFEST_PATH);
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(
            &manifest,
            r#"{
  "schema": 1,
  "artifact": "hitode-wine64-wow64",
  "layout": "unified-win64-wow64",
  "guest_arch": "x86_64",
  "guest_archs": ["x86_64", "i386"],
  "prefix_template": true,
  "files": []
}
"#,
        )
        .unwrap();
    }

    #[test]
    fn check_win64_wine_dist_validates_manifest_json_symlinks_and_startup_resources() {
        let dir =
            std::env::temp_dir().join(format!("adv-shell-arch-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dist = dir.join("unified-manifest-dist");
        std::fs::create_dir_all(dist.join("lib/wine/x86_64-windows")).unwrap();
        std::fs::create_dir_all(dist.join("lib/wine/i386-windows")).unwrap();
        std::fs::write(dist.join("lib/wine/x86_64-windows/ntdll.dll"), b"mz64").unwrap();
        std::fs::write(dist.join("lib/wine/i386-windows/ntdll.dll"), b"mz32").unwrap();

        let meta =
            inspect_pe_bytes(&synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022)).unwrap();

        // Without a manifest, lightweight unified fixtures continue to pass.
        assert!(check_win64_wine_dist(&dist, &meta).is_ok());

        // Populate a complete manifested unified dist and verify it passes cleanly.
        populate_complete_manifested_dist(&dist);
        assert!(check_win64_wine_dist(&dist, &meta).is_ok());

        let manifest = dist.join(WIN64_DIST_MANIFEST_PATH);
        let valid_manifest = std::fs::read_to_string(&manifest).unwrap();

        // Reject malformed JSON, unsupported schema, contradictory layout/arches, and template-free manifests.
        for (bad_json, expected_snippet) in [
            ("{not json}", "malformed"),
            ("{\"schema\": 1, \"schema\": 1}", "duplicate object key"),
            ("{\"schema\": 1} trailing", "unexpected trailing tokens"),
            (
                "{\"schema\": 2, \"layout\": \"unified-win64-wow64\", \"prefix_template\": true}",
                "unsupported manifest schema",
            ),
            (
                "{\"schema\": 1, \"layout\": \"win64-only\", \"prefix_template\": true}",
                "win64-only layout",
            ),
            (
                "{\"schema\": 1, \"artifact\": \"hitode-wine64\", \"layout\": \"unified-win64-wow64\", \"prefix_template\": true}",
                "contradictory artifact",
            ),
            (
                "{\"schema\": 1, \"layout\": \"unified-win64-wow64\", \"guest_archs\": [\"x86_64\"], \"prefix_template\": true}",
                "both x86_64 and i386",
            ),
            (
                "{\"schema\": 1, \"layout\": \"unified-win64-wow64\", \"guest_archs\": [\"x86_64\", \"x86_64\", \"i386\"], \"prefix_template\": true}",
                "both x86_64 and i386",
            ),
            (
                "{\"schema\": 1, \"layout\": \"unified-win64-wow64\", \"prefix_template\": false}",
                "prefix_template=false",
            ),
            (
                "{\"schema\": 1, \"layout\": \"\\u+075nified-win64-wow64\", \"prefix_template\": true}",
                "invalid \\u hex digits",
            ),
            (
                "{\"schema\": 1, \"layout\": \"\\u-001\", \"prefix_template\": true}",
                "invalid \\u hex digits",
            ),
        ] {
            std::fs::write(&manifest, bad_json).unwrap();
            let err = check_win64_wine_dist(&dist, &meta).unwrap_err();
            assert!(err.contains(expected_snippet), "json={bad_json} err={err}");
            assert!(err.contains("unified Win64+WoW64"), "{err}");
            assert!(!err.contains(&dist.display().to_string()), "{err}");
        }
        std::fs::write(&manifest, &valid_manifest).unwrap();

        // Missing startup resources fail with path-free diagnostics naming the relative file.
        for (missing_rel, expected_token) in [
            ("lib/wine/x86_64-unix/win32u.so", "win32u.so"),
            ("lib/wine/i386-windows/wineboot.exe", "wineboot.exe"),
            ("lib/wine/i386-windows/apisetschema.dll", "apisetschema.dll"),
            ("lib/wine/i386-unix/ws2_32.so", "ws2_32.so"),
            ("share/wine/nls/l_intl.nls", "l_intl.nls"),
            ("share/wine/nls/locale.nls", "locale.nls"),
            ("share/hitode/prefix/system.reg", "system.reg"),
        ] {
            let path = dist.join(missing_rel);
            std::fs::remove_file(&path).unwrap();
            let err = check_win64_wine_dist(&dist, &meta).unwrap_err();
            assert!(err.contains(expected_token), "rel={missing_rel} err={err}");
            assert!(err.contains("unified Win64+WoW64"), "{err}");
            assert!(!err.contains(&dist.display().to_string()), "{err}");
            std::fs::write(&path, b"fixture").unwrap();
        }

        // Symlinked x86_64-unix module, symlinked x86_64-unix dir, and symlinked share/hitode parent are rejected.
        #[cfg(unix)]
        {
            let outside = dir.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            let outside_file = outside.join("fake.so");
            std::fs::write(&outside_file, b"\x7fELF").unwrap();

            // Symlinked x86_64-unix/win32u.so.
            let win32u = dist.join("lib/wine/x86_64-unix/win32u.so");
            std::fs::remove_file(&win32u).unwrap();
            std::os::unix::fs::symlink(&outside_file, &win32u).unwrap();
            let err = check_win64_wine_dist(&dist, &meta).unwrap_err();
            assert!(err.contains("symlinked win32u.so"), "{err}");
            assert!(!err.contains(&dist.display().to_string()), "{err}");
            std::fs::remove_file(&win32u).unwrap();
            std::fs::write(&win32u, b"fixture").unwrap();

            // Symlinked lib/wine/x86_64-unix directory.
            let unix64 = dist.join("lib/wine/x86_64-unix");
            let unix64_real = outside.join("unix64-real");
            std::fs::rename(&unix64, &unix64_real).unwrap();
            std::os::unix::fs::symlink(&unix64_real, &unix64).unwrap();
            let err = check_win64_wine_dist(&dist, &meta).unwrap_err();
            assert!(err.contains("lib/wine/x86_64-unix"), "{err}");
            assert!(err.contains("not symlink"), "{err}");
            assert!(!err.contains(&dist.display().to_string()), "{err}");
            std::fs::remove_file(&unix64).unwrap();
            std::fs::rename(&unix64_real, &unix64).unwrap();

            // Symlinked share/hitode parent of the manifest.
            let hitode = dist.join("share/hitode");
            let hitode_real = outside.join("hitode-real");
            std::fs::rename(&hitode, &hitode_real).unwrap();
            std::os::unix::fs::symlink(&hitode_real, &hitode).unwrap();
            let err = check_win64_wine_dist(&dist, &meta).unwrap_err();
            assert!(err.contains("share/hitode"), "{err}");
            assert!(err.contains("not symlink"), "{err}");
            assert!(!err.contains(&dist.display().to_string()), "{err}");
            std::fs::remove_file(&hitode).unwrap();
            std::fs::rename(&hitode_real, &hitode).unwrap();
        }

        // Root-level win64-dist.json fallback also triggers full manifest + startup validation.
        std::fs::remove_file(&manifest).unwrap();
        let root_manifest = dist.join("win64-dist.json");
        std::fs::write(&root_manifest, &valid_manifest).unwrap();
        std::fs::remove_file(dist.join("lib/wine/x86_64-unix/ntdll.so")).unwrap();
        let fallback_err = check_win64_wine_dist(&dist, &meta).unwrap_err();
        assert!(fallback_err.contains("ntdll.so"), "{fallback_err}");
        assert!(fallback_err.contains("win64-dist.json"), "{fallback_err}");
        assert!(
            !fallback_err.contains(&dist.display().to_string()),
            "{fallback_err}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_json_parser_handles_unicode_escapes_and_large_manifests_linearly() {
        // Strict hex validation rejects signed \u escapes while accepting valid escapes & UTF-8.
        assert_eq!(
            parse_json("\"\\u+075\"").unwrap_err(),
            "invalid \\u hex digits"
        );
        assert_eq!(
            parse_json("\"\\u-001\"").unwrap_err(),
            "invalid \\u hex digits"
        );
        assert!(matches!(
            parse_json("\"\\u0041-日本語-\\uD83D\\uDE00\"").unwrap(),
            JsonValue::String(s) if s == "A-日本語-😀"
        ));

        // Build a ~350 KB manifest (~2,400 file rows) matching a real unified Wine64+WoW64 dist.
        let mut big = String::with_capacity(400_000);
        big.push_str(
            r#"{"schema":1,"artifact":"hitode-wine64-wow64","layout":"unified-win64-wow64","guest_arch":"x86_64","guest_archs":["x86_64","i386"],"prefix_template":true,"files":["#,
        );
        let entry_count = 2600usize;
        for i in 0..entry_count {
            if i > 0 {
                big.push(',');
            }
            use std::fmt::Write as _;
            write!(
                &mut big,
                "{{\"path\":\"lib/wine/x86_64-windows/module_{i:04}.dll\",\"sha256\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\",\"bytes\":{}}}",
                4096 + i
            )
            .unwrap();
        }
        big.push_str("]}");
        assert!(big.len() > 350_000, "len={}", big.len());

        let meta =
            inspect_pe_bytes(&synthetic_pe64(MACHINE_AMD64, MAGIC_PE32_PLUS, 2, 0x0022)).unwrap();
        let started = std::time::Instant::now();
        validate_win64_manifest_json(&big, WIN64_DIST_MANIFEST_PATH, &meta).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "350 KB manifest took {elapsed:?} (expected linear-time parse)"
        );
    }
}
