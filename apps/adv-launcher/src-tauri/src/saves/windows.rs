//! Windows resolves portable locations locally. Only a validated save transaction,
//! local observations or player choices can add tracking (HOST-SAVE-13).

pub(crate) mod journal;
mod registry;

use super::{
    Anchor, CandidateReason, LocationKind, Reply, SaveProfile, TrackSource, TrackedCandidate,
    TrackedRegistryKey, ci_eq, ci_is_under, is_ignored, sanitize_rel_path,
};
use crate::save_archive::{GroupHint, is_unsafe_import_target};
use crate::save_sets::{self, ResolvedPickedLocation};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Documents, FOLDERID_LocalAppData, FOLDERID_LocalAppDataLow, FOLDERID_ProgramData,
    FOLDERID_PublicDocuments, FOLDERID_RoamingAppData, FOLDERID_SavedGames, KF_FLAG_DONT_VERIFY,
    SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

pub(crate) use registry::{NativeRegistry, logical_key, registry_exists};

/// An empty prefix identifies a native host. Explicit Wine roots remain
/// usable by import tools and the portable save-set tests on Windows.
pub(crate) fn native(drive_c: &Path) -> bool {
    drive_c.as_os_str().is_empty()
}

pub(crate) fn reparse(meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(crate) fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut text = std::ptr::null_mut();
    // SAFETY: id and the out pointer live for the call. Shell allocates a
    // NUL-terminated path for the current user, released even on failure.
    unsafe {
        let hr = SHGetKnownFolderPath(
            id,
            KF_FLAG_DONT_VERIFY as u32,
            std::ptr::null_mut(),
            &mut text,
        );
        let path = if hr >= 0 && !text.is_null() {
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            Some(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(text, len),
            )))
        } else {
            None
        };
        CoTaskMemFree(text.cast());
        path
    }
}

const FOLDERS: &[(Anchor, &str, GUID)] = &[
    (
        Anchor::UserProfile,
        "AppData/Roaming",
        FOLDERID_RoamingAppData,
    ),
    (Anchor::UserProfile, "AppData/Local", FOLDERID_LocalAppData),
    (
        Anchor::UserProfile,
        "AppData/LocalLow",
        FOLDERID_LocalAppDataLow,
    ),
    (Anchor::UserProfile, "Documents", FOLDERID_Documents),
    (
        Anchor::UserProfile,
        "Public/Documents",
        FOLDERID_PublicDocuments,
    ),
    (Anchor::UserProfile, "Saved Games", FOLDERID_SavedGames),
    (Anchor::ProgramData, "", FOLDERID_ProgramData),
];

fn valid_component(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with(['.', ' '])
        || part.contains([':', '/', '\\', '<', '>', '|', '?', '*', '"'])
        || part.chars().any(char::is_control)
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

/// Missing suffixes can be created by a restore. Other lookup failures
/// (including a locked or inaccessible parent) must never mean "empty".
fn beneath(root: &Path, rel: &str) -> Option<PathBuf> {
    if !root.is_absolute() || rel.is_empty() {
        return None;
    }
    let mut host = root.to_path_buf();
    for part in std::iter::once(None).chain(rel.split('/').map(Some)) {
        if let Some(name) = part {
            if !valid_component(name) {
                return None;
            }
            host.push(name);
        }
        match fs::symlink_metadata(&host) {
            Ok(meta) if reparse(&meta) => return None,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(host)
}

fn relative<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return Some(path);
    }
    if !path.get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
        return None;
    }
    path[prefix.len()..].strip_prefix('/')
}

pub(crate) fn resolve(anchor: Anchor, path: &str, game: &Path) -> Option<PathBuf> {
    if is_unsafe_import_target(anchor, path) {
        return None;
    }
    if anchor == Anchor::GameDir {
        return beneath(game, path);
    }
    for (kind, prefix, id) in FOLDERS {
        if *kind == anchor
            && let Some(rest) = relative(path, prefix)
        {
            return beneath(&known_folder(id)?, rest);
        }
    }
    None
}

/// Keep parents open without delete sharing so a rename cannot redirect
/// enumeration. Inspect the reparse point itself, never its destination.
fn preview_handle(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if reparse(&file.metadata()?) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

pub(super) fn preview_existing(path: &Path) -> Option<super::ExistingSaves> {
    let mut parents = Vec::new();
    for part in path
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if part.file_name().is_some() {
            parents.push(preview_handle(part).ok()?);
        }
    }
    let target = preview_handle(path).ok()?;
    let meta = target.metadata().ok()?;
    let mut result = super::ExistingSaves::default();
    if meta.is_file() {
        result.existing_files = 1;
        result.existing_bytes = meta.len();
    } else if meta.is_dir() {
        // Charge every entry, including empty directories and failed lookups.
        let mut remaining = 512;
        count_existing(path, 8, &mut remaining, &mut result).ok()?;
    }
    Some(result)
}

fn count_existing(
    dir: &Path,
    depth: usize,
    remaining: &mut usize,
    result: &mut super::ExistingSaves,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        if *remaining == 0 {
            result.existing_truncated = true;
            break;
        }
        *remaining -= 1;
        let Ok((entry, meta)) = entry.and_then(|e| e.metadata().map(|m| (e, m))) else {
            result.existing_truncated = true;
            continue;
        };
        if reparse(&meta) {
            continue;
        }
        if meta.is_file() {
            result.existing_files += 1;
            result.existing_bytes = result.existing_bytes.saturating_add(meta.len());
        } else if meta.is_dir() {
            let path = entry.path();
            if depth == 1 || *remaining == 0 {
                result.existing_truncated = true;
            } else if let Ok(_guard) = preview_handle(&path) {
                if count_existing(&path, depth - 1, remaining, result).is_err() {
                    result.existing_truncated = true;
                }
            } else {
                result.existing_truncated = true;
            }
        }
    }
    Ok(())
}

pub(crate) fn picked(target: &Path, kind: LocationKind) -> Reply<ResolvedPickedLocation> {
    for (anchor, prefix, id) in FOLDERS {
        if let Some(root) = known_folder(id)
            && let Some(rel) = save_sets::rel_under_root(target, &root)
            && beneath(&root, &rel).is_some()
        {
            let path = if prefix.is_empty() {
                rel
            } else {
                format!("{prefix}/{rel}")
            };
            return Ok(ResolvedPickedLocation {
                anchor: *anchor,
                path: sanitize_rel_path(&path)?,
                kind,
            });
        }
    }
    Err("Choose a game-specific location in the game folder, AppData, Documents, Saved Games or ProgramData".to_owned())
}

/// This file is never included in a save archive, profile or device head.
/// In particular a remote "manual" entry cannot give itself permission.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Permissions {
    files: Vec<GroupHint>,
    registry: Vec<String>,
    hints: Vec<GroupHint>,
    registry_hints: Vec<String>,
    #[serde(default)]
    journal: Vec<TrackedCandidate>,
    #[serde(default)]
    pub(super) discovery: Option<journal::Coverage>,
}

/// Compare projected local profiles, ignoring changes to timestamps or evidence.
pub(crate) fn needs_review(before: &SaveProfile, after: &SaveProfile) -> bool {
    !after.locations.iter().any(|loc| loc.enabled)
        && !after.registry_keys.iter().any(|key| key.enabled)
        && (after.candidates.iter().any(|item| {
            !before.candidates.iter().any(|old| {
                old.anchor == item.anchor && old.kind == item.kind && ci_eq(&old.path, &item.path)
            })
        }) || after.registry_keys.iter().any(|item| {
            !before
                .registry_keys
                .iter()
                .any(|old| ci_eq(&old.path, &item.path))
        }))
}

impl Permissions {
    fn path(data: &Path, game: &str) -> Reply<PathBuf> {
        Ok(super::profile_path(data, game)
            .map_err(|e| e.to_string())?
            .with_file_name("windows-saves.json"))
    }

    pub(crate) fn read(data: &Path, game: &str) -> Reply<Self> {
        match fs::read(Self::path(data, game)?) {
            Ok(bytes) => {
                let mut local: Self = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                local.prune_journal();
                Ok(local)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Keep rollback scopes intact until an interrupted transaction finishes.
    pub(crate) fn editable(data: &Path, game: &str) -> Reply<Self> {
        if save_sets::load_pending_tx(data, game).is_some() {
            return Err("save_tx_pending".into());
        }
        Self::read(data, game)
    }

    pub(crate) fn write(&self, data: &Path, game: &str) -> Reply<()> {
        save_sets::write_json_atomic(&Self::path(data, game)?, self).map_err(|e| e.to_string())
    }

    pub(crate) fn set_file(&mut self, anchor: Anchor, path: &str, kind: Option<LocationKind>) {
        self.files
            .retain(|f| f.anchor != anchor || !ci_is_under(&f.path, path));
        self.journal
            .retain(|f| f.anchor != anchor || !ci_is_under(&f.path, path));
        self.hints
            .retain(|f| f.anchor != anchor || !ci_is_under(&f.path, path));
        if let Some(kind) = kind {
            self.files.push(GroupHint {
                anchor,
                path: path.to_owned(),
                kind,
            });
        }
    }

    pub(crate) fn set_registry(&mut self, key: &str, enabled: bool) -> Reply<()> {
        let key = logical_key(key)?;
        self.registry.retain(|k| !ci_eq(k, &key));
        self.registry_hints.retain(|k| {
            if enabled {
                !super::reg_keys_overlap(k, &key)
            } else {
                !ci_eq(k, &key)
            }
        });
        if enabled {
            self.registry.push(key);
        }
        Ok(())
    }

    fn allows(&self, anchor: Anchor, path: &str, kind: LocationKind) -> bool {
        self.files.iter().any(|f| {
            f.anchor == anchor
                && ((ci_eq(path, &f.path) && f.kind == kind)
                    || (f.kind == LocationKind::Directory
                        && !ci_eq(path, &f.path)
                        && ci_is_under(path, &f.path)))
        })
    }

    fn checked_access(&self, anchor: Anchor, path: &str, kind: LocationKind) -> Reply<bool> {
        if sanitize_rel_path(path)? != path
            || is_unsafe_import_target(anchor, path)
            || !path.split('/').all(valid_component)
        {
            return Err("Invalid native save path".to_owned());
        }
        Ok(self.allows(anchor, path, kind))
    }

    pub(crate) fn require(
        &mut self,
        data: &Path,
        game: &str,
        anchor: Anchor,
        path: &str,
        kind: LocationKind,
    ) -> Reply<()> {
        if self.checked_access(anchor, path, kind)? {
            return Ok(());
        }
        let hint = GroupHint {
            anchor,
            kind,
            path: path.to_owned(),
        };
        if self.hints.len() < 64 && !self.hints.contains(&hint) {
            self.hints.push(hint);
            self.write(data, game)?;
        }
        Err("save_location_unavailable: Windows save path is not tracked".into())
    }

    /// A game copy must not contain any files which are already approved,
    /// awaiting a decision, or only known from the local journal.
    pub(crate) fn private_game_paths(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .chain(&self.hints)
            .map(|hint| (hint.anchor, hint.path.as_str()))
            .chain(
                self.journal
                    .iter()
                    .map(|hint| (hint.anchor, hint.path.as_str())),
            )
            .filter_map(|(anchor, path)| (anchor == Anchor::GameDir).then_some(path))
    }

    /// Project a portable profile into this device's UI without probing
    /// unapproved paths or changing the stored cross-device profile.
    pub(crate) fn show_hints(self, profile: &mut SaveProfile) {
        let mut pending = Vec::new();
        profile.locations.retain(|loc| {
            if self.allows(loc.anchor, &loc.path, loc.kind) {
                return true;
            }
            pending.push(GroupHint {
                anchor: loc.anchor,
                path: loc.path.clone(),
                kind: loc.kind,
            });
            false
        });
        profile
            .candidates
            .retain(|item| !self.allows(item.anchor, &item.path, item.kind));
        for key in &mut profile.registry_keys {
            key.enabled &= logical_key(&key.path)
                .is_ok_and(|path| self.registry.iter().any(|approved| ci_eq(approved, &path)));
        }
        for hint in pending.into_iter().chain(self.hints) {
            if !is_ignored(profile, hint.anchor, &hint.path)
                && !profile
                    .candidates
                    .iter()
                    .any(|c| c.anchor == hint.anchor && ci_eq(&c.path, &hint.path))
            {
                profile.candidates.push(TrackedCandidate {
                    anchor: hint.anchor,
                    path: hint.path,
                    kind: hint.kind,
                    reason: CandidateReason::StaticProbe,
                    last_seen_at: 0,
                });
            }
        }
        // This projection is returned to the local UI, never to a peer.
        for hint in self.journal {
            if is_ignored(profile, hint.anchor, &hint.path) {
                continue;
            }
            if let Some(existing) = profile
                .candidates
                .iter_mut()
                .find(|entry| entry.anchor == hint.anchor && ci_eq(&entry.path, &hint.path))
            {
                if hint.reason == CandidateReason::GameWrite && existing.kind == hint.kind {
                    existing.reason = hint.reason;
                }
            } else {
                profile.candidates.push(hint);
            }
        }
        profile
            .candidates
            .sort_by_key(|hint| hint.reason != CandidateReason::GameWrite);
        for path in self.registry_hints {
            if !profile.registry_keys.iter().any(|r| ci_eq(&r.path, &path)) {
                profile.registry_keys.push(TrackedRegistryKey {
                    path,
                    enabled: false,
                    source: TrackSource::Auto,
                    shared_conflict: false,
                    last_seen_at: 0,
                });
            }
        }
    }
}

// Backup reads require access before staging. Until the intent is durable,
// undo temporary grants on any error, including a failed CAS verification.
pub(crate) struct PendingPermissions {
    path: PathBuf,
    original: Option<Vec<u8>>,
    committed: bool,
}

impl PendingPermissions {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PendingPermissions {
    fn drop(&mut self) {
        if !self.committed {
            let restored = match &self.original {
                Some(old) => save_sets::write_atomic_fsync(&self.path, old),
                None => fs::remove_file(&self.path),
            };
            if let Err(error) = restored {
                log::error!("Cannot restore Windows save permissions: {error}");
            }
        }
    }
}

fn check_registry_scope(
    local: &Permissions,
    profiles: &[&SaveProfile],
    revision: &save_sets::SaveRevision,
) -> Reply<()> {
    let mut roots = std::collections::BTreeSet::new();
    for raw in local
        .registry
        .iter()
        .chain(
            profiles
                .iter()
                .flat_map(|p| &p.registry_keys)
                .filter(|k| k.enabled && !k.shared_conflict)
                .map(|k| &k.path),
        )
        .chain(revision.registry_groups.iter().map(|g| &g.hint_key))
    {
        roots.insert(logical_key(raw)?.to_lowercase());
    }
    for root in &roots {
        if root
            .match_indices('\\')
            .any(|(i, _)| roots.contains(&root[..i]))
        {
            return Err("Overlapping Windows registry saves".into());
        }
    }
    Ok(())
}

/// Validate the entire revision before extending access for the backup and
/// install. Recovery can only reuse the original transaction's permissions.
pub(crate) fn authorize_revision(
    roots: &save_sets::HostRoots<'_>,
    game: &str,
    revision: &save_sets::SaveRevision,
    profiles: &[&SaveProfile],
) -> Reply<Option<PendingPermissions>> {
    let mut local = Permissions::read(roots.data_dir, game)?;
    // A legacy rollback can contain both a subtree and its complete parent.
    // Recovery still requires exact existing permissions on every key.
    if !profiles.is_empty() {
        check_registry_scope(&local, profiles, revision)?;
    }
    let mut changed = false;
    let mut destinations = std::collections::HashSet::new();
    let mut keys = Vec::<String>::new();
    for group in &revision.groups {
        let hint = &group.hint;
        let blocked = |path: &str| {
            profiles.iter().any(|profile| {
                is_ignored(profile, hint.anchor, path)
                    || profile.locations.iter().any(|loc| {
                        !loc.enabled && loc.anchor == hint.anchor && ci_is_under(path, &loc.path)
                    })
            })
        };
        if sanitize_rel_path(&hint.path)? != hint.path || blocked(&hint.path) {
            return Err("Invalid or ignored Windows save location".into());
        }
        save_sets::validate_save_location(hint.anchor, &hint.path, hint.kind, roots)?;
        if !local.allows(hint.anchor, &hint.path, hint.kind) {
            if profiles.is_empty() {
                return Err("Missing Windows save permission during recovery".into());
            }
            local.set_file(hint.anchor, &hint.path, Some(hint.kind));
            changed = true;
        }
        for file in &group.files {
            let path = save_sets::group_file_rel(group, file);
            if blocked(&path) || sanitize_rel_path(&path)? != path {
                return Err("Invalid or ignored Windows save file".into());
            }
            let dest =
                resolve(hint.anchor, &path, roots.game_folder).ok_or("Invalid native save path")?;
            if dest.is_dir() {
                return Err("Cannot replace a Windows save directory with a file".into());
            }
            if !destinations.insert(physical_key(dest)) {
                return Err("Multiple saves have the same Windows destination".into());
            }
        }
    }
    for group in &revision.registry_groups {
        registry::validate_tree(&group.tree)?;
        let key = logical_key(&group.hint_key)?;
        if keys.iter().any(|other| ci_eq(other, &key))
            || profiles.iter().any(|profile| {
                profile.registry_keys.iter().any(|other| {
                    (!other.enabled || other.shared_conflict)
                        && logical_key(&other.path)
                            .is_ok_and(|path| super::reg_keys_overlap(&path, &key))
                })
            })
        {
            return Err("Disabled or overlapping Windows registry save".into());
        }
        if !local.registry.iter().any(|k| ci_eq(k, &key)) {
            if profiles.is_empty() {
                return Err("Missing Windows registry permission during recovery".into());
            }
            registry_exists(&key)?;
            local.set_registry(&key, true)?;
            changed = true;
        }
        keys.push(key);
    }
    if changed {
        let ownership = Ownership::for_transaction(roots.data_dir, game)?;
        for group in &revision.groups {
            ownership.check(roots.game_folder, group.hint.anchor, &group.hint.path)?;
        }
        if ownership
            .registry
            .iter()
            .any(|k| keys.iter().any(|key| super::reg_keys_overlap(k, key)))
        {
            return Err("Another game already uses this registry location".into());
        }
        let path = Permissions::path(roots.data_dir, game)?;
        let original = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        local.write(roots.data_dir, game)?;
        return Ok(Some(PendingPermissions {
            path,
            original,
            committed: false,
        }));
    }
    Ok(None)
}

pub(crate) fn authorize_removals(
    roots: &save_sets::HostRoots<'_>,
    game: &str,
    removed: &[(Anchor, String)],
) -> Reply<()> {
    // A rejected preflight must not persist discovery hints.
    let local = Permissions::read(roots.data_dir, game)?;
    for (anchor, path) in removed {
        if !local.checked_access(*anchor, path, LocationKind::File)? {
            return Err("save_location_unavailable: Windows save path is not tracked".into());
        }
    }
    Ok(())
}

/// Resolve the other games' permissions only once per observation, even
/// when many individual slots are saved at exit.
#[derive(Default)]
pub(crate) struct Ownership {
    paths: Vec<String>,
    registry: Vec<String>,
}

fn physical_key(path: PathBuf) -> String {
    save_sets::canon_missing(&path)
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase()
}

impl Ownership {
    // Read the library without initiating startup migrations under the profile lock.
    fn for_transaction(data: &Path, game: &str) -> Reply<Self> {
        let bytes = match fs::read(data.join("library.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.to_string()),
        };
        let library: crate::library::Library =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Self::others(data, game, &library.games)
    }

    pub(crate) fn others(
        data: &Path,
        game: &str,
        games: &[crate::library::LibraryGame],
    ) -> Reply<Self> {
        let mut occupied = Self::default();
        for peer in games.iter().filter(|peer| peer.id != game) {
            let permissions = Permissions::read(data, &peer.id)?;
            occupied.registry.extend(permissions.registry);
            for file in permissions.files {
                if let Some(path) = resolve(file.anchor, &file.path, &peer.folder) {
                    occupied.paths.push(physical_key(path));
                }
            }
        }
        Ok(occupied)
    }

    pub(crate) fn check(&self, folder: &Path, anchor: Anchor, path: &str) -> Reply<()> {
        let target = physical_key(resolve(anchor, path, folder).ok_or("Unsafe save location")?);
        if self
            .paths
            .iter()
            .any(|other| ci_is_under(&target, other) || ci_is_under(other, &target))
        {
            return Err("Another game already uses this Windows save location".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
