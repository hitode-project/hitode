//! Per-game automatic save-path profiles, cross-session merging and
//! cross-game shared-prefix arbitration (HOST-SAVE-6).

#[cfg(windows)]
pub(crate) mod windows;

use crate::library::{self, Library, LibraryGame};
use crate::save_sets::drive_c_for;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{AppHandle, Manager};

type Reply<T> = Result<T, String>;

const PROFILE_FILE: &str = "save-profile.json";
const PROFILE_VERSION: u32 = 1;

/// Serializes all save-profile read-modify-write operations (session finishes,
/// pause/background checkpoints, cross-game arbitration, and user edits).
static PROFILE_LOCK: Mutex<()> = Mutex::new(());
/// Highest session generation that has already finished; checkpoints from that
/// session or older are discarded so they can never overwrite final state.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
static FINISHED_GEN: AtomicU64 = AtomicU64::new(0);
/// Per-process monotonic counter for unique atomic-write temporary filenames.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Acquires the global save-profile / save-set serialization lock.
pub(crate) fn lock_profiles() -> std::sync::MutexGuard<'static, ()> {
    PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn normalize_nfc(input: &str) -> String {
    adv_shell::normalize_nfc(input)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
pub(crate) fn normalize_nfc(input: &str) -> String {
    input.to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Anchor {
    GameDir,
    UserProfile,
    ProgramData,
    ProgramFiles,
    DriveCRoot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocationKind {
    Directory,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrackSource {
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CandidateReason {
    LargeFile,
    LargeDirectory,
    NonSaveDirectory,
    OverflowedDirectory,
    AuxProgram,
    StaticProbe,
    /// Windows UI only. Never written to a portable profile.
    GameWrite,
    SessionChange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedLocation {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
    pub source: TrackSource,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Concrete file paths (relative to `anchor`) observed under this location.
    /// Retained so shared-prefix overlap arbitration can split a directory
    /// cleanly back into its per-game files without guessing.
    #[serde(default)]
    pub observed_files: Vec<String>,
    pub last_seen_at: u64,
    #[serde(default = "default_one")]
    pub write_count: u32,
    #[serde(default)]
    pub shared_split: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedRegistryKey {
    pub path: String,
    pub source: TrackSource,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub last_seen_at: u64,
    #[serde(default)]
    pub shared_conflict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedCandidate {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
    pub reason: CandidateReason,
    pub last_seen_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IgnoredRule {
    pub anchor: Anchor,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveProfile {
    pub version: u32,
    #[serde(default)]
    pub locations: Vec<TrackedLocation>,
    #[serde(default)]
    pub registry_keys: Vec<TrackedRegistryKey>,
    #[serde(default)]
    pub candidates: Vec<TrackedCandidate>,
    #[serde(default)]
    pub ignored: Vec<IgnoredRule>,
    #[serde(default)]
    pub updated_at: u64,
}

impl Default for SaveProfile {
    fn default() -> Self {
        Self {
            version: PROFILE_VERSION,
            locations: Vec::new(),
            registry_keys: Vec::new(),
            candidates: Vec::new(),
            ignored: Vec::new(),
            updated_at: 0,
        }
    }
}

/// How a session's save observation should be merged into the game's profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMode {
    /// Normal main-game run: auto-merge locations, registry keys and candidates.
    MainGame,
    /// Auxiliary executable run (`运行其他文件`): update existing locations only;
    /// record any new locations as candidates requiring user confirmation.
    AuxProgram,
    /// Setup or script run: do not alter save profiles.
    Disabled,
}

/// Portable observation consumed by [`merge_observation`] (platform-independent
/// so launcher unit tests run on every host).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub entries: Vec<ObservationEntry>,
    pub candidates: Vec<ObservationCandidate>,
    pub deleted_existing: Vec<DeletedPath>,
    pub registry_keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedPath {
    pub anchor: Anchor,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationEntry {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
    pub observed_files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationCandidate {
    pub anchor: Anchor,
    pub path: String,
    pub kind: LocationKind,
    pub reason: CandidateReason,
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl From<adv_shell::SaveAnchor> for Anchor {
    fn from(value: adv_shell::SaveAnchor) -> Self {
        match value {
            adv_shell::SaveAnchor::GameDir => Self::GameDir,
            adv_shell::SaveAnchor::UserProfile => Self::UserProfile,
            adv_shell::SaveAnchor::ProgramData => Self::ProgramData,
            adv_shell::SaveAnchor::ProgramFiles => Self::ProgramFiles,
            adv_shell::SaveAnchor::DriveCRoot => Self::DriveCRoot,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl From<Anchor> for adv_shell::SaveAnchor {
    fn from(value: Anchor) -> Self {
        match value {
            Anchor::GameDir => Self::GameDir,
            Anchor::UserProfile => Self::UserProfile,
            Anchor::ProgramData => Self::ProgramData,
            Anchor::ProgramFiles => Self::ProgramFiles,
            Anchor::DriveCRoot => Self::DriveCRoot,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl From<adv_shell::SaveEntryKind> for LocationKind {
    fn from(value: adv_shell::SaveEntryKind) -> Self {
        match value {
            adv_shell::SaveEntryKind::Directory => Self::Directory,
            adv_shell::SaveEntryKind::File => Self::File,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl From<adv_shell::CandidateReason> for CandidateReason {
    fn from(value: adv_shell::CandidateReason) -> Self {
        match value {
            adv_shell::CandidateReason::LargeFile => Self::LargeFile,
            adv_shell::CandidateReason::LargeDirectory => Self::LargeDirectory,
            adv_shell::CandidateReason::NonSaveDirectory => Self::NonSaveDirectory,
            adv_shell::CandidateReason::OverflowedDirectory => Self::OverflowedDirectory,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
impl From<adv_shell::SaveObservation> for Observation {
    fn from(value: adv_shell::SaveObservation) -> Self {
        Self {
            entries: value
                .entries
                .into_iter()
                .map(|entry| ObservationEntry {
                    anchor: entry.anchor.into(),
                    path: entry.path,
                    kind: entry.kind.into(),
                    observed_files: entry.observed_files,
                })
                .collect(),
            candidates: value
                .candidates
                .into_iter()
                .map(|cand| ObservationCandidate {
                    anchor: cand.anchor.into(),
                    path: cand.path,
                    kind: cand.kind.into(),
                    reason: cand.reason.into(),
                })
                .collect(),
            deleted_existing: value
                .deleted_existing
                .into_iter()
                .map(|del| DeletedPath {
                    anchor: del.anchor.into(),
                    path: del.path,
                })
                .collect(),
            registry_keys: value.registry_keys,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_one() -> u32 {
    1
}

fn valid_game_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn profile_path(data_dir: &Path, game_id: &str) -> io::Result<PathBuf> {
    if !valid_game_id(game_id) {
        return Err(io::Error::other("invalid game identifier"));
    }
    Ok(data_dir.join("games").join(game_id).join(PROFILE_FILE))
}

/// Validates and normalizes a relative anchor path, rejecting traversal or empty segments.
pub fn sanitize_rel_path(raw: &str) -> Result<String, String> {
    let trimmed = normalize_nfc(raw.trim()).replace('\\', "/");
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            continue;
        }
        if matches!(segment, "." | "..") || segment.contains('\0') {
            return Err("save path cannot contain relative traversal segments".into());
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err("save path cannot be empty".into());
    }
    Ok(parts.join("/"))
}

#[derive(Deserialize)]
struct SchemaVersionHeader {
    version: u32,
}

/// Returns `true` when `bytes` is valid JSON declaring a schema `version`
/// strictly newer than `max_supported`, so downgraded builds do not quarantine
/// forward-compatible files as corrupt.
pub(crate) fn has_newer_schema_version(bytes: &[u8], max_supported: u32) -> bool {
    serde_json::from_slice::<SchemaVersionHeader>(bytes)
        .is_ok_and(|hdr| hdr.version > max_supported)
}

pub fn load_profile(data_dir: &Path, game_id: &str) -> SaveProfile {
    let Ok(path) = profile_path(data_dir, game_id) else {
        return SaveProfile::default();
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return SaveProfile::default(),
    };
    match serde_json::from_slice::<SaveProfile>(&bytes) {
        Ok(profile) => profile,
        Err(error) => {
            if has_newer_schema_version(&bytes, PROFILE_VERSION) {
                eprintln!(
                    "save profile for {game_id} uses a newer schema version than supported ({PROFILE_VERSION}); leaving file intact"
                );
                return SaveProfile::default();
            }
            let bad = path.with_extension(format!("json.bad-{}", library::now()));
            let _ = fs::rename(&path, bad);
            eprintln!("invalid save profile moved aside: {error}");
            SaveProfile::default()
        }
    }
}

pub fn save_profile(data_dir: &Path, game_id: &str, profile: &SaveProfile) -> io::Result<()> {
    let path = profile_path(data_dir, game_id)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}-{seq}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(profile).map_err(io::Error::other)?;
    fs::write(&tmp, json)?;
    fs::rename(tmp, path)
}

fn ci_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn ci_is_under(child: &str, parent_dir: &str) -> bool {
    let child_l = child.to_ascii_lowercase();
    let parent_l = parent_dir.to_ascii_lowercase();
    child_l == parent_l || child_l.starts_with(&format!("{parent_l}/"))
}

fn reg_keys_overlap(a: &str, b: &str) -> bool {
    let al = a.to_ascii_lowercase();
    let bl = b.to_ascii_lowercase();
    al == bl || al.starts_with(&format!("{bl}\\")) || bl.starts_with(&format!("{al}\\"))
}

fn is_ignored(profile: &SaveProfile, anchor: Anchor, path: &str) -> bool {
    profile
        .ignored
        .iter()
        .any(|rule| rule.anchor == anchor && ci_is_under(path, &rule.path))
}

fn merge_observed_files(existing: &mut Vec<String>, incoming: &[String]) -> bool {
    let mut changed = false;
    let mut lower_seen: BTreeSet<String> =
        existing.iter().map(|s| s.to_ascii_lowercase()).collect();
    for item in incoming {
        let lower = item.to_ascii_lowercase();
        if lower_seen.insert(lower) {
            existing.push(item.clone());
            changed = true;
        }
    }
    existing.sort_by_key(|a| a.to_ascii_lowercase());
    changed
}

/// Merges a session's [`Observation`] into `profile` according to `mode`,
/// returning `true` when the profile changed.
///
/// When `is_checkpoint` is true (live pause/background checkpoint), already-known
/// locations, candidates and registry keys do not bump `write_count` or
/// `last_seen_at` unless new paths or `observed_files` were discovered.
pub fn merge_observation(
    profile: &mut SaveProfile,
    obs: &Observation,
    mode: MergeMode,
    now_ms: u64,
    is_checkpoint: bool,
) -> bool {
    if mode == MergeMode::Disabled {
        return false;
    }
    let before = profile.clone();

    for entry in &obs.entries {
        if is_ignored(profile, entry.anchor, &entry.path) {
            continue;
        }
        // Check if already covered by an existing location (exact match or parent Directory).
        if let Some(idx) = profile.locations.iter().position(|loc| {
            loc.anchor == entry.anchor
                && (ci_eq(&loc.path, &entry.path)
                    || (loc.kind == LocationKind::Directory && ci_is_under(&entry.path, &loc.path)))
        }) {
            let is_disabled_split_dir = profile.locations[idx].kind == LocationKind::Directory
                && profile.locations[idx].shared_split
                && !profile.locations[idx].enabled
                && !entry.observed_files.is_empty();
            if is_disabled_split_dir {
                // Split the placeholder directory into enabled per-file entries now
                // that concrete files were observed for this game.
                let base = profile.locations.remove(idx);
                let mut files = base.observed_files;
                merge_observed_files(&mut files, &entry.observed_files);
                for file in files {
                    if is_ignored(profile, base.anchor, &file) {
                        continue;
                    }
                    profile.locations.push(TrackedLocation {
                        anchor: base.anchor,
                        path: file.clone(),
                        kind: LocationKind::File,
                        source: TrackSource::Auto,
                        enabled: true,
                        observed_files: vec![file],
                        last_seen_at: now_ms,
                        write_count: if is_checkpoint {
                            base.write_count.max(1)
                        } else {
                            base.write_count.saturating_add(1)
                        },
                        shared_split: true,
                    });
                }
            } else {
                let existing = &mut profile.locations[idx];
                let grew =
                    merge_observed_files(&mut existing.observed_files, &entry.observed_files);
                if !is_checkpoint {
                    existing.last_seen_at = now_ms;
                    existing.write_count = existing.write_count.saturating_add(1);
                } else if grew {
                    existing.last_seen_at = now_ms;
                }
            }
            continue;
        }

        if mode == MergeMode::AuxProgram {
            upsert_candidate(
                &mut profile.candidates,
                TrackedCandidate {
                    anchor: entry.anchor,
                    path: entry.path.clone(),
                    kind: entry.kind,
                    reason: CandidateReason::AuxProgram,
                    last_seen_at: now_ms,
                },
                is_checkpoint,
            );
            continue;
        }

        // If this directory was previously split across games into per-file
        // `shared_split` entries, keep it split rather than re-promoting it.
        let has_split_children = entry.kind == LocationKind::Directory
            && profile.locations.iter().any(|loc| {
                loc.shared_split
                    && loc.anchor == entry.anchor
                    && ci_is_under(&loc.path, &entry.path)
            });
        if has_split_children {
            for file in &entry.observed_files {
                if is_ignored(profile, entry.anchor, file) {
                    continue;
                }
                if let Some(existing) = profile.locations.iter_mut().find(|loc| {
                    loc.anchor == entry.anchor
                        && (ci_eq(&loc.path, file)
                            || (loc.kind == LocationKind::Directory
                                && ci_is_under(file, &loc.path)))
                }) {
                    let grew = if existing.kind == LocationKind::Directory {
                        merge_observed_files(
                            &mut existing.observed_files,
                            std::slice::from_ref(file),
                        )
                    } else {
                        false
                    };
                    if !is_checkpoint {
                        existing.last_seen_at = now_ms;
                        existing.write_count = existing.write_count.saturating_add(1);
                    } else if grew {
                        existing.last_seen_at = now_ms;
                    }
                } else {
                    profile.locations.push(TrackedLocation {
                        anchor: entry.anchor,
                        path: file.clone(),
                        kind: LocationKind::File,
                        source: TrackSource::Auto,
                        enabled: true,
                        observed_files: vec![file.clone()],
                        last_seen_at: now_ms,
                        write_count: 1,
                        shared_split: true,
                    });
                }
            }
            continue;
        }

        // MainGame mode: if this is a new Directory, absorb auto child entries
        // underneath it while keeping Manual entries untouched.
        let mut observed_files = entry.observed_files.clone();
        if entry.kind == LocationKind::Directory {
            let mut absorbed = Vec::new();
            profile.locations.retain(|loc| {
                let absorb = loc.source == TrackSource::Auto
                    && !loc.shared_split
                    && loc.anchor == entry.anchor
                    && !ci_eq(&loc.path, &entry.path)
                    && ci_is_under(&loc.path, &entry.path);
                if absorb {
                    absorbed.extend(loc.observed_files.iter().cloned());
                    if loc.kind == LocationKind::File {
                        absorbed.push(loc.path.clone());
                    }
                    false
                } else {
                    true
                }
            });
            merge_observed_files(&mut observed_files, &absorbed);
        }

        // Remove any stale candidate now promoted into a confirmed location.
        profile
            .candidates
            .retain(|cand| !(cand.anchor == entry.anchor && ci_is_under(&cand.path, &entry.path)));

        profile.locations.push(TrackedLocation {
            anchor: entry.anchor,
            path: entry.path.clone(),
            kind: entry.kind,
            source: TrackSource::Auto,
            enabled: true,
            observed_files,
            last_seen_at: now_ms,
            write_count: 1,
            shared_split: false,
        });
    }

    for cand in &obs.candidates {
        if is_ignored(profile, cand.anchor, &cand.path) {
            continue;
        }
        let already_tracked = profile.locations.iter().any(|loc| {
            loc.anchor == cand.anchor
                && (ci_eq(&loc.path, &cand.path)
                    || (loc.kind == LocationKind::Directory && ci_is_under(&cand.path, &loc.path)))
        });
        if already_tracked {
            continue;
        }
        upsert_candidate(
            &mut profile.candidates,
            TrackedCandidate {
                anchor: cand.anchor,
                path: cand.path.clone(),
                kind: cand.kind,
                reason: cand.reason,
                last_seen_at: now_ms,
            },
            is_checkpoint,
        );
    }

    if mode == MergeMode::MainGame && !is_checkpoint {
        for deleted in &obs.deleted_existing {
            let rewritten_in_session = obs.entries.iter().any(|entry| {
                entry.anchor == deleted.anchor
                    && (ci_eq(&entry.path, &deleted.path)
                        || entry.observed_files.iter().any(|f| ci_eq(f, &deleted.path)))
            });
            if rewritten_in_session {
                continue;
            }
            // Drop auto-tracked single-file entries whose backing file was
            // explicitly deleted during the session; keep manual entries and
            // directory roots intact.
            profile.locations.retain(|loc| {
                !(loc.source == TrackSource::Auto
                    && loc.kind == LocationKind::File
                    && loc.anchor == deleted.anchor
                    && ci_eq(&loc.path, &deleted.path))
            });
            for loc in &mut profile.locations {
                if loc.anchor == deleted.anchor && loc.kind == LocationKind::Directory {
                    loc.observed_files.retain(|f| !ci_eq(f, &deleted.path));
                }
            }
        }
    }

    if mode == MergeMode::MainGame {
        for key in &obs.registry_keys {
            if let Some(existing) = profile
                .registry_keys
                .iter_mut()
                .find(|k| ci_eq(&k.path, key))
            {
                if !is_checkpoint {
                    existing.last_seen_at = now_ms;
                }
                continue;
            }
            // Skip if already covered by an existing ancestor registry key.
            let covered = profile.registry_keys.iter().any(|k| {
                key.to_ascii_lowercase()
                    .starts_with(&format!("{}\\", k.path.to_ascii_lowercase()))
            });
            if covered {
                continue;
            }
            // Absorb auto descendant keys under a newly observed ancestor key.
            let prefix = format!("{}\\", key.to_ascii_lowercase());
            profile.registry_keys.retain(|k| {
                !(k.source == TrackSource::Auto && k.path.to_ascii_lowercase().starts_with(&prefix))
            });
            profile.registry_keys.push(TrackedRegistryKey {
                path: key.clone(),
                source: TrackSource::Auto,
                enabled: true,
                last_seen_at: now_ms,
                shared_conflict: false,
            });
        }
    }

    profile
        .locations
        .sort_by_key(|a| (a.anchor, a.path.to_ascii_lowercase()));
    profile
        .registry_keys
        .sort_by_key(|a| a.path.to_ascii_lowercase());

    if *profile != before {
        profile.updated_at = now_ms;
        true
    } else {
        false
    }
}

fn upsert_candidate(
    list: &mut Vec<TrackedCandidate>,
    incoming: TrackedCandidate,
    is_checkpoint: bool,
) {
    if let Some(existing) = list.iter_mut().find(|c| {
        c.anchor == incoming.anchor && ci_eq(&c.path, &incoming.path) && c.kind == incoming.kind
    }) {
        if !is_checkpoint || existing.reason != incoming.reason {
            existing.last_seen_at = incoming.last_seen_at;
            existing.reason = incoming.reason;
        }
    } else {
        list.push(incoming);
    }
}

/// Demotes overlapping auto-tracked directories on shared prefix anchors across
/// distinct games in `games` so two titles never swallow each other's saves.
pub fn arbitrate_cross_game(data_dir: &Path, current_id: &str, games: &[LibraryGame]) {
    let Some(current_game) = games.iter().find(|g| g.id == current_id) else {
        return;
    };
    let mut current = load_profile(data_dir, current_id);
    if current.locations.is_empty() && current.registry_keys.is_empty() {
        return;
    }
    let current_work = crate::metadata::Key::of(current_game);
    let current_folder =
        fs::canonicalize(&current_game.folder).unwrap_or_else(|_| current_game.folder.clone());

    let mut current_changed = false;
    let mut peer_updates: HashMap<String, SaveProfile> = HashMap::new();
    let mut current_reg_conflicts: BTreeSet<usize> = BTreeSet::new();
    let mut current_loc_overlaps: BTreeSet<usize> = BTreeSet::new();

    for peer in games {
        if peer.id == current_id {
            continue;
        }
        // Two library entries linked to the same work are allowed to share
        // save directories intentionally.
        if current_work.is_some() && crate::metadata::Key::of(peer) == current_work {
            continue;
        }
        let peer_folder = fs::canonicalize(&peer.folder).unwrap_or_else(|_| peer.folder.clone());
        let same_game_folder = peer_folder == current_folder;

        let mut peer_profile = load_profile(data_dir, &peer.id);
        let mut peer_changed = false;

        // 1. Check directory overlaps on shared anchors (or GameDir when folders coincide).
        let overlap_anchors = |anchor: Anchor| anchor != Anchor::GameDir || same_game_folder;

        let peer_snapshot = peer_profile.locations.clone();
        let current_snapshot = current.locations.clone();

        if split_overlapping_dirs(&mut current, &peer_snapshot, overlap_anchors) {
            current_changed = true;
        }
        if split_overlapping_dirs(&mut peer_profile, &current_snapshot, overlap_anchors) {
            peer_changed = true;
        }

        // Record which `shared_split` locations in `current` still overlap this peer.
        for (idx, loc) in current.locations.iter().enumerate() {
            if loc.shared_split
                && overlap_anchors(loc.anchor)
                && location_overlaps_peer(loc, &peer_profile.locations)
            {
                current_loc_overlaps.insert(idx);
            }
        }

        // 2. Mark equal or ancestor/descendant auto registry keys as shared conflicts.
        for (idx, cur_key) in current.registry_keys.iter_mut().enumerate() {
            if cur_key.source != TrackSource::Auto {
                continue;
            }
            for peer_key in &mut peer_profile.registry_keys {
                if reg_keys_overlap(&cur_key.path, &peer_key.path) {
                    current_reg_conflicts.insert(idx);
                    if !cur_key.shared_conflict {
                        cur_key.shared_conflict = true;
                        current_changed = true;
                    }
                    if peer_key.source == TrackSource::Auto && !peer_key.shared_conflict {
                        peer_key.shared_conflict = true;
                        peer_changed = true;
                    }
                }
            }
        }

        if peer_changed {
            peer_profile.updated_at = library::now();
            peer_updates.insert(peer.id.clone(), peer_profile);
        }
    }

    // Clear stale conflict/split flags on `current` when no remaining peer overlaps.
    for (idx, cur_key) in current.registry_keys.iter_mut().enumerate() {
        if cur_key.source == TrackSource::Auto
            && cur_key.shared_conflict
            && !current_reg_conflicts.contains(&idx)
        {
            cur_key.shared_conflict = false;
            current_changed = true;
        }
    }
    for (idx, loc) in current.locations.iter_mut().enumerate() {
        if loc.shared_split && !current_loc_overlaps.contains(&idx) {
            loc.shared_split = false;
            if loc.kind == LocationKind::Directory && !loc.enabled {
                loc.enabled = true;
            }
            current_changed = true;
        }
    }

    if current_changed {
        current.updated_at = library::now();
        persist_arbitrated_profile(data_dir, current_id, &current);
    }
    for (peer_id, peer_profile) in peer_updates {
        persist_arbitrated_profile(data_dir, &peer_id, &peer_profile);
    }
}

fn location_overlaps_peer(loc: &TrackedLocation, peers: &[TrackedLocation]) -> bool {
    let loc_parent = loc.path.rsplit_once('/').map(|(p, _)| p);
    peers.iter().any(|other| {
        if other.anchor != loc.anchor {
            return false;
        }
        if ci_is_under(&other.path, &loc.path) || ci_is_under(&loc.path, &other.path) {
            return true;
        }
        if let (LocationKind::File, Some(lp)) = (loc.kind, loc_parent) {
            return ci_is_under(&other.path, lp);
        }
        false
    })
}

/// Recomputes and clears stale `shared_conflict` / `shared_split` markers across
/// all surviving games in the library (e.g. after a conflicting game is removed).
pub fn reconcile_all_shared_conflicts(data_dir: &Path, games: &[LibraryGame]) {
    let profiles: Vec<(String, SaveProfile)> = games
        .iter()
        .map(|g| (g.id.clone(), load_profile(data_dir, &g.id)))
        .collect();
    let folders: Vec<PathBuf> = games
        .iter()
        .map(|g| fs::canonicalize(&g.folder).unwrap_or_else(|_| g.folder.clone()))
        .collect();

    for (i, game) in games.iter().enumerate() {
        let mut profile = profiles[i].1.clone();
        let has_flagged = profile.registry_keys.iter().any(|k| k.shared_conflict)
            || profile.locations.iter().any(|l| l.shared_split);
        if !has_flagged {
            continue;
        }
        let cur_work = crate::metadata::Key::of(game);
        let mut changed = false;

        for cur_key in &mut profile.registry_keys {
            if cur_key.source != TrackSource::Auto || !cur_key.shared_conflict {
                continue;
            }
            let still_conflicts = games.iter().enumerate().any(|(j, peer)| {
                if i == j {
                    return false;
                }
                if cur_work.is_some() && crate::metadata::Key::of(peer) == cur_work {
                    return false;
                }
                profiles[j]
                    .1
                    .registry_keys
                    .iter()
                    .any(|pk| reg_keys_overlap(&cur_key.path, &pk.path))
            });
            if !still_conflicts {
                cur_key.shared_conflict = false;
                changed = true;
            }
        }

        for loc in &mut profile.locations {
            if !loc.shared_split {
                continue;
            }
            let still_overlaps = games.iter().enumerate().any(|(j, peer)| {
                if i == j {
                    return false;
                }
                if cur_work.is_some() && crate::metadata::Key::of(peer) == cur_work {
                    return false;
                }
                let same_folder = folders[i] == folders[j];
                let shared_anchor = loc.anchor != Anchor::GameDir || same_folder;
                shared_anchor && location_overlaps_peer(loc, &profiles[j].1.locations)
            });
            if !still_overlaps {
                loc.shared_split = false;
                if loc.kind == LocationKind::Directory && !loc.enabled {
                    loc.enabled = true;
                }
                changed = true;
            }
        }

        if changed {
            profile.updated_at = library::now();
            persist_arbitrated_profile(data_dir, &game.id, &profile);
        }
    }
}

fn persist_arbitrated_profile(data_dir: &Path, game_id: &str, updated: &SaveProfile) {
    if data_dir
        .join("games")
        .join(game_id)
        .join("save-sets.json")
        .is_file()
    {
        let _ = crate::save_sets::update_set_profile(data_dir, game_id, None, None, None, |p| {
            *p = updated.clone();
            true
        });
    } else {
        let _ = save_profile(data_dir, game_id, updated);
    }
}

fn dir_overlaps_peer(loc: &TrackedLocation, other: &TrackedLocation) -> bool {
    if other.anchor != loc.anchor {
        return false;
    }
    // Same path or peer sits strictly inside `loc`: `loc` is too broad and must split.
    if ci_is_under(&other.path, &loc.path) {
        return true;
    }
    // `loc` sits strictly inside a broader peer directory: only split `loc` if
    // the peer actually wrote files inside `loc` (or has no observed_files list
    // to prove disjointness). This keeps clean child dirs like `Brand/Game2`
    // intact when an overly broad parent `Brand` only wrote `Brand/Game1/*`.
    if other.kind == LocationKind::Directory && ci_is_under(&loc.path, &other.path) {
        return other.observed_files.is_empty()
            || other
                .observed_files
                .iter()
                .any(|file| ci_is_under(file, &loc.path));
    }
    false
}

/// Narrows an overlapping Auto `Directory` (`cur_dir`) by descending into its
/// immediate child subdirectories derived from `files`.
///
/// - Child subdirectories disjoint from all `others` become clean
///   `LocationKind::Directory` entries (`shared_split = false`) so overly broad
///   vendor roots (e.g. `Documents/Vendor`) self-heal into per-game directories
///   (e.g. `Documents/Vendor/Game1`).
/// - Child subdirectories that still overlap a peer recurse one level deeper.
/// - Direct files inside a shared directory (with no separating subdirectory)
///   fall back to `LocationKind::File` entries with `shared_split = true`.
fn narrow_overlapping_dir(
    base: &TrackedLocation,
    cur_dir: &str,
    files: &[String],
    others: &[TrackedLocation],
    restored_enabled: bool,
    out: &mut Vec<TrackedLocation>,
) {
    let cur_parts: Vec<&str> = cur_dir.split('/').filter(|s| !s.is_empty()).collect();
    let mut direct_files: Vec<String> = Vec::new();
    let mut child_groups: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();

    for file in files {
        let file_parts: Vec<&str> = file.split('/').filter(|s| !s.is_empty()).collect();
        let under_cur = file_parts.len() > cur_parts.len()
            && file_parts[..cur_parts.len()]
                .iter()
                .zip(&cur_parts)
                .all(|(a, b)| ci_eq(a, b));
        if !under_cur || file_parts.len() == cur_parts.len() + 1 {
            direct_files.push(file.clone());
        } else {
            let child_dir = file_parts[..=cur_parts.len()].join("/");
            let key = child_dir.to_ascii_lowercase();
            let entry = child_groups
                .entry(key)
                .or_insert_with(|| (child_dir, Vec::new()));
            entry.1.push(file.clone());
        }
    }

    for file in direct_files {
        out.push(TrackedLocation {
            anchor: base.anchor,
            path: file.clone(),
            kind: LocationKind::File,
            source: TrackSource::Auto,
            enabled: restored_enabled,
            observed_files: vec![file],
            last_seen_at: base.last_seen_at,
            write_count: base.write_count,
            shared_split: true,
        });
    }

    for (_, (child_dir, child_files)) in child_groups {
        let candidate = TrackedLocation {
            anchor: base.anchor,
            path: child_dir.clone(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: restored_enabled,
            observed_files: child_files.clone(),
            last_seen_at: base.last_seen_at,
            write_count: base.write_count,
            shared_split: false,
        };
        let still_overlaps = others
            .iter()
            .any(|other| dir_overlaps_peer(&candidate, other));
        if still_overlaps {
            narrow_overlapping_dir(
                base,
                &child_dir,
                &child_files,
                others,
                restored_enabled,
                out,
            );
        } else {
            out.push(candidate);
        }
    }
}

fn split_overlapping_dirs(
    profile: &mut SaveProfile,
    others: &[TrackedLocation],
    is_shared: impl Fn(Anchor) -> bool,
) -> bool {
    let mut changed = false;
    let mut next_locations: Vec<TrackedLocation> = Vec::with_capacity(profile.locations.len());
    for loc in profile.locations.drain(..) {
        let overlaps = loc.source == TrackSource::Auto
            && loc.kind == LocationKind::Directory
            && is_shared(loc.anchor)
            && others.iter().any(|other| dir_overlaps_peer(&loc, other));
        if !overlaps {
            next_locations.push(loc);
            continue;
        }
        changed = true;
        if loc.observed_files.is_empty() {
            // No file list to narrow or split into; keep as disabled + flagged so it does not cross-contaminate.
            next_locations.push(TrackedLocation {
                enabled: false,
                shared_split: true,
                ..loc
            });
        } else {
            let restored_enabled = if loc.shared_split && !loc.enabled {
                true
            } else {
                loc.enabled
            };
            narrow_overlapping_dir(
                &loc,
                &loc.path,
                &loc.observed_files,
                others,
                restored_enabled,
                &mut next_locations,
            );
        }
    }
    // Deduplicate in case a file or narrowed directory was already tracked separately,
    // preferring Manual entries over Auto ones.
    next_locations.sort_by_key(|a| {
        (
            a.anchor,
            a.path.to_ascii_lowercase(),
            a.source == TrackSource::Auto,
        )
    });
    next_locations.dedup_by(|a, b| a.anchor == b.anchor && ci_eq(&a.path, &b.path));
    profile.locations = next_locations;
    changed
}

/// Resolves a portable `(anchor, rel_path)` back to a live host path without
/// allowing traversal or symlink escapes outside the anchor root.
pub fn resolve_host_path(
    anchor: Anchor,
    rel_path: &str,
    game_folder: &Path,
    drive_c: &Path,
    program_files: Option<&Path>,
) -> Option<PathBuf> {
    let clean = sanitize_rel_path(rel_path).ok()?;
    #[cfg(windows)]
    if windows::native(drive_c) {
        return windows::resolve(anchor, &clean, game_folder);
    }
    let parts: Vec<&str> = clean.split('/').collect();
    match anchor {
        Anchor::GameDir => resolve_ci_path(game_folder, &parts),
        Anchor::ProgramData => {
            let mut full = Vec::with_capacity(parts.len() + 1);
            full.push("ProgramData");
            full.extend_from_slice(&parts);
            resolve_ci_path(drive_c, &full)
        }
        Anchor::ProgramFiles => {
            if let Some(pf) = program_files
                && let Some(candidate) = resolve_ci_path(pf, &parts)
                && candidate.exists()
            {
                return Some(candidate);
            }
            for name in ["Program Files", "Program Files (x86)"] {
                let mut full = Vec::with_capacity(parts.len() + 1);
                full.push(name);
                full.extend_from_slice(&parts);
                if let Some(candidate) = resolve_ci_path(drive_c, &full)
                    && candidate.exists()
                {
                    return Some(candidate);
                }
            }
            if let Some(pf) = program_files {
                resolve_ci_path(pf, &parts)
            } else {
                let mut full = Vec::with_capacity(parts.len() + 1);
                full.push("Program Files");
                full.extend_from_slice(&parts);
                resolve_ci_path(drive_c, &full)
            }
        }
        Anchor::DriveCRoot => resolve_ci_path(drive_c, &parts),
        Anchor::UserProfile => resolve_user_profile_path(drive_c, &parts),
    }
}

fn legacy_user_profile_variants<'a>(parts: &'a [&'a str]) -> Vec<Vec<&'a str>> {
    let mut variants = vec![parts.to_vec()];
    if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("appdata") {
        if parts[1].eq_ignore_ascii_case("roaming") {
            let mut alt = vec!["Application Data"];
            alt.extend_from_slice(&parts[2..]);
            variants.push(alt);
        } else if parts[1].eq_ignore_ascii_case("local") {
            let mut alt = vec!["Local Settings", "Application Data"];
            alt.extend_from_slice(&parts[2..]);
            variants.push(alt);
        }
    } else if !parts.is_empty() && parts[0].eq_ignore_ascii_case("documents") {
        let mut alt = vec!["My Documents"];
        alt.extend_from_slice(&parts[1..]);
        variants.push(alt);
    }
    variants
}

fn resolve_user_profile_path(drive_c: &Path, parts: &[&str]) -> Option<PathBuf> {
    let users = find_ci_child(drive_c, "users")?;
    let users_meta = fs::symlink_metadata(&users).ok()?;
    if users_meta.file_type().is_symlink() || !users_meta.is_dir() {
        return None;
    }
    if parts
        .first()
        .is_some_and(|p| p.eq_ignore_ascii_case("public"))
    {
        let public = find_ci_child(&users, "Public")?;
        let public_meta = fs::symlink_metadata(&public).ok()?;
        if public_meta.file_type().is_symlink() || !public_meta.is_dir() {
            return None;
        }
        let variants = legacy_user_profile_variants(&parts[1..]);
        let mut fallback = None;
        for variant in &variants {
            if let Some(candidate) = resolve_ci_path(&public, variant) {
                if candidate.exists() {
                    return Some(candidate);
                }
                if fallback.is_none() {
                    fallback = Some(candidate);
                }
            }
        }
        return fallback;
    }
    let variants = legacy_user_profile_variants(parts);
    let mut fallback = None;
    for entry in fs::read_dir(&users).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().eq_ignore_ascii_case("public") {
            continue;
        }
        for variant in &variants {
            if let Some(candidate) = resolve_ci_path(&entry.path(), variant) {
                if candidate.exists() {
                    return Some(candidate);
                }
                if fallback.is_none() {
                    fallback = Some(candidate);
                }
            }
        }
    }
    fallback
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
fn find_ci_child(parent: &Path, name: &str) -> Option<PathBuf> {
    adv_shell::find_ci_child(parent, name)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
fn find_ci_child(parent: &Path, name: &str) -> Option<PathBuf> {
    let target_nfc = normalize_nfc(name);
    let target_lower = target_nfc.to_ascii_lowercase();
    let mut fallback = None;
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let entry_name = entry.file_name();
            let text_nfc = normalize_nfc(&entry_name.to_string_lossy());
            if text_nfc == target_nfc {
                return Some(entry.path());
            }
            if fallback.is_none() && text_nfc.to_ascii_lowercase() == target_lower {
                fallback = Some(entry.path());
            }
        }
        return fallback;
    }
    let exact = parent.join(name);
    fs::symlink_metadata(&exact).is_ok().then_some(exact)
}

fn resolve_ci_path(base: &Path, parts: &[&str]) -> Option<PathBuf> {
    let canon_base = fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let base_exists = fs::symlink_metadata(&canon_base).is_ok();
    let mut cur = canon_base.clone();
    let mut missing = !base_exists;
    for part in parts {
        if !missing {
            if let Some(found) = find_ci_child(&cur, part) {
                let meta = fs::symlink_metadata(&found).ok()?;
                if meta.file_type().is_symlink() {
                    return None;
                }
                let canon_found = fs::canonicalize(&found).ok()?;
                if !canon_found.starts_with(&canon_base) {
                    return None;
                }
                cur = canon_found;
            } else {
                let joined = cur.join(part);
                if fs::symlink_metadata(&joined).is_ok_and(|meta| meta.file_type().is_symlink()) {
                    return None;
                }
                missing = true;
                cur = joined;
            }
        } else {
            cur = cur.join(part);
        }
    }
    if !cur.starts_with(&canon_base) {
        return None;
    }
    Some(cur)
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn is_known_save_dir_name(name: &str) -> bool {
    adv_shell::is_known_save_dir_name(name)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
fn is_reference_save_dir_name(leaf: &str) -> bool {
    let lower = leaf.to_ascii_lowercase();
    if lower.contains("100%")
        || lower.contains("全cg")
        || lower.contains("全回想")
        || lower.contains("全剧情")
        || lower.contains("全劇情")
        || lower.contains("全结局")
        || lower.contains("全結局")
        || lower.contains("全解锁")
        || lower.contains("全解鎖")
        || lower.contains("全收集")
        || lower.contains("全通")
        || lower.contains("全開放")
        || lower.contains("全解放")
        || lower.contains("通关")
        || lower.contains("通關")
        || lower.contains("完美")
        || lower.contains("回想")
        || lower.contains("攻略")
        || lower.contains("特典")
        || lower.contains("福利")
        || lower.contains("备份")
        || lower.contains("備份")
        || lower.contains("原版")
        || lower.contains("初始")
        || lower.contains("参考")
        || lower.contains("參考")
        || lower.contains("赠品")
        || lower.contains("贈品")
        || lower.contains("附带")
        || lower.contains("附帶")
        || lower.contains("附赠")
        || lower.contains("附贈")
        || lower.contains("クリア")
        || lower.contains("コンプ")
        || lower.contains("おまけ")
        || lower.contains("オマケ")
        || lower.contains("バックアップ")
        || lower.contains("予備")
        || lower.contains("初期")
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "cg" | "allcg"
                    | "fullcg"
                    | "cgsave"
                    | "cgsaves"
                    | "allcgsave"
                    | "fullcgsave"
                    | "backup"
                    | "backups"
                    | "bak"
                    | "backupsave"
                    | "savebackup"
                    | "savebak"
                    | "clear"
                    | "cleared"
                    | "clearsave"
                    | "complete"
                    | "completed"
                    | "completesave"
                    | "fullsave"
                    | "omake"
                    | "bonus"
                    | "extra"
                    | "gallery"
                    | "unlock"
                    | "unlocked"
                    | "100pct"
                    | "100percent"
                    | "old"
                    | "oldsave"
                    | "saveold"
                    | "orig"
                    | "original"
            )
        })
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
pub(crate) fn is_known_save_dir_name(name: &str) -> bool {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    if is_reference_save_dir_name(leaf) {
        return false;
    }
    if leaf.contains("存档") || leaf.contains("存檔") || leaf.contains("セーブ") {
        return true;
    }
    let lower = leaf.to_ascii_lowercase();
    if lower == "sav"
        || lower.starts_with("sav_")
        || lower.starts_with("sav-")
        || lower.contains("savedat")
        || lower.contains("save_data")
        || lower.contains("save-data")
        || lower.contains("svdata")
        || lower.contains("userdata")
        || lower.contains("user_data")
        || lower.contains("user-data")
        || lower.contains("savedgames")
        || lower.contains("saved_games")
        || lower.contains("saved-games")
        || lower.ends_with("save")
        || lower.ends_with("saves")
    {
        return true;
    }
    lower.starts_with("save") && !lower.starts_with("saver") && !lower.starts_with("saving")
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
fn is_rollup_save_dir_name_host(anchor: Anchor, rel_dir: &str) -> bool {
    adv_shell::is_rollup_save_dir_name(anchor.into(), rel_dir)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
fn is_rollup_save_dir_name_host(anchor: Anchor, rel_dir: &str) -> bool {
    anchor == Anchor::GameDir && is_known_save_dir_name(rel_dir)
}

#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
fn is_safe_save_directory_host(
    anchor: Anchor,
    rel_dir: &str,
    host_dir: &Path,
    active_files: &HashSet<String>,
) -> bool {
    adv_shell::is_safe_save_directory(anchor.into(), rel_dir, host_dir, active_files, false)
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
fn is_safe_save_directory_host(
    _anchor: Anchor,
    _rel_dir: &str,
    _host_dir: &Path,
    _active_files: &HashSet<String>,
) -> bool {
    false
}

fn parent_rel_path(rel: &str) -> Option<&str> {
    let (parent, _) = rel.rsplit_once('/')?;
    (!parent.is_empty()).then_some(parent)
}

/// Consolidates auto-tracked loose `File` and nested `Directory` entries in
/// `profile` into clean parent `Directory` entries whenever the live directory
/// satisfies all `WINE-SES-16` safety invariants and ownership principles using
/// the accumulated auto-observed files across sessions.
///
/// Preserves `Manual` entries, `ignored` rules, disabled entries, and
/// `shared_split` cross-game entries untouched (`HOST-SAVE-6`).
pub fn consolidate_profile_locations(
    profile: &mut SaveProfile,
    game_folder: &Path,
    drive_c: &Path,
    program_files: Option<&Path>,
    now_ms: u64,
) -> bool {
    let mut changed = false;

    loop {
        // Collect candidate parent directories from enabled, non-split `Auto` entries:
        // - Direct parents of `Auto` `File` entries are always eligible.
        // - Higher ancestor directories are eligible when they have >= 2 distinct
        //   touched immediate child subdirs or carry an explicit save-folder stem.
        let mut direct_file_parents: BTreeSet<(Anchor, String)> = BTreeSet::new();
        let mut ancestor_children: BTreeMap<(Anchor, String), BTreeSet<String>> = BTreeMap::new();
        let mut canonical_dir_case: HashMap<(Anchor, String), String> = HashMap::new();

        for loc in &profile.locations {
            if loc.source != TrackSource::Auto || !loc.enabled || loc.shared_split {
                continue;
            }
            if loc.kind == LocationKind::File
                && let Some(parent) = parent_rel_path(&loc.path)
            {
                let key = (loc.anchor, parent.to_ascii_lowercase());
                canonical_dir_case
                    .entry(key.clone())
                    .or_insert_with(|| parent.to_owned());
                direct_file_parents.insert(key);
            }
            let mut cur: &str = match loc.kind {
                LocationKind::Directory => loc.path.as_str(),
                LocationKind::File => match parent_rel_path(&loc.path) {
                    Some(p) => p,
                    None => continue,
                },
            };
            while let Some(up) = parent_rel_path(cur) {
                let up_key = (loc.anchor, up.to_ascii_lowercase());
                canonical_dir_case
                    .entry(up_key.clone())
                    .or_insert_with(|| up.to_owned());
                ancestor_children
                    .entry(up_key)
                    .or_default()
                    .insert(cur.to_ascii_lowercase());
                cur = up;
            }
        }

        let mut candidates: Vec<(usize, Anchor, String)> = Vec::new();
        let mut seen_cand: HashSet<(Anchor, String)> = HashSet::new();
        for (anchor, dir_lower) in &direct_file_parents {
            if seen_cand.insert((*anchor, dir_lower.clone()))
                && let Some(orig) = canonical_dir_case.get(&(*anchor, dir_lower.clone()))
            {
                let depth = orig.split('/').filter(|s| !s.is_empty()).count();
                candidates.push((depth, *anchor, orig.clone()));
            }
        }
        for ((anchor, dir_lower), children) in &ancestor_children {
            if seen_cand.contains(&(*anchor, dir_lower.clone())) {
                continue;
            }
            if let Some(orig) = canonical_dir_case.get(&(*anchor, dir_lower.clone()))
                && (children.len() >= 2 || is_rollup_save_dir_name_host(*anchor, orig))
            {
                seen_cand.insert((*anchor, dir_lower.clone()));
                let depth = orig.split('/').filter(|s| !s.is_empty()).count();
                candidates.push((depth, *anchor, orig.clone()));
            }
        }

        // Evaluate deepest directories first so bottom-up consolidation stays exact.
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
        });

        let mut round_changed = false;
        for (_, anchor, cand_dir) in candidates {
            if is_ignored(profile, anchor, &cand_dir) {
                continue;
            }
            // Skip if already covered by an existing ancestor or exact Directory
            // with no remaining loose auto children underneath.
            let covered_by_ancestor_dir = profile.locations.iter().any(|loc| {
                loc.anchor == anchor
                    && loc.kind == LocationKind::Directory
                    && !ci_eq(&loc.path, &cand_dir)
                    && ci_is_under(&cand_dir, &loc.path)
            });
            if covered_by_ancestor_dir {
                continue;
            }
            let exact_dir_exists = profile.locations.iter().any(|loc| {
                loc.anchor == anchor
                    && loc.kind == LocationKind::Directory
                    && ci_eq(&loc.path, &cand_dir)
            });
            let has_auto_children = profile.locations.iter().any(|loc| {
                loc.source == TrackSource::Auto
                    && loc.enabled
                    && !loc.shared_split
                    && loc.anchor == anchor
                    && !ci_eq(&loc.path, &cand_dir)
                    && ci_is_under(&loc.path, &cand_dir)
            });
            if exact_dir_exists && !has_auto_children {
                continue;
            }
            // Never collapse a directory that contains disabled, shared_split,
            // or Manual entries inside or on it.
            let blocked_by_protected_entry = profile.locations.iter().any(|loc| {
                loc.anchor == anchor
                    && ci_is_under(&loc.path, &cand_dir)
                    && (!loc.enabled || loc.shared_split || loc.source == TrackSource::Manual)
            });
            if blocked_by_protected_entry {
                continue;
            }

            let mut active_files: HashSet<String> = HashSet::new();
            for loc in &profile.locations {
                if loc.source == TrackSource::Auto
                    && loc.enabled
                    && !loc.shared_split
                    && loc.anchor == anchor
                    && ci_is_under(&loc.path, &cand_dir)
                {
                    for f in &loc.observed_files {
                        active_files.insert(f.clone());
                    }
                    if loc.kind == LocationKind::File {
                        active_files.insert(loc.path.clone());
                    }
                }
            }
            if active_files.is_empty() {
                continue;
            }

            let Some(host_dir) =
                resolve_host_path(anchor, &cand_dir, game_folder, drive_c, program_files)
            else {
                continue;
            };
            if !is_safe_save_directory_host(anchor, &cand_dir, &host_dir, &active_files) {
                continue;
            }

            let mut merged_observed: Vec<String> = Vec::new();
            let mut max_last_seen = now_ms;
            let mut max_write_count = 1u32;
            let mut had_any_seen = false;
            profile.locations.retain(|loc| {
                let absorb = loc.source == TrackSource::Auto
                    && loc.enabled
                    && !loc.shared_split
                    && loc.anchor == anchor
                    && ci_is_under(&loc.path, &cand_dir);
                if absorb {
                    merge_observed_files(&mut merged_observed, &loc.observed_files);
                    if loc.kind == LocationKind::File {
                        merge_observed_files(&mut merged_observed, std::slice::from_ref(&loc.path));
                    }
                    if !had_any_seen || loc.last_seen_at > max_last_seen {
                        max_last_seen = loc.last_seen_at;
                        had_any_seen = true;
                    }
                    max_write_count = max_write_count.max(loc.write_count);
                    false
                } else {
                    true
                }
            });
            profile
                .candidates
                .retain(|cand| !(cand.anchor == anchor && ci_is_under(&cand.path, &cand_dir)));
            profile.locations.push(TrackedLocation {
                anchor,
                path: cand_dir,
                kind: LocationKind::Directory,
                source: TrackSource::Auto,
                enabled: true,
                observed_files: merged_observed,
                last_seen_at: max_last_seen,
                write_count: max_write_count,
                shared_split: false,
            });
            changed = true;
            round_changed = true;
            break;
        }
        if !round_changed {
            break;
        }
    }

    if changed {
        profile
            .locations
            .sort_by_key(|a| (a.anchor, a.path.to_ascii_lowercase()));
        profile.updated_at = now_ms;
    }
    changed
}

/// Checks whether `dir` contains any non-OS-junk file and returns the newest mtime.
fn inspect_probe_dir(dir: &Path) -> (bool, std::time::SystemTime) {
    let mut has_files = false;
    let mut latest = std::time::UNIX_EPOCH;
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 512 {
                break;
            }
            #[cfg(windows)]
            if entry.metadata().is_ok_and(|meta| windows::reparse(&meta)) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "thumbs.db" | ".ds_store" | "desktop.ini" | "icon\r"
                ) {
                    continue;
                }
                has_files = true;
                if let Ok(mtime) = entry.metadata().and_then(|m| m.modified())
                    && mtime > latest
                {
                    latest = mtime;
                }
            }
        }
    }
    (has_files, latest)
}

/// Lightweight cold-start probe for games that have never been played in Hitode
/// yet: looks for common in-folder save directories (including localized
/// variants like `savedatacn`) and Silky's Plus installer state (`HOST-SAVE-5`).
pub fn static_candidates(
    game_folder: &Path,
    exe: &str,
    drive_c: &Path,
    now_ms: u64,
) -> Vec<TrackedCandidate> {
    let mut out = Vec::new();
    if game_folder.as_os_str().is_empty() {
        return out;
    }
    let mut dir_hits: Vec<(bool, std::time::SystemTime, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(game_folder) {
        for entry in entries.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            #[cfg(windows)]
            if windows::reparse(&meta) {
                continue;
            }
            let Some(actual) = entry.file_name().to_str().map(normalize_nfc) else {
                continue;
            };
            if !is_known_save_dir_name(&actual) {
                continue;
            }
            let (has_files, latest) = inspect_probe_dir(&entry.path());
            dir_hits.push((has_files, latest, actual));
        }
    }
    // When at least one save folder already holds files (e.g. `savedatacn` in a
    // CN-patched game beside an empty leftover `savedata`), omit empty siblings
    // and rank the most recently written save folder first.
    let any_nonempty = dir_hits.iter().any(|(has_files, _, _)| *has_files);
    if any_nonempty {
        dir_hits.retain(|(has_files, _, _)| *has_files);
    }
    dir_hits.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
    });
    for (_, _, name) in dir_hits {
        out.push(TrackedCandidate {
            anchor: Anchor::GameDir,
            path: name,
            kind: LocationKind::Directory,
            reason: CandidateReason::StaticProbe,
            last_seen_at: now_ms,
        });
    }

    // Silky's Plus `<exe>_inst.xml` template places saves in `%APPDATA%\SilkysPlus\<stem>`.
    if let Some(stem) = Path::new(exe).file_stem().and_then(|s| s.to_str()) {
        let stem_nfc = normalize_nfc(stem);
        let template = format!("{stem_nfc}_inst.xml");
        if find_ci_child(game_folder, &template).is_some() {
            let rel = format!("AppData/Roaming/SilkysPlus/{stem_nfc}");
            if let Some(host) =
                resolve_host_path(Anchor::UserProfile, &rel, game_folder, drive_c, None)
                && host.is_dir()
            {
                out.push(TrackedCandidate {
                    anchor: Anchor::UserProfile,
                    path: rel,
                    kind: LocationKind::Directory,
                    reason: CandidateReason::StaticProbe,
                    last_seen_at: now_ms,
                });
            }
        }
    }
    out
}

/// Marks `session_gen` as finished so any late checkpoint from that session
/// (or an earlier one) is discarded before touching disk.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn mark_session_finished(session_gen: u64) {
    FINISHED_GEN.fetch_max(session_gen, Ordering::SeqCst);
}

/// Records an observation for `game_id` (scoped to `set_id` when known) after a
/// session ends or at a live pause/background checkpoint.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn record_observation(
    app: &AppHandle,
    game_id: &str,
    set_id: Option<&str>,
    observation: adv_shell::SaveObservation,
    mode: MergeMode,
    is_checkpoint: bool,
    session_gen: u64,
) {
    if mode == MergeMode::Disabled {
        return;
    }
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let _guard = lock_profiles();
    if is_checkpoint && session_gen <= FINISHED_GEN.load(Ordering::SeqCst) {
        return;
    }
    let obs: Observation = observation.into();
    let now = library::now();
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    let game = games.iter().find(|g| g.id == game_id);
    let work_key = game
        .and_then(crate::metadata::Key::of)
        .map(crate::metadata::Key::into_string);
    let drive_c = drive_c_for(app);
    let roots = game.map(|g| crate::save_sets::build_roots(&data_dir, &drive_c, g));
    let is_active_target = set_id.is_none()
        || crate::save_sets::active_set_id(&data_dir, game_id).as_deref() == set_id;
    match crate::save_sets::update_set_profile(
        &data_dir,
        game_id,
        set_id,
        work_key,
        roots.as_ref(),
        |profile| {
            let mut changed = merge_observation(profile, &obs, mode, now, is_checkpoint);
            if !is_checkpoint
                && mode == MergeMode::MainGame
                && is_active_target
                && let Some(g) = game
            {
                changed |= consolidate_profile_locations(
                    profile,
                    &g.folder,
                    &drive_c,
                    g.program_files.as_deref(),
                    now,
                );
            }
            changed
        },
    ) {
        Ok((_, _, true)) => {
            if mode == MergeMode::MainGame {
                arbitrate_cross_game(&data_dir, game_id, &games);
            }
        }
        Ok((_, _, false)) => {}
        Err(error) => {
            eprintln!("could not save profile for {game_id}: {error}");
        }
    }
}

/// Measures a resolved host file or directory (without following symlinks).
fn measure_resolved(path: &Path) -> (bool, usize, u64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (false, 0, 0);
    };
    if meta.file_type().is_symlink() {
        return (false, 0, 0);
    }
    if meta.is_file() {
        return (true, 1, meta.len());
    }
    if !meta.is_dir() {
        return (false, 0, 0);
    }
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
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
                count += 1;
                bytes = bytes.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    (true, count, bytes)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLocationView {
    #[serde(flatten)]
    pub location: TrackedLocation,
    pub exists: bool,
    pub file_count: usize,
    pub bytes: u64,
    pub host_path: Option<PathBuf>,
    pub can_reveal: bool,
}

#[cfg(any(target_os = "android", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum AndroidRevealTarget {
    DriveC(PathBuf),
    Import(PathBuf),
    External(PathBuf),
}

#[cfg(any(desktop, target_os = "android", test))]
fn reveal_target_dir(host: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(host).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let dir = if meta.is_dir() {
        host
    } else if meta.is_file() {
        host.parent()?
    } else {
        return None;
    };
    let canon = fs::canonicalize(dir).ok()?;
    canon.is_dir().then_some(canon)
}

#[cfg(any(target_os = "android", test))]
fn classify_android_reveal(
    folder: &Path,
    drive_c: &Path,
    imports_root: &Path,
) -> Option<AndroidRevealTarget> {
    if let Ok(drive_root) = fs::canonicalize(drive_c)
        && let Ok(rel) = folder.strip_prefix(&drive_root)
    {
        return Some(AndroidRevealTarget::DriveC(rel.to_path_buf()));
    }
    if let Some(rel) = crate::game_storage::relative_copy(imports_root, folder) {
        return Some(AndroidRevealTarget::Import(rel));
    }
    if crate::library::android_external_volume(folder).is_some() {
        return Some(AndroidRevealTarget::External(folder.to_path_buf()));
    }
    None
}

/// Opens a folder, or the one that holds a file, wherever the Files app can reach it.
#[cfg(target_os = "android")]
pub(crate) async fn reveal_android_path(
    app: &AppHandle,
    host: &Path,
    drive_c: &Path,
    imports_root: &Path,
) -> Reply<()> {
    let folder = reveal_target_dir(host).ok_or("path does not exist")?;
    match classify_android_reveal(&folder, drive_c, imports_root) {
        Some(AndroidRevealTarget::DriveC(rel)) => {
            crate::android::reveal_drive_folder(app, &rel).await
        }
        Some(AndroidRevealTarget::Import(rel)) => crate::android::reveal_import(app, &rel).await,
        Some(AndroidRevealTarget::External(dir)) => crate::android::reveal_folder(app, &dir).await,
        None => Err("The system file manager cannot open this folder".into()),
    }
}

pub(crate) fn can_reveal_resolved_path(host: &Path, drive_c: &Path, imports_root: &Path) -> bool {
    #[cfg(desktop)]
    {
        let _ = (drive_c, imports_root);
        reveal_target_dir(host).is_some()
    }
    #[cfg(target_os = "android")]
    {
        reveal_target_dir(host)
            .and_then(|dir| classify_android_reveal(&dir, drive_c, imports_root))
            .is_some()
    }
    #[cfg(not(any(desktop, target_os = "android")))]
    {
        let _ = (host, drive_c, imports_root);
        false
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExistingSaves {
    existing_files: usize,
    existing_bytes: u64,
    existing_truncated: bool,
}

/// A local projection only. Portable profiles and Windows permissions keep
/// the original candidate and never deserialize a path supplied by the UI.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateView {
    #[serde(flatten)]
    pub(crate) candidate: TrackedCandidate,
    pub(crate) resolved_path: Option<PathBuf>,
    #[serde(flatten)]
    pub(crate) existing: Option<ExistingSaves>,
}

impl CandidateView {
    fn new(candidate: TrackedCandidate, _game: &Path) -> Self {
        #[cfg(windows)]
        let resolved_path = windows::resolve(candidate.anchor, &candidate.path, _game);
        #[cfg(not(windows))]
        let resolved_path = None;
        Self {
            #[cfg(windows)]
            existing: resolved_path.as_deref().and_then(windows::preview_existing),
            #[cfg(not(windows))]
            existing: None,
            candidate,
            resolved_path,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveProfileView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) discovery: Option<&'static str>,
    pub game_id: String,
    pub locations: Vec<ResolvedLocationView>,
    pub registry_keys: Vec<TrackedRegistryKey>,
    pub candidates: Vec<CandidateView>,
    pub ignored: Vec<IgnoredRule>,
    pub updated_at: u64,
}

/// Merge local observations before making the exit backup. Only the main
/// game may establish new permissions from the native process journal.
#[cfg(windows)]
pub(crate) fn observe_windows(
    app: &AppHandle,
    game_id: &str,
    started_at: u64,
    evidence: windows::journal::Evidence,
    main_program: bool,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = crate::save_sets::lookup_game(app, game_id)?;
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    let _guard = lock_profiles();
    if crate::save_sets::load_pending_tx(&data_dir, game_id).is_some() {
        return Err("An interrupted save operation needs recovery".into());
    }
    let drive = drive_c_for(app);
    let roots = crate::save_sets::build_roots(&data_dir, &drive, &game);
    let mut local = windows::Permissions::read(&data_dir, game_id)?;
    let profile = crate::save_sets::load_active_profile(&data_dir, game_id);
    let mut before = profile.clone();
    local.clone().show_hints(&mut before);
    let shared = games
        .iter()
        .any(|g| g.id != game_id && g.folder == game.folder);
    let mut obs = windows_observation(
        &roots,
        &profile,
        &mut local,
        started_at,
        shared || !main_program,
    );
    if main_program && !shared {
        evidence.adopt(&roots, game_id, &games, &profile, &mut local, &mut obs);
    }
    evidence.merge(&roots, &profile, &mut local);
    local.write(&data_dir, game_id)?;
    let mut after = if obs.entries.is_empty()
        && obs.candidates.is_empty()
        && obs.registry_keys.is_empty()
    {
        profile
    } else {
        crate::save_sets::update_set_profile(
            &data_dir,
            game_id,
            None,
            None,
            Some(&roots),
            |profile| merge_observation(profile, &obs, MergeMode::MainGame, library::now(), false),
        )?;
        arbitrate_cross_game(&data_dir, game_id, &games);
        crate::save_sets::load_active_profile(&data_dir, game_id)
    };
    local.show_hints(&mut after);
    drop(_guard);
    if windows::needs_review(&before, &after) {
        crate::game_windows::tray::notify(
            app,
            crate::game_windows::tray::SyncTarget::game(game_id),
            [
                "发现新的存档位置，尚未备份。请在游戏的「存档」页确认。",
                "新しいセーブ場所は未バックアップです。ゲームの「セーブデータ」で確認してください。",
                "New save locations are not backed up. Review them on the game’s Saves page.",
            ],
        );
    }
    Ok(())
}

#[cfg(windows)]
fn windows_observation(
    roots: &crate::save_sets::HostRoots<'_>,
    profile: &SaveProfile,
    local: &mut windows::Permissions,
    started_at: u64,
    shared: bool,
) -> Observation {
    let mut obs = Observation::default();
    for candidate in static_candidates(roots.game_folder, roots.exe, roots.drive_c, library::now())
    {
        let TrackedCandidate {
            anchor,
            path,
            kind,
            reason,
            ..
        } = candidate;
        if is_ignored(profile, anchor, &path)
            || profile.locations.iter().any(|l| {
                l.anchor == anchor && (ci_eq(&l.path, &path) || ci_is_under(&l.path, &path))
            })
        {
            continue;
        }
        let changed = anchor == Anchor::GameDir
            && !shared
            && crate::save_sets::validate_save_location(anchor, &path, kind, roots).is_ok()
            && inspect_probe_dir(&roots.game_folder.join(&path))
                .1
                .duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|time| time.as_millis() >= u128::from(started_at) && !time.is_zero());
        if changed {
            local.set_file(anchor, &path, Some(kind));
            obs.entries.push(ObservationEntry {
                anchor,
                path,
                kind,
                observed_files: vec![],
            });
        } else {
            obs.candidates.push(ObservationCandidate {
                anchor,
                path,
                kind,
                reason,
            });
        }
    }
    obs
}

#[tauri::command]
pub async fn game_save_profile(app: AppHandle, game_id: String) -> Reply<SaveProfileView> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let (game, games) = {
        let state = app.state::<Mutex<Library>>();
        let lib = state.lock().unwrap();
        let target = lib.metadata_target(&game_id).map_err(|e| e.to_string())?;
        (target, lib.games.clone())
    };
    let app_handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        let mut profile = crate::save_sets::load_active_profile(&data_dir, &game_id);
        // One-time upgrade self-healing for local-only unsynced profiles: collapse
        // legacy loose auto files into clean directory entries when idle and no
        // interrupted save transaction or temporary revert is pending. Already-synced
        // sets (`head_rev` present) stay read-only here so unplayed devices never
        // synthesize a conflicting local revision; they consolidate on the next real
        // game exit.
        let is_busy = app_handle
            .state::<crate::game_storage::Activity>()
            .is_busy();
        let is_unsynced = crate::save_sets::load_existing_active_set_meta(&data_dir, &game_id)
            .is_none_or(|meta| meta.head_rev.is_none());
        if !is_busy
            && !game.folder.as_os_str().is_empty()
            && is_unsynced
            && !crate::save_sets::has_temporary_revert(&data_dir, &game_id)
            && crate::save_sets::load_pending_tx(&data_dir, &game_id).is_none()
        {
            let mut candidate = profile.clone();
            let now = library::now();
            if consolidate_profile_locations(
                &mut candidate,
                &game.folder,
                &drive_c,
                game.program_files.as_deref(),
                now,
            ) {
                let work_key =
                    crate::metadata::Key::of(&game).map(crate::metadata::Key::into_string);
                let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
                if crate::save_sets::update_set_profile(
                    &data_dir,
                    &game_id,
                    None,
                    work_key,
                    Some(&roots),
                    |p| {
                        *p = candidate.clone();
                        true
                    },
                )
                .is_ok()
                {
                    arbitrate_cross_game(&data_dir, &game_id, &games);
                    profile = crate::save_sets::load_active_profile(&data_dir, &game_id);
                }
            }
        }
        #[cfg(windows)]
        let discovery = {
            let permissions = windows::Permissions::read(&data_dir, &game_id)?;
            let status = permissions.discovery;
            permissions.show_hints(&mut profile);
            status
        };
        let imports_root = data_dir.join("imports");
        let locations: Vec<ResolvedLocationView> = profile
            .locations
            .iter()
            .map(|loc| {
                let host = resolve_host_path(
                    loc.anchor,
                    &loc.path,
                    &game.folder,
                    &drive_c,
                    game.program_files.as_deref(),
                );
                let (exists, file_count, bytes) = host
                    .as_deref()
                    .map(measure_resolved)
                    .unwrap_or((false, 0, 0));
                let can_reveal = host
                    .as_deref()
                    .is_some_and(|p| can_reveal_resolved_path(p, &drive_c, &imports_root));
                ResolvedLocationView {
                    location: loc.clone(),
                    exists,
                    file_count,
                    bytes,
                    host_path: host,
                    can_reveal,
                }
            })
            .collect();

        let mut candidates = profile.candidates.clone();
        if locations.is_empty() {
            for probed in static_candidates(&game.folder, &game.exe, &drive_c, library::now()) {
                if !is_ignored(&profile, probed.anchor, &probed.path)
                    && !candidates
                        .iter()
                        .any(|c| c.anchor == probed.anchor && ci_eq(&c.path, &probed.path))
                {
                    candidates.push(probed);
                }
            }
        }

        Ok(SaveProfileView {
            #[cfg(windows)]
            discovery: discovery.map(|state| state.label()),
            #[cfg(not(windows))]
            discovery: None,
            game_id,
            locations,
            registry_keys: profile.registry_keys,
            candidates: candidates
                .into_iter()
                .map(|item| CandidateView::new(item, &game.folder))
                .collect(),
            ignored: profile.ignored,
            updated_at: profile.updated_at,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_profile_ignore(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let clean = sanitize_rel_path(&path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        #[cfg(windows)]
        {
            let mut local = windows::Permissions::editable(&data_dir, &game_id)?;
            local.set_file(anchor, &clean, None);
            local.write(&data_dir, &game_id)?;
        }
        crate::save_sets::update_set_profile(&data_dir, &game_id, None, None, None, |profile| {
            if !profile
                .ignored
                .iter()
                .any(|rule| rule.anchor == anchor && ci_eq(&rule.path, &clean))
            {
                profile.ignored.push(IgnoredRule {
                    anchor,
                    path: clean.clone(),
                });
            }
            profile
                .locations
                .retain(|loc| !(loc.anchor == anchor && ci_is_under(&loc.path, &clean)));
            profile
                .candidates
                .retain(|cand| !(cand.anchor == anchor && ci_is_under(&cand.path, &clean)));
            profile.updated_at = library::now();
            true
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_profile_unignore(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let clean = sanitize_rel_path(&path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        crate::save_sets::update_set_profile(&data_dir, &game_id, None, None, None, |profile| {
            profile
                .ignored
                .retain(|rule| !(rule.anchor == anchor && ci_eq(&rule.path, &clean)));
            profile.updated_at = library::now();
            true
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_profile_adopt_candidate(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
    kind: LocationKind,
) -> Reply<()> {
    add_manual_location_impl(app, game_id, anchor, path, kind).await
}

#[tauri::command]
pub async fn save_profile_add_manual(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
    kind: LocationKind,
) -> Reply<()> {
    add_manual_location_impl(app, game_id, anchor, path, kind).await
}

async fn add_manual_location_impl(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
    kind: LocationKind,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = app
        .state::<Mutex<Library>>()
        .lock()
        .unwrap()
        .games
        .iter()
        .find(|g| g.id == game_id)
        .cloned();
    let clean = sanitize_rel_path(&path)?;
    #[cfg(windows)]
    let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        let roots = game
            .as_ref()
            .map(|g| crate::save_sets::build_roots(&data_dir, &drive_c, g))
            .ok_or_else(|| format!("game not found: {game_id}"))?;
        crate::save_sets::validate_save_location(anchor, &clean, kind, &roots)?;
        #[cfg(windows)]
        {
            windows::Ownership::others(&data_dir, &game_id, &games)?.check(
                roots.game_folder,
                anchor,
                &clean,
            )?;
            let mut local = windows::Permissions::editable(&data_dir, &game_id)?;
            local.set_file(anchor, &clean, Some(kind));
            local.write(&data_dir, &game_id)?;
        }
        crate::save_sets::update_set_profile(
            &data_dir,
            &game_id,
            None,
            None,
            Some(&roots),
            |profile| {
                let now = library::now();
                profile
                    .ignored
                    .retain(|rule| !(rule.anchor == anchor && ci_is_under(&clean, &rule.path)));
                profile.candidates.retain(|cand| {
                    !(cand.anchor == anchor
                        && (ci_eq(&cand.path, &clean)
                            || (kind == LocationKind::Directory
                                && ci_is_under(&cand.path, &clean))))
                });
                let mut absorbed_files = Vec::new();
                if kind == LocationKind::Directory {
                    profile.locations.retain(|loc| {
                        let absorb = loc.source == TrackSource::Auto
                            && !loc.shared_split
                            && loc.anchor == anchor
                            && !ci_eq(&loc.path, &clean)
                            && ci_is_under(&loc.path, &clean);
                        if absorb {
                            absorbed_files.extend(loc.observed_files.iter().cloned());
                            if loc.kind == LocationKind::File {
                                absorbed_files.push(loc.path.clone());
                            }
                            false
                        } else {
                            true
                        }
                    });
                }
                if let Some(existing) = profile
                    .locations
                    .iter_mut()
                    .find(|loc| loc.anchor == anchor && ci_eq(&loc.path, &clean))
                {
                    existing.kind = kind;
                    existing.source = TrackSource::Manual;
                    existing.enabled = true;
                    existing.last_seen_at = now;
                    merge_observed_files(&mut existing.observed_files, &absorbed_files);
                } else {
                    let mut observed_files = if kind == LocationKind::File {
                        vec![clean.clone()]
                    } else {
                        Vec::new()
                    };
                    merge_observed_files(&mut observed_files, &absorbed_files);
                    profile.locations.push(TrackedLocation {
                        anchor,
                        path: clean.clone(),
                        kind,
                        source: TrackSource::Manual,
                        enabled: true,
                        observed_files,
                        last_seen_at: now,
                        write_count: 0,
                        shared_split: false,
                    });
                }
                profile
                    .locations
                    .sort_by_key(|a| (a.anchor, a.path.to_ascii_lowercase()));
                profile.updated_at = now;
                true
            },
        )
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_profile_remove_location(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let clean = sanitize_rel_path(&path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        #[cfg(windows)]
        {
            let mut local = windows::Permissions::editable(&data_dir, &game_id)?;
            local.set_file(anchor, &clean, None);
            local.write(&data_dir, &game_id)?;
        }
        crate::save_sets::update_set_profile(&data_dir, &game_id, None, None, None, |profile| {
            #[cfg(windows)]
            if profile.locations.iter().any(|loc| {
                loc.anchor == anchor && loc.source == TrackSource::Auto && ci_eq(&loc.path, &clean)
            }) && !is_ignored(profile, anchor, &clean)
            {
                profile.ignored.push(IgnoredRule {
                    anchor,
                    path: clean.clone(),
                });
            }
            profile
                .locations
                .retain(|loc| !(loc.anchor == anchor && ci_eq(&loc.path, &clean)));
            profile.updated_at = library::now();
            true
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(windows)]
#[tauri::command]
pub async fn save_profile_add_registry(app: AppHandle, game_id: String, path: String) -> Reply<()> {
    save_profile_toggle_registry(app, game_id, path, true).await
}

#[tauri::command]
pub async fn save_profile_toggle_registry(
    app: AppHandle,
    game_id: String,
    path: String,
    enabled: bool,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let (path, games) = {
        crate::save_sets::lookup_game(&app, &game_id)?;
        let games = app.state::<Mutex<Library>>().lock().unwrap().games.clone();
        (windows::logical_key(&path)?, games)
    };
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = lock_profiles();
        #[cfg(windows)]
        {
            if enabled
                && games.iter().any(|g| {
                    g.id != game_id
                        && crate::save_sets::load_active_profile(&data_dir, &g.id)
                            .registry_keys
                            .iter()
                            .any(|other| other.enabled && reg_keys_overlap(&path, &other.path))
                })
            {
                return Err("Another game already uses this registry location".into());
            }
            let mut local = windows::Permissions::editable(&data_dir, &game_id)?;
            local.set_registry(&path, enabled)?;
            local.write(&data_dir, &game_id)?;
        }
        crate::save_sets::update_set_profile(&data_dir, &game_id, None, None, None, |profile| {
            #[cfg(windows)]
            if enabled && !profile.registry_keys.iter().any(|k| ci_eq(&k.path, &path)) {
                profile.registry_keys.push(TrackedRegistryKey {
                    path: path.clone(),
                    source: TrackSource::Manual,
                    enabled,
                    last_seen_at: library::now(),
                    shared_conflict: false,
                });
            }
            if let Some(key) = profile
                .registry_keys
                .iter_mut()
                .find(|k| ci_eq(&k.path, &path))
            {
                key.enabled = enabled;
                profile.updated_at = library::now();
                true
            } else {
                false
            }
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn reveal_save_location(
    app: AppHandle,
    game_id: String,
    anchor: Anchor,
    path: String,
) -> Reply<()> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = drive_c_for(&app);
    let game = {
        let state = app.state::<Mutex<Library>>();
        let lib = state.lock().unwrap();
        lib.metadata_target(&game_id).map_err(|e| e.to_string())?
    };
    let host = resolve_host_path(
        anchor,
        &path,
        &game.folder,
        &drive_c,
        game.program_files.as_deref(),
    )
    .ok_or("save location path is invalid")?;

    #[cfg(desktop)]
    {
        let _ = data_dir;
        if reveal_target_dir(&host).is_none() {
            return Err("path does not exist".into());
        }
        tauri_plugin_opener::reveal_item_in_dir(host).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "android")]
    {
        reveal_android_path(&app, &host, &drive_c, &data_dir.join("imports")).await
    }
    #[cfg(not(any(desktop, target_os = "android")))]
    {
        let _ = (data_dir, host);
        Err("revealing paths is not supported on mobile".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hitode-saves-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    // spec: HOST-SAVE-13
    #[cfg(windows)]
    #[test]
    fn preview_resolves_only_local_targets_without_creating_or_persisting_them() {
        let root = unique_dir("preview");
        let candidate = TrackedCandidate {
            anchor: Anchor::GameDir,
            path: "slots".into(),
            kind: LocationKind::Directory,
            reason: CandidateReason::StaticProbe,
            last_seen_at: 0,
        };
        let view = CandidateView::new(candidate.clone(), &root);
        assert_eq!(view.resolved_path, Some(root.join("slots")));
        assert!(!root.join("slots").exists());
        assert!(
            serde_json::to_value(&candidate)
                .unwrap()
                .get("resolvedPath")
                .is_none()
        );
        let unsupported = CandidateView::new(
            TrackedCandidate {
                anchor: Anchor::DriveCRoot,
                ..candidate
            },
            &root,
        );
        assert!(serde_json::to_value(unsupported).unwrap()["resolvedPath"].is_null());
        fs::remove_dir(root).unwrap();
    }

    // spec: HOST-SAVE-13
    #[cfg(windows)]
    #[test]
    fn existing_save_preview_is_bounded_and_never_grants_access() {
        let root = unique_dir("existing");
        let slots = root.join("slots");
        fs::create_dir_all(slots.join("sub")).unwrap();
        fs::write(slots.join("one.sav"), b"one").unwrap();
        fs::write(slots.join("sub/two.sav"), b"second").unwrap();
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/other.sav"), b"outside").unwrap();
        // Junctions do not need the symbolic link privilege.
        let junction = std::process::Command::new("cmd.exe")
            .current_dir(&root)
            .args(["/d", "/c", "mklink", "/J", "slots\\link", "outside"])
            .output()
            .unwrap();
        assert!(junction.status.success(), "{junction:?}");
        assert!(windows::reparse(
            &slots.join("link").symlink_metadata().unwrap()
        ));
        let candidate = TrackedCandidate {
            anchor: Anchor::GameDir,
            path: "slots".into(),
            kind: LocationKind::Directory,
            reason: CandidateReason::StaticProbe,
            last_seen_at: 0,
        };
        let profile = SaveProfile {
            candidates: vec![candidate.clone()],
            ..Default::default()
        };
        save_profile(&root, "game", &profile).unwrap();
        let path = profile_path(&root, "game").unwrap();
        let before = fs::read(&path).unwrap();
        let preview =
            || serde_json::to_value(CandidateView::new(candidate.clone(), &root)).unwrap();
        let view = preview();
        assert_eq!(view["existingFiles"], 2);
        assert_eq!(view["existingBytes"], 9);
        assert_eq!(view["existingTruncated"], false);
        assert!(windows::preview_existing(&slots.join("link/other.sav")).is_none());
        let single = windows::preview_existing(&slots.join("one.sav")).unwrap();
        assert_eq!((single.existing_files, single.existing_bytes), (1, 3));

        let deep = slots.join("1/2/3/4/5/6/7/8");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deep.sav"), b"deep").unwrap();
        let view = preview();
        assert_eq!(view["existingFiles"], 2);
        assert_eq!(view["existingTruncated"], true);
        let many = root.join("many");
        fs::create_dir(&many).unwrap();
        for i in 0..513 {
            fs::write(many.join(i.to_string()), b"x").unwrap();
        }
        let bounded = windows::preview_existing(&many).unwrap();
        assert_eq!((bounded.existing_files, bounded.existing_bytes), (512, 512));
        assert!(bounded.existing_truncated);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(load_profile(&root, "game"), profile);
        assert!(!path.with_file_name("windows-saves.json").exists());
        assert_eq!(fs::read(slots.join("one.sav")).unwrap(), b"one");
        fs::remove_dir_all(root).unwrap();
    }

    fn game(id: &str, folder: PathBuf, vndb_id: Option<&str>) -> LibraryGame {
        LibraryGame {
            id: id.into(),
            title: id.into(),
            folder,
            exe: "game.exe".into(),
            vndb: vndb_id.map(|vid| crate::metadata::Novel {
                id: vid.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // spec: HOST-SAVE-6
    #[test]
    fn merges_across_sessions_respects_ignored_and_subsumes_auto_children() {
        let mut profile = SaveProfile::default();
        profile.ignored.push(IgnoredRule {
            anchor: Anchor::GameDir,
            path: "debug.txt".into(),
        });
        profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "savedata/manual.sav".into(),
            kind: LocationKind::File,
            source: TrackSource::Manual,
            enabled: true,
            observed_files: vec!["savedata/manual.sav".into()],
            last_seen_at: 100,
            write_count: 0,
            shared_split: false,
        });

        let first = Observation {
            entries: vec![
                ObservationEntry {
                    anchor: Anchor::GameDir,
                    path: "config.ini".into(),
                    kind: LocationKind::File,
                    observed_files: vec!["config.ini".into()],
                },
                ObservationEntry {
                    anchor: Anchor::GameDir,
                    path: "savedata/slot01.sav".into(),
                    kind: LocationKind::File,
                    observed_files: vec!["savedata/slot01.sav".into()],
                },
                ObservationEntry {
                    anchor: Anchor::GameDir,
                    path: "debug.txt".into(),
                    kind: LocationKind::File,
                    observed_files: vec!["debug.txt".into()],
                },
            ],
            candidates: vec![],
            deleted_existing: vec![],
            registry_keys: vec![r"HKCU\Software\Brand\Game\Audio".into()],
        };
        assert!(merge_observation(
            &mut profile,
            &first,
            MergeMode::MainGame,
            200,
            false
        ));
        assert_eq!(profile.locations.len(), 3);
        assert!(profile.locations.iter().all(|l| l.path != "debug.txt"));

        // Second session promotes `savedata` to Directory: auto child `slot01.sav`
        // is absorbed while `manual.sav` stays intact, and ancestor registry key
        // absorbs its auto child key.
        let second = Observation {
            entries: vec![ObservationEntry {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
                observed_files: vec!["savedata/slot02.sav".into()],
            }],
            candidates: vec![],
            deleted_existing: vec![],
            registry_keys: vec![r"HKCU\Software\Brand\Game".into()],
        };
        assert!(merge_observation(
            &mut profile,
            &second,
            MergeMode::MainGame,
            300,
            false
        ));
        assert!(profile.locations.iter().any(|l| {
            l.path == "savedata"
                && l.kind == LocationKind::Directory
                && l.observed_files == vec!["savedata/slot01.sav", "savedata/slot02.sav"]
        }));
        assert!(
            profile
                .locations
                .iter()
                .any(|l| l.path == "savedata/manual.sav" && l.source == TrackSource::Manual)
        );
        assert!(
            !profile
                .locations
                .iter()
                .any(|l| l.path == "savedata/slot01.sav")
        );
        assert_eq!(profile.registry_keys.len(), 1);
        assert_eq!(profile.registry_keys[0].path, r"HKCU\Software\Brand\Game");
    }

    // spec: HOST-SAVE-6
    #[test]
    fn aux_program_mode_holds_new_writes_as_candidates_only() {
        let mut profile = SaveProfile::default();
        let obs = Observation {
            entries: vec![ObservationEntry {
                anchor: Anchor::GameDir,
                path: "patch_output".into(),
                kind: LocationKind::Directory,
                observed_files: vec!["patch_output/a.dat".into()],
            }],
            candidates: vec![],
            deleted_existing: vec![],
            registry_keys: vec![r"HKCU\Software\Patcher".into()],
        };
        assert!(merge_observation(
            &mut profile,
            &obs,
            MergeMode::AuxProgram,
            100,
            false
        ));
        assert!(profile.locations.is_empty());
        assert!(profile.registry_keys.is_empty());
        assert_eq!(profile.candidates.len(), 1);
        assert_eq!(profile.candidates[0].reason, CandidateReason::AuxProgram);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn cross_game_arbitration_splits_overlapping_shared_dirs_but_exempts_same_vndb() {
        let data = unique_dir("arbitrate");
        let g1 = game("game1", data.join("g1"), Some("v100"));
        let g2 = game("game2", data.join("g2"), Some("v200"));
        let g3 = game("game3", data.join("g3"), Some("v100"));

        let mut p1 = SaveProfile::default();
        merge_observation(
            &mut p1,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/SharedEngine".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/SharedEngine/g1.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![r"HKCU\Software\SharedEngine".into()],
            },
            MergeMode::MainGame,
            10,
            false,
        );
        save_profile(&data, "game1", &p1).unwrap();

        let mut p2 = SaveProfile::default();
        merge_observation(
            &mut p2,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/SharedEngine".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/SharedEngine/g2.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![r"HKCU\Software\SharedEngine".into()],
            },
            MergeMode::MainGame,
            20,
            false,
        );
        save_profile(&data, "game2", &p2).unwrap();

        // Game 3 shares VNDB v100 with Game 1 and uses its own unrelated dir.
        let mut p3 = SaveProfile::default();
        merge_observation(
            &mut p3,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/SharedEngine".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/SharedEngine/g3.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            30,
            false,
        );
        save_profile(&data, "game3", &p3).unwrap();

        // Arbitrating game1 against [g1, g2] splits both g1 and g2 into File entries.
        arbitrate_cross_game(&data, "game1", &[g1.clone(), g2.clone()]);
        let after1 = load_profile(&data, "game1");
        let after2 = load_profile(&data, "game2");
        assert_eq!(after1.locations.len(), 1);
        assert_eq!(after1.locations[0].kind, LocationKind::File);
        assert_eq!(
            after1.locations[0].path,
            "AppData/Roaming/SharedEngine/g1.sav"
        );
        assert!(after1.locations[0].shared_split);
        assert!(after1.registry_keys[0].shared_conflict);

        assert_eq!(after2.locations.len(), 1);
        assert_eq!(after2.locations[0].kind, LocationKind::File);
        assert_eq!(
            after2.locations[0].path,
            "AppData/Roaming/SharedEngine/g2.sav"
        );
        assert!(after2.locations[0].shared_split);
        assert!(after2.registry_keys[0].shared_conflict);

        // Arbitrating game3 against game1 alone (same VNDB v100) keeps game3's directory intact.
        arbitrate_cross_game(&data, "game3", &[g1, g3]);
        let after3 = load_profile(&data, "game3");
        assert_eq!(after3.locations[0].kind, LocationKind::Directory);
        assert!(!after3.locations[0].shared_split);

        // Subsequent session of game1 observing `SharedEngine` again must NOT re-promote
        // it back into a Directory; new direct files stay split.
        let mut p1_next = after1;
        merge_observation(
            &mut p1_next,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/SharedEngine".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec![
                        "AppData/Roaming/SharedEngine/g1.sav".into(),
                        "AppData/Roaming/SharedEngine/g1_extra.sav".into(),
                    ],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            40,
            false,
        );
        assert_eq!(p1_next.locations.len(), 2);
        assert!(
            p1_next
                .locations
                .iter()
                .all(|l| l.kind == LocationKind::File && l.shared_split)
        );

        let _ = fs::remove_dir_all(data);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn arbitration_preserves_clean_child_dirs_and_flags_registry_prefix_overlaps() {
        let data = unique_dir("arbitrate-clean-child");
        let g1 = game("game1", data.join("g1"), Some("v1"));
        let g2 = game("game2", data.join("g2"), Some("v2"));
        let g3 = game("game3", data.join("g3"), Some("v3"));

        let mut p1 = SaveProfile::default();
        merge_observation(
            &mut p1,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/Brand".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/Brand/Game1/a.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![r"HKCU\Software\Brand".into()],
            },
            MergeMode::MainGame,
            10,
            false,
        );
        save_profile(&data, "game1", &p1).unwrap();

        let mut p2 = SaveProfile::default();
        merge_observation(
            &mut p2,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/Brand/Game2".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/Brand/Game2/b.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![r"HKCU\Software\Brand\Game2".into()],
            },
            MergeMode::MainGame,
            20,
            false,
        );
        save_profile(&data, "game2", &p2).unwrap();

        let mut p3 = SaveProfile::default();
        merge_observation(
            &mut p3,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "AppData/Roaming/Brand/Game3".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec!["AppData/Roaming/Brand/Game3/c.sav".into()],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            30,
            false,
        );
        save_profile(&data, "game3", &p3).unwrap();

        arbitrate_cross_game(&data, "game2", &[g1.clone(), g2.clone(), g3.clone()]);
        let after1 = load_profile(&data, "game1");
        let after2 = load_profile(&data, "game2");
        let after3 = load_profile(&data, "game3");

        // Overly broad parent `Brand` narrows cleanly into disjoint `Brand/Game1` Directory.
        assert_eq!(after1.locations.len(), 1);
        assert_eq!(after1.locations[0].kind, LocationKind::Directory);
        assert_eq!(after1.locations[0].path, "AppData/Roaming/Brand/Game1");
        assert_eq!(
            after1.locations[0].observed_files,
            vec!["AppData/Roaming/Brand/Game1/a.sav"]
        );
        assert!(!after1.locations[0].shared_split);
        // Clean child directories `Brand/Game2` and `Brand/Game3` stay intact!
        assert_eq!(after2.locations[0].kind, LocationKind::Directory);
        assert_eq!(after2.locations[0].path, "AppData/Roaming/Brand/Game2");
        assert!(!after2.locations[0].shared_split);
        assert_eq!(after3.locations[0].kind, LocationKind::Directory);
        assert_eq!(after3.locations[0].path, "AppData/Roaming/Brand/Game3");
        // Ancestor/descendant registry keys are both marked conflicted.
        assert!(after1.registry_keys[0].shared_conflict);
        assert!(after2.registry_keys[0].shared_conflict);

        let _ = fs::remove_dir_all(data);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn arbitration_narrows_broad_vendor_roots_recursively_and_preserves_direct_file_splits() {
        let data = unique_dir("arbitrate-narrow");
        let g1 = game("game1", data.join("g1"), Some("v1"));
        let g2 = game("game2", data.join("g2"), Some("v2"));

        // 1. Both games start with overly broad `Documents/Vendor` plus multi-level
        //    `Documents/Publisher` and mixed direct file `Documents/Mixed/common.cfg`.
        let mut p1 = SaveProfile::default();
        merge_observation(
            &mut p1,
            &Observation {
                entries: vec![
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Vendor".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec!["Documents/Vendor/Game1/saves/a.sav".into()],
                    },
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Publisher".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec!["Documents/Publisher/Brand/Game1/a.sav".into()],
                    },
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Mixed".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec![
                            "Documents/Mixed/common.cfg".into(),
                            "Documents/Mixed/Game1/a.sav".into(),
                        ],
                    },
                ],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            10,
            false,
        );
        save_profile(&data, "game1", &p1).unwrap();

        let mut p2 = SaveProfile::default();
        merge_observation(
            &mut p2,
            &Observation {
                entries: vec![
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Vendor".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec!["Documents/Vendor/Game2/saves/b.sav".into()],
                    },
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Publisher/Brand/Game2".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec!["Documents/Publisher/Brand/Game2/b.sav".into()],
                    },
                    ObservationEntry {
                        anchor: Anchor::UserProfile,
                        path: "Documents/Mixed/Game2".into(),
                        kind: LocationKind::Directory,
                        observed_files: vec!["Documents/Mixed/Game2/b.sav".into()],
                    },
                ],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            20,
            false,
        );
        save_profile(&data, "game2", &p2).unwrap();

        arbitrate_cross_game(&data, "game1", &[g1.clone(), g2.clone()]);
        let after1 = load_profile(&data, "game1");
        let after2 = load_profile(&data, "game2");

        let s1: Vec<(&str, LocationKind, bool)> = after1
            .locations
            .iter()
            .map(|l| (l.path.as_str(), l.kind, l.shared_split))
            .collect();
        assert_eq!(
            s1,
            vec![
                ("Documents/Mixed/common.cfg", LocationKind::File, true),
                ("Documents/Mixed/Game1", LocationKind::Directory, false),
                (
                    "Documents/Publisher/Brand/Game1",
                    LocationKind::Directory,
                    false
                ),
                ("Documents/Vendor/Game1", LocationKind::Directory, false),
            ]
        );

        let s2: Vec<(&str, LocationKind, bool)> = after2
            .locations
            .iter()
            .map(|l| (l.path.as_str(), l.kind, l.shared_split))
            .collect();
        assert_eq!(
            s2,
            vec![
                ("Documents/Mixed/Game2", LocationKind::Directory, false),
                (
                    "Documents/Publisher/Brand/Game2",
                    LocationKind::Directory,
                    false
                ),
                ("Documents/Vendor/Game2", LocationKind::Directory, false),
            ]
        );

        // Subsequent observation of `Documents/Mixed` must keep `common.cfg` split
        // while folding `Game1/b.sav` into `Directory: Documents/Mixed/Game1` without
        // spawning a duplicate File entry.
        let mut p1_next = after1;
        merge_observation(
            &mut p1_next,
            &Observation {
                entries: vec![ObservationEntry {
                    anchor: Anchor::UserProfile,
                    path: "Documents/Mixed".into(),
                    kind: LocationKind::Directory,
                    observed_files: vec![
                        "Documents/Mixed/common.cfg".into(),
                        "Documents/Mixed/Game1/b.sav".into(),
                    ],
                }],
                candidates: vec![],
                deleted_existing: vec![],
                registry_keys: vec![],
            },
            MergeMode::MainGame,
            30,
            false,
        );
        let mixed_locs: Vec<(&str, LocationKind, bool)> = p1_next
            .locations
            .iter()
            .filter(|l| l.path.starts_with("Documents/Mixed"))
            .map(|l| (l.path.as_str(), l.kind, l.shared_split))
            .collect();
        assert_eq!(
            mixed_locs,
            vec![
                ("Documents/Mixed/common.cfg", LocationKind::File, true),
                ("Documents/Mixed/Game1", LocationKind::Directory, false),
            ]
        );
        let game1_dir = p1_next
            .locations
            .iter()
            .find(|l| l.path == "Documents/Mixed/Game1")
            .unwrap();
        assert_eq!(
            game1_dir.observed_files,
            vec!["Documents/Mixed/Game1/a.sav", "Documents/Mixed/Game1/b.sav"]
        );

        let _ = fs::remove_dir_all(data);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn checkpoint_does_not_inflate_write_count_or_rewrite_unchanged_profile() {
        let mut profile = SaveProfile::default();
        let obs = Observation {
            entries: vec![ObservationEntry {
                anchor: Anchor::GameDir,
                path: "save".into(),
                kind: LocationKind::Directory,
                observed_files: vec!["save/slot01.sav".into()],
            }],
            candidates: vec![],
            deleted_existing: vec![],
            registry_keys: vec![r"HKCU\Software\Game".into()],
        };
        assert!(merge_observation(
            &mut profile,
            &obs,
            MergeMode::MainGame,
            100,
            false
        ));
        assert_eq!(profile.locations[0].write_count, 1);

        // Unchanged pause checkpoint returns false and preserves write_count.
        assert!(!merge_observation(
            &mut profile,
            &obs,
            MergeMode::MainGame,
            200,
            true
        ));
        assert_eq!(profile.locations[0].write_count, 1);
        assert_eq!(profile.updated_at, 100);

        // Checkpoint with a brand-new observed file updates observed_files without bumping write_count.
        let obs2 = Observation {
            entries: vec![ObservationEntry {
                anchor: Anchor::GameDir,
                path: "save".into(),
                kind: LocationKind::Directory,
                observed_files: vec!["save/slot01.sav".into(), "save/slot02.sav".into()],
            }],
            candidates: vec![],
            deleted_existing: vec![],
            registry_keys: vec![r"HKCU\Software\Game".into()],
        };
        assert!(merge_observation(
            &mut profile,
            &obs2,
            MergeMode::MainGame,
            300,
            true
        ));
        assert_eq!(profile.locations[0].write_count, 1);
        assert_eq!(
            profile.locations[0].observed_files,
            vec!["save/slot01.sav", "save/slot02.sav"]
        );
    }

    // spec: HOST-SAVE-6
    #[test]
    fn resolve_host_path_rejects_symlink_escapes_outside_anchor_root() {
        let root = unique_dir("symlink-escape");
        let game_dir = root.join("game");
        let outside = root.join("outside");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(outside.join("secret.txt"), b"nope").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, game_dir.join("save")).unwrap();
            assert_eq!(
                resolve_host_path(
                    Anchor::GameDir,
                    "save/secret.txt",
                    &game_dir,
                    &drive_c,
                    None
                ),
                None
            );
            assert_eq!(
                resolve_host_path(Anchor::GameDir, "save", &game_dir, &drive_c, None),
                None
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn static_probe_finds_game_save_dir_and_silkys_profile_and_rejects_traversal() {
        let root = unique_dir("probe");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game_dir.join("SaveData")).unwrap();
        fs::write(game_dir.join("demo_inst.xml"), "<xml/>").unwrap();
        fs::create_dir_all(drive_c.join("users/player/AppData/Roaming/SilkysPlus/demo")).unwrap();

        // Populated bonus/reference CG save folders must never be probed or
        // shadow an empty real `SaveData` folder.
        for ignored in [
            "全CG存档",
            "通关存档",
            "allcg_save",
            "savedata_backup",
            "クリアセーブ",
        ] {
            let dir = game_dir.join(ignored);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("slot01.sav"), b"bonus").unwrap();
        }
        assert!(is_known_save_dir_name("汉化存档"));
        assert!(is_known_save_dir_name("Documents/Studio/Clear/savedata"));
        assert!(!is_known_save_dir_name("全CG存档"));
        assert!(!is_known_save_dir_name("FullCG_SaveData"));

        let probed = static_candidates(&game_dir, "demo.exe", &drive_c, 42);
        assert_eq!(probed.len(), 2);
        assert_eq!(probed[0].anchor, Anchor::GameDir);
        assert_eq!(probed[0].path, "SaveData");
        assert_eq!(probed[1].anchor, Anchor::UserProfile);
        assert_eq!(probed[1].path, "AppData/Roaming/SilkysPlus/demo");

        assert!(sanitize_rel_path("../escape").is_err());
        assert!(sanitize_rel_path("save/../other").is_err());
        assert!(sanitize_rel_path("").is_err());
        assert_eq!(
            sanitize_rel_path(r"save\slot01.dat").unwrap(),
            "save/slot01.dat"
        );

        // Populated localized `savedatacn` beats an empty leftover `savedata`.
        fs::create_dir_all(game_dir.join("savedatacn")).unwrap();
        fs::write(game_dir.join("savedatacn/slot01.sav"), b"cn-save").unwrap();
        let probed_cn = static_candidates(&game_dir, "demo.exe", &drive_c, 43);
        assert_eq!(probed_cn[0].anchor, Anchor::GameDir);
        assert_eq!(probed_cn[0].path, "savedatacn");
        assert!(
            probed_cn.iter().all(|c| !ci_eq(&c.path, "SaveData")),
            "empty leftover SaveData should not shadow populated savedatacn: {probed_cn:?}"
        );

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn corrupt_profile_moves_aside_and_recovers_empty() {
        let data = unique_dir("corrupt");
        let path = profile_path(&data, "broken").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{not valid json").unwrap();

        let loaded = load_profile(&data, "broken");
        assert!(loaded.locations.is_empty());
        assert!(!path.exists());

        let _ = fs::remove_dir_all(data);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn deleted_existing_prunes_auto_file_and_observed_slot_but_keeps_manual_and_dir() {
        let mut profile = SaveProfile::default();
        profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "slot01.sav".into(),
            kind: LocationKind::File,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["slot01.sav".into()],
            last_seen_at: 10,
            write_count: 1,
            shared_split: false,
        });
        profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "manual.sav".into(),
            kind: LocationKind::File,
            source: TrackSource::Manual,
            enabled: true,
            observed_files: vec!["manual.sav".into()],
            last_seen_at: 10,
            write_count: 1,
            shared_split: false,
        });
        profile.locations.push(TrackedLocation {
            anchor: Anchor::GameDir,
            path: "save".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["save/a.sav".into(), "save/b.sav".into()],
            last_seen_at: 10,
            write_count: 1,
            shared_split: false,
        });

        let obs = Observation {
            deleted_existing: vec![
                DeletedPath {
                    anchor: Anchor::GameDir,
                    path: "slot01.sav".into(),
                },
                DeletedPath {
                    anchor: Anchor::GameDir,
                    path: "manual.sav".into(),
                },
                DeletedPath {
                    anchor: Anchor::GameDir,
                    path: "save/a.sav".into(),
                },
            ],
            ..Default::default()
        };
        assert!(merge_observation(
            &mut profile,
            &obs,
            MergeMode::MainGame,
            20,
            false
        ));
        assert!(profile.locations.iter().all(|l| l.path != "slot01.sav"));
        assert!(profile.locations.iter().any(|l| l.path == "manual.sav"));
        let dir = profile.locations.iter().find(|l| l.path == "save").unwrap();
        assert_eq!(dir.observed_files, vec!["save/b.sav"]);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn reconcile_clears_shared_conflict_and_split_after_peer_removed() {
        let root = unique_dir("reconcile-removed");
        let data = root.join("data");
        let g1_dir = root.join("g1");
        let g2_dir = root.join("g2");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&g1_dir).unwrap();
        fs::create_dir_all(&g2_dir).unwrap();

        let g1 = game("g1", g1_dir, Some("v1"));
        let g2 = game("g2", g2_dir, Some("v2"));

        let mut p1 = SaveProfile::default();
        p1.locations.push(TrackedLocation {
            anchor: Anchor::UserProfile,
            path: "AppData/Roaming/Shared".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["AppData/Roaming/Shared/g1.sav".into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });
        p1.registry_keys.push(TrackedRegistryKey {
            path: r"HKCU\Software\Brand".into(),
            source: TrackSource::Auto,
            enabled: true,
            last_seen_at: 1,
            shared_conflict: false,
        });
        let mut p2 = SaveProfile::default();
        p2.locations.push(TrackedLocation {
            anchor: Anchor::UserProfile,
            path: "AppData/Roaming/Shared".into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec!["AppData/Roaming/Shared/g2.sav".into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });
        p2.registry_keys.push(TrackedRegistryKey {
            path: r"HKCU\Software\Brand\Game2".into(),
            source: TrackSource::Auto,
            enabled: true,
            last_seen_at: 1,
            shared_conflict: false,
        });
        save_profile(&data, "g1", &p1).unwrap();
        save_profile(&data, "g2", &p2).unwrap();

        arbitrate_cross_game(&data, "g1", &[g1.clone(), g2]);
        let after_conflict = load_profile(&data, "g1");
        assert!(after_conflict.registry_keys[0].shared_conflict);
        assert!(after_conflict.locations[0].shared_split);

        // Removing g2 and reconciling clears both stale flags on g1!
        reconcile_all_shared_conflicts(&data, std::slice::from_ref(&g1));
        let after_remove = load_profile(&data, "g1");
        assert!(!after_remove.registry_keys[0].shared_conflict);
        assert!(!after_remove.locations[0].shared_split);

        let _ = fs::remove_dir_all(root);
    }

    // spec: HOST-SAVE-6
    #[test]
    fn newer_schema_version_profile_is_not_quarantined_as_corrupt() {
        let data = unique_dir("future-version");
        let path = profile_path(&data, "future").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Valid JSON with version > PROFILE_VERSION and an unknown required field/variant.
        fs::write(
            &path,
            br#"{"version": 99, "locations": [{"anchor": "futureAnchor", "path": "x"}]}"#,
        )
        .unwrap();

        let loaded = load_profile(&data, "future");
        assert!(loaded.locations.is_empty());
        // File MUST remain intact on disk (NOT moved aside to .bad-*)!
        assert!(path.is_file());

        let _ = fs::remove_dir_all(data);
    }

    // spec: HOST-SAVE-6
    #[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
    #[test]
    fn consolidate_profile_locations_heals_legacy_loose_files_and_respects_guards() {
        let root = unique_dir("consolidate-profile");
        let game_dir = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game_dir.join("savedatacn/slot02")).unwrap();
        fs::create_dir_all(game_dir.join("TitleOne")).unwrap();
        fs::create_dir_all(game_dir.join("DisabledDir")).unwrap();
        fs::create_dir_all(game_dir.join("ManualDir")).unwrap();
        fs::create_dir_all(game_dir.join("SharedDir")).unwrap();
        let brand_game = drive_c.join("users/player/AppData/Roaming/StudioX/GameA");
        fs::create_dir_all(&brand_game).unwrap();
        let doc_savedata_game = drive_c.join("users/player/Documents/SaveData/GameA");
        fs::create_dir_all(&doc_savedata_game).unwrap();
        let nested_savedata_slot =
            drive_c.join("users/player/Documents/Vendor/GameB/savedata/slot01");
        fs::create_dir_all(&nested_savedata_slot).unwrap();

        fs::write(game_dir.join("global.sav"), b"g").unwrap();
        fs::write(game_dir.join("savedatacn/.DS_Store"), b"ds").unwrap();
        fs::write(game_dir.join("savedatacn/sys.dat"), b"1").unwrap();
        fs::write(game_dir.join("savedatacn/slot01.dat"), b"2").unwrap();
        fs::write(game_dir.join("savedatacn/slot02/old.dat"), b"3").unwrap();

        fs::write(game_dir.join("TitleOne/save01.sav"), b"s1").unwrap();
        fs::write(game_dir.join("TitleOne/save02.sav"), b"s2").unwrap();
        fs::write(game_dir.join("TitleOne/thumb01.bmp"), b"b1").unwrap();
        fs::write(game_dir.join("TitleOne/thumb02.bmp"), b"b2").unwrap();

        fs::write(game_dir.join("DisabledDir/a.sav"), b"a").unwrap();
        fs::write(game_dir.join("DisabledDir/b.sav"), b"b").unwrap();
        fs::write(game_dir.join("ManualDir/a.sav"), b"a").unwrap();
        fs::write(game_dir.join("ManualDir/b.sav"), b"b").unwrap();
        fs::write(game_dir.join("SharedDir/a.sav"), b"a").unwrap();
        fs::write(game_dir.join("SharedDir/b.sav"), b"b").unwrap();
        fs::write(brand_game.join("slot01.sav"), b"s").unwrap();
        fs::write(doc_savedata_game.join("slot01.sav"), b"d").unwrap();
        fs::write(nested_savedata_slot.join("a.sav"), b"n").unwrap();

        let mk_file = |anchor, path: &str, source, enabled, shared_split| TrackedLocation {
            anchor,
            path: path.into(),
            kind: LocationKind::File,
            source,
            enabled,
            observed_files: vec![path.into()],
            last_seen_at: 10,
            write_count: 2,
            shared_split,
        };

        let mut profile = SaveProfile {
            locations: vec![
                mk_file(
                    Anchor::GameDir,
                    "global.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "savedatacn/sys.dat",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "savedatacn/slot01.dat",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "TitleOne/save01.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "TitleOne/thumb01.bmp",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "DisabledDir/a.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "DisabledDir/b.sav",
                    TrackSource::Auto,
                    false,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "ManualDir/a.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "ManualDir/b.sav",
                    TrackSource::Manual,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::GameDir,
                    "SharedDir/a.sav",
                    TrackSource::Auto,
                    true,
                    true,
                ),
                mk_file(
                    Anchor::GameDir,
                    "SharedDir/b.sav",
                    TrackSource::Auto,
                    true,
                    true,
                ),
                mk_file(
                    Anchor::UserProfile,
                    "AppData/Roaming/StudioX/GameA/slot01.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::UserProfile,
                    "Documents/SaveData/GameA/slot01.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
                mk_file(
                    Anchor::UserProfile,
                    "Documents/Vendor/GameB/savedata/slot01/a.sav",
                    TrackSource::Auto,
                    true,
                    false,
                ),
            ],
            ..SaveProfile::default()
        };

        assert!(consolidate_profile_locations(
            &mut profile,
            &game_dir,
            &drive_c,
            None,
            99,
        ));

        let summary: Vec<(Anchor, &str, LocationKind)> = profile
            .locations
            .iter()
            .map(|l| (l.anchor, l.path.as_str(), l.kind))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Anchor::GameDir, "DisabledDir/a.sav", LocationKind::File),
                (Anchor::GameDir, "DisabledDir/b.sav", LocationKind::File),
                (Anchor::GameDir, "global.sav", LocationKind::File),
                (Anchor::GameDir, "ManualDir/a.sav", LocationKind::File),
                (Anchor::GameDir, "ManualDir/b.sav", LocationKind::File),
                (Anchor::GameDir, "savedatacn", LocationKind::Directory),
                (Anchor::GameDir, "SharedDir/a.sav", LocationKind::File),
                (Anchor::GameDir, "SharedDir/b.sav", LocationKind::File),
                (Anchor::GameDir, "TitleOne", LocationKind::Directory),
                // Must promote `StudioX/GameA`, NEVER `StudioX`!
                (
                    Anchor::UserProfile,
                    "AppData/Roaming/StudioX/GameA",
                    LocationKind::Directory,
                ),
                // Must promote `Documents/SaveData/GameA`, NEVER `Documents/SaveData`!
                (
                    Anchor::UserProfile,
                    "Documents/SaveData/GameA",
                    LocationKind::Directory,
                ),
                // Deeper `savedata` rolls up `slot01`, stopping before `GameB`/`Vendor`.
                (
                    Anchor::UserProfile,
                    "Documents/Vendor/GameB/savedata",
                    LocationKind::Directory,
                ),
            ]
        );
        let save_cn = profile
            .locations
            .iter()
            .find(|l| l.path == "savedatacn")
            .unwrap();
        assert_eq!(
            save_cn.observed_files,
            vec!["savedatacn/slot01.dat", "savedatacn/sys.dat"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn android_save_reveal_classifies_drive_c_imports_and_external_only() {
        let root = unique_dir("android-reveal");
        let drive_c = root.join("wine/drive_c");
        let imports = root.join("imports");
        let c_save_dir = drive_c.join("users/player/AppData/Roaming/Maker/Title");
        let c_root_file = drive_c.join("root.sav");
        let import_save_dir = imports.join("copy1/Title/savedata");
        let private_dir = root.join("saves/internal");
        fs::create_dir_all(&c_save_dir).unwrap();
        fs::write(c_save_dir.join("slot1.sav"), b"save").unwrap();
        fs::write(&c_root_file, b"root").unwrap();
        fs::create_dir_all(&import_save_dir).unwrap();
        fs::create_dir_all(&private_dir).unwrap();

        let dir_target = reveal_target_dir(&c_save_dir).unwrap();
        assert_eq!(
            classify_android_reveal(&dir_target, &drive_c, &imports),
            Some(AndroidRevealTarget::DriveC(PathBuf::from(
                "users/player/AppData/Roaming/Maker/Title"
            )))
        );

        let file_parent = reveal_target_dir(&c_save_dir.join("slot1.sav")).unwrap();
        assert_eq!(file_parent, dir_target);

        let root_parent = reveal_target_dir(&c_root_file).unwrap();
        assert_eq!(
            classify_android_reveal(&root_parent, &drive_c, &imports),
            Some(AndroidRevealTarget::DriveC(PathBuf::new()))
        );

        let import_target = reveal_target_dir(&import_save_dir).unwrap();
        assert_eq!(
            classify_android_reveal(&import_target, &drive_c, &imports),
            Some(AndroidRevealTarget::Import(PathBuf::from(
                "copy1/Title/savedata"
            )))
        );

        let external = Path::new("/storage/emulated/0/Games/Title/savedata");
        assert_eq!(
            classify_android_reveal(external, &drive_c, &imports),
            Some(AndroidRevealTarget::External(external.to_path_buf()))
        );

        let private_target = reveal_target_dir(&private_dir).unwrap();
        assert_eq!(
            classify_android_reveal(&private_target, &drive_c, &imports),
            None
        );

        assert_eq!(reveal_target_dir(&c_save_dir.join("missing")), None);

        #[cfg(unix)]
        {
            let link = drive_c.join("link_out");
            std::os::unix::fs::symlink(&private_dir, &link).unwrap();
            assert_eq!(reveal_target_dir(&link), None);
        }

        let _ = fs::remove_dir_all(root);
    }
}
