//! Per-game Save Sets (`存档集`), content-addressable snapshot store (CAS),
//! crash-safe two-phase materialization, physical slot ledger and local
//! export/import orchestration (HOST-SAVE-7).
//!
//! Safety invariants enforced throughout this module:
//! 1. Physical Slot Isolation: slot ledger keys use canonical host paths, so
//!    two games with `GameDir/savedata` or separate `ProgramFiles` never
//!    collide; only genuinely shared paths (such as C: drive) compare across
//!    games, and cross-game captures always use the occupant game's own roots.
//! 2. Backup-Before-Mutate: every destructive disk/registry operation captures
//!    and `fsync`s (file + parent dir) a verified live snapshot into CAS before
//!    altering any file or registry key.
//! 3. Two-Phase Staging + Per-Game TX Journal: target files are staged, SHA-256
//!    verified and `fsync`ed, and `games/<id>/pending-save-tx.json` is
//!    persisted before replacement. Interrupted transactions block only the
//!    affected game and recover the union of rollback and target registry keys.
//! 4. Empty & Executable Guardrails: automatic switches never wipe non-empty
//!    saves with an empty target; imports reject executables, system paths and
//!    unresolved `NeedsTarget` plans; deletes never remove executables or
//!    clear unsafe directories.
//! 5. Storage-Friendly Retention & GC: shared CAS blob deduplication,
//!    conditional DEFLATE compression, per-game auto-backup caps/budgets and
//!    serialized mark-and-sweep GC.

use crate::library::{self, Library, LibraryGame};
use crate::save_archive::{
    AlignmentConfidence, ImportMode, ImportPlan, PackageManifest, PlanContext, PortableRegTree,
    PortableRegValue, SnapshotFile, SnapshotGroup, SnapshotRegistryGroup, build_import_plan,
    encode_hitode_package, encode_raw_zip, filter_safe_reg_bytes, is_blocked_executable_path,
    is_safe_save_registry_key, is_unsafe_import_target, load_import_source, sha256_hex,
    should_compress_name,
};
use crate::saves::{
    self, Anchor, IgnoredRule, LocationKind, SaveProfile, TrackSource, TrackedLocation,
    normalize_nfc, resolve_host_path, sanitize_rel_path,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

type Reply<T> = Result<T, String>;

const SETS_INDEX_FILE: &str = "save-sets.json";
const PHYSICAL_SLOTS_FILE: &str = "physical-slots.json";
const PENDING_TX_FILE: &str = "pending-save-tx.json";
const STORE_VERSION: u32 = 1;
const DEFAULT_SET_NAME: &str = "default";

const BLOB_HEADER_RAW: u8 = 0x00;
const BLOB_HEADER_DEFLATE: u8 = 0x01;
const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_SNAPSHOT_FILES: usize = 4096;
const MAX_AUTO_BACKUPS_PER_GAME: usize = 5;
const AUTO_BACKUP_SOFT_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const GC_GRACE_SECS: u64 = 600;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

type FpCacheKey = (PathBuf, u64, i64, i64, u32);
static EXE_FP_CACHE: LazyLock<Mutex<HashMap<FpCacheKey, LaunchFingerprint>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchFingerprint {
    pub exe_name: String,
    pub exe_sha256: String,
    pub codepage: u32,
}

impl LaunchFingerprint {
    pub fn key(&self) -> String {
        format!("{}#cp{}", self.exe_sha256, self.codepage)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RevisionKind {
    ActiveHead,
    Manual,
    PreImport,
    PreSwitch,
    PreRestore,
}

impl RevisionKind {
    pub fn is_auto_backup(self) -> bool {
        matches!(self, Self::PreImport | Self::PreSwitch | Self::PreRestore)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSetMeta {
    pub version: u32,
    pub set_id: String,
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_key: Option<String>,
    /// User-chosen display name, or `"default"` for the initial set (localized by UI).
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<LaunchFingerprint>,
    #[serde(default)]
    pub profile: SaveProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_rev: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSaveSets {
    pub version: u32,
    pub active_set_id: String,
    pub set_ids: Vec<String>,
    #[serde(default)]
    pub by_launch_key: BTreeMap<String, String>,
    /// If set, after the next play session finishes, automatically switch back
    /// to this save set (e.g. one-shot full-CG viewing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary_revert_to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRevision {
    pub version: u32,
    pub rev_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_rev: Option<String>,
    pub set_id: String,
    pub kind: RevisionKind,
    #[serde(default)]
    pub pinned: bool,
    /// Optional user-supplied note; automatic backups leave this `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub groups: Vec<SnapshotGroup>,
    #[serde(default)]
    pub registry_groups: Vec<SnapshotRegistryGroup>,
    pub total_bytes: u64,
    pub content_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalSlotEntry {
    pub set_id: String,
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev_id: Option<String>,
    /// Concrete anchor-relative file paths currently materialized in this slot.
    #[serde(default)]
    pub materialized_files: Vec<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalSlotLedger {
    pub version: u32,
    /// Keyed by `"host:<canonical_lower_host_path>"` so distinct games'
    /// `GameDir` / `ProgramFiles` directories NEVER collide.
    #[serde(default)]
    pub file_slots: BTreeMap<String, PhysicalSlotEntry>,
    /// Keyed by `"reg:<lower_logical_key>"`.
    #[serde(default)]
    pub reg_slots: BTreeMap<String, PhysicalSlotEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingTransaction {
    pub tx_id: String,
    pub game_id: String,
    pub op: String,
    pub rollback_set_id: String,
    pub rollback_rev_id: String,
    pub target_set_id: String,
    pub target_rev_id: String,
    /// Additional vendor registry roots touched by an external `.reg` import.
    #[serde(default)]
    pub extra_reg_roots: Vec<String>,
    pub staging_dir: PathBuf,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryAction {
    Rollback,
    Retry,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRevisionSummary {
    pub rev_id: String,
    pub set_id: String,
    pub kind: RevisionKind,
    pub pinned: bool,
    pub label: Option<String>,
    pub created_at: u64,
    pub file_count: usize,
    pub registry_count: usize,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSetSummary {
    pub set_id: String,
    pub name: String,
    pub active: bool,
    pub compat: Option<LaunchFingerprint>,
    pub location_count: usize,
    pub registry_count: usize,
    pub head_rev: Option<String>,
    pub backup_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSaveSetsView {
    pub game_id: String,
    pub active_set_id: String,
    pub temporary_revert_to: Option<String>,
    pub sets: Vec<SaveSetSummary>,
    pub pending_tx: Option<PendingTransaction>,
    pub backup_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "status")]
pub enum LaunchSaveCheck {
    Ready {
        set_id: String,
        set_name: String,
        will_swap: bool,
    },
    NewLaunchVariant {
        current_set_id: String,
        current_set_name: String,
        suggested_name: String,
        fingerprint: LaunchFingerprint,
    },
    PendingTxBlocked {
        tx: PendingTransaction,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteImportRequest {
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub target_set_id: Option<String>,
    #[serde(default)]
    pub create_new_set_name: Option<String>,
    /// When importing into a newly created OR non-active existing save set,
    /// whether to immediately materialize it onto disk and make it active.
    #[serde(default)]
    pub switch_to_new_set: bool,
    #[serde(default)]
    pub revert_after_run: bool,
    pub mode: ImportMode,
    #[serde(default)]
    pub override_anchor: Option<Anchor>,
    #[serde(default)]
    pub override_path: Option<String>,
    #[serde(default)]
    pub override_kind: Option<LocationKind>,
    #[serde(default)]
    pub override_strip_prefix: Option<String>,
    /// Optional explicit subset of `source_rel` entries selected by the user.
    #[serde(default)]
    pub selected_files: Option<Vec<String>>,
    /// Explicit list of `.reg` files the user opted into importing.
    /// External `.reg` files are NEVER imported unless listed here.
    #[serde(default)]
    pub selected_reg_files: Option<Vec<String>>,
    #[serde(default)]
    pub allow_empty_overwrite: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub set_id: String,
    pub rev_id: String,
    pub backup_rev_id: String,
    pub files_written: usize,
    pub registry_entries: usize,
    pub switched: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub removed_revisions: usize,
    pub removed_blobs: usize,
    pub freed_bytes: u64,
}

/// Abstracts live Wine registry export/restore so core engine logic is 100%
/// unit-testable offline and delegates to `adv_shell::Execution` in production.
pub trait RegistryIo {
    fn export_trees(
        &self,
        logical_keys: &[String],
    ) -> Result<BTreeMap<String, PortableRegTree>, String>;
    fn restore_trees(
        &self,
        managed_roots: &[String],
        trees: &BTreeMap<String, PortableRegTree>,
    ) -> Result<usize, String>;
    fn import_reg_file(&self, reg_path: &Path) -> Result<usize, String>;
}

#[cfg(any(
    test,
    not(any(target_os = "macos", target_os = "android", target_os = "ios"))
))]
pub struct NoopRegistryIo;

#[cfg(any(
    test,
    not(any(target_os = "macos", target_os = "android", target_os = "ios"))
))]
impl RegistryIo for NoopRegistryIo {
    fn export_trees(
        &self,
        _logical_keys: &[String],
    ) -> Result<BTreeMap<String, PortableRegTree>, String> {
        Ok(BTreeMap::new())
    }
    fn restore_trees(
        &self,
        _managed_roots: &[String],
        _trees: &BTreeMap<String, PortableRegTree>,
    ) -> Result<usize, String> {
        Ok(0)
    }
    fn import_reg_file(&self, _reg_path: &Path) -> Result<usize, String> {
        Ok(0)
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
struct LiveRegistryIo<'a> {
    app: &'a AppHandle,
    game: &'a LibraryGame,
    game_data_dir: PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl<'a> LiveRegistryIo<'a> {
    fn options(&self) -> Result<adv_shell::Options, String> {
        let exe = self.game.folder.join(&self.game.exe);
        let mut options = adv_shell::Options::new(exe, self.game_data_dir.clone());
        options.codepage = Some(self.game.codepage);
        options.install_dir = self.game.program_files.clone();
        crate::drive::apply(self.app, &mut options)?;
        let app_data = self.app.path().app_data_dir().map_err(|e| e.to_string())?;
        crate::distribution::prepare_in(&app_data)?;
        Ok(options)
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl RegistryIo for LiveRegistryIo<'_> {
    fn export_trees(
        &self,
        logical_keys: &[String],
    ) -> Result<BTreeMap<String, PortableRegTree>, String> {
        if logical_keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        let options = self.options()?;
        let exported = self
            .app
            .state::<adv_shell::Execution>()
            .export_registry_trees(options, logical_keys.to_vec())?;
        Ok(exported
            .into_iter()
            .map(|(root, tree)| {
                let portable: PortableRegTree = tree
                    .into_iter()
                    .map(|(sub, vals)| {
                        let list = vals
                            .into_iter()
                            .map(|v| PortableRegValue::from_raw(v.name, v.kind, &v.data))
                            .collect();
                        (sub, list)
                    })
                    .collect();
                (root, portable)
            })
            .collect())
    }

    fn restore_trees(
        &self,
        managed_roots: &[String],
        trees: &BTreeMap<String, PortableRegTree>,
    ) -> Result<usize, String> {
        if managed_roots.is_empty() && trees.is_empty() {
            return Ok(0);
        }
        let options = self.options()?;
        let mut native_trees: BTreeMap<String, adv_shell::RegistryTree> = BTreeMap::new();
        for (root, tree) in trees {
            let mut sub_map = BTreeMap::new();
            for (sub, vals) in tree {
                let mut native_vals = Vec::with_capacity(vals.len());
                for v in vals {
                    native_vals.push(adv_shell::RegistryValue {
                        name: v.name.clone(),
                        kind: v.kind,
                        data: v.decode_data()?,
                    });
                }
                sub_map.insert(sub.clone(), native_vals);
            }
            native_trees.insert(root.clone(), sub_map);
        }
        self.app
            .state::<adv_shell::Execution>()
            .restore_registry_trees(options, managed_roots.to_vec(), native_trees)
    }

    fn import_reg_file(&self, reg_path: &Path) -> Result<usize, String> {
        let options = self.options()?;
        let report = self
            .app
            .state::<adv_shell::Execution>()
            .import_registry(options, reg_path.to_path_buf())?;
        Ok(report.entries)
    }
}

/// Host filesystem roots needed to read/write saves for one game.
#[derive(Clone, Debug)]
pub struct HostRoots<'a> {
    pub data_dir: &'a Path,
    pub game_folder: &'a Path,
    pub exe: &'a str,
    pub drive_c: &'a Path,
    pub program_files: Option<&'a Path>,
    pub codepage: u32,
}

// ---------------------------------------------------------------------------
// Path helpers, atomic fsync (file + parent dir), cached exe fingerprinting
// ---------------------------------------------------------------------------

fn new_random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let mut out = format!("{prefix}_{}", library::now());
    out.push('_');
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn store_root(data_dir: &Path) -> PathBuf {
    data_dir.join("save-store")
}

fn blobs_root(data_dir: &Path) -> PathBuf {
    store_root(data_dir).join("blobs")
}

fn sets_root(data_dir: &Path) -> PathBuf {
    store_root(data_dir).join("sets")
}

fn staging_root(data_dir: &Path) -> PathBuf {
    store_root(data_dir).join("staging")
}

fn set_dir(data_dir: &Path, set_id: &str) -> io::Result<PathBuf> {
    if !valid_id(set_id) {
        return Err(io::Error::other("invalid save set identifier"));
    }
    Ok(sets_root(data_dir).join(set_id))
}

fn set_meta_path(data_dir: &Path, set_id: &str) -> io::Result<PathBuf> {
    Ok(set_dir(data_dir, set_id)?.join("meta.json"))
}

fn set_revs_dir(data_dir: &Path, set_id: &str) -> io::Result<PathBuf> {
    Ok(set_dir(data_dir, set_id)?.join("revs"))
}

fn rev_path(data_dir: &Path, set_id: &str, rev_id: &str) -> io::Result<PathBuf> {
    if !valid_id(rev_id) {
        return Err(io::Error::other("invalid revision identifier"));
    }
    Ok(set_revs_dir(data_dir, set_id)?.join(format!("{rev_id}.json")))
}

fn game_sets_path(data_dir: &Path, game_id: &str) -> io::Result<PathBuf> {
    if !valid_id(game_id) {
        return Err(io::Error::other("invalid game identifier"));
    }
    Ok(data_dir.join("games").join(game_id).join(SETS_INDEX_FILE))
}

fn physical_slots_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PHYSICAL_SLOTS_FILE)
}

fn pending_tx_path(data_dir: &Path, game_id: &str) -> io::Result<PathBuf> {
    if !valid_id(game_id) {
        return Err(io::Error::other("invalid game identifier"));
    }
    Ok(data_dir.join("games").join(game_id).join(PENDING_TX_FILE))
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn write_atomic_fsync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(".{file_name}.{}-{seq}.tmp", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_parent_dir(path);
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_atomic_fsync(path, &bytes)
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    let Ok(bytes) = fs::read(path) else {
        return T::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn canon_missing(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) {
        tail.push(name.to_os_string());
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut out = canon_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Checks that the volume containing `path` has at least `needed * 2.5` free bytes.
pub fn check_disk_space(path: &Path, needed_bytes: u64) -> Result<(), String> {
    if needed_bytes == 0 {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let mut probe = path;
        while !probe.exists() {
            let Some(parent) = probe.parent() else {
                return Ok(());
            };
            probe = parent;
        }
        let Ok(cpath) = CString::new(probe.as_os_str().as_bytes()) else {
            return Ok(());
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc == 0 {
            #[allow(clippy::unnecessary_cast)]
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            let required = needed_bytes
                .saturating_mul(5)
                .saturating_div(2)
                .max(needed_bytes.saturating_add(1024 * 1024));
            if avail < required {
                return Err(format!(
                    "insufficient disk space: need at least {} MiB available, only {} MiB free",
                    required / (1024 * 1024),
                    avail / (1024 * 1024)
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Computes a SHA-256 fingerprint of the main executable + codepage, cached by
/// `(canonical_path, size, mtime_sec, mtime_nsec, codepage)`.
pub fn compute_launch_fingerprint(exe_path: &Path, codepage: u32) -> io::Result<LaunchFingerprint> {
    let canon = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    let meta = fs::metadata(&canon)?;
    let (mtime_s, mtime_ns) = mtime_parts(&meta);
    let cache_key = (canon.clone(), meta.len(), mtime_s, mtime_ns, codepage);
    if let Some(cached) = EXE_FP_CACHE.lock().unwrap().get(&cache_key).cloned() {
        return Ok(cached);
    }

    let mut file = File::open(&canon)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    let exe_name = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("game.exe")
        .to_owned();
    let fp = LaunchFingerprint {
        exe_name,
        exe_sha256: hex,
        codepage,
    };
    EXE_FP_CACHE.lock().unwrap().insert(cache_key, fp.clone());
    Ok(fp)
}

fn mtime_parts(meta: &fs::Metadata) -> (i64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        #[allow(clippy::unnecessary_cast)]
        (meta.mtime() as i64, meta.mtime_nsec() as i64)
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64))
    }
}

// ---------------------------------------------------------------------------
// CAS Blob Store (shared dedup + conditional DEFLATE + strict SHA-256 check)
// ---------------------------------------------------------------------------

pub struct CasStore<'a> {
    data_dir: &'a Path,
}

impl<'a> CasStore<'a> {
    pub fn new(data_dir: &'a Path) -> Self {
        Self { data_dir }
    }

    fn blob_path(&self, sha256: &str) -> Result<PathBuf, String> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid blob sha256: {sha256}"));
        }
        Ok(blobs_root(self.data_dir)
            .join(&sha256[..2])
            .join(format!("{sha256}.blob")))
    }

    /// Stores `data` content-addressed by SHA-256, deduplicating if already
    /// present and refreshing mtime to prevent GC races.
    pub fn put_blob(&self, name_hint: &str, data: &[u8]) -> Result<(String, u64), String> {
        if data.len() > MAX_BLOB_BYTES {
            return Err(format!(
                "file {name_hint} exceeds single-blob limit ({} bytes)",
                data.len()
            ));
        }
        let sha = sha256_hex(data);
        let path = self.blob_path(&sha)?;
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
        {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
            return Ok((sha, meta.len()));
        }
        let mut encoded = Vec::new();
        if data.len() >= 64 && should_compress_name(name_hint) {
            let deflated = miniz_oxide::deflate::compress_to_vec(data, 6);
            if deflated.len() * 10 < data.len() * 9 {
                encoded.reserve(1 + deflated.len());
                encoded.push(BLOB_HEADER_DEFLATE);
                encoded.extend_from_slice(&deflated);
            }
        }
        if encoded.is_empty() {
            encoded.reserve(1 + data.len());
            encoded.push(BLOB_HEADER_RAW);
            encoded.extend_from_slice(data);
        }
        write_atomic_fsync(&path, &encoded).map_err(|e| format!("write blob {sha}: {e}"))?;
        Ok((sha, encoded.len() as u64))
    }

    /// Reads and verifies a blob by its expected SHA-256 digest.
    pub fn get_blob(&self, expected_sha: &str) -> Result<Vec<u8>, String> {
        let path = self.blob_path(expected_sha)?;
        let raw = fs::read(&path).map_err(|e| format!("read blob {expected_sha}: {e}"))?;
        let (&header, payload) = raw
            .split_first()
            .ok_or_else(|| format!("empty corrupt blob {expected_sha}"))?;
        let plain = match header {
            BLOB_HEADER_RAW => payload.to_vec(),
            BLOB_HEADER_DEFLATE => {
                miniz_oxide::inflate::decompress_to_vec_with_limit(payload, MAX_BLOB_BYTES)
                    .map_err(|e| format!("inflate blob {expected_sha}: {e:?}"))?
            }
            other => return Err(format!("unknown blob header {other} for {expected_sha}")),
        };
        if sha256_hex(&plain) != expected_sha {
            return Err(format!("blob {expected_sha} failed SHA-256 verification"));
        }
        Ok(plain)
    }

    pub fn blob_disk_size(&self, sha256: &str) -> u64 {
        self.blob_path(sha256)
            .ok()
            .and_then(|p| fs::symlink_metadata(p).ok())
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len())
    }
}

// ---------------------------------------------------------------------------
// Metadata, index, ledger & per-game transaction persistence
// ---------------------------------------------------------------------------

pub fn load_set_meta(data_dir: &Path, set_id: &str) -> Option<SaveSetMeta> {
    let path = set_meta_path(data_dir, set_id).ok()?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save_set_meta(data_dir: &Path, meta: &SaveSetMeta) -> io::Result<()> {
    let path = set_meta_path(data_dir, &meta.set_id)?;
    write_json_atomic(&path, meta)
}

pub fn load_revision(data_dir: &Path, set_id: &str, rev_id: &str) -> Option<SaveRevision> {
    let path = rev_path(data_dir, set_id, rev_id).ok()?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_revision(data_dir: &Path, rev: &SaveRevision) -> io::Result<()> {
    let path = rev_path(data_dir, &rev.set_id, &rev.rev_id)?;
    write_json_atomic(&path, rev)
}

pub fn list_set_revisions(data_dir: &Path, set_id: &str) -> Vec<SaveRevision> {
    let Ok(dir) = set_revs_dir(data_dir, set_id) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut revs = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_file())
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(rev) = serde_json::from_slice::<SaveRevision>(&bytes)
        {
            revs.push(rev);
        }
    }
    revs.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.rev_id.cmp(&a.rev_id))
    });
    revs
}

pub fn load_physical_slots(data_dir: &Path) -> PhysicalSlotLedger {
    read_json_or_default(&physical_slots_path(data_dir))
}

fn save_physical_slots(data_dir: &Path, ledger: &PhysicalSlotLedger) -> io::Result<()> {
    write_json_atomic(&physical_slots_path(data_dir), ledger)
}

pub fn load_pending_tx(data_dir: &Path, game_id: &str) -> Option<PendingTransaction> {
    let path = pending_tx_path(data_dir, game_id).ok()?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn list_all_pending_txs(data_dir: &Path) -> Vec<PendingTransaction> {
    let mut out = Vec::new();
    let games_dir = data_dir.join("games");
    let Ok(entries) = fs::read_dir(games_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path().join(PENDING_TX_FILE);
        if let Ok(bytes) = fs::read(path)
            && let Ok(tx) = serde_json::from_slice::<PendingTransaction>(&bytes)
        {
            out.push(tx);
        }
    }
    out.sort_by_key(|tx| tx.created_at);
    out
}

fn save_pending_tx(data_dir: &Path, tx: &PendingTransaction) -> io::Result<()> {
    let path = pending_tx_path(data_dir, &tx.game_id)?;
    write_json_atomic(&path, tx)
}

fn clear_pending_tx(data_dir: &Path, game_id: &str) {
    if let Ok(path) = pending_tx_path(data_dir, game_id) {
        let _ = fs::remove_file(&path);
        sync_parent_dir(&path);
    }
}

/// Ensures `game_id` has a valid `GameSaveSets` index.
///
/// - Seamlessly migrates any legacy `games/<id>/save-profile.json`.
/// - If `save-sets.json` is corrupt or references a missing active set, moves
///   the corrupt file aside (`save-sets.json.bad-<ts>`) and recovers any intact
///   sets belonging to `game_id` from `save-store/sets/` before creating a new
///   default set.
pub fn ensure_game_sets(
    data_dir: &Path,
    game_id: &str,
    work_key: Option<String>,
) -> io::Result<GameSaveSets> {
    let idx_path = game_sets_path(data_dir, game_id)?;
    let had_existing_file = fs::symlink_metadata(&idx_path).is_ok();
    if had_existing_file {
        let bytes = fs::read(&idx_path).ok();
        if let Some(ref raw) = bytes {
            if let Ok(index) = serde_json::from_slice::<GameSaveSets>(raw)
                && load_set_meta(data_dir, &index.active_set_id).is_some()
            {
                return Ok(index);
            }
            if saves::has_newer_schema_version(raw, STORE_VERSION) {
                return Err(io::Error::other(format!(
                    "save-sets index for {game_id} uses a newer schema version than supported ({STORE_VERSION})"
                )));
            }
        }
        // Move corrupt or broken index aside before recovering (HOST-SAVE-6/7).
        let bad = idx_path.with_extension(format!("json.bad-{}", library::now()));
        let _ = fs::rename(&idx_path, &bad);
        sync_parent_dir(&idx_path);
        eprintln!(
            "corrupt save-sets index for {game_id} moved aside to {}",
            bad.display()
        );
    }

    // Recover any intact SaveSetMeta files belonging to this game from save-store/sets/.
    let mut recovered: Vec<SaveSetMeta> = Vec::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(id) = entry.file_name().to_str()
                && let Some(meta) = load_set_meta(data_dir, id)
                && meta.game_id == game_id
            {
                recovered.push(meta);
            }
        }
    }
    if !recovered.is_empty() {
        recovered.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        let active_set_id = recovered[0].set_id.clone();
        let mut by_launch_key = BTreeMap::new();
        let set_ids: Vec<String> = recovered
            .iter()
            .map(|m| {
                if let Some(fp) = &m.compat {
                    by_launch_key
                        .entry(fp.key())
                        .or_insert_with(|| m.set_id.clone());
                }
                m.set_id.clone()
            })
            .collect();
        let index = GameSaveSets {
            version: STORE_VERSION,
            active_set_id,
            set_ids,
            by_launch_key,
            temporary_revert_to: None,
        };
        write_json_atomic(&idx_path, &index)?;
        return Ok(index);
    }

    let existing_profile = saves::load_profile(data_dir, game_id);
    let now = library::now();
    let set_id = new_random_id("set");
    let meta = SaveSetMeta {
        version: STORE_VERSION,
        set_id: set_id.clone(),
        game_id: game_id.to_owned(),
        work_key,
        name: DEFAULT_SET_NAME.into(),
        compat: None,
        profile: existing_profile,
        head_rev: None,
        created_at: now,
        updated_at: now,
    };
    save_set_meta(data_dir, &meta)?;

    let index = GameSaveSets {
        version: STORE_VERSION,
        active_set_id: set_id.clone(),
        set_ids: vec![set_id],
        by_launch_key: BTreeMap::new(),
        temporary_revert_to: None,
    };
    write_json_atomic(&idx_path, &index)?;
    Ok(index)
}

fn save_game_sets(data_dir: &Path, game_id: &str, index: &GameSaveSets) -> io::Result<()> {
    let idx_path = game_sets_path(data_dir, game_id)?;
    write_json_atomic(&idx_path, index)
}

/// Synchronizes the active save set's `SaveProfile` back to the legacy
/// `games/<id>/save-profile.json` file so existing readers always stay current.
pub fn sync_legacy_profile_mirror(data_dir: &Path, game_id: &str, profile: &SaveProfile) {
    let _ = saves::save_profile(data_dir, game_id, profile);
}

/// Loads the active save set's `SaveProfile` (creating/migrating if needed).
pub fn load_active_profile(data_dir: &Path, game_id: &str) -> SaveProfile {
    if let Ok(index) = ensure_game_sets(data_dir, game_id, None)
        && let Some(meta) = load_set_meta(data_dir, &index.active_set_id)
    {
        return meta.profile;
    }
    saves::load_profile(data_dir, game_id)
}

/// Updates the `SaveProfile` of a specific save set (or active set if `set_id` is None),
/// keeping the legacy mirror and physical slot ledger (when `roots` provided) up to date.
pub fn update_set_profile<F>(
    data_dir: &Path,
    game_id: &str,
    set_id: Option<&str>,
    work_key: Option<String>,
    roots: Option<&HostRoots<'_>>,
    mutate: F,
) -> Result<(String, SaveProfile, bool), String>
where
    F: FnOnce(&mut SaveProfile) -> bool,
{
    let index = ensure_game_sets(data_dir, game_id, work_key).map_err(|e| e.to_string())?;
    let target_id = set_id
        .map(str::to_owned)
        .unwrap_or_else(|| index.active_set_id.clone());
    let mut meta = load_set_meta(data_dir, &target_id)
        .ok_or_else(|| format!("save set not found: {target_id}"))?;
    let changed = mutate(&mut meta.profile);
    if changed {
        meta.updated_at = library::now();
        save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
        if target_id == index.active_set_id {
            sync_legacy_profile_mirror(data_dir, game_id, &meta.profile);
        }
        if let Some(r) = roots {
            record_set_slots_in_ledger(data_dir, &meta, r, None);
        }
    }
    Ok((target_id, meta.profile, changed))
}

/// Resolves a portable `(anchor, path)` into a canonical host physical slot key
/// (`"host:<canonical_lower_path>"`) so separate games' `GameDir` /
/// `ProgramFiles` directories NEVER collide while shared C: drive locations do.
fn host_slot_key(anchor: Anchor, path: &str, roots: &HostRoots<'_>) -> Option<String> {
    let resolved = resolve_host_path(
        anchor,
        path,
        roots.game_folder,
        roots.drive_c,
        roots.program_files,
    )?;
    let canon = canon_missing(&resolved);
    let folded = normalize_nfc(&canon.to_string_lossy())
        .trim_end_matches('/')
        .to_ascii_lowercase();
    Some(format!("host:{folded}"))
}

fn slot_reg_key(key: &str) -> String {
    format!("reg:{}", key.to_ascii_lowercase())
}

fn record_set_slots_in_ledger(
    data_dir: &Path,
    meta: &SaveSetMeta,
    roots: &HostRoots<'_>,
    materialized_by_slot: Option<&HashMap<String, Vec<String>>>,
) {
    let mut ledger = load_physical_slots(data_dir);
    ledger.version = STORE_VERSION;
    // Purge legacy unprefixed keys from pre-hardening builds if any exist.
    ledger.file_slots.retain(|k, _| k.starts_with("host:"));
    let now = library::now();
    for loc in meta.profile.locations.iter().filter(|l| l.enabled) {
        let Some(key) = host_slot_key(loc.anchor, &loc.path, roots) else {
            continue;
        };
        let files = materialized_by_slot
            .and_then(|m| m.get(&key).cloned())
            .unwrap_or_else(|| {
                if loc.kind == LocationKind::File {
                    vec![loc.path.clone()]
                } else {
                    loc.observed_files.clone()
                }
            });
        ledger.file_slots.insert(
            key,
            PhysicalSlotEntry {
                set_id: meta.set_id.clone(),
                game_id: meta.game_id.clone(),
                rev_id: meta.head_rev.clone(),
                materialized_files: files,
                updated_at: now,
            },
        );
    }
    for reg in meta
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
    {
        ledger.reg_slots.insert(
            slot_reg_key(&reg.path),
            PhysicalSlotEntry {
                set_id: meta.set_id.clone(),
                game_id: meta.game_id.clone(),
                rev_id: meta.head_rev.clone(),
                materialized_files: Vec::new(),
                updated_at: now,
            },
        );
    }
    let _ = save_physical_slots(data_dir, &ledger);
}

// ---------------------------------------------------------------------------
// Live snapshot capture & deterministic content digest
// ---------------------------------------------------------------------------

fn compute_content_digest(
    groups: &[SnapshotGroup],
    registry_groups: &[SnapshotRegistryGroup],
) -> String {
    let mut hasher = Sha256::new();
    for group in groups {
        hasher.update(b"G:");
        hasher.update(group.group_id.as_bytes());
        hasher.update(b"\n");
        for file in &group.files {
            hasher.update(file.rel.as_bytes());
            hasher.update(b"=");
            hasher.update(file.sha256.as_bytes());
            hasher.update(b"\n");
        }
    }
    for reg in registry_groups {
        hasher.update(b"R:");
        hasher.update(reg.group_id.as_bytes());
        hasher.update(b"\n");
        for (sub, vals) in &reg.tree {
            hasher.update(sub.as_bytes());
            hasher.update(b"\n");
            for v in vals {
                hasher.update(v.name.as_bytes());
                hasher.update(b":");
                hasher.update(v.kind.to_le_bytes());
                hasher.update(b":");
                hasher.update(v.data_b64.as_bytes());
                hasher.update(b"\n");
            }
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn system_time_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

fn is_ignored_in(ignored: &[IgnoredRule], anchor: Anchor, rel_path: &str) -> bool {
    let rel_l = rel_path.to_ascii_lowercase();
    ignored.iter().any(|rule| {
        if rule.anchor != anchor {
            return false;
        }
        let rule_l = rule.path.to_ascii_lowercase();
        rel_l == rule_l || rel_l.starts_with(&format!("{rule_l}/"))
    })
}

fn collect_files_for_location(
    loc: &TrackedLocation,
    ignored: &[IgnoredRule],
    roots: &HostRoots<'_>,
    cas: &CasStore<'_>,
    total_files: &mut usize,
    total_bytes: &mut u64,
    strict_limits: bool,
) -> Result<Vec<SnapshotFile>, String> {
    if is_ignored_in(ignored, loc.anchor, &loc.path) {
        return Ok(Vec::new());
    }
    let Some(host) = resolve_host_path(
        loc.anchor,
        &loc.path,
        roots.game_folder,
        roots.drive_c,
        roots.program_files,
    ) else {
        return Ok(Vec::new());
    };
    let Ok(meta) = fs::symlink_metadata(&host) else {
        return Ok(Vec::new());
    };
    if meta.file_type().is_symlink() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    match loc.kind {
        LocationKind::File => {
            if !meta.is_file() {
                return Ok(Vec::new());
            }
            if meta.len() > MAX_BLOB_BYTES as u64 {
                if strict_limits {
                    return Err(format!(
                        "file {} exceeds single-blob limit ({} bytes)",
                        loc.path,
                        meta.len()
                    ));
                }
                return Ok(Vec::new());
            }
            *total_files += 1;
            if *total_files > MAX_SNAPSHOT_FILES {
                return Err(format!(
                    "snapshot exceeds max file count ({MAX_SNAPSHOT_FILES})"
                ));
            }
            let data = fs::read(&host).map_err(|e| format!("read {}: {e}", host.display()))?;
            let (sha, _) = cas.put_blob(&loc.path, &data)?;
            let size = data.len() as u64;
            *total_bytes = total_bytes.saturating_add(size);
            let rel = loc.path.rsplit('/').next().unwrap_or(&loc.path).to_owned();
            out.push(SnapshotFile {
                rel,
                sha256: sha,
                size,
                mtime_ms: system_time_ms(&meta),
            });
        }
        LocationKind::Directory => {
            if !meta.is_dir() {
                return Ok(Vec::new());
            }
            let mut stack = vec![(host, String::new())];
            while let Some((dir, prefix)) = stack.pop() {
                let entries =
                    fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
                for entry in entries {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let kind = entry.file_type().map_err(|e| e.to_string())?;
                    if kind.is_symlink() {
                        continue;
                    }
                    let name = normalize_nfc(&entry.file_name().to_string_lossy());
                    let rel = if prefix.is_empty() {
                        name
                    } else {
                        format!("{prefix}/{name}")
                    };
                    let full_anchor_rel = format!("{}/{rel}", loc.path);
                    if is_ignored_in(ignored, loc.anchor, &full_anchor_rel) {
                        continue;
                    }
                    if kind.is_dir() {
                        stack.push((entry.path(), rel));
                    } else if kind.is_file() {
                        let file_meta = entry.metadata().map_err(|e| e.to_string())?;
                        if file_meta.len() > MAX_BLOB_BYTES as u64 {
                            if strict_limits {
                                return Err(format!(
                                    "file {full_anchor_rel} exceeds single-blob limit ({} bytes)",
                                    file_meta.len()
                                ));
                            }
                            continue;
                        }
                        *total_files += 1;
                        if *total_files > MAX_SNAPSHOT_FILES {
                            return Err(format!(
                                "snapshot exceeds max file count ({MAX_SNAPSHOT_FILES})"
                            ));
                        }
                        let data =
                            fs::read(entry.path()).map_err(|e| format!("read {rel}: {e}"))?;
                        let (sha, _) = cas.put_blob(&rel, &data)?;
                        let size = data.len() as u64;
                        *total_bytes = total_bytes.saturating_add(size);
                        out.push(SnapshotFile {
                            rel,
                            sha256: sha,
                            size,
                            mtime_ms: system_time_ms(&file_meta),
                        });
                    }
                }
            }
        }
    }
    out.sort_by_key(|a| a.rel.to_ascii_lowercase());
    Ok(out)
}

/// Captures a verified, content-addressed snapshot of `meta`'s live host files
/// and tracked registry subtrees (plus any `extra_reg_keys` about to be mutated)
/// into the CAS store.
///
/// When `kind == RevisionKind::ActiveHead` and `extra_reg_keys` is empty and
/// live content matches `meta.head_rev` bitwise, reuses the existing revision
/// with zero disk writes.
#[allow(clippy::too_many_arguments)]
pub fn capture_live_snapshot(
    meta: &mut SaveSetMeta,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    kind: RevisionKind,
    label: Option<String>,
    pinned: bool,
    extra_reg_keys: &[String],
) -> Result<SaveRevision, String> {
    let cas = CasStore::new(roots.data_dir);
    let mut groups = Vec::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let strict_limits = kind == RevisionKind::Manual;

    let enabled_locs: Vec<TrackedLocation> = meta
        .profile
        .locations
        .iter()
        .filter(|l| l.enabled)
        .cloned()
        .collect();

    for (idx, loc) in enabled_locs.iter().enumerate() {
        let files = collect_files_for_location(
            loc,
            &meta.profile.ignored,
            roots,
            &cas,
            &mut total_files,
            &mut total_bytes,
            strict_limits,
        )?;
        let group_id = if idx == 0 {
            "primary".to_owned()
        } else {
            format!("group-{idx}")
        };
        groups.push(SnapshotGroup {
            group_id,
            hint: crate::save_archive::GroupHint {
                anchor: loc.anchor,
                path: loc.path.clone(),
                kind: loc.kind,
            },
            files,
        });
    }

    let mut enabled_reg_keys: Vec<String> = meta
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
        .map(|r| r.path.clone())
        .collect();
    for extra in extra_reg_keys {
        if is_safe_save_registry_key(extra)
            && !enabled_reg_keys
                .iter()
                .any(|k| k.eq_ignore_ascii_case(extra))
        {
            enabled_reg_keys.push(extra.clone());
        }
    }
    let exported_reg = reg_io.export_trees(&enabled_reg_keys)?;
    let mut registry_groups = Vec::new();
    for (idx, (root, tree)) in exported_reg.into_iter().enumerate() {
        let group_id = if idx == 0 {
            "reg-primary".to_owned()
        } else {
            format!("reg-{idx}")
        };
        registry_groups.push(SnapshotRegistryGroup {
            group_id,
            hint_key: root,
            tree,
        });
    }

    let digest = compute_content_digest(&groups, &registry_groups);

    // Short-circuit unchanged ActiveHead snapshots (0 new files written).
    if kind == RevisionKind::ActiveHead
        && extra_reg_keys.is_empty()
        && let Some(head_id) = &meta.head_rev
        && let Some(existing) = load_revision(roots.data_dir, &meta.set_id, head_id)
        && existing.content_digest == digest
    {
        return Ok(existing);
    }

    let now = library::now();
    let rev = SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev"),
        parent_rev: meta.head_rev.clone(),
        set_id: meta.set_id.clone(),
        kind,
        pinned,
        label,
        created_at: now,
        groups,
        registry_groups,
        total_bytes,
        content_digest: digest,
    };
    save_revision(roots.data_dir, &rev).map_err(|e| format!("persist snapshot: {e}"))?;

    if kind == RevisionKind::ActiveHead || meta.head_rev.is_none() {
        meta.head_rev = Some(rev.rev_id.clone());
        meta.updated_at = now;
        save_set_meta(roots.data_dir, meta).map_err(|e| format!("save set meta: {e}"))?;
    }

    Ok(rev)
}

// ---------------------------------------------------------------------------
// Two-phase crash-safe materialization, directory safety & slot swapping
// ---------------------------------------------------------------------------

fn is_protected_asset_filename(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "ttf"
                | "otf"
                | "ttc"
                | "fon"
                | "woff"
                | "woff2"
                | "xp3"
                | "ypf"
                | "cpk"
                | "rpa"
                | "pck"
                | "pak"
        )
    })
}

/// Verifies a directory does not contain executables, game-asset archives or
/// fonts, symlinks, or exceed `MAX_SNAPSHOT_FILES` before allowing managed-file
/// cleanup inside it.
fn is_safe_dir_for_clean(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return true;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            return false;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_SNAPSHOT_FILES {
                return false;
            }
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            if kind.is_symlink() {
                return false;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_blocked_executable_path(&name) || is_protected_asset_filename(&name) {
                    return false;
                }
            }
        }
    }
    true
}

fn validate_managed_dirs_safe_to_clean(
    old_rev: &SaveRevision,
    roots: &HostRoots<'_>,
) -> Result<(), String> {
    for group in &old_rev.groups {
        if group.hint.kind != LocationKind::Directory {
            continue;
        }
        if let Some(dir) = resolve_host_path(
            group.hint.anchor,
            &group.hint.path,
            roots.game_folder,
            roots.drive_c,
            roots.program_files,
        ) && !is_safe_dir_for_clean(&dir)
        {
            return Err(format!(
                "refusing to clean unsafe directory {:?}/{} (contains executables, symlinks, or too many entries)",
                group.hint.anchor, group.hint.path
            ));
        }
    }
    Ok(())
}

fn revision_file_count(rev: &SaveRevision) -> usize {
    rev.groups.iter().map(|g| g.files.len()).sum()
}

/// Moves `staged` into `dest`, preferring atomic same-volume `rename` and
/// falling back to `fsync`'d copy + atomic rename on `EXDEV`.
fn install_staged_file(staged: &Path, dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(staged, dest).is_ok() {
        sync_parent_dir(dest);
        return Ok(());
    }
    let data = fs::read(staged)?;
    write_atomic_fsync(dest, &data)?;
    let _ = fs::remove_file(staged);
    Ok(())
}

fn prune_empty_dirs_up_to(mut dir: &Path, stop_at: &Path) {
    while dir != stop_at {
        if fs::remove_dir(dir).is_err() {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent;
    }
}

/// Removes ONLY files explicitly managed by `old_rev`, NEVER deleting
/// executables, symlinks, or `GameDir` root assets.
fn remove_managed_files(
    old_rev: &SaveRevision,
    roots: &HostRoots<'_>,
    keep_paths: &BTreeSet<PathBuf>,
) {
    for group in &old_rev.groups {
        let base_host = resolve_host_path(
            group.hint.anchor,
            &group.hint.path,
            roots.game_folder,
            roots.drive_c,
            roots.program_files,
        );
        if group.hint.kind == LocationKind::Directory
            && let Some(dir) = &base_host
            && !is_safe_dir_for_clean(dir)
        {
            continue;
        }
        for file in &group.files {
            let rel_path = match group.hint.kind {
                LocationKind::Directory => format!("{}/{}", group.hint.path, file.rel),
                LocationKind::File => group.hint.path.clone(),
            };
            if is_blocked_executable_path(&rel_path) {
                continue;
            }
            let Some(host) = resolve_host_path(
                group.hint.anchor,
                &rel_path,
                roots.game_folder,
                roots.drive_c,
                roots.program_files,
            ) else {
                continue;
            };
            if keep_paths.contains(&host) {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&host)
                && !meta.file_type().is_symlink()
                && meta.is_file()
            {
                let _ = fs::remove_file(&host);
                if group.hint.kind == LocationKind::Directory
                    && let (Some(parent), Some(stop)) = (host.parent(), base_host.as_deref())
                {
                    prune_empty_dirs_up_to(parent, stop);
                }
            }
        }
    }
}

/// Optional filtered external `.reg` files to apply inside Step 4 of a
/// transaction (already stripped of unsafe system/global keys).
pub struct TxRegImport {
    pub safe_reg_bytes: Vec<u8>,
    pub allowed_keys: Vec<String>,
}

/// Two-phase crash-safe materialization of `target_rev` onto `target_roots`,
/// after taking a verified `rollback_rev` backup of `occupant_meta` using
/// `occupant_roots`.
#[allow(clippy::too_many_arguments)]
pub fn apply_revision_transactional(
    op: &str,
    game_id: &str,
    occupant_meta: &mut SaveSetMeta,
    occupant_roots: &HostRoots<'_>,
    target_meta: &SaveSetMeta,
    target_rev: &SaveRevision,
    target_roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    backup_kind: RevisionKind,
    allow_empty_overwrite: bool,
    remove_old_managed: bool,
    extra_reg_imports: &[TxRegImport],
) -> Result<(SaveRevision, usize), String> {
    if load_pending_tx(target_roots.data_dir, game_id).is_some() {
        return Err(
            "a previous save operation for this game did not finish; recover it before continuing"
                .into(),
        );
    }

    // Pre-check disk space on app_data_dir and target volumes.
    check_disk_space(target_roots.data_dir, target_rev.total_bytes)?;
    check_disk_space(target_roots.game_folder, target_rev.total_bytes)?;
    check_disk_space(target_roots.drive_c, target_rev.total_bytes)?;

    let mut extra_reg_roots: Vec<String> = Vec::new();
    for item in extra_reg_imports {
        for key in &item.allowed_keys {
            if !extra_reg_roots
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(key))
            {
                extra_reg_roots.push(key.clone());
            }
        }
    }

    // Step 1 (Backup-Before-Mutate): capture current live disk + registry state
    // using the OCCUPANT's own HostRoots!
    let rollback_rev = capture_live_snapshot(
        occupant_meta,
        occupant_roots,
        reg_io,
        backup_kind,
        None,
        false,
        &extra_reg_roots,
    )?;

    // Also update occupant's ActiveHead when switching away so it never loses edits.
    if backup_kind == RevisionKind::PreSwitch {
        let _ = capture_live_snapshot(
            occupant_meta,
            occupant_roots,
            reg_io,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
        )?;
    }

    // Empty-overwrite guardrail: refuse wiping non-empty local saves with 0 files
    // unless explicitly allowed by the caller.
    let old_count = revision_file_count(&rollback_rev);
    let new_count = revision_file_count(target_rev);
    if remove_old_managed && old_count > 0 && new_count == 0 && !allow_empty_overwrite {
        return Err(
            "refusing to replace non-empty local saves with an empty snapshot without confirmation"
                .into(),
        );
    }

    // Validate managed directories BEFORE mutating disk or creating pending TX.
    if remove_old_managed {
        validate_managed_dirs_safe_to_clean(&rollback_rev, occupant_roots)?;
    }

    // Step 2 (Stage & Verify): unpack all target blobs from CAS and verify SHA-256.
    let tx_id = new_random_id("tx");
    let stage_dir = staging_root(target_roots.data_dir).join(&tx_id);
    fs::create_dir_all(&stage_dir).map_err(|e| format!("create staging dir: {e}"))?;

    let cas = CasStore::new(target_roots.data_dir);
    let mut staged_ops: Vec<(PathBuf, PathBuf, Anchor, String)> = Vec::new();
    let mut materialized_by_slot: HashMap<String, Vec<String>> = HashMap::new();

    for (g_idx, group) in target_rev.groups.iter().enumerate() {
        let slot_key = host_slot_key(group.hint.anchor, &group.hint.path, target_roots);
        for (f_idx, file) in group.files.iter().enumerate() {
            let dest_rel = match group.hint.kind {
                LocationKind::Directory => format!("{}/{}", group.hint.path, file.rel),
                LocationKind::File => group.hint.path.clone(),
            };
            if is_unsafe_import_target(group.hint.anchor, &dest_rel) {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(format!(
                    "refusing to write blocked or unsafe path {:?}/{dest_rel}",
                    group.hint.anchor
                ));
            }
            let dest_host = resolve_host_path(
                group.hint.anchor,
                &dest_rel,
                target_roots.game_folder,
                target_roots.drive_c,
                target_roots.program_files,
            )
            .ok_or_else(|| {
                let _ = fs::remove_dir_all(&stage_dir);
                format!(
                    "unsafe or unresolvable save path {:?}/{dest_rel}",
                    group.hint.anchor
                )
            })?;
            let plain = match cas.get_blob(&file.sha256) {
                Ok(b) => b,
                Err(e) => {
                    let _ = fs::remove_dir_all(&stage_dir);
                    return Err(e);
                }
            };
            let staged_file = stage_dir.join(format!("g{g_idx}_f{f_idx}.bin"));
            if let Err(e) = write_atomic_fsync(&staged_file, &plain) {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(format!("stage {dest_rel}: {e}"));
            }
            if let Some(sk) = &slot_key {
                materialized_by_slot
                    .entry(sk.clone())
                    .or_default()
                    .push(dest_rel.clone());
            }
            staged_ops.push((staged_file, dest_host, group.hint.anchor, dest_rel));
        }
    }

    // Step 3 (Persist TX Intent): crash-recovery point of no return.
    let tx = PendingTransaction {
        tx_id,
        game_id: game_id.to_owned(),
        op: op.to_owned(),
        rollback_set_id: occupant_meta.set_id.clone(),
        rollback_rev_id: rollback_rev.rev_id.clone(),
        target_set_id: target_meta.set_id.clone(),
        target_rev_id: target_rev.rev_id.clone(),
        extra_reg_roots: extra_reg_roots.clone(),
        staging_dir: stage_dir.clone(),
        created_at: library::now(),
    };
    if let Err(e) = save_pending_tx(target_roots.data_dir, &tx) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(format!("persist save transaction journal: {e}"));
    }

    // Step 4 (Swap Files & Registry).
    let keep_paths: BTreeSet<PathBuf> = staged_ops.iter().map(|(_, d, _, _)| d.clone()).collect();
    if remove_old_managed {
        remove_managed_files(&rollback_rev, occupant_roots, &keep_paths);
    }
    for (staged, dest, _, rel) in &staged_ops {
        install_staged_file(staged, dest).map_err(|e| format!("install {rel}: {e}"))?;
    }

    // Synchronize managed registry subtrees if either side tracks registry keys.
    let mut managed_reg_roots: Vec<String> = occupant_meta
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
        .map(|r| r.path.clone())
        .collect();
    for g in &rollback_rev.registry_groups {
        if !managed_reg_roots
            .iter()
            .any(|k| k.eq_ignore_ascii_case(&g.hint_key))
        {
            managed_reg_roots.push(g.hint_key.clone());
        }
    }
    let mut target_reg_trees = BTreeMap::new();
    for g in &target_rev.registry_groups {
        if is_safe_save_registry_key(&g.hint_key) {
            target_reg_trees.insert(g.hint_key.clone(), g.tree.clone());
        }
    }
    let mut reg_entries_written = 0usize;
    if !managed_reg_roots.is_empty() || !target_reg_trees.is_empty() {
        reg_entries_written += reg_io.restore_trees(&managed_reg_roots, &target_reg_trees)?;
    }

    // Apply filtered external `.reg` files INSIDE the transaction so rollback
    // restores any modified vendor keys cleanly on failure or crash.
    for (idx, item) in extra_reg_imports.iter().enumerate() {
        let tmp_reg = stage_dir.join(format!("ext_{idx}.reg"));
        write_atomic_fsync(&tmp_reg, &item.safe_reg_bytes)
            .map_err(|e| format!("stage filtered reg: {e}"))?;
        reg_entries_written += reg_io.import_reg_file(&tmp_reg)?;
    }

    // Step 5 (Commit): update ledger, clear TX journal and staging dir, run pruning.
    record_set_slots_in_ledger(
        target_roots.data_dir,
        target_meta,
        target_roots,
        Some(&materialized_by_slot),
    );
    clear_pending_tx(target_roots.data_dir, game_id);
    let _ = fs::remove_dir_all(&stage_dir);
    let _ = prune_and_gc(
        target_roots.data_dir,
        Some(game_id),
        Duration::from_secs(GC_GRACE_SECS),
    );

    Ok((rollback_rev, reg_entries_written))
}

/// Checks whether two save sets overlap on any resolved canonical host path or
/// registry subtree.
pub fn sets_overlap_physically(
    a: &SaveSetMeta,
    a_roots: &HostRoots<'_>,
    b: &SaveSetMeta,
    b_roots: &HostRoots<'_>,
) -> bool {
    for la in a.profile.locations.iter().filter(|l| l.enabled) {
        let Some(ka) = host_slot_key(la.anchor, &la.path, a_roots) else {
            continue;
        };
        let pa = ka.strip_prefix("host:").unwrap_or(&ka);
        for lb in b.profile.locations.iter().filter(|l| l.enabled) {
            let Some(kb) = host_slot_key(lb.anchor, &lb.path, b_roots) else {
                continue;
            };
            let pb = kb.strip_prefix("host:").unwrap_or(&kb);
            if paths_overlap(pa, pb) {
                return true;
            }
        }
    }
    for ra in a
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
    {
        for rb in b
            .profile
            .registry_keys
            .iter()
            .filter(|r| r.enabled && !r.shared_conflict)
        {
            if reg_paths_overlap(&ra.path, &rb.path) {
                return true;
            }
        }
    }
    false
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let al = a.to_ascii_lowercase();
    let bl = b.to_ascii_lowercase();
    al == bl || al.starts_with(&format!("{bl}/")) || bl.starts_with(&format!("{al}/"))
}

fn reg_paths_overlap(a: &str, b: &str) -> bool {
    let al = a.to_ascii_lowercase();
    let bl = b.to_ascii_lowercase();
    al == bl || al.starts_with(&format!("{bl}\\")) || bl.starts_with(&format!("{al}\\"))
}

/// Finds any *other* save set currently occupying a physical host path or
/// registry slot required by `target_meta`.
fn find_conflicting_occupant_set_id(
    data_dir: &Path,
    target_meta: &SaveSetMeta,
    target_roots: &HostRoots<'_>,
    current_active_same_game: Option<&SaveSetMeta>,
) -> Option<String> {
    let ledger = load_physical_slots(data_dir);
    for loc in target_meta.profile.locations.iter().filter(|l| l.enabled) {
        let Some(target_key) = host_slot_key(loc.anchor, &loc.path, target_roots) else {
            continue;
        };
        let target_host = target_key.strip_prefix("host:").unwrap_or(&target_key);
        for (slot_key, entry) in &ledger.file_slots {
            if entry.set_id == target_meta.set_id {
                continue;
            }
            if let Some(slot_host) = slot_key.strip_prefix("host:")
                && paths_overlap(slot_host, target_host)
            {
                return Some(entry.set_id.clone());
            }
        }
    }
    for reg in target_meta
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
    {
        for (slot_key, entry) in &ledger.reg_slots {
            if entry.set_id == target_meta.set_id {
                continue;
            }
            if let Some(slot_reg) = slot_key.strip_prefix("reg:")
                && reg_paths_overlap(slot_reg, &reg.path)
            {
                return Some(entry.set_id.clone());
            }
        }
    }
    if let Some(cur) = current_active_same_game
        && cur.set_id != target_meta.set_id
        && sets_overlap_physically(cur, target_roots, target_meta, target_roots)
    {
        return Some(cur.set_id.clone());
    }
    None
}

/// Switches a game's active save set to `target_set_id`, performing a
/// crash-safe transactional slot swap ONLY when physical slots overlap.
///
/// - `allow_empty_target`: ONLY true for explicit user switches to a brand-new
///   uninitialized save set (`head_rev.is_none()`). Automatic launch swaps
///   MUST pass `false` so empty targets can never wipe existing saves.
/// - `all_games`: used to resolve the occupant's own `HostRoots` if a shared C:
///   drive slot is occupied by a different game.
#[allow(clippy::too_many_arguments)]
pub fn switch_active_set_core(
    game_id: &str,
    target_set_id: &str,
    revert_after_run: bool,
    allow_empty_target: bool,
    roots: &HostRoots<'_>,
    all_games: &[LibraryGame],
    reg_io: &dyn RegistryIo,
) -> Result<bool, String> {
    if load_pending_tx(roots.data_dir, game_id).is_some() {
        return Err(
            "cannot switch save sets while an interrupted transaction for this game needs recovery"
                .into(),
        );
    }
    let mut index = ensure_game_sets(roots.data_dir, game_id, None).map_err(|e| e.to_string())?;
    if !index.set_ids.iter().any(|id| id == target_set_id) {
        return Err(format!(
            "save set {target_set_id} does not belong to {game_id}"
        ));
    }
    let target_meta = load_set_meta(roots.data_dir, target_set_id)
        .ok_or_else(|| format!("save set not found: {target_set_id}"))?;
    let current_meta = load_set_meta(roots.data_dir, &index.active_set_id);

    let occupant_id = find_conflicting_occupant_set_id(
        roots.data_dir,
        &target_meta,
        roots,
        current_meta.as_ref(),
    );

    let mut swapped = false;
    if let Some(occ_id) = occupant_id
        && let Some(mut occ_meta) = load_set_meta(roots.data_dir, &occ_id)
    {
        // Resolve the occupant's OWN HostRoots (never use game A's game_folder
        // to capture game B's saves!).
        let occ_game_opt = if occ_meta.game_id == game_id {
            None
        } else {
            all_games.iter().find(|g| g.id == occ_meta.game_id)
        };
        let occ_roots = match occ_game_opt {
            Some(g) => build_roots(roots.data_dir, roots.drive_c, g),
            None if occ_meta.game_id == game_id => roots.clone(),
            None => {
                // Occupant belongs to a game no longer in the library; do not
                // capture using the wrong game folder.
                return Err(format!(
                    "conflicting slot occupant belongs to unknown game {}",
                    occ_meta.game_id
                ));
            }
        };

        // Check if the occupant itself has an unresolved pending transaction.
        if occ_meta.game_id != game_id
            && load_pending_tx(roots.data_dir, &occ_meta.game_id).is_some()
        {
            return Err(format!(
                "shared save slot is held by game {} with an interrupted transaction",
                occ_meta.game_id
            ));
        }

        let is_brand_new_empty = target_meta.head_rev.is_none();
        let target_rev = target_meta
            .head_rev
            .as_deref()
            .and_then(|rev_id| load_revision(roots.data_dir, target_set_id, rev_id))
            .unwrap_or_else(|| empty_revision(target_set_id));

        let permit_empty = allow_empty_target && is_brand_new_empty;
        apply_revision_transactional(
            "switch",
            game_id,
            &mut occ_meta,
            &occ_roots,
            &target_meta,
            &target_rev,
            roots,
            reg_io,
            RevisionKind::PreSwitch,
            permit_empty,
            true,
            &[],
        )?;
        swapped = true;
    } else {
        // Non-overlapping physical paths: capture current set silently if needed,
        // move ZERO files, and update active pointer!
        if let Some(mut cur) = current_meta
            && cur.set_id != target_set_id
            && !cur.profile.locations.is_empty()
        {
            let _ = capture_live_snapshot(
                &mut cur,
                roots,
                reg_io,
                RevisionKind::ActiveHead,
                None,
                false,
                &[],
            );
        }
        record_set_slots_in_ledger(roots.data_dir, &target_meta, roots, None);
    }

    let previous_active = index.active_set_id.clone();
    index.active_set_id = target_set_id.to_owned();
    if revert_after_run && previous_active != target_set_id {
        index.temporary_revert_to = Some(previous_active);
    } else if !revert_after_run {
        index.temporary_revert_to = None;
        // Persist the user's explicit permanent switch in `by_launch_key` so
        // the next launch keeps the chosen save set instead of flipping back!
        let exe_path = roots.game_folder.join(roots.exe);
        if let Ok(fp) = compute_launch_fingerprint(&exe_path, roots.codepage) {
            index
                .by_launch_key
                .insert(fp.key(), target_set_id.to_owned());
        }
    }
    save_game_sets(roots.data_dir, game_id, &index).map_err(|e| e.to_string())?;
    sync_legacy_profile_mirror(roots.data_dir, game_id, &target_meta.profile);
    Ok(swapped)
}

fn empty_revision(set_id: &str) -> SaveRevision {
    SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev_empty"),
        parent_rev: None,
        set_id: set_id.to_owned(),
        kind: RevisionKind::ActiveHead,
        pinned: false,
        label: None,
        created_at: library::now(),
        groups: Vec::new(),
        registry_groups: Vec::new(),
        total_bytes: 0,
        content_digest: compute_content_digest(&[], &[]),
    }
}

/// Recovers an interrupted per-game `pending-save-tx.json` by either rolling
/// back to the pre-operation backup snapshot or retrying the target snapshot,
/// restoring the UNION of rollback, target, and external `.reg` registry roots.
pub fn recover_pending_tx_core(
    game_id: &str,
    action: RecoveryAction,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<(), String> {
    let tx = load_pending_tx(roots.data_dir, game_id)
        .ok_or_else(|| format!("no interrupted save transaction for {game_id}"))?;
    let (apply_set_id, apply_rev_id) = match action {
        RecoveryAction::Rollback => (&tx.rollback_set_id, &tx.rollback_rev_id),
        RecoveryAction::Retry => (&tx.target_set_id, &tx.target_rev_id),
    };
    let apply_meta = load_set_meta(roots.data_dir, apply_set_id)
        .ok_or_else(|| format!("recovery save set missing: {apply_set_id}"))?;
    let apply_rev = load_revision(roots.data_dir, apply_set_id, apply_rev_id)
        .ok_or_else(|| format!("recovery snapshot missing: {apply_rev_id}"))?;

    let cas = CasStore::new(roots.data_dir);
    let mut staged_ops = Vec::new();
    let mut materialized_by_slot: HashMap<String, Vec<String>> = HashMap::new();
    let _ = fs::remove_dir_all(&tx.staging_dir);
    fs::create_dir_all(&tx.staging_dir).map_err(|e| format!("recreate staging dir: {e}"))?;

    for (g_idx, group) in apply_rev.groups.iter().enumerate() {
        let slot_key = host_slot_key(group.hint.anchor, &group.hint.path, roots);
        for (f_idx, file) in group.files.iter().enumerate() {
            let dest_rel = match group.hint.kind {
                LocationKind::Directory => format!("{}/{}", group.hint.path, file.rel),
                LocationKind::File => group.hint.path.clone(),
            };
            let dest_host = resolve_host_path(
                group.hint.anchor,
                &dest_rel,
                roots.game_folder,
                roots.drive_c,
                roots.program_files,
            )
            .ok_or_else(|| format!("unsafe recovery path {:?}/{dest_rel}", group.hint.anchor))?;
            let plain = cas.get_blob(&file.sha256)?;
            let staged_file = tx.staging_dir.join(format!("rec_g{g_idx}_f{f_idx}.bin"));
            write_atomic_fsync(&staged_file, &plain)
                .map_err(|e| format!("stage recovery file {dest_rel}: {e}"))?;
            if let Some(sk) = &slot_key {
                materialized_by_slot
                    .entry(sk.clone())
                    .or_default()
                    .push(dest_rel.clone());
            }
            staged_ops.push((staged_file, dest_host, dest_rel));
        }
    }

    let keep_paths: BTreeSet<PathBuf> = staged_ops.iter().map(|(_, d, _)| d.clone()).collect();
    let target_rev_opt = load_revision(roots.data_dir, &tx.target_set_id, &tx.target_rev_id);
    let rollback_rev_opt = load_revision(roots.data_dir, &tx.rollback_set_id, &tx.rollback_rev_id);
    if let Some(other_rev) = &target_rev_opt {
        remove_managed_files(other_rev, roots, &keep_paths);
    }
    if let Some(rb_rev) = &rollback_rev_opt {
        remove_managed_files(rb_rev, roots, &keep_paths);
    }
    for (staged, dest, rel) in &staged_ops {
        install_staged_file(staged, dest).map_err(|e| format!("recover {rel}: {e}"))?;
    }

    // Union of rollback, target, and external `.reg` registry roots so rolling
    // back clears any keys added by the failed target revision or `.reg` file.
    let mut managed_regs: Vec<String> = Vec::new();
    let mut push_unique = |k: &str| {
        if is_safe_save_registry_key(k) && !managed_regs.iter().any(|e| e.eq_ignore_ascii_case(k)) {
            managed_regs.push(k.to_owned());
        }
    };
    if let Some(rb) = &rollback_rev_opt {
        for g in &rb.registry_groups {
            push_unique(&g.hint_key);
        }
    }
    if let Some(tr) = &target_rev_opt {
        for g in &tr.registry_groups {
            push_unique(&g.hint_key);
        }
    }
    for k in &tx.extra_reg_roots {
        push_unique(k);
    }

    let mut target_regs = BTreeMap::new();
    for g in &apply_rev.registry_groups {
        if is_safe_save_registry_key(&g.hint_key) {
            target_regs.insert(g.hint_key.clone(), g.tree.clone());
        }
    }
    if !managed_regs.is_empty() || !target_regs.is_empty() {
        reg_io.restore_trees(&managed_regs, &target_regs)?;
    }

    record_set_slots_in_ledger(
        roots.data_dir,
        &apply_meta,
        roots,
        Some(&materialized_by_slot),
    );
    if let Ok(mut idx) = ensure_game_sets(roots.data_dir, &tx.game_id, None)
        && idx.set_ids.iter().any(|id| id == apply_set_id)
    {
        idx.active_set_id = apply_set_id.clone();
        let _ = save_game_sets(roots.data_dir, &tx.game_id, &idx);
        sync_legacy_profile_mirror(roots.data_dir, &tx.game_id, &apply_meta.profile);
    }
    clear_pending_tx(roots.data_dir, game_id);
    let _ = fs::remove_dir_all(&tx.staging_dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Launch fingerprint inspection & safe pre-launch slot swap
// ---------------------------------------------------------------------------

pub fn inspect_launch_save_set(
    data_dir: &Path,
    game: &LibraryGame,
    exe_path: &Path,
    roots: &HostRoots<'_>,
) -> Result<(LaunchSaveCheck, Option<LaunchFingerprint>), String> {
    if let Some(tx) = load_pending_tx(data_dir, &game.id) {
        return Ok((LaunchSaveCheck::PendingTxBlocked { tx }, None));
    }
    let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
    let index = ensure_game_sets(data_dir, &game.id, work_key).map_err(|e| e.to_string())?;
    let fp = compute_launch_fingerprint(exe_path, game.codepage)
        .map_err(|e| format!("fingerprint executable: {e}"))?;
    let launch_key = fp.key();

    // If a temporary one-shot set is armed (e.g. viewing full-CG set), keep it.
    if index.temporary_revert_to.is_some()
        && let Some(meta) = load_set_meta(data_dir, &index.active_set_id)
    {
        let will_swap = find_conflicting_occupant_set_id(data_dir, &meta, roots, None).is_some();
        return Ok((
            LaunchSaveCheck::Ready {
                set_id: meta.set_id,
                set_name: meta.name,
                will_swap,
            },
            Some(fp),
        ));
    }

    if let Some(bound_id) = index.by_launch_key.get(&launch_key)
        && let Some(meta) = load_set_meta(data_dir, bound_id)
    {
        let cur = load_set_meta(data_dir, &index.active_set_id);
        let will_swap =
            find_conflicting_occupant_set_id(data_dir, &meta, roots, cur.as_ref()).is_some();
        return Ok((
            LaunchSaveCheck::Ready {
                set_id: meta.set_id,
                set_name: meta.name,
                will_swap,
            },
            Some(fp),
        ));
    }

    // First-ever launch of this game: bind to default set cleanly.
    if index.by_launch_key.is_empty()
        && let Some(meta) = load_set_meta(data_dir, &index.active_set_id)
    {
        let will_swap = find_conflicting_occupant_set_id(data_dir, &meta, roots, None).is_some();
        return Ok((
            LaunchSaveCheck::Ready {
                set_id: meta.set_id,
                set_name: meta.name,
                will_swap,
            },
            Some(fp),
        ));
    }

    // A different executable or codepage was configured for this game.
    let cur = load_set_meta(data_dir, &index.active_set_id)
        .ok_or_else(|| "active save set missing".to_owned())?;
    let suggested_name = format!("{} (CP{})", fp.exe_name, fp.codepage);
    Ok((
        LaunchSaveCheck::NewLaunchVariant {
            current_set_id: cur.set_id,
            current_set_name: cur.name,
            suggested_name,
            fingerprint: fp.clone(),
        },
        Some(fp),
    ))
}

/// Ensures the correct save set is active and materialized on disk right before
/// launching `game`.
///
/// - Blocks launch if this game has an interrupted transaction.
/// - Never silently forks a new save set when the player edits codepage or exe
///   without explicitly creating/binding an isolated save set; only switches
///   between explicitly bound save sets.
/// - Never allows an empty/uninitialized save set to wipe non-empty live saves
///   automatically (`allow_empty_target = false`).
pub fn prepare_launch_save_set(
    game: &LibraryGame,
    exe_path: &Path,
    roots: &HostRoots<'_>,
    all_games: &[LibraryGame],
    reg_io: &dyn RegistryIo,
) -> Result<(String, Option<String>), String> {
    let (check, fp_opt) = inspect_launch_save_set(roots.data_dir, game, exe_path, roots)?;
    match check {
        LaunchSaveCheck::PendingTxBlocked { tx } => Err(format!(
            "previous save operation '{}' did not finish; recover it before launching",
            tx.op
        )),
        LaunchSaveCheck::Ready { set_id, .. } => {
            let mut index =
                ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
            if index.by_launch_key.is_empty()
                && let Some(fp) = fp_opt
            {
                index.by_launch_key.insert(fp.key(), set_id.clone());
                let _ = save_game_sets(roots.data_dir, &game.id, &index);
                if let Some(mut meta) = load_set_meta(roots.data_dir, &set_id)
                    && meta.compat.is_none()
                {
                    meta.compat = Some(fp);
                    let _ = save_set_meta(roots.data_dir, &meta);
                }
            }
            let needs_swap = index.active_set_id != set_id
                || load_set_meta(roots.data_dir, &set_id)
                    .and_then(|m| find_conflicting_occupant_set_id(roots.data_dir, &m, roots, None))
                    .is_some();
            if needs_swap {
                let keep_revert = index.temporary_revert_to.is_some();
                switch_active_set_core(
                    &game.id,
                    &set_id,
                    keep_revert,
                    false, // Automatic pre-launch swaps MUST NEVER empty-overwrite!
                    roots,
                    all_games,
                    reg_io,
                )?;
            }
            let updated =
                ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
            Ok((updated.active_set_id, updated.temporary_revert_to))
        }
        LaunchSaveCheck::NewLaunchVariant { current_set_id, .. } => {
            // Do NOT silently fork an invisible save set on codepage or exe
            // changes: continue using the current active save set safely.
            // Players who want edition isolation explicitly create & bind a
            // separate save set (which clones physical locations and isolates).
            let index =
                ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
            Ok((current_set_id, index.temporary_revert_to))
        }
    }
}

/// Creates a new save set under `game_id`, optionally inheriting tracked
/// locations & registry keys from `clone_from_set_id` so switching to it on
/// overlapping paths performs true physical isolation.
pub fn create_save_set_core(
    data_dir: &Path,
    game_id: &str,
    work_key: Option<String>,
    name: String,
    clone_from_set_id: Option<&str>,
    compat: Option<LaunchFingerprint>,
) -> Result<SaveSetMeta, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("save set name cannot be empty".into());
    }
    let mut index =
        ensure_game_sets(data_dir, game_id, work_key.clone()).map_err(|e| e.to_string())?;
    let base_profile = clone_from_set_id
        .and_then(|id| load_set_meta(data_dir, id))
        .map(|m| m.profile)
        .unwrap_or_default();
    let now = library::now();
    let meta = SaveSetMeta {
        version: STORE_VERSION,
        set_id: new_random_id("set"),
        game_id: game_id.to_owned(),
        work_key,
        name: trimmed.to_owned(),
        compat,
        profile: base_profile,
        head_rev: None,
        created_at: now,
        updated_at: now,
    };
    save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
    index.set_ids.push(meta.set_id.clone());
    save_game_sets(data_dir, game_id, &index).map_err(|e| e.to_string())?;
    Ok(meta)
}

/// Restores a historical backup revision `rev_id` of `set_id` onto disk,
/// preserving active-set consistency if `set_id` is not currently active.
pub fn restore_backup_core(
    game_id: &str,
    set_id: &str,
    rev_id: &str,
    allow_empty_overwrite: bool,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<SaveRevision, String> {
    let mut index = ensure_game_sets(roots.data_dir, game_id, None).map_err(|e| e.to_string())?;
    if !index.set_ids.iter().any(|id| id == set_id) {
        return Err("save set does not belong to this game".into());
    }
    let mut occupant = load_set_meta(roots.data_dir, &index.active_set_id)
        .ok_or_else(|| "active save set missing".to_owned())?;
    let mut target_meta = load_set_meta(roots.data_dir, set_id)
        .ok_or_else(|| "target save set missing".to_owned())?;
    let target_rev = load_revision(roots.data_dir, set_id, rev_id)
        .ok_or_else(|| "backup snapshot not found".to_owned())?;

    let switching_set = set_id != index.active_set_id;
    let backup_kind = if switching_set {
        RevisionKind::PreSwitch
    } else {
        RevisionKind::PreRestore
    };
    let (pre_backup, _) = apply_revision_transactional(
        "restore",
        game_id,
        &mut occupant,
        roots,
        &target_meta,
        &target_rev,
        roots,
        reg_io,
        backup_kind,
        allow_empty_overwrite,
        true,
        &[],
    )?;

    target_meta.head_rev = Some(target_rev.rev_id.clone());
    target_meta.updated_at = library::now();
    save_set_meta(roots.data_dir, &target_meta).map_err(|e| e.to_string())?;

    // Keep active_set_id and launch binding synchronized with what is now on disk!
    if switching_set {
        index.active_set_id = set_id.to_owned();
        index.temporary_revert_to = None;
        let exe_path = roots.game_folder.join(roots.exe);
        if let Ok(fp) = compute_launch_fingerprint(&exe_path, roots.codepage) {
            index.by_launch_key.insert(fp.key(), set_id.to_owned());
        }
        save_game_sets(roots.data_dir, game_id, &index).map_err(|e| e.to_string())?;
        sync_legacy_profile_mirror(roots.data_dir, game_id, &target_meta.profile);
    }

    Ok(pre_backup)
}

// ---------------------------------------------------------------------------
// Export & Import execution
// ---------------------------------------------------------------------------

pub fn export_save_set_core(
    game: &LibraryGame,
    set_id: Option<&str>,
    dest_path: &Path,
    raw_zip: bool,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<u64, String> {
    let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
    let index = ensure_game_sets(roots.data_dir, &game.id, work_key).map_err(|e| e.to_string())?;
    let target_id = set_id.unwrap_or(&index.active_set_id);
    let mut meta = load_set_meta(roots.data_dir, target_id)
        .ok_or_else(|| format!("save set not found: {target_id}"))?;

    let rev = if target_id == index.active_set_id {
        capture_live_snapshot(
            &mut meta,
            roots,
            reg_io,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
        )?
    } else {
        meta.head_rev
            .as_deref()
            .and_then(|r| load_revision(roots.data_dir, target_id, r))
            .ok_or_else(|| "inactive save set has no captured snapshot yet".to_owned())?
    };

    let cas = CasStore::new(roots.data_dir);
    let mut file_bytes = BTreeMap::new();
    for group in &rev.groups {
        for file in &group.files {
            let data = cas.get_blob(&file.sha256)?;
            file_bytes.insert((group.group_id.clone(), file.rel.clone()), data);
        }
    }

    let archive_bytes = if raw_zip {
        encode_raw_zip(&rev.groups, &rev.registry_groups, &file_bytes)
            .map_err(|e| format!("encode raw zip: {e}"))?
    } else {
        let manifest = PackageManifest {
            version: crate::save_archive::PACKAGE_VERSION,
            set_id: meta.set_id.clone(),
            set_name: meta.name.clone(),
            work_key: meta.work_key.clone(),
            game_title: game.title.clone(),
            created_at: library::now(),
            groups: rev.groups.clone(),
            registry_groups: rev.registry_groups.clone(),
        };
        encode_hitode_package(&manifest, &file_bytes)
            .map_err(|e| format!("encode save package: {e}"))?
    };

    check_disk_space(dest_path, archive_bytes.len() as u64)?;
    write_atomic_fsync(dest_path, &archive_bytes)
        .map_err(|e| format!("write {}: {e}", dest_path.display()))?;
    Ok(archive_bytes.len() as u64)
}

pub fn execute_import_core(
    game: &LibraryGame,
    req: &ExecuteImportRequest,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<ImportResult, String> {
    if load_pending_tx(roots.data_dir, &game.id).is_some() {
        return Err("cannot import while a previous save transaction needs recovery".into());
    }
    let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
    let mut index =
        ensure_game_sets(roots.data_dir, &game.id, work_key.clone()).map_err(|e| e.to_string())?;
    let base_set_id = req.target_set_id.as_deref().unwrap_or(&index.active_set_id);
    if !index.set_ids.iter().any(|id| id == base_set_id) {
        return Err(format!(
            "save set {base_set_id} does not belong to {}",
            game.id
        ));
    }
    let base_meta = load_set_meta(roots.data_dir, base_set_id)
        .ok_or_else(|| format!("save set not found: {base_set_id}"))?;

    let loaded = load_import_source(&req.paths, roots.codepage)?;
    let override_target = match (&req.override_anchor, &req.override_path) {
        (Some(anchor), Some(path)) => {
            let clean = sanitize_rel_path(path)?;
            Some((
                *anchor,
                clean,
                req.override_kind.unwrap_or(LocationKind::Directory),
            ))
        }
        _ => None,
    };
    let plan = build_import_plan(
        &loaded,
        &PlanContext {
            profile: &base_meta.profile,
            game_folder: roots.game_folder,
            exe: roots.exe,
            drive_c: roots.drive_c,
            program_files: roots.program_files,
            work_key: work_key.as_deref(),
            codepage: roots.codepage,
            override_target,
            override_strip_prefix: req.override_strip_prefix.as_deref(),
        },
    )?;

    // Reject unresolved imports that have no known target location.
    if plan.confidence == AlignmentConfidence::NeedsTarget {
        return Err(
            "save location is unknown; run the game once or specify a target directory explicitly"
                .into(),
        );
    }

    let selected_file_set: Option<BTreeSet<String>> = req
        .selected_files
        .as_ref()
        .map(|list| list.iter().cloned().collect());
    let selected_reg_set: BTreeSet<String> = req
        .selected_reg_files
        .as_ref()
        .map(|list| list.iter().cloned().collect())
        .unwrap_or_default();

    // Filter any opted-in external `.reg` files through the vendor-key whitelist.
    let mut tx_reg_imports: Vec<TxRegImport> = Vec::new();
    for reg in &plan.reg_files {
        if !selected_reg_set.contains(&reg.source_rel) {
            continue;
        }
        if let Some(bytes) = loaded.reg_files.get(&reg.source_rel) {
            let filtered = filter_safe_reg_bytes(bytes, roots.codepage);
            if filtered.allowed_keys.is_empty() {
                return Err(format!(
                    "registry file {} contains no safe game vendor keys (blocked: {})",
                    reg.source_rel,
                    filtered.rejected_keys.join(", ")
                ));
            }
            tx_reg_imports.push(TxRegImport {
                safe_reg_bytes: filtered.safe_reg_bytes,
                allowed_keys: filtered.allowed_keys,
            });
        }
    }

    // Build target revision in CAS from selected import entries, strictly
    // rejecting executables and system paths even if explicitly selected.
    let cas = CasStore::new(roots.data_dir);
    let mut grouped_files: BTreeMap<(Anchor, String, LocationKind), Vec<SnapshotFile>> =
        BTreeMap::new();
    let mut files_written = 0usize;
    let mut total_bytes = 0u64;
    let now = library::now();

    for entry in &plan.entries {
        let chosen = match &selected_file_set {
            Some(explicit) => explicit.contains(&entry.source_rel),
            None => entry.selected,
        };
        if !chosen {
            continue;
        }
        if is_unsafe_import_target(entry.dest_anchor, &entry.dest_path) {
            return Err(format!(
                "refusing to import blocked or unsafe file target {:?}/{}",
                entry.dest_anchor, entry.dest_path
            ));
        }
        let Some(data) = loaded.files.get(&entry.source_rel) else {
            continue;
        };
        let (sha, _) = cas.put_blob(&entry.dest_path, data)?;
        let size = data.len() as u64;
        total_bytes = total_bytes.saturating_add(size);
        files_written += 1;

        let (group_base, group_kind, rel) = match (&plan.target_path, plan.target_kind) {
            (Some(base), Some(LocationKind::Directory))
                if !base.is_empty()
                    && entry
                        .dest_path
                        .to_ascii_lowercase()
                        .starts_with(&format!("{}/", base.to_ascii_lowercase())) =>
            {
                let rel = entry.dest_path[base.len() + 1..].to_owned();
                (base.clone(), LocationKind::Directory, rel)
            }
            _ => {
                let leaf = entry
                    .dest_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&entry.dest_path)
                    .to_owned();
                (entry.dest_path.clone(), LocationKind::File, leaf)
            }
        };
        grouped_files
            .entry((entry.dest_anchor, group_base, group_kind))
            .or_default()
            .push(SnapshotFile {
                rel,
                sha256: sha,
                size,
                mtime_ms: now,
            });
    }

    let mut groups = Vec::new();
    for (idx, ((anchor, base, kind), mut files)) in grouped_files.into_iter().enumerate() {
        files.sort_by_key(|a| a.rel.to_ascii_lowercase());
        groups.push(SnapshotGroup {
            group_id: if idx == 0 {
                "primary".to_owned()
            } else {
                format!("group-{idx}")
            },
            hint: crate::save_archive::GroupHint {
                anchor,
                path: base,
                kind,
            },
            files,
        });
    }

    let registry_groups: Vec<SnapshotRegistryGroup> = loaded
        .package
        .as_ref()
        .map(|p| {
            p.registry_groups
                .iter()
                .filter(|g| is_safe_save_registry_key(&g.hint_key))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    if files_written == 0 && registry_groups.is_empty() && tx_reg_imports.is_empty() {
        return Err("no save files or safe registry entries selected for import".into());
    }

    // Decide whether we import into a brand-new save set or into an existing one.
    let (mut target_meta, created_new) = if let Some(new_name) = &req.create_new_set_name {
        let mut created = create_save_set_core(
            roots.data_dir,
            &game.id,
            work_key,
            new_name.clone(),
            Some(base_set_id),
            base_meta.compat.clone(),
        )?;
        ensure_groups_in_profile(&mut created.profile, &groups, now);
        save_set_meta(roots.data_dir, &created).map_err(|e| e.to_string())?;
        // Reload index to include newly created set.
        index = ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
        (created, true)
    } else {
        let mut existing = base_meta.clone();
        ensure_groups_in_profile(&mut existing.profile, &groups, now);
        save_set_meta(roots.data_dir, &existing).map_err(|e| e.to_string())?;
        (existing, false)
    };

    let digest = compute_content_digest(&groups, &registry_groups);
    let import_rev = SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev"),
        parent_rev: target_meta.head_rev.clone(),
        set_id: target_meta.set_id.clone(),
        kind: RevisionKind::ActiveHead,
        pinned: false,
        label: None,
        created_at: now,
        groups,
        registry_groups,
        total_bytes,
        content_digest: digest,
    };
    save_revision(roots.data_dir, &import_rev).map_err(|e| e.to_string())?;
    target_meta.head_rev = Some(import_rev.rev_id.clone());
    target_meta.updated_at = now;
    save_set_meta(roots.data_dir, &target_meta).map_err(|e| e.to_string())?;

    let is_target_currently_active = target_meta.set_id == index.active_set_id;

    // If importing into a non-active set (new OR existing) without switching to
    // it immediately, keep live disk completely untouched!
    if !is_target_currently_active && !req.switch_to_new_set {
        return Ok(ImportResult {
            set_id: target_meta.set_id,
            rev_id: import_rev.rev_id,
            backup_rev_id: String::new(),
            files_written,
            registry_entries: 0,
            switched: false,
        });
    }

    // Materialize onto disk transactionally (always capturing backup first!).
    let mut occupant_meta = load_set_meta(roots.data_dir, &index.active_set_id)
        .ok_or_else(|| "active save set missing".to_owned())?;
    let switching_set = !is_target_currently_active;
    let remove_old = req.mode == ImportMode::Replace || switching_set;
    let backup_kind = if switching_set {
        RevisionKind::PreSwitch
    } else {
        RevisionKind::PreImport
    };
    let (backup_rev, registry_entries) = apply_revision_transactional(
        "import",
        &game.id,
        &mut occupant_meta,
        roots,
        &target_meta,
        &import_rev,
        roots,
        reg_io,
        backup_kind,
        req.allow_empty_overwrite,
        remove_old,
        &tx_reg_imports,
    )?;

    // Keep active_set_id and launch binding synchronized when switching sets!
    let mut switched = false;
    if switching_set {
        let prev = index.active_set_id.clone();
        index.active_set_id = target_meta.set_id.clone();
        if req.revert_after_run && prev != target_meta.set_id {
            index.temporary_revert_to = Some(prev);
        } else {
            index.temporary_revert_to = None;
            let exe_path = roots.game_folder.join(roots.exe);
            if let Ok(fp) = compute_launch_fingerprint(&exe_path, roots.codepage) {
                index
                    .by_launch_key
                    .insert(fp.key(), target_meta.set_id.clone());
            }
        }
        save_game_sets(roots.data_dir, &game.id, &index).map_err(|e| e.to_string())?;
        sync_legacy_profile_mirror(roots.data_dir, &game.id, &target_meta.profile);
        switched = true;
    } else if !created_new {
        sync_legacy_profile_mirror(roots.data_dir, &game.id, &target_meta.profile);
    }

    Ok(ImportResult {
        set_id: target_meta.set_id,
        rev_id: import_rev.rev_id,
        backup_rev_id: backup_rev.rev_id,
        files_written,
        registry_entries,
        switched,
    })
}

fn ensure_groups_in_profile(profile: &mut SaveProfile, groups: &[SnapshotGroup], now: u64) {
    for g in groups {
        if is_unsafe_import_target(g.hint.anchor, &g.hint.path) {
            continue;
        }
        let already = profile.locations.iter().any(|l| {
            l.anchor == g.hint.anchor
                && (l.path.eq_ignore_ascii_case(&g.hint.path)
                    || (l.kind == LocationKind::Directory
                        && g.hint
                            .path
                            .to_ascii_lowercase()
                            .starts_with(&format!("{}/", l.path.to_ascii_lowercase()))))
        });
        if !already {
            let observed: Vec<String> = g
                .files
                .iter()
                .map(|f| match g.hint.kind {
                    LocationKind::Directory => format!("{}/{}", g.hint.path, f.rel),
                    LocationKind::File => g.hint.path.clone(),
                })
                .collect();
            profile.locations.push(TrackedLocation {
                anchor: g.hint.anchor,
                path: g.hint.path.clone(),
                kind: g.hint.kind,
                source: TrackSource::Manual,
                enabled: true,
                observed_files: observed,
                last_seen_at: now,
                write_count: 1,
                shared_split: false,
            });
        }
    }
    profile
        .locations
        .sort_by_key(|a| (a.anchor, a.path.to_ascii_lowercase()));
}

// ---------------------------------------------------------------------------
// Retention pruning, serialized Mark-and-Sweep GC & storage accounting
// ---------------------------------------------------------------------------

/// Runs `prune_and_gc` while holding `PROFILE_LOCK` (safe for startup
/// maintenance and background callers).
pub fn prune_and_gc_locked(
    data_dir: &Path,
    only_game_id: Option<&str>,
    grace: Duration,
) -> Result<PruneReport, String> {
    let _guard = saves::lock_profiles();
    prune_and_gc(data_dir, only_game_id, grace)
}

/// Prunes old unpinned auto-backups while ALWAYS keeping:
/// - Every save set's `head_rev`
/// - Every `Manual` or `pinned` revision
/// - Any revision referenced by ANY game's `pending-save-tx.json`
/// - At least the newest 1 auto-backup per game
///
/// Then performs Mark-and-Sweep GC over `save-store/blobs/` for blobs older
/// than `grace`. Caller MUST hold `saves::lock_profiles()`.
pub fn prune_and_gc(
    data_dir: &Path,
    only_game_id: Option<&str>,
    grace: Duration,
) -> Result<PruneReport, String> {
    let mut report = PruneReport {
        removed_revisions: 0,
        removed_blobs: 0,
        freed_bytes: 0,
    };

    let mut protected_revs: BTreeSet<(String, String)> = BTreeSet::new();
    for tx in list_all_pending_txs(data_dir) {
        protected_revs.insert((tx.rollback_set_id, tx.rollback_rev_id));
        protected_revs.insert((tx.target_set_id, tx.target_rev_id));
    }

    let mut sets_by_game: BTreeMap<String, Vec<SaveSetMeta>> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(id) = entry.file_name().to_str()
                && let Some(meta) = load_set_meta(data_dir, id)
            {
                if let Some(head) = &meta.head_rev {
                    protected_revs.insert((meta.set_id.clone(), head.clone()));
                }
                sets_by_game
                    .entry(meta.game_id.clone())
                    .or_default()
                    .push(meta);
            }
        }
    }

    let cas = CasStore::new(data_dir);

    for (game_id, metas) in &sets_by_game {
        if let Some(target_game) = only_game_id
            && game_id != target_game
        {
            continue;
        }
        let mut auto_backups: Vec<SaveRevision> = Vec::new();
        for meta in metas {
            for rev in list_set_revisions(data_dir, &meta.set_id) {
                let is_protected = rev.pinned
                    || rev.kind == RevisionKind::Manual
                    || protected_revs.contains(&(rev.set_id.clone(), rev.rev_id.clone()));
                if !is_protected
                    && (rev.kind.is_auto_backup() || rev.kind == RevisionKind::ActiveHead)
                {
                    auto_backups.push(rev);
                }
            }
        }
        auto_backups.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.rev_id.cmp(&a.rev_id))
        });

        let mut kept_auto = 0usize;
        let mut used_budget_bytes = 0u64;
        let mut seen_blobs = BTreeSet::new();
        for rev in auto_backups {
            let mut incremental_bytes = 0u64;
            for g in &rev.groups {
                for f in &g.files {
                    if seen_blobs.insert(f.sha256.clone()) {
                        incremental_bytes =
                            incremental_bytes.saturating_add(cas.blob_disk_size(&f.sha256));
                    }
                }
            }
            let keep = if kept_auto == 0 {
                true
            } else {
                kept_auto < MAX_AUTO_BACKUPS_PER_GAME
                    && used_budget_bytes.saturating_add(incremental_bytes)
                        <= AUTO_BACKUP_SOFT_BUDGET_BYTES
            };
            if keep {
                kept_auto += 1;
                used_budget_bytes = used_budget_bytes.saturating_add(incremental_bytes);
            } else if let Ok(path) = rev_path(data_dir, &rev.set_id, &rev.rev_id)
                && fs::remove_file(path).is_ok()
            {
                report.removed_revisions += 1;
            }
        }
    }

    // Mark phase: collect all reachable blob hashes across EVERY surviving revision.
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(set_id) = entry.file_name().to_str() {
                for rev in list_set_revisions(data_dir, set_id) {
                    for g in rev.groups {
                        for f in g.files {
                            reachable.insert(f.sha256);
                        }
                    }
                }
            }
        }
    }

    // Sweep phase: delete unreachable blobs older than the safety grace window.
    let now = SystemTime::now();
    if let Ok(buckets) = fs::read_dir(blobs_root(data_dir)) {
        for bucket in buckets.flatten() {
            if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(files) = fs::read_dir(bucket.path()) else {
                continue;
            };
            for file in files.flatten() {
                if !file.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let name = file.file_name().to_string_lossy().into_owned();
                let Some(sha) = name.strip_suffix(".blob") else {
                    continue;
                };
                if reachable.contains(sha) {
                    continue;
                }
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                let old_enough = grace.is_zero()
                    || meta
                        .modified()
                        .ok()
                        .and_then(|m| now.duration_since(m).ok())
                        .is_some_and(|age| age >= grace);
                if old_enough && fs::remove_file(file.path()).is_ok() {
                    report.removed_blobs += 1;
                    report.freed_bytes = report.freed_bytes.saturating_add(meta.len());
                }
            }
        }
    }

    Ok(report)
}

/// Computes deduplicated CAS bytes referenced by `game_id`'s save sets and backups.
pub fn game_backup_bytes(data_dir: &Path, game_id: &str) -> u64 {
    let Ok(index) = ensure_game_sets(data_dir, game_id, None) else {
        return 0;
    };
    let cas = CasStore::new(data_dir);
    let mut blobs = BTreeSet::new();
    for set_id in &index.set_ids {
        for rev in list_set_revisions(data_dir, set_id) {
            for g in rev.groups {
                for f in g.files {
                    blobs.insert(f.sha256);
                }
            }
        }
    }
    blobs.iter().map(|sha| cas.blob_disk_size(sha)).sum()
}

/// Total disk bytes used by the entire `save-store/` directory (for storage summary).
pub fn total_save_store_bytes(data_dir: &Path) -> u64 {
    let root = store_root(data_dir);
    let Ok(meta) = fs::symlink_metadata(&root) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                total = total.saturating_add(entry.metadata().map_or(0, |m| m.len()));
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Tauri Commands
// ---------------------------------------------------------------------------

fn lookup_game_and_library(
    app: &AppHandle,
    game_id: &str,
) -> Result<(LibraryGame, Vec<LibraryGame>), String> {
    let state = app.state::<Mutex<Library>>();
    let lib = state.lock().unwrap();
    let game = lib
        .games
        .iter()
        .find(|g| g.id == game_id)
        .cloned()
        .ok_or_else(|| format!("game not found: {game_id}"))?;
    Ok((game, lib.games.clone()))
}

fn lookup_game(app: &AppHandle, game_id: &str) -> Result<LibraryGame, String> {
    lookup_game_and_library(app, game_id).map(|(g, _)| g)
}

fn drive_c_for(app: &AppHandle) -> PathBuf {
    #[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
    if let Ok(drive) = crate::drive::drive(app) {
        return drive;
    }
    app.path()
        .app_data_dir()
        .map(|d| d.join("wine/drive_c"))
        .unwrap_or_default()
}

pub fn build_roots<'a>(
    data_dir: &'a Path,
    drive_c: &'a Path,
    game: &'a LibraryGame,
) -> HostRoots<'a> {
    HostRoots {
        data_dir,
        game_folder: &game.folder,
        exe: &game.exe,
        drive_c,
        program_files: game.program_files.as_deref(),
        codepage: game.codepage,
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
fn with_registry_io<R>(
    app: &AppHandle,
    data_dir: &Path,
    game: &LibraryGame,
    f: impl FnOnce(&dyn RegistryIo) -> R,
) -> R {
    let reg = LiveRegistryIo {
        app,
        game,
        game_data_dir: data_dir.join("games").join(&game.id),
    };
    f(&reg)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
fn with_registry_io<R>(
    _app: &AppHandle,
    _data_dir: &Path,
    _game: &LibraryGame,
    f: impl FnOnce(&dyn RegistryIo) -> R,
) -> R {
    f(&NoopRegistryIo)
}

fn to_rev_summary(rev: SaveRevision) -> SaveRevisionSummary {
    let file_count = revision_file_count(&rev);
    SaveRevisionSummary {
        rev_id: rev.rev_id,
        set_id: rev.set_id,
        kind: rev.kind,
        pinned: rev.pinned,
        label: rev.label,
        created_at: rev.created_at,
        file_count,
        registry_count: rev.registry_groups.len(),
        total_bytes: rev.total_bytes,
    }
}

#[tauri::command]
pub async fn save_sets_list(app: AppHandle, game_id: String) -> Reply<GameSaveSetsView> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
        let index = ensure_game_sets(&data_dir, &game_id, work_key).map_err(|e| e.to_string())?;
        let mut sets = Vec::new();
        for set_id in &index.set_ids {
            if let Some(meta) = load_set_meta(&data_dir, set_id) {
                let revs = list_set_revisions(&data_dir, set_id);
                sets.push(SaveSetSummary {
                    set_id: meta.set_id.clone(),
                    name: meta.name,
                    active: meta.set_id == index.active_set_id,
                    compat: meta.compat,
                    location_count: meta.profile.locations.iter().filter(|l| l.enabled).count(),
                    registry_count: meta
                        .profile
                        .registry_keys
                        .iter()
                        .filter(|r| r.enabled && !r.shared_conflict)
                        .count(),
                    head_rev: meta.head_rev,
                    backup_count: revs
                        .iter()
                        .filter(|r| r.kind != RevisionKind::ActiveHead)
                        .count(),
                    created_at: meta.created_at,
                    updated_at: meta.updated_at,
                });
            }
        }
        let pending_tx = load_pending_tx(&data_dir, &game_id);
        let backup_bytes = game_backup_bytes(&data_dir, &game_id);
        Ok(GameSaveSetsView {
            game_id,
            active_set_id: index.active_set_id,
            temporary_revert_to: index.temporary_revert_to,
            sets,
            pending_tx,
            backup_bytes,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_set_create(
    app: AppHandle,
    game_id: String,
    name: String,
    clone_from_set_id: Option<String>,
) -> Reply<SaveSetSummary> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
        let meta = create_save_set_core(
            &data_dir,
            &game_id,
            work_key,
            name,
            clone_from_set_id.as_deref(),
            None,
        )?;
        Ok(SaveSetSummary {
            set_id: meta.set_id,
            name: meta.name,
            active: false,
            compat: meta.compat,
            location_count: meta.profile.locations.iter().filter(|l| l.enabled).count(),
            registry_count: meta
                .profile
                .registry_keys
                .iter()
                .filter(|r| r.enabled && !r.shared_conflict)
                .count(),
            head_rev: meta.head_rev,
            backup_count: 0,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_set_rename(
    app: AppHandle,
    game_id: String,
    set_id: String,
    name: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let trimmed = name.trim().to_owned();
    if trimmed.is_empty() {
        return Err("save set name cannot be empty".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if !index.set_ids.iter().any(|id| id == &set_id) {
            return Err("save set does not belong to this game".into());
        }
        let mut meta =
            load_set_meta(&data_dir, &set_id).ok_or_else(|| "save set not found".to_owned())?;
        meta.name = trimmed;
        meta.updated_at = library::now();
        save_set_meta(&data_dir, &meta).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_set_delete(app: AppHandle, game_id: String, set_id: String) -> Reply<()> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let mut index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if index.active_set_id == set_id {
            return Err("cannot delete the active save set; switch to another set first".into());
        }
        if index.set_ids.len() <= 1 {
            return Err("cannot delete the last remaining save set".into());
        }
        index.set_ids.retain(|id| id != &set_id);
        index.by_launch_key.retain(|_, v| v != &set_id);
        if index.temporary_revert_to.as_deref() == Some(&set_id) {
            index.temporary_revert_to = None;
        }
        save_game_sets(&data_dir, &game_id, &index).map_err(|e| e.to_string())?;
        if let Ok(dir) = set_dir(&data_dir, &set_id) {
            let _ = fs::remove_dir_all(dir);
        }
        let _ = prune_and_gc(&data_dir, None, Duration::from_secs(GC_GRACE_SECS));
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_set_switch(
    app: AppHandle,
    game_id: String,
    set_id: String,
    revert_after_run: bool,
    #[allow(non_snake_case)] allow_empty_target: Option<bool>,
) -> Reply<bool> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let (game, all_games) = lookup_game_and_library(&app, &game_id)?;
    let app_clone = app.clone();
    let allow_empty = allow_empty_target.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            switch_active_set_core(
                &game_id,
                &set_id,
                revert_after_run,
                allow_empty,
                &roots,
                &all_games,
                reg_io,
            )
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_set_bind_launch_key(
    app: AppHandle,
    game_id: String,
    set_id: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let mut index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if !index.set_ids.iter().any(|id| id == &set_id) {
            return Err("save set does not belong to this game".into());
        }
        let exe_path = game.folder.join(&game.exe);
        let fp = compute_launch_fingerprint(&exe_path, game.codepage)
            .map_err(|e| format!("fingerprint executable: {e}"))?;
        index.by_launch_key.insert(fp.key(), set_id.clone());
        save_game_sets(&data_dir, &game_id, &index).map_err(|e| e.to_string())?;
        if let Some(mut meta) = load_set_meta(&data_dir, &set_id) {
            meta.compat = Some(fp);
            meta.updated_at = library::now();
            let _ = save_set_meta(&data_dir, &meta);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn game_launch_save_check(app: AppHandle, game_id: String) -> Reply<LaunchSaveCheck> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let exe_path = game.folder.join(&game.exe);
        let roots = build_roots(&data_dir, &drive_c, &game);
        inspect_launch_save_set(&data_dir, &game, &exe_path, &roots).map(|(c, _)| c)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_create(
    app: AppHandle,
    game_id: String,
    label: Option<String>,
    pinned: bool,
) -> Reply<SaveRevisionSummary> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
        let index = ensure_game_sets(&data_dir, &game_id, work_key).map_err(|e| e.to_string())?;
        let mut meta = load_set_meta(&data_dir, &index.active_set_id)
            .ok_or_else(|| "active save set missing".to_owned())?;
        let roots = build_roots(&data_dir, &drive_c, &game);
        let rev = with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            capture_live_snapshot(
                &mut meta,
                &roots,
                reg_io,
                RevisionKind::Manual,
                label,
                pinned,
                &[],
            )
        })?;
        Ok(to_rev_summary(rev))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_list(
    app: AppHandle,
    game_id: String,
    set_id: Option<String>,
    include_internal: Option<bool>,
) -> Reply<Vec<SaveRevisionSummary>> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let show_internal = include_internal.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        let target_ids: Vec<String> = match set_id {
            Some(id) => vec![id],
            None => index.set_ids,
        };
        let mut out = Vec::new();
        for sid in target_ids {
            for rev in list_set_revisions(&data_dir, &sid) {
                if !show_internal && rev.kind == RevisionKind::ActiveHead {
                    continue;
                }
                out.push(to_rev_summary(rev));
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_pin(
    app: AppHandle,
    game_id: String,
    set_id: String,
    rev_id: String,
    pinned: bool,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if !index.set_ids.iter().any(|id| id == &set_id) {
            return Err("save set does not belong to this game".into());
        }
        let mut rev = load_revision(&data_dir, &set_id, &rev_id)
            .ok_or_else(|| "backup snapshot not found".to_owned())?;
        rev.pinned = pinned;
        save_revision(&data_dir, &rev).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_restore(
    app: AppHandle,
    game_id: String,
    set_id: String,
    rev_id: String,
    allow_empty_overwrite: bool,
) -> Reply<SaveRevisionSummary> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        let pre_backup = with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            restore_backup_core(
                &game_id,
                &set_id,
                &rev_id,
                allow_empty_overwrite,
                &roots,
                reg_io,
            )
        })?;
        Ok(to_rev_summary(pre_backup))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_delete(
    app: AppHandle,
    game_id: String,
    set_id: String,
    rev_id: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if !index.set_ids.iter().any(|id| id == &set_id) {
            return Err("save set does not belong to this game".into());
        }
        let meta =
            load_set_meta(&data_dir, &set_id).ok_or_else(|| "save set not found".to_owned())?;
        if meta.head_rev.as_deref() == Some(&rev_id) {
            return Err("cannot delete the latest head snapshot of a save set".into());
        }
        let rev = load_revision(&data_dir, &set_id, &rev_id)
            .ok_or_else(|| "backup snapshot not found".to_owned())?;
        if rev.pinned {
            return Err("unpin this backup before deleting it".into());
        }
        let path = rev_path(&data_dir, &set_id, &rev_id).map_err(|e| e.to_string())?;
        fs::remove_file(path).map_err(|e| e.to_string())?;
        let _ = prune_and_gc(&data_dir, None, Duration::from_secs(GC_GRACE_SECS));
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_backup_prune(app: AppHandle, game_id: Option<String>) -> Reply<PruneReport> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        prune_and_gc_locked(&data_dir, game_id.as_deref(), Duration::from_secs(0))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSaveOverview {
    pub game_id: String,
    pub active_set_id: String,
    pub active_set_name: String,
    pub set_count: usize,
    pub backup_count: usize,
    pub bytes: u64,
    pub has_pending_tx: bool,
    pub temporary_revert_to: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrphanSaveOverview {
    pub game_id: String,
    pub set_count: usize,
    pub backup_count: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSetsOverview {
    pub games: Vec<GameSaveOverview>,
    pub orphans: Vec<OrphanSaveOverview>,
    pub total_bytes: u64,
    pub pending_tx_count: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutcome {
    pub label: String,
    pub path: Option<PathBuf>,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchExportOutcome {
    pub count: usize,
    pub bytes: u64,
    pub label: String,
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPickedLocation {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
}

fn sanitize_export_stem(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == ' ' || c == '_');
    if trimmed.is_empty() {
        "saves".into()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn export_filename(game: &LibraryGame, set_name: Option<&str>, raw_zip: bool) -> String {
    let ext = if raw_zip { "zip" } else { "htsave" };
    let game_stem = sanitize_export_stem(&game.title);
    match set_name {
        Some(name) if !name.is_empty() && name != DEFAULT_SET_NAME => {
            format!("{game_stem}_{}.{ext}", sanitize_export_stem(name))
        }
        _ => format!("{game_stem}.{ext}"),
    }
}

/// Computes an overview of save-set storage across all library games plus any
/// orphaned save sets left behind by removed games.
pub fn overview_core(data_dir: &Path, games: &[LibraryGame]) -> SaveSetsOverview {
    let known: BTreeSet<&str> = games.iter().map(|g| g.id.as_str()).collect();
    let cas = CasStore::new(data_dir);
    let mut all_blobs: BTreeSet<String> = BTreeSet::new();

    // Group all on-disk SaveSetMeta entries by game_id in a single scan.
    let mut sets_by_game: HashMap<String, Vec<SaveSetMeta>> = HashMap::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(id) = entry.file_name().to_str()
                && let Some(meta) = load_set_meta(data_dir, id)
            {
                sets_by_game
                    .entry(meta.game_id.clone())
                    .or_default()
                    .push(meta);
            }
        }
    }

    let mut game_rows = Vec::with_capacity(games.len());
    let mut pending_tx_count = 0usize;

    for game in games {
        let idx = game_sets_path(data_dir, &game.id)
            .ok()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<GameSaveSets>(&b).ok());
        let has_pending_tx = load_pending_tx(data_dir, &game.id).is_some();
        if has_pending_tx {
            pending_tx_count += 1;
        }
        let metas = sets_by_game.get(&game.id);
        let active_set_id = idx
            .as_ref()
            .map(|i| i.active_set_id.clone())
            .or_else(|| metas.and_then(|v| v.first()).map(|m| m.set_id.clone()))
            .unwrap_or_default();
        let active_set_name = metas
            .and_then(|v| v.iter().find(|m| m.set_id == active_set_id))
            .map(|m| m.name.clone())
            .unwrap_or_else(|| DEFAULT_SET_NAME.to_owned());
        let set_count = idx
            .as_ref()
            .map(|i| i.set_ids.len())
            .or_else(|| metas.map(Vec::len))
            .unwrap_or(1)
            .max(1);

        let mut backup_count = 0usize;
        let mut game_blobs: BTreeSet<String> = BTreeSet::new();
        if let Some(list) = metas {
            for meta in list {
                for rev in list_set_revisions(data_dir, &meta.set_id) {
                    if rev.kind != RevisionKind::ActiveHead {
                        backup_count += 1;
                    }
                    for g in &rev.groups {
                        for f in &g.files {
                            game_blobs.insert(f.sha256.clone());
                            all_blobs.insert(f.sha256.clone());
                        }
                    }
                }
            }
        }
        let bytes = game_blobs
            .iter()
            .filter_map(|sha| cas.blob_path(sha).ok())
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        game_rows.push(GameSaveOverview {
            game_id: game.id.clone(),
            active_set_id,
            active_set_name,
            set_count,
            backup_count,
            bytes,
            has_pending_tx,
            temporary_revert_to: idx.and_then(|i| i.temporary_revert_to),
        });
    }

    let mut orphans = Vec::new();
    for (gid, metas) in sets_by_game {
        if known.contains(gid.as_str()) {
            continue;
        }
        let mut backup_count = 0usize;
        let mut orphan_blobs: BTreeSet<String> = BTreeSet::new();
        for meta in &metas {
            for rev in list_set_revisions(data_dir, &meta.set_id) {
                if rev.kind != RevisionKind::ActiveHead {
                    backup_count += 1;
                }
                for g in &rev.groups {
                    for f in &g.files {
                        orphan_blobs.insert(f.sha256.clone());
                        all_blobs.insert(f.sha256.clone());
                    }
                }
            }
        }
        let bytes = orphan_blobs
            .iter()
            .filter_map(|sha| cas.blob_path(sha).ok())
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        orphans.push(OrphanSaveOverview {
            game_id: gid,
            set_count: metas.len(),
            backup_count,
            bytes,
        });
    }
    orphans.sort_by(|a, b| a.game_id.cmp(&b.game_id));

    let total_bytes = all_blobs
        .iter()
        .filter_map(|sha| cas.blob_path(sha).ok())
        .filter_map(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();

    SaveSetsOverview {
        games: game_rows,
        orphans,
        total_bytes,
        pending_tx_count,
    }
}

/// Removes orphaned save-set metadata and revisions for games no longer in
/// `known_games`, then sweeps unreferenced CAS blobs.
pub fn delete_orphans_core(
    data_dir: &Path,
    known_games: &[LibraryGame],
    only_game_id: Option<&str>,
) -> Result<PruneReport, String> {
    let known: BTreeSet<&str> = known_games.iter().map(|g| g.id.as_str()).collect();
    let mut removed_ids: BTreeSet<String> = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(set_id) = entry.file_name().to_str()
                && let Some(meta) = load_set_meta(data_dir, set_id)
                && !known.contains(meta.game_id.as_str())
                && only_game_id.is_none_or(|target| target == meta.game_id)
            {
                let _ = fs::remove_dir_all(entry.path());
                removed_ids.insert(meta.game_id);
            }
        }
    }
    for gid in removed_ids {
        if let Ok(idx_path) = game_sets_path(data_dir, &gid) {
            let _ = fs::remove_file(idx_path);
        }
        clear_pending_tx(data_dir, &gid);
    }
    prune_and_gc(data_dir, None, Duration::from_secs(0))
}

fn rel_under_root(target: &Path, root: &Path) -> Option<String> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let rel = target.strip_prefix(&canon_root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(p) => parts.push(normalize_nfc(&p.to_string_lossy())),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Maps a host directory or file picked by the user back to its portable
/// `(Anchor, rel_path, LocationKind)` coordinate in strict anchor priority order.
pub fn resolve_picked_host_path(
    host_path: &Path,
    game_folder: &Path,
    drive_c: &Path,
    program_files: Option<&Path>,
) -> Result<ResolvedPickedLocation, String> {
    let meta =
        fs::symlink_metadata(host_path).map_err(|_| "selected path does not exist".to_owned())?;
    if meta.file_type().is_symlink() {
        return Err("symbolic links cannot be tracked as save locations".into());
    }
    let kind = if meta.is_dir() {
        LocationKind::Directory
    } else if meta.is_file() {
        LocationKind::File
    } else {
        return Err("selected path is neither a file nor a directory".into());
    };
    let canon = fs::canonicalize(host_path).map_err(|e| e.to_string())?;

    // 1. GameDir (strictly inside game folder; never the game folder root itself).
    if let Some(rel) = rel_under_root(&canon, game_folder) {
        return Ok(ResolvedPickedLocation {
            anchor: Anchor::GameDir,
            path: rel,
            kind,
        });
    }

    // 2. UserProfile (`drive_c/users/<user>/...` or `drive_c/users/Public/...`).
    if let Some(drive_rel) = rel_under_root(&canon, drive_c) {
        let parts: Vec<&str> = drive_rel.split('/').collect();
        if parts.len() >= 3 && parts[0].eq_ignore_ascii_case("users") {
            let user = parts[1];
            let rest = &parts[2..];
            let mapped = if user.eq_ignore_ascii_case("public") {
                format!("Public/{}", rest.join("/"))
            } else if rest.len() >= 2 && rest[0].eq_ignore_ascii_case("application data") {
                format!("AppData/Roaming/{}", rest[1..].join("/"))
            } else if rest.len() >= 3
                && rest[0].eq_ignore_ascii_case("local settings")
                && rest[1].eq_ignore_ascii_case("application data")
            {
                format!("AppData/Local/{}", rest[2..].join("/"))
            } else if rest[0].eq_ignore_ascii_case("my documents") && rest.len() >= 2 {
                format!("Documents/{}", rest[1..].join("/"))
            } else {
                rest.join("/")
            };
            return Ok(ResolvedPickedLocation {
                anchor: Anchor::UserProfile,
                path: sanitize_rel_path(&mapped)?,
                kind,
            });
        }
        // 3. ProgramData.
        if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("programdata") {
            return Ok(ResolvedPickedLocation {
                anchor: Anchor::ProgramData,
                path: sanitize_rel_path(&parts[1..].join("/"))?,
                kind,
            });
        }
        // 4. ProgramFiles (on drive_c).
        if parts.len() >= 2
            && (parts[0].eq_ignore_ascii_case("program files")
                || parts[0].eq_ignore_ascii_case("program files (x86)"))
        {
            return Ok(ResolvedPickedLocation {
                anchor: Anchor::ProgramFiles,
                path: sanitize_rel_path(&parts[1..].join("/"))?,
                kind,
            });
        }
        // 5. DriveCRoot fallback.
        return Ok(ResolvedPickedLocation {
            anchor: Anchor::DriveCRoot,
            path: sanitize_rel_path(&drive_rel)?,
            kind,
        });
    }

    // 4b. Dedicated per-game `program_files` mount outside drive_c.
    if let Some(pf) = program_files
        && let Some(rel) = rel_under_root(&canon, pf)
    {
        return Ok(ResolvedPickedLocation {
            anchor: Anchor::ProgramFiles,
            path: rel,
            kind,
        });
    }

    Err("selected folder must be inside the game folder or Wine C: drive".into())
}

#[tauri::command]
pub async fn save_sets_overview(app: AppHandle) -> Reply<SaveSetsOverview> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        Ok(overview_core(&data_dir, &games))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_orphan_delete(app: AppHandle, game_id: Option<String>) -> Reply<PruneReport> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        delete_orphans_core(&data_dir, &games, game_id.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_export_interactive(
    app: AppHandle,
    game_id: String,
    set_id: Option<String>,
    raw_zip: bool,
) -> Reply<Option<ExportOutcome>> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let set_name = {
        let _guard = saves::lock_profiles();
        let idx = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        let sid = set_id.as_deref().unwrap_or(&idx.active_set_id);
        load_set_meta(&data_dir, sid).map(|m| m.name)
    };
    let filename = export_filename(&game, set_name.as_deref(), raw_zip);

    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let picker = app.dialog().file().set_file_name(&filename);
        let picked = tauri::async_runtime::spawn_blocking(move || picker.blocking_save_file())
            .await
            .map_err(|e| e.to_string())?;
        let Some(file) = picked else {
            return Ok(None);
        };
        let dest_path = file.into_path().map_err(|e| e.to_string())?;
        let dest_for_reveal = dest_path.clone();
        let app_clone = app.clone();
        let bytes = tauri::async_runtime::spawn_blocking(move || {
            let _guard = saves::lock_profiles();
            let roots = build_roots(&data_dir, &drive_c, &game);
            with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
                export_save_set_core(
                    &game,
                    set_id.as_deref(),
                    &dest_path,
                    raw_zip,
                    &roots,
                    reg_io,
                )
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        let _ = crate::library::reveal_path(dest_for_reveal.clone());
        let label = dest_for_reveal
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&filename)
            .to_owned();
        Ok(Some(ExportOutcome {
            label,
            path: Some(dest_for_reveal),
            bytes,
        }))
    }

    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let cache_dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("save-exports");
        let _ = fs::create_dir_all(&cache_dir);
        let tmp_path = cache_dir.join(&filename);
        let tmp_for_export = tmp_path.clone();
        let app_clone = app.clone();
        let bytes = tauri::async_runtime::spawn_blocking(move || {
            let _guard = saves::lock_profiles();
            let roots = build_roots(&data_dir, &drive_c, &game);
            with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
                export_save_set_core(
                    &game,
                    set_id.as_deref(),
                    &tmp_for_export,
                    raw_zip,
                    &roots,
                    reg_io,
                )
            })
        })
        .await
        .map_err(|e| e.to_string())??;

        #[cfg(target_os = "ios")]
        {
            app.storage().share_file(&tmp_path).await?;
            Ok(Some(ExportOutcome {
                label: filename,
                path: None,
                bytes,
            }))
        }

        #[cfg(target_os = "android")]
        {
            let exported = app.storage().save_file(&tmp_path, &filename).await?;
            let _ = fs::remove_file(&tmp_path);
            Ok(exported.map(|e| ExportOutcome {
                label: e.label,
                path: e.path,
                bytes,
            }))
        }
    }
}

#[tauri::command]
pub async fn save_export_batch(
    app: AppHandle,
    game_ids: Vec<String>,
    raw_zip: bool,
) -> Reply<Option<BatchExportOutcome>> {
    if game_ids.is_empty() {
        return Ok(None);
    }
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let games: Vec<LibraryGame> = {
        let state = app.state::<Mutex<Library>>();
        let lib = state.lock().unwrap();
        game_ids
            .iter()
            .filter_map(|id| lib.games.iter().find(|g| g.id == *id).cloned())
            .collect()
    };
    if games.is_empty() {
        return Ok(None);
    }

    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let picker = app.dialog().file();
        let picked = tauri::async_runtime::spawn_blocking(move || picker.blocking_pick_folder())
            .await
            .map_err(|e| e.to_string())?;
        let Some(folder) = picked else {
            return Ok(None);
        };
        let dest_dir = folder.into_path().map_err(|e| e.to_string())?;
        let dest_for_reveal = dest_dir.clone();
        let app_clone = app.clone();
        let (count, bytes) =
            tauri::async_runtime::spawn_blocking(move || -> Reply<(usize, u64)> {
                let _guard = saves::lock_profiles();
                let mut total_bytes = 0u64;
                let mut exported_count = 0usize;
                let mut used_names: BTreeSet<String> = BTreeSet::new();
                for game in &games {
                    let mut name = export_filename(game, None, raw_zip);
                    let mut suffix = 2usize;
                    while !used_names.insert(name.to_ascii_lowercase()) {
                        let ext = if raw_zip { "zip" } else { "htsave" };
                        name = format!("{}_{suffix}.{ext}", sanitize_export_stem(&game.title));
                        suffix += 1;
                    }
                    let dest = dest_dir.join(&name);
                    let roots = build_roots(&data_dir, &drive_c, game);
                    let size = with_registry_io(&app_clone, &data_dir, game, |reg_io| {
                        export_save_set_core(game, None, &dest, raw_zip, &roots, reg_io)
                    })?;
                    total_bytes = total_bytes.saturating_add(size);
                    exported_count += 1;
                }
                Ok((exported_count, total_bytes))
            })
            .await
            .map_err(|e| e.to_string())??;
        let _ = crate::library::reveal_path(dest_for_reveal.clone());
        let label = dest_for_reveal
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("saves")
            .to_owned();
        Ok(Some(BatchExportOutcome {
            count,
            bytes,
            label,
            path: Some(dest_for_reveal),
        }))
    }

    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let folder_name = format!("Hitode-Saves-{}", library::now());
        let stage_dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("save-exports")
            .join(&folder_name);
        fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;
        let stage_for_work = stage_dir.clone();
        let app_clone = app.clone();
        let (count, bytes) =
            tauri::async_runtime::spawn_blocking(move || -> Reply<(usize, u64)> {
                let _guard = saves::lock_profiles();
                let mut total_bytes = 0u64;
                let mut exported_count = 0usize;
                let mut used_names: BTreeSet<String> = BTreeSet::new();
                for game in &games {
                    let mut name = export_filename(game, None, raw_zip);
                    let mut suffix = 2usize;
                    while !used_names.insert(name.to_ascii_lowercase()) {
                        let ext = if raw_zip { "zip" } else { "htsave" };
                        name = format!("{}_{suffix}.{ext}", sanitize_export_stem(&game.title));
                        suffix += 1;
                    }
                    let dest = stage_for_work.join(&name);
                    let roots = build_roots(&data_dir, &drive_c, game);
                    let size = with_registry_io(&app_clone, &data_dir, game, |reg_io| {
                        export_save_set_core(game, None, &dest, raw_zip, &roots, reg_io)
                    })?;
                    total_bytes = total_bytes.saturating_add(size);
                    exported_count += 1;
                }
                Ok((exported_count, total_bytes))
            })
            .await
            .map_err(|e| e.to_string())??;

        let exported = app
            .storage()
            .export_folder(&stage_dir, &folder_name)
            .await?;
        let _ = fs::remove_dir_all(&stage_dir);
        Ok(exported.map(|e| BatchExportOutcome {
            count,
            bytes,
            label: e.label,
            path: e.path,
        }))
    }
}

#[tauri::command]
pub async fn save_pick_import_sources(app: AppHandle, folder: bool) -> Reply<Vec<PathBuf>> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let picker = app.dialog().file();
        tauri::async_runtime::spawn_blocking(move || {
            if folder {
                match picker.blocking_pick_folder() {
                    Some(dir) => Ok(vec![dir.into_path().map_err(|e| e.to_string())?]),
                    None => Ok(Vec::new()),
                }
            } else {
                match picker.blocking_pick_files() {
                    Some(files) => files
                        .into_iter()
                        .map(|f| f.into_path().map_err(|e| e.to_string()))
                        .collect(),
                    None => Ok(Vec::new()),
                }
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }

    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        if folder {
            let picked = app.storage().pick_folder().await?;
            return Ok(picked.path.into_iter().collect());
        }
        let staging = app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("save-imports");
        let _ = fs::create_dir_all(&staging);
        let picked = app.storage().pick_file(&staging).await?;
        Ok(picked.path.into_iter().collect())
    }
}

#[tauri::command]
pub async fn save_pick_location(
    app: AppHandle,
    game_id: String,
) -> Reply<Option<ResolvedPickedLocation>> {
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;

    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let mut picker = app.dialog().file();
        if game.folder.is_dir() {
            picker = picker.set_directory(&game.folder);
        }
        let picked = tauri::async_runtime::spawn_blocking(move || picker.blocking_pick_folder())
            .await
            .map_err(|e| e.to_string())?;
        let Some(dir) = picked else {
            return Ok(None);
        };
        let host = dir.into_path().map_err(|e| e.to_string())?;
        let resolved =
            resolve_picked_host_path(&host, &game.folder, &drive_c, game.program_files.as_deref())?;
        Ok(Some(resolved))
    }

    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let picked = app.storage().pick_folder().await?;
        let Some(host) = picked.path else {
            return Ok(None);
        };
        let resolved =
            resolve_picked_host_path(&host, &game.folder, &drive_c, game.program_files.as_deref())?;
        Ok(Some(resolved))
    }
}

#[tauri::command]
pub async fn save_export_package(
    app: AppHandle,
    game_id: String,
    set_id: Option<String>,
    dest_path: PathBuf,
    raw_zip: bool,
) -> Reply<u64> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            export_save_set_core(
                &game,
                set_id.as_deref(),
                &dest_path,
                raw_zip,
                &roots,
                reg_io,
            )
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn save_import_preview(
    app: AppHandle,
    game_id: String,
    paths: Vec<PathBuf>,
    set_id: Option<String>,
    override_anchor: Option<Anchor>,
    override_path: Option<String>,
    override_kind: Option<LocationKind>,
    override_strip_prefix: Option<String>,
) -> Reply<ImportPlan> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let work_key = game.vndb.as_ref().map(|v| format!("vndb:{}", v.id));
        let index =
            ensure_game_sets(&data_dir, &game_id, work_key.clone()).map_err(|e| e.to_string())?;
        let target_id = set_id.as_deref().unwrap_or(&index.active_set_id);
        let meta = load_set_meta(&data_dir, target_id)
            .ok_or_else(|| format!("save set not found: {target_id}"))?;
        let loaded = load_import_source(&paths, game.codepage)?;
        let override_target = match (override_anchor, override_path) {
            (Some(anchor), Some(path)) => {
                let clean = sanitize_rel_path(&path)?;
                Some((
                    anchor,
                    clean,
                    override_kind.unwrap_or(LocationKind::Directory),
                ))
            }
            _ => None,
        };
        build_import_plan(
            &loaded,
            &PlanContext {
                profile: &meta.profile,
                game_folder: &game.folder,
                exe: &game.exe,
                drive_c: &drive_c,
                program_files: game.program_files.as_deref(),
                work_key: work_key.as_deref(),
                codepage: game.codepage,
                override_target,
                override_strip_prefix: override_strip_prefix.as_deref(),
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_import_execute(
    app: AppHandle,
    game_id: String,
    request: ExecuteImportRequest,
) -> Reply<ImportResult> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            execute_import_core(&game, &request, &roots, reg_io)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_tx_status(
    app: AppHandle,
    game_id: Option<String>,
) -> Reply<Vec<PendingTransaction>> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        match game_id {
            Some(id) => Ok(load_pending_tx(&data_dir, &id).into_iter().collect()),
            None => Ok(list_all_pending_txs(&data_dir)),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_tx_recover(app: AppHandle, game_id: String, action: RecoveryAction) -> Reply<()> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            recover_pending_tx_core(&game_id, action, &roots, reg_io)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Runs automatic pre-launch save-set resolution and slot-swapping on a blocking
/// thread before booting a game session.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) async fn prepare_for_launch(
    app: &AppHandle,
    game_id: &str,
    exe_path: PathBuf,
) -> Result<(String, Option<String>), String> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(app);
    let (game, all_games) = lookup_game_and_library(app, game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            prepare_launch_save_set(&game, &exe_path, &roots, &all_games, reg_io)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Automatically reverts a temporary one-shot save set (e.g. full-CG viewing)
/// back to the player's primary save set after the game exits.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn revert_temporary_set_after_run(app: &AppHandle, game_id: &str, revert_to: &str) {
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let drive_c = drive_c_for(app);
    let Ok((game, all_games)) = lookup_game_and_library(app, game_id) else {
        return;
    };
    let _guard = saves::lock_profiles();
    let roots = build_roots(&data_dir, &drive_c, &game);
    let result = with_registry_io(app, &data_dir, &game, |reg_io| {
        switch_active_set_core(
            game_id, revert_to, false,
            false, // Never allow empty overwrite on automatic revert!
            &roots, &all_games, reg_io,
        )
    });
    if let Err(error) = result {
        eprintln!("could not revert temporary save set for {game_id}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_archive::{ZipWriteEntry, write_zip};
    use std::cell::RefCell;

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hitode-sets-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    struct MockRegistry {
        trees: RefCell<BTreeMap<String, PortableRegTree>>,
        imported_reg_files: RefCell<Vec<String>>,
    }

    impl MockRegistry {
        fn new() -> Self {
            Self {
                trees: RefCell::new(BTreeMap::new()),
                imported_reg_files: RefCell::new(Vec::new()),
            }
        }
        fn set(&self, root: &str, name: &str, val: &[u8]) {
            let mut map = self.trees.borrow_mut();
            let tree = map.entry(root.to_owned()).or_default();
            let list = tree.entry(String::new()).or_default();
            list.retain(|v| v.name != name);
            list.push(PortableRegValue::from_raw(name.into(), 3, val));
        }
    }

    impl RegistryIo for MockRegistry {
        fn export_trees(
            &self,
            logical_keys: &[String],
        ) -> Result<BTreeMap<String, PortableRegTree>, String> {
            let map = self.trees.borrow();
            let mut out = BTreeMap::new();
            for key in logical_keys {
                if let Some(tree) = map.get(key) {
                    out.insert(key.clone(), tree.clone());
                }
            }
            Ok(out)
        }
        fn restore_trees(
            &self,
            managed_roots: &[String],
            trees: &BTreeMap<String, PortableRegTree>,
        ) -> Result<usize, String> {
            let mut map = self.trees.borrow_mut();
            for root in managed_roots {
                map.remove(root);
            }
            let mut count = 0;
            for (k, v) in trees {
                count += v.values().map(Vec::len).sum::<usize>();
                map.insert(k.clone(), v.clone());
            }
            Ok(count)
        }
        fn import_reg_file(&self, reg_path: &Path) -> Result<usize, String> {
            let raw = fs::read(reg_path).map_err(|e| e.to_string())?;
            let text = crate::save_archive::decode_codepage(&raw, 936);
            self.imported_reg_files.borrow_mut().push(text.clone());
            // Record any [HKEY_CURRENT_USER\Software\...] key written into mock tree.
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(inner) = trimmed.strip_prefix('[').and_then(|l| l.strip_suffix(']'))
                    && let Some(rest) = inner.strip_prefix("HKEY_CURRENT_USER\\")
                {
                    self.set(&format!("HKCU\\{rest}"), "Imported", b"1");
                }
            }
            Ok(1)
        }
    }

    fn make_game(id: &str, folder: PathBuf, exe: &str, codepage: u32) -> LibraryGame {
        LibraryGame {
            id: id.into(),
            title: id.into(),
            folder,
            exe: exe.into(),
            codepage,
            vndb: Some(crate::vndb::Novel {
                id: "v17".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn tracked_dir(anchor: Anchor, path: &str) -> TrackedLocation {
        TrackedLocation {
            anchor,
            path: path.into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec![],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        }
    }

    // spec: HOST-SAVE-7
    #[test]
    fn two_games_with_same_gamedir_savedata_never_collide_or_swap() {
        let root = unique_dir("two-games-gamedir");
        let data = root.join("data");
        let drive_c = root.join("drive_c");
        let folder_a = root.join("game_a");
        let folder_b = root.join("game_b");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::create_dir_all(folder_a.join("savedata")).unwrap();
        fs::create_dir_all(folder_b.join("savedata")).unwrap();
        fs::write(folder_a.join("game.exe"), b"EXE_A").unwrap();
        fs::write(folder_b.join("game.exe"), b"EXE_B").unwrap();
        fs::write(folder_a.join("savedata/slot.sav"), b"SAVE_FROM_GAME_A").unwrap();
        fs::write(folder_b.join("savedata/slot.sav"), b"SAVE_FROM_GAME_B").unwrap();

        let game_a = make_game("game_a", folder_a.clone(), "game.exe", 932);
        let game_b = make_game("game_b", folder_b.clone(), "game.exe", 932);
        let all = vec![game_a.clone(), game_b.clone()];
        let roots_a = build_roots(&data, &drive_c, &game_a);
        let roots_b = build_roots(&data, &drive_c, &game_b);

        // Both games track `GameDir/savedata` and record into physical-slots.json.
        update_set_profile(&data, "game_a", None, None, Some(&roots_a), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        update_set_profile(&data, "game_b", None, None, Some(&roots_b), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();

        // Launch A, then B, then A repeatedly: ZERO swap, ZERO deletion, ZERO cross-contamination!
        for _ in 0..3 {
            let (check_a, _) =
                inspect_launch_save_set(&data, &game_a, &folder_a.join("game.exe"), &roots_a)
                    .unwrap();
            assert!(matches!(
                check_a,
                LaunchSaveCheck::Ready {
                    will_swap: false,
                    ..
                }
            ));
            prepare_launch_save_set(
                &game_a,
                &folder_a.join("game.exe"),
                &roots_a,
                &all,
                &NoopRegistryIo,
            )
            .unwrap();

            let (check_b, _) =
                inspect_launch_save_set(&data, &game_b, &folder_b.join("game.exe"), &roots_b)
                    .unwrap();
            assert!(matches!(
                check_b,
                LaunchSaveCheck::Ready {
                    will_swap: false,
                    ..
                }
            ));
            prepare_launch_save_set(
                &game_b,
                &folder_b.join("game.exe"),
                &roots_b,
                &all,
                &NoopRegistryIo,
            )
            .unwrap();
        }

        assert_eq!(
            fs::read(folder_a.join("savedata/slot.sav")).unwrap(),
            b"SAVE_FROM_GAME_A"
        );
        assert_eq!(
            fs::read(folder_b.join("savedata/slot.sav")).unwrap(),
            b"SAVE_FROM_GAME_B"
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn import_and_restore_to_non_active_set_keeps_disk_and_active_pointer_consistent() {
        let root = unique_dir("non-active-import-restore");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/global.sav"), b"ACTIVE_PROGRESS").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let set_b = create_save_set_core(&data, "g1", None, "SetB".into(), Some(&set_a), None)
            .unwrap()
            .set_id;

        // 1. Import into non-active SetB WITHOUT switching: live disk stays untouched!
        let zip_path = root.join("b.zip");
        fs::write(
            &zip_path,
            write_zip(&[ZipWriteEntry {
                path: "savedata/global.sav".into(),
                data: b"SET_B_DATA".to_vec(),
            }])
            .unwrap(),
        )
        .unwrap();
        let res = execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![zip_path],
                target_set_id: Some(set_b.clone()),
                create_new_set_name: None,
                switch_to_new_set: false,
                revert_after_run: false,
                mode: ImportMode::Replace,
                override_anchor: None,
                override_path: None,
                override_kind: None,
                override_strip_prefix: None,
                selected_files: None,
                selected_reg_files: None,
                allow_empty_overwrite: false,
            },
            &roots,
            &NoopRegistryIo,
        )
        .unwrap();
        assert!(!res.switched);
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"ACTIVE_PROGRESS"
        );
        assert_eq!(
            ensure_game_sets(&data, "g1", None).unwrap().active_set_id,
            set_a
        );

        // 2. Restore SetB's snapshot onto disk: MUST save SetA first AND update active_set_id = SetB!
        let b_rev_id = load_set_meta(&data, &set_b).unwrap().head_rev.unwrap();
        restore_backup_core("g1", &set_b, &b_rev_id, false, &roots, &NoopRegistryIo).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"SET_B_DATA"
        );
        assert_eq!(
            ensure_game_sets(&data, "g1", None).unwrap().active_set_id,
            set_b
        );

        // Next launch keeps SetB (does NOT wipe disk back to an empty SetA!).
        let (launched_set, _) = prepare_launch_save_set(
            &game,
            &game_dir.join("game.exe"),
            &roots,
            &all,
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(launched_set, set_b);
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"SET_B_DATA"
        );

        // Switching back to SetA restores ACTIVE_PROGRESS intact!
        switch_active_set_core("g1", &set_a, false, false, &roots, &all, &NoopRegistryIo).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"ACTIVE_PROGRESS"
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn auto_switch_refuses_to_wipe_non_empty_disk_with_uninitialized_target() {
        let root = unique_dir("auto-empty-guard");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/global.sav"), b"PRECIOUS").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let empty_set_b =
            create_save_set_core(&data, "g1", None, "EmptyB".into(), Some(&set_a), None)
                .unwrap()
                .set_id;

        // Automatic switch (`allow_empty_target = false`) MUST refuse to wipe disk!
        let err = switch_active_set_core(
            "g1",
            &empty_set_b,
            false,
            false,
            &roots,
            &all,
            &NoopRegistryIo,
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"PRECIOUS"
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn manual_switch_persists_across_next_launch() {
        let root = unique_dir("manual-switch-persist");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"SET_A").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);

        let (set_a, _) = prepare_launch_save_set(
            &game,
            &game_dir.join("game.exe"),
            &roots,
            &all,
            &NoopRegistryIo,
        )
        .unwrap();
        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();

        let set_b = create_save_set_core(&data, "g1", None, "SetB".into(), Some(&set_a), None)
            .unwrap()
            .set_id;
        // User explicitly switches to brand-new SetB permanently (`revert_after_run=false, allow_empty=true`).
        switch_active_set_core("g1", &set_b, false, true, &roots, &all, &NoopRegistryIo).unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"SET_B").unwrap();

        // Next launch MUST keep SetB (NOT flip back to SetA!).
        let (launched, _) = prepare_launch_save_set(
            &game,
            &game_dir.join("game.exe"),
            &roots,
            &all,
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(launched, set_b);
        assert_eq!(
            fs::read(game_dir.join("savedata/slot.sav")).unwrap(),
            b"SET_B"
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn codepage_change_does_not_silently_fork_while_explicit_edition_sets_isolate_files() {
        let root = unique_dir("edition-isolation");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"JP_BINARY").unwrap();
        fs::write(game_dir.join("game_cn.exe"), b"CN_BINARY").unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"JP_SAVE").unwrap();

        let game_jp = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots_jp = build_roots(&data, &drive_c, &game_jp);
        let (set_jp, _) = prepare_launch_save_set(
            &game_jp,
            &game_dir.join("game.exe"),
            &roots_jp,
            std::slice::from_ref(&game_jp),
            &NoopRegistryIo,
        )
        .unwrap();
        update_set_profile(&data, "g1", Some(&set_jp), None, Some(&roots_jp), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();

        // 1. Player simply changes codepage (932 -> 936) to fix mojibake: MUST NOT silently fork!
        let game_cp_fix = make_game("g1", game_dir.clone(), "game.exe", 936);
        let roots_fix = build_roots(&data, &drive_c, &game_cp_fix);
        let (set_after_cp, _) = prepare_launch_save_set(
            &game_cp_fix,
            &game_dir.join("game.exe"),
            &roots_fix,
            std::slice::from_ref(&game_cp_fix),
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(set_after_cp, set_jp);
        assert_eq!(
            fs::read(game_dir.join("savedata/slot.sav")).unwrap(),
            b"JP_SAVE"
        );

        // 2. Player explicitly creates an isolated CN set (cloning locations) & binds `game_cn.exe`:
        let game_cn = make_game("g1", game_dir.clone(), "game_cn.exe", 936);
        let roots_cn = build_roots(&data, &drive_c, &game_cn);
        let set_cn = create_save_set_core(&data, "g1", None, "CN".into(), Some(&set_jp), None)
            .unwrap()
            .set_id;
        switch_active_set_core(
            "g1",
            &set_cn,
            false,
            true,
            &roots_cn,
            std::slice::from_ref(&game_cn),
            &NoopRegistryIo,
        )
        .unwrap();
        // JP_SAVE is now swapped out cleanly; CN gets an isolated empty slot!
        assert!(!game_dir.join("savedata/slot.sav").exists());
        fs::write(game_dir.join("savedata/slot.sav"), b"CN_SAVE").unwrap();

        // Switching launch exe back to `game.exe` swaps files back to JP_SAVE!
        let (launched_jp, _) = prepare_launch_save_set(
            &game_jp,
            &game_dir.join("game.exe"),
            &roots_jp,
            std::slice::from_ref(&game_jp),
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(launched_jp, set_jp);
        assert_eq!(
            fs::read(game_dir.join("savedata/slot.sav")).unwrap(),
            b"JP_SAVE"
        );

        // Switching launch exe back to `game_cn.exe` swaps files back to CN_SAVE!
        let (launched_cn, _) = prepare_launch_save_set(
            &game_cn,
            &game_dir.join("game_cn.exe"),
            &roots_cn,
            std::slice::from_ref(&game_cn),
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(launched_cn, set_cn);
        assert_eq!(
            fs::read(game_dir.join("savedata/slot.sav")).unwrap(),
            b"CN_SAVE"
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn external_reg_import_filters_system_keys_and_blocks_executables_and_needs_target() {
        let root = unique_dir("import-hardening");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"ORIG_EXE").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 936);
        let roots = build_roots(&data, &drive_c, &game);
        let reg = MockRegistry::new();

        // 1. Empty profile (NeedsTarget) MUST be rejected instead of writing to GameDir root.
        let loose_zip = root.join("loose.zip");
        fs::write(
            &loose_zip,
            write_zip(&[ZipWriteEntry {
                path: "global.sav".into(),
                data: b"data".to_vec(),
            }])
            .unwrap(),
        )
        .unwrap();
        let err = execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![loose_zip],
                target_set_id: None,
                create_new_set_name: None,
                switch_to_new_set: false,
                revert_after_run: false,
                mode: ImportMode::Merge,
                override_anchor: None,
                override_path: None,
                override_kind: None,
                override_strip_prefix: None,
                selected_files: None,
                selected_reg_files: None,
                allow_empty_overwrite: false,
            },
            &roots,
            &reg,
        );
        assert!(err.is_err());
        assert!(!game_dir.join("global.sav").exists());

        // 2. Explicit selection of an executable (`game.exe`) MUST be rejected!
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let evil_zip = root.join("evil.zip");
        fs::write(
            &evil_zip,
            write_zip(&[ZipWriteEntry {
                path: "game.exe".into(),
                data: b"TROJAN".to_vec(),
            }])
            .unwrap(),
        )
        .unwrap();
        let exe_err = execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![evil_zip],
                target_set_id: None,
                create_new_set_name: None,
                switch_to_new_set: false,
                revert_after_run: false,
                mode: ImportMode::Merge,
                override_anchor: Some(Anchor::GameDir),
                override_path: Some("savedata".into()),
                override_kind: Some(LocationKind::Directory),
                override_strip_prefix: None,
                selected_files: Some(vec!["game.exe".into()]),
                selected_reg_files: None,
                allow_empty_overwrite: false,
            },
            &roots,
            &reg,
        );
        assert!(exe_err.is_err());

        // 3. Opted-in `.reg` strips `HKCU\Software\Wine`, imports only vendor key, and backs up old state!
        let reg_zip = root.join("reg.zip");
        fs::write(
            &reg_zip,
            write_zip(&[
                ZipWriteEntry {
                    path: "savedata/global.sav".into(),
                    data: b"cg".to_vec(),
                },
                ZipWriteEntry {
                    path: "cg.reg".into(),
                    data: concat!(
                        "Windows Registry Editor Version 5.00\r\n\r\n",
                        "[HKEY_CURRENT_USER\\Software\\Wine\\DllOverrides]\r\n",
                        "\"d3d9\"=\"native\"\r\n\r\n",
                        "[HKEY_CURRENT_USER\\Software\\Brand\\Game]\r\n",
                        "\"CG\"=dword:00000001\r\n",
                    )
                    .as_bytes()
                    .to_vec(),
                },
            ])
            .unwrap(),
        )
        .unwrap();
        execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![reg_zip],
                target_set_id: None,
                create_new_set_name: None,
                switch_to_new_set: false,
                revert_after_run: false,
                mode: ImportMode::Merge,
                override_anchor: None,
                override_path: None,
                override_kind: None,
                override_strip_prefix: None,
                selected_files: None,
                selected_reg_files: Some(vec!["cg.reg".into()]),
                allow_empty_overwrite: false,
            },
            &roots,
            &reg,
        )
        .unwrap();
        assert!(reg.trees.borrow().contains_key(r"HKCU\Software\Brand\Game"));
        assert!(
            !reg.trees
                .borrow()
                .contains_key(r"HKCU\Software\Wine\DllOverrides")
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn per_game_pending_tx_does_not_block_other_games_and_recovers_registry_union() {
        let root = unique_dir("per-game-tx");
        let data = root.join("data");
        let drive_c = root.join("drive_c");
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::create_dir_all(dir_a.join("savedata")).unwrap();
        fs::create_dir_all(dir_b.join("savedata")).unwrap();
        fs::write(dir_a.join("game.exe"), b"A").unwrap();
        fs::write(dir_b.join("game.exe"), b"B").unwrap();
        fs::write(dir_a.join("savedata/s.sav"), b"GOOD_A").unwrap();
        fs::write(dir_b.join("savedata/s.sav"), b"GOOD_B").unwrap();

        let game_a = make_game("game_a", dir_a.clone(), "game.exe", 932);
        let game_b = make_game("game_b", dir_b.clone(), "game.exe", 932);
        let roots_a = build_roots(&data, &drive_c, &game_a);
        let roots_b = build_roots(&data, &drive_c, &game_b);
        let reg = MockRegistry::new();

        let idx_a = ensure_game_sets(&data, "game_a", None).unwrap();
        update_set_profile(&data, "game_a", None, None, Some(&roots_a), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let mut meta_a = load_set_meta(&data, &idx_a.active_set_id).unwrap();
        let good_rev = capture_live_snapshot(
            &mut meta_a,
            &roots_a,
            &reg,
            RevisionKind::Manual,
            None,
            true,
            &[],
        )
        .unwrap();

        // Simulate a crashed TX on game_a that added a stray vendor registry key.
        reg.set(r"HKCU\Software\Brand\ExtraKey", "Dirty", b"1");
        let fake_tx = PendingTransaction {
            tx_id: "tx_a".into(),
            game_id: "game_a".into(),
            op: "import".into(),
            rollback_set_id: meta_a.set_id.clone(),
            rollback_rev_id: good_rev.rev_id.clone(),
            target_set_id: meta_a.set_id.clone(),
            target_rev_id: good_rev.rev_id.clone(),
            extra_reg_roots: vec![r"HKCU\Software\Brand\ExtraKey".into()],
            staging_dir: staging_root(&data).join("tx_a"),
            created_at: 1,
        };
        save_pending_tx(&data, &fake_tx).unwrap();

        // game_b MUST NOT be blocked by game_a's interrupted transaction!
        let (check_b, _) =
            inspect_launch_save_set(&data, &game_b, &dir_b.join("game.exe"), &roots_b).unwrap();
        assert!(matches!(check_b, LaunchSaveCheck::Ready { .. }));

        // Rolling back game_a cleans up the stray registry key via union recovery!
        recover_pending_tx_core("game_a", RecoveryAction::Rollback, &roots_a, &reg).unwrap();
        assert!(load_pending_tx(&data, "game_a").is_none());
        assert!(
            !reg.trees
                .borrow()
                .contains_key(r"HKCU\Software\Brand\ExtraKey")
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn corrupt_save_sets_index_moves_aside_and_recovers_existing_sets() {
        let root = unique_dir("corrupt-index");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();

        let idx = ensure_game_sets(&data, "g1", Some("vndb:v17".into())).unwrap();
        let set_b = create_save_set_core(&data, "g1", None, "EditionB".into(), None, None)
            .unwrap()
            .set_id;

        // Corrupt games/g1/save-sets.json on disk.
        let idx_path = game_sets_path(&data, "g1").unwrap();
        fs::write(&idx_path, b"{broken json!!!").unwrap();

        let recovered = ensure_game_sets(&data, "g1", None).unwrap();
        assert_eq!(recovered.set_ids.len(), 2);
        assert!(recovered.set_ids.contains(&idx.active_set_id));
        assert!(recovered.set_ids.contains(&set_b));

        // Corrupt file was moved aside to `save-sets.json.bad-*`.
        let bad_exists = fs::read_dir(idx_path.parent().unwrap())
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("save-sets.json.bad-")
            });
        assert!(bad_exists);
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn snapshot_skips_ignored_rules_and_unsafe_dir_aborts_before_tx() {
        let root = unique_dir("ignored-and-unsafe");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("savedata/good.sav"), b"GOOD").unwrap();
        fs::write(game_dir.join("savedata/ignored.sav"), b"SKIP").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let mut meta = load_set_meta(&data, &idx.active_set_id).unwrap();
        meta.profile
            .locations
            .push(tracked_dir(Anchor::GameDir, "savedata"));
        meta.profile.ignored.push(IgnoredRule {
            anchor: Anchor::GameDir,
            path: "savedata/ignored.sav".into(),
        });
        save_set_meta(&data, &meta).unwrap();

        let snap = capture_live_snapshot(
            &mut meta,
            &roots,
            &NoopRegistryIo,
            RevisionKind::Manual,
            None,
            false,
            &[],
        )
        .unwrap();
        assert_eq!(snap.groups[0].files.len(), 1);
        assert_eq!(snap.groups[0].files[0].rel, "good.sav");

        // Drop a `.dll` inside `savedata`: clean-before-replace MUST fail BEFORE creating pending TX!
        fs::write(game_dir.join("savedata/helper.dll"), b"MZ").unwrap();
        let target_clone = meta.clone();
        let err = apply_revision_transactional(
            "restore",
            "g1",
            &mut meta,
            &roots,
            &target_clone,
            &snap,
            &roots,
            &NoopRegistryIo,
            RevisionKind::PreRestore,
            false,
            true,
            &[],
        );
        assert!(err.is_err());
        assert!(load_pending_tx(&data, "g1").is_none());
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn cas_deduplicates_blobs_compresses_text_and_detects_corruption() {
        let root = unique_dir("cas");
        let cas = CasStore::new(&root);
        let payload = b"SAVE_SLOT_PAYLOAD_0000".repeat(200);
        let (sha1, disk1) = cas.put_blob("slot01.sav", &payload).unwrap();
        let (sha2, disk2) = cas.put_blob("slot02.sav", &payload).unwrap();
        assert_eq!(sha1, sha2);
        assert_eq!(disk1, disk2);
        assert!(disk1 < payload.len() as u64 / 2);
        assert_eq!(cas.get_blob(&sha1).unwrap(), payload);

        let blob_file = cas.blob_path(&sha1).unwrap();
        let mut raw = fs::read(&blob_file).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0xAA;
        fs::write(&blob_file, raw).unwrap();
        assert!(cas.get_blob(&sha1).is_err());

        let (sha_raw, _) = cas.put_blob("thumb.png", b"raw-png-bytes").unwrap();
        let raw_file = cas.blob_path(&sha_raw).unwrap();
        let mut raw_bytes = fs::read(&raw_file).unwrap();
        raw_bytes[2] ^= 0xFF;
        fs::write(&raw_file, raw_bytes).unwrap();
        assert!(cas.get_blob(&sha_raw).is_err());
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn retention_prunes_old_auto_backups_keeps_pinned_and_sweeps_orphan_blobs() {
        let root = unique_dir("gc");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let mut meta = load_set_meta(&data, &idx.active_set_id).unwrap();
        meta.profile
            .locations
            .push(tracked_dir(Anchor::GameDir, "savedata"));
        save_set_meta(&data, &meta).unwrap();

        fs::write(game_dir.join("savedata/slot.sav"), b"pinned-data").unwrap();
        let pinned = capture_live_snapshot(
            &mut meta,
            &roots,
            &NoopRegistryIo,
            RevisionKind::Manual,
            Some("keep".into()),
            true,
            &[],
        )
        .unwrap();

        for i in 0..8 {
            fs::write(
                game_dir.join("savedata/slot.sav"),
                format!("auto-backup-payload-{i}"),
            )
            .unwrap();
            let _ = capture_live_snapshot(
                &mut meta,
                &roots,
                &NoopRegistryIo,
                RevisionKind::PreImport,
                None,
                false,
                &[],
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }

        let report = prune_and_gc(&data, Some("g1"), Duration::from_secs(0)).unwrap();
        assert_eq!(report.removed_revisions, 3);
        assert!(report.removed_blobs >= 3);
        assert!(load_revision(&data, &meta.set_id, &pinned.rev_id).is_some());
        let cas = CasStore::new(&data);
        let pinned_sha = &pinned.groups[0].files[0].sha256;
        assert_eq!(cas.get_blob(pinned_sha).unwrap(), b"pinned-data");

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn switching_overlapping_sets_swaps_files_and_registry_while_preserving_manual_edits() {
        let root = unique_dir("swap-overlap");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);
        let reg = MockRegistry::new();

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            p.registry_keys.push(saves::TrackedRegistryKey {
                path: r"HKCU\Software\Brand\Game".into(),
                source: TrackSource::Auto,
                enabled: true,
                last_seen_at: 1,
                shared_conflict: false,
            });
            true
        })
        .unwrap();

        fs::write(game_dir.join("savedata/slot01.sav"), b"SET_A_PLAY").unwrap();
        reg.set(r"HKCU\Software\Brand\Game", "Chapter", b"A1");

        let set_b = create_save_set_core(&data, "g1", None, "SetB".into(), Some(&set_a), None)
            .unwrap()
            .set_id;

        // First switch to brand-new empty SetB (manual allow_empty_target = true).
        let swapped =
            switch_active_set_core("g1", &set_b, false, true, &roots, &all, &reg).unwrap();
        assert!(swapped);
        assert!(!game_dir.join("savedata/slot01.sav").exists());
        assert!(!reg.trees.borrow().contains_key(r"HKCU\Software\Brand\Game"));

        // Player plays SetB and writes new save + registry.
        fs::write(game_dir.join("savedata/slot01.sav"), b"SET_B_PLAY").unwrap();
        reg.set(r"HKCU\Software\Brand\Game", "Chapter", b"B9");

        // Switch back to SetA (with allow_empty_target = false): SetA data + reg return!
        switch_active_set_core("g1", &set_a, false, false, &roots, &all, &reg).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"SET_A_PLAY"
        );
        let reg_a = &reg.trees.borrow()[r"HKCU\Software\Brand\Game"][""][0]
            .decode_data()
            .unwrap();
        assert_eq!(reg_a, b"A1");

        // Switch back to SetB: SetB's unsaved manual edits were preserved too!
        switch_active_set_core("g1", &set_b, false, false, &roots, &all, &reg).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"SET_B_PLAY"
        );
        let reg_b = &reg.trees.borrow()[r"HKCU\Software\Brand\Game"][""][0]
            .decode_data()
            .unwrap();
        assert_eq!(reg_b, b"B9");

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn switching_non_overlapping_editions_moves_zero_files() {
        let root = unique_dir("no-overlap");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata_cn")).unwrap();
        fs::create_dir_all(drive_c.join("users/test/AppData/Roaming/BrandJP")).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata_cn/cn.sav"), b"CN_LIVE").unwrap();
        fs::write(
            drive_c.join("users/test/AppData/Roaming/BrandJP/jp.sav"),
            b"JP_LIVE",
        )
        .unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_jp = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&set_jp), None, Some(&roots), |p| {
            p.locations
                .push(tracked_dir(Anchor::UserProfile, "AppData/Roaming/BrandJP"));
            true
        })
        .unwrap();

        let set_cn = create_save_set_core(&data, "g1", None, "CN".into(), None, None)
            .unwrap()
            .set_id;
        update_set_profile(&data, "g1", Some(&set_cn), None, Some(&roots), |p| {
            p.locations
                .push(tracked_dir(Anchor::GameDir, "savedata_cn"));
            true
        })
        .unwrap();

        // Non-overlapping sets switch active pointer with ZERO file swaps!
        let swapped =
            switch_active_set_core("g1", &set_cn, false, false, &roots, &all, &NoopRegistryIo)
                .unwrap();
        assert!(!swapped);
        assert_eq!(
            fs::read(game_dir.join("savedata_cn/cn.sav")).unwrap(),
            b"CN_LIVE"
        );
        assert_eq!(
            fs::read(drive_c.join("users/test/AppData/Roaming/BrandJP/jp.sav")).unwrap(),
            b"JP_LIVE"
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn import_full_cg_as_temporary_set_and_revert_preserves_main_progress() {
        let root = unique_dir("temp-full-cg");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/global.sav"), b"MY_CHAPTER_2").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let all = vec![game.clone()];
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let main_set = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&main_set), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();

        let cg_zip = root.join("full_cg.zip");
        fs::write(
            &cg_zip,
            write_zip(&[
                ZipWriteEntry {
                    path: "Game_FullCG/README.txt".into(),
                    data: b"readme".to_vec(),
                },
                ZipWriteEntry {
                    path: "Game_FullCG/savedata/global.sav".into(),
                    data: b"ALL_CG_UNLOCKED".to_vec(),
                },
            ])
            .unwrap(),
        )
        .unwrap();

        let result = execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![cg_zip],
                target_set_id: None,
                create_new_set_name: Some("Full CG".into()),
                switch_to_new_set: true,
                revert_after_run: true,
                mode: ImportMode::Replace,
                override_anchor: None,
                override_path: None,
                override_kind: None,
                override_strip_prefix: None,
                selected_files: None,
                selected_reg_files: None,
                allow_empty_overwrite: false,
            },
            &roots,
            &NoopRegistryIo,
        )
        .unwrap();
        assert!(result.switched);
        assert_ne!(result.set_id, main_set);
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"ALL_CG_UNLOCKED"
        );

        // Launch picks up the temporary revert target, and post-exit revert restores main progress!
        let (active_id, revert_to) = prepare_launch_save_set(
            &game,
            &game_dir.join("game.exe"),
            &roots,
            &all,
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(active_id, result.set_id);
        assert_eq!(revert_to.as_deref(), Some(main_set.as_str()));

        switch_active_set_core(
            "g1",
            revert_to.as_deref().unwrap(),
            false,
            false,
            &roots,
            &all,
            &NoopRegistryIo,
        )
        .unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"MY_CHAPTER_2"
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn hitode_package_export_and_reimport_roundtrips_files_and_registry() {
        let root = unique_dir("htsave-roundtrip");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/slot01.sav"), b"ROUNDTRIP_SAVE").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        let reg = MockRegistry::new();
        reg.set(r"HKCU\Software\Brand\Game", "Clear", b"YES");

        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            p.registry_keys.push(saves::TrackedRegistryKey {
                path: r"HKCU\Software\Brand\Game".into(),
                source: TrackSource::Auto,
                enabled: true,
                last_seen_at: 1,
                shared_conflict: false,
            });
            true
        })
        .unwrap();

        let pkg = root.join("backup.htsave");
        let bytes = export_save_set_core(&game, None, &pkg, false, &roots, &reg).unwrap();
        assert!(bytes > 0);

        // Overwrite live disk and registry, then re-import the `.htsave` package.
        fs::write(game_dir.join("savedata/slot01.sav"), b"OVERWRITTEN").unwrap();
        reg.set(r"HKCU\Software\Brand\Game", "Clear", b"NO");

        execute_import_core(
            &game,
            &ExecuteImportRequest {
                paths: vec![pkg],
                target_set_id: None,
                create_new_set_name: None,
                switch_to_new_set: false,
                revert_after_run: false,
                mode: ImportMode::Replace,
                override_anchor: None,
                override_path: None,
                override_kind: None,
                override_strip_prefix: None,
                selected_files: None,
                selected_reg_files: None,
                allow_empty_overwrite: false,
            },
            &roots,
            &reg,
        )
        .unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"ROUNDTRIP_SAVE"
        );
        let restored_reg = reg.trees.borrow()[r"HKCU\Software\Brand\Game"][""][0]
            .decode_data()
            .unwrap();
        assert_eq!(restored_reg, b"YES");

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn overview_reports_games_and_orphans_and_delete_orphans_sweeps_blobs() {
        let root = unique_dir("overview-orphans");
        let data = root.join("data");
        let drive_c = root.join("drive_c");
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::create_dir_all(dir_a.join("savedata")).unwrap();
        fs::create_dir_all(dir_b.join("savedata")).unwrap();
        fs::write(dir_a.join("savedata/a.sav"), b"GAME_A_SAVE").unwrap();
        fs::write(dir_b.join("savedata/b.sav"), b"GAME_B_ORPHAN_SAVE").unwrap();

        let game_a = make_game("g_a", dir_a.clone(), "game.exe", 932);
        let game_b = make_game("g_b", dir_b.clone(), "game.exe", 932);
        let roots_a = build_roots(&data, &drive_c, &game_a);
        let roots_b = build_roots(&data, &drive_c, &game_b);

        for (gid, roots) in [("g_a", &roots_a), ("g_b", &roots_b)] {
            update_set_profile(&data, gid, None, None, Some(roots), |p| {
                p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
                true
            })
            .unwrap();
            let idx = ensure_game_sets(&data, gid, None).unwrap();
            let mut meta = load_set_meta(&data, &idx.active_set_id).unwrap();
            capture_live_snapshot(
                &mut meta,
                roots,
                &NoopRegistryIo,
                RevisionKind::Manual,
                None,
                true,
                &[],
            )
            .unwrap();
        }

        // Remove game_b from library: overview MUST list g_b under `orphans`.
        let ov = overview_core(&data, std::slice::from_ref(&game_a));
        assert_eq!(ov.games.len(), 1);
        assert_eq!(ov.games[0].game_id, "g_a");
        assert_eq!(ov.games[0].backup_count, 1);
        assert_eq!(ov.orphans.len(), 1);
        assert_eq!(ov.orphans[0].game_id, "g_b");
        assert!(ov.orphans[0].bytes > 0);

        let report = delete_orphans_core(&data, std::slice::from_ref(&game_a), None).unwrap();
        assert!(report.removed_blobs >= 1);
        let after = overview_core(&data, std::slice::from_ref(&game_a));
        assert!(after.orphans.is_empty());
        assert_eq!(after.games[0].backup_count, 1);

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn resolve_picked_host_path_maps_gamedir_and_wine_anchors_and_rejects_outside() {
        let root = unique_dir("pick-loc");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        let outside = root.join("outside");
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(drive_c.join("users/player/AppData/Roaming/Brand/Title")).unwrap();
        fs::create_dir_all(drive_c.join("ProgramData/Brand")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let r1 = resolve_picked_host_path(&game_dir.join("savedata"), &game_dir, &drive_c, None)
            .unwrap();
        assert_eq!(
            r1,
            ResolvedPickedLocation {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
            }
        );

        let r2 = resolve_picked_host_path(
            &drive_c.join("users/player/AppData/Roaming/Brand/Title"),
            &game_dir,
            &drive_c,
            None,
        )
        .unwrap();
        assert_eq!(r2.anchor, Anchor::UserProfile);
        assert_eq!(r2.path, "AppData/Roaming/Brand/Title");

        let r3 = resolve_picked_host_path(
            &drive_c.join("ProgramData/Brand"),
            &game_dir,
            &drive_c,
            None,
        )
        .unwrap();
        assert_eq!(r3.anchor, Anchor::ProgramData);
        assert_eq!(r3.path, "Brand");

        // Game root itself and unrelated host directories are rejected.
        assert!(resolve_picked_host_path(&game_dir, &game_dir, &drive_c, None).is_err());
        assert!(resolve_picked_host_path(&outside, &game_dir, &drive_c, None).is_err());

        let _ = fs::remove_dir_all(root);
    }
}
