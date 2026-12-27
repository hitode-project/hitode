//! Transport-agnostic cross-device save synchronization core (HOST-SAVE-8).
//!
//! This module sits on top of `save_sets` (CAS blob store, immutable
//! `SaveRevision` snapshots, two-phase crash-safe `apply_revision_transactional`)
//! and is shared by every future sync transport (WebDAV, S3-compatible object
//! storage, LAN mTLS peers, or an encrypted decorator over any of them).
//!
//! Architecture & invariants:
//! 1. Three-phase concurrency model (never holds local locks across network I/O):
//!    - Phase 1 (locked): verifies game is not running, refreshes live active
//!      saves into CAS, and snapshots local planning inputs.
//!    - Phase 2 (unlocked): exchanges per-device head docs, cached immutable
//!      revision manifests, and verified CAS blobs over `SyncTransport`.
//!    - Phase 3 (locked): re-checks optimistic local heads and game-running state
//!      before materializing via `apply_revision_transactional`, then publishes
//!      this device's own `DeviceHeadsDoc` (unlocked).
//! 2. Lock-free multi-device remote layout:
//!    - `repo.json`: repository metadata written once.
//!    - `blobs/<aa>/<sha256>`: immutable raw CAS blobs verified by SHA-256.
//!    - `revs/<rev_id>.json`: immutable portable revision manifests written only
//!      after every referenced blob exists on the remote.
//!    - `devices/<device_id>/heads.json`: each device writes ONLY its own head
//!      document, eliminating write-write races on lock-free remotes like WebDAV.
//! 3. Causal DAG & digest-aware conflict detection:
//!    - Never trusts wall clocks to pick between concurrent remote heads.
//!    - Carries direct causal parents (`parent_revs`) plus bounded `(rev_id, digest)`
//!      ancestors (`recent_ancestors`) so pruned local `ActiveHead` revisions or
//!      identical initial saves advancing on one device fast-forward cleanly.
//!    - Distinguishes `LocalVsRemote` conflicts from `RemoteDivergence` (when
//!      local is behind two divergent remote branches and MUST NOT offer
//!      `KeepLocal` to roll back peers).
//! 4. Strict safety validation & isolation:
//!    - Every remote revision is checked for scope (`work_key` & `sync_set_id`),
//!      ID/length bounds, path safety (segment-based `..`, executables, game
//!      assets, system dirs), registry key safety and `content_digest`.
//!    - Active-set pulls and conflict applications always back up overwritten
//!      saves with `RevisionKind::PreSync` via `apply_revision_transactional`.
//!    - Temporary sets never push, interrupted transactions block pulls,
//!      executable-fingerprint mismatches require explicit `CompatResolution`,
//!      and single-set failures never abort other sets in the same game.

mod collection;
mod deletion;
mod migration;
pub(crate) use collection::Collection;
pub(crate) mod history;

/// An old completion can arrive after its entry was acknowledged and the
/// same game queued again. Do not reuse receipt numbers within a process.
/// Values from previous runs remain valid until the next enqueue.
pub(crate) fn next_delivery_generation(previous: u64) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let floor = library::now().max(previous.saturating_add(1));
    let last = NEXT.fetch_max(floor, Ordering::Relaxed);
    if last < floor {
        floor
    } else {
        NEXT.fetch_add(1, Ordering::Relaxed) + 1
    }
}

use crate::library::{self, LibraryGame};
use crate::save_archive::{
    SnapshotGroup, SnapshotRegistryGroup, is_safe_save_registry_key, is_unsafe_import_target,
};
use crate::save_sets::{
    self, CasStore, DEFAULT_SET_NAME, GameSaveSets, HostRoots, LaunchFingerprint,
    MAX_SNAPSHOT_FILES, RegistryIo, RemoveScope, RevisionKind, STORE_VERSION, SaveRevision,
    SaveSetMeta, TxOptions, apply_revision_transactional, capture_live_snapshot,
    compute_content_digest, compute_launch_fingerprint, create_save_set_core, ensure_game_sets,
    ensure_groups_in_profile, ensure_registry_in_profile, group_file_rel, list_set_revisions,
    load_pending_tx, load_revision, load_set_meta, new_random_id, record_set_slots_in_ledger,
    remove_set_storage, revision_file_count, save_revision, save_set_meta,
    sync_legacy_profile_mirror, valid_id, write_json_atomic,
};
use crate::saves;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub(crate) const SYNC_SCHEMA_VERSION: u32 = 1;
const MAX_PARENT_REVS: usize = 16;
const MAX_RECENT_ANCESTORS: usize = 64;
const MAX_PINNED_REVS: usize = 64;
const MAX_LINEAGE_HOPS: usize = 256;
/// What this device remembers of a set's lineage. A manifest names the first of it.
const MAX_KNOWN_ANCESTORS: usize = 512;
/// Branches that one conflict offers. The merge names each of them and the save
/// of this device. Further branches come up next time.
const MAX_CONFLICT_BRANCHES: usize = MAX_RECENT_ANCESTORS - 1;
/// How often a sync starts over because another device published first.
const PUBLISH_ATTEMPTS: usize = 4;
/// Requests for device documents that run at a time.
const HEAD_FETCHES: usize = 8;
/// How long an unnamed cached manifest stays, as it may belong to a sync that is
/// still under way.
pub(crate) const REVISION_CACHE_GRACE: Duration = Duration::from_secs(3600);
const MAX_WORK_KEY_LEN: usize = 192;
const MAX_NAME_LEN: usize = 128;
const MAX_LABEL_LEN: usize = 256;
const MAX_REG_GROUPS: usize = 64;
const MAX_REG_VALUES_PER_REV: usize = 4096;

/// Serializes read-modify-write updates to `saves-sync/state.json` and `device.json`.
static SYNC_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
/// Serializes full sync/resolve operations so concurrent game syncs never
/// clobber each other's `DeviceHeadsDoc` entries.
static SYNC_OP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
/// System-reported device name pushed by mobile hosts (Android Settings / iOS UIDevice).
static SYSTEM_DEVICE_NAME: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

fn lock_sync_op() -> std::sync::MutexGuard<'static, ()> {
    SYNC_OP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Local sync identity & persistent state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceIdentity {
    pub version: u32,
    pub device_id: String,
    pub device_name: String,
    /// `Some(true)` once explicitly renamed inside Hitode; `Some(false)` follows
    /// the OS Settings device name automatically. `None` on legacy files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_name: Option<bool>,
    pub platform: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AncestorRef {
    pub rev_id: String,
    pub content_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDeviceHeads {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    pub doc: DeviceHeadsDoc,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLocalState {
    pub version: u32,
    #[serde(default, skip_serializing_if = "SubtitlePreferences::is_empty")]
    subtitles: SubtitlePreferences,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    history: BTreeMap<String, history::Sharing>,
    #[serde(default)]
    history_preferences: library::play_history::Preferences,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retirements: Vec<migration::Retirement>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pin_aliases: BTreeMap<String, BTreeMap<String, String>>,
    /// Explicit manual cross-device work-key overrides (`local_game_id -> work_key`).
    #[serde(default)]
    pub work_key_overrides: BTreeMap<String, String>,
    /// Bounded recent causal ancestors `(rev_id, content_digest)` per `work_key::sync_set_id`,
    /// preserved even after local `ActiveHead` revisions are pruned by GC.
    #[serde(default)]
    pub set_ancestors: BTreeMap<String, Vec<AncestorRef>>,
    /// Non-default set tombstones (`work_key -> sync_set_id -> deleted_at_ms`).
    #[serde(default)]
    pub tombstones: BTreeMap<String, BTreeMap<String, u64>>,
    /// Immutable evidence for a deletion, separate from later gameplay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deleted_heads: BTreeMap<String, AncestorRef>,
    /// Persistent monotonic device-head publish sequence shared across active
    /// pushes and passive LAN head snapshots so `seq` never mixes timestamps
    /// with small counters.
    #[serde(default)]
    pub local_head_seq: u64,
    /// Per-transport cached device head documents keyed by `transport_id::device_id`.
    #[serde(default)]
    pub remote_head_cache: BTreeMap<String, CachedDeviceHeads>,
    /// Pinned revision IDs already uploaded to each `transport_id`, avoiding
    /// repeated `existing_blobs` / `put_revision` traffic on subsequent pushes.
    #[serde(default)]
    pub published_pinned_revs: BTreeMap<String, BTreeSet<String>>,
    /// Incompatible remote revision IDs already forked away per `work_key::sync_set_id`,
    /// preventing repeated `CompatForkRequired` loops on the original set.
    #[serde(default)]
    pub forked_compat_revs: BTreeMap<String, BTreeSet<String>>,
}

pub(crate) fn sync_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("saves-sync")
}

fn rev_cache_dir(data_dir: &Path) -> PathBuf {
    sync_dir(data_dir).join("rev-cache")
}

fn device_identity_path(data_dir: &Path) -> PathBuf {
    sync_dir(data_dir).join("device.json")
}

fn sync_state_path(data_dir: &Path) -> PathBuf {
    sync_dir(data_dir).join("state.json")
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn default_device_name() -> String {
    match current_platform() {
        "macos" => "Mac".into(),
        "ios" => "iOS".into(),
        "android" => "Android".into(),
        "windows" => "Windows".into(),
        _ => "Linux".into(),
    }
}

fn is_generic_platform_name(name: &str) -> bool {
    matches!(name, "Mac" | "iOS" | "Android" | "Windows" | "Linux")
}

fn sanitize_device_name(raw: &str) -> Option<String> {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= MAX_NAME_LEN {
        return Some(trimmed.to_owned());
    }
    let mut end = MAX_NAME_LEN;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = trimmed[..end].trim();
    (!truncated.is_empty()).then(|| truncated.to_owned())
}

/// Records the OS Settings device name supplied by a mobile platform bridge.
#[cfg_attr(
    not(any(target_os = "android", target_os = "ios", test)),
    allow(dead_code)
)]
pub(crate) fn set_system_device_name(raw: &str) {
    let sanitized = sanitize_device_name(raw);
    if sanitized.is_some() {
        *SYSTEM_DEVICE_NAME.lock().unwrap_or_else(|p| p.into_inner()) = sanitized;
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_device_name() -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCopyComputerName(
            store: *const c_void,
            name_encoding: *mut u32,
        ) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    // SAFETY: Standard CoreFoundation / SystemConfiguration API; NULL store uses default session.
    let cf_name = unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
    if !cf_name.is_null() {
        let mut buf = [0u8; 256];
        // SAFETY: `cf_name` is a valid CFStringRef and `buf` is writable for `buf.len()` bytes.
        let ok = unsafe {
            CFStringGetCString(
                cf_name,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        // SAFETY: `cf_name` was created with a Copy rule and must be released once.
        unsafe { CFRelease(cf_name) };
        if ok != 0
            && let Ok(cstr) = CStr::from_bytes_until_nul(&buf)
            && let Ok(text) = cstr.to_str()
            && let Some(name) = sanitize_device_name(text)
        {
            return Some(name);
        }
    }
    detect_unix_hostname()
}

#[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
fn detect_unix_hostname() -> Option<String> {
    use std::ffi::{CStr, c_char};
    let mut buf = [0u8; 256];
    // SAFETY: standard POSIX gethostname into a stack buffer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast::<c_char>(), buf.len() - 1) } != 0 {
        return None;
    }
    buf[255] = 0;
    let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
    let raw = cstr.to_str().ok()?;
    let trimmed = raw.strip_suffix(".local").unwrap_or(raw);
    sanitize_device_name(trimmed)
}

fn resolve_system_device_name() -> Option<String> {
    if let Some(name) = SYSTEM_DEVICE_NAME
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        return Some(name);
    }
    #[cfg(target_os = "macos")]
    {
        detect_macos_device_name()
    }
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "android", target_os = "ios"))
    ))]
    {
        detect_unix_hostname()
    }
    #[cfg(any(target_os = "android", target_os = "ios", not(unix)))]
    {
        None
    }
}

fn lock_sync_state() -> std::sync::MutexGuard<'static, ()> {
    SYNC_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn load_sync_state_unlocked(data_dir: &Path) -> Result<SyncLocalState, String> {
    // A missing file is the first run. Never replace unreadable preferences
    // (including opt-outs) or publish a snapshot built from guessed defaults.
    match fs::read(sync_state_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice::<SyncLocalState>(&bytes)
            .ok()
            .filter(|state| state.version == SYNC_SCHEMA_VERSION)
            .ok_or_else(|| "sync-state".to_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SyncLocalState {
            version: SYNC_SCHEMA_VERSION,
            ..SyncLocalState::default()
        }),
        Err(_) => Err("sync-state".into()),
    }
}

fn save_sync_state_unlocked(data_dir: &Path, state: &SyncLocalState) -> io::Result<()> {
    let mut normalized = state.clone();
    normalized.version = SYNC_SCHEMA_VERSION;
    write_json_atomic(&sync_state_path(data_dir), &normalized)
}

/// Runs a serialized read-modify-write update on `SyncLocalState`.
fn with_sync_state_mut<R>(
    data_dir: &Path,
    f: impl FnOnce(&mut SyncLocalState) -> R,
) -> Result<R, String> {
    let _guard = lock_sync_state();
    let mut state = load_sync_state_unlocked(data_dir)?;
    let out = f(&mut state);
    save_sync_state_unlocked(data_dir, &state).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Forgets the heads that a device showed over one transport.
pub(crate) fn forget_device_heads(
    data_dir: &Path,
    transport_id: &str,
    device_id: &str,
) -> Result<(), String> {
    with_sync_state_mut(data_dir, |state| {
        state
            .remote_head_cache
            .remove(&cache_key(transport_id, device_id));
    })
}

/// Loads or lazily initializes this device's stable sync identity.
pub fn load_or_create_device_identity(data_dir: &Path) -> io::Result<DeviceIdentity> {
    let _guard = lock_sync_state();
    let path = device_identity_path(data_dir);
    if let Ok(bytes) = fs::read(&path)
        && let Ok(mut identity) = serde_json::from_slice::<DeviceIdentity>(&bytes)
        && valid_id(&identity.device_id)
    {
        let mut changed = false;
        let auto_follow = match identity.custom_name {
            Some(true) => false,
            Some(false) => true,
            None => {
                if is_generic_platform_name(&identity.device_name) {
                    identity.custom_name = Some(false);
                    changed = true;
                    true
                } else {
                    identity.custom_name = Some(true);
                    changed = true;
                    false
                }
            }
        };
        if auto_follow
            && let Some(sys_name) = resolve_system_device_name()
            && sys_name != identity.device_name
        {
            identity.device_name = sys_name;
            changed = true;
        }
        if changed {
            let _ = write_json_atomic(&path, &identity);
        }
        return Ok(identity);
    }
    let identity = DeviceIdentity {
        version: SYNC_SCHEMA_VERSION,
        device_id: new_random_id("dev"),
        device_name: resolve_system_device_name().unwrap_or_else(default_device_name),
        custom_name: Some(false),
        platform: current_platform().into(),
        created_at: library::now(),
    };
    write_json_atomic(&path, &identity)?;
    Ok(identity)
}

/// Updates the human-readable device name shown to peers on conflicts.
pub fn rename_device_identity(data_dir: &Path, new_name: &str) -> Result<DeviceIdentity, String> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_NAME_LEN {
        return Err("device name must be between 1 and 128 bytes".into());
    }
    let _guard = lock_sync_state();
    let path = device_identity_path(data_dir);
    let mut identity = if let Ok(bytes) = fs::read(&path)
        && let Ok(existing) = serde_json::from_slice::<DeviceIdentity>(&bytes)
        && valid_id(&existing.device_id)
    {
        existing
    } else {
        DeviceIdentity {
            version: SYNC_SCHEMA_VERSION,
            device_id: new_random_id("dev"),
            device_name: resolve_system_device_name().unwrap_or_else(default_device_name),
            custom_name: Some(true),
            platform: current_platform().into(),
            created_at: library::now(),
        }
    };
    identity.device_name = trimmed.to_owned();
    identity.custom_name = Some(true);
    write_json_atomic(&path, &identity).map_err(|e| e.to_string())?;
    Ok(identity)
}

pub fn load_sync_state(data_dir: &Path) -> Result<SyncLocalState, String> {
    let _guard = lock_sync_state();
    load_sync_state_unlocked(data_dir)
}

pub fn valid_work_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_WORK_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
}

pub(crate) fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn portable_target(path: &str) -> Result<String, String> {
    if path.starts_with(['/', '\\'])
        || path.contains(':')
        || path
            .split(['/', '\\'])
            .any(|p| p.is_empty() || p.ends_with(['.', ' ']) || p.chars().any(char::is_control))
    {
        return Err("ambiguous remote save path".into());
    }
    saves::sanitize_rel_path(path)
}

fn has_parent_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| seg == "..")
}

/// Sets or clears a manual cross-device work-key override for `game_id`.
pub fn set_work_key_override(
    data_dir: &Path,
    game_id: &str,
    work_key: Option<&str>,
) -> Result<(), String> {
    let cleaned = work_key.map(str::trim).filter(|s| !s.is_empty());
    if let Some(key) = cleaned
        && !valid_work_key(key)
    {
        return Err(format!("invalid work key: {key}"));
    }
    with_sync_state_mut(data_dir, |state| match cleaned {
        Some(key) => {
            state
                .work_key_overrides
                .insert(game_id.to_owned(), key.to_owned());
        }
        None => {
            state.work_key_overrides.remove(game_id);
        }
    })
}

/// Resolves the cross-device work identity for a game:
/// 1. Explicit manual override in `SyncLocalState::work_key_overrides`
/// 2. An identifier of the linked work that another device publishes
/// 3. Linked VNDB identifier (`vndb:<id>`)
/// 4. Main executable SHA-256 fingerprint (`exe:<sha256>`) that another device
///    publishes, so linking a work elsewhere never parts devices in sync
/// 5. Linked work at another source (`bangumi:<id>`, `nextmoe:<id>`)
/// 6. The executable fingerprint
///
/// Never guesses by display title.
pub fn resolve_work_key(
    game: &LibraryGame,
    state: &SyncLocalState,
    own_device: &str,
    game_folder: Option<&Path>,
) -> Option<String> {
    if let Some(explicit) = state.work_key_overrides.get(&game.id)
        && valid_work_key(explicit)
    {
        return Some(explicit.clone());
    }
    let shared = |key: &String| {
        state.remote_head_cache.values().any(|cached| {
            cached.doc.device_id != own_device
                && cached
                    .doc
                    .works
                    .get(key)
                    .is_some_and(|sets| sets.values().any(|head| head.deleted_at.is_none()))
        })
    };
    let mut named = crate::metadata::work_keys(game);
    named.retain(|key| valid_work_key(key));
    if let Some(key) = named.iter().find(|key| shared(key)) {
        return Some(key.clone());
    }
    let named = named.into_iter().next();
    if game.vndb.is_some() && named.is_some() {
        return named;
    }
    let folder = game_folder.unwrap_or_else(|| Path::new(&game.folder));
    if !game.exe.is_empty() {
        let exe_path = folder.join(&game.exe);
        if let Ok(fp) = compute_launch_fingerprint(&exe_path, game.codepage) {
            let key = format!("exe:{}", fp.exe_sha256);
            if valid_work_key(&key) && (named.is_none() || shared(&key)) {
                return Some(key);
            }
        }
    }
    named
}

/// Carries what is known about a set over to a new work key. Which revision
/// descends from which, and what was deleted, does not depend on the key.
fn carry_set_state(state: &mut SyncLocalState, from: &str, to: &str, sync_set_id: &str) {
    let (old, new) = (scope_key(from, sync_set_id), scope_key(to, sync_set_id));
    if let Some(known) = state.set_ancestors.get(&old).cloned() {
        let held = state.set_ancestors.entry(new.clone()).or_default();
        *held = merge_recent_ancestors(held, &HashSet::new(), &[&known], MAX_KNOWN_ANCESTORS);
    }
    if let Some(forked) = state.forked_compat_revs.get(&old).cloned() {
        state
            .forked_compat_revs
            .entry(new)
            .or_default()
            .extend(forked);
    }
    if let Some(deleted) = state.tombstones.get(from).cloned() {
        let held = state.tombstones.entry(to.to_owned()).or_default();
        for (id, at) in deleted {
            let known = held.entry(id.clone()).or_insert(at);
            if *known <= at {
                *known = at;
                if let Some(head) = state.deleted_heads.get(&scope_key(from, &id)).cloned() {
                    state.deleted_heads.insert(scope_key(to, &id), head);
                }
            }
        }
    }
}

/// Returns (and lazily persists) a stable `sync_set_id` for `meta`.
/// The initial save set (either named `"default"` or the first set in `index`
/// when no other set already claims `"default"`) gets canonical `"default"` so
/// legacy renamed default sets still align across devices.
pub fn ensure_sync_set_id(
    data_dir: &Path,
    index: &GameSaveSets,
    meta: &mut SaveSetMeta,
) -> Result<String, String> {
    if let Some(existing) = meta.sync_set_id.as_deref()
        && valid_id(existing)
    {
        return Ok(existing.to_owned());
    }
    let another_claims_default = index.set_ids.iter().any(|id| {
        id != &meta.set_id
            && load_set_meta(data_dir, id)
                .is_some_and(|m| m.sync_set_id.as_deref() == Some(DEFAULT_SET_NAME))
    });
    let is_initial_default = !another_claims_default
        && (meta.name == DEFAULT_SET_NAME
            || index.set_ids.first().map(String::as_str) == Some(meta.set_id.as_str()));
    let id = if is_initial_default {
        DEFAULT_SET_NAME.to_owned()
    } else {
        new_random_id("sset")
    };
    meta.sync_set_id = Some(id.clone());
    save_set_meta(data_dir, meta).map_err(|e| e.to_string())?;
    Ok(id)
}

fn scope_key(work_key: &str, sync_set_id: &str) -> String {
    format!("{work_key}::{sync_set_id}")
}

fn cache_key(transport_id: &str, device_id: &str) -> String {
    format!("{transport_id}::{device_id}")
}

// ---------------------------------------------------------------------------
// Portable wire model (shared across WebDAV, S3, LAN peers & E2EE wrappers)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoEncryptionMeta {
    pub kdf: String,
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub wrapped_master_key_b64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRepoMeta {
    pub version: u32,
    pub repo_id: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<RepoEncryptionMeta>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncRevisionKind {
    Head,
    ManualPinned,
}

/// Immutable, host-path-free snapshot manifest exchanged across devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRevision {
    pub version: u32,
    pub rev_id: String,
    /// Direct causal parent revision IDs (`[parent_rev, ...extra_parents]`).
    #[serde(default)]
    pub parent_revs: Vec<String>,
    /// Bounded transitive causal ancestors `(rev_id, content_digest)` so DAG
    /// checks stay O(1) after local `ActiveHead` pruning and when identical
    /// initial saves advance on one device first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_ancestors: Vec<AncestorRef>,
    pub work_key: String,
    pub sync_set_id: String,
    pub set_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<LaunchFingerprint>,
    pub origin_device_id: String,
    pub origin_device_name: String,
    pub kind: SyncRevisionKind,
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

impl RemoteRevision {
    /// Active heads advertise a digest. A locked manual backup is referenced
    /// only by its revision ID and must still match the work, set and kind.
    pub(crate) fn matches_head(
        &self,
        id: &str,
        work: &str,
        set: &str,
        digest: Option<&str>,
    ) -> bool {
        self.rev_id == id
            && self.work_key == work
            && self.sync_set_id == set
            && match digest {
                Some(d) => self.kind == SyncRevisionKind::Head && self.content_digest == d,
                None => self.kind == SyncRevisionKind::ManualPinned,
            }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSetHead {
    pub sync_set_id: String,
    pub set_name: String,
    #[serde(default)]
    pub name_updated_at: u64,
    pub head_rev: String,
    pub content_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<LaunchFingerprint>,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_revs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
}

// Only player-authored settings travel with a work. Never include keys,
// captured dialogue, activation state or device-specific layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitlePreferences {
    // Local storage uses library IDs. Device heads only use portable work keys.
    games: BTreeMap<String, SharedGame>,
    global: BTreeMap<String, SharedVocabulary>,
}

impl SubtitlePreferences {
    pub(crate) fn merge_push(&mut self, doc: &DeviceHeadsDoc) {
        self.games.retain(|key, _| !doc.works.contains_key(key));
        self.games.extend(doc.subtitles.games.clone());
        if !doc.subtitles.is_empty() || self.games.is_empty() {
            self.global.clone_from(&doc.subtitles.global);
        }
    }

    fn is_empty(&self) -> bool {
        self.games.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SharedGame {
    code: String,
    sources: Vec<String>,
    clean: Vec<String>,
    vocabulary: BTreeMap<String, SharedVocabulary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedSubtitles {
    #[serde(flatten)]
    game: SharedGame,
    global: BTreeMap<String, SharedVocabulary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SharedVocabulary {
    terms: String,
    names: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    inherit: Option<bool>,
    /// When the player last changed or removed each entry, in milliseconds.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    edits: BTreeMap<String, u64>,
}

#[tauri::command]
pub(crate) async fn set_subtitle_sync(
    app: tauri::AppHandle,
    settings: SubtitlePreferences,
) -> Result<(), String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        // Leave room for the save heads in the 4 MiB metadata budget.
        if serde_json::to_vec(&settings)
            .map_err(|e| e.to_string())?
            .len()
            > 1024 * 1024
        {
            return Err("subtitle sync limit exceeded".to_owned());
        }
        with_sync_state_mut(&data_dir, |state| state.subtitles = settings)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Per-device head shard (`devices/<device_id>/heads.json`). Each device writes
/// ONLY its own document, avoiding overwrite races on lock-free remotes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceHeadsDoc {
    pub version: u32,
    #[serde(default, skip_serializing_if = "SubtitlePreferences::is_empty")]
    pub(crate) subtitles: SubtitlePreferences,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) play_history: BTreeMap<String, history::Counters>,
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    /// Monotonically increasing publish sequence number for anti-rollback checks.
    #[serde(default)]
    pub seq: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub works: BTreeMap<String, BTreeMap<String, RemoteSetHead>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadFetchResult {
    NotFound,
    NotModified,
    Fetched {
        doc: Box<DeviceHeadsDoc>,
        etag: Option<String>,
    },
}

/// The state of a device's document that a new one was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen<'a> {
    Absent,
    Tag(&'a str),
    /// The remote has no tags.
    Untagged,
}

impl<'a> Seen<'a> {
    fn of(cached: Option<&'a CachedDeviceHeads>) -> Self {
        match cached {
            None => Self::Absent,
            Some(cached) => cached.etag.as_deref().map_or(Self::Untagged, Self::Tag),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadPut {
    Written(Option<String>),
    /// Another device with the same identity published meanwhile.
    Changed,
}

/// Transport interface implemented by WebDAV, S3, LAN mTLS peers, encrypted
/// wrappers and in-memory test backends.
pub trait SyncTransport: Sync {
    /// Independent read sources in a local planning pass. Never share their
    /// ETags or compare sequence numbers from different repositories.
    fn sources(&self) -> &[&dyn SyncTransport] {
        &[]
    }

    /// A direct peer can publish a choice made over a wider offline inbox.
    fn resolution_inbox(&self) -> Option<Box<dyn SyncTransport>> {
        None
    }

    fn protected(&self) -> bool {
        false
    }
    fn transport_id(&self) -> &str;
    /// The first publication can predate pinning the repository ID.
    fn initial_transport_id(&self) -> &str {
        self.transport_id()
    }
    /// True for read-only local inbox transports that must never record
    /// external publish confirmations or mutate remote head caches for self.
    fn is_local_only(&self) -> bool {
        false
    }
    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String>;
    /// Opens and verifies an already-initialized remote repository (unlocking
    /// any E2EE cipher) without creating a brand-new repository. Used by
    /// conflict and compatibility resolution paths (`HOST-SAVE-10`).
    fn ensure_existing_repo(&self) -> Result<RemoteRepoMeta, String> {
        self.ensure_repo()
    }
    fn list_devices(&self) -> Result<Vec<String>, String>;
    fn get_device_heads(
        &self,
        device_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadFetchResult, String>;
    /// Replaces the document that was read as `seen`, and nothing newer.
    fn put_device_heads(&self, doc: &DeviceHeadsDoc, seen: Seen<'_>) -> Result<HeadPut, String>;
    fn verify_published_blobs(&self, _cas: &CasStore<'_>, _shas: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String>;
    fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String>;
    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String>;
    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String>;
    fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String>;
}

// ---------------------------------------------------------------------------
// Remote validation & immutable local manifest cache
// ---------------------------------------------------------------------------

pub(crate) fn validate_device_heads(
    doc: &DeviceHeadsDoc,
    expected_device_id: &str,
) -> Result<(), String> {
    if doc.version != SYNC_SCHEMA_VERSION {
        return Err(format!(
            "unsupported device heads schema version {}",
            doc.version
        ));
    }
    if doc.device_id != expected_device_id || !valid_id(&doc.device_id) {
        return Err(format!(
            "device heads id mismatch: expected {expected_device_id}, got {}",
            doc.device_id
        ));
    }
    if doc.device_name.len() > MAX_NAME_LEN {
        return Err("remote device name exceeds limit".into());
    }
    for (wk, sets) in &doc.works {
        if !valid_work_key(wk) {
            return Err(format!("invalid work key in device heads: {wk}"));
        }
        for (ssid, head) in sets {
            if !valid_id(ssid) || head.sync_set_id != *ssid {
                return Err(format!("invalid sync_set_id in device heads: {ssid}"));
            }
            if head.set_name.len() > MAX_NAME_LEN {
                return Err(format!("remote set name exceeds limit for {ssid}"));
            }
            if head.pinned_revs.len() > MAX_PINNED_REVS
                || head.pinned_revs.iter().any(|id| !valid_id(id))
            {
                return Err(format!(
                    "invalid pinned_revs list in device heads for {ssid}"
                ));
            }
            // Early tombstones did not identify a head. They carry no deletion authority.
            let unnamed = head.deleted_at.is_some()
                && head.head_rev.is_empty()
                && head.content_digest.is_empty();
            if !unnamed && (!valid_id(&head.head_rev) || !valid_sha256(&head.content_digest)) {
                return Err(format!("invalid head_rev in device heads for {ssid}"));
            }
        }
    }
    Ok(())
}

/// Validates an untrusted `RemoteRevision` structurally and cryptographically.
pub fn validate_remote_revision(rev: &RemoteRevision) -> Result<(), String> {
    if rev.version != SYNC_SCHEMA_VERSION {
        return Err(format!(
            "unsupported remote revision schema version {}",
            rev.version
        ));
    }
    if !valid_id(&rev.rev_id) {
        return Err(format!("invalid remote revision id: {}", rev.rev_id));
    }
    if !valid_work_key(&rev.work_key) {
        return Err(format!("invalid remote work key: {}", rev.work_key));
    }
    if !valid_id(&rev.sync_set_id) {
        return Err(format!("invalid remote sync_set_id: {}", rev.sync_set_id));
    }
    if rev.set_name.len() > MAX_NAME_LEN {
        return Err("remote revision set_name exceeds limit".into());
    }
    if rev.origin_device_name.len() > MAX_NAME_LEN || !valid_id(&rev.origin_device_id) {
        return Err("invalid remote origin device metadata".into());
    }
    if rev.label.as_ref().is_some_and(|l| l.len() > MAX_LABEL_LEN) {
        return Err("remote revision label exceeds limit".into());
    }
    if rev.parent_revs.len() > MAX_PARENT_REVS || rev.parent_revs.iter().any(|p| !valid_id(p)) {
        return Err("invalid remote parent_revs".into());
    }
    if rev.recent_ancestors.len() > MAX_RECENT_ANCESTORS
        || rev
            .recent_ancestors
            .iter()
            .any(|a| !valid_id(&a.rev_id) || !valid_sha256(&a.content_digest))
    {
        return Err("invalid remote recent_ancestors".into());
    }
    let mut parents = HashSet::new();
    let mut ancestors = HashSet::new();
    if rev
        .parent_revs
        .iter()
        .any(|p| p == &rev.rev_id || !parents.insert(p))
        || rev
            .recent_ancestors
            .iter()
            .any(|a| a.rev_id == rev.rev_id || !ancestors.insert(&a.rev_id))
    {
        return Err("invalid repeated or self-referential remote lineage".into());
    }
    let mut total_files = 0usize;
    let mut targets = HashMap::new();
    for group in &rev.groups {
        let path = portable_target(&group.hint.path)?;
        save_sets::validate_portable_location(group.hint.anchor, &path)?;
        for file in &group.files {
            total_files += 1;
            if total_files > MAX_SNAPSHOT_FILES {
                return Err(format!(
                    "remote revision exceeds max file count ({MAX_SNAPSHOT_FILES})"
                ));
            }
            if !valid_sha256(&file.sha256) {
                return Err(format!("invalid remote blob sha256: {}", file.sha256));
            }
            if file.size > save_sets::MAX_BLOB_BYTES as u64 {
                return Err(format!(
                    "remote file {} exceeds single-blob size limit",
                    file.rel
                ));
            }
            let dest_rel = portable_target(&group_file_rel(group, file))?;
            let key = (group.hint.anchor, dest_rel.to_lowercase());
            if targets
                .insert(key, (&file.sha256, file.size))
                .is_some_and(|prev| prev != (&file.sha256, file.size))
            {
                return Err("conflicting remote save targets".into());
            }
            if is_unsafe_import_target(group.hint.anchor, &dest_rel) {
                return Err(format!(
                    "refusing unsafe remote save path {:?}/{dest_rel}",
                    group.hint.anchor
                ));
            }
        }
    }
    if rev.registry_groups.len() > MAX_REG_GROUPS {
        return Err("remote revision exceeds max registry group count".into());
    }
    let mut registry_slots = HashMap::new();
    let mut total_reg_values = 0usize;
    for reg in &rev.registry_groups {
        if reg.hint_key.contains('\0') || !is_safe_save_registry_key(&reg.hint_key) {
            return Err(format!(
                "refusing unsafe remote registry root {}",
                reg.hint_key
            ));
        }
        for (sub_path, vals) in &reg.tree {
            if sub_path.contains('\0') || has_parent_segment(sub_path) {
                return Err("invalid registry subtree".into());
            }
            if !sub_path.is_empty()
                && !is_safe_save_registry_key(&format!("{}\\{sub_path}", reg.hint_key))
            {
                return Err(format!("refusing unsafe remote registry key {sub_path}"));
            }
            for value in vals {
                let key = (
                    reg.hint_key.to_lowercase(),
                    sub_path.to_lowercase(),
                    value.name.to_lowercase(),
                );
                if value.name.contains('\0')
                    || registry_slots
                        .insert(key, (value.kind, &value.data_b64))
                        .is_some_and(|prior| prior != (value.kind, &value.data_b64))
                {
                    return Err("conflicting remote registry targets".into());
                }
            }
            total_reg_values = total_reg_values.saturating_add(vals.len());
            if total_reg_values > MAX_REG_VALUES_PER_REV {
                return Err("remote revision exceeds max registry value count".into());
            }
        }
    }
    let expected_digest = compute_content_digest(&rev.groups, &rev.registry_groups);
    if expected_digest != rev.content_digest {
        return Err(format!(
            "remote revision {} content digest mismatch",
            rev.rev_id
        ));
    }
    Ok(())
}

/// Validates a `RemoteRevision` AND enforces that it belongs to the exact
/// `(expected_work_key, expected_sync_set_id)` scope being synced.
pub fn validate_remote_revision_for_scope(
    rev: &RemoteRevision,
    expected_work_key: &str,
    expected_sync_set_id: &str,
) -> Result<(), String> {
    validate_remote_revision(rev)?;
    if rev.work_key != expected_work_key {
        return Err(format!(
            "remote revision {} belongs to work {}, expected {expected_work_key}",
            rev.rev_id, rev.work_key
        ));
    }
    if rev.sync_set_id != expected_sync_set_id {
        return Err(format!(
            "remote revision {} belongs to set {}, expected {expected_sync_set_id}",
            rev.rev_id, rev.sync_set_id
        ));
    }
    Ok(())
}

fn cached_rev_path(data_dir: &Path, rev_id: &str) -> Result<PathBuf, String> {
    if !valid_id(rev_id) {
        return Err(format!("invalid revision id: {rev_id}"));
    }
    Ok(rev_cache_dir(data_dir).join(format!("{rev_id}.json")))
}

/// Bind a manifest to the advertising head before admitting it to the cache.
/// A restored older cache entry is never authoritative over this observation.
fn fetch_remote_revision_cached(
    data_dir: &Path,
    transport: &dyn SyncTransport,
    rev_id: &str,
    expected_work_key: &str,
    expected_sync_set_id: &str,
    expected_digest: Option<&str>,
) -> Result<Option<RemoteRevision>, String> {
    let cache_path = cached_rev_path(data_dir, rev_id)?;
    let check = |rev: &RemoteRevision| {
        if !rev.matches_head(
            rev_id,
            expected_work_key,
            expected_sync_set_id,
            expected_digest,
        ) {
            return Err("remote revision identity or digest mismatch against peer head".to_owned());
        }
        validate_remote_revision_for_scope(rev, expected_work_key, expected_sync_set_id)
    };
    if let Ok(bytes) = fs::read(&cache_path)
        && let Ok(cached) = serde_json::from_slice::<RemoteRevision>(&bytes)
        && check(&cached).is_ok()
    {
        return Ok(Some(cached));
    }
    let mut failure = None;
    let sources = transport.sources();
    let single = [transport];
    for source in if sources.is_empty() {
        &single[..]
    } else {
        sources
    } {
        match source.get_revision(rev_id) {
            Ok(Some(rev)) => match check(&rev) {
                Ok(()) => {
                    // If another scope already owns the immutable cache key,
                    // use the verified response without replacing that entry.
                    let _ = store_cached_remote_revision(data_dir, &rev);
                    return Ok(Some(rev));
                }
                Err(err) => failure = Some(err),
            },
            Ok(None) => (),
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(None), Err)
}

fn revision_blob_shas(groups: &[SnapshotGroup]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    for g in groups {
        for f in &g.files {
            seen.insert(f.sha256.clone());
        }
    }
    seen.into_iter().collect()
}

fn revision_is_empty(rev: &RemoteRevision) -> bool {
    rev.groups.iter().all(|g| g.files.is_empty()) && rev.registry_groups.is_empty()
}

/// Only executable binary mismatches (`exe_sha256`) represent incompatible save
/// formats; changing display codepage on the same executable is compatible.
fn compat_mismatches(
    local: Option<&LaunchFingerprint>,
    remote: Option<&LaunchFingerprint>,
) -> bool {
    match (local, remote) {
        (Some(a), Some(b)) => a.exe_sha256 != b.exe_sha256,
        _ => false,
    }
}

fn build_remote_set_head(
    sync_set_id: &str,
    meta: &SaveSetMeta,
    head_rev: &str,
    content_digest: &str,
    pinned_revs: Vec<String>,
) -> RemoteSetHead {
    RemoteSetHead {
        sync_set_id: sync_set_id.to_owned(),
        set_name: meta.name.clone(),
        name_updated_at: meta.name_updated_at,
        head_rev: head_rev.to_owned(),
        content_digest: content_digest.to_owned(),
        compat: meta.compat.clone(),
        updated_at: meta.updated_at,
        pinned_revs,
        deleted_at: None,
    }
}

// ---------------------------------------------------------------------------
// Causal DAG & four-state sync planner
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeadCandidate {
    rev_id: String,
    content_digest: String,
    device_id: String,
    device_name: String,
    set_name: String,
    name_updated_at: u64,
    compat: Option<LaunchFingerprint>,
    updated_at: u64,
    is_local: bool,
    pinned_revs: Vec<String>,
}

/// Graph of causal parent/ancestor edges and content digests for one `(work_key, sync_set_id)`.
#[derive(Default)]
struct LineageGraph {
    parents: HashMap<String, Vec<String>>,
    ancestors: HashMap<String, HashSet<String>>,
    ancestor_digests: HashMap<String, HashSet<String>>,
    rev_digest: HashMap<String, String>,
}

impl LineageGraph {
    fn add_local_rev(&mut self, rev: &SaveRevision) {
        self.rev_digest
            .insert(rev.rev_id.clone(), rev.content_digest.clone());
        let entry = self.parents.entry(rev.rev_id.clone()).or_default();
        for p in rev.parent_ids() {
            if !entry.iter().any(|e| e == p) {
                entry.push(p.to_owned());
            }
        }
    }

    fn add_remote_rev(&mut self, rev: &RemoteRevision) {
        self.rev_digest
            .insert(rev.rev_id.clone(), rev.content_digest.clone());
        let entry = self.parents.entry(rev.rev_id.clone()).or_default();
        for p in &rev.parent_revs {
            if !p.is_empty() && !entry.iter().any(|e| e == p) {
                entry.push(p.clone());
            }
        }
        let anc = self.ancestors.entry(rev.rev_id.clone()).or_default();
        let dig = self.ancestor_digests.entry(rev.rev_id.clone()).or_default();
        for a in &rev.recent_ancestors {
            if !a.rev_id.is_empty() {
                anc.insert(a.rev_id.clone());
            }
            if !a.content_digest.is_empty() {
                dig.insert(a.content_digest.clone());
            }
        }
    }

    fn add_chain_ancestors(&mut self, head_rev: &str, known: &[AncestorRef]) {
        let anc = self.ancestors.entry(head_rev.to_owned()).or_default();
        let dig = self
            .ancestor_digests
            .entry(head_rev.to_owned())
            .or_default();
        for a in known {
            if a.rev_id != head_rev && !a.rev_id.is_empty() {
                anc.insert(a.rev_id.clone());
                if !a.content_digest.is_empty() {
                    dig.insert(a.content_digest.clone());
                }
            }
        }
    }

    /// Returns true if `maybe_ancestor` is equal to or a causal ancestor of `descendant`.
    fn is_ancestor(&self, maybe_ancestor: &str, descendant: &str) -> bool {
        if maybe_ancestor == descendant {
            return true;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(descendant.to_owned());
        visited.insert(descendant.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(anc) = self.ancestors.get(&cur)
                && anc.contains(maybe_ancestor)
            {
                return true;
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if p == maybe_ancestor {
                        return true;
                    }
                    if hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }
        false
    }

    fn has_strict_ancestor_digest(&self, descendant: &str, digest: &str) -> bool {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(descendant.to_owned());
        visited.insert(descendant.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(digs) = self.ancestor_digests.get(&cur)
                && digs.contains(digest)
            {
                return true;
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if self.rev_digest.get(p).map(String::as_str) == Some(digest) {
                        return true;
                    }
                    if hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }
        false
    }

    /// Returns true if `cand_a` is causally superseded by `cand_b`, either by
    /// `rev_id` ancestry OR because `cand_b` has a strict causal ancestor whose
    /// `content_digest` equals `cand_a.content_digest` AND the reverse does NOT
    /// hold (so `X -> Y` vs `Y -> X` never mutually annihilates the frontier).
    fn is_superseded_by(&self, cand_a: &HeadCandidate, cand_b: &HeadCandidate) -> bool {
        if cand_a.rev_id == cand_b.rev_id {
            return false;
        }
        if self.is_ancestor(&cand_a.rev_id, &cand_b.rev_id) {
            return true;
        }
        if cand_a.content_digest == cand_b.content_digest {
            return false;
        }
        // A player can copy an old slot back into a tracked directory. Its
        // new revision intentionally repeats an older digest. Only ancestry
        // by ID can supersede that choice, including on a third device.
        if self.has_strict_ancestor_digest(&cand_a.rev_id, &cand_a.content_digest) {
            return false;
        }
        self.has_strict_ancestor_digest(&cand_b.rev_id, &cand_a.content_digest)
            && !self.has_strict_ancestor_digest(&cand_a.rev_id, &cand_b.content_digest)
    }

    /// Finds a recent common ancestor of `a` and `b` if one is reachable.
    fn common_ancestor(&self, a: &str, b: &str) -> Option<String> {
        let mut a_anc = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(a.to_owned());
        a_anc.insert(a.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(anc) = self.ancestors.get(&cur) {
                for x in anc {
                    a_anc.insert(x.clone());
                }
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if hops < MAX_LINEAGE_HOPS && a_anc.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }

        let mut visited = HashSet::new();
        let mut b_queue = VecDeque::new();
        b_queue.push_back(b.to_owned());
        visited.insert(b.to_owned());
        let mut b_hops = 0usize;
        while let Some(cur) = b_queue.pop_front() {
            if a_anc.contains(&cur) {
                return Some(cur);
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if b_hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        b_hops += 1;
                        b_queue.push_back(p.clone());
                    }
                }
            }
            if let Some(anc) = self.ancestors.get(&cur) {
                for x in anc {
                    if a_anc.contains(x) {
                        return Some(x.clone());
                    }
                }
            }
        }
        None
    }
}

/// Lineage for a manifest: the direct parents, then what some device still names
/// as its head, then the rest in the given order, newest first. A device that
/// rests for a long time is so still known to be behind.
fn merge_recent_ancestors(
    direct_parents: &[AncestorRef],
    named: &HashSet<String>,
    older: &[&[AncestorRef]],
    limit: usize,
) -> Vec<AncestorRef> {
    let older = || older.iter().copied().flatten();
    let still_named = older().filter(|item| named.contains(&item.rev_id));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in direct_parents.iter().chain(still_named).chain(older()) {
        if !item.rev_id.is_empty() && seen.insert(item.rev_id.as_str()) {
            out.push(item.clone());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// What a device publishes of a set that is deleted. It names the last save that
/// the deletion covers, as the clocks of two devices prove nothing.
fn deleted_head(
    state: &SyncLocalState,
    work_key: &str,
    ssid: &str,
    deleted_at: u64,
) -> RemoteSetHead {
    let last = state.deleted_heads.get(&scope_key(work_key, ssid)).cloned();
    let (head_rev, content_digest) = last
        .map(|last| (last.rev_id, last.content_digest))
        .unwrap_or_default();
    RemoteSetHead {
        sync_set_id: ssid.to_owned(),
        set_name: String::new(),
        name_updated_at: 0,
        head_rev,
        content_digest,
        compat: None,
        updated_at: deleted_at,
        pinned_revs: Vec::new(),
        deleted_at: Some(deleted_at),
    }
}

/// A deletion that other devices publish.
#[derive(Clone, Debug, Default)]
struct Deletion {
    at: u64,
    /// The last saves that it covers.
    heads: Vec<AncestorRef>,
}

/// Every revision that a known device names as its head of this set.
fn named_heads(state: &SyncLocalState, work_key: &str, sync_set_id: &str) -> HashSet<String> {
    state
        .remote_head_cache
        .values()
        .filter_map(|cached| cached.doc.works.get(work_key)?.get(sync_set_id))
        .map(|head| head.head_rev.clone())
        .collect()
}

/// The lineages of several branches in turns, so that none crowds out another.
fn interleaved<'a>(lineages: impl IntoIterator<Item = &'a [AncestorRef]>) -> Vec<AncestorRef> {
    let lineages: Vec<&[AncestorRef]> = lineages.into_iter().collect();
    (0..MAX_RECENT_ANCESTORS)
        .flat_map(|at| lineages.iter().filter_map(move |lineage| lineage.get(at)))
        .cloned()
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictKind {
    /// Local has unpushed progress that diverged from one or more remote heads.
    LocalVsRemote,
    /// Local has no unpushed progress (behind or fresh), while two or more remote
    /// devices diverged from each other; `KeepLocal` is NOT allowed.
    RemoteDivergence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictLocalBranch {
    pub rev_id: String,
    pub updated_at: u64,
    pub content_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictRemoteBranch {
    pub rev_id: String,
    pub device_id: String,
    pub device_name: String,
    pub updated_at: u64,
    pub content_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<LaunchFingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConflict {
    pub kind: ConflictKind,
    pub work_key: String,
    pub game_id: String,
    /// `Some` when a matching local save set already exists; `None` when a
    /// remote-only named set has divergent remote heads before local creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_set_id: Option<String>,
    pub sync_set_id: String,
    pub set_name: String,
    /// Present only for `LocalVsRemote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<ConflictLocalBranch>,
    /// The local `head_rev` observed when detecting the conflict (used for stale-conflict checks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_local_head_rev: Option<String>,
    /// Competing remote frontier heads (1+ for `LocalVsRemote`, 2+ for `RemoteDivergence`).
    pub remote_branches: Vec<ConflictRemoteBranch>,
    /// Includes dominated, deleted and excess heads without growing the dialog.
    #[serde(default)]
    pub observed_heads: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_ancestor_rev: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictSide {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "choice"
)]
pub enum ConflictResolution {
    /// Keep local save active (valid ONLY for `ConflictKind::LocalVsRemote`).
    KeepLocal,
    /// Apply the chosen remote branch (`rev_id`, or the sole remote branch if omitted).
    UseRemote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev_id: Option<String>,
    },
    /// For `LocalVsRemote`: keep the local save and every remote one as separate
    /// sets, launching with `launch_side`.
    KeepBoth {
        launch_side: ConflictSide,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_rev_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_set_name: Option<String>,
    },
    /// For `RemoteDivergence`: adopt `launch_rev_id` on the main set and fork
    /// every other competing remote branch into its own save set.
    KeepAllRemote {
        launch_rev_id: String,
        #[serde(default)]
        fork_set_names: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatMismatch {
    pub work_key: String,
    pub game_id: String,
    pub local_set_id: String,
    pub sync_set_id: String,
    pub remote_rev_id: String,
    #[serde(default)]
    pub remote_digest: Option<String>,
    pub remote_device_name: String,
    #[serde(default)]
    pub remote_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_compat: Option<LaunchFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_compat: Option<LaunchFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_local_head_rev: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "choice"
)]
pub enum CompatResolution {
    /// Save the incompatible remote revision into a separate save set and keep
    /// the local set untouched (recording `remote_rev_id` as forked so sync does
    /// not stay stuck on this mismatch).
    ForkRemote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_set_name: Option<String>,
    },
    /// Explicitly accept the remote revision into the local set (`PreSync` backup first).
    AcceptIntoSet,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "action"
)]
pub enum SetSyncOutcome {
    UpToDate {
        sync_set_id: String,
        rev_id: Option<String>,
    },
    Pushed {
        sync_set_id: String,
        rev_id: String,
        blobs_uploaded: usize,
    },
    Pulled {
        sync_set_id: String,
        local_set_id: String,
        rev_id: String,
        from_device_name: String,
        blobs_downloaded: usize,
        materialized: bool,
    },
    CreatedLocalSet {
        sync_set_id: String,
        local_set_id: String,
        set_name: String,
        rev_id: String,
        from_device_name: String,
        blobs_downloaded: usize,
    },
    DeletedLocalSet {
        sync_set_id: String,
        local_set_id: String,
    },
    CompatForkRequired(Box<CompatMismatch>),
    Conflict(Box<SyncConflict>),
    Skipped {
        sync_set_id: String,
        reason: String,
    },
}

impl SetSyncOutcome {
    pub fn sync_set_id(&self) -> &str {
        match self {
            Self::UpToDate { sync_set_id, .. }
            | Self::Pushed { sync_set_id, .. }
            | Self::Pulled { sync_set_id, .. }
            | Self::CreatedLocalSet { sync_set_id, .. }
            | Self::DeletedLocalSet { sync_set_id, .. }
            | Self::Skipped { sync_set_id, .. } => sync_set_id,
            Self::CompatForkRequired(mismatch) => &mismatch.sync_set_id,
            Self::Conflict(conflict) => &conflict.sync_set_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportDisposition {
    /// Every set in the game was confirmed synchronized (or skipped only for a
    /// benign local policy such as a temporary set or locked-backup protection).
    Confirmed,
    /// At least one set needs explicit user conflict or compat resolution.
    NeedsResolution,
    /// At least one set failed to sync (or work identity is unresolved) and
    /// MUST stay queued in the Outbox rather than being confirmed as uploaded.
    IncompleteRetryable,
}

fn is_benign_skip_reason(reason: &str) -> bool {
    matches!(
        reason,
        "deleted locally"
            | "temporary save set active; skipped until reverted"
            | "temporary session progress; skipped from auto-push"
            | "cannot delete active or last save set via remote tombstone"
            | "local set has locked backups; kept despite remote tombstone"
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSyncReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<SharedSubtitles>,
    pub game_id: String,
    pub work_key: Option<String>,
    pub outcomes: Vec<SetSyncOutcome>,
    pub head_published: bool,
}

impl GameSyncReport {
    /// Adds what a later pass brought. A set shows what changed it, even when that
    /// pass has nothing new.
    pub(crate) fn add_later(&mut self, later: Self) {
        fn weight(outcome: &SetSyncOutcome) -> u8 {
            match outcome {
                SetSyncOutcome::Conflict(_) | SetSyncOutcome::CompatForkRequired(_) => 4,
                SetSyncOutcome::Pulled { .. }
                | SetSyncOutcome::CreatedLocalSet { .. }
                | SetSyncOutcome::DeletedLocalSet { .. } => 3,
                SetSyncOutcome::Skipped { .. } => 2,
                SetSyncOutcome::Pushed { .. } => 1,
                SetSyncOutcome::UpToDate { .. } => 0,
            }
        }
        self.work_key = later.work_key.or(self.work_key.take());
        self.head_published |= later.head_published;
        self.subtitles.extend(later.subtitles);
        for outcome in later.outcomes {
            match self
                .outcomes
                .iter_mut()
                .find(|known| known.sync_set_id() == outcome.sync_set_id())
            {
                Some(known) if weight(&outcome) >= weight(known) => *known = outcome,
                Some(_) => {}
                None => self.outcomes.push(outcome),
            }
        }
    }

    pub fn disposition(&self) -> ReportDisposition {
        if self.outcomes.iter().any(|o| {
            matches!(
                o,
                SetSyncOutcome::Conflict(_) | SetSyncOutcome::CompatForkRequired(_)
            )
        }) {
            return ReportDisposition::NeedsResolution;
        }
        if self.work_key.is_none() {
            return ReportDisposition::IncompleteRetryable;
        }
        let has_retryable_skip = self.outcomes.iter().any(|o| match o {
            SetSyncOutcome::Skipped { reason, .. } => !is_benign_skip_reason(reason),
            _ => false,
        });
        if has_retryable_skip {
            return ReportDisposition::IncompleteRetryable;
        }
        ReportDisposition::Confirmed
    }

    pub fn has_adopted_remote(&self) -> bool {
        self.outcomes.iter().any(|o| {
            matches!(
                o,
                SetSyncOutcome::Pulled { .. }
                    | SetSyncOutcome::CreatedLocalSet { .. }
                    | SetSyncOutcome::DeletedLocalSet { .. }
            )
        })
    }

    pub fn first_retryable_skip(&self) -> Option<&str> {
        self.outcomes.iter().find_map(|o| match o {
            SetSyncOutcome::Skipped { reason, .. } if !is_benign_skip_reason(reason) => {
                Some(reason.as_str())
            }
            _ => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SetDecision {
    UpToDate,
    PushLocal,
    PullRemote(Box<HeadCandidate>),
    CreateLocal(Box<HeadCandidate>),
    CompatForkRequired(Box<HeadCandidate>),
    LocalVsRemoteConflict {
        local: Box<HeadCandidate>,
        remotes: Vec<HeadCandidate>,
        common_ancestor: Option<String>,
    },
    RemoteDivergenceConflict {
        remotes: Vec<HeadCandidate>,
        common_ancestor: Option<String>,
    },
}

fn decide_set_sync(
    local: Option<&HeadCandidate>,
    remotes: &[HeadCandidate],
    graph: &LineageGraph,
    has_local_meta: bool,
    local_meta_compat: Option<&LaunchFingerprint>,
) -> SetDecision {
    if local.is_none() && remotes.is_empty() {
        return SetDecision::UpToDate;
    }

    let mut all: Vec<HeadCandidate> = Vec::with_capacity(remotes.len() + 1);
    if let Some(l) = local {
        all.push(l.clone());
    }
    for r in remotes {
        if !all.iter().any(|x| x.rev_id == r.rev_id) {
            all.push(r.clone());
        }
    }

    // Prune candidates strictly superseded by another candidate (by rev_id or
    // strictly one-way digest ancestry). Never allow a cycle to empty the frontier.
    let mut frontier: Vec<HeadCandidate> = Vec::new();
    for (i, cand) in all.iter().enumerate() {
        let strictly_dominated = all
            .iter()
            .enumerate()
            .any(|(j, other)| i != j && graph.is_superseded_by(cand, other));
        if !strictly_dominated {
            frontier.push(cand.clone());
        }
    }
    if frontier.is_empty() && !all.is_empty() {
        frontier = all.clone();
    }

    // Collapse distinct revisions with identical content_digest (prefer local).
    let mut dedup_frontier: Vec<HeadCandidate> = Vec::new();
    for cand in frontier {
        if let Some(existing) = dedup_frontier
            .iter_mut()
            .find(|x| x.content_digest == cand.content_digest)
        {
            if cand.is_local && !existing.is_local {
                *existing = cand;
            }
        } else {
            dedup_frontier.push(cand);
        }
    }

    // Case 1: Local has no head yet (either no local set, or fresh empty set).
    let Some(local_cand) = local else {
        if dedup_frontier.len() == 1 {
            let winner = dedup_frontier.into_iter().next().unwrap();
            if has_local_meta {
                if compat_mismatches(local_meta_compat, winner.compat.as_ref()) {
                    return SetDecision::CompatForkRequired(Box::new(winner));
                }
                return SetDecision::PullRemote(Box::new(winner));
            }
            return SetDecision::CreateLocal(Box::new(winner));
        }
        // Multiple incomparable remote heads: NEVER pick by wall clock!
        let common_ancestor = if dedup_frontier.len() >= 2 {
            graph.common_ancestor(&dedup_frontier[0].rev_id, &dedup_frontier[1].rev_id)
        } else {
            None
        };
        return SetDecision::RemoteDivergenceConflict {
            remotes: dedup_frontier,
            common_ancestor,
        };
    };

    // Case 2: Single winning head in frontier.
    if dedup_frontier.len() == 1 {
        let winner = &dedup_frontier[0];
        let winner_strictly_descends_local =
            winner.rev_id != local_cand.rev_id && graph.is_superseded_by(local_cand, winner);
        if winner_strictly_descends_local {
            if winner.content_digest != local_cand.content_digest
                && compat_mismatches(local_cand.compat.as_ref(), winner.compat.as_ref())
            {
                return SetDecision::CompatForkRequired(Box::new(winner.clone()));
            }
            return SetDecision::PullRemote(Box::new(winner.clone()));
        }
        if winner.is_local || winner.content_digest == local_cand.content_digest {
            let all_remotes_match = !remotes.is_empty()
                && remotes.iter().all(|r| {
                    r.rev_id == local_cand.rev_id || r.content_digest == local_cand.content_digest
                });
            if all_remotes_match {
                return SetDecision::UpToDate;
            }
            return SetDecision::PushLocal;
        }
        if compat_mismatches(local_cand.compat.as_ref(), winner.compat.as_ref()) {
            return SetDecision::CompatForkRequired(Box::new(winner.clone()));
        }
        return SetDecision::PullRemote(Box::new(winner.clone()));
    }

    // Case 3: Frontier has >= 2 incomparable distinct-content heads.
    let local_in_frontier = dedup_frontier.iter().any(|c| c.is_local);
    let remote_branches: Vec<HeadCandidate> =
        dedup_frontier.into_iter().filter(|c| !c.is_local).collect();
    if local_in_frontier && !remote_branches.is_empty() {
        let common_ancestor = graph.common_ancestor(&local_cand.rev_id, &remote_branches[0].rev_id);
        SetDecision::LocalVsRemoteConflict {
            local: Box::new(local_cand.clone()),
            remotes: remote_branches,
            common_ancestor,
        }
    } else if remote_branches.len() >= 2 {
        // Local was strictly dominated by remote branches -> RemoteDivergence (NOT LocalVsRemote!).
        let common_ancestor =
            graph.common_ancestor(&remote_branches[0].rev_id, &remote_branches[1].rev_id);
        SetDecision::RemoteDivergenceConflict {
            remotes: remote_branches,
            common_ancestor,
        }
    } else {
        SetDecision::PushLocal
    }
}

// ---------------------------------------------------------------------------
// Remote head fetching & caching (unlocked network helpers)
// ---------------------------------------------------------------------------

/// Runs `each` for every item, at most `limit` at a time, and keeps the order.
pub(crate) fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    limit: usize,
    each: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        while let Some((at, item)) = {
            let at = next.fetch_add(1, Ordering::Relaxed);
            items.get(at).map(|item| (at, item))
        } {
            done.push((at, each(item)));
        }
        done
    };
    let mut done = std::thread::scope(|scope| {
        let others: Vec<_> = (1..limit.min(items.len()))
            .map(|_| scope.spawn(work))
            .collect();
        let mut done = work();
        for other in others {
            done.extend(other.join().expect("a parallel request does not panic"));
        }
        done
    });
    done.sort_by_key(|(at, _)| *at);
    done.into_iter().map(|(_, result)| result).collect()
}

fn fetch_all_device_heads(
    transport: &dyn SyncTransport,
    self_device_id: &str,
    head_cache: &mut BTreeMap<String, CachedDeviceHeads>,
) -> Result<Vec<DeviceHeadsDoc>, String> {
    let mut device_ids = transport.list_devices()?;
    device_ids.retain(|id| id != self_device_id && valid_id(id));
    let tid = transport.transport_id();
    let known = &*head_cache;
    let answers = in_parallel(&device_ids, HEAD_FETCHES, |id| {
        let cached = known.get(&cache_key(tid, id));
        transport.get_device_heads(id, cached.and_then(|c| c.etag.as_deref()))
    });
    let mut docs = Vec::new();
    for (id, answer) in device_ids.iter().zip(answers) {
        let key = cache_key(tid, id);
        let newest = head_cache.get(&key).map_or(0, |cached| cached.doc.seq);
        match answer? {
            HeadFetchResult::Fetched { doc, etag } => {
                validate_device_heads(&doc, id)?;
                if doc.seq < newest {
                    return Err("remote device sequence regressed".into());
                }
                head_cache.insert(key.clone(), CachedDeviceHeads { etag, doc: *doc });
            }
            HeadFetchResult::NotModified if head_cache.contains_key(&key) => (),
            _ => return Err("listed device head is unavailable".into()),
        }
        docs.push(head_cache[&key].doc.clone());
    }
    Ok(docs)
}

fn fetch_self_device_heads(
    transport: &dyn SyncTransport,
    identity: &DeviceIdentity,
    head_cache: &mut BTreeMap<String, CachedDeviceHeads>,
) -> Result<DeviceHeadsDoc, String> {
    let ckey = cache_key(transport.transport_id(), &identity.device_id);
    let cached_doc = head_cache.get(&ckey).map(|c| c.doc.clone());
    let prev_seq = cached_doc.as_ref().map(|d| d.seq).unwrap_or(0);
    let cached_etag = head_cache.get(&ckey).and_then(|c| c.etag.clone());
    match transport.get_device_heads(&identity.device_id, cached_etag.as_deref())? {
        HeadFetchResult::Fetched { doc, etag }
            if validate_device_heads(&doc, &identity.device_id).is_ok() && doc.seq >= prev_seq =>
        {
            let doc = *doc;
            head_cache.insert(
                ckey,
                CachedDeviceHeads {
                    etag,
                    doc: doc.clone(),
                },
            );
            Ok(doc)
        }
        HeadFetchResult::NotModified => {
            if let Some(cached) = cached_doc {
                Ok(cached)
            } else {
                match transport.get_device_heads(&identity.device_id, None)? {
                    HeadFetchResult::Fetched { doc, etag }
                        if validate_device_heads(&doc, &identity.device_id).is_ok() =>
                    {
                        let doc = *doc;
                        head_cache.insert(
                            ckey,
                            CachedDeviceHeads {
                                etag,
                                doc: doc.clone(),
                            },
                        );
                        Ok(doc)
                    }
                    _ => Ok(empty_device_heads(identity)),
                }
            }
        }
        HeadFetchResult::NotFound => {
            // Direct LAN peers serve only their own heads. This entry is the
            // local record of what we have delivered to that peer.
            if let Some(cached) = head_cache.get_mut(&ckey) {
                cached.etag = None;
            }
            Ok(cached_doc.unwrap_or_else(|| empty_device_heads(identity)))
        }
        HeadFetchResult::Fetched { .. } => Err("invalid or regressed self head".into()),
    }
}

fn empty_device_heads(identity: &DeviceIdentity) -> DeviceHeadsDoc {
    DeviceHeadsDoc {
        version: SYNC_SCHEMA_VERSION,
        device_id: identity.device_id.clone(),
        device_name: identity.device_name.clone(),
        platform: identity.platform.clone(),
        seq: 0,
        updated_at: library::now(),
        subtitles: SubtitlePreferences::default(),
        play_history: BTreeMap::new(),
        works: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// Blob & revision transfer helpers (unlocked network & verified CAS I/O)
// ---------------------------------------------------------------------------

struct UploadContext<'a> {
    data_dir: &'a Path,
    transport: &'a dyn SyncTransport,
    identity: &'a DeviceIdentity,
    work_key: &'a str,
    sync_set_id: &'a str,
}

/// The parents that a manifest may name. Those beyond the limit lead its lineage.
fn wire_parents(rev: &SaveRevision) -> Vec<String> {
    rev.parent_ids()
        .into_iter()
        .take(MAX_PARENT_REVS)
        .map(str::to_owned)
        .collect()
}

fn upload_revision_and_blobs(
    ctx: &UploadContext<'_>,
    rev: &SaveRevision,
    meta: &SaveSetMeta,
    recent_ancestors: Vec<AncestorRef>,
    kind: SyncRevisionKind,
) -> Result<usize, String> {
    let cas = CasStore::new(ctx.data_dir);
    let shas = revision_blob_shas(&rev.groups);
    let existing = if shas.is_empty() {
        BTreeSet::new()
    } else {
        ctx.transport.existing_blobs(&shas)?
    };
    let mut uploaded = 0usize;
    for sha in &shas {
        if existing.contains(sha) {
            continue;
        }
        let encoded = cas.get_raw_blob(sha)?;
        ctx.transport.put_blob(sha, &encoded)?;
        uploaded += 1;
    }

    let remote_rev = RemoteRevision {
        version: SYNC_SCHEMA_VERSION,
        rev_id: rev.rev_id.clone(),
        parent_revs: wire_parents(rev),
        recent_ancestors,
        work_key: ctx.work_key.to_owned(),
        sync_set_id: ctx.sync_set_id.to_owned(),
        set_name: meta.name.clone(),
        compat: meta.compat.clone(),
        origin_device_id: rev
            .origin_device_id
            .clone()
            .unwrap_or_else(|| ctx.identity.device_id.clone()),
        origin_device_name: rev
            .origin_device_name
            .clone()
            .unwrap_or_else(|| ctx.identity.device_name.clone()),
        kind,
        label: rev.label.clone(),
        created_at: rev.created_at,
        groups: rev.groups.clone(),
        registry_groups: rev.registry_groups.clone(),
        total_bytes: rev.total_bytes,
        content_digest: rev.content_digest.clone(),
    };
    validate_remote_revision_for_scope(&remote_rev, ctx.work_key, ctx.sync_set_id)?;
    ctx.transport.put_revision(&remote_rev)?;
    Ok(uploaded)
}

pub(crate) fn download_revision_and_blobs(
    data_dir: &Path,
    transport: &dyn SyncTransport,
    rev_id: &str,
    expected_work_key: &str,
    expected_sync_set_id: &str,
    expected_digest: Option<&str>,
) -> Result<(RemoteRevision, usize), String> {
    let remote_rev = fetch_remote_revision_cached(
        data_dir,
        transport,
        rev_id,
        expected_work_key,
        expected_sync_set_id,
        expected_digest,
    )?
    .ok_or_else(|| format!("remote revision not found: {rev_id}"))?;

    let cas = CasStore::new(data_dir);
    let shas = revision_blob_shas(&remote_rev.groups);
    let mut downloaded = 0usize;
    for sha in &shas {
        // Verify local copy integrity so a corrupt local blob is self-healed.
        if cas.has_valid_blob(sha) {
            continue;
        }
        let encoded = transport.get_blob(sha)?;
        cas.put_raw_blob(sha, &encoded)?;
        downloaded += 1;
    }
    Ok((remote_rev, downloaded))
}

fn remote_to_local_revision(remote: &RemoteRevision, local_set_id: &str) -> SaveRevision {
    let parent_rev = remote.parent_revs.first().cloned();
    let extra_parents = if remote.parent_revs.len() > 1 {
        remote.parent_revs[1..].to_vec()
    } else {
        Vec::new()
    };
    let (kind, pinned) = match remote.kind {
        SyncRevisionKind::Head => (RevisionKind::ActiveHead, false),
        SyncRevisionKind::ManualPinned => (RevisionKind::Manual, true),
    };
    SaveRevision {
        version: STORE_VERSION,
        rev_id: remote.rev_id.clone(),
        parent_rev,
        extra_parents,
        set_id: local_set_id.to_owned(),
        kind,
        pinned,
        label: remote.label.clone(),
        origin_device_id: Some(remote.origin_device_id.clone()),
        origin_device_name: Some(remote.origin_device_name.clone()),
        created_at: remote.created_at,
        groups: remote.groups.clone(),
        registry_groups: remote.registry_groups.clone(),
        total_bytes: remote.total_bytes,
        content_digest: remote.content_digest.clone(),
    }
}

fn update_profile_from_remote(meta: &mut SaveSetMeta, remote: &RemoteRevision, now: u64) {
    ensure_groups_in_profile(&mut meta.profile, &remote.groups, now);
    ensure_registry_in_profile(
        &mut meta.profile,
        remote.registry_groups.iter().map(|r| r.hint_key.as_str()),
        now,
    );
    meta.profile.updated_at = now;
}

struct ApplyCtx<'a> {
    game_id: &'a str,
    is_active: bool,
    op: &'a str,
    roots: &'a HostRoots<'a>,
    reg_io: &'a dyn RegistryIo,
}

/// Shared disk-materialization helper used by `PullRemote`, `UseRemote`,
/// and `CompatResolution::AcceptIntoSet`. Caller MUST hold `saves::lock_profiles()`.
fn apply_local_synced_revision(
    ctx: &ApplyCtx<'_>,
    meta: &mut SaveSetMeta,
    local_rev: &SaveRevision,
    remote_rev: &RemoteRevision,
) -> Result<bool, String> {
    let data_dir = ctx.roots.data_dir;
    let now = library::now();
    save_revision(data_dir, local_rev).map_err(|e| e.to_string())?;
    let mut materialized = false;
    if ctx.is_active {
        let mut occupant = meta.clone();
        let mut target_meta = meta.clone();
        update_profile_from_remote(&mut target_meta, remote_rev, now);
        if target_meta.compat.is_none() {
            target_meta.compat = remote_rev.compat.clone();
        }
        let opts = TxOptions {
            op: ctx.op,
            selection: None,
            backup_kind: RevisionKind::PreSync,
            allow_empty_overwrite: false,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &[],
        };
        target_meta.head_rev = Some(local_rev.rev_id.clone());
        target_meta.updated_at = remote_rev.created_at.max(now);
        apply_revision_transactional(
            ctx.game_id,
            &mut occupant,
            &target_meta,
            local_rev,
            ctx.roots,
            ctx.reg_io,
            &opts,
            || {
                save_set_meta(data_dir, &target_meta).map_err(|e| e.to_string())?;
                sync_legacy_profile_mirror(data_dir, ctx.game_id, &target_meta.profile);
                record_set_slots_in_ledger(data_dir, &target_meta, ctx.roots);
                Ok(())
            },
        )?;
        *meta = target_meta;
        materialized = true;
    } else {
        update_profile_from_remote(meta, remote_rev, now);
        if meta.compat.is_none() {
            meta.compat = remote_rev.compat.clone();
        }
        meta.head_rev = Some(local_rev.rev_id.clone());
        meta.updated_at = remote_rev.created_at.max(now);
        save_set_meta(data_dir, meta).map_err(|e| e.to_string())?;
    }
    Ok(materialized)
}

fn collect_parent_refs(data_dir: &Path, set_id: &str, rev: &SaveRevision) -> Vec<AncestorRef> {
    rev.parent_ids()
        .into_iter()
        .filter_map(|pid| {
            load_revision(data_dir, set_id, pid).map(|p| AncestorRef {
                rev_id: p.rev_id,
                content_digest: p.content_digest,
            })
        })
        .collect()
}

/// Records what `head_ref` descends from and returns it for the manifest.
/// `newer` holds lineage that is newer than what this device knows already.
fn record_lineage_in_state(
    state: &mut SyncLocalState,
    work_key: &str,
    sync_set_id: &str,
    head_ref: AncestorRef,
    direct_parents: &[AncestorRef],
    newer: &[AncestorRef],
) -> Vec<AncestorRef> {
    let key = scope_key(work_key, sync_set_id);
    let existing = state.set_ancestors.remove(&key).unwrap_or_default();
    let named = named_heads(state, work_key, sync_set_id);
    let limit = MAX_KNOWN_ANCESTORS;
    let mut merged = merge_recent_ancestors(direct_parents, &named, &[newer, &existing], limit);
    merged.retain(|item| item.rev_id != head_ref.rev_id);
    let mut stored = vec![head_ref];
    stored.extend(merged.iter().cloned());
    state.set_ancestors.insert(key, stored);
    merged.truncate(MAX_RECENT_ANCESTORS);
    merged
}

fn upload_pinned_backups(
    ctx: &UploadContext<'_>,
    meta: &SaveSetMeta,
    pinned_revs: &[SaveRevision],
    already_published: &mut BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let mut pinned_ids = Vec::new();
    for rev in listed_backups(pinned_revs) {
        if !already_published.contains(&rev.rev_id) {
            let _ = upload_revision_and_blobs(
                ctx,
                rev,
                meta,
                Vec::new(),
                SyncRevisionKind::ManualPinned,
            )?;
            already_published.insert(rev.rev_id.clone());
        }
        pinned_ids.push(rev.rev_id.clone());
    }
    Ok(pinned_ids)
}

fn download_pinned_backups(
    data_dir: &Path,
    transport: &dyn SyncTransport,
    local_set_id: &str,
    pinned_revs: &[String],
    expected_work_key: &str,
    expected_sync_set_id: &str,
) -> Result<Vec<SaveRevision>, String> {
    let mut fetched = Vec::new();
    if pinned_revs.is_empty() {
        return Ok(fetched);
    }
    let state = load_sync_state(data_dir)?;
    for rev_id in pinned_revs {
        let local_id = migration::local_id(&state, local_set_id, rev_id);
        if !valid_id(rev_id) || load_revision(data_dir, local_set_id, local_id).is_some() {
            continue;
        }
        let (remote_rev, _) = download_revision_and_blobs(
            data_dir,
            transport,
            rev_id,
            expected_work_key,
            expected_sync_set_id,
            None,
        )?;
        if remote_rev.kind != SyncRevisionKind::ManualPinned {
            continue;
        }
        fetched.push(remote_to_local_revision(&remote_rev, local_set_id));
    }
    Ok(fetched)
}

// ---------------------------------------------------------------------------
// Phase 1: Locked local snapshot & planning input collection
// ---------------------------------------------------------------------------

fn path_has_any_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.is_file() {
        return true;
    }
    if meta.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            if path_has_any_file(&entry.path()) {
                return true;
            }
        }
    }
    false
}

/// Captures the live active save set into CAS if it changed on disk, tagging
/// any newly created snapshot with this device's identity. Caller MUST hold
/// `saves::lock_profiles()`.
pub(crate) fn refresh_active_local_head(
    game: &LibraryGame,
    index: &GameSaveSets,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    identity: &DeviceIdentity,
) -> Result<(), String> {
    if index.temporary_revert_to.is_some() {
        return Ok(());
    }
    if load_pending_tx(roots.data_dir, &game.id).is_some() {
        return Ok(());
    }
    let Some(mut meta) = load_set_meta(roots.data_dir, &index.active_set_id) else {
        return Ok(());
    };
    let has_tracked = meta.profile.locations.iter().any(|l| l.enabled)
        || meta
            .profile
            .registry_keys
            .iter()
            .any(|r| r.enabled && !r.shared_conflict);
    if !has_tracked {
        return Ok(());
    }
    #[cfg(windows)]
    if crate::saves::windows::native(roots.drive_c) {
        if crate::game_windows::game_running(game).map_err(|e| e.to_string())? {
            return Err("A game or file operation is already running.".into());
        }
        crate::save_sets::check_native_head(&mut meta, roots)?;
    }
    // Guard against unplugged external drives or revoked storage permissions:
    // never capture an empty or partial snapshot when the game directory itself
    // is inaccessible.
    let tracks_game_dir = meta
        .profile
        .locations
        .iter()
        .any(|l| l.enabled && l.anchor == saves::Anchor::GameDir);
    if tracks_game_dir && !roots.game_folder.is_dir() {
        return Err("game folder is currently unavailable".into());
    }
    let prev_head = meta.head_rev.clone();
    if prev_head.is_none() {
        let mut has_live_data = false;
        for loc in meta.profile.locations.iter().filter(|l| l.enabled) {
            if let Some(host_p) = saves::resolve_host_path(
                loc.anchor,
                &loc.path,
                roots.game_folder,
                roots.drive_c,
                roots.program_files,
            ) && path_has_any_file(&host_p)
            {
                has_live_data = true;
                break;
            }
        }
        if !has_live_data {
            let reg_keys: Vec<String> = meta
                .profile
                .registry_keys
                .iter()
                .filter(|r| r.enabled && !r.shared_conflict)
                .map(|r| r.path.clone())
                .collect();
            if !reg_keys.is_empty()
                && let Ok(trees) = reg_io.export_trees(&reg_keys)
                && trees.values().any(|t| !t.is_empty())
            {
                has_live_data = true;
            }
        }
        if !has_live_data {
            return Ok(());
        }
    }
    let mut rev = capture_live_snapshot(
        &mut meta,
        roots,
        reg_io,
        RevisionKind::ActiveHead,
        None,
        false,
        &[],
        &[],
    )?;
    if Some(rev.rev_id.as_str()) != prev_head.as_deref() {
        if rev.origin_device_id.is_none() {
            rev.origin_device_id = Some(identity.device_id.clone());
            rev.origin_device_name = Some(identity.device_name.clone());
            save_revision(roots.data_dir, &rev).map_err(|e| e.to_string())?;
        }
        if meta.suppressed_push_rev.is_some() {
            meta.suppressed_push_rev = None;
            save_set_meta(roots.data_dir, &meta).map_err(|e| e.to_string())?;
        }
        if meta.compat.is_none() && !roots.exe.is_empty() {
            let exe_path = roots.game_folder.join(roots.exe);
            if let Ok(fp) = compute_launch_fingerprint(&exe_path, roots.codepage) {
                meta.compat = Some(fp);
                save_set_meta(roots.data_dir, &meta).map_err(|e| e.to_string())?;
            }
        }
        bump_local_head_seq(roots.data_dir);
    }
    Ok(())
}

struct LocalSetSnapshot {
    meta: SaveSetMeta,
    is_active: bool,
    head_rev: Option<SaveRevision>,
    all_revs: Vec<SaveRevision>,
    pinned_revs: Vec<SaveRevision>,
    parent_refs: Vec<AncestorRef>,
}

struct Phase1Snapshot {
    identity: DeviceIdentity,
    work_key: String,
    /// Keys this game used until now.
    has_pending_tx: bool,
    is_temporary_active: bool,
    local_sets: BTreeMap<String, LocalSetSnapshot>,
    state_snapshot: SyncLocalState,
}

fn phase1_collect_local(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
) -> Result<Option<Phase1Snapshot>, String> {
    let data_dir = roots.data_dir;
    let _profiles_guard = saves::lock_profiles();
    if is_game_running() {
        return Err("cannot sync saves while a game is running".into());
    }
    let identity = load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    let mut state_snapshot = load_sync_state(data_dir)?;

    let Some(work_key) = resolve_work_key(
        game,
        &state_snapshot,
        &identity.device_id,
        Some(roots.game_folder),
    ) else {
        return Ok(None);
    };
    let index =
        ensure_game_sets(data_dir, &game.id, Some(work_key.clone())).map_err(|e| e.to_string())?;
    refresh_active_local_head(game, &index, roots, reg_io, &identity)?;

    let has_pending_tx = load_pending_tx(data_dir, &game.id).is_some();
    let is_temporary_active = index.temporary_revert_to.is_some();

    let live_compat =
        compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage).ok();
    let mut local_sets = BTreeMap::new();
    for set_id in &index.set_ids {
        let Some(mut meta) = load_set_meta(data_dir, set_id) else {
            continue;
        };
        if meta.work_key.as_deref() != Some(work_key.as_str()) {
            if let Some(former) = meta.work_key.replace(work_key.clone()) {
                let ssid = ensure_sync_set_id(data_dir, &index, &mut meta)?;
                migration::rebind(data_dir, &mut meta)?;
                let previous = list_set_revisions(data_dir, &meta.set_id);
                with_sync_state_mut(data_dir, |state| {
                    migration::begin(state, &game.id, &identity.device_id, &former, &work_key);
                    migration::rebind_pins(state, &meta.set_id, &work_key, &previous);
                    state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
                    carry_set_state(state, &former, &work_key, &ssid);
                    state_snapshot = state.clone();
                })?;
            }
            save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
        }
        // Always validate the active set against the currently installed launch
        // executable so swapping game builds/patches never bypasses compat checks.
        if meta.set_id == index.active_set_id
            && let Some(ref fp) = live_compat
        {
            meta.compat = Some(fp.clone());
        }
        let ssid = ensure_sync_set_id(data_dir, &index, &mut meta)?;
        let all_revs = list_set_revisions(data_dir, &meta.set_id);
        let head_rev = meta
            .head_rev
            .as_deref()
            .and_then(|id| load_revision(data_dir, &meta.set_id, id));
        let parent_refs = head_rev
            .as_ref()
            .map(|r| collect_parent_refs(data_dir, &meta.set_id, r))
            .unwrap_or_default();
        let pinned_revs = all_revs
            .iter()
            .filter(|r| r.kind == RevisionKind::Manual && r.pinned)
            .cloned()
            .map(|rev| migration::portable_pin(&state_snapshot, rev))
            .collect();
        local_sets.insert(
            ssid,
            LocalSetSnapshot {
                is_active: meta.set_id == index.active_set_id,
                meta,
                head_rev,
                all_revs,
                pinned_revs,
                parent_refs,
            },
        );
    }

    Ok(Some(Phase1Snapshot {
        identity,
        work_key,
        has_pending_tx,
        is_temporary_active,
        local_sets,
        state_snapshot,
    }))
}

// ---------------------------------------------------------------------------
// Phase 2 (unlocked network) & Phase 3 (locked commit)
// ---------------------------------------------------------------------------

enum StagedSetCommit {
    AlreadyDone(SetSyncOutcome),
    AdoptEqualDigest {
        sync_set_id: String,
        local_set_id: String,
        expected_head_rev: Option<String>,
        remote_rev: Box<RemoteRevision>,
        remote_pinned_ids: Vec<String>,
        new_name: Option<(String, u64)>,
    },
    ApplyRenameOnly {
        sync_set_id: String,
        local_set_id: String,
        new_name: String,
        name_updated_at: u64,
        rev_id: Option<String>,
    },
    ApplyPull {
        sync_set_id: String,
        local_set_id: String,
        expected_head_rev: Option<String>,
        from_device_name: String,
        remote_rev: Box<RemoteRevision>,
        remote_name: String,
        remote_name_updated_at: u64,
        remote_pinned_ids: Vec<String>,
        pinned_local_revs: Vec<SaveRevision>,
        blobs_downloaded: usize,
    },
    CreateLocalSet {
        sync_set_id: String,
        from_device_name: String,
        remote_rev: Box<RemoteRevision>,
        remote_name: String,
        remote_name_updated_at: u64,
        remote_pinned_ids: Vec<String>,
        pinned_local_revs: Vec<SaveRevision>,
        blobs_downloaded: usize,
    },
    DeleteLocalSet {
        sync_set_id: String,
        local_set_id: String,
        expected_head_rev: String,
        evidence: AncestorRef,
        deleted_at: u64,
    },
}

fn best_remote_rename(
    local_meta: &SaveSetMeta,
    remote_cands: &[HeadCandidate],
    ssid: &str,
) -> Option<(String, u64)> {
    if ssid == DEFAULT_SET_NAME {
        return None;
    }
    remote_cands
        .iter()
        .filter(|r| {
            !r.set_name.trim().is_empty()
                && r.name_updated_at > local_meta.name_updated_at
                && r.set_name != local_meta.name
        })
        .max_by_key(|r| r.name_updated_at)
        .map(|r| (r.set_name.clone(), r.name_updated_at))
}

fn to_conflict_remote_branch(c: &HeadCandidate) -> ConflictRemoteBranch {
    ConflictRemoteBranch {
        rev_id: c.rev_id.clone(),
        device_id: c.device_id.clone(),
        device_name: c.device_name.clone(),
        updated_at: c.updated_at,
        content_digest: c.content_digest.clone(),
        compat: c.compat.clone(),
    }
}

/// The branches that the player chooses from, the newest first.
fn conflict_branches(remotes: &[HeadCandidate]) -> Vec<ConflictRemoteBranch> {
    let mut branches: Vec<_> = remotes.iter().map(to_conflict_remote_branch).collect();
    branches.sort_by_key(|branch| std::cmp::Reverse(branch.updated_at));
    branches.truncate(MAX_CONFLICT_BRANCHES);
    branches
}

/// The locked backups that a device lists, the newest first. Others refuse a
/// document that lists too many.
fn listed_backups(pinned: &[SaveRevision]) -> impl Iterator<Item = &SaveRevision> {
    pinned.iter().take(MAX_PINNED_REVS)
}

/// Whether the heads document says all that this device has of a set.
fn is_published(doc: &DeviceHeadsDoc, work_key: &str, ssid: &str, snap: &LocalSetSnapshot) -> bool {
    let head = doc.works.get(work_key).and_then(|sets| sets.get(ssid));
    head.is_some_and(|head| {
        snap.head_rev
            .as_ref()
            .is_some_and(|rev| rev.rev_id == head.head_rev)
            && head.set_name == snap.meta.name
            && head.name_updated_at == snap.meta.name_updated_at
            && listed_backups(&snap.pinned_revs)
                .map(|rev| &rev.rev_id)
                .eq(&head.pinned_revs)
    })
}

/// Processes ONE save set during Phase 2 (unlocked network & verified CAS I/O).
#[allow(clippy::too_many_arguments)]
fn phase2_process_one_set(
    data_dir: &Path,
    game_id: &str,
    work_key: &str,
    ssid: &str,
    local_snap: Option<&LocalSetSnapshot>,
    remote_cands: &[HeadCandidate],
    remote_deletion: Option<&Deletion>,
    has_pending_tx: bool,
    is_temporary_active: bool,
    identity: &DeviceIdentity,
    transport: &dyn SyncTransport,
    working_state: &mut SyncLocalState,
    self_doc: &mut DeviceHeadsDoc,
    dirty_self_doc: &mut bool,
) -> Result<StagedSetCommit, String> {
    if local_snap.is_some_and(|s| s.is_active) && is_temporary_active {
        return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
            sync_set_id: ssid.to_owned(),
            reason: "temporary save set active; skipped until reverted".into(),
        }));
    }
    // Temporary one-shot session progress that was reverted on exit MUST NOT
    // auto-push until the player permanently uses or advances the set (`HOST-SAVE-8`).
    if let Some(snap) = local_snap
        && let (Some(head), Some(suppressed)) = (
            snap.head_rev.as_ref(),
            snap.meta.suppressed_push_rev.as_deref(),
        )
        && head.rev_id == suppressed
    {
        return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
            sync_set_id: ssid.to_owned(),
            reason: "temporary session progress; skipped from auto-push".into(),
        }));
    }

    // Remote tombstone propagation for non-default inactive sets without locked
    // backups, interrupted transactions, or unpublished offline local progress.
    let has_unpublished_local_progress = local_snap
        .and_then(|snap| snap.head_rev.as_ref())
        .is_some_and(|local_rev| {
            self_doc
                .works
                .get(work_key)
                .and_then(|w| w.get(ssid))
                .is_none_or(|published| {
                    published.head_rev != local_rev.rev_id
                        && published.content_digest != local_rev.content_digest
                })
        });
    let scope = scope_key(work_key, ssid);
    let local_tombstone = working_state
        .tombstones
        .get(work_key)
        .and_then(|m| m.get(ssid))
        .copied();
    let remote_tombstone = remote_deletion.map(|deletion| deletion.at);
    let mut covered = remote_deletion.map(|d| d.heads.clone()).unwrap_or_default();
    if local_snap.is_none()
        && let Some(last) = working_state.deleted_heads.get(&scope)
    {
        covered.push(last.clone());
    }
    if ssid != DEFAULT_SET_NAME
        && let Some(del_at) = remote_tombstone.or(local_tombstone)
        && deletion::covers(data_dir, transport, work_key, ssid, &covered, remote_cands)
    {
        if let Some(snap) = local_snap {
            // Only an exact, published local head can be removed by another device.
            if !has_pending_tx
                && !snap.is_active
                && snap.pinned_revs.is_empty()
                && !has_unpublished_local_progress
                && let Some(rev) = &snap.head_rev
                && let Some(evidence) = covered
                    .iter()
                    .find(|h| h.rev_id == rev.rev_id && h.content_digest == rev.content_digest)
            {
                return Ok(StagedSetCommit::DeleteLocalSet {
                    sync_set_id: ssid.to_owned(),
                    local_set_id: snap.meta.set_id.clone(),
                    expected_head_rev: rev.rev_id.clone(),
                    evidence: evidence.clone(),
                    deleted_at: del_at,
                });
            }
        } else {
            let del_at = local_tombstone.unwrap_or(del_at);
            if let Some(head) = covered.first() {
                working_state
                    .deleted_heads
                    .entry(scope)
                    .or_insert_with(|| head.clone());
            }
            working_state
                .tombstones
                .entry(work_key.to_owned())
                .or_default()
                .insert(ssid.to_owned(), del_at);
            let published_tombstone = self_doc
                .works
                .get(work_key)
                .and_then(|w| w.get(ssid))
                .is_some_and(|h| h.deleted_at == Some(del_at));
            if !published_tombstone {
                self_doc
                    .works
                    .entry(work_key.to_owned())
                    .or_default()
                    .insert(
                        ssid.to_owned(),
                        deleted_head(working_state, work_key, ssid, del_at),
                    );
                *dirty_self_doc = true;
            }
            return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::UpToDate {
                sync_set_id: ssid.to_owned(),
                rev_id: None,
            }));
        }
    }

    // Filter out incompatible remote revisions the player already forked away.
    let forked_ignored = working_state
        .forked_compat_revs
        .get(&scope_key(work_key, ssid));
    let active_remote_cands: Vec<HeadCandidate> = remote_cands
        .iter()
        .filter(|r| !forked_ignored.is_some_and(|set| set.contains(&r.rev_id)))
        .cloned()
        .collect();

    // Build causal lineage graph for this set.
    let mut graph = LineageGraph::default();
    let mut local_cand: Option<HeadCandidate> = None;

    if let Some(snap) = local_snap {
        for rev in &snap.all_revs {
            graph.add_local_rev(rev);
        }
        if let Some(ref head_rev) = snap.head_rev {
            if let Some(known) = working_state.set_ancestors.get(&scope_key(work_key, ssid)) {
                graph.add_chain_ancestors(&head_rev.rev_id, known);
            }
            local_cand = Some(HeadCandidate {
                rev_id: head_rev.rev_id.clone(),
                content_digest: head_rev.content_digest.clone(),
                device_id: identity.device_id.clone(),
                device_name: identity.device_name.clone(),
                set_name: snap.meta.name.clone(),
                name_updated_at: snap.meta.name_updated_at,
                compat: snap.meta.compat.clone(),
                updated_at: snap.meta.updated_at,
                is_local: true,
                pinned_revs: Vec::new(),
            });
        }
    }

    // Fetch remote revision manifests (from cache or remote); bad/cross-scope
    // manifests are isolated per-candidate instead of aborting the whole game.
    // What this device's own save came from needs none.
    let all_behind = local_cand.as_ref().is_some_and(|l| {
        active_remote_cands
            .iter()
            .all(|rc| graph.is_ancestor(&rc.rev_id, &l.rev_id))
    });
    let mut valid_remote_cands: Vec<HeadCandidate> = Vec::new();
    let mut invalid_reasons: Vec<String> = Vec::new();
    let mut observed = HashMap::new();
    if let Some(local) = &local_cand {
        observed.insert(local.rev_id.clone(), local.content_digest.clone());
    }
    for rc in active_remote_cands {
        if observed
            .insert(rc.rev_id.clone(), rc.content_digest.clone())
            .is_some_and(|old| old != rc.content_digest)
        {
            return Err("different content under the same revision ID".into());
        }
        if all_behind || local_cand.as_ref().is_some_and(|l| l.rev_id == rc.rev_id) {
            valid_remote_cands.push(rc);
            continue;
        }
        match fetch_remote_revision_cached(
            data_dir,
            transport,
            &rc.rev_id,
            work_key,
            ssid,
            Some(&rc.content_digest),
        ) {
            Ok(Some(rrev)) => {
                graph.add_remote_rev(&rrev);
                valid_remote_cands.push(rc);
            }
            Ok(None) => {
                invalid_reasons.push(format!("missing remote revision {}", rc.rev_id));
            }
            Err(err) => {
                invalid_reasons.push(err);
            }
        }
    }
    if !invalid_reasons.is_empty() {
        return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
            sync_set_id: ssid.to_owned(),
            reason: invalid_reasons.join("; "),
        }));
    }

    let decision = decide_set_sync(
        local_cand.as_ref(),
        &valid_remote_cands,
        &graph,
        local_snap.is_some(),
        local_snap.and_then(|s| s.meta.compat.as_ref()),
    );

    let tid = transport.transport_id().to_owned();

    if matches!(decision, SetDecision::UpToDate | SetDecision::PushLocal)
        && let Some(snap) = local_snap
        && (transport.is_local_only() || is_published(self_doc, work_key, ssid, snap))
        && let Some(head) = &snap.head_rev
    {
        let shas: BTreeSet<_> = std::iter::once(head)
            .chain(listed_backups(&snap.pinned_revs))
            .flat_map(|rev| revision_blob_shas(&rev.groups))
            .collect();
        transport.verify_published_blobs(
            &CasStore::new(data_dir),
            &shas.into_iter().collect::<Vec<_>>(),
        )?;
    }
    match decision {
        SetDecision::UpToDate => {
            if let (Some(snap), Some(l_cand)) = (local_snap, local_cand.as_ref()) {
                let rename_from_remote = best_remote_rename(&snap.meta, &valid_remote_cands, ssid);
                let matching_remote = valid_remote_cands
                    .iter()
                    .filter(|r| {
                        r.content_digest == l_cand.content_digest
                            && r.rev_id != l_cand.rev_id
                            && !graph.is_ancestor(&r.rev_id, &l_cand.rev_id)
                            && r.rev_id < l_cand.rev_id
                    })
                    .min_by(|a, b| a.rev_id.cmp(&b.rev_id))
                    .cloned();
                if let Some(rc) = matching_remote
                    && let Some(rrev) = fetch_remote_revision_cached(
                        data_dir,
                        transport,
                        &rc.rev_id,
                        work_key,
                        ssid,
                        Some(&rc.content_digest),
                    )?
                {
                    return Ok(StagedSetCommit::AdoptEqualDigest {
                        sync_set_id: ssid.to_owned(),
                        local_set_id: snap.meta.set_id.clone(),
                        expected_head_rev: snap.meta.head_rev.clone(),
                        remote_rev: Box::new(rrev),
                        remote_pinned_ids: rc.pinned_revs,
                        new_name: rename_from_remote,
                    });
                }
                if let Some((new_name, name_ts)) = rename_from_remote {
                    return Ok(StagedSetCommit::ApplyRenameOnly {
                        sync_set_id: ssid.to_owned(),
                        local_set_id: snap.meta.set_id.clone(),
                        new_name,
                        name_updated_at: name_ts,
                        rev_id: Some(l_cand.rev_id.clone()),
                    });
                }
                if !is_published(self_doc, work_key, ssid, snap)
                    && let Some(ref head_rev) = snap.head_rev
                {
                    let recent = record_lineage_in_state(
                        working_state,
                        work_key,
                        ssid,
                        AncestorRef {
                            rev_id: head_rev.rev_id.clone(),
                            content_digest: head_rev.content_digest.clone(),
                        },
                        &snap.parent_refs,
                        &[],
                    );
                    let ctx = UploadContext {
                        data_dir,
                        transport,
                        identity,
                        work_key,
                        sync_set_id: ssid,
                    };
                    let _ = upload_revision_and_blobs(
                        &ctx,
                        head_rev,
                        &snap.meta,
                        recent,
                        SyncRevisionKind::Head,
                    )?;
                    let pub_pinned = working_state.published_pinned_revs.entry(tid).or_default();
                    let pinned_ids =
                        upload_pinned_backups(&ctx, &snap.meta, &snap.pinned_revs, pub_pinned)?;
                    self_doc
                        .works
                        .entry(work_key.to_owned())
                        .or_default()
                        .insert(
                            ssid.to_owned(),
                            build_remote_set_head(
                                ssid,
                                &snap.meta,
                                &head_rev.rev_id,
                                &head_rev.content_digest,
                                pinned_ids,
                            ),
                        );
                    *dirty_self_doc = true;
                }
            }
            Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::UpToDate {
                sync_set_id: ssid.to_owned(),
                rev_id: local_cand.map(|c| c.rev_id),
            }))
        }

        SetDecision::PushLocal => {
            let snap = local_snap.expect("PushLocal requires local snapshot");
            let head_rev = snap
                .head_rev
                .as_ref()
                .expect("PushLocal requires local head");
            let rename_from_remote = best_remote_rename(&snap.meta, &valid_remote_cands, ssid);
            if is_published(self_doc, work_key, ssid, snap) {
                if let Some((new_name, name_ts)) = rename_from_remote {
                    return Ok(StagedSetCommit::ApplyRenameOnly {
                        sync_set_id: ssid.to_owned(),
                        local_set_id: snap.meta.set_id.clone(),
                        new_name,
                        name_updated_at: name_ts,
                        rev_id: Some(head_rev.rev_id.clone()),
                    });
                }
                return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::UpToDate {
                    sync_set_id: ssid.to_owned(),
                    rev_id: Some(head_rev.rev_id.clone()),
                }));
            }

            let recent = record_lineage_in_state(
                working_state,
                work_key,
                ssid,
                AncestorRef {
                    rev_id: head_rev.rev_id.clone(),
                    content_digest: head_rev.content_digest.clone(),
                },
                &snap.parent_refs,
                &[],
            );
            let ctx = UploadContext {
                data_dir,
                transport,
                identity,
                work_key,
                sync_set_id: ssid,
            };
            let blobs_uploaded = upload_revision_and_blobs(
                &ctx,
                head_rev,
                &snap.meta,
                recent,
                SyncRevisionKind::Head,
            )?;
            let pub_pinned = working_state.published_pinned_revs.entry(tid).or_default();
            let pinned_ids =
                upload_pinned_backups(&ctx, &snap.meta, &snap.pinned_revs, pub_pinned)?;
            self_doc
                .works
                .entry(work_key.to_owned())
                .or_default()
                .insert(
                    ssid.to_owned(),
                    build_remote_set_head(
                        ssid,
                        &snap.meta,
                        &head_rev.rev_id,
                        &head_rev.content_digest,
                        pinned_ids,
                    ),
                );
            *dirty_self_doc = true;
            Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Pushed {
                sync_set_id: ssid.to_owned(),
                rev_id: head_rev.rev_id.clone(),
                blobs_uploaded,
            }))
        }

        SetDecision::PullRemote(remote_cand) => {
            if has_pending_tx {
                return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
                    sync_set_id: ssid.to_owned(),
                    reason: "game has an interrupted save transaction; recover it first".into(),
                }));
            }
            let snap = local_snap.expect("PullRemote requires local snapshot");
            let (remote_rev, blobs_downloaded) = download_revision_and_blobs(
                data_dir,
                transport,
                &remote_cand.rev_id,
                work_key,
                ssid,
                Some(&remote_cand.content_digest),
            )?;

            let local_non_empty = snap
                .head_rev
                .as_ref()
                .is_some_and(|r| revision_file_count(r) > 0 || !r.registry_groups.is_empty());
            if local_non_empty && revision_is_empty(&remote_rev) {
                return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
                    sync_set_id: ssid.to_owned(),
                    reason:
                        "refusing to overwrite non-empty local saves with empty remote revision"
                            .into(),
                }));
            }

            let pinned_local_revs = download_pinned_backups(
                data_dir,
                transport,
                &snap.meta.set_id,
                &remote_cand.pinned_revs,
                work_key,
                ssid,
            )?;

            Ok(StagedSetCommit::ApplyPull {
                sync_set_id: ssid.to_owned(),
                local_set_id: snap.meta.set_id.clone(),
                expected_head_rev: snap.meta.head_rev.clone(),
                from_device_name: remote_cand.device_name,
                remote_rev: Box::new(remote_rev),
                remote_name: remote_cand.set_name,
                remote_name_updated_at: remote_cand.name_updated_at,
                remote_pinned_ids: remote_cand.pinned_revs,
                pinned_local_revs,
                blobs_downloaded,
            })
        }

        SetDecision::CreateLocal(remote_cand) => {
            let (remote_rev, blobs_downloaded) = download_revision_and_blobs(
                data_dir,
                transport,
                &remote_cand.rev_id,
                work_key,
                ssid,
                Some(&remote_cand.content_digest),
            )?;
            let mut pinned_local_revs = Vec::new();
            for pid in &remote_cand.pinned_revs {
                if valid_id(pid)
                    && let Ok((prev, _)) =
                        download_revision_and_blobs(data_dir, transport, pid, work_key, ssid, None)
                    && prev.kind == SyncRevisionKind::ManualPinned
                {
                    pinned_local_revs.push(remote_to_local_revision(&prev, ""));
                }
            }
            Ok(StagedSetCommit::CreateLocalSet {
                sync_set_id: ssid.to_owned(),
                from_device_name: remote_cand.device_name,
                remote_rev: Box::new(remote_rev),
                remote_name: remote_cand.set_name,
                remote_name_updated_at: remote_cand.name_updated_at,
                remote_pinned_ids: remote_cand.pinned_revs,
                pinned_local_revs,
                blobs_downloaded,
            })
        }

        SetDecision::CompatForkRequired(remote_cand) => {
            let snap = local_snap.expect("CompatForkRequired requires local snapshot");
            Ok(StagedSetCommit::AlreadyDone(
                SetSyncOutcome::CompatForkRequired(Box::new(CompatMismatch {
                    work_key: work_key.to_owned(),
                    game_id: game_id.to_owned(),
                    local_set_id: snap.meta.set_id.clone(),
                    sync_set_id: ssid.to_owned(),
                    remote_rev_id: remote_cand.rev_id,
                    remote_digest: Some(remote_cand.content_digest),
                    remote_device_name: remote_cand.device_name,
                    remote_device_id: remote_cand.device_id,
                    local_compat: snap.meta.compat.clone(),
                    remote_compat: remote_cand.compat,
                    expected_local_head_rev: snap.meta.head_rev.clone(),
                })),
            ))
        }

        SetDecision::LocalVsRemoteConflict {
            local,
            remotes,
            common_ancestor,
        } => {
            let snap = local_snap.expect("LocalVsRemoteConflict requires local snapshot");
            Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Conflict(
                Box::new(SyncConflict {
                    kind: ConflictKind::LocalVsRemote,
                    work_key: work_key.to_owned(),
                    game_id: game_id.to_owned(),
                    local_set_id: Some(snap.meta.set_id.clone()),
                    sync_set_id: ssid.to_owned(),
                    set_name: snap.meta.name.clone(),
                    local: Some(ConflictLocalBranch {
                        rev_id: local.rev_id.clone(),
                        updated_at: local.updated_at,
                        content_digest: local.content_digest,
                    }),
                    expected_local_head_rev: Some(local.rev_id),
                    remote_branches: conflict_branches(&remotes),
                    observed_heads: String::new(),
                    common_ancestor_rev: common_ancestor,
                }),
            )))
        }

        SetDecision::RemoteDivergenceConflict {
            remotes,
            common_ancestor,
        } => {
            let set_name = local_snap
                .map(|s| s.meta.name.clone())
                .or_else(|| remotes.first().map(|r| r.set_name.clone()))
                .unwrap_or_else(|| ssid.to_owned());
            Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Conflict(
                Box::new(SyncConflict {
                    kind: ConflictKind::RemoteDivergence,
                    work_key: work_key.to_owned(),
                    game_id: game_id.to_owned(),
                    local_set_id: local_snap.map(|s| s.meta.set_id.clone()),
                    sync_set_id: ssid.to_owned(),
                    set_name,
                    local: None,
                    expected_local_head_rev: local_snap.and_then(|s| s.meta.head_rev.clone()),
                    remote_branches: conflict_branches(&remotes),
                    observed_heads: String::new(),
                    common_ancestor_rev: common_ancestor,
                }),
            )))
        }
    }
}

/// Phase 3: commits one staged set mutation under `saves::lock_profiles()`,
/// verifying optimistic concurrency (local head unchanged & game not running).
#[allow(clippy::too_many_arguments)]
fn phase3_commit_one_set(
    game: &LibraryGame,
    work_key: &str,
    staged: StagedSetCommit,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    working_state: &mut SyncLocalState,
    self_doc: &mut DeviceHeadsDoc,
    dirty_self_doc: &mut bool,
) -> Result<SetSyncOutcome, String> {
    match staged {
        StagedSetCommit::AlreadyDone(outcome) => Ok(outcome),

        StagedSetCommit::AdoptEqualDigest {
            sync_set_id,
            local_set_id,
            expected_head_rev,
            remote_rev,
            remote_pinned_ids,
            new_name,
        } => {
            let _guard = saves::lock_profiles();
            let Some(mut meta) = load_set_meta(roots.data_dir, &local_set_id) else {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set disappeared during sync".into(),
                });
            };
            if meta.head_rev != expected_head_rev {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set changed during sync; retry".into(),
                });
            }
            let adopted = remote_to_local_revision(&remote_rev, &meta.set_id);
            save_revision(roots.data_dir, &adopted).map_err(|e| e.to_string())?;
            meta.head_rev = Some(adopted.rev_id.clone());
            if let Some((name, ts)) = new_name {
                meta.name = name;
                meta.name_updated_at = ts;
            }
            save_set_meta(roots.data_dir, &meta).map_err(|e| e.to_string())?;

            record_lineage_in_state(
                working_state,
                work_key,
                &sync_set_id,
                AncestorRef {
                    rev_id: adopted.rev_id.clone(),
                    content_digest: adopted.content_digest.clone(),
                },
                &[],
                &remote_rev.recent_ancestors,
            );
            self_doc
                .works
                .entry(work_key.to_owned())
                .or_default()
                .insert(
                    sync_set_id.clone(),
                    build_remote_set_head(
                        &sync_set_id,
                        &meta,
                        &adopted.rev_id,
                        &adopted.content_digest,
                        remote_pinned_ids,
                    ),
                );
            *dirty_self_doc = true;
            Ok(SetSyncOutcome::UpToDate {
                sync_set_id,
                rev_id: Some(adopted.rev_id),
            })
        }

        StagedSetCommit::ApplyRenameOnly {
            sync_set_id,
            local_set_id,
            new_name,
            name_updated_at,
            rev_id,
        } => {
            let _guard = saves::lock_profiles();
            let Some(mut meta) = load_set_meta(roots.data_dir, &local_set_id) else {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set disappeared during sync".into(),
                });
            };
            if name_updated_at > meta.name_updated_at {
                meta.name = new_name;
                meta.name_updated_at = name_updated_at;
                save_set_meta(roots.data_dir, &meta).map_err(|e| e.to_string())?;
                if let Some(ref hid) = meta.head_rev
                    && let Some(hrev) = load_revision(roots.data_dir, &meta.set_id, hid)
                {
                    let existing_pinned = self_doc
                        .works
                        .get(work_key)
                        .and_then(|w| w.get(&sync_set_id))
                        .map(|h| h.pinned_revs.clone())
                        .unwrap_or_default();
                    self_doc
                        .works
                        .entry(work_key.to_owned())
                        .or_default()
                        .insert(
                            sync_set_id.clone(),
                            build_remote_set_head(
                                &sync_set_id,
                                &meta,
                                &hrev.rev_id,
                                &hrev.content_digest,
                                existing_pinned,
                            ),
                        );
                    *dirty_self_doc = true;
                }
            }
            Ok(SetSyncOutcome::UpToDate {
                sync_set_id,
                rev_id,
            })
        }

        StagedSetCommit::ApplyPull {
            sync_set_id,
            local_set_id,
            expected_head_rev,
            from_device_name,
            remote_rev,
            remote_name,
            remote_name_updated_at,
            remote_pinned_ids,
            pinned_local_revs,
            blobs_downloaded,
        } => {
            let _guard = saves::lock_profiles();
            let _lease = match activity {
                Some(act) => match act.acquire() {
                    Ok(l) => Some(l),
                    Err(_) => {
                        return Ok(SetSyncOutcome::Skipped {
                            sync_set_id,
                            reason: "game or file operation started during sync; skipped materialization".into(),
                        });
                    }
                },
                None => {
                    if is_game_running() {
                        return Ok(SetSyncOutcome::Skipped {
                            sync_set_id,
                            reason: "game started during sync; skipped materialization".into(),
                        });
                    }
                    None
                }
            };
            if load_pending_tx(roots.data_dir, &game.id).is_some() {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "game has an interrupted save transaction; recover it first".into(),
                });
            }
            let index = ensure_game_sets(roots.data_dir, &game.id, Some(work_key.to_owned()))
                .map_err(|e| e.to_string())?;
            let Some(mut meta) = load_set_meta(roots.data_dir, &local_set_id) else {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set disappeared during sync".into(),
                });
            };
            if meta.head_rev != expected_head_rev {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set changed during sync; retry".into(),
                });
            }
            let is_active = index.active_set_id == meta.set_id;
            if is_active && index.temporary_revert_to.is_some() {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "temporary save set active; skipped until reverted".into(),
                });
            }
            if sync_set_id != DEFAULT_SET_NAME
                && !remote_name.trim().is_empty()
                && remote_name_updated_at >= meta.name_updated_at
            {
                meta.name = remote_name;
                meta.name_updated_at = remote_name_updated_at;
            }
            let local_rev = remote_to_local_revision(&remote_rev, &meta.set_id);
            let ctx = ApplyCtx {
                game_id: &game.id,
                is_active,
                op: "sync-pull",
                roots,
                reg_io,
            };
            let materialized =
                apply_local_synced_revision(&ctx, &mut meta, &local_rev, &remote_rev)?;
            for prev in pinned_local_revs {
                let _ = save_revision(roots.data_dir, &prev);
            }
            record_lineage_in_state(
                working_state,
                work_key,
                &sync_set_id,
                AncestorRef {
                    rev_id: remote_rev.rev_id.clone(),
                    content_digest: remote_rev.content_digest.clone(),
                },
                &[],
                &remote_rev.recent_ancestors,
            );
            self_doc
                .works
                .entry(work_key.to_owned())
                .or_default()
                .insert(
                    sync_set_id.clone(),
                    build_remote_set_head(
                        &sync_set_id,
                        &meta,
                        &local_rev.rev_id,
                        &local_rev.content_digest,
                        remote_pinned_ids,
                    ),
                );
            *dirty_self_doc = true;
            Ok(SetSyncOutcome::Pulled {
                sync_set_id,
                local_set_id: meta.set_id,
                rev_id: local_rev.rev_id,
                from_device_name,
                blobs_downloaded,
                materialized,
            })
        }

        StagedSetCommit::CreateLocalSet {
            sync_set_id,
            from_device_name,
            remote_rev,
            remote_name,
            remote_name_updated_at,
            remote_pinned_ids,
            pinned_local_revs,
            blobs_downloaded,
        } => {
            let _guard = saves::lock_profiles();
            let now = library::now();
            let new_name = if !remote_name.trim().is_empty() {
                remote_name
            } else if !remote_rev.set_name.trim().is_empty() {
                remote_rev.set_name.clone()
            } else {
                sync_set_id.clone()
            };
            let mut created = create_save_set_core(
                roots.data_dir,
                &game.id,
                Some(work_key.to_owned()),
                new_name,
                None,
                remote_rev.compat.clone(),
            )?;
            created.sync_set_id = Some(sync_set_id.clone());
            created.name_updated_at = remote_name_updated_at;
            update_profile_from_remote(&mut created, &remote_rev, now);
            let local_rev = remote_to_local_revision(&remote_rev, &created.set_id);
            save_revision(roots.data_dir, &local_rev).map_err(|e| e.to_string())?;
            created.head_rev = Some(local_rev.rev_id.clone());
            created.updated_at = remote_rev.created_at.max(now);
            save_set_meta(roots.data_dir, &created).map_err(|e| e.to_string())?;
            for mut prev in pinned_local_revs {
                prev.set_id = created.set_id.clone();
                let _ = save_revision(roots.data_dir, &prev);
            }
            record_lineage_in_state(
                working_state,
                work_key,
                &sync_set_id,
                AncestorRef {
                    rev_id: remote_rev.rev_id.clone(),
                    content_digest: remote_rev.content_digest.clone(),
                },
                &[],
                &remote_rev.recent_ancestors,
            );
            self_doc
                .works
                .entry(work_key.to_owned())
                .or_default()
                .insert(
                    sync_set_id.clone(),
                    build_remote_set_head(
                        &sync_set_id,
                        &created,
                        &local_rev.rev_id,
                        &local_rev.content_digest,
                        remote_pinned_ids,
                    ),
                );
            *dirty_self_doc = true;
            Ok(SetSyncOutcome::CreatedLocalSet {
                sync_set_id,
                local_set_id: created.set_id,
                set_name: created.name,
                rev_id: local_rev.rev_id,
                from_device_name,
                blobs_downloaded,
            })
        }

        StagedSetCommit::DeleteLocalSet {
            sync_set_id,
            local_set_id,
            expected_head_rev,
            evidence,
            deleted_at,
        } => {
            let _guard = saves::lock_profiles();
            if load_pending_tx(roots.data_dir, &game.id).is_some() {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "interrupted save transaction blocks remote tombstone deletion".into(),
                });
            }
            let index = ensure_game_sets(roots.data_dir, &game.id, Some(work_key.to_owned()))
                .map_err(|e| e.to_string())?;
            if index.active_set_id == local_set_id
                || index.temporary_revert_to.as_deref() == Some(local_set_id.as_str())
                || index.set_ids.len() <= 1
            {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "cannot delete active or last save set via remote tombstone".into(),
                });
            }
            let current_head =
                load_set_meta(roots.data_dir, &local_set_id).and_then(|m| m.head_rev);
            if current_head.as_ref() != Some(&expected_head_rev) {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local save set changed concurrently; kept despite remote tombstone"
                        .into(),
                });
            }
            if list_set_revisions(roots.data_dir, &local_set_id)
                .iter()
                .any(|r| r.pinned)
            {
                return Ok(SetSyncOutcome::Skipped {
                    sync_set_id,
                    reason: "local set has locked backups; kept despite remote tombstone".into(),
                });
            }
            deletion::backup(roots.data_dir, &index, &local_set_id, &evidence)?;
            working_state
                .deleted_heads
                .insert(scope_key(work_key, &sync_set_id), evidence);
            remove_set_storage(roots.data_dir, &game.id, &local_set_id);
            working_state
                .tombstones
                .entry(work_key.to_owned())
                .or_default()
                .insert(sync_set_id.clone(), deleted_at);
            self_doc
                .works
                .entry(work_key.to_owned())
                .or_default()
                .insert(
                    sync_set_id.clone(),
                    deleted_head(working_state, work_key, &sync_set_id, deleted_at),
                );
            *dirty_self_doc = true;
            Ok(SetSyncOutcome::DeletedLocalSet {
                sync_set_id,
                local_set_id,
            })
        }
    }
}

/// Synchronizes one installed game against `transport` using the three-phase
/// (locked capture -> unlocked network -> locked commit) model.
#[cfg(test)]
pub fn sync_game_core(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
) -> Result<GameSyncReport, String> {
    sync_game_core_with_activity(game, roots, reg_io, transport, is_game_running, None)
}

/// Same as [`sync_game_core`], acquiring a real `Activity` lease around Phase 3
/// disk materialization so a game cannot launch concurrently with writes.
pub(crate) fn sync_game_core_with_activity(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
) -> Result<GameSyncReport, String> {
    let _op_guard = lock_sync_op();
    let mut all = GameSyncReport {
        subtitles: Vec::new(),
        game_id: game.id.clone(),
        work_key: None,
        outcomes: Vec::new(),
        head_published: false,
    };
    for _ in 0..PUBLISH_ATTEMPTS {
        let (report, published) =
            sync_game_once(game, roots, reg_io, transport, is_game_running, activity)?;
        all.add_later(report);
        if published {
            return Ok(all);
        }
    }
    Err("another device with the same identity keeps publishing; sync again".into())
}

/// Returns false if another device published first, so that its heads have to be
/// looked at before this device's can be.
fn sync_game_once(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
) -> Result<(GameSyncReport, bool), String> {
    let data_dir = roots.data_dir;

    // Phase 1 (locked): capture active snapshot and planning inputs.
    let Some(mut snap) = phase1_collect_local(game, roots, reg_io, is_game_running)? else {
        let nothing = GameSyncReport {
            subtitles: Vec::new(),
            game_id: game.id.clone(),
            work_key: None,
            outcomes: Vec::new(),
            head_published: false,
        };
        return Ok((nothing, true));
    };

    // Phase 2 (unlocked): repo check, head docs, manifest/blob transfers.
    transport.ensure_repo()?;
    let mut working_state = snap.state_snapshot;
    let received = (|| -> Result<Vec<DeviceHeadsDoc>, String> {
        let cache = &mut working_state.remote_head_cache;
        let mut docs = fetch_all_device_heads(transport, &snap.identity.device_id, cache)?;
        for source in transport.sources() {
            docs.extend(fetch_all_device_heads(*source, "", cache)?);
        }
        Ok(docs)
    })();
    let mut remote_docs = match received {
        Ok(docs) => docs,
        // No complete frontier: don't let partial observations authorize
        // publication, a destructive change or a successful delivery receipt.
        Err(reason) => {
            return Ok((
                GameSyncReport {
                    subtitles: Vec::new(),
                    game_id: game.id.clone(),
                    work_key: Some(snap.work_key),
                    outcomes: vec![SetSyncOutcome::Skipped {
                        sync_set_id: "repository".into(),
                        reason,
                    }],
                    head_published: false,
                },
                true,
            ));
        }
    };
    let self_ckey = cache_key(transport.transport_id(), &snap.identity.device_id);
    // The documents may show another device that knows this work by another of
    // its identifiers. Meet it there before anything is published.
    let device = &snap.identity.device_id;
    let met = resolve_work_key(game, &working_state, device, Some(roots.game_folder));
    if met.as_ref() != Some(&snap.work_key) {
        let seen = std::mem::take(&mut working_state.remote_head_cache);
        with_sync_state_mut(data_dir, |state| state.remote_head_cache.extend(seen))?;
        snap = phase1_collect_local(game, roots, reg_io, is_game_running)?
            .ok_or("the game is no longer identified")?;
        working_state = snap.state_snapshot;
    }
    let mut self_doc = fetch_self_device_heads(
        transport,
        &snap.identity,
        &mut working_state.remote_head_cache,
    )?;
    let initial_key = cache_key(transport.initial_transport_id(), &snap.identity.device_id);
    let mut dirty_self_doc = false;
    // Moving to a new device copies the identity, and the old device may stay in
    // use, so the heads under this device's own name can be the other one's.
    remote_docs.push(self_doc.clone());
    self_doc.device_name = snap.identity.device_name.clone();
    self_doc.platform = snap.identity.platform.clone();

    let mut remotes_by_sync_id: BTreeMap<String, Vec<HeadCandidate>> = BTreeMap::new();
    let mut remote_deletions: BTreeMap<String, Deletion> = BTreeMap::new();
    for doc in &remote_docs {
        if let Some(work_sets) = doc.works.get(&snap.work_key) {
            for (ssid, rhead) in work_sets {
                if !valid_id(ssid) {
                    continue;
                }
                if let Some(del_at) = rhead.deleted_at {
                    if ssid != DEFAULT_SET_NAME {
                        let deletion = remote_deletions.entry(ssid.clone()).or_default();
                        deletion.at = deletion.at.max(del_at);
                        let head = AncestorRef {
                            rev_id: rhead.head_rev.clone(),
                            content_digest: rhead.content_digest.clone(),
                        };
                        // Older versions name none.
                        if valid_id(&head.rev_id)
                            && valid_sha256(&head.content_digest)
                            && !deletion.heads.contains(&head)
                        {
                            deletion.heads.push(head);
                        }
                    }
                    continue;
                }
                if !valid_id(&rhead.head_rev) {
                    continue;
                }
                remotes_by_sync_id
                    .entry(ssid.clone())
                    .or_default()
                    .push(HeadCandidate {
                        rev_id: rhead.head_rev.clone(),
                        content_digest: rhead.content_digest.clone(),
                        device_id: doc.device_id.clone(),
                        device_name: doc.device_name.clone(),
                        set_name: rhead.set_name.clone(),
                        name_updated_at: rhead.name_updated_at,
                        compat: rhead.compat.clone(),
                        updated_at: rhead.updated_at,
                        is_local: false,
                        pinned_revs: rhead.pinned_revs.clone(),
                    });
            }
        }
    }

    let mut all_sync_ids: BTreeSet<String> = BTreeSet::new();
    all_sync_ids.extend(snap.local_sets.keys().cloned());
    all_sync_ids.extend(remotes_by_sync_id.keys().cloned());
    all_sync_ids.extend(remote_deletions.keys().cloned());
    if let Some(local_tombs) = working_state.tombstones.get(&snap.work_key) {
        all_sync_ids.extend(local_tombs.keys().cloned());
    }

    let mut outcomes = Vec::new();
    let mut subtitles = Vec::new();
    let local = &working_state.subtitles;
    let shared = &mut self_doc.subtitles;
    if transport.protected() {
        dirty_self_doc |= history::publish(
            &working_state,
            game,
            &snap.work_key,
            &mut self_doc.play_history,
        );
        if let Some(game_settings) = local.games.get(&game.id) {
            if shared.games.get(&snap.work_key) != Some(game_settings)
                || shared.global != local.global
            {
                shared
                    .games
                    .insert(snap.work_key.clone(), game_settings.clone());
                shared.global.clone_from(&local.global);
                dirty_self_doc = true;
            }
            for doc in &remote_docs {
                if let Some(game) = doc.subtitles.games.get(&snap.work_key) {
                    subtitles.push(SharedSubtitles {
                        game: game.clone(),
                        global: doc.subtitles.global.clone(),
                    });
                }
            }
        } else if shared.games.remove(&snap.work_key).is_some() {
            dirty_self_doc = true;
        }
    }

    if (!transport.protected() || !history::active(&working_state))
        && !self_doc.play_history.is_empty()
    {
        self_doc.play_history.clear();
        dirty_self_doc = true;
    }
    for ssid in all_sync_ids {
        let local_set = snap.local_sets.get(&ssid);
        let remote_cands = remotes_by_sync_id.get(&ssid).cloned().unwrap_or_default();

        let staged = match phase2_process_one_set(
            data_dir,
            &game.id,
            &snap.work_key,
            &ssid,
            local_set,
            &remote_cands,
            remote_deletions.get(&ssid),
            snap.has_pending_tx,
            snap.is_temporary_active,
            &snap.identity,
            transport,
            &mut working_state,
            &mut self_doc,
            &mut dirty_self_doc,
        ) {
            Ok(s) => s,
            Err(err) => {
                outcomes.push(SetSyncOutcome::Skipped {
                    sync_set_id: ssid,
                    reason: err,
                });
                continue;
            }
        };

        // Phase 3 (locked per-set commit): isolates failures per set.
        match phase3_commit_one_set(
            game,
            &snap.work_key,
            staged,
            roots,
            reg_io,
            is_game_running,
            activity,
            &mut working_state,
            &mut self_doc,
            &mut dirty_self_doc,
        ) {
            Ok(mut outcome) => {
                if let SetSyncOutcome::Conflict(conflict) = &mut outcome {
                    conflict.observed_heads = conflict.snapshot(&remote_docs)?;
                }
                outcomes.push(outcome);
            }
            Err(err) => outcomes.push(SetSyncOutcome::Skipped {
                sync_set_id: ssid,
                reason: err,
            }),
        }
    }

    // Publish updated self head document (unlocked network), then merge state updates under lock.
    // Local-only inbox transports NEVER publish externally or fabricate self-head
    // publication records (otherwise offline tombstones could misclassify unpublished progress).
    if !transport.is_local_only()
        && !outcomes.iter().any(|outcome| {
            matches!(
                outcome,
                SetSyncOutcome::Conflict(_)
                    | SetSyncOutcome::CompatForkRequired(_)
                    | SetSyncOutcome::Skipped { .. }
            )
        })
    {
        dirty_self_doc |= migration::retire(
            &working_state,
            [&self_ckey, &initial_key],
            &game.id,
            &snap.work_key,
            &mut self_doc,
        );
    }
    let mut put = None;
    if dirty_self_doc && !transport.is_local_only() {
        prepare_publication(data_dir, &mut self_doc, transport, &game.id, &snap.work_key)?;
        let seen = Seen::of(working_state.remote_head_cache.get(&self_ckey));
        put = Some(transport.put_device_heads(&self_doc, seen)?);
    }
    let raced = put == Some(HeadPut::Changed);
    let head_published = matches!(put, Some(HeadPut::Written(_)));

    with_sync_state_mut(data_dir, |state| {
        // Passive snapshots are visible to LAN readers even before publication.
        if transport.is_local_only()
            && outcomes.iter().any(|o| {
                matches!(
                    o,
                    SetSyncOutcome::Pulled { .. }
                        | SetSyncOutcome::CreatedLocalSet { .. }
                        | SetSyncOutcome::DeletedLocalSet { .. }
                )
            })
        {
            state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
        }
        if transport.protected() {
            history::receive(
                state,
                game,
                &snap.work_key,
                &remote_docs,
                &snap.identity.device_id,
            );
        }
        for (k, v) in working_state.set_ancestors {
            state.set_ancestors.insert(k, v);
        }
        for (wk, map) in working_state.tombstones {
            let entry = state.tombstones.entry(wk.clone()).or_default();
            for (ssid, ts) in map {
                let key = scope_key(&wk, &ssid);
                if entry.get(&ssid).is_none_or(|old| *old <= ts) {
                    entry.insert(ssid, ts);
                    if let Some(head) = working_state.deleted_heads.get(&key) {
                        state.deleted_heads.insert(key, head.clone());
                    }
                }
            }
        }
        // A failed manifest must not pin that device's sequence above a
        // later recovery from a known good repository snapshot.
        if !outcomes.iter().any(
            |o| matches!(o, SetSyncOutcome::Skipped {reason,..} if !is_benign_skip_reason(reason)),
        ) {
            state
                .remote_head_cache
                .extend(working_state.remote_head_cache);
        }
        for (t, set) in working_state.published_pinned_revs {
            state
                .published_pinned_revs
                .entry(t)
                .or_default()
                .extend(set);
        }
        if let Some(put) = put
            && !transport.is_local_only()
        {
            if matches!(put, HeadPut::Written(_)) {
                migration::acknowledge(state, &initial_key, &self_doc);
            }
            remember_put(state, self_ckey, put, self_doc);
        }
    })?;

    let report = GameSyncReport {
        subtitles,
        game_id: game.id.clone(),
        work_key: Some(snap.work_key),
        outcomes,
        head_published,
    };
    Ok((report, !raced))
}

/// Without the document that another device replaced, the next sync finds this
/// device's part missing there and publishes it.
fn remember_put(state: &mut SyncLocalState, key: String, put: HeadPut, doc: DeviceHeadsDoc) {
    if let HeadPut::Written(etag) = put {
        migration::acknowledge(state, &key, &doc);
        let cached = CachedDeviceHeads { etag, doc };
        state.remote_head_cache.insert(key, cached);
    }
}

// ---------------------------------------------------------------------------
// Explicit conflict resolution (stale-checked, convergent DAG merge-head)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictResolutionResult {
    pub merged_rev_id: String,
    pub active_set_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fork_set_ids: Vec<String>,
}

fn format_fork_name(base_set_name: &str, peer_name: &str, explicit: Option<&str>) -> String {
    if let Some(custom) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return custom.to_owned();
    }
    if base_set_name == DEFAULT_SET_NAME {
        peer_name.to_owned()
    } else {
        format!("{base_set_name} ({peer_name})")
    }
}

/// The start of `name` that fits into `limit` bytes.
fn shortened(name: &str, limit: usize) -> &str {
    let mut ends = (0..=limit.min(name.len())).rev();
    let end = ends.find(|&at| name.is_char_boundary(at));
    name[..end.unwrap_or(0)].trim_end()
}

/// Creates (or reuses on idempotent retry) an independent forked save set.
#[allow(clippy::too_many_arguments)]
fn create_or_reuse_fork_set(
    data_dir: &Path,
    game_id: &str,
    work_key: &str,
    fork_name: String,
    groups: Vec<SnapshotGroup>,
    registry_groups: Vec<SnapshotRegistryGroup>,
    total_bytes: u64,
    content_digest: String,
    compat: Option<LaunchFingerprint>,
    identity: &DeviceIdentity,
    now: u64,
) -> Result<(SaveSetMeta, String, SaveRevision), String> {
    let index = ensure_game_sets(data_dir, game_id, Some(work_key.to_owned()))
        .map_err(|e| e.to_string())?;
    let existing: Vec<SaveSetMeta> = index
        .set_ids
        .iter()
        .filter_map(|id| load_set_meta(data_dir, id))
        .collect();
    // Several devices may have the same name, and then the forks are numbered.
    let base = fork_name;
    let mut fork_name = shortened(&base, MAX_NAME_LEN).to_owned();
    let mut number = 2;
    while let Some(taken) = existing.iter().find(|meta| meta.name == fork_name) {
        if let Some(hid) = taken.head_rev.as_deref()
            && let Some(hrev) = load_revision(data_dir, &taken.set_id, hid)
            && hrev.content_digest == content_digest
        {
            let mut taken = taken.clone();
            let ssid = ensure_sync_set_id(data_dir, &index, &mut taken)?;
            return Ok((taken, ssid, hrev));
        }
        let ending = format!(" {number}");
        fork_name = shortened(&base, MAX_NAME_LEN - ending.len()).to_owned() + &ending;
        number += 1;
    }

    let mut forked = create_save_set_core(
        data_dir,
        game_id,
        Some(work_key.to_owned()),
        fork_name,
        None,
        compat,
    )?;
    let updated_index = ensure_game_sets(data_dir, game_id, Some(work_key.to_owned()))
        .map_err(|e| e.to_string())?;
    let f_ssid = ensure_sync_set_id(data_dir, &updated_index, &mut forked)?;
    ensure_groups_in_profile(&mut forked.profile, &groups, now);
    ensure_registry_in_profile(
        &mut forked.profile,
        registry_groups.iter().map(|r| r.hint_key.as_str()),
        now,
    );
    forked.profile.updated_at = now;

    let fork_rev = SaveRevision {
        version: STORE_VERSION,
        rev_id: new_random_id("rev"),
        parent_rev: None,
        extra_parents: Vec::new(),
        set_id: forked.set_id.clone(),
        kind: RevisionKind::ActiveHead,
        pinned: false,
        label: None,
        origin_device_id: Some(identity.device_id.clone()),
        origin_device_name: Some(identity.device_name.clone()),
        created_at: now,
        groups,
        registry_groups,
        total_bytes,
        content_digest,
    };
    save_revision(data_dir, &fork_rev).map_err(|e| e.to_string())?;
    forked.head_rev = Some(fork_rev.rev_id.clone());
    forked.updated_at = now;
    save_set_meta(data_dir, &forked).map_err(|e| e.to_string())?;
    Ok((forked, f_ssid, fork_rev))
}

impl SyncConflict {
    /// Ignore listing order, mirrored copies and changes to other games. A
    /// shared identity can still name distinct saves on different repositories.
    fn snapshot(&self, docs: &[DeviceHeadsDoc]) -> Result<String, String> {
        let mut heads = BTreeSet::new();
        for doc in docs {
            if let Some(head) = doc
                .works
                .get(&self.work_key)
                .and_then(|sets| sets.get(&self.sync_set_id))
            {
                heads.insert((
                    &doc.device_id,
                    &head.head_rev,
                    &head.content_digest,
                    head.deleted_at,
                    &head.pinned_revs,
                ));
            }
        }
        let bytes = serde_json::to_vec(&heads).map_err(|e| e.to_string())?;
        Ok(crate::save_archive::sha256_hex(&bytes))
    }

    /// Publish with the tag obtained by this comparison. Looking up a newer
    /// tag later would authorize replacing progress the player never saw.
    fn recheck(
        &self,
        transport: &dyn SyncTransport,
        identity: &DeviceIdentity,
        state: &mut SyncLocalState,
    ) -> Result<DeviceHeadsDoc, String> {
        let cache = &mut state.remote_head_cache;
        let mut docs = fetch_all_device_heads(transport, &identity.device_id, cache)?;
        for source in transport.sources() {
            docs.extend(fetch_all_device_heads(*source, "", cache)?);
        }
        let own = fetch_self_device_heads(transport, identity, cache)?;
        if let Some(inbox) = transport.resolution_inbox() {
            // A LAN peer serves only its own head. The sender's cached receipt
            // is not another branch of the inbox that produced this choice.
            docs.extend(fetch_all_device_heads(inbox.as_ref(), "", cache)?);
        } else {
            docs.push(own.clone());
        }
        if self.snapshot(&docs)? != self.observed_heads {
            return Err("sync conflict is stale; re-sync before resolving".into());
        }
        Ok(own)
    }
}

/// Resolves a `SyncConflict` with three-phase locking and stale-conflict protection.
pub fn resolve_conflict_core(
    game: &LibraryGame,
    conflict: &SyncConflict,
    resolution: &ConflictResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
) -> Result<ConflictResolutionResult, String> {
    let _op_guard = lock_sync_op();
    let data_dir = roots.data_dir;

    if conflict.game_id != game.id || conflict.remote_branches.len() > MAX_CONFLICT_BRANCHES {
        return Err("sync conflict is stale; re-sync before resolving".into());
    }
    if conflict.kind == ConflictKind::RemoteDivergence
        && matches!(
            resolution,
            ConflictResolution::KeepLocal | ConflictResolution::KeepBoth { .. }
        )
    {
        return Err(
            "local save is behind remote branches; choose UseRemote or KeepAllRemote".into(),
        );
    }

    // Phase 1 (locked): verify game not running, re-capture live saves, check staleness.
    let (identity, local_rev_opt, mut state_snap) = {
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot resolve sync conflict while a game is running".into());
        }
        if load_pending_tx(data_dir, &game.id).is_some() {
            return Err(
                "a previous save operation for this game did not finish; recover it before resolving sync conflicts"
                    .into(),
            );
        }
        let identity = load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
        let index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
            .map_err(|e| e.to_string())?;
        refresh_active_local_head(game, &index, roots, reg_io, &identity)?;

        let local_rev = if let Some(ref set_id) = conflict.local_set_id {
            let meta = load_set_meta(data_dir, set_id)
                .ok_or_else(|| format!("save set not found: {set_id}"))?;
            if meta.head_rev != conflict.expected_local_head_rev {
                return Err("sync conflict is stale; re-sync before resolving".into());
            }
            if let Some(ref l) = conflict.local {
                let rev = load_revision(data_dir, &meta.set_id, &l.rev_id)
                    .ok_or_else(|| format!("missing local revision: {}", l.rev_id))?;
                Some(rev)
            } else {
                None
            }
        } else {
            None
        };
        (identity, local_rev, load_sync_state(data_dir)?)
    };

    // Phase 2 (unlocked): verify & unlock existing remote repo before any
    // encrypted reads/writes (`HOST-SAVE-10`), then download every remote branch.
    transport.ensure_existing_repo()?;
    let mut remote_revs: HashMap<String, RemoteRevision> = HashMap::new();
    for branch in &conflict.remote_branches {
        let (rrev, _) = download_revision_and_blobs(
            data_dir,
            transport,
            &branch.rev_id,
            &conflict.work_key,
            &conflict.sync_set_id,
            Some(&branch.content_digest),
        )?;
        if rrev.content_digest != branch.content_digest {
            return Err("sync conflict is stale; remote revision digest changed".into());
        }
        remote_revs.insert(branch.rev_id.clone(), rrev);
    }

    let primary_remote_id = match resolution {
        ConflictResolution::UseRemote { rev_id } => rev_id
            .clone()
            .or_else(|| conflict.remote_branches.first().map(|b| b.rev_id.clone()))
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
        ConflictResolution::KeepBoth { remote_rev_id, .. } => remote_rev_id
            .clone()
            .or_else(|| conflict.remote_branches.first().map(|b| b.rev_id.clone()))
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
        ConflictResolution::KeepAllRemote { launch_rev_id, .. } => launch_rev_id.clone(),
        ConflictResolution::KeepLocal => conflict
            .remote_branches
            .first()
            .map(|b| b.rev_id.clone())
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
    };
    if !remote_revs.contains_key(&primary_remote_id) {
        return Err(format!(
            "selected remote revision {primary_remote_id} is not in this conflict"
        ));
    }

    let mut self_doc = conflict.recheck(transport, &identity, &mut state_snap)?;
    self_doc.device_name = identity.device_name.clone();
    self_doc.platform = identity.platform.clone();

    // Collect every frontier parent so the merge head dominates all conflicting branches.
    let mut all_frontier_refs: Vec<AncestorRef> = Vec::new();
    if let Some(ref lrev) = local_rev_opt {
        all_frontier_refs.push(AncestorRef {
            rev_id: lrev.rev_id.clone(),
            content_digest: lrev.content_digest.clone(),
        });
    }
    for branch in &conflict.remote_branches {
        all_frontier_refs.push(AncestorRef {
            rev_id: branch.rev_id.clone(),
            content_digest: branch.content_digest.clone(),
        });
    }

    // Phase 3 (locked): re-verify staleness, materialize winner, create any fork sets.
    let now = library::now();
    let mut forks_to_upload: Vec<(SaveSetMeta, String, SaveRevision)> = Vec::new();
    let (meta_after, merge_rev, active_set_id) = {
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot resolve sync conflict while a game is running".into());
        }
        if load_pending_tx(data_dir, &game.id).is_some() {
            return Err("game has an interrupted save transaction".into());
        }
        let mut index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
            .map_err(|e| e.to_string())?;
        let mut meta = if let Some(ref set_id) = conflict.local_set_id {
            let m = load_set_meta(data_dir, set_id)
                .ok_or_else(|| format!("save set not found: {set_id}"))?;
            if m.head_rev != conflict.expected_local_head_rev {
                return Err("sync conflict is stale; re-sync before resolving".into());
            }
            m
        } else {
            // Remote-only set with RemoteDivergence: create local set for it first.
            let win_rrev = &remote_revs[&primary_remote_id];
            let mut created = create_save_set_core(
                data_dir,
                &game.id,
                Some(conflict.work_key.clone()),
                conflict.set_name.clone(),
                None,
                win_rrev.compat.clone(),
            )?;
            created.sync_set_id = Some(conflict.sync_set_id.clone());
            save_set_meta(data_dir, &created).map_err(|e| e.to_string())?;
            index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
                .map_err(|e| e.to_string())?;
            created
        };
        let is_active = meta.set_id == index.active_set_id;

        // First construct and apply the winning merge-head on the main set.
        let winning_is_local = matches!(
            resolution,
            ConflictResolution::KeepLocal
                | ConflictResolution::KeepBoth {
                    launch_side: ConflictSide::Local,
                    ..
                }
        );

        let merge_rev = if winning_is_local {
            let local_rev = local_rev_opt
                .as_ref()
                .ok_or_else(|| "local branch missing for KeepLocal".to_owned())?;
            let extra_parents: Vec<String> = conflict
                .remote_branches
                .iter()
                .map(|b| b.rev_id.clone())
                .collect();
            let rev = SaveRevision {
                version: STORE_VERSION,
                rev_id: new_random_id("rev"),
                parent_rev: Some(local_rev.rev_id.clone()),
                extra_parents,
                set_id: meta.set_id.clone(),
                kind: RevisionKind::ActiveHead,
                pinned: false,
                label: None,
                origin_device_id: Some(identity.device_id.clone()),
                origin_device_name: Some(identity.device_name.clone()),
                created_at: now,
                groups: local_rev.groups.clone(),
                registry_groups: local_rev.registry_groups.clone(),
                total_bytes: local_rev.total_bytes,
                content_digest: local_rev.content_digest.clone(),
            };
            save_revision(data_dir, &rev).map_err(|e| e.to_string())?;
            meta.head_rev = Some(rev.rev_id.clone());
            meta.updated_at = now;
            save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
            rev
        } else {
            let win_rrev = &remote_revs[&primary_remote_id];
            if is_active {
                let live_compat =
                    compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage)
                        .ok()
                        .or_else(|| meta.compat.clone());
                if compat_mismatches(live_compat.as_ref(), win_rrev.compat.as_ref()) {
                    return Err(
                        "selected remote branch has an incompatible executable fingerprint and cannot overwrite the active save set; keep local or fork instead"
                            .into(),
                    );
                }
            }
            let mut extra_parents: Vec<String> = Vec::new();
            if let Some(ref lrev) = local_rev_opt {
                extra_parents.push(lrev.rev_id.clone());
            }
            for branch in &conflict.remote_branches {
                if branch.rev_id != primary_remote_id {
                    extra_parents.push(branch.rev_id.clone());
                }
            }
            let rev = SaveRevision {
                version: STORE_VERSION,
                rev_id: new_random_id("rev"),
                parent_rev: Some(primary_remote_id.clone()),
                extra_parents,
                set_id: meta.set_id.clone(),
                kind: RevisionKind::ActiveHead,
                pinned: false,
                label: None,
                origin_device_id: Some(identity.device_id.clone()),
                origin_device_name: Some(identity.device_name.clone()),
                created_at: now,
                groups: win_rrev.groups.clone(),
                registry_groups: win_rrev.registry_groups.clone(),
                total_bytes: win_rrev.total_bytes,
                content_digest: win_rrev.content_digest.clone(),
            };
            let ctx = ApplyCtx {
                game_id: &game.id,
                is_active,
                op: "sync-resolve",
                roots,
                reg_io,
            };
            let _ = apply_local_synced_revision(&ctx, &mut meta, &rev, win_rrev)?;
            rev
        };

        // Now create (or idempotently reuse) fork save sets for KeepBoth / KeepAllRemote.
        match resolution {
            ConflictResolution::KeepBoth {
                launch_side,
                fork_set_name,
                ..
            } => {
                let named = fork_set_name.as_deref();
                if let (ConflictSide::Remote, Some(lrev)) = (launch_side, &local_rev_opt) {
                    forks_to_upload.push(create_or_reuse_fork_set(
                        data_dir,
                        &game.id,
                        &conflict.work_key,
                        format_fork_name(&meta.name, &identity.device_name, named),
                        lrev.groups.clone(),
                        lrev.registry_groups.clone(),
                        lrev.total_bytes,
                        lrev.content_digest.clone(),
                        meta.compat.clone(),
                        &identity,
                        now,
                    )?);
                }
                for branch in &conflict.remote_branches {
                    let chosen = branch.rev_id == primary_remote_id;
                    if chosen && *launch_side == ConflictSide::Remote {
                        continue;
                    }
                    let rrev = &remote_revs[&branch.rev_id];
                    forks_to_upload.push(create_or_reuse_fork_set(
                        data_dir,
                        &game.id,
                        &conflict.work_key,
                        format_fork_name(&meta.name, &branch.device_name, named.filter(|_| chosen)),
                        rrev.groups.clone(),
                        rrev.registry_groups.clone(),
                        rrev.total_bytes,
                        rrev.content_digest.clone(),
                        rrev.compat.clone(),
                        &identity,
                        now,
                    )?);
                }
            }
            ConflictResolution::KeepAllRemote { fork_set_names, .. } => {
                for branch in &conflict.remote_branches {
                    if branch.rev_id == primary_remote_id {
                        continue;
                    }
                    let rrev = &remote_revs[&branch.rev_id];
                    let fname = format_fork_name(
                        &meta.name,
                        &branch.device_name,
                        fork_set_names.get(&branch.rev_id).map(String::as_str),
                    );
                    forks_to_upload.push(create_or_reuse_fork_set(
                        data_dir,
                        &game.id,
                        &conflict.work_key,
                        fname,
                        rrev.groups.clone(),
                        rrev.registry_groups.clone(),
                        rrev.total_bytes,
                        rrev.content_digest.clone(),
                        rrev.compat.clone(),
                        &identity,
                        now,
                    )?);
                }
            }
            ConflictResolution::KeepLocal | ConflictResolution::UseRemote { .. } => {}
        }

        let latest_index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
            .map_err(|e| e.to_string())?;
        (meta, merge_rev, latest_index.active_set_id)
    };

    // Phase 4 (unlocked network): upload merge-head, fork sets, and updated self_doc.
    let known = state_snap
        .set_ancestors
        .get(&scope_key(&conflict.work_key, &conflict.sync_set_id))
        .cloned()
        .unwrap_or_default();
    let combined_ancestors = interleaved(
        std::iter::once(known.as_slice()).chain(
            conflict
                .remote_branches
                .iter()
                .map(|branch| remote_revs[&branch.rev_id].recent_ancestors.as_slice()),
        ),
    );
    let recent = record_lineage_in_state(
        &mut state_snap,
        &conflict.work_key,
        &conflict.sync_set_id,
        AncestorRef {
            rev_id: merge_rev.rev_id.clone(),
            content_digest: merge_rev.content_digest.clone(),
        },
        &all_frontier_refs,
        &combined_ancestors,
    );
    // An upload that fails is repeated by the next sync, which needs the lineage.
    let lineage = state_snap.set_ancestors.clone();
    with_sync_state_mut(data_dir, |state| state.set_ancestors.extend(lineage))?;
    let merge_ctx = UploadContext {
        data_dir,
        transport,
        identity: &identity,
        work_key: &conflict.work_key,
        sync_set_id: &conflict.sync_set_id,
    };
    let _ = upload_revision_and_blobs(
        &merge_ctx,
        &merge_rev,
        &meta_after,
        recent,
        SyncRevisionKind::Head,
    )?;
    self_doc
        .works
        .entry(conflict.work_key.clone())
        .or_default()
        .insert(
            conflict.sync_set_id.clone(),
            build_remote_set_head(
                &conflict.sync_set_id,
                &meta_after,
                &merge_rev.rev_id,
                &merge_rev.content_digest,
                Vec::new(),
            ),
        );

    let mut fork_set_ids = Vec::new();
    for (forked_meta, f_ssid, fork_rev) in forks_to_upload {
        let fork_recent = record_lineage_in_state(
            &mut state_snap,
            &conflict.work_key,
            &f_ssid,
            AncestorRef {
                rev_id: fork_rev.rev_id.clone(),
                content_digest: fork_rev.content_digest.clone(),
            },
            &[],
            &[],
        );
        let fork_ctx = UploadContext {
            data_dir,
            transport,
            identity: &identity,
            work_key: &conflict.work_key,
            sync_set_id: &f_ssid,
        };
        let _ = upload_revision_and_blobs(
            &fork_ctx,
            &fork_rev,
            &forked_meta,
            fork_recent,
            SyncRevisionKind::Head,
        )?;
        self_doc
            .works
            .entry(conflict.work_key.clone())
            .or_default()
            .insert(
                f_ssid.clone(),
                build_remote_set_head(
                    &f_ssid,
                    &forked_meta,
                    &fork_rev.rev_id,
                    &fork_rev.content_digest,
                    Vec::new(),
                ),
            );
        fork_set_ids.push(forked_meta.set_id);
    }

    prepare_publication(
        data_dir,
        &mut self_doc,
        transport,
        &game.id,
        &conflict.work_key,
    )?;
    let self_ckey = cache_key(transport.transport_id(), &identity.device_id);
    let seen = Seen::of(state_snap.remote_head_cache.get(&self_ckey));
    let put = if transport.is_local_only() {
        None
    } else {
        match transport.put_device_heads(&self_doc, seen)? {
            HeadPut::Changed => {
                return Err("sync conflict is stale; re-sync before resolving".into());
            }
            written => Some(written),
        }
    };
    with_sync_state_mut(data_dir, |state| {
        for (k, v) in state_snap.set_ancestors {
            state.set_ancestors.insert(k, v);
        }
        if let Some(put) = put {
            remember_put(state, self_ckey, put, self_doc);
        }
    })?;

    Ok(ConflictResolutionResult {
        merged_rev_id: merge_rev.rev_id,
        active_set_id,
        fork_set_ids,
    })
}

/// Resolves a `CompatMismatch` either by forking the incompatible remote save
/// into an independent save set or by explicitly accepting it into the local set.
pub fn resolve_compat_mismatch_core(
    game: &LibraryGame,
    mismatch: &CompatMismatch,
    resolution: &CompatResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
) -> Result<SetSyncOutcome, String> {
    let _op_guard = lock_sync_op();
    let data_dir = roots.data_dir;

    // Phase 1 (locked): check game not running & staleness.
    let identity = {
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot resolve compatibility mismatch while a game is running".into());
        }
        if load_pending_tx(data_dir, &game.id).is_some() {
            return Err("game has an interrupted save transaction".into());
        }
        let meta = load_set_meta(data_dir, &mismatch.local_set_id)
            .ok_or_else(|| format!("save set not found: {}", mismatch.local_set_id))?;
        if meta.head_rev != mismatch.expected_local_head_rev {
            return Err("compatibility mismatch is stale; re-sync before resolving".into());
        }
        load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?
    };

    // Phase 2 (unlocked): verify & unlock existing remote repo (`HOST-SAVE-10`)
    // before downloading & strictly verifying remote revision & blobs.
    transport.ensure_existing_repo()?;
    let (remote_rev, blobs_downloaded) = download_revision_and_blobs(
        data_dir,
        transport,
        &mismatch.remote_rev_id,
        &mismatch.work_key,
        &mismatch.sync_set_id,
        Some(
            mismatch
                .remote_digest
                .as_deref()
                .ok_or("compatibility choice is stale; re-sync before resolving")?,
        ),
    )?;

    let now = library::now();
    match resolution {
        CompatResolution::ForkRemote { fork_set_name } => {
            let (forked_meta, f_ssid, fork_rev) = {
                let _guard = saves::lock_profiles();
                let base_name = load_set_meta(data_dir, &mismatch.local_set_id)
                    .map(|m| m.name)
                    .unwrap_or_else(|| DEFAULT_SET_NAME.to_owned());
                let fname = format_fork_name(
                    &base_name,
                    &mismatch.remote_device_name,
                    fork_set_name.as_deref(),
                );
                create_or_reuse_fork_set(
                    data_dir,
                    &game.id,
                    &mismatch.work_key,
                    fname,
                    remote_rev.groups.clone(),
                    remote_rev.registry_groups.clone(),
                    remote_rev.total_bytes,
                    remote_rev.content_digest.clone(),
                    remote_rev.compat.clone(),
                    &identity,
                    now,
                )?
            };

            let mut state_snap = load_sync_state(data_dir)?;
            let mut self_doc =
                fetch_self_device_heads(transport, &identity, &mut state_snap.remote_head_cache)?;
            let fork_recent = record_lineage_in_state(
                &mut state_snap,
                &mismatch.work_key,
                &f_ssid,
                AncestorRef {
                    rev_id: fork_rev.rev_id.clone(),
                    content_digest: fork_rev.content_digest.clone(),
                },
                &[],
                &[],
            );
            let ctx = UploadContext {
                data_dir,
                transport,
                identity: &identity,
                work_key: &mismatch.work_key,
                sync_set_id: &f_ssid,
            };
            let _ = upload_revision_and_blobs(
                &ctx,
                &fork_rev,
                &forked_meta,
                fork_recent,
                SyncRevisionKind::Head,
            )?;
            self_doc
                .works
                .entry(mismatch.work_key.clone())
                .or_default()
                .insert(
                    f_ssid.clone(),
                    build_remote_set_head(
                        &f_ssid,
                        &forked_meta,
                        &fork_rev.rev_id,
                        &fork_rev.content_digest,
                        Vec::new(),
                    ),
                );
            prepare_publication(
                data_dir,
                &mut self_doc,
                transport,
                &game.id,
                &mismatch.work_key,
            )?;
            let self_ckey = cache_key(transport.transport_id(), &identity.device_id);
            let seen = Seen::of(state_snap.remote_head_cache.get(&self_ckey));
            let put = if transport.is_local_only() {
                None
            } else {
                Some(transport.put_device_heads(&self_doc, seen)?)
            };
            let scope = scope_key(&mismatch.work_key, &mismatch.sync_set_id);
            with_sync_state_mut(data_dir, |state| {
                state
                    .forked_compat_revs
                    .entry(scope)
                    .or_default()
                    .insert(mismatch.remote_rev_id.clone());
                for (k, v) in state_snap.set_ancestors {
                    state.set_ancestors.insert(k, v);
                }
                if let Some(put) = put {
                    remember_put(state, self_ckey, put, self_doc);
                }
            })?;

            Ok(SetSyncOutcome::CreatedLocalSet {
                sync_set_id: f_ssid,
                local_set_id: forked_meta.set_id,
                set_name: forked_meta.name,
                rev_id: fork_rev.rev_id,
                from_device_name: mismatch.remote_device_name.clone(),
                blobs_downloaded,
            })
        }

        CompatResolution::AcceptIntoSet => {
            let (meta_after, local_rev, materialized) = {
                let _guard = saves::lock_profiles();
                if is_game_running() {
                    return Err(
                        "cannot resolve compatibility mismatch while a game is running".into(),
                    );
                }
                let index = ensure_game_sets(data_dir, &game.id, Some(mismatch.work_key.clone()))
                    .map_err(|e| e.to_string())?;
                let mut meta = load_set_meta(data_dir, &mismatch.local_set_id)
                    .ok_or_else(|| format!("save set not found: {}", mismatch.local_set_id))?;
                if meta.head_rev != mismatch.expected_local_head_rev {
                    return Err("compatibility mismatch is stale; re-sync before resolving".into());
                }
                let is_active = index.active_set_id == meta.set_id;
                if is_active {
                    let live_compat = compute_launch_fingerprint(
                        &roots.game_folder.join(roots.exe),
                        roots.codepage,
                    )
                    .ok()
                    .or_else(|| meta.compat.clone());
                    if compat_mismatches(live_compat.as_ref(), remote_rev.compat.as_ref()) {
                        return Err(
                            "incompatible executable fingerprints cannot overwrite active save sets; fork to a separate set instead"
                                .into(),
                        );
                    }
                }
                let local_rev = remote_to_local_revision(&remote_rev, &meta.set_id);
                let ctx = ApplyCtx {
                    game_id: &game.id,
                    is_active,
                    op: "sync-compat-accept",
                    roots,
                    reg_io,
                };
                let mat = apply_local_synced_revision(&ctx, &mut meta, &local_rev, &remote_rev)?;
                (meta, local_rev, mat)
            };

            let mut state_snap = load_sync_state(data_dir)?;
            let mut self_doc =
                fetch_self_device_heads(transport, &identity, &mut state_snap.remote_head_cache)?;
            record_lineage_in_state(
                &mut state_snap,
                &mismatch.work_key,
                &mismatch.sync_set_id,
                AncestorRef {
                    rev_id: local_rev.rev_id.clone(),
                    content_digest: local_rev.content_digest.clone(),
                },
                &[],
                &remote_rev.recent_ancestors,
            );
            self_doc
                .works
                .entry(mismatch.work_key.clone())
                .or_default()
                .insert(
                    mismatch.sync_set_id.clone(),
                    build_remote_set_head(
                        &mismatch.sync_set_id,
                        &meta_after,
                        &local_rev.rev_id,
                        &local_rev.content_digest,
                        Vec::new(),
                    ),
                );
            prepare_publication(
                data_dir,
                &mut self_doc,
                transport,
                &game.id,
                &mismatch.work_key,
            )?;
            let self_ckey = cache_key(transport.transport_id(), &identity.device_id);
            let seen = Seen::of(state_snap.remote_head_cache.get(&self_ckey));
            let put = if transport.is_local_only() {
                None
            } else {
                Some(transport.put_device_heads(&self_doc, seen)?)
            };
            with_sync_state_mut(data_dir, |state| {
                for (k, v) in state_snap.set_ancestors {
                    state.set_ancestors.insert(k, v);
                }
                if let Some(put) = put {
                    remember_put(state, self_ckey, put, self_doc);
                }
            })?;

            Ok(SetSyncOutcome::Pulled {
                sync_set_id: mismatch.sync_set_id.clone(),
                local_set_id: meta_after.set_id,
                rev_id: local_rev.rev_id,
                from_device_name: mismatch.remote_device_name.clone(),
                blobs_downloaded,
                materialized,
            })
        }
    }
}

/// Allocates the next monotonic device-head publish sequence number, ensuring
/// active pushes and passive LAN head reads share one unified sequence space.
fn prepare_publication(
    data_dir: &Path,
    doc: &mut DeviceHeadsDoc,
    transport: &dyn SyncTransport,
    game_id: &str,
    work_key: &str,
) -> Result<(), String> {
    with_sync_state_mut(data_dir, |state| {
        // A user can opt out while blobs transfer. Conflict resolution can
        // also start from a cached head that predates the current preferences.
        if !transport.protected() || !history::active(state) {
            doc.play_history.clear();
        } else if state.history_preferences.excluded.contains(game_id) {
            doc.play_history.remove(work_key);
        }
        state.local_head_seq = state.local_head_seq.max(doc.seq).saturating_add(1);
        doc.seq = state.local_head_seq;
        doc.updated_at = library::now();
    })
}

/// Advances the persistent local head sequence when local saves change outside
/// an active push so passive LAN peers observe a strictly newer head snapshot.
pub(crate) fn bump_local_head_seq(data_dir: &Path) {
    let _ = with_sync_state_mut(data_dir, |state| {
        state.local_head_seq = state.local_head_seq.saturating_add(1);
    });
}

/// Records a local tombstone when a non-default save set is intentionally deleted
/// so future syncs propagate the deletion and do not resurrect it from older peers.
pub fn record_set_tombstone(
    data_dir: &Path,
    work_key: &str,
    sync_set_id: &str,
    last: Option<&SaveRevision>,
) -> Result<(), String> {
    if sync_set_id == DEFAULT_SET_NAME || !valid_work_key(work_key) || !valid_id(sync_set_id) {
        return Ok(());
    }
    let now = library::now();
    with_sync_state_mut(data_dir, |state| {
        let key = scope_key(work_key, sync_set_id);
        if let Some(last) = last {
            state.deleted_heads.insert(
                key,
                AncestorRef {
                    rev_id: last.rev_id.clone(),
                    content_digest: last.content_digest.clone(),
                },
            );
        } else {
            state.deleted_heads.remove(&key);
        }
        state
            .tombstones
            .entry(work_key.to_owned())
            .or_default()
            .insert(sync_set_id.to_owned(), now);
        state.local_head_seq = state.local_head_seq.saturating_add(1);
    })
}

/// Reads an immutable cached `RemoteRevision` by ID, validating its structure.
pub(crate) fn load_cached_remote_revision(data_dir: &Path, rev_id: &str) -> Option<RemoteRevision> {
    let path = cached_rev_path(data_dir, rev_id).ok()?;
    let bytes = fs::read(&path).ok()?;
    let rev = serde_json::from_slice::<RemoteRevision>(&bytes).ok()?;
    if rev.rev_id != rev_id || validate_remote_revision(&rev).is_err() {
        return None;
    }
    Some(rev)
}

/// Validates and stores an immutable `RemoteRevision` into `saves-sync/rev-cache/`
/// using write-once semantics so an already-cached revision ID can never be
/// overwritten/poisoned by another peer.
pub(crate) fn store_cached_remote_revision(
    data_dir: &Path,
    rev: &RemoteRevision,
) -> Result<(), String> {
    validate_remote_revision(rev)?;
    let path = cached_rev_path(data_dir, &rev.rev_id)?;
    let _guard = lock_sync_state();
    if let Ok(existing_bytes) = fs::read(&path)
        && let Ok(existing) = serde_json::from_slice::<RemoteRevision>(&existing_bytes)
        && existing.rev_id == rev.rev_id
    {
        if existing.content_digest == rev.content_digest
            && existing.work_key == rev.work_key
            && existing.sync_set_id == rev.sync_set_id
        {
            return Ok(());
        }
        return Err(format!(
            "refusing to overwrite cached revision {} with different content",
            rev.rev_id
        ));
    }
    write_json_atomic(&path, rev).map_err(|e| e.to_string())
}

/// Deletes cached manifests that no known device names any more, so that the
/// blobs of its past states can go. `grace` spares what arrived recently.
pub(crate) fn drop_unnamed_revisions(data_dir: &Path, grace: Duration) {
    let Ok(state) = load_sync_state(data_dir) else {
        return;
    };
    let mut named = BTreeSet::new();
    let cached = state.remote_head_cache.into_values().map(|c| c.doc);
    for doc in cached.chain(crate::sync_lan::inbox_docs(data_dir)) {
        let heads = doc.works.into_values().flat_map(BTreeMap::into_values);
        for head in heads.filter(|head| head.deleted_at.is_none()) {
            named.insert(head.head_rev);
            named.extend(head.pinned_revs);
        }
    }
    let Ok(entries) = fs::read_dir(rev_cache_dir(data_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let settled = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= grace));
        let is_named = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_none_or(|stem| named.contains(stem));
        if settled && !is_named {
            let _ = fs::remove_file(path);
        }
    }
}

/// Marks every CAS blob referenced by cached remote revisions (`saves-sync/rev-cache/`)
/// as reachable so `save_sets::prune_and_gc` never deletes pending LAN inbox blobs.
pub(crate) fn collect_sync_reachable_blobs(data_dir: &Path, reachable: &mut BTreeSet<String>) {
    let dir = rev_cache_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(rev) = serde_json::from_slice::<RemoteRevision>(&bytes)
        {
            for g in rev.groups {
                for f in g.files {
                    reachable.insert(f.sha256);
                }
            }
        }
    }
}

/// Builds a read-only `DeviceHeadsDoc` describing this device's currently
/// persisted save-set heads and tombstones across `games`. Never touches live
/// game directories; safe for passive LAN peer responses.
pub(crate) fn build_local_device_heads_doc(
    data_dir: &Path,
    games: &[LibraryGame],
) -> Result<DeviceHeadsDoc, String> {
    let _guard = saves::lock_profiles();
    let identity = load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    let state = load_sync_state(data_dir)?;
    let mut works: BTreeMap<String, BTreeMap<String, RemoteSetHead>> = BTreeMap::new();
    let mut latest_updated = identity.created_at;
    let mut play_history = BTreeMap::new();
    let mut subtitles = SubtitlePreferences {
        global: state.subtitles.global.clone(),
        ..Default::default()
    };

    for game in games {
        let Some(work_key) = resolve_work_key(game, &state, &identity.device_id, None) else {
            continue;
        };
        history::publish(&state, game, &work_key, &mut play_history);
        if let Some(data) = state.subtitles.games.get(&game.id) {
            subtitles.games.insert(work_key.clone(), data.clone());
        }
        let Ok(index) = ensure_game_sets(data_dir, &game.id, Some(work_key.clone())) else {
            continue;
        };
        for set_id in &index.set_ids {
            if index.temporary_revert_to.is_some() && index.active_set_id == *set_id {
                continue;
            }
            let Some(mut meta) = load_set_meta(data_dir, set_id) else {
                continue;
            };
            let Ok(ssid) = ensure_sync_set_id(data_dir, &index, &mut meta) else {
                continue;
            };
            let Some(head_rev_id) = meta.head_rev.as_deref() else {
                continue;
            };
            if meta.suppressed_push_rev.as_deref() == Some(head_rev_id) {
                continue;
            }
            let Some(head_rev) = load_revision(data_dir, &meta.set_id, head_rev_id) else {
                continue;
            };
            let pinned_ids: Vec<String> = list_set_revisions(data_dir, &meta.set_id)
                .into_iter()
                .filter(|r| r.kind == RevisionKind::Manual && r.pinned)
                .take(MAX_PINNED_REVS)
                .map(|r| migration::portable_pin(&state, r).rev_id)
                .collect();
            latest_updated = latest_updated.max(meta.updated_at);
            works.entry(work_key.clone()).or_default().insert(
                ssid.clone(),
                build_remote_set_head(
                    &ssid,
                    &meta,
                    &head_rev.rev_id,
                    &head_rev.content_digest,
                    pinned_ids,
                ),
            );
        }
    }

    for (wk, tombs) in &state.tombstones {
        if !valid_work_key(wk) {
            continue;
        }
        let entry = works.entry(wk.clone()).or_default();
        for (ssid, del_at) in tombs {
            if ssid == DEFAULT_SET_NAME || !valid_id(ssid) || entry.contains_key(ssid) {
                continue;
            }
            latest_updated = latest_updated.max(*del_at);
            entry.insert(ssid.clone(), deleted_head(&state, wk, ssid, *del_at));
        }
    }

    Ok(DeviceHeadsDoc {
        version: SYNC_SCHEMA_VERSION,
        device_id: identity.device_id,
        device_name: identity.device_name,
        platform: identity.platform,
        // Share the unified monotonic publish sequence with active pushes so
        // passive prefetch and active push never fight over timestamp vs counter seq.
        seq: state.local_head_seq.max(1),
        updated_at: latest_updated,
        subtitles,
        play_history,
        works,
    })
}

/// Resolves a `RemoteRevision` from either the local immutable revision cache
/// or a local `SaveRevision` belonging to any game in `games`.
pub(crate) fn load_local_remote_revision(
    data_dir: &Path,
    games: &[LibraryGame],
    rev_id: &str,
) -> Option<RemoteRevision> {
    if !valid_id(rev_id) {
        return None;
    }
    if let Some(cached) = load_cached_remote_revision(data_dir, rev_id) {
        return Some(cached);
    }
    let _guard = saves::lock_profiles();
    let identity = load_or_create_device_identity(data_dir).ok()?;
    let state = load_sync_state(data_dir).ok()?;
    for game in games {
        let Some(work_key) = resolve_work_key(game, &state, &identity.device_id, None) else {
            continue;
        };
        let Ok(index) = ensure_game_sets(data_dir, &game.id, Some(work_key.clone())) else {
            continue;
        };
        for set_id in &index.set_ids {
            let local_id = migration::local_id(&state, set_id, rev_id);
            let Some(mut rev) = load_revision(data_dir, set_id, local_id) else {
                continue;
            };
            let Some(mut meta) = load_set_meta(data_dir, set_id) else {
                continue;
            };
            let Ok(ssid) = ensure_sync_set_id(data_dir, &index, &mut meta) else {
                continue;
            };
            rev.rev_id = rev_id.to_owned();
            let kind = if rev.kind == RevisionKind::Manual && rev.pinned {
                SyncRevisionKind::ManualPinned
            } else {
                SyncRevisionKind::Head
            };
            let parent_refs = collect_parent_refs(data_dir, &meta.set_id, &rev);
            let known = state
                .set_ancestors
                .get(&scope_key(&work_key, &ssid))
                .cloned()
                .unwrap_or_default();
            let named = named_heads(&state, &work_key, &ssid);
            let recent_ancestors: Vec<AncestorRef> =
                merge_recent_ancestors(&parent_refs, &named, &[&known], MAX_RECENT_ANCESTORS)
                    .into_iter()
                    .filter(|a| a.rev_id != rev.rev_id)
                    .collect();
            let remote = RemoteRevision {
                version: SYNC_SCHEMA_VERSION,
                rev_id: rev.rev_id.clone(),
                parent_revs: wire_parents(&rev),
                recent_ancestors,
                work_key: work_key.clone(),
                sync_set_id: ssid,
                set_name: meta.name,
                compat: meta.compat,
                origin_device_id: rev
                    .origin_device_id
                    .unwrap_or_else(|| identity.device_id.clone()),
                origin_device_name: rev
                    .origin_device_name
                    .unwrap_or_else(|| identity.device_name.clone()),
                kind,
                label: rev.label,
                created_at: rev.created_at,
                groups: rev.groups,
                registry_groups: rev.registry_groups,
                total_bytes: rev.total_bytes,
                content_digest: rev.content_digest,
            };
            if validate_remote_revision(&remote).is_ok() {
                return Some(remote);
            }
        }
    }
    None
}

/// Captures the active save set's live files into CAS right after a game exits
/// so passive LAN peers immediately observe the latest progress.
#[cfg(any(not(windows), test))]
pub(crate) fn capture_active_head_after_run(
    data_dir: &Path,
    drive_c: &Path,
    game: &LibraryGame,
    reg_io: &dyn RegistryIo,
) {
    let _guard = saves::lock_profiles();
    let Ok(identity) = load_or_create_device_identity(data_dir) else {
        return;
    };
    let Ok(state) = load_sync_state(data_dir) else {
        return;
    };
    let work_key = resolve_work_key(game, &state, &identity.device_id, None);
    let Ok(index) = ensure_game_sets(data_dir, &game.id, work_key) else {
        return;
    };
    let roots = save_sets::build_roots(data_dir, drive_c, game);
    let _ = refresh_active_local_head(game, &index, &roots, reg_io, &identity);
}

// ---------------------------------------------------------------------------
// Tests (in-memory multi-device transport + full review scenario suite)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    mod many;
    #[cfg(windows)]
    mod windows;

    use super::*;
    use crate::save_archive::{GroupHint, PortableRegTree, SnapshotFile};
    use crate::save_sets::{delete_save_set_core, rename_save_set_core, save_game_sets};
    use crate::saves::{Anchor, LocationKind, TrackSource, TrackedLocation};
    use std::sync::Arc;
    use std::time::Duration;

    struct MemoryRegistry {
        trees: Mutex<BTreeMap<String, PortableRegTree>>,
    }

    impl MemoryRegistry {
        fn new() -> Self {
            Self {
                trees: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl RegistryIo for MemoryRegistry {
        fn export_trees(
            &self,
            roots: &[String],
        ) -> Result<BTreeMap<String, PortableRegTree>, String> {
            let guard = self.trees.lock().unwrap();
            let mut out = BTreeMap::new();
            for r in roots {
                if let Some(t) = guard.get(r) {
                    out.insert(r.clone(), t.clone());
                }
            }
            Ok(out)
        }

        fn restore_trees(
            &self,
            managed_roots: &[String],
            trees: &BTreeMap<String, PortableRegTree>,
        ) -> Result<usize, String> {
            let mut guard = self.trees.lock().unwrap();
            for r in managed_roots {
                guard.remove(r);
            }
            for (k, v) in trees {
                guard.insert(k.clone(), v.clone());
            }
            Ok(trees.len())
        }

        fn import_reg_file(&self, _reg_path: &Path) -> Result<usize, String> {
            Ok(0)
        }
    }

    #[derive(Default)]
    struct MemoryRemoteInner {
        repo: Option<RemoteRepoMeta>,
        heads: BTreeMap<String, (String, DeviceHeadsDoc)>,
        revs: BTreeMap<String, RemoteRevision>,
        blobs: BTreeMap<String, Vec<u8>>,
        etag_seq: u64,
        fail_put_blob: bool,
        get_head_304s: usize,
        get_rev_calls: usize,
    }

    #[derive(Clone)]
    struct MemorySyncTransport {
        id: String,
        inner: Arc<Mutex<MemoryRemoteInner>>,
    }

    impl MemorySyncTransport {
        fn new() -> Self {
            Self {
                id: "mem:test".into(),
                inner: Arc::new(Mutex::new(MemoryRemoteInner::default())),
            }
        }
    }

    impl SyncTransport for MemorySyncTransport {
        fn protected(&self) -> bool {
            self.id == "mem:protected"
        }
        fn transport_id(&self) -> &str {
            &self.id
        }

        fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
            let mut g = self.inner.lock().unwrap();
            if let Some(ref repo) = g.repo {
                return Ok(repo.clone());
            }
            let repo = RemoteRepoMeta {
                version: SYNC_SCHEMA_VERSION,
                repo_id: new_random_id("repo"),
                created_at: library::now(),
                encryption: None,
            };
            g.repo = Some(repo.clone());
            Ok(repo)
        }

        fn list_devices(&self) -> Result<Vec<String>, String> {
            let g = self.inner.lock().unwrap();
            Ok(g.heads.keys().cloned().collect())
        }

        fn get_device_heads(
            &self,
            device_id: &str,
            if_none_match: Option<&str>,
        ) -> Result<HeadFetchResult, String> {
            let mut g = self.inner.lock().unwrap();
            let Some((etag, doc)) = g.heads.get(device_id).cloned() else {
                return Ok(HeadFetchResult::NotFound);
            };
            if if_none_match == Some(etag.as_str()) {
                g.get_head_304s += 1;
                return Ok(HeadFetchResult::NotModified);
            }
            Ok(HeadFetchResult::Fetched {
                doc: Box::new(doc),
                etag: Some(etag),
            })
        }

        fn put_device_heads(
            &self,
            doc: &DeviceHeadsDoc,
            seen: Seen<'_>,
        ) -> Result<HeadPut, String> {
            let mut g = self.inner.lock().unwrap();
            let current = g.heads.get(&doc.device_id).map(|(etag, _)| etag.as_str());
            if seen != Seen::Untagged && seen != current.map_or(Seen::Absent, Seen::Tag) {
                return Ok(HeadPut::Changed);
            }
            g.etag_seq += 1;
            let etag = format!("etag-{}", g.etag_seq);
            g.heads
                .insert(doc.device_id.clone(), (etag.clone(), doc.clone()));
            Ok(HeadPut::Written(Some(etag)))
        }

        fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
            let mut g = self.inner.lock().unwrap();
            g.get_rev_calls += 1;
            Ok(g.revs.get(rev_id).cloned())
        }

        fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
            let mut g = self.inner.lock().unwrap();
            g.revs.insert(rev.rev_id.clone(), rev.clone());
            Ok(())
        }

        fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
            let g = self.inner.lock().unwrap();
            Ok(shas
                .iter()
                .filter(|s| g.blobs.contains_key(*s))
                .cloned()
                .collect())
        }

        fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
            let g = self.inner.lock().unwrap();
            g.blobs
                .get(sha256)
                .cloned()
                .ok_or_else(|| format!("blob not found: {sha256}"))
        }

        fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
            let mut g = self.inner.lock().unwrap();
            if g.fail_put_blob {
                return Err("simulated network disconnect during blob upload".into());
            }
            g.blobs.insert(sha256.to_owned(), encoded.to_vec());
            Ok(())
        }
    }

    struct TestDevice {
        root: PathBuf,
        data_dir: PathBuf,
        game_dir: PathBuf,
        drive_c: PathBuf,
        game: LibraryGame,
        reg: MemoryRegistry,
    }

    impl TestDevice {
        fn new(
            label: &str,
            game_id: &str,
            vndb_id: Option<&str>,
            exe_bytes: &[u8],
            codepage: u32,
        ) -> Self {
            let root = std::env::temp_dir().join(new_random_id(&format!("hitode_sync_{label}")));
            let data_dir = root.join("data");
            let game_dir = root.join("game");
            let drive_c = root.join("drive_c");
            fs::create_dir_all(&data_dir).unwrap();
            fs::create_dir_all(game_dir.join("savedata")).unwrap();
            fs::create_dir_all(&drive_c).unwrap();
            fs::write(game_dir.join("game.exe"), exe_bytes).unwrap();

            rename_device_identity(&data_dir, label).unwrap();

            let vndb = vndb_id.map(|id| crate::metadata::Novel {
                id: id.to_owned(),
                title: "Test VN".into(),
                alttitle: None,
                aliases: Vec::new(),
                released: None,
                description: None,
                developers: Vec::new(),
                image: None,
                cover: None,
            });
            let game = LibraryGame {
                works: Vec::new(),
                custom_cover: None,
                immersive_cover: None,
                id: game_id.to_owned(),
                title: "Test VN".into(),
                folder: game_dir.clone(),
                exe: "game.exe".into(),
                codepage,
                added_at: 1,
                last_played: None,
                play_seconds: 0,
                favorite: false,
                nsfw: false,
                vndb,
                sessions: Vec::new(),
                offline: None,
                daily: BTreeMap::new(),
                last_run: None,
                setup: None,
                program_files: None,
            };

            let wk = vndb_id.map(|id| format!("vndb:{id}"));
            let idx = ensure_game_sets(&data_dir, game_id, wk).unwrap();
            let mut meta = load_set_meta(&data_dir, &idx.active_set_id).unwrap();
            meta.profile.locations.push(TrackedLocation {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
                source: TrackSource::Auto,
                enabled: true,
                observed_files: Vec::new(),
                last_seen_at: 1,
                write_count: 1,
                shared_split: false,
            });
            save_set_meta(&data_dir, &meta).unwrap();

            Self {
                root,
                data_dir,
                game_dir,
                drive_c,
                game,
                reg: MemoryRegistry::new(),
            }
        }

        fn roots(&self) -> HostRoots<'_> {
            HostRoots {
                data_dir: &self.data_dir,
                game_folder: &self.game_dir,
                exe: &self.game.exe,
                drive_c: &self.drive_c,
                program_files: None,
                codepage: self.game.codepage,
            }
        }

        /// Links the game to an entry outside VNDB.
        fn link(&mut self, source: &str, id: &str, bangumi: Option<&str>) {
            let work = serde_json::json!({
                "source": source, "id": id, "title": "Test VN", "bangumi": bangumi,
            });
            self.game.works = vec![serde_json::from_value(work).unwrap()];
        }

        fn synced_key(&self, transport: &dyn SyncTransport) -> String {
            self.sync(transport).unwrap().work_key.unwrap()
        }

        fn write_save(&self, name: &str, data: &[u8]) {
            let p = self.game_dir.join("savedata").join(name);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, data).unwrap();
        }

        fn read_save(&self, name: &str) -> Option<Vec<u8>> {
            fs::read(self.game_dir.join("savedata").join(name)).ok()
        }

        fn sync(&self, transport: &dyn SyncTransport) -> Result<GameSyncReport, String> {
            sync_game_core(&self.game, &self.roots(), &self.reg, transport, &|| false)
        }

        fn create_populated_set(
            &self,
            work_key: &str,
            name: &str,
            filename: &str,
            bytes: &[u8],
        ) -> SaveSetMeta {
            let mut set = create_save_set_core(
                &self.data_dir,
                &self.game.id,
                Some(work_key.to_owned()),
                name.to_owned(),
                None,
                None,
            )
            .unwrap();
            let cas = CasStore::new(&self.data_dir);
            let (sha, _) = cas.put_blob(filename, bytes).unwrap();
            let groups = vec![SnapshotGroup {
                group_id: "primary".into(),
                hint: GroupHint {
                    anchor: Anchor::GameDir,
                    path: "savedata".into(),
                    kind: LocationKind::Directory,
                },
                files: vec![SnapshotFile {
                    rel: filename.to_owned(),
                    sha256: sha,
                    size: bytes.len() as u64,
                    mtime_ms: 1,
                }],
            }];
            let rev = SaveRevision {
                version: STORE_VERSION,
                rev_id: new_random_id("rev"),
                parent_rev: None,
                extra_parents: Vec::new(),
                set_id: set.set_id.clone(),
                kind: RevisionKind::ActiveHead,
                pinned: false,
                label: None,
                origin_device_id: None,
                origin_device_name: None,
                created_at: library::now(),
                content_digest: compute_content_digest(&groups, &[]),
                groups,
                registry_groups: Vec::new(),
                total_bytes: bytes.len() as u64,
            };
            save_revision(&self.data_dir, &rev).unwrap();
            set.head_rev = Some(rev.rev_id);
            set.updated_at = library::now();
            save_set_meta(&self.data_dir, &set).unwrap();
            set
        }
    }

    impl Drop for TestDevice {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // spec: HOST-SAVE-12
    #[test]
    fn devices_meet_at_a_work_vndb_does_not_list() {
        let remote = MemorySyncTransport::new();
        let mut a = TestDevice::new("A", "ga", None, b"EXE", 932);
        let mut b = TestDevice::new("B", "gb", None, b"EXE", 932);
        a.link("bangumi", "41", None);
        b.link("nextmoe", "7", Some("41"));
        a.write_save("1.sav", b"from A");
        assert_eq!(a.synced_key(&remote), "bangumi:41");
        assert_eq!(b.synced_key(&remote), "bangumi:41");
        assert_eq!(b.read_save("1.sav").unwrap(), b"from A");

        // Another edition of the work is recognized but never overwrites.
        let mut c = TestDevice::new("C", "gc", None, b"PATCHED", 936);
        c.link("bangumi", "41", None);
        let report = c.sync(&remote).unwrap();
        assert_eq!(report.work_key.as_deref(), Some("bangumi:41"));
        assert!(matches!(
            report.outcomes[..],
            [SetSyncOutcome::CompatForkRequired(_)]
        ));
        assert!(c.read_save("1.sav").is_none());
    }

    // spec: HOST-SAVE-12
    #[test]
    fn linking_a_work_never_parts_devices_in_sync() {
        let remote = MemorySyncTransport::new();
        let mut a = TestDevice::new("A", "ga", None, b"EXE", 932);
        let b = TestDevice::new("B", "gb", None, b"EXE", 932);
        a.write_save("1.sav", b"one");
        let exe = a.synced_key(&remote);
        assert!(exe.starts_with("exe:"));
        assert_eq!(b.synced_key(&remote), exe);

        a.link("bangumi", "41", None);
        a.write_save("1.sav", b"two");
        assert_eq!(a.synced_key(&remote), exe);
        assert_eq!(b.synced_key(&remote), exe);
        assert_eq!(b.read_save("1.sav").unwrap(), b"two");
        b.write_save("1.sav", b"three");
        b.sync(&remote).unwrap();
        a.sync(&remote).unwrap();
        assert_eq!(a.read_save("1.sav").unwrap(), b"three");
    }

    // spec: HOST-SAVE-12
    #[test]
    fn a_later_vndb_entry_keeps_the_key_that_other_devices_use() {
        let remote = MemorySyncTransport::new();
        let vndb = |device: &mut TestDevice| {
            device.game.works[0].vndb = Some("v5".into());
            device.game.vndb = Some(crate::metadata::Novel {
                id: "v5".into(),
                ..Default::default()
            });
        };
        let mut a = TestDevice::new("A", "ga", None, b"EXE", 932);
        let mut b = TestDevice::new("B", "gb", None, b"EXE", 932);
        a.link("bangumi", "41", None);
        b.link("bangumi", "41", None);
        a.write_save("1.sav", b"one");
        a.sync(&remote).unwrap();
        b.sync(&remote).unwrap();
        vndb(&mut a);
        a.write_save("1.sav", b"two");
        assert_eq!(a.synced_key(&remote), "bangumi:41");
        assert_eq!(b.synced_key(&remote), "bangumi:41");
        assert_eq!(b.read_save("1.sav").unwrap(), b"two");

        // A device alone at VNDB moves to one that knows only Bangumi, takes
        // its history along and leaves nothing behind.
        let remote = MemorySyncTransport::new();
        let mut c = TestDevice::new("C", "gc", None, b"EXE", 932);
        let mut d = TestDevice::new("D", "gd", None, b"EXE", 932);
        c.link("bangumi", "41", None);
        d.link("bangumi", "41", None);
        vndb(&mut c);
        c.write_save("1.sav", b"same");
        d.write_save("1.sav", b"same");
        assert_eq!(c.synced_key(&remote), "vndb:v5");
        assert_eq!(d.synced_key(&remote), "bangumi:41");
        assert_eq!(c.synced_key(&remote), "bangumi:41");
        let id = load_or_create_device_identity(&c.data_dir)
            .unwrap()
            .device_id;
        let published = |id: &str| -> Vec<String> {
            let state = remote.inner.lock().unwrap();
            state.heads[id].1.works.keys().cloned().collect()
        };
        assert_eq!(published(&id), ["bangumi:41"]);
        c.write_save("1.sav", b"newer");
        c.sync(&remote).unwrap();
        d.sync(&remote).unwrap();
        assert_eq!(d.read_save("1.sav").unwrap(), b"newer");
        assert_eq!(c.synced_key(&remote), "bangumi:41");
    }

    // spec: HOST-SAVE-8
    #[test]
    fn device_identity_and_work_key_resolution_priority() {
        let dev = TestDevice::new("MacBook", "g_local", Some("v42"), b"EXE_A", 932);
        let id1 = load_or_create_device_identity(&dev.data_dir).unwrap();
        let id2 = load_or_create_device_identity(&dev.data_dir).unwrap();
        assert_eq!(id1.device_id, id2.device_id);
        assert_eq!(id1.device_name, "MacBook");
        assert_eq!(id1.custom_name, Some(true));

        // Fresh/legacy generic identities follow the system device name until explicitly renamed.
        let prev_sys = SYSTEM_DEVICE_NAME
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        set_system_device_name("Device-Alpha");
        let fresh_dir = dev.root.join("fresh_sys_name");
        let fresh = load_or_create_device_identity(&fresh_dir).unwrap();
        assert_eq!(fresh.device_name, "Device-Alpha");
        assert_eq!(fresh.custom_name, Some(false));

        // Legacy generic placeholder ("Android") upgrades automatically to OS Settings name.
        let legacy_dir = dev.root.join("legacy_generic");
        let legacy_path = device_identity_path(&legacy_dir);
        write_json_atomic(
            &legacy_path,
            &serde_json::json!({
                "version": SYNC_SCHEMA_VERSION,
                "deviceId": "dev_legacy01",
                "deviceName": "Android",
                "platform": "android",
                "createdAt": 1
            }),
        )
        .unwrap();
        let upgraded = load_or_create_device_identity(&legacy_dir).unwrap();
        assert_eq!(upgraded.device_name, "Device-Alpha");
        assert_eq!(upgraded.custom_name, Some(false));

        // Tracking continues when OS Settings name changes, until user renames in-app.
        set_system_device_name("Device-Beta");
        let refreshed = load_or_create_device_identity(&legacy_dir).unwrap();
        assert_eq!(refreshed.device_name, "Device-Beta");

        rename_device_identity(&legacy_dir, "Custom Handheld").unwrap();
        set_system_device_name("Device-Gamma");
        let pinned = load_or_create_device_identity(&legacy_dir).unwrap();
        assert_eq!(pinned.device_name, "Custom Handheld");
        assert_eq!(pinned.custom_name, Some(true));

        *SYSTEM_DEVICE_NAME.lock().unwrap_or_else(|p| p.into_inner()) = prev_sys;

        let state = load_sync_state(&dev.data_dir).unwrap();
        assert_eq!(
            resolve_work_key(&dev.game, &state, &id1.device_id, Some(&dev.game_dir)).as_deref(),
            Some("vndb:v42")
        );

        set_work_key_override(&dev.data_dir, &dev.game.id, Some("manual:custom_1")).unwrap();
        let state = load_sync_state(&dev.data_dir).unwrap();
        assert_eq!(
            resolve_work_key(&dev.game, &state, &id1.device_id, Some(&dev.game_dir)).as_deref(),
            Some("manual:custom_1")
        );

        set_work_key_override(&dev.data_dir, &dev.game.id, None).unwrap();
        let mut no_vndb = dev.game.clone();
        no_vndb.vndb = None;
        let state = load_sync_state(&dev.data_dir).unwrap();
        let wk = resolve_work_key(&no_vndb, &state, &id1.device_id, Some(&dev.game_dir)).unwrap();
        assert!(wk.starts_with("exe:"));

        no_vndb.exe = "nonexistent.exe".into();
        assert!(resolve_work_key(&no_vndb, &state, &id1.device_id, Some(&dev.game_dir)).is_none());

        // Game-running guard blocks sync immediately.
        let remote = MemorySyncTransport::new();
        assert!(sync_game_core(&dev.game, &dev.roots(), &dev.reg, &remote, &|| true).is_err());
    }

    // spec: HOST-VNDB-8
    #[test]
    fn publication_checks_preferences_again_after_transfers() {
        let mut dev = TestDevice::new("A", "a", Some("v100"), b"EXE", 932);
        dev.game.play_seconds = 60;
        let mut transport = MemorySyncTransport::new();
        transport.id = "mem:protected".into();
        let mut doc =
            build_local_device_heads_doc(&dev.data_dir, std::slice::from_ref(&dev.game)).unwrap();
        let key = doc.play_history.keys().next().unwrap().clone();
        let mut cached = doc.clone();
        with_sync_state_mut(&dev.data_dir, |state| {
            state
                .history_preferences
                .excluded
                .insert(dev.game.id.clone());
        })
        .unwrap();
        prepare_publication(&dev.data_dir, &mut doc, &transport, &dev.game.id, &key).unwrap();
        assert!(doc.play_history.is_empty());
        with_sync_state_mut(&dev.data_dir, |state| {
            state.history_preferences.disabled = true
        })
        .unwrap();
        prepare_publication(&dev.data_dir, &mut cached, &transport, "other", "other").unwrap();
        assert!(cached.play_history.is_empty());
        assert!(cached.seq > doc.seq);
    }

    // spec: HOST-VNDB-8
    #[test]
    fn unreadable_sync_preferences_never_publish_or_overwrite_state() {
        let mut dev = TestDevice::new("A", "a", Some("v100"), b"EXE", 932);
        dev.game.play_seconds = 60;
        let path = sync_state_path(&dev.data_dir);
        let mut remote = MemorySyncTransport::new();
        remote.id = "mem:protected".into();
        with_sync_state_mut(&dev.data_dir, |s| s.history_preferences.disabled = true).unwrap();
        let original = fs::read(&path).unwrap();
        let broken = &original[..original.len() / 2];
        fs::write(&path, broken).unwrap();
        assert!(dev.sync(&remote).is_err());
        assert!(
            build_local_device_heads_doc(&dev.data_dir, std::slice::from_ref(&dev.game)).is_err()
        );
        assert!(with_sync_state_mut(&dev.data_dir, |_| ()).is_err());
        assert_eq!(fs::read(&path).unwrap(), broken);
        assert!(remote.inner.lock().unwrap().heads.is_empty());
        fs::write(&path, br#"{"version":999}"#).unwrap();
        assert!(load_sync_state(&dev.data_dir).is_err());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(load_sync_state(&dev.data_dir).is_err());
        fs::remove_dir(&path).unwrap();
        assert!(
            !load_sync_state(&dev.data_dir)
                .unwrap()
                .history_preferences
                .disabled
        );
        fs::write(&path, original).unwrap();
        let doc =
            build_local_device_heads_doc(&dev.data_dir, std::slice::from_ref(&dev.game)).unwrap();
        assert!(doc.play_history.is_empty());
    }

    // spec: HOST-VNDB-8
    #[test]
    fn history_defaults_on_is_protected_and_deduplicated() {
        let mut remote = MemorySyncTransport::new();
        let mut a = TestDevice::new("A", "a", Some("v100"), b"EXE", 932);
        let b = TestDevice::new("B", "b", Some("v100"), b"EXE", 932);
        a.game.play_seconds = 70;
        a.game.daily.insert("2026-01-01".into(), 70);
        with_sync_state_mut(&b.data_dir, |s| {
            s.history_preferences.excluded.insert(b.game.id.clone());
        })
        .unwrap();
        a.sync(&remote).unwrap();
        assert!(
            remote
                .inner
                .lock()
                .unwrap()
                .heads
                .values()
                .all(|(_, d)| d.play_history.is_empty())
        );
        remote.id = "mem:protected".into();
        a.sync(&remote).unwrap();
        b.sync(&remote).unwrap();
        let mut shown = b.game.clone();
        history::present(&b.data_dir, std::slice::from_mut(&mut shown));
        assert_eq!(shown.play_seconds, 0);
        with_sync_state_mut(&b.data_dir, |s| {
            s.history_preferences.excluded.remove(&b.game.id);
        })
        .unwrap();
        b.sync(&remote).unwrap();
        b.sync(&remote).unwrap();
        history::present(&b.data_dir, std::slice::from_mut(&mut shown));
        assert_eq!(shown.play_seconds, 70);
        assert_eq!(shown.daily["2026-01-01"], 70);
        assert_eq!(b.game.play_seconds, 0);
        with_sync_state_mut(&b.data_dir, |s| s.history_preferences.disabled = true).unwrap();
        let mut hidden = b.game.clone();
        history::present(&b.data_dir, std::slice::from_mut(&mut hidden));
        assert_eq!(hidden.play_seconds, 0);
        with_sync_state_mut(&a.data_dir, |s| s.history_preferences.disabled = true).unwrap();
        a.sync(&remote).unwrap();
        assert!(
            remote
                .inner
                .lock()
                .unwrap()
                .heads
                .values()
                .all(|(_, d)| d.play_history.is_empty())
        );
    }

    // spec: HOST-SAVE-8, HOST-OVL-11
    #[test]
    fn subtitle_sharing_requires_protection_and_opt_in_at_both_ends() {
        let mut remote = MemorySyncTransport::new();
        let a = TestDevice::new("A", "a", Some("v100"), b"EXE", 932);
        let b = TestDevice::new("B", "b", Some("v100"), b"EXE", 932);
        let table = serde_json::json!({ "terms": "", "names": "", "edits": { "花": 1_766_000_000_000_u64 } });
        let data = SharedGame {
            sources: vec!["hint".into()],
            vocabulary: BTreeMap::from([("en".into(), serde_json::from_value(table).unwrap())]),
            ..Default::default()
        };
        with_sync_state_mut(&a.data_dir, |state| {
            state.subtitles.games.insert("a".into(), data.clone())
        })
        .unwrap();
        a.sync(&remote).unwrap();
        assert!(
            remote
                .inner
                .lock()
                .unwrap()
                .heads
                .values()
                .all(|(_, doc)| doc.subtitles.is_empty())
        );
        remote.id = "mem:protected".into();
        a.sync(&remote).unwrap();
        assert!(b.sync(&remote).unwrap().subtitles.is_empty());
        with_sync_state_mut(&b.data_dir, |state| {
            state
                .subtitles
                .games
                .insert("b".into(), SharedGame::default())
        })
        .unwrap();
        assert_eq!(
            b.sync(&remote).unwrap().subtitles,
            [SharedSubtitles {
                game: data,
                global: BTreeMap::new()
            }]
        );
    }

    // spec: HOST-SAVE-8
    #[test]
    fn fast_forward_push_and_pull_between_two_devices_with_different_game_ids() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "game_mac_1", Some("v100"), b"EXE_V1", 932);
        let phone = TestDevice::new("iPhone", "game_ios_99", Some("v100"), b"EXE_V1", 932);

        mac.write_save("slot01.sav", b"chapter-1-progress");
        let rep_push = mac.sync(&remote).unwrap();
        assert!(rep_push.head_published);
        assert!(matches!(
            rep_push.outcomes.as_slice(),
            [SetSyncOutcome::Pushed {
                blobs_uploaded: 1,
                ..
            }]
        ));

        let rep_noop = mac.sync(&remote).unwrap();
        assert!(!rep_noop.head_published);
        assert!(matches!(
            rep_noop.outcomes.as_slice(),
            [SetSyncOutcome::UpToDate { .. }]
        ));

        let rep_pull = phone.sync(&remote).unwrap();
        assert!(rep_pull.head_published);
        assert!(matches!(
            rep_pull.outcomes.as_slice(),
            [SetSyncOutcome::Pulled {
                blobs_downloaded: 1,
                materialized: true,
                ..
            }]
        ));
        assert_eq!(
            phone.read_save("slot01.sav").as_deref(),
            Some(b"chapter-1-progress".as_slice())
        );

        phone.write_save("slot01.sav", b"chapter-2-progress");
        phone.sync(&remote).unwrap();

        let rep_mac_pull = mac.sync(&remote).unwrap();
        assert!(matches!(
            rep_mac_pull.outcomes.as_slice(),
            [SetSyncOutcome::Pulled {
                materialized: true,
                ..
            }]
        ));
        assert_eq!(
            mac.read_save("slot01.sav").as_deref(),
            Some(b"chapter-2-progress".as_slice())
        );

        let mac_idx = ensure_game_sets(&mac.data_dir, &mac.game.id, None).unwrap();
        let revs = list_set_revisions(&mac.data_dir, &mac_idx.active_set_id);
        assert!(revs.iter().any(|r| r.kind == RevisionKind::PreSync));
    }

    // spec: HOST-SAVE-8
    #[test]
    fn identical_initial_saves_fast_forward_even_when_one_device_advances_before_peer_syncs() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "g1", Some("v200"), b"EXE", 932);
        let android = TestDevice::new("Android", "g2", Some("v200"), b"EXE", 932);

        // Both devices start independently with the exact same save file.
        mac.write_save("global.sav", b"identical-initial-data");
        android.write_save("global.sav", b"identical-initial-data");

        // Mac snapshots & pushes initial save, then advances BEFORE Android ever syncs.
        mac.sync(&remote).unwrap();
        mac.write_save("global.sav", b"mac-advanced-ch2");
        mac.sync(&remote).unwrap();

        // Android snapshots its untouched initial save (different rev_id, same digest as Mac's ancestor):
        // digest-aware lineage MUST fast-forward instead of raising a false conflict!
        let rep = android.sync(&remote).unwrap();
        assert!(
            matches!(
                rep.outcomes.as_slice(),
                [SetSyncOutcome::Pulled {
                    materialized: true,
                    ..
                }]
            ),
            "expected digest-ancestor FastForwardPull, got {:?}",
            rep.outcomes
        );
        assert_eq!(
            android.read_save("global.sav").as_deref(),
            Some(b"mac-advanced-ch2".as_slice())
        );
    }

    // spec: HOST-SAVE-8
    #[test]
    fn lagging_third_device_reports_remote_divergence_rejects_keep_local_and_converges() {
        let remote = MemorySyncTransport::new();
        let dev_a = TestDevice::new("MacBook", "g_a", Some("v310"), b"EXE", 932);
        let dev_b = TestDevice::new("iPhone", "g_b", Some("v310"), b"EXE", 932);
        let dev_c = TestDevice::new("Android", "g_c", Some("v310"), b"EXE", 932);

        // All 3 devices start on base revision X.
        dev_a.write_save("slot01.sav", b"base-X");
        dev_a.sync(&remote).unwrap();
        dev_b.sync(&remote).unwrap();
        dev_c.sync(&remote).unwrap();

        // Both A and B play offline and push divergent heads A1 and B1.
        dev_a.write_save("slot01.sav", b"branch-A1");
        dev_b.write_save("slot01.sav", b"branch-B1");
        dev_a.sync(&remote).unwrap();
        // B pushes directly via its own device shard (simulating offline concurrent push before pulling A1).
        let b_idx = ensure_game_sets(&dev_b.data_dir, &dev_b.game.id, None).unwrap();
        let mut b_meta = load_set_meta(&dev_b.data_dir, &b_idx.active_set_id).unwrap();
        let b_rev = capture_live_snapshot(
            &mut b_meta,
            &dev_b.roots(),
            &dev_b.reg,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
            &[],
        )
        .unwrap();
        let b_id = load_or_create_device_identity(&dev_b.data_dir).unwrap();
        let b_ctx = UploadContext {
            data_dir: &dev_b.data_dir,
            transport: &remote,
            identity: &b_id,
            work_key: "vndb:v310",
            sync_set_id: DEFAULT_SET_NAME,
        };
        let b_parents = collect_parent_refs(&dev_b.data_dir, &b_meta.set_id, &b_rev);
        upload_revision_and_blobs(&b_ctx, &b_rev, &b_meta, b_parents, SyncRevisionKind::Head)
            .unwrap();
        let mut b_doc = empty_device_heads(&b_id);
        b_doc.seq = 2;
        b_doc.works.entry("vndb:v310".into()).or_default().insert(
            DEFAULT_SET_NAME.into(),
            build_remote_set_head(
                DEFAULT_SET_NAME,
                &b_meta,
                &b_rev.rev_id,
                &b_rev.content_digest,
                Vec::new(),
            ),
        );
        remote.put_device_heads(&b_doc, Seen::Untagged).unwrap();

        // Lagging device C (still on X) syncs: MUST report RemoteDivergence, NOT LocalVsRemote!
        let c_rep = dev_c.sync(&remote).unwrap();
        let conflict = match c_rep.outcomes.as_slice() {
            [SetSyncOutcome::Conflict(c)] => (**c).clone(),
            other => panic!("expected RemoteDivergence conflict, got {other:?}"),
        };
        assert_eq!(conflict.kind, ConflictKind::RemoteDivergence);
        assert!(conflict.local.is_none());
        assert_eq!(conflict.remote_branches.len(), 2);

        // KeepLocal MUST be rejected so C cannot roll back A1 and B1 to X!
        assert!(
            resolve_conflict_core(
                &dev_c.game,
                &conflict,
                &ConflictResolution::KeepLocal,
                &dev_c.roots(),
                &dev_c.reg,
                &remote,
                &|| false,
            )
            .is_err()
        );

        // C resolves with KeepAllRemote choosing B1 to launch and forking A1.
        resolve_conflict_core(
            &dev_c.game,
            &conflict,
            &ConflictResolution::KeepAllRemote {
                launch_rev_id: b_rev.rev_id.clone(),
                fork_set_names: BTreeMap::new(),
            },
            &dev_c.roots(),
            &dev_c.reg,
            &remote,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            dev_c.read_save("slot01.sav").as_deref(),
            Some(b"branch-B1".as_slice())
        );

        // Both A and B now converge cleanly without conflict!
        let a_after = dev_a.sync(&remote).unwrap();
        assert!(
            a_after
                .outcomes
                .iter()
                .all(|o| !matches!(o, SetSyncOutcome::Conflict(_)))
        );
        assert_eq!(
            dev_a.read_save("slot01.sav").as_deref(),
            Some(b"branch-B1".as_slice())
        );
        let b_after = dev_b.sync(&remote).unwrap();
        assert!(
            b_after
                .outcomes
                .iter()
                .all(|o| !matches!(o, SetSyncOutcome::Conflict(_)))
        );

        // Fresh 4th device seeing concurrent remote heads before resolution also gets RemoteDivergence (no wall-clock pick).
        let remote2 = MemorySyncTransport::new();
        let d1 = TestDevice::new("D1", "g1", Some("v311"), b"EXE", 932);
        let d2 = TestDevice::new("D2", "g2", Some("v311"), b"EXE", 932);
        let fresh = TestDevice::new("Fresh", "g3", Some("v311"), b"EXE", 932);
        d1.write_save("slot01.sav", b"from-d1");
        d1.sync(&remote2).unwrap();
        // Publish D2 concurrently without pulling D1.
        d2.write_save("slot01.sav", b"from-d2");
        let d2_idx = ensure_game_sets(&d2.data_dir, &d2.game.id, None).unwrap();
        let mut d2_meta = load_set_meta(&d2.data_dir, &d2_idx.active_set_id).unwrap();
        let d2_rev = capture_live_snapshot(
            &mut d2_meta,
            &d2.roots(),
            &d2.reg,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
            &[],
        )
        .unwrap();
        let d2_id = load_or_create_device_identity(&d2.data_dir).unwrap();
        let d2_ctx = UploadContext {
            data_dir: &d2.data_dir,
            transport: &remote2,
            identity: &d2_id,
            work_key: "vndb:v311",
            sync_set_id: DEFAULT_SET_NAME,
        };
        upload_revision_and_blobs(
            &d2_ctx,
            &d2_rev,
            &d2_meta,
            Vec::new(),
            SyncRevisionKind::Head,
        )
        .unwrap();
        let mut d2_doc = empty_device_heads(&d2_id);
        d2_doc.works.entry("vndb:v311".into()).or_default().insert(
            DEFAULT_SET_NAME.into(),
            build_remote_set_head(
                DEFAULT_SET_NAME,
                &d2_meta,
                &d2_rev.rev_id,
                &d2_rev.content_digest,
                Vec::new(),
            ),
        );
        remote2.put_device_heads(&d2_doc, Seen::Untagged).unwrap();

        let fresh_rep = fresh.sync(&remote2).unwrap();
        assert!(matches!(
            fresh_rep.outcomes.as_slice(),
            [SetSyncOutcome::Conflict(c)] if c.kind == ConflictKind::RemoteDivergence
        ));
    }

    // spec: HOST-SAVE-8
    #[test]
    fn stale_conflict_is_rejected_if_player_plays_again_before_resolving() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "g_mac", Some("v320"), b"EXE", 932);
        let phone = TestDevice::new("iPhone", "g_ios", Some("v320"), b"EXE", 932);

        mac.write_save("slot01.sav", b"base");
        mac.sync(&remote).unwrap();
        phone.sync(&remote).unwrap();

        mac.write_save("slot01.sav", b"mac-v2");
        phone.write_save("slot01.sav", b"phone-v2");
        phone.sync(&remote).unwrap();

        let rep = mac.sync(&remote).unwrap();
        let conflict = match rep.outcomes.as_slice() {
            [SetSyncOutcome::Conflict(c)] => (**c).clone(),
            other => panic!("expected Conflict, got {other:?}"),
        };

        // Player plays again on Mac BEFORE resolving the conflict!
        mac.write_save("slot01.sav", b"mac-v3-newer");
        let err = resolve_conflict_core(
            &mac.game,
            &conflict,
            &ConflictResolution::KeepLocal,
            &mac.roots(),
            &mac.reg,
            &remote,
            &|| false,
        )
        .unwrap_err();
        assert!(err.contains("stale"), "expected stale error, got: {err}");
    }

    // spec: HOST-SAVE-8
    #[test]
    fn cross_scope_remote_revision_is_rejected_and_healthy_sets_still_sync() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "g_mac", Some("v330"), b"EXE", 932);
        let phone = TestDevice::new("iPhone", "g_ios", Some("v330"), b"EXE", 932);

        // Mac pushes healthy default save for v330.
        mac.write_save("slot01.sav", b"healthy-v330");
        mac.sync(&remote).unwrap();

        // Rogue device publishes a valid revision belonging to a DIFFERENT work (vndb:v999)
        // under vndb:v330's secondary set slot!
        let cas = CasStore::new(&mac.data_dir);
        let (sha, _) = cas.put_blob("evil.sav", b"other-game-save").unwrap();
        remote
            .put_blob(&sha, &cas.get_raw_blob(&sha).unwrap())
            .unwrap();
        let evil_groups = vec![SnapshotGroup {
            group_id: "g".into(),
            hint: GroupHint {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "evil.sav".into(),
                sha256: sha,
                size: 15,
                mtime_ms: 1,
            }],
        }];
        let wrong_scope_rev = RemoteRevision {
            version: SYNC_SCHEMA_VERSION,
            rev_id: "rev_other_game".into(),
            parent_revs: Vec::new(),
            recent_ancestors: Vec::new(),
            work_key: "vndb:v999".into(),
            sync_set_id: "sset_poison".into(),
            set_name: "Poison".into(),
            compat: None,
            origin_device_id: "dev_rogue".into(),
            origin_device_name: "Rogue".into(),
            kind: SyncRevisionKind::Head,
            label: None,
            created_at: 10,
            content_digest: compute_content_digest(&evil_groups, &[]),
            groups: evil_groups,
            registry_groups: Vec::new(),
            total_bytes: 15,
        };
        remote.put_revision(&wrong_scope_rev).unwrap();
        let mut rogue_doc = DeviceHeadsDoc {
            version: SYNC_SCHEMA_VERSION,
            device_id: "dev_rogue".into(),
            device_name: "Rogue".into(),
            platform: "linux".into(),
            seq: 1,
            updated_at: 10,
            subtitles: SubtitlePreferences::default(),
            play_history: BTreeMap::new(),
            works: BTreeMap::new(),
        };
        rogue_doc
            .works
            .entry("vndb:v330".into())
            .or_default()
            .insert(
                "sset_poison".into(),
                RemoteSetHead {
                    sync_set_id: "sset_poison".into(),
                    set_name: "Poison".into(),
                    name_updated_at: 10,
                    head_rev: "rev_other_game".into(),
                    content_digest: wrong_scope_rev.content_digest.clone(),
                    compat: None,
                    updated_at: 10,
                    pinned_revs: Vec::new(),
                    deleted_at: None,
                },
            );
        remote.put_device_heads(&rogue_doc, Seen::Untagged).unwrap();

        // Phone syncs v330: poisoned set is Skipped, while healthy default set STILL pulls!
        let rep = phone.sync(&remote).unwrap();
        assert!(rep.outcomes.iter().any(|o| matches!(
            o,
            SetSyncOutcome::Pulled {
                sync_set_id,
                materialized: true,
                ..
            } if sync_set_id == DEFAULT_SET_NAME
        )));
        assert!(rep.outcomes.iter().any(|o| matches!(
            o,
            SetSyncOutcome::Skipped { sync_set_id, .. } if sync_set_id == "sset_poison"
        )));
        assert_eq!(
            phone.read_save("slot01.sav").as_deref(),
            Some(b"healthy-v330".as_slice())
        );
        assert!(phone.read_save("evil.sav").is_none());
    }

    // spec: HOST-SAVE-8
    #[test]
    fn compat_mismatch_allows_codepage_change_blocks_exe_mismatch_and_resolves_cleanly() {
        let remote = MemorySyncTransport::new();
        // Same exe bytes, different codepage (932 vs 936) -> compatible!
        let dev_932 = TestDevice::new("Mac932", "g1", Some("v500"), b"SAME_EXE", 932);
        let dev_936 = TestDevice::new("Phone936", "g2", Some("v500"), b"SAME_EXE", 936);
        dev_932.write_save("slot01.sav", b"v1");
        dev_932.sync(&remote).unwrap();
        dev_936.write_save("slot01.sav", b"v1");
        dev_936.sync(&remote).unwrap();
        dev_932.write_save("slot01.sav", b"v2");
        dev_932.sync(&remote).unwrap();
        let rep_cp = dev_936.sync(&remote).unwrap();
        assert!(matches!(
            rep_cp.outcomes.as_slice(),
            [SetSyncOutcome::Pulled {
                materialized: true,
                ..
            }]
        ));

        // Different exe bytes -> CompatForkRequired, then ForkRemote unsticks it!
        let remote2 = MemorySyncTransport::new();
        let jp_mac = TestDevice::new("MacJP", "g_jp", Some("v501"), b"JP_EXE", 932);
        let cn_phone = TestDevice::new("PhoneCN", "g_cn", Some("v501"), b"CN_PATCH_EXE", 936);
        jp_mac.write_save("slot01.sav", b"jp-v1");
        jp_mac.sync(&remote2).unwrap();
        cn_phone.write_save("slot01.sav", b"jp-v1");
        cn_phone.sync(&remote2).unwrap();
        jp_mac.write_save("slot01.sav", b"jp-v2");
        jp_mac.sync(&remote2).unwrap();

        let rep = cn_phone.sync(&remote2).unwrap();
        let mismatch = match rep.outcomes.as_slice() {
            [SetSyncOutcome::CompatForkRequired(m)] => (**m).clone(),
            other => panic!("expected CompatForkRequired, got {other:?}"),
        };
        assert_eq!(
            cn_phone.read_save("slot01.sav").as_deref(),
            Some(b"jp-v1".as_slice())
        );

        let forked = resolve_compat_mismatch_core(
            &cn_phone.game,
            &mismatch,
            &CompatResolution::ForkRemote {
                fork_set_name: Some("JP Edition".into()),
            },
            &cn_phone.roots(),
            &cn_phone.reg,
            &remote2,
            &|| false,
        )
        .unwrap();
        assert!(matches!(
            forked,
            SetSyncOutcome::CreatedLocalSet { set_name, .. } if set_name == "JP Edition"
        ));

        // Subsequent sync on CN phone is no longer stuck on that incompatible revision!
        let rep_after = cn_phone.sync(&remote2).unwrap();
        assert!(
            rep_after
                .outcomes
                .iter()
                .all(|o| !matches!(o, SetSyncOutcome::CompatForkRequired(_)))
        );
    }

    // spec: HOST-SAVE-8
    #[test]
    fn pure_rename_and_delete_tombstone_propagate_across_devices() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "g_mac", Some("v800"), b"EXE", 932);
        let phone = TestDevice::new("iPhone", "g_ios", Some("v800"), b"EXE", 932);

        mac.write_save("slot01.sav", b"main");
        mac.sync(&remote).unwrap();
        phone.sync(&remote).unwrap();

        let side = mac.create_populated_set("vndb:v800", "Side Route", "s.sav", b"side-data");
        mac.sync(&remote).unwrap();
        phone.sync(&remote).unwrap();

        // 1. Pure rename WITHOUT changing save content!
        std::thread::sleep(Duration::from_millis(5));
        rename_save_set_core(&mac.data_dir, &mac.game.id, &side.set_id, "True Ending").unwrap();
        mac.sync(&remote).unwrap();
        phone.sync(&remote).unwrap();

        let phone_idx = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
        let names: Vec<String> = phone_idx
            .set_ids
            .iter()
            .filter_map(|id| load_set_meta(&phone.data_dir, id).map(|m| m.name))
            .collect();
        assert!(names.contains(&"True Ending".to_owned()), "got {names:?}");
        assert!(!names.contains(&"Side Route".to_owned()));

        // 2. Delete non-default set via delete_save_set_core -> tombstone propagates to Phone!
        std::thread::sleep(Duration::from_millis(5));
        delete_save_set_core(&mac.data_dir, &mac.game.id, &side.set_id).unwrap();
        mac.sync(&remote).unwrap();
        let phone_del_rep = phone.sync(&remote).unwrap();
        assert!(
            phone_del_rep
                .outcomes
                .iter()
                .any(|o| matches!(o, SetSyncOutcome::DeletedLocalSet { .. })),
            "expected DeletedLocalSet, got {:?}",
            phone_del_rep.outcomes
        );
        let phone_idx_after = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
        assert_eq!(phone_idx_after.set_ids.len(), 1);
    }

    // spec: HOST-SAVE-7, HOST-SAVE-8
    #[test]
    fn manual_return_excludes_the_one_shot_head_from_passive_and_active_sync() {
        let remote = MemorySyncTransport::new();
        let device = TestDevice::new("A", "g", Some("v900"), b"EXE", 932);
        let data = &device.data_dir;
        device.write_save("slot.sav", b"original");
        device.sync(&remote).unwrap();
        let current = ensure_game_sets(data, "g", None).unwrap().active_set_id;
        let mut trial = device.create_populated_set("vndb:v900", "Trial", "slot.sav", b"trial");
        trial.profile = load_set_meta(data, &current).unwrap().profile;
        save_set_meta(data, &trial).unwrap();
        let switch = |id, temporary| {
            save_sets::switch_active_set_core(
                "g",
                id,
                temporary,
                false,
                &device.roots(),
                &device.reg,
            )
            .unwrap();
        };
        switch(&trial.set_id, true);
        device.write_save("slot.sav", b"private");
        switch(&current, false);
        assert_eq!(device.read_save("slot.sav").unwrap(), b"original");
        let id = trial.sync_set_id.unwrap();
        let lan = build_local_device_heads_doc(data, std::slice::from_ref(&device.game)).unwrap();
        assert!(!lan.works["vndb:v900"].contains_key(&id));
        device.sync(&remote).unwrap();
        let state = remote.inner.lock().unwrap();
        assert!(
            !state
                .blobs
                .contains_key(&crate::save_archive::sha256_hex(b"private"))
        );
        assert!(
            state
                .heads
                .values()
                .all(|(_, doc)| !doc.works["vndb:v900"].contains_key(&id))
        );
        drop(state);
        // Choosing the set for normal play makes that head eligible again.
        switch(&trial.set_id, false);
        assert_eq!(device.read_save("slot.sav").unwrap(), b"private");
        device.sync(&remote).unwrap();
        assert!(
            remote
                .inner
                .lock()
                .unwrap()
                .heads
                .values()
                .any(|(_, doc)| doc.works["vndb:v900"].contains_key(&id))
        );
    }

    // spec: HOST-SAVE-8
    #[test]
    fn temporary_revert_pending_tx_mid_upload_failure_and_corrupt_blob_self_heal() {
        let remote = MemorySyncTransport::new();
        let mac = TestDevice::new("MacBook", "g_mac", Some("v900"), b"EXE", 932);
        let phone = TestDevice::new("iPhone", "g_ios", Some("v900"), b"EXE", 932);

        // Temporary revert set is never pushed.
        mac.write_save("save..bak", b"legit-dotdot-name");
        let mut idx = ensure_game_sets(&mac.data_dir, &mac.game.id, None).unwrap();
        idx.temporary_revert_to = Some("set_orig".into());
        save_game_sets(&mac.data_dir, &mac.game.id, &idx).unwrap();
        let rep_temp = mac.sync(&remote).unwrap();
        assert!(!rep_temp.head_published);
        assert!(remote.list_devices().unwrap().is_empty());

        // Clear temporary flag; mid-upload failure never publishes dangling head.
        idx.temporary_revert_to = None;
        save_game_sets(&mac.data_dir, &mac.game.id, &idx).unwrap();
        remote.inner.lock().unwrap().fail_put_blob = true;
        let rep_fail = mac.sync(&remote).unwrap();
        assert!(!rep_fail.head_published);
        assert!(matches!(
            rep_fail.outcomes.as_slice(),
            [SetSyncOutcome::Skipped { .. }]
        ));
        assert!(remote.list_devices().unwrap().is_empty());

        // Retry succeeds (also proving `save..bak` filename is allowed!).
        remote.inner.lock().unwrap().fail_put_blob = false;
        let rep_ok = mac.sync(&remote).unwrap();
        assert!(rep_ok.head_published);

        // Corrupt a pre-existing blob file in Phone's CAS -> Phone self-heals by re-downloading!
        let mac_cas = CasStore::new(&mac.data_dir);
        let (sha, _) = mac_cas.put_blob("save..bak", b"legit-dotdot-name").unwrap();
        let corrupt_path = phone
            .data_dir
            .join("save-store")
            .join("blobs")
            .join(&sha[..2])
            .join(format!("{sha}.blob"));
        fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        fs::write(&corrupt_path, b"\x00corrupted-bytes").unwrap();

        let phone_pull = phone.sync(&remote).unwrap();
        assert!(matches!(
            phone_pull.outcomes.as_slice(),
            [SetSyncOutcome::Pulled {
                blobs_downloaded: 1,
                materialized: true,
                ..
            }]
        ));
        assert_eq!(
            phone.read_save("save..bak").as_deref(),
            Some(b"legit-dotdot-name".as_slice())
        );

        // Offline multi-session streak after pruning + pending_tx blocking pull.
        for payload in [b"s2".as_slice(), b"s3", b"s4"] {
            mac.write_save("save..bak", payload);
            let mut m = load_set_meta(&mac.data_dir, &idx.active_set_id).unwrap();
            capture_live_snapshot(
                &mut m,
                &mac.roots(),
                &mac.reg,
                RevisionKind::ActiveHead,
                None,
                false,
                &[],
                &[],
            )
            .unwrap();
            let _ = save_sets::prune_and_gc(&mac.data_dir, Some(&mac.game.id), Duration::ZERO);
        }
        mac.sync(&remote).unwrap();

        let tx_path = phone
            .data_dir
            .join("games")
            .join(&phone.game.id)
            .join("pending-save-tx.json");
        let fake_tx = save_sets::PendingTransaction {
            tx_id: "tx_blocked".into(),
            game_id: phone.game.id.clone(),
            op: "switch".into(),
            rollback_set_id: "set_a".into(),
            rollback_rev_id: "rev_a".into(),
            target_set_id: "set_b".into(),
            target_rev_id: "rev_b".into(),
            extra_reg_roots: Vec::new(),
            managed_reg_roots: Vec::new(),
            remove_scope: RemoveScope::All,
            removed: Vec::new(),
            staging_dir: phone.data_dir.join("stage"),
            created_at: 1,
        };
        write_json_atomic(&tx_path, &fake_tx).unwrap();
        let blocked = phone.sync(&remote).unwrap();
        assert!(matches!(
            blocked.outcomes.as_slice(),
            [SetSyncOutcome::Skipped { .. }]
        ));

        let _ = fs::remove_file(&tx_path);
        let unblocked = phone.sync(&remote).unwrap();
        assert!(matches!(
            unblocked.outcomes.as_slice(),
            [SetSyncOutcome::Pulled {
                materialized: true,
                ..
            }]
        ));
        assert_eq!(
            phone.read_save("save..bak").as_deref(),
            Some(b"s4".as_slice())
        );

        // Immutable manifest cache + ETag 304: repeated sync makes 0 extra get_revision calls.
        let revs_before = remote.inner.lock().unwrap().get_rev_calls;
        let etag_before = remote.inner.lock().unwrap().get_head_304s;
        let noop = phone.sync(&remote).unwrap();
        assert!(!noop.head_published);
        assert_eq!(remote.inner.lock().unwrap().get_rev_calls, revs_before);
        assert!(remote.inner.lock().unwrap().get_head_304s > etag_before);
    }

    // spec: HOST-SAVE-8
    #[test]
    fn malicious_or_corrupt_remote_revisions_and_blobs_are_rejected() {
        let dev = TestDevice::new("MacBook", "g1", Some("v700"), b"EXE", 932);
        let cas = CasStore::new(&dev.data_dir);

        let (good_sha, _) = cas.put_blob("a.sav", b"good").unwrap();
        assert!(
            cas.put_raw_blob(&good_sha, &[0x00, b'e', b'v', b'i', b'l'])
                .is_err()
        );

        let exe_groups = vec![SnapshotGroup {
            group_id: "g".into(),
            hint: GroupHint {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "trojan.exe".into(),
                sha256: good_sha.clone(),
                size: 4,
                mtime_ms: 1,
            }],
        }];
        let bad_rev = RemoteRevision {
            version: SYNC_SCHEMA_VERSION,
            rev_id: "rev_bad_1".into(),
            parent_revs: Vec::new(),
            recent_ancestors: Vec::new(),
            work_key: "vndb:v700".into(),
            sync_set_id: "default".into(),
            set_name: "default".into(),
            compat: None,
            origin_device_id: "dev_evil".into(),
            origin_device_name: "Evil".into(),
            kind: SyncRevisionKind::Head,
            label: None,
            created_at: 1,
            content_digest: compute_content_digest(&exe_groups, &[]),
            groups: exe_groups,
            registry_groups: Vec::new(),
            total_bytes: 4,
        };
        assert!(validate_remote_revision(&bad_rev).is_err());

        let ok_groups = vec![SnapshotGroup {
            group_id: "g".into(),
            hint: GroupHint {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "slot01.sav".into(),
                sha256: good_sha,
                size: 4,
                mtime_ms: 1,
            }],
        }];
        let forged_rev = RemoteRevision {
            content_digest: "0".repeat(64),
            groups: ok_groups.clone(),
            ..bad_rev.clone()
        };
        assert!(validate_remote_revision(&forged_rev).is_err());

        let unsafe_reg = vec![SnapshotRegistryGroup {
            group_id: "reg".into(),
            hint_key: "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Run".into(),
            tree: PortableRegTree::default(),
        }];
        let bad_reg_rev = RemoteRevision {
            content_digest: compute_content_digest(&[], &unsafe_reg),
            groups: Vec::new(),
            registry_groups: unsafe_reg,
            ..forged_rev.clone()
        };
        assert!(validate_remote_revision(&bad_reg_rev).is_err());

        // Oversized parent_revs or bad ID is rejected.
        let bad_parents = RemoteRevision {
            parent_revs: vec!["../escape".into()],
            content_digest: compute_content_digest(&ok_groups, &[]),
            groups: ok_groups,
            ..bad_rev
        };
        assert!(validate_remote_revision(&bad_parents).is_err());
    }

    // spec: HOST-SAVE-8
    #[test]
    fn frontend_sync_serde_contract_matches_typescript_wire_shapes() {
        // Deserialize exact camelCase payloads emitted by SyncConflictPanel.svelte.
        let keep_both: ConflictResolution = serde_json::from_str(
            r#"{"choice":"keepBoth","launchSide":"remote","remoteRevId":"rev_r1","forkSetName":"Backup"}"#,
        )
        .expect("keepBoth camelCase wire shape");
        assert_eq!(
            keep_both,
            ConflictResolution::KeepBoth {
                launch_side: ConflictSide::Remote,
                remote_rev_id: Some("rev_r1".into()),
                fork_set_name: Some("Backup".into()),
            }
        );

        let keep_all: ConflictResolution = serde_json::from_str(
            r#"{"choice":"keepAllRemote","launchRevId":"rev_r2","forkSetNames":{"rev_r1":"Mac"}}"#,
        )
        .expect("keepAllRemote camelCase wire shape");
        assert!(matches!(
            keep_all,
            ConflictResolution::KeepAllRemote { launch_rev_id, .. } if launch_rev_id == "rev_r2"
        ));

        let use_remote: ConflictResolution =
            serde_json::from_str(r#"{"choice":"useRemote","revId":"rev_r1"}"#)
                .expect("useRemote camelCase wire shape");
        assert_eq!(
            use_remote,
            ConflictResolution::UseRemote {
                rev_id: Some("rev_r1".into())
            }
        );

        let fork_compat: CompatResolution =
            serde_json::from_str(r#"{"choice":"forkRemote","forkSetName":"JP Edition"}"#)
                .expect("forkRemote camelCase wire shape");
        assert_eq!(
            fork_compat,
            CompatResolution::ForkRemote {
                fork_set_name: Some("JP Edition".into())
            }
        );

        // Serialize SetSyncOutcome and verify exact camelCase keys read by TypeScript.
        let pulled = serde_json::to_value(SetSyncOutcome::Pulled {
            sync_set_id: "default".into(),
            local_set_id: "set_1".into(),
            rev_id: "rev_2".into(),
            from_device_name: "iPhone".into(),
            blobs_downloaded: 3,
            materialized: true,
        })
        .unwrap();
        assert_eq!(pulled["action"], "pulled");
        assert_eq!(pulled["syncSetId"], "default");
        assert_eq!(pulled["localSetId"], "set_1");
        assert_eq!(pulled["revId"], "rev_2");
        assert_eq!(pulled["fromDeviceName"], "iPhone");
        assert_eq!(pulled["blobsDownloaded"], 3);
        assert_eq!(pulled["materialized"], true);
    }

    // spec: HOST-SAVE-8
    #[test]
    fn batch2_canonical_digest_frontier_cycle_compat_and_offline_tombstone_protection() {
        // 1. Canonical digest equates Directory vs File grouping for the same
        // destination and distinguishes identical bytes at different destinations.
        let sha = "a".repeat(64);
        let dir_groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "save".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "slot01.sav".into(),
                sha256: sha.clone(),
                size: 4,
                mtime_ms: 1,
            }],
        }];
        let file_groups = vec![SnapshotGroup {
            group_id: "group-3".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "save/slot01.sav".into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: "slot01.sav".into(),
                sha256: sha.clone(),
                size: 4,
                mtime_ms: 1,
            }],
        }];
        let other_dest_groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "edition-b/slot01.sav".into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: "slot01.sav".into(),
                sha256: sha,
                size: 4,
                mtime_ms: 1,
            }],
        }];
        assert_eq!(
            crate::save_sets::compute_content_digest(&dir_groups, &[]),
            crate::save_sets::compute_content_digest(&file_groups, &[])
        );
        assert_ne!(
            crate::save_sets::compute_content_digest(&file_groups, &[]),
            crate::save_sets::compute_content_digest(&other_dest_groups, &[])
        );

        // 2. Mutual digest-ancestry cycle (A: X -> Y, B: Y -> X) MUST surface
        // LocalVsRemoteConflict rather than emptying the frontier.
        let mut graph = LineageGraph::default();
        graph.add_chain_ancestors(
            "rev_a",
            &[AncestorRef {
                rev_id: "rev_a0".into(),
                content_digest: "digest_x".into(),
            }],
        );
        graph.add_chain_ancestors(
            "rev_b",
            &[AncestorRef {
                rev_id: "rev_b0".into(),
                content_digest: "digest_y".into(),
            }],
        );
        let cand_a = HeadCandidate {
            rev_id: "rev_a".into(),
            content_digest: "digest_y".into(),
            device_id: "dev_a".into(),
            device_name: "A".into(),
            set_name: "default".into(),
            name_updated_at: 1,
            compat: None,
            updated_at: 2,
            is_local: true,
            pinned_revs: Vec::new(),
        };
        let cand_b = HeadCandidate {
            rev_id: "rev_b".into(),
            content_digest: "digest_x".into(),
            device_id: "dev_b".into(),
            device_name: "B".into(),
            set_name: "default".into(),
            name_updated_at: 1,
            compat: None,
            updated_at: 2,
            is_local: false,
            pinned_revs: Vec::new(),
        };
        assert!(matches!(
            decide_set_sync(Some(&cand_a), &[cand_b], &graph, true, None),
            SetDecision::LocalVsRemoteConflict { .. }
        ));

        // 3. Fresh install of Edition B (no tracked locations yet) MUST detect
        // executable mismatch against Edition A before pulling.
        let remote = MemorySyncTransport::new();
        let ed_a = TestDevice::new("DevA", "g_a", Some("v991"), b"EDITION_A_EXE", 932);
        let ed_b = TestDevice::new("DevB", "g_b", Some("v991"), b"EDITION_B_EXE", 936);
        ed_a.write_save("slot01.sav", b"ed-a-data");
        ed_a.sync(&remote).unwrap();
        let rep_b = ed_b.sync(&remote).unwrap();
        assert!(
            rep_b
                .outcomes
                .iter()
                .any(|o| matches!(o, SetSyncOutcome::CompatForkRequired { .. })),
            "expected CompatForkRequired for fresh different exe, got {:?}",
            rep_b.outcomes
        );

        // 4. Remote tombstone MUST NOT erase an inactive set that advanced offline.
        let remote2 = MemorySyncTransport::new();
        let mac = TestDevice::new("Mac", "g_m", Some("v992"), b"SAME_EXE", 932);
        let phone = TestDevice::new("Phone", "g_p", Some("v992"), b"SAME_EXE", 932);
        mac.write_save("slot01.sav", b"main");
        mac.sync(&remote2).unwrap();
        phone.sync(&remote2).unwrap();
        let side = mac.create_populated_set("vndb:v992", "Side", "s.sav", b"v1");
        mac.sync(&remote2).unwrap();
        phone.sync(&remote2).unwrap();

        // Phone advances its inactive `Side` set offline (new head_rev never published).
        let phone_idx = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
        let phone_side_id = phone_idx
            .set_ids
            .iter()
            .find(|id| **id != phone_idx.active_set_id)
            .unwrap()
            .clone();
        let mut phone_side = load_set_meta(&phone.data_dir, &phone_side_id).unwrap();
        let cas = CasStore::new(&phone.data_dir);
        let (v2_sha, _) = cas.put_blob("s.sav", b"v2-offline-progress").unwrap();
        let v2_groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: crate::save_archive::GroupHint {
                anchor: Anchor::GameDir,
                path: "s.sav".into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: "s.sav".into(),
                sha256: v2_sha,
                size: 19,
                mtime_ms: 10,
            }],
        }];
        let v2_rev = SaveRevision {
            version: 1,
            rev_id: new_random_id("rev"),
            parent_rev: phone_side.head_rev.clone(),
            extra_parents: Vec::new(),
            set_id: phone_side_id.clone(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: None,
            created_at: 10,
            content_digest: crate::save_sets::compute_content_digest(&v2_groups, &[]),
            groups: v2_groups,
            registry_groups: Vec::new(),
            total_bytes: 19,
        };
        save_revision(&phone.data_dir, &v2_rev).unwrap();
        phone_side.head_rev = Some(v2_rev.rev_id);
        phone_side.updated_at = library::now();
        save_set_meta(&phone.data_dir, &phone_side).unwrap();

        // Mac deletes `Side` at a strictly later timestamp without seeing Phone's offline v2.
        std::thread::sleep(Duration::from_millis(5));
        delete_save_set_core(&mac.data_dir, &mac.game.id, &side.set_id).unwrap();
        mac.sync(&remote2).unwrap();

        let phone_rep = phone.sync(&remote2).unwrap();
        assert!(
            phone_rep
                .outcomes
                .iter()
                .all(|o| !matches!(o, SetSyncOutcome::DeletedLocalSet { .. })),
            "offline-advanced inactive set must NOT be deleted by remote tombstone: {:?}",
            phone_rep.outcomes
        );
        let phone_idx_after = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
        assert_eq!(phone_idx_after.set_ids.len(), 2);
    }

    // spec: HOST-SAVE-8
    #[test]
    fn p0_disposition_temp_suppression_restore_lineage_and_three_way_keep_both() {
        // 1. ReportDisposition never marks retryable Skipped errors or missing work_key as Confirmed.
        let incomplete = GameSyncReport {
            subtitles: Vec::new(),
            game_id: "g1".into(),
            work_key: Some("vndb:v1".into()),
            outcomes: vec![SetSyncOutcome::Skipped {
                sync_set_id: DEFAULT_SET_NAME.into(),
                reason: "upload blob failed: timeout".into(),
            }],
            head_published: false,
        };
        assert_eq!(
            incomplete.disposition(),
            ReportDisposition::IncompleteRetryable
        );
        let no_key = GameSyncReport {
            subtitles: Vec::new(),
            game_id: "g1".into(),
            work_key: None,
            outcomes: Vec::new(),
            head_published: false,
        };
        assert_eq!(no_key.disposition(), ReportDisposition::IncompleteRetryable);

        // 2. Restoring a historical backup creates a forward causal ActiveHead so sync pushes
        // the deliberate rollback instead of overwriting it with the remote's old head.
        let remote = MemorySyncTransport::new();
        let a = TestDevice::new("Mac", "ga", Some("v77"), b"EXE77", 932);
        let b = TestDevice::new("Phone", "gb", Some("v77"), b"EXE77", 932);
        a.write_save("slot.sav", b"STATE_1");
        a.sync(&remote).unwrap();
        let set_id_a = ensure_game_sets(&a.data_dir, &a.game.id, None)
            .unwrap()
            .active_set_id;
        let rev_v1 = load_set_meta(&a.data_dir, &set_id_a)
            .unwrap()
            .head_rev
            .unwrap();
        a.write_save("slot.sav", b"STATE_2");
        a.sync(&remote).unwrap();
        b.sync(&remote).unwrap();
        assert_eq!(b.read_save("slot.sav").unwrap(), b"STATE_2");

        // User restores STATE_1 on Mac -> causal child rev pushes STATE_1 to Phone.
        crate::save_sets::restore_backup_core(
            &a.game.id,
            &set_id_a,
            &rev_v1,
            false,
            &a.roots(),
            &crate::save_sets::NoopRegistryIo,
        )
        .unwrap();
        a.sync(&remote).unwrap();
        b.sync(&remote).unwrap();
        assert_eq!(b.read_save("slot.sav").unwrap(), b"STATE_1");

        // 3. Temporary session progress marked with `suppressed_push_rev` does NOT auto-push
        // even after `temporary_revert_to` has been cleared.
        let temp_set = a.create_populated_set("vndb:v77", "TempCG", "cg.sav", b"TEMP_DATA");
        let mut temp_meta = load_set_meta(&a.data_dir, &temp_set.set_id).unwrap();
        temp_meta.suppressed_push_rev = temp_meta.head_rev.clone();
        save_set_meta(&a.data_dir, &temp_meta).unwrap();
        let rep_temp = a.sync(&remote).unwrap();
        assert_eq!(rep_temp.disposition(), ReportDisposition::Confirmed);
        assert!(
            rep_temp.outcomes.iter().any(|o| matches!(
                o,
                SetSyncOutcome::Skipped { reason, .. }
                    if reason == "temporary session progress; skipped from auto-push"
            )),
            "suppressed temporary progress must not push: {:?}",
            rep_temp.outcomes
        );

        // 4. Three-device conflict resolved with KeepBoth preserves ALL 3 branches.
        let remote3 = MemorySyncTransport::new();
        let d1 = TestDevice::new("D1", "g1", Some("v88"), b"EXE88", 932);
        let d2 = TestDevice::new("D2", "g2", Some("v88"), b"EXE88", 932);
        let d3 = TestDevice::new("D3", "g3", Some("v88"), b"EXE88", 932);
        d1.write_save("s.sav", b"BASE");
        d1.sync(&remote3).unwrap();
        d2.sync(&remote3).unwrap();
        d3.sync(&remote3).unwrap();

        d1.write_save("s.sav", b"BRANCH_1");
        d2.write_save("s.sav", b"BRANCH_2");
        d3.write_save("s.sav", b"BRANCH_3");
        d1.sync(&remote3).unwrap();
        d2.sync(&remote3).unwrap(); // D2 sees conflict with D1, wait: push D2 via separate branch?
        // Actually D2 conflicted with D1 so D2 didn't push; push D2 directly via a fresh remote head
        // or test directly with 2 remote branches on D3! Let's let D2 publish its own head cleanly:
        let mut d2_doc =
            build_local_device_heads_doc(&d2.data_dir, std::slice::from_ref(&d2.game)).unwrap();
        // Ensure D2's head rev is uploaded to remote3 so D3 sees BOTH D1 and D2!
        let d2_set_id = ensure_game_sets(&d2.data_dir, &d2.game.id, None)
            .unwrap()
            .active_set_id;
        let d2_meta = load_set_meta(&d2.data_dir, &d2_set_id).unwrap();
        let d2_rev = load_revision(
            &d2.data_dir,
            &d2_set_id,
            d2_meta.head_rev.as_deref().unwrap(),
        )
        .unwrap();
        let d2_ident = load_or_create_device_identity(&d2.data_dir).unwrap();
        let ctx2 = UploadContext {
            data_dir: &d2.data_dir,
            transport: &remote3,
            identity: &d2_ident,
            work_key: "vndb:v88",
            sync_set_id: DEFAULT_SET_NAME,
        };
        upload_revision_and_blobs(&ctx2, &d2_rev, &d2_meta, Vec::new(), SyncRevisionKind::Head)
            .unwrap();
        d2_doc.seq = 99;
        assert!(matches!(
            remote3.put_device_heads(&d2_doc, Seen::Untagged).unwrap(),
            HeadPut::Written(_)
        ));

        let rep3 = d3.sync(&remote3).unwrap();
        let conflict3 = rep3
            .outcomes
            .iter()
            .find_map(|o| match o {
                SetSyncOutcome::Conflict(c) => Some((**c).clone()),
                _ => None,
            })
            .expect("D3 must see 3-way LocalVsRemote conflict");
        assert_eq!(conflict3.remote_branches.len(), 2);

        let res3 = resolve_conflict_core(
            &d3.game,
            &conflict3,
            &ConflictResolution::KeepBoth {
                launch_side: ConflictSide::Local,
                remote_rev_id: Some(conflict3.remote_branches[0].rev_id.clone()),
                fork_set_name: None,
            },
            &d3.roots(),
            &crate::save_sets::NoopRegistryIo,
            &remote3,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            res3.fork_set_ids.len(),
            2,
            "KeepBoth in a 3-way conflict MUST preserve BOTH remote branches as forks"
        );
    }
}
