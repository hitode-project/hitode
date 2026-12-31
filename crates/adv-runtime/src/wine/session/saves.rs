//! Settlement of raw NT write journals into portable, logical save locations
//! (WINE-SES-16).
//!
//! Each observed host path is canonicalized, NFC-normalized, mapped to a
//! portable [`SaveAnchor`] in strict priority order, filtered against OS and
//! temporary noise, and inspected before promoting a directory to a whole-tree
//! rule so game assets in mixed folders are never swallowed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use adv_nt::journal::{JournalEvent, MappedCandidate, WriteJournal, fast_digest_path};
use adv_nt::registry::Client as RegistryClient;

use super::registry::SKIPPED_SOFTWARE_SUBKEYS;
use super::{Config, Host, Shared, Time};

/// Single-file size ceiling for automatic inclusion (32 MiB).
const MAX_AUTO_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum size of any single unwritten file inside an auto-promoted directory (16 MiB).
const MAX_UNWRITTEN_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum total size of an auto-promoted directory (128 MiB).
const MAX_AUTO_DIR_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum entries inspected before truncating directory safety inspection.
const MAX_DIR_INSPECT_ENTRIES: usize = 2048;

/// Portable logical root for a tracked save location.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaveAnchor {
    GameDir,
    UserProfile,
    ProgramData,
    ProgramFiles,
    DriveCRoot,
}

/// Whether a tracked entry covers a whole directory tree or a single file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaveEntryKind {
    Directory,
    File,
}

/// A portable `(anchor, relative_path)` coordinate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AnchorPath {
    pub anchor: SaveAnchor,
    /// Forward-slash separated, NFC-normalized relative path with no leading
    /// or trailing slash and no `.` / `..` components.
    pub path: String,
}

/// One settled save entry discovered during a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedEntry {
    pub anchor: SaveAnchor,
    pub path: String,
    pub kind: SaveEntryKind,
    /// Relative paths (relative to `anchor`) of concrete files written under
    /// this entry during the session, retained so higher layers can split
    /// shared directories across games without guessing.
    pub observed_files: Vec<String>,
}

/// Why an observed path was held back as a user-confirmable candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateReason {
    LargeFile,
    LargeDirectory,
    NonSaveDirectory,
    OverflowedDirectory,
}

/// A lower-confidence path the player may opt into tracking manually.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedCandidate {
    pub anchor: SaveAnchor,
    pub path: String,
    pub kind: SaveEntryKind,
    pub reason: CandidateReason,
}

/// Complete portable summary of save-relevant writes observed in one session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveObservation {
    pub entries: Vec<ObservedEntry>,
    pub candidates: Vec<ObservedCandidate>,
    pub deleted_existing: Vec<AnchorPath>,
    pub registry_keys: Vec<String>,
}

impl SaveObservation {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
            && self.candidates.is_empty()
            && self.deleted_existing.is_empty()
            && self.registry_keys.is_empty()
    }
}

/// Host directory roots captured when a session begins so settlement can map
/// every written host path back to its portable [`SaveAnchor`].
#[derive(Clone, Debug)]
pub struct SaveTrackingContext {
    pub game_dir: Option<PathBuf>,
    pub drive_c: PathBuf,
    pub install_dir: Option<PathBuf>,
    /// Pairs of `(replacement_host_path, original_host_path)` from `Mounts::replace`.
    pub replacements: Vec<(PathBuf, PathBuf)>,
}

impl SaveTrackingContext {
    pub fn new(
        game_dir: Option<PathBuf>,
        drive_c: PathBuf,
        install_dir: Option<PathBuf>,
        replacements: Vec<(PathBuf, PathBuf)>,
    ) -> Self {
        Self {
            game_dir: game_dir.map(canon_or_keep),
            drive_c: canon_or_keep(drive_c),
            install_dir: install_dir.map(canon_or_keep),
            replacements: replacements
                .into_iter()
                .map(|(rep, orig)| (canon_or_keep(rep), canon_or_keep(orig)))
                .collect(),
        }
    }

    fn unreplace<'a>(&'a self, host: &'a Path) -> &'a Path {
        self.replacements
            .iter()
            .find(|(rep, _)| rep == host)
            .map_or(host, |(_, orig)| orig.as_path())
    }
}

/// Detached session journal and roots ready for post-teardown settlement.
pub struct PendingSaves {
    pub(super) journal: WriteJournal,
    pub(super) context: SaveTrackingContext,
}

impl PendingSaves {
    /// Offline settlement fallback without querying the live Wine server.
    pub fn settle_offline(&self) -> SaveObservation {
        settle_snapshot(&self.journal, &self.context)
    }
}

/// Settles a journal after a session ends, verifying live registry keys
/// against the host's Wine server.
pub(super) fn settle_on_host(
    host: &mut Host,
    config: &Config<'_>,
    pending: &PendingSaves,
) -> Result<SaveObservation, String> {
    let mut observation = settle_files_and_raw_registry(&pending.journal, &pending.context, None);
    if !pending.journal.registry_keys.is_empty() {
        let verified = host.serve(config, |socket, shared, time| {
            verify_registry_keys(socket, shared, time, &pending.journal.registry_keys)
        })?;
        observation.registry_keys = verified;
    }
    Ok(observation)
}

/// Settles a non-destructive snapshot while a session is still running
/// (skips live server registry verification; normalizes registry names purely).
pub fn settle_snapshot(journal: &WriteJournal, context: &SaveTrackingContext) -> SaveObservation {
    settle_files_and_raw_registry(journal, context, None)
}

/// Pure settlement entry point used directly by unit tests and `settle_on_host`.
pub fn settle_files_and_raw_registry(
    journal: &WriteJournal,
    context: &SaveTrackingContext,
    user_sid_key: Option<&str>,
) -> SaveObservation {
    let replayed = replay_events(journal, context);
    let mut observation = SaveObservation::default();

    // Stage 2 + 3 + 4: normalize surviving written files, map to anchors, filter noise.
    // Track `active_files[anchor]` as `(rel_path, host_path)`.
    let mut active_by_anchor: BTreeMap<SaveAnchor, BTreeMap<String, PathBuf>> = BTreeMap::new();
    let mut candidate_set: BTreeMap<(SaveAnchor, String, SaveEntryKind), CandidateReason> =
        BTreeMap::new();

    for host in replayed.surviving_files {
        let Ok(link) = fs::symlink_metadata(&host) else {
            continue;
        };
        if link.file_type().is_symlink() || !link.is_file() {
            continue;
        }
        let canon = canon_or_keep(host);
        let canon = context.unreplace(&canon).to_path_buf();
        let Some(anchor_path) = map_to_anchor(&canon, context) else {
            continue;
        };
        match classify_file(&anchor_path, link.len()) {
            FileDisposition::Drop => {}
            FileDisposition::LowConfidence(reason) => {
                if reason == CandidateReason::NonSaveDirectory
                    && let Some(dir) = non_save_ancestor(&anchor_path.path)
                {
                    candidate_set.insert(
                        (anchor_path.anchor, dir, SaveEntryKind::Directory),
                        CandidateReason::NonSaveDirectory,
                    );
                } else {
                    candidate_set.insert(
                        (anchor_path.anchor, anchor_path.path, SaveEntryKind::File),
                        reason,
                    );
                }
            }
            FileDisposition::Active => {
                // SQLite WAL/SHM companion inclusion: if `-wal` or `-shm` is written next
                // to a base DB file, include the base file as well when it also passes
                // active file classification.
                if let Some(base_rel) = sqlite_companion_rel(&anchor_path.path)
                    && let Some(parent) = canon.parent()
                    && let Some(base_name) = base_rel.rsplit('/').next()
                    && let Some(base_host) = find_ci_child(parent, base_name)
                    && let Ok(base_meta) = fs::symlink_metadata(&base_host)
                    && !base_meta.file_type().is_symlink()
                    && base_meta.is_file()
                {
                    let base_anchor = AnchorPath {
                        anchor: anchor_path.anchor,
                        path: base_rel.clone(),
                    };
                    if matches!(
                        classify_file(&base_anchor, base_meta.len()),
                        FileDisposition::Active
                    ) {
                        active_by_anchor
                            .entry(anchor_path.anchor)
                            .or_default()
                            .entry(base_rel)
                            .or_insert(base_host);
                    }
                }
                active_by_anchor
                    .entry(anchor_path.anchor)
                    .or_default()
                    .insert(anchor_path.path, canon);
            }
        }
    }

    // Deleted pre-existing files (e.g. player deleted a save slot).
    let mut deleted_set = BTreeSet::new();
    for deleted in replayed.deleted_existing {
        let resolved = resolve_event_path(&deleted, context);
        if let Some(anchor_path) = map_to_anchor(&resolved, context)
            && !matches!(classify_file(&anchor_path, 0), FileDisposition::Drop)
        {
            deleted_set.insert(anchor_path);
        }
    }
    observation.deleted_existing = deleted_set.into_iter().collect();

    // Overflowed directories become explicit candidates rather than blind whole-tree roots.
    for dir in &journal.overflowed_dirs {
        let resolved = resolve_event_path(dir, context);
        if let Some(anchor_path) = map_to_anchor(&resolved, context)
            && !anchor_path.path.is_empty()
            && !is_system_or_temp_dir(anchor_path.anchor, &anchor_path.path)
        {
            candidate_set.insert(
                (
                    anchor_path.anchor,
                    anchor_path.path,
                    SaveEntryKind::Directory,
                ),
                CandidateReason::OverflowedDirectory,
            );
        }
    }

    // Map surviving directories created during this session to their anchor-relative paths.
    let mut created_dirs_by_anchor: BTreeMap<SaveAnchor, HashSet<String>> = BTreeMap::new();
    for dir in replayed.created_dirs {
        let canon = canon_or_keep(dir);
        let canon = context.unreplace(&canon).to_path_buf();
        if let Some(anchor_path) = map_to_anchor(&canon, context)
            && !anchor_path.path.is_empty()
            && !is_system_or_temp_dir(anchor_path.anchor, &anchor_path.path)
        {
            created_dirs_by_anchor
                .entry(anchor_path.anchor)
                .or_default()
                .insert(anchor_path.path.to_ascii_lowercase());
        }
    }

    // Stage 5: Directory safety inspection and promotion per anchor.
    let empty_created = HashSet::new();
    for (anchor, files) in active_by_anchor {
        let created_dirs = created_dirs_by_anchor
            .get(&anchor)
            .unwrap_or(&empty_created);
        rollup_anchor(
            anchor,
            &files,
            created_dirs,
            &mut observation.entries,
            &mut candidate_set,
        );
    }

    // Sort entries deterministically.
    observation
        .entries
        .sort_by(|a, b| (a.anchor, &a.path, a.kind).cmp(&(b.anchor, &b.path, b.kind)));
    observation.candidates = candidate_set
        .into_iter()
        .map(|((anchor, path, kind), reason)| ObservedCandidate {
            anchor,
            path,
            kind,
            reason,
        })
        .collect();

    // Stage 6 (offline normalization): normalize and collapse registry keys.
    observation.registry_keys = normalize_registry_keys(&journal.registry_keys, user_sid_key);
    observation
}

struct Replayed {
    surviving_files: Vec<PathBuf>,
    deleted_existing: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

struct FileState {
    host: PathBuf,
    created: bool,
    written: bool,
    had_delete_intent: bool,
}

struct TrackedMapped<'a> {
    key: String,
    current_path: PathBuf,
    candidate: &'a MappedCandidate,
}

fn resolve_event_path(path: &Path, context: &SaveTrackingContext) -> PathBuf {
    let canon = canon_missing(path);
    context.unreplace(&canon).to_path_buf()
}

fn resolve_event_path_cached(
    path: &Path,
    context: &SaveTrackingContext,
    cache: &mut HashMap<PathBuf, PathBuf>,
) -> PathBuf {
    if let Some(hit) = cache.get(path) {
        return hit.clone();
    }
    let resolved = resolve_event_path(path, context);
    cache.insert(path.to_path_buf(), resolved.clone());
    resolved
}

fn fold_path_key(path: &Path) -> String {
    normalize_nfc(&path.to_string_lossy())
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn rebase_child(child: &Path, from_dir: &Path, to_dir: &Path) -> Option<PathBuf> {
    let from_len = from_dir.components().count();
    let child_comps: Vec<_> = child.components().collect();
    if child_comps.len() <= from_len {
        return None;
    }
    let mut out = to_dir.to_path_buf();
    for comp in &child_comps[from_len..] {
        out.push(comp.as_os_str());
    }
    Some(out)
}

fn replay_events(journal: &WriteJournal, context: &SaveTrackingContext) -> Replayed {
    let mut state: HashMap<String, FileState> = HashMap::new();
    let mut deleted_existing: HashMap<String, PathBuf> = HashMap::new();
    let mut created_dirs: HashMap<String, PathBuf> = HashMap::new();
    let mut path_cache: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut tracked_mapped: Vec<TrackedMapped<'_>> = journal
        .mapped_candidates
        .iter()
        .map(|candidate| {
            let resolved = resolve_event_path_cached(&candidate.path, context, &mut path_cache);
            TrackedMapped {
                key: fold_path_key(&resolved),
                current_path: resolved,
                candidate,
            }
        })
        .collect();

    // Replay file events in strict chronological order so backup rotations
    // (`rename(a -> a.bak)`, write new `a`, delete `a.bak`), temp->target atomic
    // commits, and directory renames resolve without losing state.
    for event in &journal.events {
        match event {
            JournalEvent::DirCreated { path } => {
                let eff = resolve_event_path_cached(path, context, &mut path_cache);
                let key = fold_path_key(&eff);
                created_dirs.insert(key, eff);
            }
            JournalEvent::CreatedOrOverwritten { path, created } => {
                let eff = resolve_event_path_cached(path, context, &mut path_cache);
                let key = fold_path_key(&eff);
                let was_deleted_existing = deleted_existing.remove(&key).is_some();
                if let Some(entry) = state.get_mut(&key) {
                    entry.host = eff;
                    entry.written = true;
                    if was_deleted_existing {
                        entry.created = false;
                        entry.had_delete_intent = true;
                    }
                } else {
                    state.insert(
                        key,
                        FileState {
                            host: eff,
                            created: *created && !was_deleted_existing,
                            written: true,
                            had_delete_intent: was_deleted_existing,
                        },
                    );
                }
            }
            JournalEvent::Written { path } => {
                let eff = resolve_event_path_cached(path, context, &mut path_cache);
                let key = fold_path_key(&eff);
                let was_deleted_existing = deleted_existing.remove(&key).is_some();
                let entry = state.entry(key).or_insert_with(|| FileState {
                    host: eff.clone(),
                    created: false,
                    written: false,
                    had_delete_intent: false,
                });
                entry.host = eff;
                entry.written = true;
                if was_deleted_existing {
                    entry.created = false;
                    entry.had_delete_intent = true;
                }
            }
            JournalEvent::Renamed { from, to } => {
                let eff_to = resolve_event_path_cached(to, context, &mut path_cache);
                let to_key = fold_path_key(&eff_to);
                let to_was_deleted_existing = deleted_existing.remove(&to_key).is_some();
                if let Some(from_raw) = from {
                    let eff_from = resolve_event_path_cached(from_raw, context, &mut path_cache);
                    let from_key = fold_path_key(&eff_from);
                    if from_key == to_key {
                        if let Some(entry) = state.get_mut(&to_key) {
                            entry.host = eff_to.clone();
                        }
                        if let Some(dir) = created_dirs.get_mut(&to_key) {
                            *dir = eff_to;
                        }
                        continue;
                    }
                    let from_prefix = format!("{from_key}/");
                    let to_prefix = format!("{to_key}/");
                    // Clear any stale created-dir provenance at the destination before
                    // moving `from_key`'s provenance over so renaming a pre-existing dir
                    // onto a previously created path never falsely inherits `DirCreated`.
                    created_dirs.retain(|k, _| k != &to_key && !k.starts_with(&to_prefix));
                    if created_dirs.remove(&from_key).is_some() {
                        created_dirs.insert(to_key.clone(), eff_to.clone());
                    }
                    let moved_created_dirs: Vec<PathBuf> = created_dirs
                        .keys()
                        .filter(|k| k.starts_with(&from_prefix))
                        .cloned()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .filter_map(|k| created_dirs.remove(&k))
                        .collect();
                    for old_dir in moved_created_dirs {
                        if let Some(new_dir) = rebase_child(&old_dir, &eff_from, &eff_to) {
                            let new_key = fold_path_key(&new_dir);
                            created_dirs.insert(new_key, new_dir);
                        }
                    }
                    let moved_children: Vec<(String, FileState)> = state
                        .keys()
                        .filter(|k| k.starts_with(&from_prefix))
                        .cloned()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .filter_map(|k| state.remove(&k).map(|v| (k, v)))
                        .collect();
                    let moved_self = state.remove(&from_key);

                    if let Some(from_state) = moved_self {
                        if let Some(target) = state.get_mut(&to_key) {
                            target.host = eff_to.clone();
                            target.written |= from_state.written;
                            target.had_delete_intent |= from_state.had_delete_intent;
                            if to_was_deleted_existing {
                                target.created = false;
                            }
                        } else {
                            state.insert(
                                to_key.clone(),
                                FileState {
                                    host: eff_to.clone(),
                                    created: from_state.created && !to_was_deleted_existing,
                                    written: from_state.written,
                                    had_delete_intent: from_state.had_delete_intent,
                                },
                            );
                        }
                    } else if moved_children.is_empty() {
                        // A pre-existing untouched file was renamed (e.g. `slot.sav` ->
                        // `slot.sav.bak` during backup rotation, or slot rename): treat
                        // `to` as created-by-rename unless it replaced a previously deleted
                        // pre-existing file at `to`.
                        if let Some(target) = state.get_mut(&to_key) {
                            target.host = eff_to.clone();
                            target.written = true;
                            if to_was_deleted_existing {
                                target.created = false;
                            }
                        } else {
                            state.insert(
                                to_key.clone(),
                                FileState {
                                    host: eff_to.clone(),
                                    created: !to_was_deleted_existing,
                                    written: true,
                                    had_delete_intent: false,
                                },
                            );
                        }
                    }

                    for (_old_key, child_state) in moved_children {
                        if let Some(new_host) = rebase_child(&child_state.host, &eff_from, &eff_to)
                        {
                            let new_key = fold_path_key(&new_host);
                            let child_deleted_existing =
                                deleted_existing.remove(&new_key).is_some();
                            if let Some(target) = state.get_mut(&new_key) {
                                target.host = new_host;
                                target.written |= child_state.written;
                                target.had_delete_intent |= child_state.had_delete_intent;
                                if child_deleted_existing {
                                    target.created = false;
                                }
                            } else {
                                state.insert(
                                    new_key,
                                    FileState {
                                        host: new_host,
                                        created: child_state.created && !child_deleted_existing,
                                        written: child_state.written,
                                        had_delete_intent: child_state.had_delete_intent,
                                    },
                                );
                            }
                        }
                    }

                    // Keep RW-mapped candidates aligned with file and directory renames.
                    for tm in &mut tracked_mapped {
                        if tm.key == from_key {
                            tm.current_path = eff_to.clone();
                            tm.key = to_key.clone();
                        } else if tm.key.starts_with(&from_prefix)
                            && let Some(new_host) =
                                rebase_child(&tm.current_path, &eff_from, &eff_to)
                        {
                            tm.key = fold_path_key(&new_host);
                            tm.current_path = new_host;
                        }
                    }
                } else {
                    let entry = state.entry(to_key).or_insert_with(|| FileState {
                        host: eff_to.clone(),
                        created: false,
                        written: false,
                        had_delete_intent: false,
                    });
                    entry.host = eff_to;
                    entry.written = true;
                    if to_was_deleted_existing {
                        entry.created = false;
                    }
                }
            }
            JournalEvent::Deleted { path } => {
                let eff = resolve_event_path_cached(path, context, &mut path_cache);
                let key = fold_path_key(&eff);
                let was_created_dir = created_dirs.remove(&key).is_some();
                let dir_prefix = format!("{key}/");
                created_dirs.retain(|k, _| !k.starts_with(&dir_prefix));
                match state.remove(&key) {
                    Some(removed) if removed.created => {}
                    _ if was_created_dir => {}
                    _ => {
                        deleted_existing.insert(key, eff);
                    }
                }
            }
        }
    }

    // Verify RW-mapped file sections actually modified their backing files.
    for tm in tracked_mapped {
        if tm.candidate.mapped_rw && mapped_candidate_modified(tm.candidate, &tm.current_path) {
            let key = fold_path_key(&tm.current_path);
            deleted_existing.remove(&key);
            let entry = state.entry(key).or_insert_with(|| FileState {
                host: tm.current_path.clone(),
                created: false,
                written: false,
                had_delete_intent: false,
            });
            entry.host = tm.current_path;
            entry.written = true;
        }
    }

    let mut surviving_files = Vec::new();
    let mut deleted_paths: Vec<PathBuf> = deleted_existing
        .into_values()
        .filter(|path| fs::symlink_metadata(path).is_err())
        .collect();
    for entry in state.into_values() {
        if fs::symlink_metadata(&entry.host).is_ok() {
            if entry.written {
                surviving_files.push(entry.host);
            }
        } else if !entry.created && entry.had_delete_intent {
            // Pre-existing file opened with FILE_DELETE_ON_CLOSE, written, and
            // deleted on close: keep its deletion evidence for settlement.
            deleted_paths.push(entry.host);
        }
    }
    let deleted_existing = deleted_paths;
    let created_dirs = created_dirs
        .into_values()
        .filter(|path| {
            fs::symlink_metadata(path)
                .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        })
        .collect();

    Replayed {
        surviving_files,
        deleted_existing,
        created_dirs,
    }
}

fn mapped_candidate_modified(candidate: &MappedCandidate, current_path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(current_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    if (meta.dev(), meta.ino()) != (candidate.dev, candidate.ino) {
        return true;
    }
    if meta.len() != candidate.baseline_size {
        return true;
    }
    #[allow(clippy::unnecessary_cast)]
    let mtime = (meta.mtime() as i64, meta.mtime_nsec() as i64);
    if mtime != candidate.baseline_mtime {
        return true;
    }
    if let Some(baseline_digest) = candidate.baseline_digest {
        return fast_digest_path(current_path).is_some_and(|current| current != baseline_digest);
    }
    false
}

/// Maps a canonical host path to its highest-priority portable [`AnchorPath`].
pub fn map_to_anchor(canon_host: &Path, context: &SaveTrackingContext) -> Option<AnchorPath> {
    // 1. GameDir takes top priority even when the game lives under install_dir or drive_c.
    if let Some(game_dir) = &context.game_dir
        && let Ok(rel) = canon_host.strip_prefix(game_dir)
    {
        return Some(AnchorPath {
            anchor: SaveAnchor::GameDir,
            path: normalize_rel_path(rel)?,
        });
    }

    // 2. UserProfile / ProgramData / ProgramFiles / DriveCRoot under drive_c.
    if let Ok(rel_c) = canon_host.strip_prefix(&context.drive_c) {
        let parts = path_components_nfc(rel_c)?;
        if parts.is_empty() {
            return None;
        }
        let first = parts[0].as_str();
        if first.eq_ignore_ascii_case("users") {
            return normalize_user_profile(&parts[1..]);
        }
        if first.eq_ignore_ascii_case("programdata") {
            let tail = parts[1..].join("/");
            return Some(AnchorPath {
                anchor: SaveAnchor::ProgramData,
                path: tail,
            });
        }
        if first.eq_ignore_ascii_case("program files")
            || first.eq_ignore_ascii_case("program files (x86)")
        {
            let tail = parts[1..].join("/");
            return Some(AnchorPath {
                anchor: SaveAnchor::ProgramFiles,
                path: tail,
            });
        }
        if first.eq_ignore_ascii_case("windows") {
            return None;
        }
        return Some(AnchorPath {
            anchor: SaveAnchor::DriveCRoot,
            path: parts.join("/"),
        });
    }

    // 3. Custom install_dir (redirected C:\Program Files).
    if let Some(install_dir) = &context.install_dir
        && let Ok(rel) = canon_host.strip_prefix(install_dir)
    {
        return Some(AnchorPath {
            anchor: SaveAnchor::ProgramFiles,
            path: normalize_rel_path(rel)?,
        });
    }

    None
}

fn normalize_user_profile(after_users: &[String]) -> Option<AnchorPath> {
    // Expect `<username>/<rest...>`
    if after_users.len() < 2 {
        return None;
    }
    let user = after_users[0].as_str();
    let rest = &after_users[1..];
    // Keep Public under a distinct `Public/...` prefix rather than collapsing it
    // into the personal user profile.
    if user.eq_ignore_ascii_case("public") {
        let mut normalized = vec!["Public".to_owned()];
        normalized.extend(normalize_known_folder(rest));
        return Some(AnchorPath {
            anchor: SaveAnchor::UserProfile,
            path: normalized.join("/"),
        });
    }
    let normalized = normalize_known_folder(rest);
    Some(AnchorPath {
        anchor: SaveAnchor::UserProfile,
        path: normalized.join("/"),
    })
}

fn normalize_known_folder(rest: &[String]) -> Vec<String> {
    if rest.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = rest.to_vec();
    if out[0].eq_ignore_ascii_case("appdata") {
        out[0] = "AppData".to_owned();
        if out.len() >= 2 {
            if out[1].eq_ignore_ascii_case("roaming") {
                out[1] = "Roaming".to_owned();
            } else if out[1].eq_ignore_ascii_case("local") {
                out[1] = "Local".to_owned();
            } else if out[1].eq_ignore_ascii_case("locallow") {
                out[1] = "LocalLow".to_owned();
            }
        }
    } else if out[0].eq_ignore_ascii_case("application data") {
        out[0] = "AppData".to_owned();
        out.insert(1, "Roaming".to_owned());
    } else if out[0].eq_ignore_ascii_case("local settings") {
        if out
            .get(1)
            .is_some_and(|second| second.eq_ignore_ascii_case("application data"))
        {
            out[0] = "AppData".to_owned();
            out[1] = "Local".to_owned();
        } else if out
            .get(1)
            .is_some_and(|second| second.eq_ignore_ascii_case("temp"))
        {
            out[0] = "AppData".to_owned();
            out.insert(1, "Local".to_owned());
        }
    } else if out[0].eq_ignore_ascii_case("documents")
        || out[0].eq_ignore_ascii_case("my documents")
    {
        out[0] = "Documents".to_owned();
    } else if out[0].eq_ignore_ascii_case("saved games") {
        out[0] = "Saved Games".to_owned();
    }
    out
}

enum FileDisposition {
    Active,
    LowConfidence(CandidateReason),
    Drop,
}

fn classify_file(anchor_path: &AnchorPath, size: u64) -> FileDisposition {
    if anchor_path.path.is_empty() {
        return FileDisposition::Drop;
    }
    let segments: Vec<&str> = anchor_path.path.split('/').collect();
    let file_name = *segments.last().unwrap_or(&"");
    let lower_name = file_name.to_ascii_lowercase();

    // System, OS junk, and temp files.
    if is_system_or_temp_dir(anchor_path.anchor, &anchor_path.path) {
        return FileDisposition::Drop;
    }
    if matches!(
        lower_name.as_str(),
        "thumbs.db" | ".ds_store" | "desktop.ini" | "icon\r"
    ) {
        return FileDisposition::Drop;
    }
    if let Some((_, ext)) = lower_name.rsplit_once('.')
        && matches!(
            ext,
            "tmp"
                | "temp"
                | "log"
                | "dmp"
                | "mdmp"
                | "lock"
                | "lck"
                | "exe"
                | "dll"
                | "ocx"
                | "sys"
                | "bat"
                | "cmd"
                | "msi"
                | "so"
                | "dylib"
        )
    {
        return FileDisposition::Drop;
    }

    if non_save_ancestor(&anchor_path.path).is_some() {
        return FileDisposition::LowConfidence(CandidateReason::NonSaveDirectory);
    }
    if size > MAX_AUTO_FILE_BYTES {
        return FileDisposition::LowConfidence(CandidateReason::LargeFile);
    }
    FileDisposition::Active
}

fn is_system_or_temp_dir(anchor: SaveAnchor, rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    if parts.iter().any(|part| part.starts_with(".hitode-files-")) {
        return true;
    }
    match anchor {
        SaveAnchor::DriveCRoot => matches!(parts.first().copied(), Some("windows")),
        SaveAnchor::UserProfile => {
            let trimmed = if parts.first().copied() == Some("public") {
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
        SaveAnchor::ProgramData => {
            matches!(parts.first().copied(), Some("microsoft" | "wine"))
        }
        SaveAnchor::GameDir | SaveAnchor::ProgramFiles => false,
    }
}

fn non_save_ancestor(rel: &str) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return None;
    }
    for (index, segment) in parts[..parts.len() - 1].iter().enumerate() {
        let lower = segment.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "cache"
                | "caches"
                | "shadercache"
                | "temp"
                | "tmp"
                | "logs"
                | "log"
                | "screenshot"
                | "screenshots"
                | "capture"
                | "captures"
                | "snap"
                | "dumps"
        ) {
            return Some(parts[..=index].join("/"));
        }
    }
    None
}

fn sqlite_companion_rel(rel: &str) -> Option<String> {
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with("-wal") || lower.ends_with("-shm") {
        return Some(rel[..rel.len() - 4].to_owned());
    }
    None
}

fn min_dir_depth(anchor: SaveAnchor, dir: &str) -> usize {
    if dir.is_empty() {
        return usize::MAX;
    }
    match anchor {
        SaveAnchor::GameDir
        | SaveAnchor::ProgramData
        | SaveAnchor::ProgramFiles
        | SaveAnchor::DriveCRoot => 1,
        SaveAnchor::UserProfile => {
            let parts: Vec<&str> = dir.split('/').collect();
            let (offset, trimmed) = if parts
                .first()
                .is_some_and(|p| p.eq_ignore_ascii_case("public"))
            {
                (1, &parts[1..])
            } else {
                (0, &parts[..])
            };
            let is_appdata_sub = trimmed
                .first()
                .is_some_and(|p| p.eq_ignore_ascii_case("appdata"))
                && trimmed.get(1).is_some_and(|p| {
                    p.eq_ignore_ascii_case("roaming")
                        || p.eq_ignore_ascii_case("local")
                        || p.eq_ignore_ascii_case("locallow")
                });
            let is_my_games = trimmed.first().is_some_and(|p| {
                p.eq_ignore_ascii_case("documents") || p.eq_ignore_ascii_case("my documents")
            }) && trimmed
                .get(1)
                .is_some_and(|p| p.eq_ignore_ascii_case("my games"));
            let base = if is_appdata_sub || is_my_games {
                3
            } else if trimmed.first().is_some_and(|p| {
                p.eq_ignore_ascii_case("appdata")
                    || p.eq_ignore_ascii_case("documents")
                    || p.eq_ignore_ascii_case("my documents")
                    || p.eq_ignore_ascii_case("saved games")
            }) {
                2
            } else {
                1
            };
            offset + base
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirSafety {
    Safe,
    TooLarge,
    Unsafe,
}

fn is_executable_or_system_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe"
            | "dll"
            | "ocx"
            | "msi"
            | "sys"
            | "so"
            | "dylib"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "com"
            | "scr"
            | "cpl"
            | "ax"
            | "asi"
            | "flt"
    )
}

fn is_unwritten_asset_ext(ext: &str) -> bool {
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
            | "pck"
            | "pak"
            | "ypf"
            | "cpk"
            | "rpa"
            | "nsa"
            | "sar"
            | "ns2"
            | "pfs"
            | "pack"
            | "int"
            | "ogg"
            | "wav"
            | "mp3"
            | "flac"
            | "opus"
            | "wma"
            | "mpg"
            | "mpeg"
            | "mp4"
            | "mkv"
            | "avi"
            | "wmv"
            | "ogv"
            | "webm"
            | "omv"
            | "hlsl"
            | "fx"
            | "cso"
            | "spv"
    )
}

/// Script extensions rejected when unwritten ONLY if the game did not itself
/// write that extension in the inspected directory (preserves rare engines
/// that serialize saves as `.tjs` or `.lua`).
fn is_unwritten_script_ext(ext: &str) -> bool {
    matches!(
        ext,
        "ks" | "tjs" | "lua" | "py" | "rpy" | "rpyc" | "js" | "ts"
    )
}

/// Transient noise extensions dropped by `classify_file` and ignored when
/// checking unwritten files during directory inspection.
fn is_transient_noise_ext(ext: &str) -> bool {
    matches!(
        ext,
        "tmp" | "temp" | "log" | "dmp" | "mdmp" | "lock" | "lck"
    )
}

/// Reference, full-CG, clear and backup save folders distributed beside a game
/// are not active engine save directories and should not be auto-probed or
/// auto-rolled up by name alone.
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

/// Returns `true` when the leaf directory name unambiguously denotes a save
/// folder (e.g. `savedata`, `savedatacn`, `save_cn`, `svdata`, `userdata`,
/// `krkr_savedata`, `存档`, `セーブデータ`).
pub fn is_known_save_dir_name(rel_dir: &str) -> bool {
    let leaf = rel_dir.rsplit('/').next().unwrap_or(rel_dir);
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

/// Returns `true` when `rel_dir` is a known save folder name that may safely
/// roll up a single nested child subdirectory (e.g. `savedata/slot01` ->
/// `savedata`).
///
/// On shared prefix anchors (`UserProfile`, `ProgramData`, `ProgramFiles`,
/// `DriveCRoot`), directories sitting at `min_dir_depth` (such as
/// `Documents/SaveData`) are potential cross-game buckets and therefore MUST
/// NOT swallow a single child directory solely by name.
pub fn is_rollup_save_dir_name(anchor: SaveAnchor, rel_dir: &str) -> bool {
    if !is_known_save_dir_name(rel_dir) {
        return false;
    }
    if anchor == SaveAnchor::GameDir {
        return true;
    }
    let depth = rel_dir.split('/').filter(|s| !s.is_empty()).count();
    depth > min_dir_depth(anchor, rel_dir)
}

fn is_os_junk_filename(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "thumbs.db" | ".ds_store" | "desktop.ini" | "icon\r"
    )
}

/// Normalizes a lowercased filename's extension for type-closure comparison:
/// pure-digit slot extensions (`.000`, `.001`, `.099`) share one equivalence
/// class, and extensionless files map to `""`.
fn ext_family_key(lower_name: &str) -> String {
    match lower_name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => {
            if ext.bytes().all(|b| b.is_ascii_digit()) {
                "<digits>".to_owned()
            } else {
                ext.to_owned()
            }
        }
        _ => String::new(),
    }
}

fn all_nonempty_subdirs_have_writes(
    host_parent: &Path,
    rel_parent: &str,
    active_lower: &HashSet<String>,
) -> bool {
    let Ok(entries) = fs::read_dir(host_parent) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        let is_nonempty = fs::read_dir(entry.path())
            .ok()
            .and_then(|mut iter| iter.next())
            .is_some();
        if !is_nonempty {
            continue;
        }
        let name = normalize_nfc(&entry.file_name().to_string_lossy());
        let child_prefix = format!("{rel_parent}/{name}/").to_ascii_lowercase();
        if !active_lower.iter().any(|p| p.starts_with(&child_prefix)) {
            return false;
        }
    }
    true
}

/// Returns `true` when `(anchor, rel_dir)` on disk satisfies all physical
/// safety invariants (`WINE-SES-16`) and at least one ownership principle
/// (zero-risk provenance, explicit save-folder stem, or multi-file write-type
/// closure) to be promoted or consolidated as a whole-directory save location.
pub fn is_safe_save_directory(
    anchor: SaveAnchor,
    rel_dir: &str,
    host_dir: &Path,
    active_rel_files: &HashSet<String>,
    dir_created: bool,
) -> bool {
    inspect_directory_safety(anchor, rel_dir, host_dir, active_rel_files, dir_created)
        == DirSafety::Safe
}

fn inspect_directory_safety(
    anchor: SaveAnchor,
    rel_dir: &str,
    host_dir: &Path,
    active_rel_files: &HashSet<String>,
    dir_created: bool,
) -> DirSafety {
    let depth = rel_dir.split('/').filter(|s| !s.is_empty()).count();
    let min_depth = min_dir_depth(anchor, rel_dir);
    if depth < min_depth {
        return DirSafety::Unsafe;
    }
    let Ok(meta) = fs::symlink_metadata(host_dir) else {
        return DirSafety::Unsafe;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return DirSafety::Unsafe;
    }

    let external_user_anchor = matches!(anchor, SaveAnchor::UserProfile | SaveAnchor::ProgramData);
    let shared_prefix_anchor = anchor != SaveAnchor::GameDir;
    let known_save_dir = is_known_save_dir_name(rel_dir);
    let active_lower: HashSet<String> = active_rel_files
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let dir_prefix = format!("{}/", rel_dir.to_ascii_lowercase());
    let written_in_dir = active_lower
        .iter()
        .filter(|p| p.starts_with(&dir_prefix))
        .count();
    if written_in_dir == 0 {
        return DirSafety::Unsafe;
    }

    let any_child_subdir_has_writes = active_lower.iter().any(|p| {
        p.strip_prefix(&dir_prefix)
            .is_some_and(|rest| rest.contains('/'))
    });
    // Subdirectory isolation:
    // - Shared prefix roots at `depth == min_depth` (e.g. `AppData/Roaming/Brand`,
    //   `Documents/SaveData`, `ProgramData/Brand`, `DriveCRoot/Brand`) NEVER
    //   swallow untouched sibling subdirs.
    // - Deeper external user dirs (`depth > min_depth`) allow untouched slot
    //   subdirs when created at runtime, explicitly save-named, or another child
    //   subdir was written.
    // - `GameDir` (and deeper `ProgramFiles`/`DriveCRoot`) allow untouched slot
    //   subdirs only when created at runtime, explicitly save-named, or part of
    //   a multi-file write that already touched a sibling subdir.
    let allow_untouched_subdirs = if shared_prefix_anchor && depth == min_depth {
        false
    } else if external_user_anchor {
        dir_created || known_save_dir || any_child_subdir_has_writes
    } else {
        dir_created || known_save_dir || (written_in_dir >= 2 && any_child_subdir_has_writes)
    };
    if !allow_untouched_subdirs
        && !all_nonempty_subdirs_have_writes(host_dir, rel_dir, &active_lower)
    {
        return DirSafety::Unsafe;
    }

    let mut active_ext_keys: HashSet<String> = HashSet::new();
    let mut active_raw_exts: HashSet<String> = HashSet::new();
    for p in active_lower.iter().filter(|p| p.starts_with(&dir_prefix)) {
        if let Some(file_name) = p.rsplit('/').next() {
            active_ext_keys.insert(ext_family_key(file_name));
            if let Some((_, ext)) = file_name.rsplit_once('.') {
                active_raw_exts.insert(ext.to_owned());
            }
        }
    }

    let mut stack: Vec<(PathBuf, String)> = vec![(host_dir.to_path_buf(), rel_dir.to_owned())];
    let mut visited = 0usize;
    let mut unwritten_files = 0usize;
    let mut all_unwritten_covered = true;
    let mut total_bytes = 0u64;
    let mut too_large = false;
    let mut truncated = false;

    while let Some((dir, rel_prefix)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return DirSafety::Unsafe;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return DirSafety::Unsafe;
            };
            visited += 1;
            if visited > MAX_DIR_INSPECT_ENTRIES {
                truncated = true;
                break;
            }
            let Ok(kind) = entry.file_type() else {
                return DirSafety::Unsafe;
            };
            if kind.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let name_nfc = normalize_nfc(&name);
            let child_rel = format!("{rel_prefix}/{name_nfc}");
            if kind.is_dir() {
                stack.push((entry.path(), child_rel));
            } else if kind.is_file() {
                let lower = name_nfc.to_ascii_lowercase();
                if is_os_junk_filename(&lower) {
                    continue;
                }
                let ext = lower.rsplit_once('.').map(|(_, ext)| ext);
                if ext.is_some_and(is_transient_noise_ext) {
                    continue;
                }
                if ext.is_some_and(is_executable_or_system_ext) {
                    return DirSafety::Unsafe;
                }
                let Ok(file_meta) = entry.metadata() else {
                    return DirSafety::Unsafe;
                };
                let len = file_meta.len();
                if !active_lower.contains(&child_rel.to_ascii_lowercase()) {
                    if ext.is_some_and(is_unwritten_asset_ext) {
                        return DirSafety::Unsafe;
                    }
                    if ext
                        .is_some_and(|e| is_unwritten_script_ext(e) && !active_raw_exts.contains(e))
                    {
                        return DirSafety::Unsafe;
                    }
                    if len > MAX_UNWRITTEN_FILE_BYTES {
                        return DirSafety::Unsafe;
                    }
                    unwritten_files += 1;
                    if !active_ext_keys.contains(&ext_family_key(&lower)) {
                        all_unwritten_covered = false;
                    }
                }
                total_bytes = total_bytes.saturating_add(len);
                if total_bytes > MAX_AUTO_DIR_BYTES {
                    too_large = true;
                }
            }
        }
        if truncated {
            break;
        }
    }

    if truncated {
        // An incomplete walk cannot prove Principle C type closure or absence of
        // executables beyond the inspection cap; only Principle A/B may surface a
        // `LargeDirectory` candidate.
        return if dir_created || external_user_anchor || known_save_dir {
            DirSafety::TooLarge
        } else {
            DirSafety::Unsafe
        };
    }

    let principle_a = dir_created || unwritten_files == 0 || external_user_anchor;
    let principle_b = known_save_dir;
    let principle_c = written_in_dir >= 2 && all_unwritten_covered;
    if !(principle_a || principle_b || principle_c) {
        return DirSafety::Unsafe;
    }

    if too_large {
        DirSafety::TooLarge
    } else {
        DirSafety::Safe
    }
}

fn dir_host_map(files: &BTreeMap<String, PathBuf>) -> HashMap<String, PathBuf> {
    let mut hosts = HashMap::new();
    for (rel, host) in files {
        let mut cur_rel = rel.as_str();
        let mut cur_host = host.as_path();
        while let (Some((parent_r, _)), Some(parent_h)) =
            (cur_rel.rsplit_once('/'), cur_host.parent())
        {
            hosts
                .entry(parent_r.to_owned())
                .or_insert_with(|| parent_h.to_path_buf());
            cur_rel = parent_r;
            cur_host = parent_h;
        }
    }
    hosts
}

fn rollup_anchor(
    anchor: SaveAnchor,
    files: &BTreeMap<String, PathBuf>,
    created_dirs: &HashSet<String>,
    out: &mut Vec<ObservedEntry>,
    candidates: &mut BTreeMap<(SaveAnchor, String, SaveEntryKind), CandidateReason>,
) {
    let active_set: HashSet<String> = files.keys().cloned().collect();
    let dir_hosts = dir_host_map(files);
    let mut by_parent: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rel in files.keys() {
        let parent = parent_rel(rel).unwrap_or_default();
        by_parent.entry(parent).or_default().push(rel.clone());
    }

    let mut promoted_dirs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut kept_files: BTreeSet<String> = BTreeSet::new();

    for (parent, group) in &by_parent {
        if parent.is_empty() {
            kept_files.extend(group.iter().cloned());
            continue;
        }
        let dir_created = created_dirs.contains(&parent.to_ascii_lowercase());
        let safety = dir_hosts.get(parent).map_or(DirSafety::Unsafe, |host_dir| {
            inspect_directory_safety(anchor, parent, host_dir, &active_set, dir_created)
        });
        match safety {
            DirSafety::Safe => {
                promoted_dirs
                    .entry(parent.clone())
                    .or_default()
                    .extend(group.iter().cloned());
            }
            DirSafety::TooLarge => {
                candidates.insert(
                    (anchor, parent.clone(), SaveEntryKind::Directory),
                    CandidateReason::LargeDirectory,
                );
                kept_files.extend(group.iter().cloned());
            }
            DirSafety::Unsafe => {
                kept_files.extend(group.iter().cloned());
            }
        }
    }

    // Merge nested directories upward (e.g. `savedata/slot01` + `savedata/slot02`
    // -> `savedata`, or newly created `CustomTitle/` over `CustomTitle/slot01`, or
    // multi-subdir Principle C over `CustomTitle/slot01` + `CustomTitle/slot02/a.sav`)
    // whenever the parent passes safety inspection.
    loop {
        let mut parent_groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for dir in promoted_dirs.keys() {
            if let Some(up) = parent_rel(dir)
                && !up.is_empty()
            {
                parent_groups.entry(up).or_default().insert(dir.clone());
            }
        }
        for file in &kept_files {
            if let Some(child_dir) = parent_rel(file)
                && let Some(up) = parent_rel(&child_dir)
                && !up.is_empty()
            {
                parent_groups.entry(up).or_default().insert(child_dir);
            }
        }
        let mut merged_any = false;
        for (up, children) in parent_groups {
            let has_direct_file = by_parent.contains_key(&up);
            let is_created = created_dirs.contains(&up.to_ascii_lowercase());
            // Single-child upward rollup:
            // - Always allowed when `up` also received a direct file write.
            // - Allowed by save-folder name via `is_rollup_save_dir_name` (which
            //   excludes shared-prefix containers at `min_dir_depth` such as
            //   `Documents/SaveData`).
            // - Allowed by `DirCreated` provenance ONLY inside single-game
            //   `GameDir` so `mkdir -p Vendor/Game/saves` on shared prefix roots
            //   never climbs into vendor/publisher containers.
            let allow_single_child = has_direct_file
                || is_rollup_save_dir_name(anchor, &up)
                || (anchor == SaveAnchor::GameDir && is_created);
            if children.len() < 2 && !allow_single_child {
                continue;
            }
            let Some(host_up) = dir_hosts.get(&up) else {
                continue;
            };
            if inspect_directory_safety(anchor, &up, host_up, &active_set, is_created)
                != DirSafety::Safe
            {
                continue;
            }
            let mut combined: BTreeSet<String> = promoted_dirs.remove(&up).unwrap_or_default();
            for child in &children {
                if let Some(child_files) = promoted_dirs.remove(child) {
                    combined.extend(child_files);
                }
            }
            let up_prefix = format!("{}/", up.to_ascii_lowercase());
            let absorbed_kept: Vec<String> = kept_files
                .iter()
                .filter(|f| f.to_ascii_lowercase().starts_with(&up_prefix))
                .cloned()
                .collect();
            for file in absorbed_kept {
                kept_files.remove(&file);
                combined.insert(file);
            }
            if !combined.is_empty() {
                promoted_dirs.insert(up, combined);
                merged_any = true;
            }
        }
        if !merged_any {
            break;
        }
    }

    // Collapse any promoted directory that lies strictly beneath another
    // promoted ancestor (e.g. `savedata` + `savedata/slots/slot01`).
    let all_dirs: Vec<String> = promoted_dirs.keys().cloned().collect();
    let mut nested_children: Vec<(String, String)> = Vec::new();
    for dir in &all_dirs {
        let dir_lower = dir.to_ascii_lowercase();
        if let Some(ancestor) = all_dirs.iter().find(|cand| {
            cand.len() < dir.len()
                && dir_lower.starts_with(&format!("{}/", cand.to_ascii_lowercase()))
        }) {
            nested_children.push((dir.clone(), ancestor.clone()));
        }
    }
    for (child, ancestor) in nested_children {
        if let Some(child_files) = promoted_dirs.remove(&child)
            && let Some(target) = promoted_dirs.get_mut(&ancestor)
        {
            target.extend(child_files);
        }
    }

    // Absorb any kept files that now live under a promoted directory.
    let dir_list: Vec<String> = promoted_dirs.keys().cloned().collect();
    for file in kept_files {
        let file_lower = file.to_ascii_lowercase();
        if let Some(owner) = dir_list
            .iter()
            .find(|dir| file_lower.starts_with(&format!("{}/", dir.to_ascii_lowercase())))
        {
            promoted_dirs.get_mut(owner).unwrap().insert(file);
        } else {
            out.push(ObservedEntry {
                anchor,
                path: file.clone(),
                kind: SaveEntryKind::File,
                observed_files: vec![file],
            });
        }
    }

    for (dir, observed) in promoted_dirs {
        out.push(ObservedEntry {
            anchor,
            path: dir,
            kind: SaveEntryKind::Directory,
            observed_files: observed.into_iter().collect(),
        });
    }
}

/// Verifies observed NT registry keys against the live Wine server and
/// normalizes them to portable `HKCU\...` / `HKLM\...` paths.
fn verify_registry_keys(
    socket: &Path,
    shared: &mut Shared,
    time: Time,
    raw_keys: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
        .map_err(|e| format!("save registry verification connection: {e}"))?;
    let mut client = RegistryClient::new(&mut connection, shared, time);
    let user_key = client
        .user_key()
        .map_err(|e| format!("save registry user key: {e:?}"))?;
    let candidates = normalize_registry_keys(raw_keys, Some(&user_key));
    let mut live = Vec::new();
    for logical in candidates {
        let has_values = logical_to_nt_candidates(&logical, &user_key)
            .iter()
            .any(|nt_path| client.has_any_value(nt_path).unwrap_or(false));
        if has_values {
            live.push(logical);
        }
    }
    drop(connection);
    Ok(collapse_registry_keys(live))
}

/// Normalizes raw NT registry paths to portable `HKCU\Software\...` /
/// `HKLM\Software\...`, filtering system subtrees and collapsing descendants.
pub fn normalize_registry_keys(raw_keys: &HashSet<String>, user_key: Option<&str>) -> Vec<String> {
    let mut normalized = Vec::new();
    for raw in raw_keys {
        let Some(logical) = normalize_one_registry_key(raw, user_key) else {
            continue;
        };
        normalized.push(logical);
    }
    collapse_registry_keys(normalized)
}

fn normalize_one_registry_key(raw: &str, user_key: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = raw.split('\\').filter(|part| !part.is_empty()).collect();
    if parts.len() < 4 || !parts[0].eq_ignore_ascii_case("registry") {
        return None;
    }
    let (hive, software_rest): (&str, &[&str]) = if parts[1].eq_ignore_ascii_case("machine") {
        if !parts[2].eq_ignore_ascii_case("software") {
            return None;
        }
        let rest = &parts[3..];
        if rest
            .first()
            .is_some_and(|sub| sub.eq_ignore_ascii_case("wow6432node"))
        {
            ("HKLM", &rest[1..])
        } else {
            ("HKLM", rest)
        }
    } else if parts[1].eq_ignore_ascii_case("user") {
        // Match either explicit user_key (`\Registry\User\S-1-5-21-...`) or any SID
        // when running without a live server query.
        if let Some(expected) = user_key {
            let expected_sid = expected
                .split('\\')
                .filter(|p| !p.is_empty())
                .nth(2)
                .unwrap_or_default();
            if !parts[2].eq_ignore_ascii_case(expected_sid) {
                return None;
            }
        } else if parts[2].eq_ignore_ascii_case(".default")
            || parts[2].to_ascii_lowercase().ends_with("_classes")
        {
            return None;
        }
        if parts.len() < 5 || !parts[3].eq_ignore_ascii_case("software") {
            return None;
        }
        ("HKCU", &parts[4..])
    } else {
        return None;
    };

    let first_sub = software_rest.first()?;
    if SKIPPED_SOFTWARE_SUBKEYS
        .iter()
        .any(|skip| first_sub.eq_ignore_ascii_case(skip))
    {
        return None;
    }
    Some(format!("{hive}\\Software\\{}", software_rest.join("\\")))
}

fn logical_to_nt_candidates(logical: &str, user_key: &str) -> Vec<String> {
    if let Some(rest) = logical.strip_prefix("HKCU\\") {
        vec![format!("{user_key}\\{rest}")]
    } else if let Some(rest) = logical.strip_prefix("HKLM\\Software\\") {
        vec![
            format!("\\Registry\\Machine\\Software\\{rest}"),
            format!("\\Registry\\Machine\\Software\\WOW6432Node\\{rest}"),
        ]
    } else if let Some(rest) = logical.strip_prefix("HKLM\\") {
        vec![format!("\\Registry\\Machine\\{rest}")]
    } else {
        Vec::new()
    }
}

fn collapse_registry_keys(mut keys: Vec<String>) -> Vec<String> {
    keys.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    keys.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut kept: Vec<String> = Vec::new();
    for key in keys {
        let key_lower = key.to_ascii_lowercase();
        let covered = kept.iter().any(|ancestor| {
            let prefix = format!("{}\\", ancestor.to_ascii_lowercase());
            key_lower.starts_with(&prefix)
        });
        if !covered {
            kept.push(key);
        }
    }
    kept
}

/// Finds a direct child of `parent` matching `name` after NFC normalization,
/// preferring an exact match over a case-insensitive fallback.
pub fn find_ci_child(parent: &Path, name: &str) -> Option<PathBuf> {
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

fn parent_rel(rel: &str) -> Option<String> {
    rel.rsplit_once('/').map(|(parent, _)| parent.to_owned())
}

fn canon_or_keep(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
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

fn path_components_nfc(rel: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str()?;
                out.push(normalize_nfc(text));
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn normalize_rel_path(rel: &Path) -> Option<String> {
    Some(path_components_nfc(rel)?.join("/"))
}

/// Pure-Rust canonical NFC recomposition for the decomposed forms macOS/iOS
/// APFS produces (Japanese Hiragana/Katakana dakuten/handakuten and common
/// Latin combining marks). ASCII strings return unchanged in one pass.
pub fn normalize_nfc(input: &str) -> String {
    if input.is_ascii() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(&next) = chars.peek()
            && let Some(composed) = compose_pair(ch, next)
        {
            chars.next();
            out.push(composed);
            continue;
        }
        out.push(ch);
    }
    out
}

fn compose_pair(base: char, mark: char) -> Option<char> {
    match mark {
        // Combining Katakana-Hiragana Voiced Sound Mark (dakuten)
        '\u{3099}' => match base {
            // Hiragana
            '\u{3046}' => Some('\u{3094}'), // う -> ゔ
            '\u{304B}' | '\u{304D}' | '\u{304F}' | '\u{3051}' | '\u{3053}' // か-こ
            | '\u{3055}' | '\u{3057}' | '\u{3059}' | '\u{305B}' | '\u{305D}' // さ-そ
            | '\u{305F}' | '\u{3061}' | '\u{3064}' | '\u{3066}' | '\u{3068}' // た-と
            | '\u{306F}' | '\u{3072}' | '\u{3075}' | '\u{3078}' | '\u{307B}' // は-ほ
            | '\u{309D}' => char::from_u32(base as u32 + 1), // ゝ -> ゞ
            // Katakana
            '\u{30A6}' => Some('\u{30F4}'), // ウ -> ヴ
            '\u{30EF}' => Some('\u{30F7}'), // ワ -> ヷ
            '\u{30F0}' => Some('\u{30F8}'), // ヰ -> ヸ
            '\u{30F1}' => Some('\u{30F9}'), // ヱ -> ヹ
            '\u{30F2}' => Some('\u{30FA}'), // ヲ -> ヺ
            '\u{30AB}' | '\u{30AD}' | '\u{30AF}' | '\u{30B1}' | '\u{30B3}' // カ-コ
            | '\u{30B5}' | '\u{30B7}' | '\u{30B9}' | '\u{30BB}' | '\u{30BD}' // サ-ソ
            | '\u{30BF}' | '\u{30C1}' | '\u{30C4}' | '\u{30C6}' | '\u{30C8}' // タ-ト
            | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}' // ハ-ホ
            | '\u{30FD}' => char::from_u32(base as u32 + 1), // ヽ -> ヾ
            _ => None,
        },
        // Combining Katakana-Hiragana Semi-Voiced Sound Mark (handakuten)
        '\u{309A}' => match base {
            '\u{306F}' | '\u{3072}' | '\u{3075}' | '\u{3078}' | '\u{307B}' // は-ほ -> ぱ-ぽ
            | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}' // ハ-ホ -> パ-ポ
                => char::from_u32(base as u32 + 2),
            _ => None,
        },
        // Common Latin NFD combining marks
        '\u{0300}' => match base {
            'A' => Some('À'),
            'E' => Some('È'),
            'I' => Some('Ì'),
            'O' => Some('Ò'),
            'U' => Some('Ù'),
            'a' => Some('à'),
            'e' => Some('è'),
            'i' => Some('ì'),
            'o' => Some('ò'),
            'u' => Some('ù'),
            _ => None,
        },
        '\u{0301}' => match base {
            'A' => Some('Á'),
            'E' => Some('É'),
            'I' => Some('Í'),
            'O' => Some('Ó'),
            'U' => Some('Ú'),
            'Y' => Some('Ý'),
            'a' => Some('á'),
            'e' => Some('é'),
            'i' => Some('í'),
            'o' => Some('ó'),
            'u' => Some('ú'),
            'y' => Some('ý'),
            _ => None,
        },
        '\u{0302}' => match base {
            'A' => Some('Â'),
            'E' => Some('Ê'),
            'I' => Some('Î'),
            'O' => Some('Ô'),
            'U' => Some('Û'),
            'a' => Some('â'),
            'e' => Some('ê'),
            'i' => Some('î'),
            'o' => Some('ô'),
            'u' => Some('û'),
            _ => None,
        },
        '\u{0303}' => match base {
            'A' => Some('Ã'),
            'N' => Some('Ñ'),
            'O' => Some('Õ'),
            'a' => Some('ã'),
            'n' => Some('ñ'),
            'o' => Some('õ'),
            _ => None,
        },
        '\u{0308}' => match base {
            'A' => Some('Ä'),
            'E' => Some('Ë'),
            'I' => Some('Ï'),
            'O' => Some('Ö'),
            'U' => Some('Ü'),
            'a' => Some('ä'),
            'e' => Some('ë'),
            'i' => Some('ï'),
            'o' => Some('ö'),
            'u' => Some('ü'),
            'y' => Some('ÿ'),
            _ => None,
        },
        '\u{030A}' => match base {
            'A' => Some('Å'),
            'a' => Some('å'),
            _ => None,
        },
        '\u{0327}' => match base {
            'C' => Some('Ç'),
            'c' => Some('ç'),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("adv-saves-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::canonicalize(&root).unwrap()
    }

    // spec: WINE-SES-16
    #[test]
    fn root_saves_stay_files_while_clean_subdir_promotes_and_mixed_subdir_refuses() {
        let root = unique_dir("rollup");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("savedata/slot01")).unwrap();
        fs::create_dir_all(game.join("savedata/slot02")).unwrap();
        fs::create_dir_all(game.join("data")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        // Game root files (mixed with game.exe).
        fs::write(game.join("game.exe"), b"MZ").unwrap();
        fs::write(game.join("global.sav"), b"global").unwrap();
        // Clean nested save directory.
        fs::write(game.join("savedata/slot01/thumb.png"), b"png1").unwrap();
        fs::write(game.join("savedata/slot02/thumb.png"), b"png2").unwrap();
        // Mixed asset directory containing a large unwritten archive (> 16 MiB).
        let big_archive = game.join("data/voice.arc");
        let f = fs::File::create(&big_archive).unwrap();
        f.set_len(MAX_UNWRITTEN_FILE_BYTES + 4096).unwrap();
        fs::write(game.join("data/save01.dat"), b"save").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(game.join("global.sav"));
        journal.record_write(game.join("savedata/slot01/thumb.png"));
        journal.record_write(game.join("savedata/slot02/thumb.png"));
        journal.record_write(game.join("data/save01.dat"));

        let ctx = SaveTrackingContext::new(Some(game.clone()), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "data/save01.dat".into(),
                    kind: SaveEntryKind::File,
                    observed_files: vec!["data/save01.dat".into()],
                },
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "global.sav".into(),
                    kind: SaveEntryKind::File,
                    observed_files: vec!["global.sav".into()],
                },
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "savedata".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec![
                        "savedata/slot01/thumb.png".into(),
                        "savedata/slot02/thumb.png".into(),
                    ],
                },
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn atomic_rename_short_lived_temp_and_deleted_existing_are_resolved() {
        let root = unique_dir("atomic");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let tmp = game.join("save/slot01.tmp");
        let target = game.join("save/slot01.sav");
        let lock = game.join("save/session.lck");
        let old_slot = game.join("save/slot02.sav");
        fs::write(&target, b"committed").unwrap();

        let mut journal = WriteJournal::default();
        // Atomic save: create temp -> write -> rename to target (temp no longer exists).
        journal.record_created_or_overwritten(tmp.clone(), true);
        journal.record_write(tmp.clone());
        journal.record_rename(Some(tmp), target);
        // Short-lived lock created and removed during the run.
        journal.record_created_or_overwritten(lock.clone(), true);
        journal.record_delete(lock);
        // Pre-existing save slot deleted during the run.
        journal.record_delete(old_slot);

        let ctx = SaveTrackingContext::new(Some(game.clone()), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(obs.entries.len(), 1);
        assert_eq!(obs.entries[0].path, "save");
        assert_eq!(obs.entries[0].kind, SaveEntryKind::Directory);
        assert_eq!(obs.entries[0].observed_files, vec!["save/slot01.sav"]);
        assert_eq!(
            obs.deleted_existing,
            vec![AnchorPath {
                anchor: SaveAnchor::GameDir,
                path: "save/slot02.sav".into(),
            }]
        );

        // Pre-existing file opened with FILE_DELETE_ON_CLOSE, written, then deleted on close
        // must still report `deleted_existing` at settlement.
        let mut del_write_journal = WriteJournal::default();
        let vanished = game.join("save/vanished.sav");
        del_write_journal.record_delete(vanished.clone());
        del_write_journal.record_write(vanished);
        let del_obs = settle_files_and_raw_registry(&del_write_journal, &ctx, None);
        assert!(del_obs.entries.is_empty());
        assert_eq!(
            del_obs.deleted_existing,
            vec![AnchorPath {
                anchor: SaveAnchor::GameDir,
                path: "save/vanished.sav".into(),
            }]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn writable_section_candidates_require_actual_modification() {
        let root = unique_dir("mmap");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let untouched = game.join("save/readonly.dat");
        let mutated = game.join("save/mutated.dat");
        fs::write(&untouched, b"same-content").unwrap();
        fs::write(&mutated, b"before-write").unwrap();

        let meta_u = fs::symlink_metadata(&untouched).unwrap();
        let meta_m = fs::symlink_metadata(&mutated).unwrap();
        let digest_u = fast_digest_path(&untouched);
        let digest_m = fast_digest_path(&mutated);

        // Mutate in place with the same length (simulating same-second mmap write).
        fs::write(&mutated, b"after--write").unwrap();

        let mut journal = WriteJournal::default();
        let idx_u = journal
            .record_mapped_candidate(MappedCandidate {
                path: untouched,
                dev: meta_u.dev(),
                ino: meta_u.ino(),
                baseline_size: meta_u.len(),
                baseline_mtime: (meta_u.mtime(), meta_u.mtime_nsec()),
                baseline_digest: digest_u,
                mapped_rw: false,
            })
            .unwrap();
        let idx_m = journal
            .record_mapped_candidate(MappedCandidate {
                path: mutated,
                dev: meta_m.dev(),
                ino: meta_m.ino(),
                baseline_size: meta_m.len(),
                baseline_mtime: (meta_m.mtime(), meta_m.mtime_nsec()),
                baseline_digest: digest_m,
                mapped_rw: false,
            })
            .unwrap();
        journal.mark_mapped_rw(idx_u);
        journal.mark_mapped_rw(idx_m);

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(obs.entries.len(), 1);
        assert_eq!(obs.entries[0].observed_files, vec!["save/mutated.dat"]);
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn anchor_priority_user_profile_normalization_nfc_and_sibling_brand_guard() {
        let root = unique_dir("anchors");
        let install = root.join("install");
        let game = install.join("Studio/Title");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        let brand_a = drive_c.join("users/player/appdata/roaming/Brand/GameA");
        let brand_b = drive_c.join("users/player/appdata/roaming/Brand/GameB");
        let temp = drive_c.join("users/player/AppData/Local/Temp");
        fs::create_dir_all(&brand_a).unwrap();
        fs::create_dir_all(&brand_b).unwrap();
        fs::create_dir_all(&temp).unwrap();

        // Game installed under `install_dir`: writes in `game` MUST map to `GameDir`.
        let nfd_save = game.join("save/セーフ\u{3099}01.dat");
        fs::write(&nfd_save, b"s1").unwrap();
        fs::write(brand_a.join("slot.sav"), b"s2").unwrap();
        fs::write(brand_b.join("other.sav"), b"other-game").unwrap();
        fs::write(temp.join("scratch.dat"), b"tmp").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(nfd_save);
        journal.record_write(brand_a.join("slot.sav"));
        journal.record_write(temp.join("scratch.dat"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, Some(install), vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "save".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec!["save/セーブ01.dat".into()],
                },
                ObservedEntry {
                    anchor: SaveAnchor::UserProfile,
                    path: "AppData/Roaming/Brand/GameA".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec!["AppData/Roaming/Brand/GameA/slot.sav".into()],
                },
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn non_save_dirs_large_files_and_registry_normalization() {
        let root = unique_dir("noise");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("screenshot")).unwrap();
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        fs::write(game.join("screenshot/001.png"), b"img").unwrap();
        let huge = game.join("save/huge.dat");
        fs::File::create(&huge)
            .unwrap()
            .set_len(MAX_AUTO_FILE_BYTES + 1)
            .unwrap();
        fs::write(game.join("debug.log"), b"log").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(game.join("screenshot/001.png"));
        journal.record_write(huge);
        journal.record_write(game.join("debug.log"));
        journal.record_registry_key(r"\Registry\User\S-1-5-21-1\Software\Microsoft\Windows".into());
        journal.record_registry_key(r"\Registry\User\S-1-5-21-1\Software\Brand\Game".into());
        journal.record_registry_key(r"\Registry\User\S-1-5-21-1\Software\Brand\Game\Audio".into());
        journal.record_registry_key(r"\Registry\Machine\Software\WOW6432Node\Brand\Game".into());

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, Some(r"\Registry\User\S-1-5-21-1"));

        assert!(obs.entries.is_empty());
        assert_eq!(
            obs.candidates,
            vec![
                ObservedCandidate {
                    anchor: SaveAnchor::GameDir,
                    path: "save/huge.dat".into(),
                    kind: SaveEntryKind::File,
                    reason: CandidateReason::LargeFile,
                },
                ObservedCandidate {
                    anchor: SaveAnchor::GameDir,
                    path: "screenshot".into(),
                    kind: SaveEntryKind::Directory,
                    reason: CandidateReason::NonSaveDirectory,
                },
            ]
        );
        assert_eq!(
            obs.registry_keys,
            vec![
                r"HKCU\Software\Brand\Game".to_owned(),
                r"HKLM\Software\Brand\Game".to_owned(),
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn nfc_normalizes_japanese_dakuten_and_handakuten() {
        assert_eq!(normalize_nfc("セーフ\u{3099}"), "セーブ");
        assert_eq!(normalize_nfc("か\u{3099}は\u{309A}う\u{3099}"), "がぱゔ");
        assert_eq!(normalize_nfc("ascii_save01.dat"), "ascii_save01.dat");
    }

    // spec: WINE-SES-16
    #[test]
    fn backup_rotation_preserves_rewritten_target_and_drops_ephemeral_bak() {
        let root = unique_dir("rotation");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let slot = game.join("save/slot01.sav");
        let bak = game.join("save/slot01.sav.bak");
        fs::write(&slot, b"new-save-bytes").unwrap();

        let mut journal = WriteJournal::default();
        // Pre-existing `slot01.sav` rotated to `.bak`, new `slot01.sav` written, `.bak` deleted.
        journal.record_rename(Some(slot.clone()), bak.clone());
        journal.record_created_or_overwritten(slot.clone(), true);
        journal.record_write(slot);
        journal.record_delete(bak);

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(obs.entries.len(), 1);
        assert_eq!(obs.entries[0].path, "save");
        assert_eq!(obs.entries[0].kind, SaveEntryKind::Directory);
        assert_eq!(obs.entries[0].observed_files, vec!["save/slot01.sav"]);
        assert!(obs.deleted_existing.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn temp_create_rename_delete_does_not_leak_into_deleted_existing() {
        let root = unique_dir("temp-chain");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        let a = game.join("save/a.dat");
        let b = game.join("save/b.dat");

        let mut journal = WriteJournal::default();
        journal.record_created_or_overwritten(a.clone(), true);
        journal.record_write(a.clone());
        journal.record_rename(Some(a), b.clone());
        journal.record_delete(b);

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert!(obs.entries.is_empty());
        assert!(obs.deleted_existing.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn directory_rename_rewrites_written_children() {
        let root = unique_dir("dir-rename");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("save")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game.join("save/slot01.sav"), b"payload").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_created_or_overwritten(game.join("save_new/slot01.sav"), true);
        journal.record_write(game.join("save_new/slot01.sav"));
        journal.record_rename(Some(game.join("save_new")), game.join("save"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(obs.entries.len(), 1);
        assert_eq!(obs.entries[0].path, "save");
        assert_eq!(obs.entries[0].kind, SaveEntryKind::Directory);
        assert_eq!(obs.entries[0].observed_files, vec!["save/slot01.sav"]);
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn unsafe_exe_beats_too_large_in_mixed_directory() {
        let root = unique_dir("unsafe-beats-large");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("mixed")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        // Write 5 files of 30 MiB each (total 150 MiB > 128 MiB) plus a `.exe`.
        let mut journal = WriteJournal::default();
        for i in 0..5 {
            let p = game.join(format!("mixed/slot{i}.sav"));
            fs::File::create(&p)
                .unwrap()
                .set_len(30 * 1024 * 1024)
                .unwrap();
            journal.record_write(p);
        }
        fs::write(game.join("mixed/helper.exe"), b"MZ").unwrap();

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert!(
            obs.candidates
                .iter()
                .all(|c| c.reason != CandidateReason::LargeDirectory)
        );
        assert_eq!(obs.entries.len(), 5);
        assert!(obs.entries.iter().all(|e| e.kind == SaveEntryKind::File));
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn two_level_nested_rollup_collapses_into_single_ancestor() {
        let root = unique_dir("nested-rollup");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(game.join("savedata/slots/slot01")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(game.join("savedata/global.dat"), b"g").unwrap();
        fs::write(game.join("savedata/slots/slot01/a.sav"), b"s").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(game.join("savedata/global.dat"));
        journal.record_write(game.join("savedata/slots/slot01/a.sav"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![ObservedEntry {
                anchor: SaveAnchor::GameDir,
                path: "savedata".into(),
                kind: SaveEntryKind::Directory,
                observed_files: vec![
                    "savedata/global.dat".into(),
                    "savedata/slots/slot01/a.sav".into(),
                ],
            }]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn wow6432node_candidate_probe_paths_cover_both_views() {
        let paths =
            logical_to_nt_candidates(r"HKLM\Software\Brand\Game", r"\Registry\User\S-1-5-21-1");
        assert_eq!(
            paths,
            vec![
                r"\Registry\Machine\Software\Brand\Game".to_owned(),
                r"\Registry\Machine\Software\WOW6432Node\Brand\Game".to_owned(),
            ]
        );
    }

    // spec: WINE-SES-16
    #[test]
    fn direct_file_in_brand_dir_never_swallows_sibling_game_subdir() {
        let root = unique_dir("brand-direct");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        let brand = drive_c.join("users/player/AppData/Roaming/Brand");
        let other_game = brand.join("OtherGame");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&other_game).unwrap();
        fs::write(brand.join("common.dat"), b"shared-config").unwrap();
        fs::write(other_game.join("slot.sav"), b"other-game-save").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(brand.join("common.dat"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![ObservedEntry {
                anchor: SaveAnchor::UserProfile,
                path: "AppData/Roaming/Brand/common.dat".into(),
                kind: SaveEntryKind::File,
                observed_files: vec!["AppData/Roaming/Brand/common.dat".into()],
            }]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn gamedir_mixed_resource_dir_with_small_assets_never_promotes() {
        let root = unique_dir("gamedir-system");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        let system = game.join("system");
        fs::create_dir_all(&system).unwrap();
        fs::create_dir_all(&drive_c).unwrap();
        fs::write(system.join("config.ini"), b"vol=80").unwrap();
        fs::write(system.join("script01.ks"), b"*start").unwrap();
        fs::write(system.join("ui.png"), b"png").unwrap();
        fs::write(system.join("font.ttf"), b"ttf").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(system.join("config.ini"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![ObservedEntry {
                anchor: SaveAnchor::GameDir,
                path: "system/config.ini".into(),
                kind: SaveEntryKind::File,
                observed_files: vec!["system/config.ini".into()],
            }]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn localized_savedatacn_with_many_slots_subfolders_and_ds_store_promotes_to_directory() {
        assert!(is_known_save_dir_name("savedata"));
        assert!(is_known_save_dir_name("savedatacn"));
        assert!(is_known_save_dir_name("savedat"));
        assert!(is_known_save_dir_name("savedat_cn"));
        assert!(is_known_save_dir_name("svdata"));
        assert!(is_known_save_dir_name("cnsave"));
        assert!(is_known_save_dir_name("cnsavedata"));
        assert!(is_known_save_dir_name("SaveData_CHS"));
        assert!(is_known_save_dir_name("save_cn"));
        assert!(is_known_save_dir_name("savetw"));
        assert!(is_known_save_dir_name("krkr_savedata"));
        assert!(is_known_save_dir_name("存档"));
        assert!(is_known_save_dir_name("汉化存档"));
        assert!(is_known_save_dir_name("セーブデータ"));
        assert!(!is_known_save_dir_name("system"));
        assert!(!is_known_save_dir_name("data"));
        assert!(!is_known_save_dir_name("saver"));
        assert!(!is_known_save_dir_name("saving"));
        assert!(!is_known_save_dir_name("savior"));
        assert!(!is_known_save_dir_name("canvas"));
        assert!(!is_known_save_dir_name("全CG存档"));
        assert!(!is_known_save_dir_name("全cg存檔"));
        assert!(!is_known_save_dir_name("通关存档"));
        assert!(!is_known_save_dir_name("完美存档"));
        assert!(!is_known_save_dir_name("100%存档"));
        assert!(!is_known_save_dir_name("备份存档"));
        assert!(!is_known_save_dir_name("クリアセーブ"));
        assert!(!is_known_save_dir_name("バックアップセーブ"));
        assert!(!is_known_save_dir_name("allcg_save"));
        assert!(!is_known_save_dir_name("FullCG_SaveData"));
        assert!(!is_known_save_dir_name("savedata_backup"));
        assert!(!is_known_save_dir_name("save_bak"));
        assert!(is_known_save_dir_name("Documents/Studio/Clear/savedata"));

        let root = unique_dir("savedatacn");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        let save_cn = game.join("savedatacn");
        let custom_title_dir = game.join("CustomTitle");
        fs::create_dir_all(save_cn.join("slot01")).unwrap();
        fs::create_dir_all(save_cn.join("slot02")).unwrap();
        fs::create_dir_all(&custom_title_dir).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        // Populate 12 pre-existing mixed-extension save files + macOS .DS_Store + transient .log + untouched slot02.
        fs::write(save_cn.join(".DS_Store"), b"finder").unwrap();
        fs::write(save_cn.join("engine.log"), b"log").unwrap();
        for i in 0..12 {
            fs::write(save_cn.join(format!("save{i:02}.dat")), b"slot").unwrap();
            fs::write(save_cn.join(format!("thumb{i:02}.bmp")), b"BM").unwrap();
            fs::write(custom_title_dir.join(format!("slot{i:02}.sav")), b"s").unwrap();
            fs::write(custom_title_dir.join(format!("slot{i:02}.png")), b"png").unwrap();
        }
        fs::write(save_cn.join("slot02/data.sav"), b"old-slot").unwrap();
        fs::write(save_cn.join("slot01/data.sav"), b"new-slot").unwrap();
        fs::write(custom_title_dir.join("global.cfg"), b"cfg").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(save_cn.join("slot01/data.sav"));
        journal.record_write(custom_title_dir.join("global.cfg"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        // `savedatacn` promotes cleanly via Principle B; pre-existing custom-named
        // `CustomTitle` with only 1 config file written stays a safe single File.
        assert_eq!(
            obs.entries,
            vec![
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "CustomTitle/global.cfg".into(),
                    kind: SaveEntryKind::File,
                    observed_files: vec!["CustomTitle/global.cfg".into()],
                },
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "savedatacn".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec!["savedatacn/slot01/data.sav".into()],
                },
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn principle_a_dir_created_rename_and_empty_gamedir_promote_any_name() {
        let root = unique_dir("principle-a");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        let custom_studio = game.join("CustomStudio");
        let custom_empty = game.join("CustomEmpty");
        fs::create_dir_all(custom_studio.join("slot01")).unwrap();
        fs::create_dir_all(&custom_empty).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        fs::write(custom_studio.join("slot01/data.sav"), b"s").unwrap();
        fs::write(custom_empty.join("sys.dat"), b"d").unwrap();
        // Transient noise files inside an empty pre-shipped dir must not block Principle A.
        fs::write(custom_empty.join("engine.log"), b"log").unwrap();
        fs::write(custom_empty.join(".DS_Store"), b"finder").unwrap();

        let mut journal = WriteJournal::default();
        // Directory created under a temporary name and renamed to `CustomStudio` before writes.
        journal.record_dir_created(game.join("StudioTemp"));
        journal.record_rename(Some(game.join("StudioTemp")), custom_studio.clone());
        journal.record_dir_created(custom_studio.join("slot01"));
        journal.record_write(custom_studio.join("slot01/data.sav"));
        // Pre-existing empty custom directory receives a single write.
        journal.record_write(custom_empty.join("sys.dat"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        assert_eq!(
            obs.entries,
            vec![
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "CustomEmpty".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec!["CustomEmpty/sys.dat".into()],
                },
                ObservedEntry {
                    anchor: SaveAnchor::GameDir,
                    path: "CustomStudio".into(),
                    kind: SaveEntryKind::Directory,
                    observed_files: vec!["CustomStudio/slot01/data.sav".into()],
                },
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn principle_c_write_type_closure_covers_custom_digits_noext_and_multi_subdir() {
        let root = unique_dir("principle-c");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        let title_one = game.join("TitleOne");
        let title_digits = game.join("TitleDigits");
        let title_noext = game.join("TitleNoExt");
        let title_slots = game.join("TitleSlots");
        fs::create_dir_all(&title_one).unwrap();
        fs::create_dir_all(&title_digits).unwrap();
        fs::create_dir_all(&title_noext).unwrap();
        fs::create_dir_all(title_slots.join("slot01")).unwrap();
        fs::create_dir_all(title_slots.join("slot02")).unwrap();
        fs::create_dir_all(title_slots.join("slot03")).unwrap();
        fs::create_dir_all(&drive_c).unwrap();

        for i in 0..20 {
            fs::write(title_one.join(format!("save{i:02}.sav")), b"s").unwrap();
            fs::write(title_one.join(format!("thumb{i:02}.bmp")), b"b").unwrap();
            fs::write(title_digits.join(format!("save.{i:03}")), b"n").unwrap();
            fs::write(title_noext.join(format!("save{i:02}")), b"x").unwrap();
        }
        for slot in ["slot01", "slot02", "slot03"] {
            fs::write(title_slots.join(format!("{slot}/data.sav")), b"s").unwrap();
            fs::write(title_slots.join(format!("{slot}/thumb.bmp")), b"b").unwrap();
        }

        let mut journal = WriteJournal::default();
        journal.record_write(title_one.join("save00.sav"));
        journal.record_write(title_one.join("thumb00.bmp"));
        journal.record_write(title_digits.join("save.000"));
        journal.record_write(title_digits.join("save.001"));
        journal.record_write(title_noext.join("save00"));
        journal.record_write(title_noext.join("save01"));
        // slot01 promotes individually; slot02 only writes data.sav (stays kept_files) while
        // slot03 is untouched -> upward merge must still evaluate and promote `TitleSlots`.
        journal.record_write(title_slots.join("slot01/data.sav"));
        journal.record_write(title_slots.join("slot01/thumb.bmp"));
        journal.record_write(title_slots.join("slot02/data.sav"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        let dir_paths: Vec<(&str, SaveEntryKind)> = obs
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.kind))
            .collect();
        assert_eq!(
            dir_paths,
            vec![
                ("TitleDigits", SaveEntryKind::Directory),
                ("TitleNoExt", SaveEntryKind::Directory),
                ("TitleOne", SaveEntryKind::Directory),
                ("TitleSlots", SaveEntryKind::Directory),
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn counterexamples_protect_unpacked_assets_databases_drive_c_and_shared_roots() {
        let root = unique_dir("counterexamples");
        let game = root.join("game");
        let drive_c = root.join("drive_c");

        // C1: `GameDir/data/` writes 2 files alongside unpacked `.png` CGs & untouched `data/cg/`.
        let data_dir = game.join("data");
        fs::create_dir_all(data_dir.join("cg")).unwrap();
        fs::write(data_dir.join("config.ini"), b"a=1").unwrap();
        fs::write(data_dir.join("global.dat"), b"g").unwrap();
        fs::write(data_dir.join("cg/01.png"), b"png").unwrap();

        // C2: `GameDir/www/data/` writes 1 `.json` alongside 20 `.json` database files.
        let www_data = game.join("www/data");
        fs::create_dir_all(&www_data).unwrap();
        for i in 0..20 {
            fs::write(www_data.join(format!("Map{i:03}.json")), b"{}").unwrap();
        }
        fs::write(www_data.join("user.json"), b"{}").unwrap();

        // C4: `Documents/SaveData/` at min_dir_depth with untouched sibling `GameB`.
        let doc_saves_a = drive_c.join("users/player/Documents/SaveData/GameA");
        let doc_saves_b = drive_c.join("users/player/Documents/SaveData/GameB");
        fs::create_dir_all(&doc_saves_a).unwrap();
        fs::create_dir_all(&doc_saves_b).unwrap();
        fs::write(doc_saves_a.join("slot01.dat"), b"a").unwrap();
        fs::write(doc_saves_b.join("slot01.dat"), b"b").unwrap();

        // `Documents/My Games/` (depth 3) and `AppData/` (depth 2) are shared containers.
        let my_games = drive_c.join("users/player/Documents/My Games");
        fs::create_dir_all(&my_games).unwrap();
        fs::write(my_games.join("loose.dat"), b"m").unwrap();
        let appdata_root = drive_c.join("users/player/AppData");
        fs::create_dir_all(&appdata_root).unwrap();
        fs::write(appdata_root.join("loose.dat"), b"a").unwrap();

        // DriveCRoot (`C:\StudioX\Title\data`) gets the same strict protection as GameDir.
        let drive_c_data = drive_c.join("StudioX/Title/data");
        fs::create_dir_all(&drive_c_data).unwrap();
        fs::write(drive_c_data.join("config.ini"), b"a").unwrap();
        fs::write(drive_c_data.join("global.dat"), b"b").unwrap();
        fs::write(drive_c_data.join("sprite.png"), b"png").unwrap();

        // M6: Unwritten `.tjs` blocks `system/`, while active `.tjs` saves promote `TjsSaves/`.
        let system = game.join("system");
        let tjs_saves = game.join("TjsSaves");
        fs::create_dir_all(&system).unwrap();
        fs::create_dir_all(&tjs_saves).unwrap();
        fs::write(system.join("config.ini"), b"1").unwrap();
        fs::write(system.join("window.ini"), b"2").unwrap();
        fs::write(system.join("init.tjs"), b"script").unwrap();
        fs::write(tjs_saves.join("save01.tjs"), b"s1").unwrap();
        fs::write(tjs_saves.join("save02.tjs"), b"s2").unwrap();
        fs::write(tjs_saves.join("save03.tjs"), b"s3").unwrap();

        let mut journal = WriteJournal::default();
        journal.record_write(data_dir.join("config.ini"));
        journal.record_write(data_dir.join("global.dat"));
        journal.record_write(www_data.join("user.json"));
        journal.record_write(doc_saves_a.join("slot01.dat"));
        journal.record_write(my_games.join("loose.dat"));
        journal.record_write(appdata_root.join("loose.dat"));
        journal.record_write(drive_c_data.join("config.ini"));
        journal.record_write(drive_c_data.join("global.dat"));
        journal.record_write(system.join("config.ini"));
        journal.record_write(system.join("window.ini"));
        journal.record_write(tjs_saves.join("save01.tjs"));
        journal.record_write(tjs_saves.join("save02.tjs"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        let actual: Vec<(SaveAnchor, &str, SaveEntryKind)> = obs
            .entries
            .iter()
            .map(|e| (e.anchor, e.path.as_str(), e.kind))
            .collect();
        assert_eq!(
            actual,
            vec![
                (SaveAnchor::GameDir, "TjsSaves", SaveEntryKind::Directory),
                (SaveAnchor::GameDir, "data/config.ini", SaveEntryKind::File),
                (SaveAnchor::GameDir, "data/global.dat", SaveEntryKind::File),
                (
                    SaveAnchor::GameDir,
                    "system/config.ini",
                    SaveEntryKind::File
                ),
                (
                    SaveAnchor::GameDir,
                    "system/window.ini",
                    SaveEntryKind::File
                ),
                (
                    SaveAnchor::GameDir,
                    "www/data/user.json",
                    SaveEntryKind::File
                ),
                (
                    SaveAnchor::UserProfile,
                    "AppData/loose.dat",
                    SaveEntryKind::File,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/My Games/loose.dat",
                    SaveEntryKind::File,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/SaveData/GameA",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::DriveCRoot,
                    "StudioX/Title/data/config.ini",
                    SaveEntryKind::File,
                ),
                (
                    SaveAnchor::DriveCRoot,
                    "StudioX/Title/data/global.dat",
                    SaveEntryKind::File,
                ),
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn cold_start_shared_prefix_mkdir_chain_never_climbs_into_vendor_or_savedata_root() {
        let root = unique_dir("cold-start-vendor");
        let game = root.join("game");
        let drive_c = root.join("drive_c");
        fs::create_dir_all(&game).unwrap();

        let docs = drive_c.join("users/player/Documents");
        let roaming = drive_c.join("users/player/AppData/Roaming");
        let program_data = drive_c.join("ProgramData");

        // 1. Documents/VendorA/GameA/saves/slot01.sav (cold-start mkdir -p chain).
        let vendor_a_saves = docs.join("VendorA/GameA/saves");
        fs::create_dir_all(&vendor_a_saves).unwrap();
        fs::write(vendor_a_saves.join("slot01.sav"), b"a").unwrap();

        // 2. Documents/VendorB/GameB/{config.ini, saves/slot01.sav} -> merges to GameB, not VendorB.
        let vendor_b_game = docs.join("VendorB/GameB");
        fs::create_dir_all(vendor_b_game.join("saves")).unwrap();
        fs::write(vendor_b_game.join("config.ini"), b"cfg").unwrap();
        fs::write(vendor_b_game.join("saves/slot01.sav"), b"b").unwrap();

        // 3. Documents/VendorC/GameC/savedata/slot01/a.sav -> rolls up to savedata, not GameC/VendorC.
        let vendor_c_slot = docs.join("VendorC/GameC/savedata/slot01");
        fs::create_dir_all(&vendor_c_slot).unwrap();
        fs::write(vendor_c_slot.join("a.sav"), b"c").unwrap();

        // 4. Documents/SaveData/GameD/slot01.sav (cold start, no sibling game!) -> must stay GameD.
        let savedata_game = docs.join("SaveData/GameD");
        fs::create_dir_all(&savedata_game).unwrap();
        fs::write(savedata_game.join("slot01.sav"), b"d").unwrap();

        // 5. Documents/Publisher/Brand/GameE/saves/slot01.sav (deep mkdir -p chain).
        let deep_saves = docs.join("Publisher/Brand/GameE/saves");
        fs::create_dir_all(&deep_saves).unwrap();
        fs::write(deep_saves.join("slot01.sav"), b"e").unwrap();

        // 6. AppData/Roaming/VendorF/GameF/slot01.sav (cold-start VendorF + GameF).
        let roaming_game = roaming.join("VendorF/GameF");
        fs::create_dir_all(&roaming_game).unwrap();
        fs::write(roaming_game.join("slot01.sav"), b"f").unwrap();

        // 7. Documents/FlatGame/slot01.sav (single-level flat game dir).
        let flat_game = docs.join("FlatGame");
        fs::create_dir_all(&flat_game).unwrap();
        fs::write(flat_game.join("slot01.sav"), b"flat").unwrap();

        // 8. Documents/MultiSlotGame/{slot01,slot02}/a.sav -> multi-subdir evidence merges to MultiSlotGame.
        let multi_slot = docs.join("MultiSlotGame");
        fs::create_dir_all(multi_slot.join("slot01")).unwrap();
        fs::create_dir_all(multi_slot.join("slot02")).unwrap();
        fs::write(multi_slot.join("slot01/a.sav"), b"m1").unwrap();
        fs::write(multi_slot.join("slot02/a.sav"), b"m2").unwrap();

        // 9. ProgramData/VendorG/GameG/saves/slot01.sav (cold-start mkdir -p).
        let pdata_saves = program_data.join("VendorG/GameG/saves");
        fs::create_dir_all(&pdata_saves).unwrap();
        fs::write(pdata_saves.join("slot01.sav"), b"g").unwrap();

        // 10. DriveCRoot: C:\VendorH\GameH\saves\slot01.sav (cold-start mkdir -p).
        let drive_c_saves = drive_c.join("VendorH/GameH/saves");
        fs::create_dir_all(&drive_c_saves).unwrap();
        fs::write(drive_c_saves.join("slot01.sav"), b"h").unwrap();

        let mut journal = WriteJournal::default();
        for dir in [
            docs.join("VendorA"),
            docs.join("VendorA/GameA"),
            vendor_a_saves.clone(),
            docs.join("VendorB"),
            vendor_b_game.clone(),
            vendor_b_game.join("saves"),
            docs.join("VendorC"),
            docs.join("VendorC/GameC"),
            docs.join("VendorC/GameC/savedata"),
            vendor_c_slot.clone(),
            docs.join("SaveData"),
            savedata_game.clone(),
            docs.join("Publisher"),
            docs.join("Publisher/Brand"),
            docs.join("Publisher/Brand/GameE"),
            deep_saves.clone(),
            roaming.join("VendorF"),
            roaming_game.clone(),
            flat_game.clone(),
            multi_slot.clone(),
            multi_slot.join("slot01"),
            multi_slot.join("slot02"),
            program_data.join("VendorG"),
            program_data.join("VendorG/GameG"),
            pdata_saves.clone(),
            drive_c.join("VendorH"),
            drive_c.join("VendorH/GameH"),
            drive_c_saves.clone(),
        ] {
            journal.record_dir_created(dir);
        }
        journal.record_write(vendor_a_saves.join("slot01.sav"));
        journal.record_write(vendor_b_game.join("config.ini"));
        journal.record_write(vendor_b_game.join("saves/slot01.sav"));
        journal.record_write(vendor_c_slot.join("a.sav"));
        journal.record_write(savedata_game.join("slot01.sav"));
        journal.record_write(deep_saves.join("slot01.sav"));
        journal.record_write(roaming_game.join("slot01.sav"));
        journal.record_write(flat_game.join("slot01.sav"));
        journal.record_write(multi_slot.join("slot01/a.sav"));
        journal.record_write(multi_slot.join("slot02/a.sav"));
        journal.record_write(pdata_saves.join("slot01.sav"));
        journal.record_write(drive_c_saves.join("slot01.sav"));

        let ctx = SaveTrackingContext::new(Some(game), drive_c, None, vec![]);
        let obs = settle_files_and_raw_registry(&journal, &ctx, None);

        let actual: Vec<(SaveAnchor, &str, SaveEntryKind)> = obs
            .entries
            .iter()
            .map(|e| (e.anchor, e.path.as_str(), e.kind))
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    SaveAnchor::UserProfile,
                    "AppData/Roaming/VendorF/GameF",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/FlatGame",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/MultiSlotGame",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/Publisher/Brand/GameE/saves",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/SaveData/GameD",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/VendorA/GameA/saves",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/VendorB/GameB",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::UserProfile,
                    "Documents/VendorC/GameC/savedata",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::ProgramData,
                    "VendorG/GameG/saves",
                    SaveEntryKind::Directory,
                ),
                (
                    SaveAnchor::DriveCRoot,
                    "VendorH/GameH/saves",
                    SaveEntryKind::Directory,
                ),
            ]
        );
        let _ = fs::remove_dir_all(root);
    }
}
