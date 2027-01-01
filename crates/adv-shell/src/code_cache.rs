//! Bounded, integrity-verified persistent translation metadata and code-index cache.
//!
//! Stores versioned per-image translation indices (hot entry RVAs and image
//! metadata — never raw host machine code, preserving A64-ISA-2) under the
//! session data directory (`artifacts/code-index`).
//!
//! Every entry is keyed by a SHA-256 digest over:
//! `(cache_schema_version, guest_arch, image_identity_hash, host_features_bits,
//!   host_page_size, compact_window_flag)`
//! where `image_identity_hash` is the full streaming SHA-256 over the entire
//! program or DLL, so switching devices, changing `ADV_HOST_FEATURES`,
//! upgrading Hitode, or patching any byte anywhere in that file always
//! misses cleanly with zero stale-code risk.
//!
//! Files carry a versioned binary envelope with an embedded key digest and a
//! SHA-256 checksum over the payload, are persisted atomically via a sibling
//! temp file (`sync_data` + `rename` + parent-directory `sync_all`), refuse
//! symlinks and path traversal, and enforce a strict on-disk byte budget with
//! cross-handle deterministic LRU eviction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::arch::{GuestArch, PeMetadata};

/// Magic header identifying a Hitode persistent code-index cache file.
pub const CACHE_MAGIC: [u8; 8] = *b"HITCIDX\0";
/// On-disk binary envelope version.
pub const CACHE_FORMAT_VERSION: u32 = 1;
/// Logical schema version of cached translation metadata payloads.
pub const CACHE_SCHEMA_VERSION: u32 = 1;
/// Default total disk budget for the persistent cache (64 MiB).
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of indexed entry records in a single [`TranslationIndex`].
pub const MAX_INDEX_ENTRIES: usize = 131_072;

/// Entry classification tags persisted in [`IndexedEntry::kind`].
pub const ENTRY_KIND_INTERPRETED: u8 = 0;
pub const ENTRY_KIND_NATIVE: u8 = 1;
pub const ENTRY_KIND_IMAGE_ENTRY: u8 = 2;
pub const ENTRY_KIND_REDIRECT: u8 = 3;
pub const ENTRY_KIND_DIRECT_BODY: u8 = 4;
pub const ENTRY_KIND_CALLER_SITE: u8 = 5;

/// Entry hint flags persisted in [`IndexedEntry::flags`].
pub const ENTRY_FLAG_WARM_HINT: u8 = 1 << 0;
pub const ENTRY_FLAG_COMPILED: u8 = 1 << 1;

/// Fixed binary header size:
/// magic (8) + format_version (4) + schema_version (4) + key_digest (32)
/// + payload_len (8) + payload_sha256 (32).
const HEADER_LEN: usize = 8 + 4 + 4 + 32 + 8 + 32;
const KEY_DOMAIN: &[u8] = b"hitode.code-index.key.v1\0";
const CACHE_EXTENSION: &str = "hcidx";
const LOCK_FILE_NAME: &str = ".cache.lock";
const TEMP_PREFIX: &str = ".tmp-";
const TEMP_SUFFIX: &str = ".hcidx.part";
/// Fixed streaming read buffer size for full-file SHA-256 hashing (constant O(1) RAM).
const HASH_READ_BUF_BYTES: usize = 64 * 1024;
const STALE_TEMP_AGE: Duration = Duration::from_secs(300);

const INDEX_MAGIC: [u8; 4] = *b"TIDX";
const INDEX_VERSION: u16 = 1;
const INDEX_HEADER_LEN: usize = 4 + 2 + 2 + 8 + 4 + 4 + 4;
const INDEX_RECORD_LEN: usize = 8 + 1 + 1 + 2 + 4;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);
static LAST_MTIME_NANOS: AtomicU64 = AtomicU64::new(0);
static DIR_LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// Standard FIPS 180-4 SHA-256 initial hash values.
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Standard FIPS 180-4 SHA-256 round constants.
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher with O(1) memory footprint.
struct StreamingSha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl StreamingSha256 {
    const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if data.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + data.len()].copy_from_slice(data);
                self.buffer_len += data.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&data[..need]);
            let block = self.buffer;
            compress_sha256(&mut self.state, &block);
            self.buffer_len = 0;
            data = &data[need..];
        }
        let (blocks, remainder) = data.as_chunks::<64>();
        for block in blocks {
            compress_sha256(&mut self.state, block);
        }
        if !remainder.is_empty() {
            self.buffer[..remainder.len()].copy_from_slice(remainder);
            self.buffer_len = remainder.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            compress_sha256(&mut self.state, &block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        compress_sha256(&mut self.state, &block);
        let mut digest = [0u8; 32];
        for (dst, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *dst = word.to_be_bytes();
        }
        digest
    }
}

fn compress_sha256(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (dst, chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the raw 32-byte SHA-256 digest of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = StreamingSha256::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// Formats a 32-byte digest as 64 lowercase ASCII hexadecimal characters.
pub fn hex_digest(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Streams the entire host executable sequentially through SHA-256 using a fixed
/// 64 KiB buffer (constant O(1) RAM regardless of executable size).
///
/// Every byte from offset 0 through EOF contributes to the digest so patching a
/// single byte anywhere in a multi-gigabyte binary always invalidates the key.
pub fn hash_image_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = StreamingSha256::new();
    let mut buf = vec![0u8; HASH_READ_BUF_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(hasher.finalize())
}

/// Effective host virtual memory page size in bytes.
pub fn current_host_page_size() -> u64 {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf(_SC_PAGESIZE)` queries an immutable host property.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(size)
            .ok()
            .filter(|&size| size > 0)
            .unwrap_or(4096)
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

/// Whether the host uses a compact 2 GiB guest window (`IOS-MEM-1` / `ADV_A64_COMPACT_WINDOW`).
pub fn current_compact_window() -> bool {
    cfg!(target_os = "ios")
        || std::env::var_os("ADV_A64_COMPACT_WINDOW")
            .is_some_and(|value| value == "1" || value == "tight")
}

/// Complete cache key covering schema, guest architecture, binary identity, and host traits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CodeCacheKey {
    /// Logical schema version of the cached translation metadata.
    pub schema_version: u32,
    /// Guest architecture (`GuestArch::X86` or `GuestArch::Amd64`).
    pub guest_arch: GuestArch,
    /// Full-file SHA-256 identity hash of the guest image.
    pub image_identity_hash: [u8; 32],
    /// Effective host ARM64 feature bitmask (`adv_runtime::HostFeatures::get().bits()`).
    pub host_features_bits: u32,
    /// Host page size in bytes (e.g. 4096 or 16384).
    pub host_page_size: u64,
    /// Whether the compact guest address window is active.
    pub compact_window: bool,
}

impl CodeCacheKey {
    /// Builds a key for `guest_arch` and `image_identity_hash` using the current
    /// schema version and live host execution environment.
    pub fn current(guest_arch: GuestArch, image_identity_hash: [u8; 32]) -> Self {
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            guest_arch,
            image_identity_hash,
            host_features_bits: adv_runtime::HostFeatures::get().bits(),
            host_page_size: current_host_page_size(),
            compact_window: current_compact_window(),
        }
    }

    /// Canonical SHA-256 digest over all key fields.
    pub fn digest(&self) -> [u8; 32] {
        let mut buf = [0u8; KEY_DOMAIN.len() + 4 + 1 + 32 + 4 + 8 + 1];
        let mut cursor = 0;
        buf[cursor..cursor + KEY_DOMAIN.len()].copy_from_slice(KEY_DOMAIN);
        cursor += KEY_DOMAIN.len();
        buf[cursor..cursor + 4].copy_from_slice(&self.schema_version.to_le_bytes());
        cursor += 4;
        buf[cursor] = match self.guest_arch {
            GuestArch::X86 => 1,
            GuestArch::Amd64 => 2,
        };
        cursor += 1;
        buf[cursor..cursor + 32].copy_from_slice(&self.image_identity_hash);
        cursor += 32;
        buf[cursor..cursor + 4].copy_from_slice(&self.host_features_bits.to_le_bytes());
        cursor += 4;
        buf[cursor..cursor + 8].copy_from_slice(&self.host_page_size.to_le_bytes());
        cursor += 8;
        buf[cursor] = u8::from(self.compact_window);
        sha256_bytes(&buf)
    }

    /// Lowercase 64-character hex representation of [`Self::digest`].
    pub fn hex_digest(&self) -> String {
        hex_digest(&self.digest())
    }

    fn file_name(&self) -> String {
        format!("{}.{CACHE_EXTENSION}", self.hex_digest())
    }
}

/// Why an on-disk cache file failed integrity or version verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorruptReason {
    TruncatedHeader,
    BadMagic,
    UnsupportedFormatVersion(u32),
    SchemaVersionMismatch { found: u32, expected: u32 },
    KeyDigestMismatch,
    LengthMismatch,
    OversizedEntry,
    ChecksumMismatch,
    MalformedPayload,
}

impl fmt::Display for CorruptReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader => f.write_str("truncated header"),
            Self::BadMagic => f.write_str("invalid cache magic"),
            Self::UnsupportedFormatVersion(v) => write!(f, "unsupported format version {v}"),
            Self::SchemaVersionMismatch { found, expected } => {
                write!(f, "schema version {found} != expected {expected}")
            }
            Self::KeyDigestMismatch => f.write_str("embedded key digest mismatch"),
            Self::LengthMismatch => f.write_str("payload length mismatch"),
            Self::OversizedEntry => f.write_str("entry exceeds cache budget"),
            Self::ChecksumMismatch => f.write_str("payload SHA-256 checksum mismatch"),
            Self::MalformedPayload => f.write_str("malformed translation index payload"),
        }
    }
}

/// Result of a checked cache lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheLookup<T = Vec<u8>> {
    /// Entry passed all header, version, key, and SHA-256 checks.
    Hit(T),
    /// No entry exists for the requested key.
    Miss,
    /// An on-disk file failed verification and was removed cleanly.
    RecoveredCorrupt(CorruptReason),
}

impl<T> CacheLookup<T> {
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Hit(value) => Some(value),
            Self::Miss | Self::RecoveredCorrupt(_) => None,
        }
    }
}

/// Errors returned by checked cache operations.
#[derive(Debug)]
pub enum CacheError {
    /// Cache root path is empty or names a non-directory entry.
    InvalidRoot,
    /// Path traversal component or separator was rejected.
    PathTraversal,
    /// A symlink was encountered at the cache root or entry path and refused.
    Symlink,
    /// Entry path is not a regular file.
    NotRegularFile,
    /// Encoded entry size exceeds the configured total cache disk budget.
    EntryTooLarge { entry_bytes: u64, max_bytes: u64 },
    /// Cache directory could not be reduced within the configured disk budget.
    BudgetExceeded { total_bytes: u64, max_bytes: u64 },
    /// Underlying filesystem I/O error.
    Io(io::Error),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoot => f.write_str("invalid cache root directory"),
            Self::PathTraversal => f.write_str("path traversal rejected in cache path"),
            Self::Symlink => f.write_str("symlink rejected in cache path"),
            Self::NotRegularFile => f.write_str("cache entry is not a regular file"),
            Self::EntryTooLarge {
                entry_bytes,
                max_bytes,
            } => write!(
                f,
                "cache entry ({entry_bytes} bytes) exceeds budget ({max_bytes} bytes)"
            ),
            Self::BudgetExceeded {
                total_bytes,
                max_bytes,
            } => write!(
                f,
                "cache size ({total_bytes} bytes) exceeds budget ({max_bytes} bytes)"
            ),
            Self::Io(err) => write!(f, "cache I/O error: {err}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Snapshot of managed on-disk cache usage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub total_bytes: u64,
    pub max_bytes: u64,
}

/// One indexed guest entry point stored in a [`TranslationIndex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexedEntry {
    /// Guest RVA relative to the image base (64-bit clean for PE32 and PE32+).
    pub rva: u64,
    /// Entry classification tag (`ENTRY_KIND_*`).
    pub kind: u8,
    /// Entry hint flags (`ENTRY_FLAG_*`).
    pub flags: u8,
    /// Observed execution, compilation, or redirect sample weight.
    pub sample_count: u32,
}

/// Versioned translation metadata / code-index payload persisted per image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranslationIndex {
    pub image_base: u64,
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub entries: Vec<IndexedEntry>,
}

/// Validated warm translation hints consumed at session startup from a persisted
/// [`TranslationIndex`], ready to feed engine warm-entry pre-seeding hooks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WarmIndexHints {
    pub key_digest: [u8; 32],
    pub image_base: u64,
    pub entry_rva: u32,
    pub size_of_image: u32,
    /// Deduplicated, image-bounded guest RVAs ordered by priority (sample count desc, RVA asc).
    pub warm_rvas: Vec<u64>,
}

impl WarmIndexHints {
    pub fn rvas(&self) -> &[u64] {
        &self.warm_rvas
    }

    pub fn len(&self) -> usize {
        self.warm_rvas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.warm_rvas.is_empty()
    }
}

/// Outcome of loading and validating the persistent translation index at launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeIndexLoadStatus {
    /// Bypassed via `--no-code-cache` / `tuning.no_code_cache`.
    Disabled,
    /// Cache directory unwritable/unsafe or launch target is not a host PE image.
    Unavailable,
    /// No valid persisted entry existed for this key (cold launch).
    ColdMiss,
    /// A corrupt or stale persisted file was detected and removed cleanly.
    RecoveredCorrupt(CorruptReason),
    /// A validated persisted index was loaded and consumed at session startup.
    WarmHit { entries: usize },
}

/// Session-scoped persistent code-index telemetry installed in `Machine::ext`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeIndexTelemetry {
    pub status: CodeIndexLoadStatus,
    pub key_digest: Option<[u8; 32]>,
    pub warm_hints: Option<WarmIndexHints>,
    pub persisted_entries: Option<usize>,
}

/// Programmatic observer/consumer hook notified at session startup whenever a
/// validated [`WarmIndexHints`] is loaded from the persistent code-index cache.
pub type WarmIndexConsumer = Arc<dyn Fn(&WarmIndexHints) + Send + Sync>;

impl TranslationIndex {
    /// Encodes the translation index into a deterministic little-endian binary payload.
    pub fn encode(&self) -> Vec<u8> {
        let count = self.entries.len().min(MAX_INDEX_ENTRIES);
        let mut out = Vec::with_capacity(INDEX_HEADER_LEN + count * INDEX_RECORD_LEN);
        out.extend_from_slice(&INDEX_MAGIC);
        out.extend_from_slice(&INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.image_base.to_le_bytes());
        out.extend_from_slice(&self.entry_rva.to_le_bytes());
        out.extend_from_slice(&self.size_of_image.to_le_bytes());
        out.extend_from_slice(&(count as u32).to_le_bytes());
        for entry in &self.entries[..count] {
            out.extend_from_slice(&entry.rva.to_le_bytes());
            out.push(entry.kind);
            out.push(entry.flags);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&entry.sample_count.to_le_bytes());
        }
        out
    }

    /// Decodes a binary payload created by [`Self::encode`], rejecting truncated,
    /// oversized, or mismatched payloads.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < INDEX_HEADER_LEN || bytes[0..4] != INDEX_MAGIC {
            return None;
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
        let reserved = u16::from_le_bytes(bytes[6..8].try_into().ok()?);
        if version != INDEX_VERSION || reserved != 0 {
            return None;
        }
        let image_base = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        let entry_rva = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
        let size_of_image = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
        let count = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;
        if count > MAX_INDEX_ENTRIES {
            return None;
        }
        let expected_len = INDEX_HEADER_LEN.checked_add(count.checked_mul(INDEX_RECORD_LEN)?)?;
        if bytes.len() != expected_len {
            return None;
        }
        let mut entries = Vec::with_capacity(count);
        let mut offset = INDEX_HEADER_LEN;
        for _ in 0..count {
            let rva = u64::from_le_bytes(bytes[offset..offset + 8].try_into().ok()?);
            let kind = bytes[offset + 8];
            let flags = bytes[offset + 9];
            let pad = u16::from_le_bytes(bytes[offset + 10..offset + 12].try_into().ok()?);
            if pad != 0 {
                return None;
            }
            let sample_count = u32::from_le_bytes(bytes[offset + 12..offset + 16].try_into().ok()?);
            entries.push(IndexedEntry {
                rva,
                kind,
                flags,
                sample_count,
            });
            offset += INDEX_RECORD_LEN;
        }
        Some(Self {
            image_base,
            entry_rva,
            size_of_image,
            entries,
        })
    }

    /// Validates this index against `meta` and extracts bounded, deduplicated warm
    /// entry RVAs ordered deterministically by sample count descending then RVA ascending.
    ///
    /// Returns `None` if image geometry disagrees or if no valid in-bounds entries exist.
    pub fn validate_for_image(
        &self,
        key: &CodeCacheKey,
        meta: &PeMetadata,
    ) -> Option<WarmIndexHints> {
        if self.image_base != meta.image_base
            || self.entry_rva != meta.entry_rva
            || self.size_of_image != meta.size_of_image
            || meta.size_of_image == 0
        {
            return None;
        }
        let image_limit = u64::from(meta.size_of_image);
        let mut ranked: Vec<(u32, u64)> = self
            .entries
            .iter()
            .filter(|entry| entry.rva < image_limit && entry.sample_count > 0)
            .map(|entry| (entry.sample_count, entry.rva))
            .collect();
        ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen = HashSet::with_capacity(ranked.len());
        let mut warm_rvas = Vec::with_capacity(ranked.len().min(MAX_INDEX_ENTRIES));
        for (_, rva) in ranked {
            if seen.insert(rva) {
                warm_rvas.push(rva);
                if warm_rvas.len() >= MAX_INDEX_ENTRIES {
                    break;
                }
            }
        }
        if warm_rvas.is_empty() {
            return None;
        }
        Some(WarmIndexHints {
            key_digest: key.digest(),
            image_base: meta.image_base,
            entry_rva: meta.entry_rva,
            size_of_image: meta.size_of_image,
            warm_rvas,
        })
    }
}

#[derive(Default)]
struct LruState {
    seq: u64,
    touched: HashMap<String, u64>,
}

impl LruState {
    fn next_seq(&mut self, name: &str) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.touched.insert(name.to_owned(), self.seq);
        self.seq
    }
}

/// Returns a strictly monotonic shared timestamp across all handles in the
/// process so rapid cross-handle writes/reads preserve persisted LRU recency
/// on disk via filesystem `mtime`.
fn next_monotonic_mtime() -> SystemTime {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut prev = LAST_MTIME_NANOS.load(Ordering::Acquire);
    loop {
        // Bump by at least 1 µs on same-tick operations so filesystems with
        // microsecond or nanosecond precision reflect strict recency order.
        let next = if now_nanos <= prev {
            prev.saturating_add(1_000)
        } else {
            now_nanos
        };
        match LAST_MTIME_NANOS.compare_exchange_weak(
            prev,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return UNIX_EPOCH + Duration::from_nanos(next),
            Err(observed) => prev = observed,
        }
    }
}

fn dir_lock_for(root: &Path) -> Arc<Mutex<()>> {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let map = DIR_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        guard
            .entry(canonical)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

#[cfg(unix)]
struct FileLock(File);

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.0` holds a valid open file descriptor until it is dropped.
        unsafe {
            let _ = libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn flock_fd(file: &File, operation: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fd` is an open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, operation) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

struct CacheDirGuard<'a> {
    // Field order guarantees the OS file lock is released before the in-process mutex.
    #[cfg(unix)]
    _flock: Option<FileLock>,
    _process_lock: MutexGuard<'a, ()>,
}

/// Bounded persistent code-index cache rooted at a dedicated directory.
pub struct CodeIndexCache {
    root: PathBuf,
    max_bytes: u64,
    dir_lock: Arc<Mutex<()>>,
    state: Mutex<LruState>,
}

impl fmt::Debug for CodeIndexCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeIndexCache")
            .field("root", &self.root)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl CodeIndexCache {
    /// Opens or creates a bounded persistent cache at `root`, rejecting path
    /// traversal, symlinks, and unwritable directories.
    pub fn open(root: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, CacheError> {
        let root = root.into();
        validate_root_path(&root)?;
        fs::create_dir_all(&root)?;
        verify_real_directory(&root)?;
        probe_writable(&root)?;
        ensure_lock_file(&root)?;
        let dir_lock = dir_lock_for(&root);
        Ok(Self {
            root,
            max_bytes,
            dir_lock,
            state: Mutex::new(LruState::default()),
        })
    }

    /// Opens a persistent cache with automatic safe fallback (`None`) whenever
    /// the cache directory is unwritable, unsafe, or cannot be created.
    pub fn open_or_fallback(root: impl Into<PathBuf>, max_bytes: u64) -> Option<Self> {
        Self::open(root, max_bytes).ok()
    }

    /// Root directory of this cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Configured total disk cap in bytes.
    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Acquires process-wide canonical-path serialization followed by an exclusive
    /// OS `flock` on `.cache.lock` inside `root` for cross-process writer safety.
    fn lock_exclusive(&self) -> Result<CacheDirGuard<'_>, CacheError> {
        let process_lock = self
            .dir_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verify_real_directory(&self.root)?;
        #[cfg(unix)]
        let flock = {
            use std::os::unix::fs::OpenOptionsExt;
            let lock_path = self.root.join(LOCK_FILE_NAME);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
                .map_err(|err| {
                    if err.raw_os_error() == Some(libc::ELOOP) {
                        CacheError::Symlink
                    } else {
                        CacheError::Io(err)
                    }
                })?;
            if !file.metadata()?.is_file() {
                return Err(CacheError::NotRegularFile);
            }
            flock_fd(&file, libc::LOCK_EX)?;
            Some(FileLock(file))
        };
        Ok(CacheDirGuard {
            #[cfg(unix)]
            _flock: flock,
            _process_lock: process_lock,
        })
    }

    /// Acquires process-wide canonical-path serialization followed by a shared
    /// OS `flock` on `.cache.lock` if the lock file exists.
    fn lock_shared(&self) -> Result<CacheDirGuard<'_>, CacheError> {
        let process_lock = self
            .dir_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verify_real_directory(&self.root)?;
        #[cfg(unix)]
        let flock = {
            use std::os::unix::fs::OpenOptionsExt;
            let lock_path = self.root.join(LOCK_FILE_NAME);
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
            {
                Ok(file) => {
                    if !file.metadata()?.is_file() {
                        return Err(CacheError::NotRegularFile);
                    }
                    flock_fd(&file, libc::LOCK_SH)?;
                    Some(FileLock(file))
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(CacheError::Symlink);
                }
                Err(err) => return Err(CacheError::Io(err)),
            }
        };
        Ok(CacheDirGuard {
            #[cfg(unix)]
            _flock: flock,
            _process_lock: process_lock,
        })
    }

    /// Resolves and validates a managed cache entry filename inside `root`,
    /// refusing path traversal components, separators, invalid names, and symlinks.
    pub fn resolve_entry_path(&self, file_name: &str) -> Result<PathBuf, CacheError> {
        validate_entry_name(file_name)?;
        verify_real_directory(&self.root)?;
        let path = self.root.join(file_name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(CacheError::Symlink);
                }
                if !meta.file_type().is_file() {
                    return Err(CacheError::NotRegularFile);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(CacheError::Io(err)),
        }
        Ok(path)
    }

    fn get_checked_locked(
        &self,
        key: &CodeCacheKey,
        remove_corrupt: bool,
    ) -> Result<CacheLookup<Vec<u8>>, CacheError> {
        let name = key.file_name();
        let path = self.resolve_entry_path(&name)?;
        let Some(mut file) = open_regular_readonly(&path)? else {
            return Ok(CacheLookup::Miss);
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(CacheError::NotRegularFile);
        }
        let read_limit = self.max_bytes.max(HEADER_LEN as u64);
        if metadata.len() > read_limit {
            drop(file);
            if remove_corrupt {
                self.remove_corrupt_entry(&name, &path);
            }
            return Ok(CacheLookup::RecoveredCorrupt(CorruptReason::OversizedEntry));
        }
        let mut raw = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
        (&mut file)
            .take(read_limit.saturating_add(1))
            .read_to_end(&mut raw)?;
        if raw.len() as u64 > read_limit {
            drop(file);
            if remove_corrupt {
                self.remove_corrupt_entry(&name, &path);
            }
            return Ok(CacheLookup::RecoveredCorrupt(CorruptReason::OversizedEntry));
        }
        match decode_entry(&raw, key, self.max_bytes) {
            Ok(payload) => {
                let mtime = next_monotonic_mtime();
                let _ = file.set_modified(mtime);
                if let Ok(mut state) = self.state.lock() {
                    state.next_seq(&name);
                }
                Ok(CacheLookup::Hit(payload))
            }
            Err(reason) => {
                drop(file);
                if remove_corrupt {
                    self.remove_corrupt_entry(&name, &path);
                }
                Ok(CacheLookup::RecoveredCorrupt(reason))
            }
        }
    }

    /// Looks up a cached payload with full integrity and version verification.
    ///
    /// Corrupt, truncated, wrong-version, or checksum-mismatched files are
    /// removed cleanly and reported as [`CacheLookup::RecoveredCorrupt`].
    /// Symlinks and path traversal are refused with [`CacheError`].
    pub fn get_checked(&self, key: &CodeCacheKey) -> Result<CacheLookup<Vec<u8>>, CacheError> {
        let lookup = {
            let _guard = self.lock_shared()?;
            self.get_checked_locked(key, false)?
        };
        if matches!(lookup, CacheLookup::RecoveredCorrupt(_)) {
            // Upgrade to the exclusive lock and re-verify before removing so a
            // concurrent writer cannot race corrupt-entry cleanup.
            if let Ok(_guard) = self.lock_exclusive() {
                return self.get_checked_locked(key, true);
            }
        }
        Ok(lookup)
    }

    /// Best-effort lookup returning `None` on miss, corruption recovery, or I/O errors.
    pub fn get(&self, key: &CodeCacheKey) -> Option<Vec<u8>> {
        self.get_checked(key)
            .ok()
            .and_then(CacheLookup::into_option)
    }

    /// Atomically persists `payload` under `key`, syncs the parent directory on
    /// Unix, and enforces the total cache disk cap with deterministic LRU eviction.
    ///
    /// Serializes publication and eviction across all handles and processes
    /// sharing this cache directory. Propagates write, directory-sync,
    /// directory-enumeration, eviction, and budget-enforcement errors cleanly
    /// instead of silently ignoring them.
    pub fn put_checked(&self, key: &CodeCacheKey, payload: &[u8]) -> Result<u64, CacheError> {
        let encoded = encode_entry(key, payload);
        let encoded_len = encoded.len() as u64;
        if self.max_bytes == 0 || encoded_len > self.max_bytes {
            return Err(CacheError::EntryTooLarge {
                entry_bytes: encoded_len,
                max_bytes: self.max_bytes,
            });
        }
        let name = key.file_name();
        let _dir_guard = self.lock_exclusive()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let final_path = self.resolve_entry_path(&name)?;
        let mtime = next_monotonic_mtime();
        self.write_atomic_file(&final_path, &encoded, mtime)?;
        state.next_seq(&name);
        self.enforce_budget_locked(&mut state, Some(&name))
    }

    /// Best-effort atomic store; returns `true` if persisted within budget.
    pub fn put(&self, key: &CodeCacheKey, payload: &[u8]) -> bool {
        self.put_checked(key, payload).is_ok()
    }

    /// Loads and decodes a typed [`TranslationIndex`], applying `validate` to
    /// the decoded index.
    ///
    /// If decoding or `validate` rejects the payload, upgrades to the exclusive
    /// directory lock and re-reads/re-validates the on-disk entry before
    /// unlinking it so a concurrent writer's fresh valid entry is never deleted.
    pub fn load_validated_index_checked<T, F>(
        &self,
        key: &CodeCacheKey,
        mut validate: F,
    ) -> Result<CacheLookup<(TranslationIndex, T)>, CacheError>
    where
        F: FnMut(&TranslationIndex) -> Option<T>,
    {
        match self.get_checked(key)? {
            CacheLookup::Hit(bytes) => {
                if let Some(index) = TranslationIndex::decode(&bytes)
                    && let Some(validated) = validate(&index)
                {
                    return Ok(CacheLookup::Hit((index, validated)));
                }
                if let Ok(_guard) = self.lock_exclusive() {
                    match self.get_checked_locked(key, true)? {
                        CacheLookup::Hit(rechecked) => {
                            if let Some(index) = TranslationIndex::decode(&rechecked)
                                && let Some(validated) = validate(&index)
                            {
                                return Ok(CacheLookup::Hit((index, validated)));
                            }
                            let name = key.file_name();
                            if let Ok(path) = self.resolve_entry_path(&name) {
                                self.remove_corrupt_entry(&name, &path);
                            }
                            return Ok(CacheLookup::RecoveredCorrupt(
                                CorruptReason::MalformedPayload,
                            ));
                        }
                        CacheLookup::Miss => return Ok(CacheLookup::Miss),
                        CacheLookup::RecoveredCorrupt(reason) => {
                            return Ok(CacheLookup::RecoveredCorrupt(reason));
                        }
                    }
                }
                Ok(CacheLookup::RecoveredCorrupt(
                    CorruptReason::MalformedPayload,
                ))
            }
            CacheLookup::Miss => Ok(CacheLookup::Miss),
            CacheLookup::RecoveredCorrupt(reason) => Ok(CacheLookup::RecoveredCorrupt(reason)),
        }
    }

    /// Loads and decodes a typed [`TranslationIndex`], removing corrupt payloads cleanly.
    pub fn load_index_checked(
        &self,
        key: &CodeCacheKey,
    ) -> Result<CacheLookup<TranslationIndex>, CacheError> {
        match self.load_validated_index_checked(key, |_| Some(()))? {
            CacheLookup::Hit((index, ())) => Ok(CacheLookup::Hit(index)),
            CacheLookup::Miss => Ok(CacheLookup::Miss),
            CacheLookup::RecoveredCorrupt(reason) => Ok(CacheLookup::RecoveredCorrupt(reason)),
        }
    }

    /// Best-effort typed index lookup.
    pub fn load_index(&self, key: &CodeCacheKey) -> Option<TranslationIndex> {
        self.load_index_checked(key)
            .ok()
            .and_then(CacheLookup::into_option)
    }

    /// Best-effort atomic persistence of a typed [`TranslationIndex`].
    pub fn store_index(&self, key: &CodeCacheKey, index: &TranslationIndex) -> bool {
        self.put(key, &index.encode())
    }

    /// Checked atomic persistence of a typed [`TranslationIndex`].
    pub fn store_index_checked(
        &self,
        key: &CodeCacheKey,
        index: &TranslationIndex,
    ) -> Result<u64, CacheError> {
        self.put_checked(key, &index.encode())
    }

    /// Removes a single entry if present, refusing symlinks.
    pub fn remove(&self, key: &CodeCacheKey) -> Result<bool, CacheError> {
        let name = key.file_name();
        let _dir_guard = self.lock_exclusive()?;
        let path = self.resolve_entry_path(&name)?;
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Ok(mut state) = self.state.lock() {
                    state.touched.remove(&name);
                }
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(CacheError::Io(err)),
        }
    }

    /// Returns current managed entry count and total byte usage.
    pub fn stats(&self) -> Result<CacheStats, CacheError> {
        let _dir_guard = self.lock_shared()?;
        verify_real_directory(&self.root)?;
        let mut entries = 0usize;
        let mut total_bytes = 0u64;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CacheError::Io(err)),
            };
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_entry_name(&name).is_err() {
                continue;
            }
            match fs::symlink_metadata(entry.path()) {
                Ok(meta) if meta.file_type().is_file() => {
                    entries += 1;
                    total_bytes = total_bytes.saturating_add(meta.len());
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(CacheError::Io(err)),
            }
        }
        Ok(CacheStats {
            entries,
            total_bytes,
            max_bytes: self.max_bytes,
        })
    }

    fn remove_corrupt_entry(&self, name: &str, path: &Path) {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file()) {
            let _ = fs::remove_file(path);
        }
        if let Ok(mut state) = self.state.lock() {
            state.touched.remove(name);
        }
    }

    fn write_atomic_file(
        &self,
        final_path: &Path,
        encoded: &[u8],
        mtime: SystemTime,
    ) -> Result<(), CacheError> {
        let (temp_path, mut temp_file) = create_unique_temp_file(&self.root)?;
        let write_result = (|| -> Result<(), CacheError> {
            temp_file.write_all(encoded)?;
            temp_file.sync_data()?;
            let _ = temp_file.set_modified(mtime);
            drop(temp_file);
            // Re-verify the destination was not swapped for a symlink before rename.
            match fs::symlink_metadata(final_path) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(CacheError::Symlink),
                Ok(meta) if !meta.file_type().is_file() => return Err(CacheError::NotRegularFile),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(CacheError::Io(err)),
            }
            fs::rename(&temp_path, final_path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
            return write_result;
        }
        sync_directory(&self.root)?;
        Ok(())
    }

    fn enforce_budget_locked(
        &self,
        state: &mut LruState,
        keep_name: Option<&str>,
    ) -> Result<u64, CacheError> {
        verify_real_directory(&self.root)?;
        let read_dir = fs::read_dir(&self.root)?;
        let now = SystemTime::now();
        struct Candidate {
            name: String,
            path: PathBuf,
            len: u64,
            mtime: SystemTime,
            seq: Option<u64>,
        }
        let mut candidates = Vec::new();
        let mut total_bytes = 0u64;
        for entry in read_dir {
            let entry = entry?;
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CacheError::Io(err)),
            };
            // Never follow or delete symlinks or subdirectories.
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let path = entry.path();
            if name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX) {
                if let Ok(meta) = fs::symlink_metadata(&path)
                    && meta.file_type().is_file()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|m| now.duration_since(m).ok())
                        .is_some_and(|age| age >= STALE_TEMP_AGE)
                {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if validate_entry_name(&name).is_err() {
                continue;
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CacheError::Io(err)),
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let len = meta.len();
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let seq = state.touched.get(&name).copied();
            total_bytes = total_bytes.saturating_add(len);
            candidates.push(Candidate {
                name,
                path,
                len,
                mtime,
                seq,
            });
        }
        if total_bytes <= self.max_bytes {
            return Ok(0);
        }
        // Cross-handle deterministic LRU order: persisted filesystem mtime is
        // primary so entries written or hit by another handle are never evicted
        // ahead of older entries; local sequence and filename break equal-mtime ties.
        candidates.sort_by(|a, b| {
            a.mtime
                .cmp(&b.mtime)
                .then_with(|| a.seq.cmp(&b.seq))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut evicted = 0u64;
        for candidate in candidates {
            if total_bytes <= self.max_bytes {
                break;
            }
            if keep_name == Some(candidate.name.as_str()) {
                continue;
            }
            match fs::symlink_metadata(&candidate.path) {
                Ok(meta) if !meta.file_type().is_file() => continue,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    state.touched.remove(&candidate.name);
                    total_bytes = total_bytes.saturating_sub(candidate.len);
                    continue;
                }
                Err(err) => return Err(CacheError::Io(err)),
            }
            match fs::remove_file(&candidate.path) {
                Ok(()) => {
                    state.touched.remove(&candidate.name);
                    total_bytes = total_bytes.saturating_sub(candidate.len);
                    evicted += 1;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    state.touched.remove(&candidate.name);
                    total_bytes = total_bytes.saturating_sub(candidate.len);
                }
                Err(err) => return Err(CacheError::Io(err)),
            }
        }
        if total_bytes > self.max_bytes {
            return Err(CacheError::BudgetExceeded {
                total_bytes,
                max_bytes: self.max_bytes,
            });
        }
        Ok(evicted)
    }
}

fn encode_entry(key: &CodeCacheKey, payload: &[u8]) -> Vec<u8> {
    let key_digest = key.digest();
    let payload_sha = sha256_bytes(payload);
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&CACHE_MAGIC);
    out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&key.schema_version.to_le_bytes());
    out.extend_from_slice(&key_digest);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&payload_sha);
    out.extend_from_slice(payload);
    out
}

fn decode_entry(
    raw: &[u8],
    expected_key: &CodeCacheKey,
    max_bytes: u64,
) -> Result<Vec<u8>, CorruptReason> {
    if raw.len() < HEADER_LEN {
        return Err(CorruptReason::TruncatedHeader);
    }
    if raw[0..8] != CACHE_MAGIC {
        return Err(CorruptReason::BadMagic);
    }
    let format_version = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    if format_version != CACHE_FORMAT_VERSION {
        return Err(CorruptReason::UnsupportedFormatVersion(format_version));
    }
    let schema_version = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    if schema_version != expected_key.schema_version {
        return Err(CorruptReason::SchemaVersionMismatch {
            found: schema_version,
            expected: expected_key.schema_version,
        });
    }
    if raw[16..48] != expected_key.digest() {
        return Err(CorruptReason::KeyDigestMismatch);
    }
    let payload_len = u64::from_le_bytes(raw[48..56].try_into().unwrap());
    let Some(total_expected) = (HEADER_LEN as u64).checked_add(payload_len) else {
        return Err(CorruptReason::LengthMismatch);
    };
    if total_expected > max_bytes {
        return Err(CorruptReason::OversizedEntry);
    }
    if raw.len() as u64 != total_expected {
        return Err(CorruptReason::LengthMismatch);
    }
    let payload = &raw[HEADER_LEN..];
    let expected_checksum = &raw[56..88];
    if sha256_bytes(payload) != expected_checksum {
        return Err(CorruptReason::ChecksumMismatch);
    }
    Ok(payload.to_vec())
}

fn validate_root_path(root: &Path) -> Result<(), CacheError> {
    if root.as_os_str().is_empty() {
        return Err(CacheError::InvalidRoot);
    }
    for component in root.components() {
        if matches!(component, Component::ParentDir) {
            return Err(CacheError::PathTraversal);
        }
    }
    match fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CacheError::Symlink);
            }
            if !meta.file_type().is_dir() {
                return Err(CacheError::InvalidRoot);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(CacheError::Io(err)),
    }
    Ok(())
}

fn verify_real_directory(root: &Path) -> Result<(), CacheError> {
    let meta = fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() {
        return Err(CacheError::Symlink);
    }
    if !meta.file_type().is_dir() {
        return Err(CacheError::InvalidRoot);
    }
    Ok(())
}

fn validate_entry_name(name: &str) -> Result<(), CacheError> {
    if name.is_empty()
        || name.starts_with('.')
        || name.contains(['/', '\\', '\0'])
        || name.contains("..")
    {
        return Err(CacheError::PathTraversal);
    }
    let Some(stem) = name.strip_suffix(&format!(".{CACHE_EXTENSION}")) else {
        return Err(CacheError::PathTraversal);
    };
    if stem.len() != 64
        || !stem
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(CacheError::PathTraversal);
    }
    Ok(())
}

fn open_regular_readonly(path: &Path) -> Result<Option<File>, CacheError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Err(CacheError::Symlink),
        Err(err) => Err(CacheError::Io(err)),
    }
}

#[cfg(unix)]
fn sync_directory(dir: &Path) -> Result<(), CacheError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                CacheError::Symlink
            } else {
                CacheError::Io(err)
            }
        })?;
    file.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_dir: &Path) -> Result<(), CacheError> {
    Ok(())
}

fn create_unique_temp_file(root: &Path) -> Result<(PathBuf, File), CacheError> {
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("{TEMP_PREFIX}{pid}-{seq}{TEMP_SUFFIX}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            #[cfg(unix)]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Err(CacheError::Symlink),
            Err(err) => return Err(CacheError::Io(err)),
        }
    }
    Err(CacheError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temp cache file",
    )))
}

fn probe_writable(root: &Path) -> Result<(), CacheError> {
    let (path, file) = create_unique_temp_file(root)?;
    drop(file);
    let _ = fs::remove_file(&path);
    Ok(())
}

#[cfg(unix)]
fn ensure_lock_file(root: &Path) -> Result<(), CacheError> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock_path = root.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                CacheError::Symlink
            } else {
                CacheError::Io(err)
            }
        })?;
    if !file.metadata()?.is_file() {
        return Err(CacheError::NotRegularFile);
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_lock_file(_root: &Path) -> Result<(), CacheError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::PeSubsystem;
    use std::io::{Seek, SeekFrom};

    fn temp_cache_dir(label: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "adv-shell-code-cache-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_key(seed: u8) -> CodeCacheKey {
        CodeCacheKey {
            schema_version: CACHE_SCHEMA_VERSION,
            guest_arch: GuestArch::X86,
            image_identity_hash: sha256_bytes(&[seed; 64]),
            host_features_bits: 0x0001_0007,
            host_page_size: 16_384,
            compact_window: false,
        }
    }

    fn sample_pe_meta(arch: GuestArch) -> PeMetadata {
        PeMetadata {
            arch,
            machine: arch.machine(),
            optional_magic: arch.optional_magic(),
            characteristics: 0x0102,
            subsystem: PeSubsystem::Gui,
            image_base: match arch {
                GuestArch::X86 => 0x0040_0000,
                GuestArch::Amd64 => 0x1_4000_0000,
            },
            entry_rva: 0x1000,
            size_of_image: 0x4_0000,
            sections: 3,
            is_dll: false,
            dotnet: false,
        }
    }

    #[test]
    fn streaming_sha256_matches_nist_vectors_and_reference_across_chunk_splits() {
        let vectors = [
            (
                b"".as_slice(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                b"abc".as_slice(),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".as_slice(),
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
        ];
        for (input, expected) in vectors {
            assert_eq!(hex_digest(&sha256_bytes(input)), expected);
            assert_eq!(hex_digest(&sha256_bytes(input)), adv_report::sha256(input));
        }

        // Verify block boundary lengths and arbitrary chunk splits match `adv_report::sha256`.
        for len in [
            0usize, 1, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129, 70_000,
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) ^ 0x5a) as u8)
                .collect();
            let expected = adv_report::sha256(&data);
            assert_eq!(hex_digest(&sha256_bytes(&data)), expected, "len={len}");
            let mut streamed = StreamingSha256::new();
            for chunk in data.chunks(13) {
                streamed.update(chunk);
            }
            assert_eq!(
                hex_digest(&streamed.finalize()),
                expected,
                "chunked len={len}"
            );
        }
    }

    #[test]
    fn full_streaming_file_hash_detects_single_byte_patch_in_middle_of_large_file() {
        let dir = temp_cache_dir("large-stream");
        let exe_path = dir.join("large-game.exe");
        // 33 MiB (> 32 MiB) written in fixed 64 KiB chunks.
        let total_len: usize = 33 * 1024 * 1024;
        let block = vec![0x3cu8; 64 * 1024];
        {
            let mut f = File::create(&exe_path).unwrap();
            for _ in 0..(total_len / block.len()) {
                f.write_all(&block).unwrap();
            }
            f.sync_data().unwrap();
        }
        let hash_before = hash_image_file(&exe_path).unwrap();
        let key_before = CodeCacheKey {
            image_identity_hash: hash_before,
            ..sample_key(1)
        };

        // Patch 1 single byte in the exact middle (keeping exact file length).
        let middle_offset = (total_len / 2 + 12_345) as u64;
        {
            let mut f = OpenOptions::new().write(true).open(&exe_path).unwrap();
            f.seek(SeekFrom::Start(middle_offset)).unwrap();
            f.write_all(&[0x3c ^ 0x01]).unwrap();
            f.sync_data().unwrap();
        }
        assert_eq!(fs::metadata(&exe_path).unwrap().len(), total_len as u64);

        let hash_after = hash_image_file(&exe_path).unwrap();
        let key_after = CodeCacheKey {
            image_identity_hash: hash_after,
            ..sample_key(1)
        };
        assert_ne!(hash_before, hash_after);
        assert_ne!(key_before.digest(), key_after.digest());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn round_trip_hit_and_typed_translation_index_persist_across_reopen() {
        let dir = temp_cache_dir("roundtrip");
        let key = sample_key(1);
        let payload = b"translation-metadata-v1-payload";

        {
            let cache = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
            assert_eq!(cache.get_checked(&key).unwrap(), CacheLookup::Miss);
            assert_eq!(cache.put_checked(&key, payload).unwrap(), 0);
            assert_eq!(
                cache.get_checked(&key).unwrap(),
                CacheLookup::Hit(payload.to_vec())
            );
            let stats = cache.stats().unwrap();
            assert_eq!(stats.entries, 1);
            assert_eq!(stats.total_bytes, (HEADER_LEN + payload.len()) as u64);
        }

        // Reopen from disk and verify exact hit with no stray temp files left behind.
        let reopened = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
        assert_eq!(reopened.get(&key).as_deref(), Some(payload.as_slice()));
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            entries.iter().all(|name| !name.starts_with(TEMP_PREFIX)),
            "stray temp files remained: {entries:?}"
        );
        let managed: Vec<_> = entries
            .iter()
            .filter(|name| name.as_str() != LOCK_FILE_NAME)
            .collect();
        assert_eq!(managed.len(), 1);
        assert!(managed[0].ends_with(".hcidx"));

        // Typed TranslationIndex round-trip and validation/dedup for AMD64.
        let key64 = CodeCacheKey {
            guest_arch: GuestArch::Amd64,
            ..sample_key(2)
        };
        let meta64 = sample_pe_meta(GuestArch::Amd64);
        let index = TranslationIndex {
            image_base: meta64.image_base,
            entry_rva: meta64.entry_rva,
            size_of_image: meta64.size_of_image,
            entries: vec![
                IndexedEntry {
                    rva: 0x1000,
                    kind: ENTRY_KIND_IMAGE_ENTRY,
                    flags: ENTRY_FLAG_WARM_HINT,
                    sample_count: 42,
                },
                IndexedEntry {
                    rva: 0x2450,
                    kind: ENTRY_KIND_NATIVE,
                    flags: ENTRY_FLAG_WARM_HINT | ENTRY_FLAG_COMPILED,
                    sample_count: 1024,
                },
                // Duplicate lower-priority RVA and out-of-bounds RVA are filtered on consume.
                IndexedEntry {
                    rva: 0x2450,
                    kind: ENTRY_KIND_CALLER_SITE,
                    flags: ENTRY_FLAG_WARM_HINT,
                    sample_count: 5,
                },
                IndexedEntry {
                    rva: u64::from(meta64.size_of_image) + 0x100,
                    kind: ENTRY_KIND_NATIVE,
                    flags: ENTRY_FLAG_WARM_HINT,
                    sample_count: 9999,
                },
            ],
        };
        assert!(reopened.store_index(&key64, &index));
        let loaded = reopened.load_index(&key64).unwrap();
        assert_eq!(loaded, index);
        let hints = loaded.validate_for_image(&key64, &meta64).unwrap();
        assert_eq!(hints.rvas(), &[0x2450, 0x1000]);

        // Mismatched PE geometry rejects stale index cleanly.
        let mut altered_meta = meta64.clone();
        altered_meta.entry_rva += 0x10;
        assert!(loaded.validate_for_image(&key64, &altered_meta).is_none());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn u64_max_budget_round_trips_without_overflow() {
        let dir = temp_cache_dir("u64max");
        let cache = CodeIndexCache::open(&dir, u64::MAX).unwrap();
        let key = sample_key(77);
        let payload = b"max-budget-payload";
        assert_eq!(cache.put_checked(&key, payload).unwrap(), 0);
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::Hit(payload.to_vec())
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalidates_on_image_arch_features_page_size_compact_window_and_schema_changes() {
        let dir = temp_cache_dir("invalidation");
        let cache = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();

        let base = sample_key(7);
        assert!(cache.put(&base, b"baseline-entry"));
        assert_eq!(
            cache.get(&base).as_deref(),
            Some(b"baseline-entry".as_slice())
        );

        let patched_image = CodeCacheKey {
            image_identity_hash: sha256_bytes(b"patched-game-binary"),
            ..base
        };
        let different_arch = CodeCacheKey {
            guest_arch: GuestArch::Amd64,
            ..base
        };
        let different_features = CodeCacheKey {
            host_features_bits: 0,
            ..base
        };
        let different_page_size = CodeCacheKey {
            host_page_size: 4096,
            ..base
        };
        let compact_window = CodeCacheKey {
            compact_window: true,
            ..base
        };
        let bumped_schema = CodeCacheKey {
            schema_version: CACHE_SCHEMA_VERSION + 1,
            ..base
        };

        let variants = [
            ("image", patched_image),
            ("arch", different_arch),
            ("host_features", different_features),
            ("page_size", different_page_size),
            ("compact_window", compact_window),
            ("schema_version", bumped_schema),
        ];
        for (label, variant) in variants {
            assert_ne!(
                base.digest(),
                variant.digest(),
                "{label} change must produce a distinct SHA-256 key"
            );
            assert_eq!(
                cache.get_checked(&variant).unwrap(),
                CacheLookup::Miss,
                "{label} change must cleanly miss cached entry"
            );
        }

        // File hashing reflects binary patches cleanly.
        let bin_path = dir.join("guest.exe");
        fs::write(&bin_path, b"MZ\x00\x00original-code-bytes").unwrap();
        let h1 = hash_image_file(&bin_path).unwrap();
        fs::write(&bin_path, b"MZ\x00\x00patched!-code-bytes").unwrap();
        let h2 = hash_image_file(&bin_path).unwrap();
        assert_ne!(h1, h2);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recovers_cleanly_from_corrupt_truncated_wrong_version_and_mismatched_files() {
        let dir = temp_cache_dir("corrupt");
        let cache = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
        let key = sample_key(9);
        let entry_path = dir.join(key.file_name());

        // 1. Corrupt payload byte -> checksum mismatch + file removed.
        assert!(cache.put(&key, b"integrity-protected-payload"));
        let mut bytes = fs::read(&entry_path).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        fs::write(&entry_path, &bytes).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::ChecksumMismatch)
        );
        assert!(!entry_path.exists());

        // 2. Truncated header -> rejected + removed.
        fs::write(&entry_path, b"HITCIDX").unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::TruncatedHeader)
        );
        assert!(!entry_path.exists());

        // 3. Bad magic -> rejected + removed.
        let mut bad_magic = encode_entry(&key, b"abc");
        bad_magic[0] = b'X';
        fs::write(&entry_path, &bad_magic).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::BadMagic)
        );
        assert!(!entry_path.exists());

        // 4. Unsupported binary format version -> rejected + removed.
        let mut bad_fmt = encode_entry(&key, b"abc");
        bad_fmt[8..12].copy_from_slice(&(CACHE_FORMAT_VERSION + 99).to_le_bytes());
        fs::write(&entry_path, &bad_fmt).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::UnsupportedFormatVersion(
                CACHE_FORMAT_VERSION + 99
            ))
        );
        assert!(!entry_path.exists());

        // 5. Embedded schema version mismatch -> rejected + removed.
        let mut bad_schema = encode_entry(&key, b"abc");
        bad_schema[12..16].copy_from_slice(&(CACHE_SCHEMA_VERSION + 5).to_le_bytes());
        fs::write(&entry_path, &bad_schema).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::SchemaVersionMismatch {
                found: CACHE_SCHEMA_VERSION + 5,
                expected: CACHE_SCHEMA_VERSION,
            })
        );
        assert!(!entry_path.exists());

        // 6. Swapped key digest (wrong entry copied into another key's filename).
        let other = sample_key(10);
        fs::write(&entry_path, encode_entry(&other, b"swapped")).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::KeyDigestMismatch)
        );
        assert!(!entry_path.exists());

        // 7. Trailing garbage bytes -> length mismatch + removed.
        let mut trailing = encode_entry(&key, b"abc");
        trailing.push(0x42);
        fs::write(&entry_path, &trailing).unwrap();
        assert_eq!(
            cache.get_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::LengthMismatch)
        );
        assert!(!entry_path.exists());

        // 8. Valid envelope carrying malformed TranslationIndex payload -> removed cleanly.
        assert!(cache.put(&key, b"not-a-valid-tidx-payload"));
        assert_eq!(
            cache.load_index_checked(&key).unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::MalformedPayload)
        );
        assert!(!entry_path.exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_path_traversal_and_symlinks() {
        let dir = temp_cache_dir("security");
        let cache_dir = dir.join("cache");
        let outside = dir.join("outside.txt");
        fs::write(&outside, b"secret-outside-data").unwrap();

        // Path traversal in root path is refused.
        let traversal_root = cache_dir.join("..").join("escape");
        assert!(matches!(
            CodeIndexCache::open(&traversal_root, DEFAULT_MAX_CACHE_BYTES),
            Err(CacheError::PathTraversal)
        ));

        let cache = CodeIndexCache::open(&cache_dir, DEFAULT_MAX_CACHE_BYTES).unwrap();

        // Path traversal and invalid entry names are refused.
        for bad in [
            "",
            ".",
            "..",
            "../outside.txt",
            "sub/entry.hcidx",
            "sub\\entry.hcidx",
            ".hidden.hcidx",
            "not-a-64-hex-hash.hcidx",
            &format!("{}.txt", "a".repeat(64)),
            &format!("{}.hcidx", "A".repeat(64)),
        ] {
            assert!(
                matches!(
                    cache.resolve_entry_path(bad),
                    Err(CacheError::PathTraversal)
                ),
                "expected PathTraversal for {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlink root directory is refused.
            let link_root = dir.join("link-root");
            symlink(&cache_dir, &link_root).unwrap();
            assert!(matches!(
                CodeIndexCache::open(&link_root, DEFAULT_MAX_CACHE_BYTES),
                Err(CacheError::Symlink)
            ));
            assert!(
                CodeIndexCache::open_or_fallback(&link_root, DEFAULT_MAX_CACHE_BYTES).is_none()
            );

            // Symlink planted at a cache entry path is refused on both get and put,
            // and never reads, overwrites, or deletes the outside target.
            let key = sample_key(33);
            let link_entry = cache_dir.join(key.file_name());
            symlink(&outside, &link_entry).unwrap();
            assert!(matches!(cache.get_checked(&key), Err(CacheError::Symlink)));
            assert!(matches!(
                cache.put_checked(&key, b"overwrite-attempt"),
                Err(CacheError::Symlink)
            ));
            assert!(matches!(cache.remove(&key), Err(CacheError::Symlink)));
            assert_eq!(fs::read(&outside).unwrap(), b"secret-outside-data");
            assert!(
                fs::symlink_metadata(&link_entry)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            // Symlinks inside the cache directory are ignored (never followed or deleted)
            // when enforcing the LRU disk budget.
            let small_cache = CodeIndexCache::open(&cache_dir, 250).unwrap();
            let k_a = sample_key(34);
            let k_b = sample_key(35);
            assert!(small_cache.put(&k_a, &[0xaa; 112]));
            assert!(small_cache.put(&k_b, &[0xbb; 112]));
            assert_eq!(fs::read(&outside).unwrap(), b"secret-outside-data");
            assert!(
                fs::symlink_metadata(&link_entry)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            fs::remove_file(&link_entry).unwrap();

            // Symlink planted at the lock file path is also refused on open, put, and get.
            let lock_dir = dir.join("lock-symlink");
            fs::create_dir_all(&lock_dir).unwrap();
            let lock_file = lock_dir.join(LOCK_FILE_NAME);
            symlink(&outside, &lock_file).unwrap();
            assert!(matches!(
                CodeIndexCache::open(&lock_dir, DEFAULT_MAX_CACHE_BYTES),
                Err(CacheError::Symlink)
            ));
            fs::remove_file(&lock_file).unwrap();
            let lock_cache = CodeIndexCache::open(&lock_dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
            fs::remove_file(&lock_file).unwrap();
            symlink(&outside, &lock_file).unwrap();
            assert!(matches!(
                lock_cache.put_checked(&k_a, b"blocked"),
                Err(CacheError::Symlink)
            ));
            assert!(matches!(
                lock_cache.get_checked(&k_a),
                Err(CacheError::Symlink)
            ));
            assert_eq!(fs::read(&outside).unwrap(), b"secret-outside-data");
            fs::remove_file(&lock_file).unwrap();
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enforces_disk_budget_with_deterministic_lru_eviction() {
        let dir = temp_cache_dir("lru");
        // Each encoded entry is HEADER_LEN (88) + 112 = 200 bytes.
        // Budget of 450 bytes fits at most 2 entries (400 bytes), never 3 (600 bytes).
        let payload_len = 112;
        let entry_size = (HEADER_LEN + payload_len) as u64;
        assert_eq!(entry_size, 200);
        let max_bytes = 450;

        let k1 = sample_key(1);
        let k2 = sample_key(2);
        let k3 = sample_key(3);
        let k4 = sample_key(4);
        let p1 = vec![0x11u8; payload_len];
        let p2 = vec![0x22u8; payload_len];
        let p3 = vec![0x33u8; payload_len];
        let p4 = vec![0x44u8; payload_len];

        {
            let cache = CodeIndexCache::open(&dir, max_bytes).unwrap();
            assert_eq!(cache.put_checked(&k1, &p1).unwrap(), 0);
            assert_eq!(cache.put_checked(&k2, &p2).unwrap(), 0);
            assert_eq!(cache.stats().unwrap().total_bytes, 400);

            // Touch k1 so k2 becomes the least recently used entry.
            assert_eq!(cache.get(&k1).as_deref(), Some(p1.as_slice()));

            // Inserting k3 must evict k2 (not k1!).
            assert_eq!(cache.put_checked(&k3, &p3).unwrap(), 1);
            let stats = cache.stats().unwrap();
            assert!(stats.total_bytes <= max_bytes);
            assert_eq!(stats.entries, 2);
            assert_eq!(cache.get(&k2), None);
            assert_eq!(cache.get(&k1).as_deref(), Some(p1.as_slice()));
            assert_eq!(cache.get(&k3).as_deref(), Some(p3.as_slice()));

            // Oversized entry is rejected cleanly without evicting k1 or k3.
            let oversized = vec![0x99u8; max_bytes as usize];
            assert!(matches!(
                cache.put_checked(&k4, &oversized),
                Err(CacheError::EntryTooLarge { .. })
            ));
            assert_eq!(cache.stats().unwrap().entries, 2);
            assert!(cache.get(&k1).is_some());
            assert!(cache.get(&k3).is_some());
        }

        // Reopen cache cleanly: k3 was read AFTER k1 above, so k1 is now older than k3.
        // Inserting k4 across a fresh process instance must evict k1 deterministically.
        {
            let reopened = CodeIndexCache::open(&dir, max_bytes).unwrap();
            assert_eq!(reopened.put_checked(&k4, &p4).unwrap(), 1);
            let stats = reopened.stats().unwrap();
            assert!(stats.total_bytes <= max_bytes);
            assert_eq!(stats.entries, 2);
            assert_eq!(reopened.get(&k1), None);
            assert_eq!(reopened.get(&k3).as_deref(), Some(p3.as_slice()));
            assert_eq!(reopened.get(&k4).as_deref(), Some(p4.as_slice()));
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cross_handle_lru_orders_by_shared_filesystem_recency() {
        let dir = temp_cache_dir("two-handles");
        let payload_len = 112;
        let max_bytes = 450; // Fits 2 entries (200 bytes each), evicts oldest on 3rd.

        let handle_a = CodeIndexCache::open(&dir, max_bytes).unwrap();
        let handle_b = CodeIndexCache::open(&dir, max_bytes).unwrap();

        let k1 = sample_key(101);
        let k2 = sample_key(102);
        let k3 = sample_key(103);
        let k4 = sample_key(104);
        let p1 = vec![0x11u8; payload_len];
        let p2 = vec![0x22u8; payload_len];
        let p3 = vec![0x33u8; payload_len];
        let p4 = vec![0x44u8; payload_len];

        // A writes K1 -> B writes K2 -> A writes K3:
        // K1 is oldest across shared filesystem recency and must be evicted; K2 + K3 survive.
        assert_eq!(handle_a.put_checked(&k1, &p1).unwrap(), 0);
        assert_eq!(handle_b.put_checked(&k2, &p2).unwrap(), 0);
        assert_eq!(handle_a.put_checked(&k3, &p3).unwrap(), 1);

        assert_eq!(handle_a.get(&k1), None);
        assert_eq!(handle_b.get(&k2).as_deref(), Some(p2.as_slice()));
        assert_eq!(handle_a.get(&k3).as_deref(), Some(p3.as_slice()));

        // B hits K2 (refreshing K2's persisted mtime ahead of K3) -> A writes K4:
        // K3 is now older than K2, so K3 is evicted and K2 + K4 survive.
        assert_eq!(handle_b.get(&k2).as_deref(), Some(p2.as_slice()));
        assert_eq!(handle_a.put_checked(&k4, &p4).unwrap(), 1);
        assert_eq!(handle_a.get(&k3), None);
        assert_eq!(handle_a.get(&k2).as_deref(), Some(p2.as_slice()));
        assert_eq!(handle_b.get(&k4).as_deref(), Some(p4.as_slice()));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_writers_sharing_directory_under_one_entry_budget_preserve_one_valid_winner() {
        use std::sync::Barrier;
        use std::thread;

        let dir = temp_cache_dir("concurrent-writers");
        let payload_len = 112;
        let entry_bytes = (HEADER_LEN + payload_len) as u64;
        assert_eq!(entry_bytes, 200);
        // Fits exactly 1 entry (200 bytes); 2 entries (400 bytes) exceed budget.
        let max_bytes = 250;

        let canonical_dir = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let handle_a = Arc::new(CodeIndexCache::open(&dir, max_bytes).unwrap());
        let handle_b = Arc::new(CodeIndexCache::open(&canonical_dir, max_bytes).unwrap());
        let rounds = 48usize;
        let start_barrier = Arc::new(Barrier::new(2));
        let end_barrier = Arc::new(Barrier::new(2));

        let make_key = |round: usize, writer: u8| -> CodeCacheKey {
            let mut seed = [0u8; 16];
            seed[0..8].copy_from_slice(&(round as u64).to_le_bytes());
            seed[8] = writer;
            CodeCacheKey {
                image_identity_hash: sha256_bytes(&seed),
                ..sample_key(writer)
            }
        };

        let a_cache = Arc::clone(&handle_a);
        let a_start = Arc::clone(&start_barrier);
        let a_end = Arc::clone(&end_barrier);
        let thread_a = thread::spawn(move || {
            let mut observations = Vec::with_capacity(rounds);
            for round in 0..rounds {
                let key_a = make_key(round, 1);
                let key_b = make_key(round, 2);
                let payload_a = vec![(round as u8).wrapping_mul(3) ^ 0xa5; payload_len];
                let payload_b = vec![(round as u8).wrapping_mul(5) ^ 0x5a; payload_len];

                a_start.wait();
                let put_a = a_cache.put_checked(&key_a, &payload_a);
                a_end.wait();

                let stats = a_cache.stats();
                let hit_a = a_cache.get_checked(&key_a);
                let hit_b = a_cache.get_checked(&key_b);
                observations.push((round, put_a, stats, hit_a, hit_b, payload_a, payload_b));
            }
            observations
        });

        let b_cache = Arc::clone(&handle_b);
        let b_start = Arc::clone(&start_barrier);
        let b_end = Arc::clone(&end_barrier);
        let thread_b = thread::spawn(move || {
            let mut results = Vec::with_capacity(rounds);
            for round in 0..rounds {
                let key_b = make_key(round, 2);
                let payload_b = vec![(round as u8).wrapping_mul(5) ^ 0x5a; payload_len];

                b_start.wait();
                let put_b = b_cache.put_checked(&key_b, &payload_b);
                b_end.wait();
                results.push((round, put_b));
            }
            results
        });

        let observations_a = thread_a.join().unwrap();
        let results_b = thread_b.join().unwrap();

        for ((round, put_a, stats, hit_a, hit_b, payload_a, payload_b), (round_b, put_b)) in
            observations_a.into_iter().zip(results_b)
        {
            assert_eq!(round, round_b);
            assert!(
                put_a.is_ok(),
                "round {round}: concurrent writer A failed: {put_a:?}"
            );
            assert!(
                put_b.is_ok(),
                "round {round}: concurrent writer B failed: {put_b:?}"
            );
            let stats = stats.expect("stats must succeed");
            assert_eq!(
                stats.entries, 1,
                "round {round}: exactly one winning entry must survive"
            );
            assert_eq!(stats.total_bytes, entry_bytes);
            let hit_a = hit_a.expect("get_checked(A) must succeed");
            let hit_b = hit_b.expect("get_checked(B) must succeed");
            let survivors = [
                matches!(&hit_a, CacheLookup::Hit(bytes) if bytes == &payload_a),
                matches!(&hit_b, CacheLookup::Hit(bytes) if bytes == &payload_b),
            ]
            .into_iter()
            .filter(|&ok| ok)
            .count();
            assert_eq!(
                survivors, 1,
                "round {round}: expected exactly one intact winner (hit_a={hit_a:?}, hit_b={hit_b:?})"
            );
        }

        let final_stats = handle_a.stats().unwrap();
        assert_eq!(final_stats.entries, 1);
        assert!(final_stats.total_bytes <= max_bytes);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_validated_index_revalidates_under_exclusive_lock_before_removal() {
        let dir = temp_cache_dir("validated-recheck");
        let cache = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
        let meta = sample_pe_meta(GuestArch::X86);
        let key = sample_key(88);

        let stale = TranslationIndex {
            image_base: meta.image_base,
            entry_rva: meta.entry_rva + 0x20, // Mismatched entry RVA.
            size_of_image: meta.size_of_image,
            entries: vec![IndexedEntry {
                rva: 0x1000,
                kind: ENTRY_KIND_INTERPRETED,
                flags: ENTRY_FLAG_WARM_HINT,
                sample_count: 1,
            }],
        };
        let fresh = TranslationIndex {
            image_base: meta.image_base,
            entry_rva: meta.entry_rva,
            size_of_image: meta.size_of_image,
            entries: vec![IndexedEntry {
                rva: 0x1400,
                kind: ENTRY_KIND_INTERPRETED,
                flags: ENTRY_FLAG_WARM_HINT,
                sample_count: 7,
            }],
        };

        // Case 1: Entry stays invalid on re-check -> removed cleanly under exclusive lock.
        assert!(cache.store_index(&key, &stale));
        assert_eq!(
            cache
                .load_validated_index_checked(&key, |index| index.validate_for_image(&key, &meta))
                .unwrap(),
            CacheLookup::RecoveredCorrupt(CorruptReason::MalformedPayload)
        );
        assert_eq!(cache.stats().unwrap().entries, 0);

        // Case 2: Simulated concurrent writer replaces stale entry with fresh valid entry
        // between initial shared check and exclusive re-validation -> fresh entry is preserved
        // and returned as a Hit rather than deleted!
        let writer = CodeIndexCache::open(&dir, DEFAULT_MAX_CACHE_BYTES).unwrap();
        assert!(cache.store_index(&key, &stale));
        let mut calls = 0usize;
        let result = cache
            .load_validated_index_checked(&key, |index| {
                calls += 1;
                let hints = index.validate_for_image(&key, &meta);
                if calls == 1 && hints.is_none() {
                    // Simulate another writer publishing a fresh valid replacement
                    // after the shared lock is released and before exclusive re-check.
                    // Note: the validator runs after lock_shared() has already dropped.
                    assert!(writer.store_index(&key, &fresh));
                }
                hints
            })
            .unwrap();
        assert_eq!(calls, 2);
        match result {
            CacheLookup::Hit((loaded, hints)) => {
                assert_eq!(loaded, fresh);
                assert_eq!(hints.rvas(), &[0x1400]);
            }
            other => {
                panic!("expected fresh concurrent replacement to survive as Hit, got {other:?}")
            }
        }
        assert_eq!(cache.load_index(&key).as_ref(), Some(&fresh));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn put_checked_propagates_budget_enforcement_and_eviction_errors() {
        let dir = temp_cache_dir("budget-err");
        let max_bytes = 450;
        let payload = vec![0x55u8; 112];
        let k1 = sample_key(51);
        let k2 = sample_key(52);
        let k3 = sample_key(53);

        let cache = CodeIndexCache::open(&dir, max_bytes).unwrap();
        assert_eq!(cache.put_checked(&k1, &payload).unwrap(), 0);
        assert_eq!(cache.put_checked(&k2, &payload).unwrap(), 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Root ignores directory mode bits; only assert permission errors when non-root.
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                // Mode 0o311 allows file creation/rename but denies reading/syncing the
                // cache directory for budget enforcement, so `put_checked` must return Err.
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o311)).unwrap();
                let res = cache.put_checked(&k3, &payload);
                assert!(
                    matches!(res, Err(CacheError::Io(_))),
                    "expected Err(CacheError::Io) when directory cannot be enumerated/synced, got {res:?}"
                );

                // Mode 0o555 allows read_dir but denies unlink during eviction.
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
                // Ensure 3 entries exist on disk temporarily by writing k3 directly under a
                // larger handle, then enforce smaller budget on read-only dir.
                let wide = CodeIndexCache::open(&dir, 4096).unwrap();
                assert_eq!(wide.put_checked(&k3, &payload).unwrap(), 0);
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
                let mut state = cache.state.lock().unwrap();
                let evict_res = cache.enforce_budget_locked(&mut state, Some(&k3.file_name()));
                drop(state);
                assert!(
                    matches!(evict_res, Err(CacheError::Io(_))),
                    "expected Err(CacheError::Io) when eviction unlink fails, got {evict_res:?}"
                );

                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unwritable_cache_dir_falls_back_safely_without_panicking() {
        let dir = temp_cache_dir("fallback");

        // Regular file at cache root -> open fails, open_or_fallback returns None.
        let file_root = dir.join("not-a-dir");
        fs::write(&file_root, b"file").unwrap();
        assert!(matches!(
            CodeIndexCache::open(&file_root, DEFAULT_MAX_CACHE_BYTES),
            Err(CacheError::InvalidRoot)
        ));
        assert!(CodeIndexCache::open_or_fallback(&file_root, DEFAULT_MAX_CACHE_BYTES).is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = dir.join("readonly");
            fs::create_dir_all(&ro_dir).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            // Root user can still write to 0o555 dirs; only assert when non-root.
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                assert!(
                    CodeIndexCache::open_or_fallback(&ro_dir, DEFAULT_MAX_CACHE_BYTES).is_none()
                );
            }
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fs::remove_dir_all(&dir).unwrap();
    }
}
