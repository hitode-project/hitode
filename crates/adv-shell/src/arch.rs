//! Guest PE32 vs PE32+ architecture classification and shell launch routing.
//!
//! Reads only the bounded PE header window and section table so executables with
//! large appended game archives are inspected without mapping the full file.
//! Header validation mirrors `adv_pe::Pe::parse_headers` (PE32 / x86) and
//! `adv_pe::Pe64Headers::parse` (PE32+ / AMD64).

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::{Options, ProgramImage};

const MACHINE_I386: u16 = 0x014c;
const MACHINE_AMD64: u16 = 0x8664;
const MAGIC_PE32: u16 = 0x010b;
const MAGIC_PE32_PLUS: u16 = 0x020b;
const FILE_FLAG_DLL: u16 = 0x2000;
const PE32_FIXED_OPTIONAL_SIZE: usize = 96;
const PE32_PLUS_FIXED_OPTIONAL_SIZE: usize = 112;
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
            })
        }
        other => Err(PeInspectionError::UnsupportedMachine {
            machine: other,
            optional_magic,
        }),
    }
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
    let mut file = File::open(path)?;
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

/// Classifies the host executable configured in `options` and selects the session route.
///
/// Missing files, guest disc paths, and batch scripts remain on the existing
/// Win32 path so their error handling and `cmd.exe` behavior stay unchanged.
pub fn route_target(options: &Options) -> Result<TargetRoute, String> {
    let Some(path) = host_target_path(options) else {
        return Ok(TargetRoute::Win32(None));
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

/// Best-effort architecture classification of the configured launch target for diagnostics.
pub(crate) fn inspect_target_arch(options: &Options) -> Option<GuestArch> {
    let path = host_target_path(options)?;
    inspect_pe_file(path).ok()?.ok().map(|meta| meta.arch)
}

/// Validates that `dist` provides both `x86_64-windows` and `i386-windows`
/// Wine modules required to launch a PE32+ executable on a unified Win64+WoW64
/// installation. Error messages stay path-free for safe diagnostics and reports.
pub fn check_win64_wine_dist(dist: &Path, meta: &PeMetadata) -> Result<(), String> {
    let has_win64 = dist.join("lib/wine/x86_64-windows/ntdll.dll").is_file();
    let has_i386 = dist.join("lib/wine/i386-windows/ntdll.dll").is_file();
    if has_win64 && has_i386 {
        return Ok(());
    }
    Err(win64_dist_error(meta, has_i386 && !has_win64))
}

/// Path-free diagnostic error explaining that PE32+ launch requires a unified
/// Win64+WoW64 Wine distribution.
pub(crate) fn win64_dist_error(meta: &PeMetadata, i386_only: bool) -> String {
    let suffix = if i386_only {
        " (this Wine distribution is i386-only)"
    } else {
        ""
    };
    format!(
        "AMD64 (PE32+) executable ({}) requires a unified Win64+WoW64 Wine distribution with both lib/wine/x86_64-windows and lib/wine/i386-windows modules{suffix}",
        meta.diagnostic_summary()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, Program, ProgramImage};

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
                assert!(!msg.contains(&amd64_path.display().to_string()), "{msg}");
                assert!(!msg.contains(&empty_dist.display().to_string()), "{msg}");

                let i386_dist = dir.join("i386-wine");
                std::fs::create_dir_all(i386_dist.join("lib/wine/i386-windows")).unwrap();
                std::fs::write(i386_dist.join("lib/wine/i386-windows/ntdll.dll"), b"mz").unwrap();
                let i386_msg = check_win64_wine_dist(&i386_dist, &meta).unwrap_err();
                assert!(i386_msg.contains("unified Win64+WoW64"), "{i386_msg}");
                assert!(i386_msg.contains("i386-only"), "{i386_msg}");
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
}
