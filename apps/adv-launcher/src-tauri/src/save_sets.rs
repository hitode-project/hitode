//! Per-game Save Sets (`存档集`), content-addressable snapshot store (CAS),
//! crash-safe two-phase materialization, physical slot ledger and local
//! export/import orchestration (HOST-SAVE-7).
//!
//! Safety invariants enforced throughout this module:
//! 1. Physical Slot Isolation: slot ledger keys use canonical host paths, so
//!    two games with `GameDir/savedata` or separate `ProgramFiles` never
//!    collide. Only save sets of the same game are swapped out of a shared
//!    slot; a slot another game also uses is never swapped.
//! 2. Backup-Before-Mutate: every destructive disk/registry operation captures
//!    and `fsync`s (file + parent dir) a verified live snapshot into CAS before
//!    altering any file or registry key. The snapshot covers both the
//!    outgoing set and every registry key or untracked file the target set
//!    will overwrite.
//! 3. Two-Phase Staging + Per-Game TX Journal: target files are staged, SHA-256
//!    verified and `fsync`ed, and `games/<id>/pending-save-tx.json` is
//!    persisted before replacement. The journal records the removal scope and
//!    managed registry keys so a retry repeats exactly the interrupted
//!    operation. Interrupted transactions block only the affected game.
//! 4. Empty & Asset Guardrails: switches never wipe non-empty saves with an
//!    empty target unless the player confirmed it; imports and deletes never
//!    touch executables, game archives or fonts, system paths or unresolved
//!    `NeedsTarget` plans, and unsafe directories are never cleared.
//! 5. Storage-Friendly Retention & GC: shared CAS blob deduplication,
//!    conditional DEFLATE compression, superseded internal heads dropped
//!    outright, per-game auto-backup caps/budgets for visible backups and
//!    serialized mark-and-sweep GC.

use crate::library::{self, Library, LibraryGame};
#[cfg(any(not(windows), test))]
use crate::save_archive::PortableRegValue;
use crate::save_archive::{
    AlignmentConfidence, ImportMode, ImportPlan, PackageManifest, PlanContext, PortableRegTree,
    SnapshotFile, SnapshotGroup, SnapshotRegistryGroup, build_import_plan, encode_hitode_package,
    encode_raw_zip, filter_safe_reg_bytes, is_blocked_executable_path, is_protected_asset_path,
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

#[cfg(windows)]
use crate::saves::windows;
pub(crate) mod batch;
#[cfg(windows)]
mod native;
#[cfg(windows)]
pub(crate) use native::{backup_after_run, check_native_head, native_revert_target};

type Reply<T> = Result<T, String>;

const SETS_INDEX_FILE: &str = "save-sets.json";
const PHYSICAL_SLOTS_FILE: &str = "physical-slots.json";
const PENDING_TX_FILE: &str = "pending-save-tx.json";
pub(crate) const STORE_VERSION: u32 = 1;
pub(crate) const DEFAULT_SET_NAME: &str = "default";

const BLOB_HEADER_RAW: u8 = 0x00;
const BLOB_HEADER_DEFLATE: u8 = 0x01;
pub(crate) const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_SNAPSHOT_FILES: usize = 4096;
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
    PreSync,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSetMeta {
    pub version: u32,
    pub set_id: String,
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_key: Option<String>,
    /// Stable cross-device save-set identifier (`"default"` for the initial set,
    /// random `"sset_..."` for user-created sets so renames stay aligned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_set_id: Option<String>,
    /// User-chosen display name, or `"default"` for the initial set (localized by UI).
    pub name: String,
    /// Last time `name` was explicitly changed, used to propagate pure renames across devices.
    #[serde(default)]
    pub name_updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<LaunchFingerprint>,
    #[serde(default)]
    pub profile: SaveProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_rev: Option<String>,
    /// Revision captured while this set was used as a temporary one-shot set.
    /// Auto-sync MUST NOT push this revision until the user permanently uses
    /// or advances the set (`HOST-SAVE-8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed_push_rev: Option<String>,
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
    /// Additional causal parent revisions (e.g. the superseded branch when
    /// resolving a cross-device sync conflict so all devices converge cleanly).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_parents: Vec<String>,
    pub set_id: String,
    pub kind: RevisionKind,
    #[serde(default)]
    pub pinned: bool,
    /// Optional user-supplied note; automatic backups leave this `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_device_name: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub groups: Vec<SnapshotGroup>,
    #[serde(default)]
    pub registry_groups: Vec<SnapshotRegistryGroup>,
    pub total_bytes: u64,
    pub content_digest: String,
}

impl SaveRevision {
    /// Returns all unique causal parent revision IDs (`parent_rev` followed by
    /// `extra_parents`).
    pub fn parent_ids(&self) -> Vec<&str> {
        let mut out = Vec::with_capacity(1 + self.extra_parents.len());
        if let Some(p) = self.parent_rev.as_deref()
            && !p.is_empty()
        {
            out.push(p);
        }
        for p in &self.extra_parents {
            let p = p.as_str();
            if !p.is_empty() && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }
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
    /// Registry subtrees replaced by the target revision in Step 4.
    #[serde(default)]
    pub managed_reg_roots: Vec<String>,
    /// Which rollback files Step 4 removed before installing the target.
    #[serde(default)]
    pub remove_scope: RemoveScope,
    /// More files that Step 4 removes.
    #[serde(default)]
    pub removed: Vec<(Anchor, String)>,
    pub staging_dir: PathBuf,
    pub created_at: u64,
}

impl PendingTransaction {
    fn dependencies(&self) -> [(&str, &str); 2] {
        [
            (&self.rollback_set_id, &self.rollback_rev_id),
            (&self.target_set_id, &self.target_rev_id),
        ]
    }
}

/// The displaced owner of the target files need not be the active set.
/// Keep the selection intent in the journal, outside the UI status payload.
#[derive(Serialize, Deserialize)]
struct Journal {
    #[serde(flatten)]
    tx: PendingTransaction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<SelectionChange>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionChange {
    previous_active: String,
    previous_return: Option<String>,
    next_return: Option<String>,
}

impl SelectionChange {
    pub(crate) fn new(index: &GameSaveSets, target: &str, temporary: bool) -> Self {
        let next_return = if !temporary {
            None
        } else if target == index.active_set_id {
            index.temporary_revert_to.clone()
        } else {
            Some(index.active_set_id.clone())
        };
        Self {
            previous_active: index.active_set_id.clone(),
            previous_return: index.temporary_revert_to.clone(),
            next_return,
        }
    }

    /// The outgoing head may have been created by the transaction's backup.
    /// Persist its exclusion while the old index still marks it temporary.
    /// A failed write leaves the old guard (and any recovery journal) intact.
    fn commit(&self, roots: &HostRoots<'_>, game: &str, index: &mut GameSaveSets) -> Reply<()> {
        let data = roots.data_dir;
        if self.previous_return.is_some() && self.previous_active != index.active_set_id {
            let mut outgoing = load_set_meta(data, &self.previous_active)
                .filter(|m| m.game_id == game)
                .ok_or("Temporary save set missing")?;
            if outgoing.head_rev != outgoing.suppressed_push_rev {
                outgoing.suppressed_push_rev = outgoing.head_rev.clone();
                save_set_meta(data, &outgoing).map_err(|e| e.to_string())?;
            }
        }
        // An explicit permanent selection must survive the next launch,
        // including when recovery completed the switch.
        if index.temporary_revert_to.is_none()
            && let Ok(fp) =
                compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage)
        {
            index
                .by_launch_key
                .insert(fp.key(), index.active_set_id.clone());
        }
        save_game_sets(data, game, index).map_err(|e| e.to_string())
    }
}

/// Which files of the pre-operation snapshot a transaction removes before it
/// installs the target revision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoveScope {
    /// Every managed file: the target replaces the whole save set.
    #[default]
    All,
    /// Only files inside the target revision's locations ("replace" import).
    Overlapping,
    /// Nothing: the target is overlaid ("merge" import).
    Keep,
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
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    pub backup_rev_id: Option<String>,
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

/// Registry transport for the shared snapshot engine. Hosts provide either
/// the Wine server or locally approved Windows user keys.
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
    not(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))
))]
pub struct NoopRegistryIo;

#[cfg(any(
    test,
    not(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))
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
struct LiveRegistryHold {
    _components: std::sync::RwLockReadGuard<'static, ()>,
    _env: std::sync::RwLockReadGuard<'static, ()>,
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl<'a> LiveRegistryIo<'a> {
    /// What the session needs, and the hold on its installation and prefix
    /// until it ends.
    fn options(&self) -> Result<(adv_shell::Options, LiveRegistryHold), String> {
        let hold = LiveRegistryHold {
            _components: crate::redist::components::hold(),
            _env: crate::drive::hold_wine_env(),
        };
        let exe = self.game.folder.join(&self.game.exe);
        let mut options = adv_shell::Options::new(exe, self.game_data_dir.clone());
        options.codepage = Some(self.game.codepage);
        options.install_dir = self.game.program_files.clone();
        crate::drive::apply(self.app, &mut options)?;
        let app_data = self.app.path().app_data_dir().map_err(|e| e.to_string())?;
        crate::drive::prepare_wine(&app_data, None, None)?;
        Ok((options, hold))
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
        let (options, _hold) = self.options()?;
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
        let (options, _hold) = self.options()?;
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
        let (options, _hold) = self.options()?;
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

pub(crate) fn new_random_id(prefix: &str) -> String {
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

pub(crate) fn valid_id(id: &str) -> bool {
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

pub(crate) fn game_sets_path(data_dir: &Path, game_id: &str) -> io::Result<PathBuf> {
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

pub(crate) fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(crate) fn write_atomic_fsync(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_atomic_fsync(path, &bytes)
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    let Ok(bytes) = fs::read(path) else {
        return T::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub(crate) fn canon_missing(path: &Path) -> PathBuf {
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

#[cfg(unix)]
pub(crate) fn available_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let probe = path.ancestors().find(|p| p.exists())?;
    let cpath = CString::new(probe.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs fills the output on success. The C path outlives the call.
    let mut stat = std::mem::MaybeUninit::uninit();
    if unsafe { libc::statvfs(cpath.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned success.
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Checks that the volume containing `path` has at least `needed * 2.5` free bytes.
pub fn check_disk_space(path: &Path, needed_bytes: u64) -> Result<(), String> {
    if needed_bytes == 0 {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(bytes) = available_space(path) {
        return require_space(bytes, needed_bytes);
    }
    #[cfg(windows)]
    if !path.as_os_str().is_empty() {
        return require_space(native::available_space(path)?, needed_bytes);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn require_space(avail: u64, needed_bytes: u64) -> Result<(), String> {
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
        Self::verify_encoded_blob(expected_sha, &raw)
    }

    /// Returns true if `expected_sha` exists on disk AND passes integrity verification,
    /// so a corrupted local blob is re-fetched instead of failing at staging time.
    pub fn has_valid_blob(&self, expected_sha: &str) -> bool {
        self.blob_path(expected_sha)
            .ok()
            .and_then(|p| fs::read(p).ok())
            .is_some_and(|raw| Self::verify_encoded_blob(expected_sha, &raw).is_ok())
    }

    /// Reads the raw CAS-encoded blob bytes after verifying the decoded payload
    /// matches `expected_sha` (so transports can relay CAS blocks directly
    /// without re-compressing).
    pub fn get_raw_blob(&self, expected_sha: &str) -> Result<Vec<u8>, String> {
        let path = self.blob_path(expected_sha)?;
        let raw = fs::read(&path).map_err(|e| format!("read blob {expected_sha}: {e}"))?;
        Self::verify_encoded_blob(expected_sha, &raw)?;
        Ok(raw)
    }

    /// Verifies an untrusted raw CAS-encoded blob (checking header, size limit
    /// and decoded SHA-256 against `expected_sha`) before writing it atomically.
    /// Overwrites an existing file if the on-disk copy is corrupt.
    pub fn put_raw_blob(&self, expected_sha: &str, encoded: &[u8]) -> Result<u64, String> {
        Self::verify_encoded_blob(expected_sha, encoded)?;
        let path = self.blob_path(expected_sha)?;
        if let Ok(existing_raw) = fs::read(&path)
            && Self::verify_encoded_blob(expected_sha, &existing_raw).is_ok()
        {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
            return Ok(existing_raw.len() as u64);
        }
        write_atomic_fsync(&path, encoded)
            .map_err(|e| format!("write blob {expected_sha}: {e}"))?;
        Ok(encoded.len() as u64)
    }

    pub(crate) fn verify_encoded_blob(expected_sha: &str, raw: &[u8]) -> Result<Vec<u8>, String> {
        Self::verify_bounded_blob(expected_sha, raw, MAX_BLOB_BYTES)
    }
    pub(crate) fn verify_bounded_blob(
        expected_sha: &str,
        raw: &[u8],
        limit: usize,
    ) -> Result<Vec<u8>, String> {
        if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid blob sha256: {expected_sha}"));
        }
        let (&header, payload) = raw
            .split_first()
            .ok_or_else(|| format!("empty corrupt blob {expected_sha}"))?;
        let plain = match header {
            BLOB_HEADER_RAW => {
                if payload.len() > limit {
                    return Err(format!(
                        "blob {expected_sha} exceeds single-blob limit ({} bytes)",
                        payload.len()
                    ));
                }
                payload.to_vec()
            }
            BLOB_HEADER_DEFLATE => {
                miniz_oxide::inflate::decompress_to_vec_with_limit(payload, limit)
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

pub(crate) fn save_revision(data_dir: &Path, rev: &SaveRevision) -> io::Result<()> {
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

/// Only a missing file means the game is idle. A failed read or decode
/// still blocks launch, synchronization and destructive operations.
fn load_journal(data_dir: &Path, game_id: &str) -> Option<Reply<Journal>> {
    let bytes = match pending_tx_path(data_dir, game_id).and_then(fs::read) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(format!("Cannot read the save transaction: {e}"))),
    };
    Some(
        serde_json::from_slice::<Journal>(&bytes)
            .map_err(|e| format!("Cannot read the save transaction: {e}"))
            .and_then(|journal| {
                let tx = &journal.tx;
                if tx.game_id == game_id
                    && valid_id(&tx.tx_id)
                    && tx
                        .dependencies()
                        .iter()
                        .all(|(set, rev)| valid_id(set) && valid_id(rev))
                {
                    Ok(journal)
                } else {
                    Err("Invalid save transaction".into())
                }
            }),
    )
}

pub fn load_pending_tx(data_dir: &Path, game_id: &str) -> Option<Reply<PendingTransaction>> {
    load_journal(data_dir, game_id).map(|result| result.map(|journal| journal.tx))
}

pub fn list_all_pending_txs(data_dir: &Path) -> Reply<Vec<PendingTransaction>> {
    let mut out = Vec::new();
    let games_dir = data_dir.join("games");
    let Ok(entries) = fs::read_dir(games_dir) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if let Some(game_id) = entry.file_name().to_str()
            && valid_id(game_id)
            && let Some(tx) = load_pending_tx(data_dir, game_id).transpose()?
        {
            out.push(tx);
        }
    }
    out.sort_by_key(|tx| tx.created_at);
    Ok(out)
}

fn save_pending_tx(
    data_dir: &Path,
    tx: PendingTransaction,
    selection: Option<SelectionChange>,
) -> io::Result<()> {
    let path = pending_tx_path(data_dir, &tx.game_id)?;
    write_json_atomic(&path, &Journal { tx, selection })
}

fn clear_pending_tx(data_dir: &Path, game_id: &str) -> Reply<()> {
    let path = pending_tx_path(data_dir, game_id).map_err(|e| e.to_string())?;
    fs::remove_file(&path).map_err(|e| format!("Cannot finish the save transaction: {e}"))?;
    sync_parent_dir(&path);
    Ok(())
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
        sync_set_id: Some(DEFAULT_SET_NAME.into()),
        name: DEFAULT_SET_NAME.into(),
        name_updated_at: 0,
        compat: None,
        profile: existing_profile,
        head_rev: None,
        suppressed_push_rev: None,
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

pub(crate) fn save_game_sets(
    data_dir: &Path,
    game_id: &str,
    index: &GameSaveSets,
) -> io::Result<()> {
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

/// Returns the existing `GameSaveSets` index without creating files on disk.
fn read_existing_game_sets(data_dir: &Path, game_id: &str) -> Option<GameSaveSets> {
    let idx_path = game_sets_path(data_dir, game_id).ok()?;
    let bytes = fs::read(idx_path).ok()?;
    serde_json::from_slice::<GameSaveSets>(&bytes).ok()
}

/// Returns the active save set's metadata without creating new files on disk.
pub fn load_existing_active_set_meta(data_dir: &Path, game_id: &str) -> Option<SaveSetMeta> {
    let index = read_existing_game_sets(data_dir, game_id)?;
    load_set_meta(data_dir, &index.active_set_id)
}

/// Returns the active save set's identifier if a game index exists.
#[cfg(not(windows))]
pub fn active_set_id(data_dir: &Path, game_id: &str) -> Option<String> {
    read_existing_game_sets(data_dir, game_id).map(|idx| idx.active_set_id)
}

/// Returns `true` when the game has a pending temporary-set revert pointer.
pub fn has_temporary_revert(data_dir: &Path, game_id: &str) -> bool {
    read_existing_game_sets(data_dir, game_id).is_some_and(|idx| idx.temporary_revert_to.is_some())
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
            record_set_slots_in_ledger(data_dir, &meta, r);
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

pub(crate) fn record_set_slots_in_ledger(
    data_dir: &Path,
    meta: &SaveSetMeta,
    roots: &HostRoots<'_>,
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
        let files = if loc.kind == LocationKind::File {
            vec![loc.path.clone()]
        } else {
            loc.observed_files.clone()
        };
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

pub(crate) fn compute_content_digest(
    groups: &[SnapshotGroup],
    registry_groups: &[SnapshotRegistryGroup],
) -> String {
    // Hash a canonical map of portable destinations -> content SHA-256 so
    // identical files hash identically whether tracked as a Directory or
    // individual Files, while distinct destinations never collide.
    let mut canonical_files: BTreeMap<(Anchor, String), String> = BTreeMap::new();
    for group in groups {
        for file in &group.files {
            let full_rel = normalize_nfc(&group_file_rel(group, file)).to_ascii_lowercase();
            canonical_files.insert((group.hint.anchor, full_rel), file.sha256.clone());
        }
    }
    type CanonicalRegSubkeys = BTreeMap<String, Vec<(String, u32, String)>>;
    let mut canonical_reg: BTreeMap<String, CanonicalRegSubkeys> = BTreeMap::new();
    for reg in registry_groups {
        let root_key = reg.hint_key.to_ascii_lowercase();
        let tree_map = canonical_reg.entry(root_key).or_default();
        for (sub, vals) in &reg.tree {
            let mut entries: Vec<(String, u32, String)> = vals
                .iter()
                .map(|v| (v.name.to_ascii_lowercase(), v.kind, v.data_b64.clone()))
                .collect();
            entries.sort();
            tree_map.insert(sub.to_ascii_lowercase(), entries);
        }
    }

    let mut hasher = Sha256::new();
    for ((anchor, full_rel), sha) in canonical_files {
        let anchor_tag = match anchor {
            Anchor::GameDir => "gameDir",
            Anchor::UserProfile => "userProfile",
            Anchor::ProgramData => "programData",
            Anchor::ProgramFiles => "programFiles",
            Anchor::DriveCRoot => "driveCRoot",
        };
        hasher.update(b"F:");
        hasher.update(anchor_tag.as_bytes());
        hasher.update(b":");
        hasher.update(full_rel.as_bytes());
        hasher.update(b"=");
        hasher.update(sha.as_bytes());
        hasher.update(b"\n");
    }
    for (root_key, subkeys) in canonical_reg {
        hasher.update(b"R:");
        hasher.update(root_key.as_bytes());
        hasher.update(b"\n");
        for (sub, vals) in subkeys {
            hasher.update(sub.as_bytes());
            hasher.update(b"\n");
            for (name, kind, data_b64) in vals {
                hasher.update(name.as_bytes());
                hasher.update(b":");
                hasher.update(kind.to_le_bytes());
                hasher.update(b":");
                hasher.update(data_b64.as_bytes());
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

pub(crate) fn is_ignored_in(ignored: &[IgnoredRule], anchor: Anchor, rel_path: &str) -> bool {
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
        #[cfg(windows)]
        if windows::native(roots.drive_c) {
            return Err(format!("Unsafe or unavailable save location: {}", loc.path));
        }
        return Ok(Vec::new());
    };
    let meta = match fs::symlink_metadata(&host) {
        Ok(meta) => meta,
        #[cfg(windows)]
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
        Err(_) => return Ok(Vec::new()),
    };
    if meta.file_type().is_symlink() {
        return Ok(Vec::new());
    }

    #[cfg(not(windows))]
    let mut source = crate::network::Reader::new(roots.data_dir);
    #[cfg(not(windows))]
    let mut read = |path: &Path| source.read(path);
    #[cfg(windows)]
    let read = |path: &Path| fs::read(path);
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
            let data = read(&host).map_err(|e| format!("read {}: {e}", host.display()))?;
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
                    #[cfg(windows)]
                    if windows::reparse(&entry.metadata().map_err(|e| e.to_string())?) {
                        return Err("Cannot back up a reparse point".into());
                    }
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
                        let data = read(&entry.path()).map_err(|e| format!("read {rel}: {e}"))?;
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

type SnapshotTargets = (BTreeSet<(Anchor, String)>, BTreeSet<String>);

fn snapshot_exact_targets(
    groups: &[SnapshotGroup],
    registry_groups: &[SnapshotRegistryGroup],
) -> SnapshotTargets {
    let files = groups
        .iter()
        .flat_map(|g| {
            g.files
                .iter()
                .map(move |f| (g.hint.anchor, group_file_rel(g, f)))
        })
        .collect();
    let regs = registry_groups.iter().map(|r| r.hint_key.clone()).collect();
    (files, regs)
}

fn is_auto_safety_backup(kind: RevisionKind) -> bool {
    matches!(
        kind,
        RevisionKind::PreSwitch
            | RevisionKind::PreRestore
            | RevisionKind::PreSync
            | RevisionKind::PreImport
    )
}

fn matching_backup(
    data_dir: &Path,
    set_id: &str,
    digest: &str,
    groups: &[SnapshotGroup],
    registry: &[SnapshotRegistryGroup],
) -> Option<SaveRevision> {
    let targets = snapshot_exact_targets(groups, registry);
    list_set_revisions(data_dir, set_id).into_iter().find(|r| {
        r.kind != RevisionKind::ActiveHead
            && r.content_digest == digest
            && snapshot_exact_targets(&r.groups, &r.registry_groups) == targets
    })
}

/// Captures a verified, content-addressed snapshot of `meta`'s live host files
/// and tracked registry subtrees into the CAS store, plus any untracked
/// `extra_locations` and `extra_reg_keys` an operation is about to overwrite.
///
/// When `kind == RevisionKind::ActiveHead`, nothing extra is requested and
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
    extra_locations: &[TrackedLocation],
) -> Result<SaveRevision, String> {
    let cas = CasStore::new(roots.data_dir);
    let mut groups = Vec::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let strict_limits = kind == RevisionKind::Manual;
    #[cfg(windows)]
    let strict_limits = strict_limits || windows::native(roots.drive_c);

    let primary_count = meta.profile.locations.iter().filter(|l| l.enabled).count();
    let enabled_locs: Vec<TrackedLocation> = meta
        .profile
        .locations
        .iter()
        .filter(|l| l.enabled)
        .chain(extra_locations)
        .cloned()
        .collect();

    #[cfg(windows)]
    if windows::native(roots.drive_c) {
        let mut permissions = windows::Permissions::read(roots.data_dir, &meta.game_id)?;
        for loc in &enabled_locs {
            permissions.require(
                roots.data_dir,
                &meta.game_id,
                loc.anchor,
                &loc.path,
                loc.kind,
            )?;
            validate_save_location(loc.anchor, &loc.path, loc.kind, roots)?;
        }
    }

    for (idx, loc) in enabled_locs.iter().enumerate() {
        let is_extra = idx >= primary_count;
        let files = collect_files_for_location(
            loc,
            if is_extra { &[] } else { &meta.profile.ignored },
            roots,
            &cas,
            &mut total_files,
            &mut total_bytes,
            strict_limits || is_extra,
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
    #[cfg(windows)]
    if windows::native(roots.drive_c) {
        let mut seen = std::collections::BTreeSet::new();
        enabled_reg_keys.retain(|k| {
            windows::logical_key(k)
                .map(|key| seen.insert(key.to_lowercase()))
                .unwrap_or(true)
        });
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

    let is_empty_snapshot = groups.iter().all(|g| g.files.is_empty()) && registry_groups.is_empty();
    let effective_kind =
        if is_auto_safety_backup(kind) && !pinned && label.is_none() && is_empty_snapshot {
            // Still persist a rollback revision for TX crash recovery, but keep
            // empty 0-file snapshots internal so they never clutter backup history
            // and are pruned once the transaction commits.
            RevisionKind::ActiveHead
        } else {
            kind
        };

    // Deduplicate automatic pre-mutation safety backups (`PreSwitch` / `PreRestore` /
    // `PreSync` / `PreImport`) when a visible backup in this save set already captures
    // the exact same files and registry contents (ignoring file mtime changes from swaps).
    if is_auto_safety_backup(effective_kind)
        && !pinned
        && label.is_none()
        && let Some(existing) = matching_backup(
            roots.data_dir,
            &meta.set_id,
            &digest,
            &groups,
            &registry_groups,
        )
    {
        if meta.head_rev.is_none() {
            meta.head_rev = Some(existing.rev_id.clone());
            meta.updated_at = library::now();
            save_set_meta(roots.data_dir, meta).map_err(|e| format!("save set meta: {e}"))?;
        }
        return Ok(existing);
    }

    let now = library::now();
    let rev = SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev"),
        parent_rev: meta.head_rev.clone(),
        extra_parents: Vec::new(),
        set_id: meta.set_id.clone(),
        kind: effective_kind,
        pinned,
        label,
        origin_device_id: None,
        origin_device_name: None,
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
            #[cfg(windows)]
            if entry
                .metadata()
                .map_or(true, |meta| windows::reparse(&meta))
            {
                return false;
            }
            if kind.is_symlink() {
                return false;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_blocked_executable_path(&name) || is_protected_asset_path(&name) {
                    return false;
                }
            }
        }
    }
    true
}

/// Minimum depth of a tracked location so it never covers a shared parent
/// such as `AppData/Roaming` or `Documents` (the runtime applies the same
/// rule to automatically tracked directories).
fn min_location_depth(anchor: Anchor, path: &str) -> usize {
    if anchor != Anchor::UserProfile {
        return 1;
    }
    let parts: Vec<String> = path.split('/').map(str::to_ascii_lowercase).collect();
    let (offset, rest) = match parts.first() {
        Some(first) if first == "public" => (1, &parts[1..]),
        _ => (0, &parts[..]),
    };
    let base = match rest {
        [a, b, ..] if a == "appdata" && matches!(b.as_str(), "roaming" | "local" | "locallow") => 3,
        [a, b, ..] if matches!(a.as_str(), "documents" | "my documents") && b == "my games" => 3,
        [a, ..]
            if matches!(
                a.as_str(),
                "appdata" | "documents" | "my documents" | "saved games" | "application data"
            ) =>
        {
            2
        }
        _ => 1,
    };
    offset + base
}

/// Shared by manual locations and incoming manifests before any host access.
pub(crate) fn validate_portable_location(anchor: Anchor, path: &str) -> Result<(), String> {
    if is_unsafe_import_target(anchor, path) {
        return Err(format!(
            "{path} is a system, program or game asset path, not a save location"
        ));
    }
    let depth = path.split('/').filter(|s| !s.is_empty()).count();
    if depth < min_location_depth(anchor, path) {
        return Err(format!(
            "{path} is a shared folder; choose the game's own folder inside it"
        ));
    }
    if anchor == Anchor::DriveCRoot
        && path.split('/').next().is_some_and(|p| {
            p.eq_ignore_ascii_case("users") || p.eq_ignore_ascii_case("programdata")
        })
    {
        return Err(format!(
            "{path} belongs to the user profile or ProgramData; choose the folder through the picker"
        ));
    }
    Ok(())
}

/// Rejects a save location the player adds by hand that would make save-set
/// switches delete files other than saves: system and asset paths, shared
/// parents, and folders holding programs or game assets.
pub fn validate_save_location(
    anchor: Anchor,
    path: &str,
    kind: LocationKind,
    roots: &HostRoots<'_>,
) -> Result<(), String> {
    #[cfg(windows)]
    if windows::native(roots.drive_c) {
        let host = windows::resolve(anchor, path, roots.game_folder)
            .ok_or("Unsupported or unsafe Windows save location")?;
        if anchor == Anchor::ProgramData && !path.contains('/') {
            return Err("Select a game-specific folder under ProgramData".into());
        }
        if let Ok(meta) = fs::symlink_metadata(host)
            && meta.is_dir() != (kind == LocationKind::Directory)
        {
            return Err("Save location type does not match".into());
        }
    }
    validate_portable_location(anchor, path)?;
    if kind == LocationKind::Directory
        && let Some(host) = resolve_host_path(
            anchor,
            path,
            roots.game_folder,
            roots.drive_c,
            roots.program_files,
        )
        && !is_safe_dir_for_clean(&host)
    {
        return Err(format!(
            "{path} contains programs, game assets or too many files to manage as saves"
        ));
    }
    Ok(())
}

pub(crate) fn revision_file_count(rev: &SaveRevision) -> usize {
    rev.groups.iter().map(|g| g.files.len()).sum()
}

/// The anchor-relative path a snapshot file materializes at.
pub(crate) fn group_file_rel(group: &SnapshotGroup, file: &SnapshotFile) -> String {
    match group.hint.kind {
        LocationKind::Directory => format!("{}/{}", group.hint.path, file.rel),
        LocationKind::File => group.hint.path.clone(),
    }
}

/// Whether the anchor-relative `rel` lies inside the location `group` covers.
fn group_covers(group: &SnapshotGroup, anchor: Anchor, rel: &str) -> bool {
    if group.hint.anchor != anchor {
        return false;
    }
    match group.hint.kind {
        LocationKind::File => rel.eq_ignore_ascii_case(&group.hint.path),
        LocationKind::Directory => rel
            .to_ascii_lowercase()
            .starts_with(&format!("{}/", group.hint.path.to_ascii_lowercase())),
    }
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

/// A managed file a transaction deletes, with the directory up to which emptied
/// parents are pruned.
struct Removal {
    host: PathBuf,
    prune_stop: Option<PathBuf>,
}

/// Lists `removed` and the files of `old_rev` that `scope` removes before
/// `target` installs, never including executables, game assets, symlinks or
/// paths `target` rewrites. Fails if a directory that would be cleaned is unsafe.
fn plan_removals(
    old_rev: &SaveRevision,
    target: &SaveRevision,
    scope: RemoveScope,
    removed: &[(Anchor, String)],
    roots: &HostRoots<'_>,
    keep_paths: &BTreeSet<PathBuf>,
) -> Result<Vec<Removal>, String> {
    let removable = |anchor, rel: &str| -> Option<PathBuf> {
        if is_blocked_executable_path(rel) || is_protected_asset_path(rel) {
            return None;
        }
        let (game, drive_c) = (roots.game_folder, roots.drive_c);
        let host = resolve_host_path(anchor, rel, game, drive_c, roots.program_files)?;
        let file = fs::symlink_metadata(&host).is_ok_and(|meta| meta.is_file());
        (file && !keep_paths.contains(&host)).then_some(host)
    };
    let mut out: Vec<_> = removed
        .iter()
        .filter_map(|(anchor, rel)| removable(*anchor, rel))
        .map(|host| Removal {
            host,
            prune_stop: None,
        })
        .collect();
    if scope == RemoveScope::Keep {
        return Ok(out);
    }
    for group in &old_rev.groups {
        let base_host = resolve_host_path(
            group.hint.anchor,
            &group.hint.path,
            roots.game_folder,
            roots.drive_c,
            roots.program_files,
        );
        let mut checked_dir = false;
        for file in &group.files {
            let rel = group_file_rel(group, file);
            if scope == RemoveScope::Overlapping
                && !target
                    .groups
                    .iter()
                    .any(|g| group_covers(g, group.hint.anchor, &rel))
            {
                continue;
            }
            if group.hint.kind == LocationKind::Directory
                && !checked_dir
                && let Some(dir) = &base_host
            {
                if !is_safe_dir_for_clean(dir) {
                    return Err(format!(
                        "refusing to clean unsafe directory {:?}/{} (contains executables, game assets, symlinks, or too many entries)",
                        group.hint.anchor, group.hint.path
                    ));
                }
                checked_dir = true;
            }
            let Some(host) = removable(group.hint.anchor, &rel) else {
                continue;
            };
            out.push(Removal {
                host,
                prune_stop: match group.hint.kind {
                    LocationKind::Directory => base_host.clone(),
                    LocationKind::File => None,
                },
            });
        }
    }
    Ok(out)
}

fn apply_removals(removals: &[Removal]) -> Result<(), String> {
    for removal in removals {
        if let Err(err) = fs::remove_file(&removal.host)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(format!("remove {}: {err}", removal.host.display()));
        }
        if let (Some(parent), Some(stop)) = (removal.host.parent(), &removal.prune_stop) {
            prune_empty_dirs_up_to(parent, stop);
        }
    }
    Ok(())
}

/// Optional filtered external `.reg` files to apply inside Step 4 of a
/// transaction (already stripped of unsafe system/global keys).
pub struct TxRegImport {
    pub safe_reg_bytes: Vec<u8>,
    pub allowed_keys: Vec<String>,
}

fn push_unique_key(list: &mut Vec<String>, key: &str) {
    if is_safe_save_registry_key(key) && !list.iter().any(|k| k.eq_ignore_ascii_case(key)) {
        list.push(key.to_owned());
    }
}

fn staged_reg_path(stage_dir: &Path, idx: usize) -> PathBuf {
    stage_dir.join(format!("ext_{idx}.reg"))
}

/// Re-imports every staged external `.reg` file of a transaction, in order.
fn import_staged_regs(stage_dir: &Path, reg_io: &dyn RegistryIo) -> Result<usize, String> {
    let mut written = 0usize;
    for idx in 0.. {
        let path = staged_reg_path(stage_dir, idx);
        if !path.is_file() {
            break;
        }
        written += reg_io.import_reg_file(&path)?;
    }
    Ok(written)
}

/// How one transaction treats the save set currently on disk.
pub struct TxOptions<'a> {
    pub op: &'a str,
    pub selection: Option<&'a SelectionChange>,
    pub backup_kind: RevisionKind,
    pub allow_empty_overwrite: bool,
    pub remove_scope: RemoveScope,
    /// Files to remove beyond that.
    pub removed: &'a [(Anchor, String)],
    pub extra_reg_imports: &'a [TxRegImport],
}

/// Two-phase crash-safe materialization of `target_rev` for one game, after
/// taking a verified `rollback_rev` backup of `occupant_meta` (the save set of
/// the same game whose files are on disk).
///
/// The backup also covers every file the target would overwrite outside the
/// occupant's tracked locations and every registry subtree the target
/// replaces, so a rollback restores the exact pre-operation state.
#[allow(clippy::too_many_arguments)]
pub fn apply_revision_transactional<F>(
    game_id: &str,
    occupant_meta: &mut SaveSetMeta,
    target_meta: &SaveSetMeta,
    target_rev: &SaveRevision,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    opts: &TxOptions<'_>,
    commit_meta: F,
) -> Result<(SaveRevision, usize), String>
where
    F: FnOnce() -> Result<(), String>,
{
    if load_pending_tx(roots.data_dir, game_id).is_some() {
        return Err(
            "a previous save operation for this game did not finish; recover it before continuing"
                .into(),
        );
    }
    #[cfg(windows)]
    let permissions = if windows::native(roots.drive_c) {
        native::require_idle(roots)?;
        if !opts.extra_reg_imports.is_empty() {
            return Err("Use a portable Hitode registry snapshot on Windows".into());
        }
        // The active game's mirror also protects ignored paths when a disjoint
        // set switch uses the target itself as the occupant.
        let active = saves::load_profile(roots.data_dir, game_id);
        let profiles = [&occupant_meta.profile, &target_meta.profile, &active];
        windows::authorize_removals(roots, game_id, opts.removed)
            .and_then(|()| native::preflight(roots, target_rev))
            .and_then(|()| windows::authorize_revision(roots, game_id, target_rev, &profiles))
            .map_err(|error| format!("save_location_unavailable: {error}"))?
    } else {
        None
    };

    // Pre-check disk space on app_data_dir and target volumes.
    check_disk_space(roots.data_dir, target_rev.total_bytes)?;
    if !cfg!(windows) || !roots.drive_c.as_os_str().is_empty() {
        check_disk_space(roots.game_folder, target_rev.total_bytes)?;
        check_disk_space(roots.drive_c, target_rev.total_bytes)?;
    }

    // Resolve every destination before touching anything, and abort up front if
    // any existing destination file exceeds the single-blob backup limit so we
    // never overwrite bytes that cannot be captured into the rollback snapshot.
    let mut destinations: Vec<(usize, usize, PathBuf, Anchor, String)> = Vec::new();
    for (g_idx, group) in target_rev.groups.iter().enumerate() {
        for (f_idx, file) in group.files.iter().enumerate() {
            let dest_rel = group_file_rel(group, file);
            if is_unsafe_import_target(group.hint.anchor, &dest_rel) {
                return Err(format!(
                    "refusing to write blocked or unsafe path {:?}/{dest_rel}",
                    group.hint.anchor
                ));
            }
            let dest_host = resolve_host_path(
                group.hint.anchor,
                &dest_rel,
                roots.game_folder,
                roots.drive_c,
                roots.program_files,
            )
            .ok_or_else(|| {
                format!(
                    "unsafe or unresolvable save path {:?}/{dest_rel}",
                    group.hint.anchor
                )
            })?;
            if let Ok(meta) = fs::symlink_metadata(&dest_host)
                && !meta.file_type().is_symlink()
                && meta.is_file()
                && meta.len() > MAX_BLOB_BYTES as u64
            {
                return Err(format!(
                    "refusing to overwrite {dest_rel}: existing file exceeds single-blob backup limit ({} bytes)",
                    meta.len()
                ));
            }
            destinations.push((g_idx, f_idx, dest_host, group.hint.anchor, dest_rel));
        }
    }

    // Registry subtrees the target replaces: a whole-set swap replaces both
    // sides' keys; a partial import replaces only the keys it carries.
    let mut managed_reg_roots: Vec<String> = Vec::new();
    if opts.remove_scope == RemoveScope::All {
        for key in occupant_meta
            .profile
            .registry_keys
            .iter()
            .filter(|r| r.enabled && !r.shared_conflict)
        {
            push_unique_key(&mut managed_reg_roots, &key.path);
        }
    }
    let mut target_reg_trees = BTreeMap::new();
    for g in &target_rev.registry_groups {
        if is_safe_save_registry_key(&g.hint_key) {
            push_unique_key(&mut managed_reg_roots, &g.hint_key);
            target_reg_trees.insert(g.hint_key.clone(), g.tree.clone());
        }
    }
    let mut extra_reg_roots: Vec<String> = Vec::new();
    for item in opts.extra_reg_imports {
        for key in &item.allowed_keys {
            push_unique_key(&mut extra_reg_roots, key);
        }
    }
    let mut backup_reg_keys = managed_reg_roots.clone();
    for key in &extra_reg_roots {
        push_unique_key(&mut backup_reg_keys, key);
    }

    // Existing files the target overwrites outside the occupant's own tracked
    // locations are backed up too.
    let tracked: Vec<SnapshotGroup> = occupant_meta
        .profile
        .locations
        .iter()
        .filter(|l| l.enabled)
        .map(|l| SnapshotGroup {
            group_id: String::new(),
            hint: crate::save_archive::GroupHint {
                anchor: l.anchor,
                path: l.path.clone(),
                kind: l.kind,
            },
            files: Vec::new(),
        })
        .collect();
    let untracked: Vec<TrackedLocation> = destinations
        .iter()
        .filter(|(_, _, host, anchor, rel)| {
            (!tracked.iter().any(|g| group_covers(g, *anchor, rel))
                || is_ignored_in(&occupant_meta.profile.ignored, *anchor, rel))
                && fs::symlink_metadata(host)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        })
        .map(|(_, _, _, anchor, rel)| TrackedLocation {
            anchor: *anchor,
            path: rel.clone(),
            kind: LocationKind::File,
            source: TrackSource::Manual,
            enabled: true,
            observed_files: vec![rel.clone()],
            last_seen_at: 0,
            write_count: 0,
            shared_split: false,
        })
        .collect();

    // Step 1 (Backup-Before-Mutate).
    let rollback_rev = capture_live_snapshot(
        occupant_meta,
        roots,
        reg_io,
        opts.backup_kind,
        None,
        false,
        &backup_reg_keys,
        &untracked,
    )?;

    // Switching away: ensure the outgoing occupant's head reflects its live state so
    // its latest progress comes back when the player switches back, without minting
    // duplicate ActiveHead revisions when the content is already unchanged (or when
    // materializing the target set onto its own disjoint paths).
    if opts.backup_kind == RevisionKind::PreSwitch && occupant_meta.set_id != target_meta.set_id {
        let rollback_targets =
            snapshot_exact_targets(&rollback_rev.groups, &rollback_rev.registry_groups);
        let head_unchanged = occupant_meta
            .head_rev
            .as_deref()
            .and_then(|id| load_revision(roots.data_dir, &occupant_meta.set_id, id))
            .is_some_and(|head| {
                head.content_digest == rollback_rev.content_digest
                    && snapshot_exact_targets(&head.groups, &head.registry_groups)
                        == rollback_targets
            });
        if !head_unchanged {
            let next_head_id = if rollback_rev.kind == RevisionKind::ActiveHead {
                rollback_rev.rev_id.clone()
            } else {
                let head = SaveRevision {
                    rev_id: new_random_id("rev"),
                    parent_rev: occupant_meta.head_rev.clone(),
                    kind: RevisionKind::ActiveHead,
                    pinned: false,
                    label: None,
                    ..rollback_rev.clone()
                };
                save_revision(roots.data_dir, &head)
                    .map_err(|e| format!("persist snapshot: {e}"))?;
                head.rev_id
            };
            occupant_meta.head_rev = Some(next_head_id);
            occupant_meta.updated_at = library::now();
            save_set_meta(roots.data_dir, occupant_meta)
                .map_err(|e| format!("save set meta: {e}"))?;
        }
    }

    // Empty-overwrite guardrail: refuse wiping non-empty local saves (files or
    // registry trees) with an empty snapshot unless explicitly allowed by the
    // caller.
    if opts.remove_scope == RemoveScope::All
        && (revision_file_count(&rollback_rev) > 0 || !rollback_rev.registry_groups.is_empty())
        && revision_file_count(target_rev) == 0
        && target_rev.registry_groups.is_empty()
        && opts.extra_reg_imports.is_empty()
        && !opts.allow_empty_overwrite
    {
        return Err(
            "refusing to replace non-empty local saves with an empty snapshot without confirmation"
                .into(),
        );
    }

    // Validate the cleanup BEFORE mutating disk or creating the pending TX.
    let keep_paths: BTreeSet<PathBuf> = destinations.iter().map(|d| d.2.clone()).collect();
    let removals = plan_removals(
        &rollback_rev,
        target_rev,
        opts.remove_scope,
        opts.removed,
        roots,
        &keep_paths,
    )?;

    // Step 2 (Stage & Verify): unpack all target blobs from CAS and verify SHA-256.
    let tx_id = new_random_id("tx");
    let stage_dir = staging_root(roots.data_dir).join(&tx_id);
    fs::create_dir_all(&stage_dir).map_err(|e| format!("create staging dir: {e}"))?;
    let cas = CasStore::new(roots.data_dir);
    let staged = stage_target(
        &cas,
        target_rev,
        &destinations,
        &stage_dir,
        opts.extra_reg_imports,
    );
    let staged_ops = match staged {
        Ok(ops) => ops,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(e);
        }
    };

    // Step 3 (Persist TX Intent): crash-recovery point of no return.
    let tx = PendingTransaction {
        tx_id,
        game_id: game_id.to_owned(),
        op: opts.op.to_owned(),
        rollback_set_id: occupant_meta.set_id.clone(),
        rollback_rev_id: rollback_rev.rev_id.clone(),
        target_set_id: target_meta.set_id.clone(),
        target_rev_id: target_rev.rev_id.clone(),
        extra_reg_roots,
        managed_reg_roots: managed_reg_roots.clone(),
        remove_scope: opts.remove_scope,
        removed: opts.removed.to_vec(),
        staging_dir: stage_dir.clone(),
        created_at: library::now(),
    };
    #[cfg(windows)]
    if let Err(error) = native::require_idle(roots) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(error);
    }
    if let Err(e) = save_pending_tx(roots.data_dir, tx, opts.selection.cloned()) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(format!("persist save transaction journal: {e}"));
    }

    #[cfg(windows)]
    if let Some(grant) = permissions {
        grant.commit();
    }

    // Step 4 (Swap Files & Registry).
    apply_removals(&removals)?;
    for (staged, dest, rel) in &staged_ops {
        install_staged_file(staged, dest).map_err(|e| format!("install {rel}: {e}"))?;
    }
    let mut reg_entries_written = 0usize;
    if !managed_reg_roots.is_empty() {
        reg_entries_written += reg_io.restore_trees(&managed_reg_roots, &target_reg_trees)?;
    }
    // Filtered external `.reg` files apply INSIDE the transaction so a
    // rollback restores any modified vendor keys on failure or crash.
    reg_entries_written += import_staged_regs(&stage_dir, reg_io)?;

    // Step 5 (Commit): update ledger and active metadata BEFORE clearing the
    // crash-recovery journal so a crash mid-commit still prompts recovery.
    if opts.remove_scope == RemoveScope::All {
        if occupant_meta.set_id != target_meta.set_id {
            purge_ledger(roots.data_dir, |e| {
                e.game_id == game_id && e.set_id == occupant_meta.set_id
            });
        }
        record_set_slots_in_ledger(roots.data_dir, target_meta, roots);
    }
    commit_meta()?;
    clear_pending_tx(roots.data_dir, game_id)?;
    let _ = fs::remove_dir_all(&stage_dir);
    prune_game_revisions_keeping(
        roots.data_dir,
        game_id,
        Some((target_meta.set_id.as_str(), target_rev.rev_id.as_str())),
    );

    Ok((rollback_rev, reg_entries_written))
}

/// Unpacks every target blob into `stage_dir` (verifying SHA-256 on read) and
/// stages the filtered external `.reg` files, returning `(staged, dest, rel)`.
fn stage_target(
    cas: &CasStore<'_>,
    target_rev: &SaveRevision,
    destinations: &[(usize, usize, PathBuf, Anchor, String)],
    stage_dir: &Path,
    extra_reg_imports: &[TxRegImport],
) -> Result<Vec<(PathBuf, PathBuf, String)>, String> {
    let mut ops = Vec::with_capacity(destinations.len());
    for (g_idx, f_idx, dest_host, _, dest_rel) in destinations {
        let file = &target_rev.groups[*g_idx].files[*f_idx];
        let plain = cas.get_blob(&file.sha256)?;
        let staged_file = stage_dir.join(format!("g{g_idx}_f{f_idx}.bin"));
        write_atomic_fsync(&staged_file, &plain).map_err(|e| format!("stage {dest_rel}: {e}"))?;
        ops.push((staged_file, dest_host.clone(), dest_rel.clone()));
    }
    for (idx, item) in extra_reg_imports.iter().enumerate() {
        write_atomic_fsync(&staged_reg_path(stage_dir, idx), &item.safe_reg_bytes)
            .map_err(|e| format!("stage filtered reg: {e}"))?;
    }
    Ok(ops)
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

/// Finds another save set *of the same game* occupying a physical host path or
/// registry slot required by `target_meta`.
///
/// Slots held by other games are never swapped: a path two games share holds
/// data both of them use, so switching one game's save set must not evict the
/// other's files (cross-game sharing is arbitrated in HOST-SAVE-6 instead).
fn find_conflicting_occupant_set_id(
    data_dir: &Path,
    target_meta: &SaveSetMeta,
    roots: &HostRoots<'_>,
    current_active: Option<&SaveSetMeta>,
) -> Option<String> {
    let ledger = load_physical_slots(data_dir);
    let same_game = |entry: &PhysicalSlotEntry| {
        entry.game_id == target_meta.game_id && entry.set_id != target_meta.set_id
    };
    for loc in target_meta.profile.locations.iter().filter(|l| l.enabled) {
        let Some(target_key) = host_slot_key(loc.anchor, &loc.path, roots) else {
            continue;
        };
        let target_host = target_key.strip_prefix("host:").unwrap_or(&target_key);
        for (slot_key, entry) in &ledger.file_slots {
            if same_game(entry)
                && let Some(slot_host) = slot_key.strip_prefix("host:")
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
            if same_game(entry)
                && let Some(slot_reg) = slot_key.strip_prefix("reg:")
                && reg_paths_overlap(slot_reg, &reg.path)
            {
                return Some(entry.set_id.clone());
            }
        }
    }
    if let Some(cur) = current_active
        && cur.set_id != target_meta.set_id
        && sets_overlap_physically(cur, roots, target_meta, roots)
    {
        return Some(cur.set_id.clone());
    }
    None
}

/// Drops every ledger slot whose entry matches `stale`.
fn purge_ledger(data_dir: &Path, stale: impl Fn(&PhysicalSlotEntry) -> bool) {
    let mut ledger = load_physical_slots(data_dir);
    let before = ledger.file_slots.len() + ledger.reg_slots.len();
    ledger.file_slots.retain(|_, e| !stale(e));
    ledger.reg_slots.retain(|_, e| !stale(e));
    if ledger.file_slots.len() + ledger.reg_slots.len() != before {
        let _ = save_physical_slots(data_dir, &ledger);
    }
}

/// Returns `true` when `physical-slots.json` already records `meta.set_id` at
/// `meta.head_rev` for every enabled file and registry location of `meta`.
fn is_set_materialized_in_ledger(
    data_dir: &Path,
    meta: &SaveSetMeta,
    roots: &HostRoots<'_>,
) -> bool {
    let Some(head_rev) = meta.head_rev.as_deref() else {
        return true;
    };
    let ledger = load_physical_slots(data_dir);
    let mut checked_any = false;
    for loc in meta.profile.locations.iter().filter(|l| l.enabled) {
        let Some(key) = host_slot_key(loc.anchor, &loc.path, roots) else {
            continue;
        };
        checked_any = true;
        let matches = ledger
            .file_slots
            .get(&key)
            .is_some_and(|e| e.set_id == meta.set_id && e.rev_id.as_deref() == Some(head_rev));
        if !matches {
            return false;
        }
    }
    for reg in meta
        .profile
        .registry_keys
        .iter()
        .filter(|r| r.enabled && !r.shared_conflict)
    {
        checked_any = true;
        let key = slot_reg_key(&reg.path);
        let matches = ledger
            .reg_slots
            .get(&key)
            .is_some_and(|e| e.set_id == meta.set_id && e.rev_id.as_deref() == Some(head_rev));
        if !matches {
            return false;
        }
    }
    checked_any
}

fn has_tracked_targets(profile: &SaveProfile) -> bool {
    profile.locations.iter().any(|l| l.enabled)
        || profile
            .registry_keys
            .iter()
            .any(|r| r.enabled && !r.shared_conflict)
}

/// Switches a game's active save set to `target_set_id`, performing a
/// crash-safe transactional slot swap whenever physical slots overlap, when
/// `target_set_id` is a brand-new uninitialized set without its own tracked
/// paths while the active set holds tracked saves, OR when `target_set_id` has
/// an unmaterialized snapshot (e.g. an inactive import or inactive sync pull
/// with disjoint paths).
///
/// Empty targets require explicit confirmation. On Windows an untouched set
/// can have an internal empty head after a one-shot switch. Automatic swaps
/// and reverts always pass false and can never clear non-empty progress.
pub fn switch_active_set_core(
    game_id: &str,
    target_set_id: &str,
    revert_after_run: bool,
    allow_empty_target: bool,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<bool, String> {
    #[cfg(windows)]
    native::require_idle(roots)?;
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
    let target_head = target_meta
        .head_rev
        .as_deref()
        .and_then(|id| load_revision(roots.data_dir, target_set_id, id));
    #[cfg(windows)]
    if windows::native(roots.drive_c)
        && let Some(id) = &target_meta.head_rev
        && target_head.as_ref().is_none_or(|rev| {
            rev.rev_id != *id
                || rev.set_id != target_set_id
                || rev.content_digest != compute_content_digest(&rev.groups, &rev.registry_groups)
        })
    {
        return Err("Cannot switch to a missing or damaged save revision".into());
    }
    let current_meta = load_set_meta(roots.data_dir, &index.active_set_id);

    let mut occupant = find_conflicting_occupant_set_id(
        roots.data_dir,
        &target_meta,
        roots,
        current_meta.as_ref(),
    )
    .and_then(|id| load_set_meta(roots.data_dir, &id));

    // A brand-new uninitialized save set with no tracked paths of its own (e.g.
    // created before the active set was played, or without cloning locations)
    // still starts fresh on the current game: evict the active occupant and
    // inherit its tracked profile instead of leaving live saves behind on disk.
    let mut inherit_profile_from_occupant = false;
    if occupant.is_none()
        && target_meta.head_rev.is_none()
        && target_meta.profile.locations.is_empty()
        && target_meta.profile.registry_keys.is_empty()
        && let Some(cur) = current_meta.as_ref()
        && cur.set_id != target_set_id
        && has_tracked_targets(&cur.profile)
    {
        occupant = Some(cur.clone());
        inherit_profile_from_occupant = true;
    }

    // The outgoing set keeps its latest progress even when its files stay put.
    if let Some(mut cur) = current_meta
        && cur.set_id != target_set_id
        && occupant.as_ref().is_none_or(|o| o.set_id != cur.set_id)
        && has_tracked_targets(&cur.profile)
    {
        capture_live_snapshot(
            &mut cur,
            roots,
            reg_io,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
            &[],
        )?;
    }

    let selection = SelectionChange::new(&index, target_set_id, revert_after_run);
    index.active_set_id = target_set_id.to_owned();
    index.temporary_revert_to = selection.next_return.clone();
    let mut committed_target = target_meta.clone();
    let cleared_suppressed = !revert_after_run && committed_target.suppressed_push_rev.is_some();
    if cleared_suppressed {
        committed_target.suppressed_push_rev = None;
    }
    if inherit_profile_from_occupant && let Some(occ) = occupant.as_ref() {
        committed_target.profile = occ.profile.clone();
        committed_target.updated_at = library::now();
    }
    let mut commit_index = || -> Result<(), String> {
        if inherit_profile_from_occupant || cleared_suppressed {
            save_set_meta(roots.data_dir, &committed_target).map_err(|e| e.to_string())?;
        }
        selection.commit(roots, game_id, &mut index)?;
        sync_legacy_profile_mirror(roots.data_dir, game_id, &committed_target.profile);
        Ok(())
    };

    let mut swapped = false;
    if let Some(mut occ_meta) = occupant {
        let empty_target = target_meta.head_rev.is_none();
        #[cfg(windows)]
        let empty_target = empty_target
            || (windows::native(roots.drive_c)
                && target_head.as_ref().is_some_and(native::empty_head));
        let target_rev = match target_head {
            Some(rev) => rev,
            None => {
                let empty = empty_revision(target_set_id);
                if allow_empty_target && target_meta.head_rev.is_none() {
                    // Persist the synthetic empty revision so Retry of an
                    // interrupted switch can always reload `tx.target_rev_id`.
                    save_revision(roots.data_dir, &empty)
                        .map_err(|e| format!("persist empty target snapshot: {e}"))?;
                }
                empty
            }
        };
        apply_revision_transactional(
            game_id,
            &mut occ_meta,
            &committed_target,
            &target_rev,
            roots,
            reg_io,
            &TxOptions {
                op: "switch",
                selection: Some(&selection),
                backup_kind: RevisionKind::PreSwitch,
                allow_empty_overwrite: allow_empty_target && empty_target,
                remove_scope: RemoveScope::All,
                removed: &[],
                extra_reg_imports: &[],
            },
            commit_index,
        )?;
        swapped = true;
    } else if let Some(target_rev) = target_head.filter(|rev| {
        (revision_file_count(rev) > 0 || !rev.registry_groups.is_empty())
            && !is_set_materialized_in_ledger(roots.data_dir, &target_meta, roots)
    }) {
        // Target set holds a non-empty snapshot (e.g. inactive import or sync pull)
        // on disjoint paths not yet materialized onto disk: install it atomically.
        let mut self_occ = target_meta.clone();
        apply_revision_transactional(
            game_id,
            &mut self_occ,
            &committed_target,
            &target_rev,
            roots,
            reg_io,
            &TxOptions {
                op: "switch",
                selection: Some(&selection),
                backup_kind: RevisionKind::PreSwitch,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::All,
                removed: &[],
                extra_reg_imports: &[],
            },
            commit_index,
        )?;
        swapped = true;
    } else {
        record_set_slots_in_ledger(roots.data_dir, &committed_target, roots);
        commit_index()?;
    }

    Ok(swapped)
}

fn empty_revision(set_id: &str) -> SaveRevision {
    SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev_empty"),
        parent_rev: None,
        extra_parents: Vec::new(),
        set_id: set_id.to_owned(),
        kind: RevisionKind::ActiveHead,
        pinned: false,
        label: None,
        origin_device_id: None,
        origin_device_name: None,
        created_at: library::now(),
        groups: Vec::new(),
        registry_groups: Vec::new(),
        total_bytes: 0,
        content_digest: compute_content_digest(&[], &[]),
    }
}

/// Recovers an interrupted per-game `pending-save-tx.json` by either rolling
/// back to the pre-operation backup snapshot or retrying the target snapshot
/// with the same file scope, registry subtrees and external `.reg` files the
/// interrupted transaction used.
pub fn recover_pending_tx_core(
    game_id: &str,
    action: RecoveryAction,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
) -> Result<(), String> {
    let Journal { tx, selection } = load_journal(roots.data_dir, game_id)
        .transpose()?
        .ok_or_else(|| format!("no interrupted save transaction for {game_id}"))?;
    let rollback_rev = load_revision(roots.data_dir, &tx.rollback_set_id, &tx.rollback_rev_id)
        .ok_or_else(|| format!("recovery snapshot missing: {}", tx.rollback_rev_id))?;
    let target_rev = load_revision(roots.data_dir, &tx.target_set_id, &tx.target_rev_id);
    let (apply_set_id, apply_rev) = match action {
        RecoveryAction::Rollback => (&tx.rollback_set_id, rollback_rev.clone()),
        RecoveryAction::Retry => (
            &tx.target_set_id,
            target_rev
                .clone()
                .ok_or_else(|| format!("recovery snapshot missing: {}", tx.target_rev_id))?,
        ),
    };
    let mut apply_meta = load_set_meta(roots.data_dir, apply_set_id)
        .filter(|m| m.game_id == game_id)
        .ok_or_else(|| format!("recovery save set missing: {apply_set_id}"))?;
    let mut idx = ensure_game_sets(roots.data_dir, game_id, None).map_err(|e| e.to_string())?;
    let whole_set = action == RecoveryAction::Rollback || tx.remove_scope == RemoveScope::All;
    // Legacy journals did not distinguish the active set from the owner
    // of the displaced files. Preserve their original recovery choice.
    let change = if whole_set && (selection.is_some() || idx.active_set_id != *apply_set_id) {
        let (active, return_to) = match (&selection, action) {
            (Some(change), RecoveryAction::Rollback) => {
                (&change.previous_active, change.previous_return.clone())
            }
            (Some(change), RecoveryAction::Retry) => (apply_set_id, change.next_return.clone()),
            (None, _) => (apply_set_id, None),
        };
        if !idx.set_ids.contains(active)
            || return_to
                .as_ref()
                .is_some_and(|id| id == active || !idx.set_ids.contains(id))
        {
            return Err("Recovery save set missing".into());
        }
        let active = active.clone();
        let change = selection.unwrap_or_else(|| SelectionChange::new(&idx, &active, false));
        idx.active_set_id = active;
        idx.temporary_revert_to = return_to;
        Some(change)
    } else {
        None
    };

    #[cfg(windows)]
    if windows::native(roots.drive_c) {
        native::require_idle(roots)?;
        windows::authorize_revision(roots, game_id, &rollback_rev, &[])?;
        if let Some(revision) = &target_rev {
            windows::authorize_revision(roots, game_id, revision, &[])?;
        }
        windows::authorize_removals(roots, game_id, &tx.removed)?;
        check_disk_space(roots.data_dir, apply_rev.total_bytes)?;
        native::preflight(roots, &apply_rev)?;
    }
    let mut destinations = Vec::new();
    for (g_idx, group) in apply_rev.groups.iter().enumerate() {
        for (f_idx, file) in group.files.iter().enumerate() {
            let dest_rel = group_file_rel(group, file);
            let dest_host = resolve_host_path(
                group.hint.anchor,
                &dest_rel,
                roots.game_folder,
                roots.drive_c,
                roots.program_files,
            )
            .ok_or_else(|| format!("unsafe recovery path {:?}/{dest_rel}", group.hint.anchor))?;
            destinations.push((g_idx, f_idx, dest_host, group.hint.anchor, dest_rel));
        }
    }
    let keep_paths: BTreeSet<PathBuf> = destinations.iter().map(|d| d.2.clone()).collect();

    // Rolling back removes whatever the target installed; retrying removes
    // the same backup files the interrupted transaction did.
    let removals = match action {
        RecoveryAction::Rollback => match &target_rev {
            Some(target) => {
                let all = RemoveScope::All;
                plan_removals(target, &apply_rev, all, &[], roots, &keep_paths)?
            }
            None => Vec::new(),
        },
        RecoveryAction::Retry => plan_removals(
            &rollback_rev,
            &apply_rev,
            tx.remove_scope,
            &tx.removed,
            roots,
            &keep_paths,
        )?,
    };

    // Staged `.reg` files of the interrupted transaction stay for a retry.
    let staging = staging_root(roots.data_dir).join(&tx.tx_id);
    fs::create_dir_all(&staging).map_err(|e| format!("recreate staging dir: {e}"))?;
    let cas = CasStore::new(roots.data_dir);
    let staged_ops = stage_target(&cas, &apply_rev, &destinations, &staging, &[])?;

    #[cfg(windows)]
    native::require_idle(roots)?;
    apply_removals(&removals)?;
    for (staged, dest, rel) in &staged_ops {
        install_staged_file(staged, dest).map_err(|e| format!("recover {rel}: {e}"))?;
    }

    let apply_trees: BTreeMap<String, PortableRegTree> = apply_rev
        .registry_groups
        .iter()
        .filter(|g| is_safe_save_registry_key(&g.hint_key))
        .map(|g| (g.hint_key.clone(), g.tree.clone()))
        .collect();
    match action {
        RecoveryAction::Rollback => {
            // The backup captured every subtree the transaction could touch.
            let mut managed = tx.managed_reg_roots.clone();
            for key in &tx.extra_reg_roots {
                push_unique_key(&mut managed, key);
            }
            for key in apply_trees.keys() {
                push_unique_key(&mut managed, key);
            }
            if !managed.is_empty() {
                reg_io.restore_trees(&managed, &apply_trees)?;
            }
        }
        RecoveryAction::Retry => {
            if !tx.managed_reg_roots.is_empty() {
                reg_io.restore_trees(&tx.managed_reg_roots, &apply_trees)?;
            }
            import_staged_regs(&staging, reg_io)?;
        }
    }

    if action == RecoveryAction::Retry {
        let now = library::now();
        let mut meta_dirty = false;
        if tx.op == "restore" || tx.op.starts_with("sync") {
            apply_meta.head_rev = Some(apply_rev.rev_id.clone());
            meta_dirty = true;
        }
        if tx.op.starts_with("sync") || tx.op == "import" {
            ensure_groups_in_profile(&mut apply_meta.profile, &apply_rev.groups, now);
            ensure_registry_in_profile(
                &mut apply_meta.profile,
                apply_rev
                    .registry_groups
                    .iter()
                    .map(|g| g.hint_key.as_str())
                    .chain(tx.extra_reg_roots.iter().map(String::as_str)),
                now,
            );
            meta_dirty = true;
        }
        if meta_dirty {
            apply_meta.updated_at = now;
            save_set_meta(roots.data_dir, &apply_meta).map_err(|e| e.to_string())?;
        }
    }
    if whole_set {
        let evicted_set_id = match action {
            RecoveryAction::Rollback => &tx.target_set_id,
            RecoveryAction::Retry => &tx.rollback_set_id,
        };
        if evicted_set_id != apply_set_id {
            purge_ledger(roots.data_dir, |e| {
                e.game_id == tx.game_id && e.set_id == *evicted_set_id
            });
        }
        record_set_slots_in_ledger(roots.data_dir, &apply_meta, roots);
    }
    if let Some(change) = change {
        change.commit(roots, game_id, &mut idx)?;
    }
    if idx.active_set_id == *apply_set_id {
        sync_legacy_profile_mirror(roots.data_dir, game_id, &apply_meta.profile);
    }
    clear_pending_tx(roots.data_dir, game_id)?;
    let _ = fs::remove_dir_all(staging);
    Ok(())
}

// ---------------------------------------------------------------------------
// Launch fingerprint inspection & safe pre-launch slot swap
// ---------------------------------------------------------------------------

/// The save set a launch of `game` uses: an armed temporary set, the set bound
/// to this executable and codepage, or the active set.
fn launch_set_id(index: &GameSaveSets, launch_key: &str) -> Option<String> {
    if index.temporary_revert_to.is_some() {
        return Some(index.active_set_id.clone());
    }
    if let Some(bound) = index.by_launch_key.get(launch_key) {
        return Some(bound.clone());
    }
    index
        .by_launch_key
        .is_empty()
        .then(|| index.active_set_id.clone())
}

pub fn inspect_launch_save_set(
    data_dir: &Path,
    game: &LibraryGame,
    exe_path: &Path,
    roots: &HostRoots<'_>,
) -> Result<(LaunchSaveCheck, Option<LaunchFingerprint>), String> {
    if let Some(tx) = load_pending_tx(data_dir, &game.id).transpose()? {
        return Ok((LaunchSaveCheck::PendingTxBlocked { tx }, None));
    }
    let work_key = crate::metadata::Key::of(game).map(crate::metadata::Key::into_string);
    let index = ensure_game_sets(data_dir, &game.id, work_key).map_err(|e| e.to_string())?;
    let fp = compute_launch_fingerprint(exe_path, game.codepage)
        .map_err(|e| format!("fingerprint executable: {e}"))?;

    if let Some(set_id) = launch_set_id(&index, &fp.key())
        && let Some(meta) = load_set_meta(data_dir, &set_id)
    {
        #[cfg(windows)]
        if windows::native(roots.drive_c) && !native::compatible(&meta, &fp) {
            return Err("save_variant_mismatch".into());
        }
        let will_swap = meta.set_id != index.active_set_id && {
            let cur = load_set_meta(data_dir, &index.active_set_id);
            find_conflicting_occupant_set_id(data_dir, &meta, roots, cur.as_ref()).is_some()
        };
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
/// - The files on disk belong to the active set, so launching the active set
///   never rewrites them.
pub fn prepare_launch_save_set(
    game: &LibraryGame,
    exe_path: &Path,
    roots: &HostRoots<'_>,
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
                save_game_sets(roots.data_dir, &game.id, &index).map_err(|e| e.to_string())?;
                if let Some(mut meta) = load_set_meta(roots.data_dir, &set_id)
                    && meta.compat.is_none()
                {
                    meta.compat = Some(fp);
                    save_set_meta(roots.data_dir, &meta).map_err(|e| e.to_string())?;
                }
            }
            if index.active_set_id != set_id {
                let keep_revert = index.temporary_revert_to.is_some();
                switch_active_set_core(
                    &game.id,
                    &set_id,
                    keep_revert,
                    false, // Automatic pre-launch swaps MUST NEVER empty-overwrite!
                    roots,
                    reg_io,
                )?;
            } else if let Some(meta) = load_set_meta(roots.data_dir, &set_id) {
                // The disk holds the active set; claim its slots.
                record_set_slots_in_ledger(roots.data_dir, &meta, roots);
            }
            let updated =
                ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
            Ok((updated.active_set_id, updated.temporary_revert_to))
        }
        LaunchSaveCheck::NewLaunchVariant { current_set_id, .. } => {
            #[cfg(windows)]
            if windows::native(roots.drive_c)
                && let Some(fp) = fp_opt
                && let Some(meta) = load_set_meta(roots.data_dir, &current_set_id)
                && !native::compatible(&meta, &fp)
            {
                return Err("save_variant_mismatch".into());
            }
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
    let mut index =
        ensure_game_sets(data_dir, game_id, work_key.clone()).map_err(|e| e.to_string())?;
    let base_profile = clone_from_set_id
        .and_then(|id| load_set_meta(data_dir, id))
        .map(|m| m.profile)
        .unwrap_or_default();
    let meta = new_set_meta(game_id, work_key, name, base_profile, compat)?;
    save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
    index.set_ids.push(meta.set_id.clone());
    save_game_sets(data_dir, game_id, &index).map_err(|e| e.to_string())?;
    Ok(meta)
}

/// Build a set without making it selectable. Sync attaches a complete
/// revision before linking the set into the game's index.
pub(crate) fn new_set_meta(
    game_id: &str,
    work_key: Option<String>,
    name: String,
    base_profile: SaveProfile,
    compat: Option<LaunchFingerprint>,
) -> Result<SaveSetMeta, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("save set name cannot be empty".into());
    }
    let now = library::now();
    let meta = SaveSetMeta {
        version: STORE_VERSION,
        set_id: new_random_id("set"),
        game_id: game_id.to_owned(),
        work_key,
        sync_set_id: Some(new_random_id("sset")),
        name: trimmed.to_owned(),
        name_updated_at: now,
        compat,
        profile: base_profile,
        head_rev: None,
        suppressed_push_rev: None,
        created_at: now,
        updated_at: now,
    };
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
    let target_meta = load_set_meta(roots.data_dir, set_id)
        .ok_or_else(|| "target save set missing".to_owned())?;
    let target_rev = load_revision(roots.data_dir, set_id, rev_id)
        .ok_or_else(|| "backup snapshot not found".to_owned())?;

    let switching_set = set_id != index.active_set_id;
    let selection = switching_set.then(|| SelectionChange::new(&index, set_id, false));
    let backup_kind = if switching_set {
        RevisionKind::PreSwitch
    } else {
        RevisionKind::PreRestore
    };
    let now = library::now();
    // Create a forward causal ActiveHead revision reusing the restored content
    // so cross-device sync recognizes an intentional rollback as new progress
    // rather than an outdated head to overwrite.
    let restored_rev = if target_meta.head_rev.as_deref() == Some(target_rev.rev_id.as_str()) {
        target_rev.clone()
    } else {
        let mut extra_parents = Vec::new();
        if target_meta.head_rev.as_deref() != Some(target_rev.rev_id.as_str()) {
            extra_parents.push(target_rev.rev_id.clone());
        }
        let child = SaveRevision {
            version: STORE_VERSION,
            rev_id: new_random_id("rev"),
            parent_rev: target_meta.head_rev.clone(),
            extra_parents,
            set_id: set_id.to_owned(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: None,
            created_at: now,
            groups: target_rev.groups.clone(),
            registry_groups: target_rev.registry_groups.clone(),
            total_bytes: target_rev.total_bytes,
            content_digest: target_rev.content_digest.clone(),
        };
        save_revision(roots.data_dir, &child).map_err(|e| e.to_string())?;
        child
    };
    let mut next_target_meta = target_meta.clone();
    next_target_meta.head_rev = Some(restored_rev.rev_id.clone());
    next_target_meta.suppressed_push_rev = None;
    next_target_meta.updated_at = now;
    let (pre_backup, _) = apply_revision_transactional(
        game_id,
        &mut occupant,
        &next_target_meta,
        &restored_rev,
        roots,
        reg_io,
        &TxOptions {
            op: "restore",
            selection: selection.as_ref(),
            backup_kind,
            allow_empty_overwrite,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &[],
        },
        || {
            save_set_meta(roots.data_dir, &next_target_meta).map_err(|e| e.to_string())?;
            crate::save_sync::bump_local_head_seq(roots.data_dir);
            // Keep active_set_id and launch binding synchronized with what is now on disk!
            if let Some(change) = &selection {
                index.active_set_id = set_id.to_owned();
                index.temporary_revert_to = None;
                change.commit(roots, game_id, &mut index)?;
                sync_legacy_profile_mirror(roots.data_dir, game_id, &next_target_meta.profile);
            }
            Ok(())
        },
    )?;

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
    let work_key = crate::metadata::Key::of(game).map(crate::metadata::Key::into_string);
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
            work_key: crate::save_sync::resolve_work_key(
                game,
                &crate::save_sync::load_sync_state(roots.data_dir)?,
                &crate::save_sync::load_or_create_device_identity(roots.data_dir)
                    .map_err(|e| e.to_string())?
                    .device_id,
                Some(roots.game_folder),
            ),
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
    let loaded = load_import_source(&req.paths, roots.codepage)?;
    execute_loaded_import(game, req, roots, reg_io, loaded)
}

fn execute_loaded_import(
    game: &LibraryGame,
    req: &ExecuteImportRequest,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    loaded: crate::save_archive::LoadedImportSource,
) -> Result<ImportResult, String> {
    if load_pending_tx(roots.data_dir, &game.id).is_some() {
        return Err("cannot import while a previous save transaction needs recovery".into());
    }
    let work_key = crate::metadata::Key::of(game).map(crate::metadata::Key::into_string);
    let index =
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

    let creating = req.create_new_set_name.is_some();
    if !creating && base_set_id == index.active_set_id {
        // Overlay onto the live active set: "replace" clears only the imported
        // locations and "merge" clears nothing; registry keys change only where
        // the import carries them.
        let mut occupant = base_meta.clone();
        let import_rev = SaveRevision {
            version: STORE_VERSION,
            rev_id: new_random_id("rev"),
            parent_rev: occupant.head_rev.clone(),
            extra_parents: Vec::new(),
            set_id: occupant.set_id.clone(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: None,
            created_at: now,
            content_digest: compute_content_digest(&groups, &registry_groups),
            groups,
            registry_groups,
            total_bytes,
        };
        save_revision(roots.data_dir, &import_rev).map_err(|e| e.to_string())?;
        let mut committed_meta = occupant.clone();
        ensure_groups_in_profile(&mut committed_meta.profile, &import_rev.groups, now);
        ensure_registry_in_profile(
            &mut committed_meta.profile,
            import_rev
                .registry_groups
                .iter()
                .map(|g| g.hint_key.as_str())
                .chain(
                    tx_reg_imports
                        .iter()
                        .flat_map(|t| t.allowed_keys.iter().map(String::as_str)),
                ),
            now,
        );
        committed_meta.updated_at = now;
        let (backup_rev, registry_entries) = apply_revision_transactional(
            &game.id,
            &mut occupant,
            &base_meta,
            &import_rev,
            roots,
            reg_io,
            &TxOptions {
                op: "import",
                selection: None,
                backup_kind: RevisionKind::PreImport,
                allow_empty_overwrite: req.allow_empty_overwrite,
                remove_scope: match req.mode {
                    ImportMode::Replace => RemoveScope::Overlapping,
                    ImportMode::Merge => RemoveScope::Keep,
                },
                removed: &[],
                extra_reg_imports: &tx_reg_imports,
            },
            || {
                save_set_meta(roots.data_dir, &committed_meta).map_err(|e| e.to_string())?;
                sync_legacy_profile_mirror(roots.data_dir, &game.id, &committed_meta.profile);
                record_set_slots_in_ledger(roots.data_dir, &committed_meta, roots);
                Ok(())
            },
        )?;
        return Ok(ImportResult {
            set_id: committed_meta.set_id,
            rev_id: import_rev.rev_id,
            backup_rev_id: Some(backup_rev.rev_id),
            files_written,
            registry_entries,
            switched: false,
        });
    }

    if !tx_reg_imports.is_empty() && !req.switch_to_new_set {
        return Err(
            "registry files can only be imported into the active save set or while switching to the imported set"
                .into(),
        );
    }

    // Import into a new or inactive set: its head becomes the old head with
    // the import applied, so the set keeps the rest of its content.
    let (mut target_meta, previous_meta) = match &req.create_new_set_name {
        Some(name) => (
            create_save_set_core(
                roots.data_dir,
                &game.id,
                work_key,
                name.clone(),
                Some(base_set_id),
                base_meta.compat.clone(),
            )?,
            None,
        ),
        None => (base_meta.clone(), Some(base_meta.clone())),
    };
    let base_rev = target_meta
        .head_rev
        .as_deref()
        .and_then(|rev_id| load_revision(roots.data_dir, &target_meta.set_id, rev_id));
    let composed = compose_import_revision(
        &target_meta.set_id,
        base_rev.as_ref(),
        &groups,
        &registry_groups,
        req.mode,
        now,
    );
    save_revision(roots.data_dir, &composed).map_err(|e| e.to_string())?;
    ensure_groups_in_profile(&mut target_meta.profile, &groups, now);
    ensure_registry_in_profile(
        &mut target_meta.profile,
        registry_groups.iter().map(|g| g.hint_key.as_str()).chain(
            tx_reg_imports
                .iter()
                .flat_map(|t| t.allowed_keys.iter().map(String::as_str)),
        ),
        now,
    );
    target_meta.head_rev = Some(composed.rev_id.clone());
    target_meta.updated_at = now;
    save_set_meta(roots.data_dir, &target_meta).map_err(|e| e.to_string())?;

    if !req.switch_to_new_set {
        return Ok(ImportResult {
            set_id: target_meta.set_id,
            rev_id: composed.rev_id,
            backup_rev_id: None,
            files_written,
            registry_entries: 0,
            switched: false,
        });
    }

    let mut occupant = load_set_meta(roots.data_dir, &index.active_set_id)
        .ok_or_else(|| "active save set missing".to_owned())?;
    let selection = SelectionChange::new(&index, &target_meta.set_id, req.revert_after_run);
    let applied = apply_revision_transactional(
        &game.id,
        &mut occupant,
        &target_meta,
        &composed,
        roots,
        reg_io,
        &TxOptions {
            op: "import",
            selection: Some(&selection),
            backup_kind: RevisionKind::PreSwitch,
            allow_empty_overwrite: req.allow_empty_overwrite,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &tx_reg_imports,
        },
        || {
            let mut next_index =
                ensure_game_sets(roots.data_dir, &game.id, None).map_err(|e| e.to_string())?;
            next_index.active_set_id = target_meta.set_id.clone();
            next_index.temporary_revert_to = selection.next_return.clone();
            selection.commit(roots, &game.id, &mut next_index)?;
            sync_legacy_profile_mirror(roots.data_dir, &game.id, &target_meta.profile);
            Ok(())
        },
    );
    let (backup_rev, registry_entries) = match applied {
        Ok(done) => done,
        Err(e) => {
            // Nothing touched the disk unless a recovery transaction exists;
            // otherwise leave no half-imported set behind.
            if load_pending_tx(roots.data_dir, &game.id).is_none() {
                match &previous_meta {
                    Some(previous) => {
                        let _ = save_set_meta(roots.data_dir, previous);
                    }
                    None => {
                        let _ = remove_set_storage(roots.data_dir, &game.id, &target_meta.set_id);
                    }
                }
            }
            return Err(e);
        }
    };

    Ok(ImportResult {
        set_id: target_meta.set_id,
        rev_id: composed.rev_id,
        backup_rev_id: Some(backup_rev.rev_id),
        files_written,
        registry_entries,
        switched: true,
    })
}

/// The full content of a save set after importing `import_groups` and
/// `import_registry` over `parent`: "replace" drops the parent's files inside
/// the imported locations, "merge" drops only the files the import rewrites.
fn compose_import_revision(
    set_id: &str,
    parent: Option<&SaveRevision>,
    import_groups: &[SnapshotGroup],
    import_registry: &[SnapshotRegistryGroup],
    mode: ImportMode,
    now: u64,
) -> SaveRevision {
    let mut groups: Vec<SnapshotGroup> = Vec::new();
    let mut registry_groups: Vec<SnapshotRegistryGroup> = Vec::new();
    if let Some(base) = parent {
        for group in &base.groups {
            let files: Vec<SnapshotFile> = group
                .files
                .iter()
                .filter(|file| {
                    let rel = group_file_rel(group, file);
                    !import_groups.iter().any(|g| match mode {
                        ImportMode::Replace => group_covers(g, group.hint.anchor, &rel),
                        ImportMode::Merge => {
                            g.hint.anchor == group.hint.anchor
                                && g.files
                                    .iter()
                                    .any(|f| group_file_rel(g, f).eq_ignore_ascii_case(&rel))
                        }
                    })
                })
                .cloned()
                .collect();
            if !files.is_empty() {
                groups.push(SnapshotGroup {
                    files,
                    ..group.clone()
                });
            }
        }
        registry_groups.extend(
            base.registry_groups
                .iter()
                .filter(|g| {
                    !import_registry
                        .iter()
                        .any(|i| i.hint_key.eq_ignore_ascii_case(&g.hint_key))
                })
                .cloned(),
        );
    }
    groups.extend(import_groups.iter().cloned());
    registry_groups.extend(import_registry.iter().cloned());
    for (idx, group) in groups.iter_mut().enumerate() {
        group.group_id = if idx == 0 {
            "primary".to_owned()
        } else {
            format!("group-{idx}")
        };
    }
    for (idx, group) in registry_groups.iter_mut().enumerate() {
        group.group_id = if idx == 0 {
            "reg-primary".to_owned()
        } else {
            format!("reg-{idx}")
        };
    }
    let total_bytes = groups.iter().flat_map(|g| &g.files).map(|f| f.size).sum();
    SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev"),
        parent_rev: parent.map(|p| p.rev_id.clone()),
        extra_parents: Vec::new(),
        set_id: set_id.to_owned(),
        kind: RevisionKind::ActiveHead,
        pinned: false,
        label: None,
        origin_device_id: None,
        origin_device_name: None,
        created_at: now,
        content_digest: compute_content_digest(&groups, &registry_groups),
        groups,
        registry_groups,
        total_bytes,
    }
}

/// Removes a save set from its game's index, the slot ledger and the store.
pub(crate) fn remove_set_storage(data_dir: &Path, game_id: &str, set_id: &str) -> io::Result<()> {
    let mut index = ensure_game_sets(data_dir, game_id, None)?;
    index.set_ids.retain(|id| id != set_id);
    index.by_launch_key.retain(|_, v| v != set_id);
    if index.temporary_revert_to.as_deref() == Some(set_id) {
        index.temporary_revert_to = None;
    }
    // Unlink first. A failed index write must leave the referenced data intact.
    save_game_sets(data_dir, game_id, &index)?;
    purge_ledger(data_dir, |entry| entry.set_id == set_id);
    if let Ok(dir) = set_dir(data_dir, set_id) {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(())
}

/// Tracks every registry subtree an import wrote, so switching sets later
/// swaps it like the keys the runtime observed.
pub(crate) fn ensure_registry_in_profile<'a>(
    profile: &mut SaveProfile,
    keys: impl Iterator<Item = &'a str>,
    now: u64,
) {
    for key in keys {
        if is_safe_save_registry_key(key)
            && !profile
                .registry_keys
                .iter()
                .any(|k| k.path.eq_ignore_ascii_case(key))
        {
            profile.registry_keys.push(saves::TrackedRegistryKey {
                path: key.to_owned(),
                source: TrackSource::Manual,
                enabled: true,
                last_seen_at: now,
                shared_conflict: false,
            });
        }
    }
}

pub(crate) fn ensure_groups_in_profile(
    profile: &mut SaveProfile,
    groups: &[SnapshotGroup],
    now: u64,
) {
    for g in groups {
        if is_unsafe_import_target(g.hint.anchor, &g.hint.path) {
            continue;
        }
        let dir_prefix = format!("{}/", g.hint.path.to_ascii_lowercase());
        let mut absorbed_files: Vec<String> = Vec::new();
        if g.hint.kind == LocationKind::Directory {
            let has_split_child = profile.locations.iter().any(|l| {
                l.shared_split
                    && l.anchor == g.hint.anchor
                    && l.path.to_ascii_lowercase().starts_with(&dir_prefix)
            });
            if has_split_child {
                // Keep a cross-game split directory as per-file entries instead of
                // pushing a Manual Directory that would swallow sibling games and
                // duplicate snapshots.
                for f in &g.files {
                    let full = format!("{}/{}", g.hint.path, f.rel);
                    if is_unsafe_import_target(g.hint.anchor, &full) {
                        continue;
                    }
                    let exists = profile
                        .locations
                        .iter()
                        .any(|l| l.anchor == g.hint.anchor && l.path.eq_ignore_ascii_case(&full));
                    if !exists {
                        profile.locations.push(TrackedLocation {
                            anchor: g.hint.anchor,
                            path: full.clone(),
                            kind: LocationKind::File,
                            source: TrackSource::Auto,
                            enabled: true,
                            observed_files: vec![full],
                            last_seen_at: now,
                            write_count: 1,
                            shared_split: true,
                        });
                    }
                }
                continue;
            }
            profile.locations.retain(|l| {
                let absorb = l.source == TrackSource::Auto
                    && !l.shared_split
                    && l.anchor == g.hint.anchor
                    && l.path.to_ascii_lowercase().starts_with(&dir_prefix);
                if absorb {
                    absorbed_files.extend(l.observed_files.iter().cloned());
                    if l.kind == LocationKind::File {
                        absorbed_files.push(l.path.clone());
                    }
                    false
                } else {
                    true
                }
            });
            profile.candidates.retain(|c| {
                !(c.anchor == g.hint.anchor
                    && (c.path.eq_ignore_ascii_case(&g.hint.path)
                        || c.path.to_ascii_lowercase().starts_with(&dir_prefix)))
            });
        }
        if let Some(existing) = profile.locations.iter_mut().find(|l| {
            l.anchor == g.hint.anchor
                && (l.path.eq_ignore_ascii_case(&g.hint.path)
                    || (l.kind == LocationKind::Directory
                        && g.hint
                            .path
                            .to_ascii_lowercase()
                            .starts_with(&format!("{}/", l.path.to_ascii_lowercase()))))
        }) {
            if !absorbed_files.is_empty() {
                let mut seen: BTreeSet<String> = existing
                    .observed_files
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect();
                for f in absorbed_files {
                    if seen.insert(f.to_ascii_lowercase()) {
                        existing.observed_files.push(f);
                    }
                }
                existing
                    .observed_files
                    .sort_by_key(|a| a.to_ascii_lowercase());
            }
        } else {
            let mut observed: Vec<String> = g
                .files
                .iter()
                .map(|f| match g.hint.kind {
                    LocationKind::Directory => format!("{}/{}", g.hint.path, f.rel),
                    LocationKind::File => g.hint.path.clone(),
                })
                .collect();
            if !absorbed_files.is_empty() {
                let mut seen: BTreeSet<String> =
                    observed.iter().map(|s| s.to_ascii_lowercase()).collect();
                for f in absorbed_files {
                    if seen.insert(f.to_ascii_lowercase()) {
                        observed.push(f);
                    }
                }
                observed.sort_by_key(|a| a.to_ascii_lowercase());
            }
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

/// The save sets of `game_id`: its index, or for a game whose index is gone,
/// every stored set that names it.
fn game_set_ids(data_dir: &Path, game_id: &str) -> Vec<String> {
    if let Some(index) = game_sets_path(data_dir, game_id)
        .ok()
        .and_then(|p| fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<GameSaveSets>(&b).ok())
    {
        return index.set_ids;
    }
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
        for entry in entries.flatten() {
            if let Some(id) = entry.file_name().to_str()
                && load_set_meta(data_dir, id).is_some_and(|m| m.game_id == game_id)
            {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

/// Prunes old revisions of one game while ALWAYS keeping:
/// - Every save set's `head_rev`
/// - Every `Manual` or `pinned` revision
/// - Any revision referenced by the game's `pending-save-tx.json`
/// - At least the newest auto-backup
///
/// Superseded `ActiveHead` snapshots are internal and always dropped, so they
/// never take the places of the auto-backups players see. Returns the number
/// of revisions removed.
fn prune_game_revisions(data_dir: &Path, game_id: &str) -> usize {
    prune_game_revisions_keeping(data_dir, game_id, None)
}

fn prune_game_revisions_keeping(
    data_dir: &Path,
    game_id: &str,
    keep_target: Option<(&str, &str)>,
) -> usize {
    let set_ids = game_set_ids(data_dir, game_id);
    let mut protected: BTreeSet<(String, String)> = BTreeSet::new();
    if let Some((set_id, rev_id)) = keep_target {
        protected.insert((set_id.to_owned(), rev_id.to_owned()));
    }
    if let Some(tx) = load_pending_tx(data_dir, game_id) {
        let Ok(tx) = tx else {
            // We cannot identify this game's recovery snapshots.
            return 0;
        };
        protected.extend(
            tx.dependencies()
                .map(|(set, rev)| (set.to_owned(), rev.to_owned())),
        );
    }
    for set_id in &set_ids {
        if let Some(head) = load_set_meta(data_dir, set_id).and_then(|m| m.head_rev) {
            protected.insert((set_id.clone(), head));
        }
    }

    let mut removed = 0usize;
    let remove = |rev: &SaveRevision| {
        rev_path(data_dir, &rev.set_id, &rev.rev_id).is_ok_and(|path| fs::remove_file(path).is_ok())
    };
    let mut auto_backups: Vec<SaveRevision> = Vec::new();
    let mut covered_backups: BTreeSet<(String, String, SnapshotTargets)> = BTreeSet::new();
    for set_id in &set_ids {
        for rev in list_set_revisions(data_dir, set_id) {
            if rev.pinned
                || rev.kind == RevisionKind::Manual
                || protected.contains(&(rev.set_id.clone(), rev.rev_id.clone()))
            {
                if rev.kind != RevisionKind::ActiveHead {
                    let targets = snapshot_exact_targets(&rev.groups, &rev.registry_groups);
                    covered_backups.insert((
                        rev.set_id.clone(),
                        rev.content_digest.clone(),
                        targets,
                    ));
                }
                continue;
            }
            if rev.kind == RevisionKind::ActiveHead {
                if remove(&rev) {
                    removed += 1;
                }
            } else {
                auto_backups.push(rev);
            }
        }
    }
    auto_backups.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.rev_id.cmp(&a.rev_id))
    });

    let cas = CasStore::new(data_dir);
    let mut kept_auto = 0usize;
    let mut used_budget_bytes = 0u64;
    let mut seen_blobs = BTreeSet::new();
    for rev in auto_backups {
        let is_empty = revision_file_count(&rev) == 0 && rev.registry_groups.is_empty();
        let targets = snapshot_exact_targets(&rev.groups, &rev.registry_groups);
        let sig = (rev.set_id.clone(), rev.content_digest.clone(), targets);
        if is_empty || !covered_backups.insert(sig) {
            if remove(&rev) {
                removed += 1;
            }
            continue;
        }
        let mut incremental_bytes = 0u64;
        for g in &rev.groups {
            for f in &g.files {
                if seen_blobs.insert(f.sha256.clone()) {
                    incremental_bytes =
                        incremental_bytes.saturating_add(cas.blob_disk_size(&f.sha256));
                }
            }
        }
        let keep = kept_auto == 0
            || (kept_auto < MAX_AUTO_BACKUPS_PER_GAME
                && used_budget_bytes.saturating_add(incremental_bytes)
                    <= AUTO_BACKUP_SOFT_BUDGET_BYTES);
        if keep {
            kept_auto += 1;
            used_budget_bytes = used_budget_bytes.saturating_add(incremental_bytes);
        } else if remove(&rev) {
            removed += 1;
        }
    }
    removed
}

/// Prunes revisions of `only_game_id` (or of every game), then performs
/// Mark-and-Sweep GC over `save-store/blobs/` for blobs older than `grace`.
/// Caller MUST hold `saves::lock_profiles()`.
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
    let game_ids: BTreeSet<String> = match only_game_id {
        Some(id) => BTreeSet::from([id.to_owned()]),
        None => {
            let mut ids = BTreeSet::new();
            if let Ok(entries) = fs::read_dir(sets_root(data_dir)) {
                for entry in entries.flatten() {
                    if let Some(id) = entry.file_name().to_str()
                        && let Some(meta) = load_set_meta(data_dir, id)
                    {
                        ids.insert(meta.game_id);
                    }
                }
            }
            ids
        }
    };
    for game_id in &game_ids {
        report.removed_revisions += prune_game_revisions(data_dir, game_id);
    }

    // Mark phase: collect all reachable blob hashes across EVERY surviving revision,
    // including cached remote revisions and LAN inbox heads so offline-pending pulls
    // are never prematurely swept.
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
    crate::save_sync::drop_unnamed_revisions(data_dir, crate::save_sync::REVISION_CACHE_GRACE);
    crate::save_sync::collect_sync_reachable_blobs(data_dir, &mut reachable);
    crate::sync_lan::collect_inflight_blobs(&mut reachable);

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

pub(crate) fn lookup_game(app: &AppHandle, game_id: &str) -> Result<LibraryGame, String> {
    let game = lookup_entry(app, game_id)?;
    if game.folder.as_os_str().is_empty() {
        return Err("game is unlinked".into());
    }
    Ok(game)
}

pub(crate) fn lookup_entry(app: &AppHandle, game_id: &str) -> Result<LibraryGame, String> {
    let state = app.state::<Mutex<Library>>();
    let lib = state.lock().unwrap();
    lib.games
        .iter()
        .find(|g| g.id == game_id)
        .cloned()
        .ok_or_else(|| format!("game not found: {game_id}"))
}

#[cfg(windows)]
pub(crate) fn drive_c_for(_app: &AppHandle) -> PathBuf {
    // Native locations use known folders, never a Wine prefix.
    PathBuf::new()
}

#[cfg(not(windows))]
pub(crate) fn drive_c_for(app: &AppHandle) -> PathBuf {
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
pub(crate) fn with_registry_io<R>(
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

#[cfg(windows)]
pub(crate) fn with_registry_io<R>(
    _app: &AppHandle,
    data_dir: &Path,
    game: &LibraryGame,
    f: impl FnOnce(&dyn RegistryIo) -> R,
) -> R {
    f(&windows::NativeRegistry {
        data: data_dir,
        game: &game.id,
    })
}

#[cfg(not(any(windows, target_os = "macos", target_os = "android", target_os = "ios")))]
pub(crate) fn with_registry_io<R>(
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
        let work_key = crate::metadata::Key::of(&game).map(crate::metadata::Key::into_string);
        let index = ensure_game_sets(&data_dir, &game_id, work_key).map_err(|e| e.to_string())?;
        let mut sets = Vec::new();
        for set_id in &index.set_ids {
            if let Some(meta) = load_set_meta(&data_dir, set_id) {
                let revs = list_set_revisions(&data_dir, set_id);
                #[cfg(windows)]
                let head_rev = native::visible_head(&meta, &revs);
                #[cfg(not(windows))]
                let head_rev = meta.head_rev;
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
                    head_rev,
                    backup_count: revs
                        .iter()
                        .filter(|r| r.kind != RevisionKind::ActiveHead)
                        .count(),
                    created_at: meta.created_at,
                    updated_at: meta.updated_at,
                });
            }
        }
        let pending_tx = load_pending_tx(&data_dir, &game_id).transpose()?;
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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSetName {
    pub set_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSaveSetsBrief {
    /// Empty when the game has no save sets yet.
    pub active_set_id: String,
    pub sets: Vec<SaveSetName>,
    pub has_pending_tx: bool,
    pub temporary_revert_to: Option<String>,
}

/// Reads a game's save-set names without creating or measuring anything.
pub fn save_sets_brief_core(data_dir: &Path, game_id: &str) -> GameSaveSetsBrief {
    let index = game_sets_path(data_dir, game_id)
        .ok()
        .and_then(|p| fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<GameSaveSets>(&b).ok());
    let has_pending_tx = load_pending_tx(data_dir, game_id).is_some();
    let Some(index) = index else {
        return GameSaveSetsBrief {
            active_set_id: String::new(),
            sets: Vec::new(),
            has_pending_tx,
            temporary_revert_to: None,
        };
    };
    let sets = index
        .set_ids
        .iter()
        .filter_map(|id| load_set_meta(data_dir, id))
        .map(|m| SaveSetName {
            set_id: m.set_id,
            name: m.name,
        })
        .collect();
    GameSaveSetsBrief {
        active_set_id: index.active_set_id,
        sets,
        has_pending_tx,
        temporary_revert_to: index.temporary_revert_to,
    }
}

#[tauri::command]
pub async fn save_sets_brief(app: AppHandle, game_id: String) -> Reply<GameSaveSetsBrief> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        save_sets_brief_core(&data_dir, &game_id)
    })
    .await
    .map_err(|e| e.to_string())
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
        let work_key = crate::metadata::Key::of(&game).map(crate::metadata::Key::into_string);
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

pub(crate) fn rename_save_set_core(
    data_dir: &Path,
    game_id: &str,
    set_id: &str,
    name: &str,
) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("save set name cannot be empty".into());
    }
    let index = ensure_game_sets(data_dir, game_id, None).map_err(|e| e.to_string())?;
    if !index.set_ids.iter().any(|id| id == set_id) {
        return Err("save set does not belong to this game".into());
    }
    let mut meta =
        load_set_meta(data_dir, set_id).ok_or_else(|| "save set not found".to_owned())?;
    let now = library::now();
    meta.name = trimmed.to_owned();
    meta.name_updated_at = now;
    meta.updated_at = now;
    save_set_meta(data_dir, &meta).map_err(|e| e.to_string())
}

pub(crate) fn delete_save_set_core(
    data_dir: &Path,
    game_id: &str,
    set_id: &str,
) -> Result<(), String> {
    if load_pending_tx(data_dir, game_id).is_some() {
        return Err("Recover the interrupted save operation before deleting a save set".into());
    }
    let index = ensure_game_sets(data_dir, game_id, None).map_err(|e| e.to_string())?;
    if index.temporary_revert_to.as_deref() == Some(set_id) {
        return Err("Cannot delete the return target of a temporary save set".into());
    }
    if index.active_set_id == set_id {
        return Err("cannot delete the active save set; switch to another set first".into());
    }
    if index.set_ids.len() <= 1 {
        return Err("cannot delete the last remaining save set".into());
    }
    if !index.set_ids.iter().any(|id| id == set_id) {
        return Err("save set does not belong to this game".into());
    }
    let locked = list_set_revisions(data_dir, set_id)
        .iter()
        .filter(|r| r.pinned)
        .count();
    if locked > 0 {
        return Err(format!(
            "this save set has {locked} locked backup(s); unlock them before deleting the set"
        ));
    }
    if let Some(meta) = load_set_meta(data_dir, set_id)
        && let (Some(work_key), Some(sync_set_id)) =
            (meta.work_key.as_deref(), meta.sync_set_id.as_deref())
    {
        let last = meta
            .head_rev
            .as_deref()
            .and_then(|id| load_revision(data_dir, set_id, id));
        crate::save_sync::record_set_tombstone(data_dir, work_key, sync_set_id, last.as_ref())?;
    }
    remove_set_storage(data_dir, game_id, set_id).map_err(|e| e.to_string())?;
    let _ = prune_and_gc(data_dir, Some(game_id), Duration::from_secs(GC_GRACE_SECS));
    Ok(())
}

#[tauri::command]
pub async fn save_set_rename(
    app: AppHandle,
    game_id: String,
    set_id: String,
    name: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        rename_save_set_core(&data_dir, &game_id, &set_id, &name)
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
        delete_save_set_core(&data_dir, &game_id, &set_id)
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
    allow_empty_target: bool,
) -> Reply<bool> {
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            switch_active_set_core(
                &game_id,
                &set_id,
                revert_after_run,
                allow_empty_target,
                &roots,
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
    #[cfg(windows)]
    let _activity = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = saves::lock_profiles();
        let mut index = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
        if !index.set_ids.iter().any(|id| id == &set_id) {
            return Err("save set does not belong to this game".into());
        }
        let exe_path = game.folder.join(&game.exe);
        #[cfg(windows)]
        native::require_idle(&build_roots(&data_dir, Path::new(""), &game))?;
        let fp = compute_launch_fingerprint(&exe_path, game.codepage)
            .map_err(|e| format!("fingerprint executable: {e}"))?;
        index.by_launch_key.insert(fp.key(), set_id.clone());
        save_game_sets(&data_dir, &game_id, &index).map_err(|e| e.to_string())?;
        if let Some(mut meta) = load_set_meta(&data_dir, &set_id) {
            meta.compat = Some(fp);
            meta.updated_at = library::now();
            let saved = save_set_meta(&data_dir, &meta);
            #[cfg(windows)]
            saved.map_err(|e| e.to_string())?;
            #[cfg(not(windows))]
            let _ = saved;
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
        let work_key = crate::metadata::Key::of(&game).map(crate::metadata::Key::into_string);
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
        delete_backup_core(&data_dir, &game_id, &set_id, &rev_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The profile lock covers both dependency checks and removal.
fn delete_backup_core(data_dir: &Path, game_id: &str, set_id: &str, rev_id: &str) -> Reply<()> {
    if let Some(tx) = load_pending_tx(data_dir, game_id).transpose()?
        && tx.dependencies().contains(&(set_id, rev_id))
    {
        return Err("Cannot delete a backup needed for recovery".into());
    }
    let index = ensure_game_sets(data_dir, game_id, None).map_err(|e| e.to_string())?;
    if !index.set_ids.iter().any(|id| id == set_id) {
        return Err("save set does not belong to this game".into());
    }
    let meta = load_set_meta(data_dir, set_id).ok_or("save set not found")?;
    if meta.head_rev.as_deref() == Some(rev_id) {
        return Err("cannot delete the latest head snapshot of a save set".into());
    }
    let rev = load_revision(data_dir, set_id, rev_id).ok_or("backup snapshot not found")?;
    if rev.pinned {
        return Err("unpin this backup before deleting it".into());
    }
    let path = rev_path(data_dir, set_id, rev_id).map_err(|e| e.to_string())?;
    fs::remove_file(path).map_err(|e| e.to_string())?;
    let _ = prune_and_gc(data_dir, Some(game_id), Duration::from_secs(GC_GRACE_SECS));
    Ok(())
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
    /// `"<game title>: <error>"` for each game that could not be exported.
    pub failed: Vec<String>,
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

pub(crate) fn sanitize_export_stem(raw: &str) -> String {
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

pub(crate) fn export_extension(raw: bool) -> &'static str {
    if raw { "zip" } else { "htsave.zip" }
}

fn export_filename(game: &LibraryGame, set_name: Option<&str>, raw_zip: bool) -> String {
    let ext = export_extension(raw_zip);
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
                && load_pending_tx(data_dir, &meta.game_id).is_none()
                && !has_temporary_revert(data_dir, &meta.game_id)
            {
                let _ = fs::remove_dir_all(entry.path());
                removed_ids.insert(meta.game_id);
            }
        }
    }
    purge_ledger(data_dir, |entry| removed_ids.contains(&entry.game_id));
    for gid in removed_ids {
        if let Ok(idx_path) = game_sets_path(data_dir, &gid) {
            let _ = fs::remove_file(idx_path);
        }
    }
    prune_and_gc(data_dir, None, Duration::from_secs(0))
}

pub(crate) fn rel_under_root(target: &Path, root: &Path) -> Option<String> {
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
    #[cfg(windows)]
    if windows::reparse(&meta) {
        return Err("Reparse points cannot be tracked as saves".to_owned());
    }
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
    #[cfg(windows)]
    if windows::native(drive_c) {
        return windows::picked(&canon, kind);
    }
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
        let data_dir = data_dir.clone();
        let set_id = set_id.clone();
        tauri::async_runtime::spawn_blocking(move || -> Reply<Option<String>> {
            let _guard = saves::lock_profiles();
            let idx = ensure_game_sets(&data_dir, &game_id, None).map_err(|e| e.to_string())?;
            let sid = set_id.as_deref().unwrap_or(&idx.active_set_id);
            Ok(load_set_meta(&data_dir, sid).map(|m| m.name))
        })
        .await
        .map_err(|e| e.to_string())??
    };
    let filename = export_filename(&game, set_name.as_deref(), raw_zip);

    let app_clone = app.clone();
    export_interactive(app, filename, move |dest_path| {
        let _guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            export_save_set_core(&game, set_id.as_deref(), dest_path, raw_zip, &roots, reg_io)
        })
    })
    .await
}

#[cfg(any(mobile, test))]
struct ExportStage(PathBuf);

#[cfg(any(mobile, test))]
impl ExportStage {
    fn create(cache: &Path) -> Reply<Self> {
        let root = cache.join("save-exports");
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let path = root.join(new_random_id("export"));
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
}

#[cfg(any(mobile, test))]
impl Drop for ExportStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) async fn export_interactive(
    app: AppHandle,
    filename: String,
    export: impl FnOnce(&Path) -> Reply<u64> + Send + 'static,
) -> Reply<Option<ExportOutcome>> {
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
        let bytes = tauri::async_runtime::spawn_blocking(move || export(&dest_path))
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
        let cache = app.path().app_cache_dir().map_err(|e| e.to_string())?;
        let name = filename.clone();
        let (_stage, tmp_path, bytes) = tauri::async_runtime::spawn_blocking(move || {
            let stage = ExportStage::create(&cache)?;
            let path = stage.0.join(name);
            let bytes = export(&path)?;
            Ok::<_, String>((stage, path, bytes))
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
            Ok(exported.map(|e| ExportOutcome {
                label: e.label,
                path: e.path,
                bytes,
            }))
        }
    }
}

#[derive(Default)]
pub(crate) struct BatchExport {
    pub(crate) count: usize,
    pub(crate) bytes: u64,
    pub(crate) failed: Vec<String>,
}

/// Exports the active save set of each game into `dest_dir`, never
/// overwriting an existing file; a game that fails is reported, not fatal.
fn export_games_into(
    app: &AppHandle,
    data_dir: &Path,
    drive_c: &Path,
    games: &[LibraryGame],
    dest_dir: &Path,
    raw_zip: bool,
) -> BatchExport {
    let _guard = saves::lock_profiles();
    let ext = export_extension(raw_zip);
    let mut out = BatchExport {
        count: 0,
        bytes: 0,
        failed: Vec::new(),
    };
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    for game in games {
        let mut name = export_filename(game, None, raw_zip);
        let mut suffix = 2usize;
        while !used_names.insert(name.to_ascii_lowercase()) || dest_dir.join(&name).exists() {
            name = format!("{}_{suffix}.{ext}", sanitize_export_stem(&game.title));
            suffix += 1;
        }
        let dest = dest_dir.join(&name);
        let roots = build_roots(data_dir, drive_c, game);
        match with_registry_io(app, data_dir, game, |reg_io| {
            export_save_set_core(game, None, &dest, raw_zip, &roots, reg_io)
        }) {
            Ok(size) => {
                out.count += 1;
                out.bytes = out.bytes.saturating_add(size);
            }
            Err(error) => out.failed.push(format!("{}: {error}", game.title)),
        }
    }
    out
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

    let app_clone = app.clone();
    export_batch_interactive(app, move |dest| {
        Ok(export_games_into(
            &app_clone, &data_dir, &drive_c, &games, dest, raw_zip,
        ))
    })
    .await
}

pub(crate) async fn export_batch_interactive(
    app: AppHandle,
    export: impl FnOnce(&Path) -> Reply<BatchExport> + Send + 'static,
) -> Reply<Option<BatchExportOutcome>> {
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
        let batch = tauri::async_runtime::spawn_blocking(move || export(&dest_dir))
            .await
            .map_err(|e| e.to_string())??;
        if batch.count == 0 {
            return Err(batch.failed.join("\n"));
        }
        let _ = crate::library::reveal_path(dest_for_reveal.clone());
        let label = dest_for_reveal
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("saves")
            .to_owned();
        Ok(Some(BatchExportOutcome {
            count: batch.count,
            bytes: batch.bytes,
            failed: batch.failed,
            label,
            path: Some(dest_for_reveal),
        }))
    }

    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let folder_name = format!("Hitode-Saves-{}", library::now());
        let cache = app.path().app_cache_dir().map_err(|e| e.to_string())?;
        let (stage, batch) = tauri::async_runtime::spawn_blocking(move || {
            let stage = ExportStage::create(&cache)?;
            let batch = export(&stage.0)?;
            Ok::<_, String>((stage, batch))
        })
        .await
        .map_err(|e| e.to_string())??;
        if batch.count == 0 {
            return Err(batch.failed.join("\n"));
        }
        let exported = app.storage().export_folder(&stage.0, &folder_name).await?;
        Ok(exported.map(|e| BatchExportOutcome {
            count: batch.count,
            bytes: batch.bytes,
            failed: batch.failed,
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
        let work_key = crate::metadata::Key::of(&game).map(crate::metadata::Key::into_string);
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
            Some(id) => Ok(load_pending_tx(&data_dir, &id)
                .transpose()?
                .into_iter()
                .collect()),
            None => list_all_pending_txs(&data_dir),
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
/// thread before booting a game session, returning the save set the session
/// records into (`None`: the active set) and the set to revert to afterwards.
///
/// Interrupted transactions block launch. On Windows a failed preflight also
/// blocks launch so an incompatible executable cannot write the live saves.
#[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) async fn prepare_for_launch(
    app: &AppHandle,
    game_id: &str,
    exe_path: PathBuf,
) -> Result<(Option<String>, Option<String>), String> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(app);
    let game = lookup_game(app, game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let guard = saves::lock_profiles();
        let roots = build_roots(&data_dir, &drive_c, &game);
        let prepared = with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            prepare_launch_save_set(&game, &exe_path, &roots, reg_io)
        });
        match prepared {
            Ok((set_id, revert_to)) => {
                drop(guard);
                #[cfg(not(windows))]
                crate::network::saves::before_start(&app_clone, &game.id)?;
                Ok((Some(set_id), revert_to))
            }
            // The frontend maps this code to its recovery screen.
            Err(error) if load_pending_tx(&data_dir, &game.id).is_some() => {
                eprintln!("save transaction pending for {}: {error}", game.id);
                Err("save_tx_pending".to_owned())
            }
            #[cfg(windows)]
            Err(error) => Err(error),
            #[cfg(not(windows))]
            Err(error) => {
                eprintln!("save set not prepared for {}: {error}", game.id);
                Ok((None, None))
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Automatically reverts a temporary one-shot save set (e.g. full-CG viewing)
/// back to the player's primary save set after the game exits.
#[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn revert_temporary_set_after_run(app: &AppHandle, game_id: &str, revert_to: &str) {
    let Ok(data_dir) = app.path().app_data_dir() else {
        #[cfg(windows)]
        native::revert_failed(app, game_id);
        return;
    };
    let drive_c = drive_c_for(app);
    let Ok(game) = lookup_game(app, game_id) else {
        #[cfg(windows)]
        native::revert_failed(app, game_id);
        return;
    };
    let _guard = saves::lock_profiles();
    let roots = build_roots(&data_dir, &drive_c, &game);
    let result = with_registry_io(app, &data_dir, &game, |reg_io| {
        switch_active_set_core(
            game_id, revert_to, false,
            false, // Never allow empty overwrite on automatic revert!
            &roots, reg_io,
        )
    });
    if let Err(error) = result {
        eprintln!("could not revert temporary save set for {game_id}: {error}");
        #[cfg(windows)]
        {
            drop(_guard);
            native::revert_failed(app, game_id);
        }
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

    // spec: HOST-SAVE-7
    #[test]
    fn export_errors_clean_only_their_own_stage() {
        let root = unique_dir("export-stage");
        let other = ExportStage::create(&root).unwrap();
        let fail = || -> Reply<()> {
            let stage = ExportStage::create(&root)?;
            fs::write(stage.0.join("save.htsave.zip"), b"partial").unwrap();
            Err("cancelled".into())
        };
        assert!(fail().is_err());
        assert!(other.0.is_dir());
        assert_eq!(fs::read_dir(root.join("save-exports")).unwrap().count(), 1);
        drop(other);
        fs::remove_dir_all(root).unwrap();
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
            vndb: Some(crate::metadata::Novel {
                id: "v17".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    pub(super) fn tracked_dir(anchor: Anchor, path: &str) -> TrackedLocation {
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
        let (launched_set, _) =
            prepare_launch_save_set(&game, &game_dir.join("game.exe"), &roots, &NoopRegistryIo)
                .unwrap();
        assert_eq!(launched_set, set_b);
        assert_eq!(
            fs::read(game_dir.join("savedata/global.sav")).unwrap(),
            b"SET_B_DATA"
        );

        // Switching back to SetA restores ACTIVE_PROGRESS intact!
        switch_active_set_core("g1", &set_a, false, false, &roots, &NoopRegistryIo).unwrap();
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
        let err = switch_active_set_core("g1", &empty_set_b, false, false, &roots, &NoopRegistryIo);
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
        let roots = build_roots(&data, &drive_c, &game);

        let (set_a, _) =
            prepare_launch_save_set(&game, &game_dir.join("game.exe"), &roots, &NoopRegistryIo)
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
        switch_active_set_core("g1", &set_b, false, true, &roots, &NoopRegistryIo).unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"SET_B").unwrap();

        // Next launch MUST keep SetB (NOT flip back to SetA!).
        let (launched, _) =
            prepare_launch_save_set(&game, &game_dir.join("game.exe"), &roots, &NoopRegistryIo)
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
        switch_active_set_core("g1", &set_cn, false, true, &roots_cn, &NoopRegistryIo).unwrap();
        // JP_SAVE is now swapped out cleanly; CN gets an isolated empty slot!
        assert!(!game_dir.join("savedata/slot.sav").exists());
        fs::write(game_dir.join("savedata/slot.sav"), b"CN_SAVE").unwrap();

        // Switching launch exe back to `game.exe` swaps files back to JP_SAVE!
        let (launched_jp, _) = prepare_launch_save_set(
            &game_jp,
            &game_dir.join("game.exe"),
            &roots_jp,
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
            managed_reg_roots: Vec::new(),
            remove_scope: RemoveScope::All,
            removed: Vec::new(),
            staging_dir: staging_root(&data).join("tx_a"),
            created_at: 1,
        };
        save_pending_tx(&data, fake_tx, None).unwrap();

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
            &[],
        )
        .unwrap();
        assert_eq!(snap.groups[0].files.len(), 1);
        assert_eq!(snap.groups[0].files[0].rel, "good.sav");

        // Drop a `.dll` inside `savedata`: clean-before-replace MUST fail BEFORE creating pending TX!
        fs::write(game_dir.join("savedata/helper.dll"), b"MZ").unwrap();
        let target_clone = meta.clone();
        let err = apply_revision_transactional(
            "g1",
            &mut meta,
            &target_clone,
            &snap,
            &roots,
            &NoopRegistryIo,
            &TxOptions {
                op: "restore",
                selection: None,
                backup_kind: RevisionKind::PreRestore,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::All,
                removed: &[],
                extra_reg_imports: &[],
            },
            || Ok(()),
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
        let swapped = switch_active_set_core("g1", &set_b, false, true, &roots, &reg).unwrap();
        assert!(swapped);
        assert!(!game_dir.join("savedata/slot01.sav").exists());
        assert!(!reg.trees.borrow().contains_key(r"HKCU\Software\Brand\Game"));

        // Player plays SetB and writes new save + registry.
        fs::write(game_dir.join("savedata/slot01.sav"), b"SET_B_PLAY").unwrap();
        reg.set(r"HKCU\Software\Brand\Game", "Chapter", b"B9");

        // Switch back to SetA (with allow_empty_target = false): SetA data + reg return!
        switch_active_set_core("g1", &set_a, false, false, &roots, &reg).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"SET_A_PLAY"
        );
        let reg_a = &reg.trees.borrow()[r"HKCU\Software\Brand\Game"][""][0]
            .decode_data()
            .unwrap();
        assert_eq!(reg_a, b"A1");

        // Switch back to SetB: SetB's unsaved manual edits were preserved too!
        switch_active_set_core("g1", &set_b, false, false, &roots, &reg).unwrap();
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
            switch_active_set_core("g1", &set_cn, false, false, &roots, &NoopRegistryIo).unwrap();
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
        let (active_id, revert_to) =
            prepare_launch_save_set(&game, &game_dir.join("game.exe"), &roots, &NoopRegistryIo)
                .unwrap();
        assert_eq!(active_id, result.set_id);
        assert_eq!(revert_to.as_deref(), Some(main_set.as_str()));

        switch_active_set_core(
            "g1",
            revert_to.as_deref().unwrap(),
            false,
            false,
            &roots,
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
        package_roundtrip(true);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn registry_only_package_accepts_empty_file_selections() {
        package_roundtrip(false);
    }

    fn package_roundtrip(include_files: bool) {
        let root = unique_dir(if include_files {
            "htsave-roundtrip"
        } else {
            "htsave-registry"
        });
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
            if include_files {
                p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            }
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

        crate::save_sync::set_work_key_override(&data, "g1", Some("manual:fixture")).unwrap();
        assert!(export_filename(&game, None, false).ends_with(".htsave.zip"));
        let pkg = root.join("backup.htsave");
        let bytes = export_save_set_core(&game, None, &pkg, false, &roots, &reg).unwrap();
        assert!(bytes > 0);

        let exported = load_import_source(std::slice::from_ref(&pkg), 932).unwrap();
        assert_eq!(
            exported.package.unwrap().work_key.as_deref(),
            Some("manual:fixture")
        );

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
                // The import sheet sends empty selections for a registry-only package.
                selected_files: (!include_files).then(Vec::new),
                selected_reg_files: (!include_files).then(Vec::new),
                allow_empty_overwrite: false,
            },
            &roots,
            &reg,
        )
        .unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            if include_files {
                b"ROUNDTRIP_SAVE".as_slice()
            } else {
                b"OVERWRITTEN"
            }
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

    fn tracked_key(path: &str) -> saves::TrackedRegistryKey {
        saves::TrackedRegistryKey {
            path: path.into(),
            source: TrackSource::Auto,
            enabled: true,
            last_seen_at: 1,
            shared_conflict: false,
        }
    }

    fn zip_file(path: &Path, entries: &[(&str, &[u8])]) {
        let entries: Vec<ZipWriteEntry> = entries
            .iter()
            .map(|(p, d)| ZipWriteEntry {
                path: (*p).into(),
                data: d.to_vec(),
            })
            .collect();
        fs::write(path, write_zip(&entries).unwrap()).unwrap();
    }

    fn import_request(
        path: PathBuf,
        mode: ImportMode,
        new_set: Option<&str>,
        switch: bool,
    ) -> ExecuteImportRequest {
        ExecuteImportRequest {
            paths: vec![path],
            target_set_id: None,
            create_new_set_name: new_set.map(str::to_owned),
            switch_to_new_set: switch,
            revert_after_run: false,
            mode,
            override_anchor: None,
            override_path: None,
            override_kind: None,
            override_strip_prefix: None,
            selected_files: None,
            selected_reg_files: None,
            allow_empty_overwrite: false,
        }
    }

    // spec: HOST-SAVE-7
    #[test]
    fn switching_one_game_never_evicts_another_game_sharing_a_slot() {
        let root = unique_dir("cross-game-slot");
        let data = root.join("data");
        let drive_c = root.join("drive_c");
        let folder_a = root.join("game_a");
        let folder_b = root.join("game_b");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(drive_c.join("ProgramData/Brand/B")).unwrap();
        fs::create_dir_all(folder_a.join("savedata")).unwrap();
        fs::create_dir_all(folder_b.join("savedata")).unwrap();
        fs::write(folder_a.join("game.exe"), b"EXE_A").unwrap();
        fs::write(folder_b.join("game.exe"), b"EXE_B").unwrap();
        fs::write(drive_c.join("ProgramData/Brand/B/b.sav"), b"B_SHARED").unwrap();
        fs::write(folder_b.join("savedata/own.sav"), b"B_OWN").unwrap();
        fs::write(folder_a.join("savedata/a.sav"), b"A_OWN").unwrap();
        let reg = MockRegistry::new();
        reg.set(r"HKCU\Software\Brand\B", "Progress", b"B7");

        let game_a = make_game("game_a", folder_a.clone(), "game.exe", 932);
        let game_b = make_game("game_b", folder_b.clone(), "game.exe", 932);
        let roots_a = build_roots(&data, &drive_c, &game_a);
        let roots_b = build_roots(&data, &drive_c, &game_b);

        // B tracks a child of A's shared vendor directory plus its own saves.
        update_set_profile(&data, "game_b", None, None, Some(&roots_b), |p| {
            p.locations
                .push(tracked_dir(Anchor::ProgramData, "Brand/B"));
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            p.registry_keys.push(tracked_key(r"HKCU\Software\Brand\B"));
            true
        })
        .unwrap();
        let idx_a = ensure_game_sets(&data, "game_a", None).unwrap();
        update_set_profile(&data, "game_a", None, None, Some(&roots_a), |p| {
            p.locations.push(tracked_dir(Anchor::ProgramData, "Brand"));
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let set_a2 = create_save_set_core(
            &data,
            "game_a",
            None,
            "A2".into(),
            Some(&idx_a.active_set_id),
            None,
        )
        .unwrap()
        .set_id;

        prepare_launch_save_set(&game_a, &folder_a.join("game.exe"), &roots_a, &reg).unwrap();
        switch_active_set_core("game_a", &set_a2, false, true, &roots_a, &reg).unwrap();
        switch_active_set_core("game_a", &idx_a.active_set_id, false, false, &roots_a, &reg)
            .unwrap();

        // Game B's own files and registry are untouched by A's switches.
        assert_eq!(
            fs::read(folder_b.join("savedata/own.sav")).unwrap(),
            b"B_OWN"
        );
        assert!(reg.trees.borrow().contains_key(r"HKCU\Software\Brand\B"));
        assert_eq!(fs::read(folder_a.join("savedata/a.sav")).unwrap(), b"A_OWN");
        let (check_b, _) =
            inspect_launch_save_set(&data, &game_b, &folder_b.join("game.exe"), &roots_b).unwrap();
        assert!(matches!(
            check_b,
            LaunchSaveCheck::Ready {
                will_swap: false,
                ..
            }
        ));
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn replace_import_into_active_set_touches_only_imported_locations() {
        let root = unique_dir("replace-active");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(drive_c.join("ProgramData/Brand/Game")).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/old.sav"), b"OLD").unwrap();
        fs::write(drive_c.join("ProgramData/Brand/Game/config.ini"), b"CFG").unwrap();
        let reg = MockRegistry::new();
        reg.set(r"HKCU\Software\Brand\Game", "Volume", b"7");

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            p.locations
                .push(tracked_dir(Anchor::ProgramData, "Brand/Game"));
            p.registry_keys
                .push(tracked_key(r"HKCU\Software\Brand\Game"));
            true
        })
        .unwrap();

        let zip = root.join("pack.zip");
        zip_file(&zip, &[("savedata/new.sav", b"NEW")]);
        let result = execute_import_core(
            &game,
            &import_request(zip.clone(), ImportMode::Replace, None, false),
            &roots,
            &reg,
        )
        .unwrap();
        assert!(!result.switched);
        assert_eq!(fs::read(game_dir.join("savedata/new.sav")).unwrap(), b"NEW");
        assert!(!game_dir.join("savedata/old.sav").exists());
        assert_eq!(
            fs::read(drive_c.join("ProgramData/Brand/Game/config.ini")).unwrap(),
            b"CFG"
        );
        assert!(reg.trees.borrow().contains_key(r"HKCU\Software\Brand\Game"));

        // Merge keeps every file the import does not rewrite.
        fs::write(game_dir.join("savedata/keep.sav"), b"KEEP").unwrap();
        zip_file(&zip, &[("savedata/new.sav", b"NEWER")]);
        execute_import_core(
            &game,
            &import_request(zip, ImportMode::Merge, None, false),
            &roots,
            &reg,
        )
        .unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/new.sav")).unwrap(),
            b"NEWER"
        );
        assert_eq!(
            fs::read(game_dir.join("savedata/keep.sav")).unwrap(),
            b"KEEP"
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn merge_import_into_inactive_set_keeps_the_rest_of_its_content() {
        let root = unique_dir("merge-inactive");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/a.sav"), b"B_A").unwrap();
        fs::write(game_dir.join("savedata/b.sav"), b"B_B").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        // Set B holds a.sav + b.sav, then the player switches back to the main set.
        let set_b = create_save_set_core(
            &data,
            "g1",
            None,
            "B".into(),
            Some(&idx.active_set_id),
            None,
        )
        .unwrap()
        .set_id;
        switch_active_set_core("g1", &set_b, false, true, &roots, &NoopRegistryIo).unwrap();
        fs::write(game_dir.join("savedata/a.sav"), b"B_A").unwrap();
        fs::write(game_dir.join("savedata/b.sav"), b"B_B").unwrap();
        switch_active_set_core(
            "g1",
            &idx.active_set_id,
            false,
            true,
            &roots,
            &NoopRegistryIo,
        )
        .unwrap();

        let zip = root.join("pack.zip");
        zip_file(&zip, &[("savedata/a.sav", b"IMPORTED")]);
        let mut req = import_request(zip, ImportMode::Merge, None, false);
        req.target_set_id = Some(set_b.clone());
        execute_import_core(&game, &req, &roots, &NoopRegistryIo).unwrap();

        switch_active_set_core("g1", &set_b, false, false, &roots, &NoopRegistryIo).unwrap();
        assert_eq!(
            fs::read(game_dir.join("savedata/a.sav")).unwrap(),
            b"IMPORTED"
        );
        assert_eq!(fs::read(game_dir.join("savedata/b.sav")).unwrap(), b"B_B");
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn switch_backs_up_target_registry_and_untracked_files_before_overwriting() {
        let root = unique_dir("backup-target-side");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/main.sav"), b"MAIN").unwrap();
        fs::write(game_dir.join("extra.dat"), b"UNTRACKED_ORIGINAL").unwrap();
        let reg = MockRegistry::new();
        reg.set(r"HKCU\Software\Brand\Patch", "Lang", b"jp");

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();

        // An imported set carries a registry key and a file the main set never tracked.
        let pack = root.join("pack.htsave");
        let manifest = PackageManifest {
            version: crate::save_archive::PACKAGE_VERSION,
            set_id: "foreign".into(),
            set_name: "Patched".into(),
            work_key: None,
            game_title: "g1".into(),
            created_at: 1,
            groups: vec![SnapshotGroup {
                group_id: "primary".into(),
                hint: crate::save_archive::GroupHint {
                    anchor: Anchor::GameDir,
                    path: "extra.dat".into(),
                    kind: LocationKind::File,
                },
                files: vec![SnapshotFile {
                    rel: "extra.dat".into(),
                    sha256: sha256_hex(b"PATCHED"),
                    size: 7,
                    mtime_ms: 1,
                }],
            }],
            registry_groups: vec![SnapshotRegistryGroup {
                group_id: "reg-primary".into(),
                hint_key: r"HKCU\Software\Brand\Patch".into(),
                tree: BTreeMap::from([(
                    String::new(),
                    vec![PortableRegValue::from_raw("Lang".into(), 3, b"cn")],
                )]),
            }],
        };
        let mut files = BTreeMap::new();
        files.insert(
            ("primary".to_owned(), "extra.dat".to_owned()),
            b"PATCHED".to_vec(),
        );
        fs::write(&pack, encode_hitode_package(&manifest, &files).unwrap()).unwrap();

        let result = execute_import_core(
            &game,
            &import_request(pack, ImportMode::Replace, Some("Patched"), true),
            &roots,
            &reg,
        )
        .unwrap();
        assert!(result.switched);
        assert_eq!(fs::read(game_dir.join("extra.dat")).unwrap(), b"PATCHED");

        let backup = load_revision(
            &data,
            &ensure_game_sets(&data, "g1", None)
                .unwrap()
                .set_ids
                .iter()
                .find(|id| **id != result.set_id)
                .cloned()
                .unwrap(),
            result.backup_rev_id.as_deref().unwrap(),
        )
        .unwrap();
        assert!(
            backup
                .registry_groups
                .iter()
                .any(|g| g.hint_key == r"HKCU\Software\Brand\Patch")
        );
        assert!(backup.groups.iter().any(|g| g.hint.path == "extra.dat"));

        // Switching back restores the untracked original and the registry value.
        let main = backup.set_id.clone();
        switch_active_set_core("g1", &main, false, false, &roots, &reg).unwrap();
        assert_eq!(
            fs::read(game_dir.join("extra.dat")).unwrap(),
            b"UNTRACKED_ORIGINAL"
        );
        let lang = reg.trees.borrow()[r"HKCU\Software\Brand\Patch"][""][0]
            .decode_data()
            .unwrap();
        assert_eq!(lang, b"jp");
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn failed_import_switch_leaves_no_half_created_set_and_assets_are_blocked() {
        let root = unique_dir("failed-import");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/main.sav"), b"MAIN").unwrap();
        fs::write(game_dir.join("savedata/helper.dll"), b"MZ").unwrap();

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let before = ensure_game_sets(&data, "g1", None).unwrap();

        let zip = root.join("pack.zip");
        zip_file(&zip, &[("savedata/new.sav", b"NEW")]);
        let err = execute_import_core(
            &game,
            &import_request(zip, ImportMode::Replace, Some("New"), true),
            &roots,
            &NoopRegistryIo,
        );
        assert!(err.is_err());
        let after = ensure_game_sets(&data, "g1", None).unwrap();
        assert_eq!(after.set_ids, before.set_ids);
        assert_eq!(
            fs::read(game_dir.join("savedata/main.sav")).unwrap(),
            b"MAIN"
        );

        assert!(is_unsafe_import_target(Anchor::GameDir, "data.xp3"));
        assert!(is_unsafe_import_target(
            Anchor::GameDir,
            "font/msgothic.ttc"
        ));
        assert!(!is_unsafe_import_target(
            Anchor::GameDir,
            "savedata/data01.sav"
        ));
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn manual_locations_reject_shared_system_and_asset_folders() {
        let root = unique_dir("manual-validate");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("data")).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("data/bg.xp3"), b"ASSET").unwrap();
        let game = make_game("g1", game_dir, "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        let dir = LocationKind::Directory;

        for (anchor, path) in [
            (Anchor::UserProfile, "AppData/Roaming"),
            (Anchor::UserProfile, "AppData"),
            (Anchor::UserProfile, "Documents"),
            (Anchor::UserProfile, "AppData/Local/Temp/x"),
            (Anchor::DriveCRoot, "users/player"),
            (Anchor::DriveCRoot, "windows/system32"),
            (Anchor::GameDir, "data"),
        ] {
            assert!(
                validate_save_location(anchor, path, dir, &roots).is_err(),
                "{anchor:?}/{path} must be rejected"
            );
        }
        for (anchor, path) in [
            (Anchor::UserProfile, "AppData/Roaming/Brand"),
            (Anchor::UserProfile, "Documents/Brand"),
            (Anchor::GameDir, "savedata"),
            (Anchor::ProgramData, "Brand"),
        ] {
            assert!(validate_save_location(anchor, path, dir, &roots).is_ok());
        }
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn superseded_internal_heads_never_evict_visible_auto_backups() {
        let root = unique_dir("gc-quota");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let set_b = create_save_set_core(
            &data,
            "g1",
            None,
            "B".into(),
            Some(&idx.active_set_id),
            None,
        )
        .unwrap()
        .set_id;

        // Four switches: four visible "before switch" backups plus internal heads.
        let order = [&set_b, &idx.active_set_id, &set_b, &idx.active_set_id];
        for (round, target) in order.iter().enumerate() {
            fs::write(game_dir.join("savedata/slot.sav"), format!("ROUND{round}")).unwrap();
            switch_active_set_core("g1", target, false, true, &roots, &NoopRegistryIo).unwrap();
        }
        let revs: Vec<SaveRevision> = [&idx.active_set_id, &set_b]
            .iter()
            .flat_map(|id| list_set_revisions(&data, id))
            .collect();
        let visible = revs
            .iter()
            .filter(|r| r.kind == RevisionKind::PreSwitch)
            .count();
        assert_eq!(visible, 4);
        let heads: BTreeSet<String> = [&idx.active_set_id, &set_b]
            .iter()
            .filter_map(|id| load_set_meta(&data, id).and_then(|m| m.head_rev))
            .collect();
        assert!(
            revs.iter()
                .filter(|r| r.kind == RevisionKind::ActiveHead)
                .all(|r| heads.contains(&r.rev_id))
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn repeated_switching_and_restoring_identical_saves_does_not_create_duplicate_backups() {
        let root = unique_dir("dedup-switch-restore");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"STATE_A").unwrap();
        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        let set_b = create_save_set_core(&data, "g1", None, "B".into(), Some(&set_a), None)
            .unwrap()
            .set_id;

        // Establish distinct content in set A and set B.
        switch_active_set_core("g1", &set_b, false, true, &roots, &NoopRegistryIo).unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"STATE_B").unwrap();
        switch_active_set_core("g1", &set_a, false, true, &roots, &NoopRegistryIo).unwrap();

        let head_a_before = load_set_meta(&data, &set_a).unwrap().head_rev;
        let head_b_before = load_set_meta(&data, &set_b).unwrap().head_rev;
        let backups_before: usize = [&set_a, &set_b]
            .iter()
            .flat_map(|id| list_set_revisions(&data, id))
            .filter(|r| r.kind != RevisionKind::ActiveHead)
            .count();
        assert_eq!(backups_before, 2);

        // Toggle A <-> B repeatedly without changing saves: must create 0 new backups and 0 head churn.
        for _ in 0..4 {
            switch_active_set_core("g1", &set_b, false, true, &roots, &NoopRegistryIo).unwrap();
            switch_active_set_core("g1", &set_a, false, true, &roots, &NoopRegistryIo).unwrap();
        }
        let backups_after_switch: usize = [&set_a, &set_b]
            .iter()
            .flat_map(|id| list_set_revisions(&data, id))
            .filter(|r| r.kind != RevisionKind::ActiveHead)
            .count();
        assert_eq!(backups_after_switch, backups_before);
        assert_eq!(
            load_set_meta(&data, &set_a).unwrap().head_rev,
            head_a_before
        );
        assert_eq!(
            load_set_meta(&data, &set_b).unwrap().head_rev,
            head_b_before
        );

        // Toggle restoring two manual backups X <-> Y within set A without modifying saves.
        let mut meta_a = load_set_meta(&data, &set_a).unwrap();
        let rev_x = capture_live_snapshot(
            &mut meta_a,
            &roots,
            &NoopRegistryIo,
            RevisionKind::Manual,
            Some("X".into()),
            false,
            &[],
            &[],
        )
        .unwrap();
        fs::write(game_dir.join("savedata/slot.sav"), b"STATE_Y").unwrap();
        let rev_y = capture_live_snapshot(
            &mut meta_a,
            &roots,
            &NoopRegistryIo,
            RevisionKind::Manual,
            Some("Y".into()),
            false,
            &[],
            &[],
        )
        .unwrap();
        // Restoring X <-> Y repeatedly creates 0 new PreRestore backups, and prune
        // collapses the now-redundant PreSwitch(STATE_A) covered by Manual(X).
        for _ in 0..3 {
            restore_backup_core("g1", &set_a, &rev_x.rev_id, false, &roots, &NoopRegistryIo)
                .unwrap();
            restore_backup_core("g1", &set_a, &rev_y.rev_id, false, &roots, &NoopRegistryIo)
                .unwrap();
        }
        let visible_after_restore: Vec<SaveRevision> = list_set_revisions(&data, &set_a)
            .into_iter()
            .filter(|r| r.kind != RevisionKind::ActiveHead)
            .collect();
        assert_eq!(visible_after_restore.len(), 2);
        assert!(
            visible_after_restore
                .iter()
                .any(|r| r.rev_id == rev_x.rev_id)
        );
        assert!(
            visible_after_restore
                .iter()
                .any(|r| r.rev_id == rev_y.rev_id)
        );

        // Pre-existing duplicate or empty auto-backups collapse automatically on prune.
        let dup_rev = SaveRevision {
            rev_id: new_random_id("rev_dup"),
            kind: RevisionKind::PreSwitch,
            pinned: false,
            label: None,
            ..rev_x.clone()
        };
        save_revision(&data, &dup_rev).unwrap();
        let empty_auto = SaveRevision {
            rev_id: new_random_id("rev_empty_auto"),
            kind: RevisionKind::PreSync,
            ..empty_revision(&set_a)
        };
        save_revision(&data, &empty_auto).unwrap();
        let report = prune_and_gc(&data, Some("g1"), Duration::from_secs(0)).unwrap();
        assert!(report.removed_revisions >= 2);
        assert!(load_revision(&data, &set_a, &dup_rev.rev_id).is_none());
        assert!(load_revision(&data, &set_a, &empty_auto.rev_id).is_none());
        assert!(load_revision(&data, &set_a, &rev_x.rev_id).is_some());

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn retry_recovery_of_merge_import_keeps_unrelated_files() {
        let root = unique_dir("retry-merge");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("savedata/keep.sav"), b"KEEP").unwrap();
        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let mut meta = load_set_meta(&data, &idx.active_set_id).unwrap();
        let rollback = capture_live_snapshot(
            &mut meta,
            &roots,
            &NoopRegistryIo,
            RevisionKind::PreImport,
            None,
            false,
            &[],
            &[],
        )
        .unwrap();
        let cas = CasStore::new(&data);
        let (sha, _) = cas.put_blob("new.sav", b"NEW").unwrap();
        let import_rev = SaveRevision {
            rev_id: "rev_import".into(),
            kind: RevisionKind::ActiveHead,
            groups: vec![SnapshotGroup {
                group_id: "primary".into(),
                hint: crate::save_archive::GroupHint {
                    anchor: Anchor::GameDir,
                    path: "savedata".into(),
                    kind: LocationKind::Directory,
                },
                files: vec![SnapshotFile {
                    rel: "new.sav".into(),
                    sha256: sha,
                    size: 3,
                    mtime_ms: 1,
                }],
            }],
            ..rollback.clone()
        };
        save_revision(&data, &import_rev).unwrap();
        save_pending_tx(
            &data,
            PendingTransaction {
                tx_id: "tx_merge".into(),
                game_id: "g1".into(),
                op: "import".into(),
                rollback_set_id: meta.set_id.clone(),
                rollback_rev_id: rollback.rev_id.clone(),
                target_set_id: meta.set_id.clone(),
                target_rev_id: import_rev.rev_id.clone(),
                extra_reg_roots: Vec::new(),
                managed_reg_roots: Vec::new(),
                remove_scope: RemoveScope::Keep,
                removed: Vec::new(),
                staging_dir: staging_root(&data).join("tx_merge"),
                created_at: 1,
            },
            None,
        )
        .unwrap();

        recover_pending_tx_core("g1", RecoveryAction::Retry, &roots, &NoopRegistryIo).unwrap();
        assert_eq!(fs::read(game_dir.join("savedata/new.sav")).unwrap(), b"NEW");
        assert_eq!(
            fs::read(game_dir.join("savedata/keep.sav")).unwrap(),
            b"KEEP"
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn deleting_a_set_requires_unlocking_and_purges_its_slots() {
        let root = unique_dir("delete-set");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("savedata/s.sav"), b"S").unwrap();
        let game = make_game("g1", game_dir, "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);
        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        update_set_profile(&data, "g1", None, None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            true
        })
        .unwrap();
        let set_b = create_save_set_core(
            &data,
            "g1",
            None,
            "B".into(),
            Some(&idx.active_set_id),
            None,
        )
        .unwrap();
        record_set_slots_in_ledger(&data, &set_b, &roots);
        let mut meta_b = set_b.clone();
        capture_live_snapshot(
            &mut meta_b,
            &roots,
            &NoopRegistryIo,
            RevisionKind::Manual,
            None,
            true,
            &[],
            &[],
        )
        .unwrap();
        assert!(
            list_set_revisions(&data, &set_b.set_id)
                .iter()
                .any(|r| r.pinned)
        );

        remove_set_storage(&data, "g1", &set_b.set_id).unwrap();
        let ledger = load_physical_slots(&data);
        assert!(ledger.file_slots.values().all(|e| e.set_id != set_b.set_id));
        assert!(
            !ensure_game_sets(&data, "g1", None)
                .unwrap()
                .set_ids
                .contains(&set_b.set_id)
        );
        let brief = save_sets_brief_core(&data, "g1");
        assert_eq!(brief.sets.len(), 1);
        assert!(save_sets_brief_core(&data, "unknown").sets.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    /// Field names and enum values every frontend-facing save type serializes
    /// to, checked against `src/lib/saves-contract.json`, which the frontend
    /// test compares with its TypeScript declarations.
    fn frontend_contract() -> serde_json::Value {
        use crate::save_archive::{ImportSourceKind, PlannedImportEntry, PlannedRegFile};
        use crate::saves::{
            CandidateReason, ResolvedLocationView, SaveProfileView, TrackedCandidate,
            TrackedRegistryKey,
        };
        use serde_json::{Value, json};

        fn keys<T: Serialize>(value: &T) -> Value {
            let Value::Object(map) = serde_json::to_value(value).unwrap() else {
                panic!("not an object");
            };
            let mut names: Vec<String> = map.keys().cloned().collect();
            names.sort();
            json!(names)
        }
        fn values<T: Serialize>(all: &[T]) -> Value {
            let mut names: Vec<String> = all
                .iter()
                .map(|v| {
                    serde_json::to_value(v)
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            names.sort();
            json!(names)
        }

        let fp = LaunchFingerprint {
            exe_name: "game.exe".into(),
            exe_sha256: "00".into(),
            codepage: 932,
        };
        let tx = PendingTransaction {
            tx_id: "tx".into(),
            game_id: "g".into(),
            op: "switch".into(),
            rollback_set_id: "a".into(),
            rollback_rev_id: "r".into(),
            target_set_id: "b".into(),
            target_rev_id: "t".into(),
            extra_reg_roots: Vec::new(),
            managed_reg_roots: Vec::new(),
            remove_scope: RemoveScope::All,
            removed: Vec::new(),
            staging_dir: PathBuf::from("/s"),
            created_at: 1,
        };
        let set = SaveSetSummary {
            set_id: "a".into(),
            name: "default".into(),
            active: true,
            compat: Some(fp.clone()),
            location_count: 1,
            registry_count: 0,
            head_rev: Some("r".into()),
            backup_count: 0,
            created_at: 1,
            updated_at: 1,
        };
        let location = TrackedLocation {
            anchor: Anchor::GameDir,
            path: "savedata".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: Vec::new(),
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        };
        let registry_key = TrackedRegistryKey {
            path: r"HKCU\Software\Brand".into(),
            source: TrackSource::Auto,
            enabled: true,
            last_seen_at: 1,
            shared_conflict: false,
        };
        let candidate = TrackedCandidate {
            anchor: Anchor::GameDir,
            path: "save".into(),
            kind: LocationKind::Directory,
            reason: CandidateReason::LargeFile,
            last_seen_at: 1,
        };
        let ignored = IgnoredRule {
            anchor: Anchor::GameDir,
            path: "log".into(),
        };
        let resolved = ResolvedLocationView {
            location: location.clone(),
            exists: true,
            file_count: 1,
            bytes: 1,
            host_path: Some(PathBuf::from("/g/savedata")),
            can_reveal: true,
        };
        let profile = SaveProfileView {
            discovery: Some("limited"),
            game_id: "g".into(),
            locations: Vec::new(),
            registry_keys: Vec::new(),
            candidates: Vec::new(),
            ignored: Vec::new(),
            updated_at: 1,
        };
        let entry = PlannedImportEntry {
            source_rel: "a.sav".into(),
            dest_anchor: Anchor::GameDir,
            dest_path: "savedata/a.sav".into(),
            size: 1,
            will_overwrite: false,
            existing_size: Some(1),
            selected: true,
            skip_reason: Some("blocked_path".into()),
        };
        let reg_file = PlannedRegFile {
            source_rel: "a.reg".into(),
            keys: Vec::new(),
            rejected_keys: Vec::new(),
            selected: false,
        };
        let plan = ImportPlan {
            source_kind: ImportSourceKind::ExternalArchive,
            confidence: AlignmentConfidence::High,
            suggested_mode: ImportMode::Replace,
            suggested_set_name: Some("n".into()),
            package_work_key: Some("vndb:v1".into()),
            package_game_title: Some("t".into()),
            target_anchor: Some(Anchor::GameDir),
            target_path: Some("savedata".into()),
            target_kind: Some(LocationKind::Directory),
            strip_prefix: String::new(),
            entries: Vec::new(),
            reg_files: Vec::new(),
            package_registry_keys: Vec::new(),
            total_selected_bytes: 0,
            warnings: Vec::new(),
        };
        let request = ExecuteImportRequest {
            paths: Vec::new(),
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
        };
        let import_result = ImportResult {
            set_id: "a".into(),
            rev_id: "r".into(),
            backup_rev_id: Some("b".into()),
            files_written: 1,
            registry_entries: 0,
            switched: false,
        };
        let ready = LaunchSaveCheck::Ready {
            set_id: "a".into(),
            set_name: "default".into(),
            will_swap: false,
        };
        let variant = LaunchSaveCheck::NewLaunchVariant {
            current_set_id: "a".into(),
            current_set_name: "default".into(),
            suggested_name: "n".into(),
            fingerprint: fp.clone(),
        };
        let blocked = LaunchSaveCheck::PendingTxBlocked { tx: tx.clone() };
        let launch_kinds: Vec<Value> = [&ready, &variant, &blocked]
            .iter()
            .map(|c| serde_json::to_value(c).unwrap()["kind"].clone())
            .collect();
        let mut launch_kinds: Vec<String> = launch_kinds
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        launch_kinds.sort();

        json!({
            "types": {
                "LaunchFingerprint": keys(&fp),
                "PendingTransaction": keys(&tx),
                "SaveSetSummary": keys(&set),
                "GameSaveSetsView": keys(&GameSaveSetsView {
                    game_id: "g".into(),
                    active_set_id: "a".into(),
                    temporary_revert_to: Some("b".into()),
                    sets: Vec::new(),
                    pending_tx: Some(tx.clone()),
                    backup_bytes: 0,
                }),
                "GameSaveSetsBrief": keys(&GameSaveSetsBrief {
                    active_set_id: "a".into(),
                    sets: Vec::new(),
                    has_pending_tx: false,
                    temporary_revert_to: Some("b".into()),
                }),
                "SaveSetName": keys(&SaveSetName { set_id: "a".into(), name: "n".into() }),
                "SaveRevisionSummary": keys(&SaveRevisionSummary {
                    rev_id: "r".into(),
                    set_id: "a".into(),
                    kind: RevisionKind::Manual,
                    pinned: false,
                    label: Some("l".into()),
                    created_at: 1,
                    file_count: 0,
                    registry_count: 0,
                    total_bytes: 0,
                }),
                "PruneReport": keys(&PruneReport { removed_revisions: 0, removed_blobs: 0, freed_bytes: 0 }),
                "ResolvedLocationView": keys(&resolved),
                "TrackedRegistryKey": keys(&registry_key),
                "TrackedCandidate": keys(&crate::saves::CandidateView {
                    candidate, resolved_path: None, existing: Some(Default::default()),
                }),
                "IgnoredRule": keys(&ignored),
                "SaveProfileView": keys(&profile),
                "PlannedImportEntry": keys(&entry),
                "PlannedRegFile": keys(&reg_file),
                "ImportPlan": keys(&plan),
                "ExecuteImportRequest": keys(&request),
                "ImportResult": keys(&import_result),
                "LaunchSaveCheckReady": keys(&ready),
                "LaunchSaveCheckNewLaunchVariant": keys(&variant),
                "LaunchSaveCheckPendingTxBlocked": keys(&blocked),
                "GameSaveOverview": keys(&GameSaveOverview {
                    game_id: "g".into(),
                    active_set_id: "a".into(),
                    active_set_name: "default".into(),
                    set_count: 1,
                    backup_count: 0,
                    bytes: 0,
                    has_pending_tx: false,
                    temporary_revert_to: Some("b".into()),
                }),
                "OrphanSaveOverview": keys(&OrphanSaveOverview { game_id: "g".into(), set_count: 1, backup_count: 0, bytes: 0 }),
                "SaveSetsOverview": keys(&SaveSetsOverview { games: Vec::new(), orphans: Vec::new(), total_bytes: 0, pending_tx_count: 0 }),
                "ExportOutcome": keys(&ExportOutcome { label: "l".into(), path: Some(PathBuf::from("/x")), bytes: 0 }),
                "BatchExportOutcome": keys(&BatchExportOutcome { count: 0, bytes: 0, failed: Vec::new(), label: "l".into(), path: Some(PathBuf::from("/x")) }),
                "ResolvedPickedLocation": keys(&ResolvedPickedLocation { anchor: Anchor::GameDir, path: "s".into(), kind: LocationKind::File }),
            },
            "enums": {
                "Anchor": values(&[Anchor::GameDir, Anchor::UserProfile, Anchor::ProgramData, Anchor::ProgramFiles, Anchor::DriveCRoot]),
                "LocationKind": values(&[LocationKind::Directory, LocationKind::File]),
                "TrackSource": values(&[TrackSource::Auto, TrackSource::Manual]),
                "CandidateReason": values(&[
                    CandidateReason::LargeFile,
                    CandidateReason::LargeDirectory,
                    CandidateReason::NonSaveDirectory,
                    CandidateReason::OverflowedDirectory,
                    CandidateReason::AuxProgram,
                    CandidateReason::GameWrite,
                    CandidateReason::SessionChange,
                    CandidateReason::StaticProbe,
                ]),
                "RevisionKind": values(&[
                    RevisionKind::ActiveHead,
                    RevisionKind::Manual,
                    RevisionKind::PreImport,
                    RevisionKind::PreSwitch,
                    RevisionKind::PreRestore,
                    RevisionKind::PreSync,
                ]),
                "ImportSourceKind": values(&[
                    ImportSourceKind::HitodePackage,
                    ImportSourceKind::ExternalArchive,
                    ImportSourceKind::ExternalDirectory,
                    ImportSourceKind::ExternalFiles,
                ]),
                "AlignmentConfidence": values(&[
                    AlignmentConfidence::High,
                    AlignmentConfidence::Medium,
                    AlignmentConfidence::Low,
                    AlignmentConfidence::NeedsTarget,
                ]),
                "ImportMode": values(&[ImportMode::Merge, ImportMode::Replace]),
                "RecoveryAction": values(&[RecoveryAction::Rollback, RecoveryAction::Retry]),
                "RemoveScope": values(&[RemoveScope::All, RemoveScope::Overlapping, RemoveScope::Keep]),
                "LaunchSaveCheckKind": json!(launch_kinds),
            },
        })
    }

    // spec: HOST-SAVE-7
    #[test]
    fn frontend_contract_matches_checked_in_fixture() {
        let expected = serde_json::to_string_pretty(&frontend_contract()).unwrap() + "\n";
        if std::env::var_os("UPDATE_SAVE_CONTRACT").is_some() {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/saves-contract.json");
            fs::write(&path, &expected).unwrap();
            return;
        }
        // Cross-compiled tests cannot read the build machine's source tree.
        let actual = include_str!("../../src/lib/saves-contract.json");
        assert!(
            actual == expected,
            "save types changed; rerun with UPDATE_SAVE_CONTRACT=1, then update src/lib/saves.svelte.ts and saves-contract.ts"
        );
    }

    // spec: HOST-SAVE-7
    #[test]
    fn ensure_groups_in_profile_absorbs_auto_child_files_and_validates_my_games_depth() {
        let mut profile = SaveProfile {
            locations: vec![
                TrackedLocation {
                    anchor: Anchor::GameDir,
                    path: "savedatacn/slot01.dat".into(),
                    kind: LocationKind::File,
                    source: TrackSource::Auto,
                    enabled: true,
                    observed_files: vec!["savedatacn/slot01.dat".into()],
                    last_seen_at: 1,
                    write_count: 1,
                    shared_split: false,
                },
                TrackedLocation {
                    anchor: Anchor::GameDir,
                    path: "savedatacn/sys.dat".into(),
                    kind: LocationKind::File,
                    source: TrackSource::Auto,
                    enabled: true,
                    observed_files: vec!["savedatacn/sys.dat".into()],
                    last_seen_at: 1,
                    write_count: 1,
                    shared_split: false,
                },
            ],
            ..SaveProfile::default()
        };
        let groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "savedatacn".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "slot01.dat".into(),
                sha256: "0".repeat(64),
                size: 4,
                mtime_ms: 1,
            }],
        }];
        ensure_groups_in_profile(&mut profile, &groups, 42);
        assert_eq!(profile.locations.len(), 1);
        assert_eq!(profile.locations[0].path, "savedatacn");
        assert_eq!(profile.locations[0].kind, LocationKind::Directory);
        assert_eq!(
            profile.locations[0].observed_files,
            vec!["savedatacn/slot01.dat", "savedatacn/sys.dat"]
        );

        // Documents/My Games is a shared container requiring depth 3.
        assert_eq!(
            min_location_depth(Anchor::UserProfile, "Documents/My Games"),
            3
        );
        assert_eq!(
            min_location_depth(Anchor::UserProfile, "Public/Documents/My Games"),
            4
        );

        // When a shared_split child already exists under the incoming Directory,
        // keep per-file shared_split entries instead of pushing a Manual Directory.
        let mut split_profile = SaveProfile {
            locations: vec![TrackedLocation {
                anchor: Anchor::UserProfile,
                path: "AppData/Roaming/StudioX/g1.sav".into(),
                kind: LocationKind::File,
                source: TrackSource::Auto,
                enabled: true,
                observed_files: vec!["AppData/Roaming/StudioX/g1.sav".into()],
                last_seen_at: 1,
                write_count: 1,
                shared_split: true,
            }],
            ..SaveProfile::default()
        };
        let split_groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::UserProfile,
                path: "AppData/Roaming/StudioX".into(),
                kind: LocationKind::Directory,
            },
            files: vec![
                SnapshotFile {
                    rel: "g1.sav".into(),
                    sha256: "0".repeat(64),
                    size: 4,
                    mtime_ms: 1,
                },
                SnapshotFile {
                    rel: "g1_extra.sav".into(),
                    sha256: "1".repeat(64),
                    size: 4,
                    mtime_ms: 1,
                },
            ],
        }];
        ensure_groups_in_profile(&mut split_profile, &split_groups, 99);
        assert_eq!(split_profile.locations.len(), 2);
        assert!(
            split_profile
                .locations
                .iter()
                .all(|l| l.kind == LocationKind::File && l.shared_split)
        );
    }

    // spec: HOST-SAVE-7
    #[test]
    fn batch1_tx_commit_order_ignored_overwrite_backup_and_disjoint_switch_materialization() {
        let root = unique_dir("batch1-durability");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"MZ-test").unwrap();
        fs::write(game_dir.join("save/slot.sav"), b"original-ignored-bytes").unwrap();

        let roots = HostRoots {
            data_dir: &data,
            game_folder: &game_dir,
            drive_c: &drive_c,
            program_files: None,
            exe: "game.exe",
            codepage: 932,
        };

        // 1. Overwriting an ignored file under a tracked directory MUST still back up
        // its original bytes into rollback_rev AND keep pending-save-tx if commit_meta fails.
        let mut idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a_id = idx.active_set_id.clone();
        let mut set_a = load_set_meta(&data, &set_a_id).unwrap();
        set_a.profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "save".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["save/slot.sav".into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });
        set_a.profile.ignored.push(IgnoredRule {
            anchor: Anchor::GameDir,
            path: "save/slot.sav".into(),
        });
        save_set_meta(&data, &set_a).unwrap();

        let cas = CasStore::new(&data);
        let (new_sha, _) = cas.put_blob("slot.sav", b"replacement-bytes").unwrap();
        let groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "save/slot.sav".into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: "slot.sav".into(),
                sha256: new_sha,
                size: 17,
                mtime_ms: 2,
            }],
        }];
        let target_rev = SaveRevision {
            version: STORE_VERSION,
            rev_id: new_random_id("rev"),
            parent_rev: None,
            extra_parents: Vec::new(),
            set_id: set_a_id.clone(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: None,
            created_at: 2,
            content_digest: compute_content_digest(&groups, &[]),
            groups,
            registry_groups: Vec::new(),
            total_bytes: 17,
        };
        save_revision(&data, &target_rev).unwrap();

        let target_meta = set_a.clone();
        let err = apply_revision_transactional(
            "g1",
            &mut set_a,
            &target_meta,
            &target_rev,
            &roots,
            &NoopRegistryIo,
            &TxOptions {
                op: "import",
                selection: None,
                backup_kind: RevisionKind::PreImport,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::Keep,
                removed: &[],
                extra_reg_imports: &[],
            },
            || Err("simulated crash before metadata commit".into()),
        );
        assert!(err.is_err());
        assert!(load_pending_tx(&data, "g1").is_some());
        assert_eq!(
            fs::read(game_dir.join("save/slot.sav")).unwrap(),
            b"replacement-bytes"
        );

        // Rollback MUST restore the original bytes of the ignored file!
        recover_pending_tx_core("g1", RecoveryAction::Rollback, &roots, &NoopRegistryIo).unwrap();
        assert!(load_pending_tx(&data, "g1").is_none());
        assert_eq!(
            fs::read(game_dir.join("save/slot.sav")).unwrap(),
            b"original-ignored-bytes"
        );

        // 2. Switching to an inactive set with disjoint paths (`edition-b/slot.sav`)
        // MUST materialize its snapshot onto disk.
        let mut set_b =
            create_save_set_core(&data, "g1", None, "Edition B".into(), None, None).unwrap();
        let (b_sha, _) = cas.put_blob("slot.sav", b"edition-b-payload").unwrap();
        let b_groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "edition-b/slot.sav".into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: "slot.sav".into(),
                sha256: b_sha,
                size: 17,
                mtime_ms: 3,
            }],
        }];
        let b_rev = SaveRevision {
            version: STORE_VERSION,
            rev_id: new_random_id("rev"),
            parent_rev: None,
            extra_parents: Vec::new(),
            set_id: set_b.set_id.clone(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: None,
            created_at: 3,
            content_digest: compute_content_digest(&b_groups, &[]),
            groups: b_groups,
            registry_groups: Vec::new(),
            total_bytes: 17,
        };
        save_revision(&data, &b_rev).unwrap();
        ensure_groups_in_profile(&mut set_b.profile, &b_rev.groups, 3);
        set_b.head_rev = Some(b_rev.rev_id.clone());
        save_set_meta(&data, &set_b).unwrap();

        let swapped =
            switch_active_set_core("g1", &set_b.set_id, false, false, &roots, &NoopRegistryIo)
                .unwrap();
        assert!(swapped);
        assert_eq!(
            fs::read(game_dir.join("edition-b/slot.sav")).unwrap(),
            b"edition-b-payload"
        );
        idx = ensure_game_sets(&data, "g1", None).unwrap();
        assert_eq!(idx.active_set_id, set_b.set_id);

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn switching_to_empty_untracked_set_evicts_active_saves_and_restores_on_return() {
        let root = unique_dir("empty-untracked-switch");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(game_dir.join("savedata")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();
        fs::write(game_dir.join("savedata/slot01.sav"), b"MAIN_SAVE").unwrap();

        let reg = MockRegistry::new();
        let reg_key = r"HKCU\Software\SynthStudio\SampleGame";
        reg.set(reg_key, "flag", b"1");

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        // Create the new set BEFORE `set_a` has any tracked locations (or without cloning).
        let set_b = create_save_set_core(&data, "g1", None, "NewRun".into(), None, None)
            .unwrap()
            .set_id;

        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.locations.push(tracked_dir(Anchor::GameDir, "savedata"));
            p.registry_keys.push(crate::saves::TrackedRegistryKey {
                path: reg_key.into(),
                source: TrackSource::Auto,
                enabled: true,
                last_seen_at: 1,
                shared_conflict: false,
            });
            true
        })
        .unwrap();

        // Unconfirmed switch to an empty, untracked set MUST be refused without mutating disk or target profile.
        let err = switch_active_set_core("g1", &set_b, false, false, &roots, &reg);
        assert!(err.is_err());
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"MAIN_SAVE"
        );
        assert!(reg.trees.borrow().contains_key(reg_key));
        let set_b_after_err = load_set_meta(&data, &set_b).unwrap();
        assert!(set_b_after_err.profile.locations.is_empty());

        // Confirmed switch MUST back up `set_a`, clear live files & registry, and inherit tracked profile.
        let swapped = switch_active_set_core("g1", &set_b, false, true, &roots, &reg).unwrap();
        assert!(swapped);
        assert!(!game_dir.join("savedata/slot01.sav").exists());
        assert!(!reg.trees.borrow().contains_key(reg_key));
        let set_b_meta = load_set_meta(&data, &set_b).unwrap();
        assert_eq!(set_b_meta.profile.locations.len(), 1);
        assert_eq!(set_b_meta.profile.registry_keys.len(), 1);
        let ledger = load_physical_slots(&data);
        assert!(
            ledger.file_slots.values().all(|e| e.set_id != set_a)
                && ledger.reg_slots.values().all(|e| e.set_id != set_a),
            "evicted set_a slots must be cleared from physical-slots ledger"
        );

        // Switching back to `set_a` without playing `set_b` MUST restore both files and registry.
        let restored = switch_active_set_core("g1", &set_a, false, false, &roots, &reg).unwrap();
        assert!(restored);
        assert_eq!(
            fs::read(game_dir.join("savedata/slot01.sav")).unwrap(),
            b"MAIN_SAVE"
        );
        assert!(reg.trees.borrow().contains_key(reg_key));

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-7
    #[test]
    fn registry_only_active_set_refuses_unconfirmed_empty_switch_and_clears_when_confirmed() {
        let root = unique_dir("reg-only-empty-switch");
        let data = root.join("data");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game_dir.join("game.exe"), b"EXE").unwrap();

        let reg = MockRegistry::new();
        let reg_key = r"HKCU\Software\SynthStudio\RegOnlyGame";
        reg.set(reg_key, "progress", b"chapter3");

        let game = make_game("g1", game_dir.clone(), "game.exe", 932);
        let roots = build_roots(&data, &drive_c, &game);

        let idx = ensure_game_sets(&data, "g1", None).unwrap();
        let set_a = idx.active_set_id.clone();
        update_set_profile(&data, "g1", Some(&set_a), None, Some(&roots), |p| {
            p.registry_keys.push(crate::saves::TrackedRegistryKey {
                path: reg_key.into(),
                source: TrackSource::Auto,
                enabled: true,
                last_seen_at: 1,
                shared_conflict: false,
            });
            true
        })
        .unwrap();

        let set_b = create_save_set_core(&data, "g1", None, "Fresh".into(), Some(&set_a), None)
            .unwrap()
            .set_id;

        assert!(switch_active_set_core("g1", &set_b, false, false, &roots, &reg).is_err());
        assert!(reg.trees.borrow().contains_key(reg_key));

        assert!(switch_active_set_core("g1", &set_b, false, true, &roots, &reg).unwrap());
        assert!(!reg.trees.borrow().contains_key(reg_key));

        assert!(switch_active_set_core("g1", &set_a, false, false, &roots, &reg).unwrap());
        assert!(reg.trees.borrow().contains_key(reg_key));

        let _ = fs::remove_dir_all(root);
    }
}
