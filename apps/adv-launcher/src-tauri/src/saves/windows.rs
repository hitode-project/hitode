//! Native Windows save roots and device-local approval of portable locations.
//! A synchronized profile describes a layout. Only local observations or
//! player choices grant access to a location (HOST-SAVE-13).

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
    FOLDERID_RoamingAppData, FOLDERID_SavedGames, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

pub(crate) use registry::{NativeRegistry, logical_key};
pub(crate) const NEEDS_CONFIRMATION: &str = "save_location_confirmation_required";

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
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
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
        self.registry_hints.retain(|k| !ci_eq(k, &key));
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

    pub(crate) fn require(
        &mut self,
        data: &Path,
        game: &str,
        anchor: Anchor,
        path: &str,
        kind: LocationKind,
    ) -> Reply<()> {
        if sanitize_rel_path(path)? != path
            || is_unsafe_import_target(anchor, path)
            || !path.split('/').all(valid_component)
        {
            return Err("Invalid native save path".to_owned());
        }
        if self.allows(anchor, path, kind) {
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
        Err(NEEDS_CONFIRMATION.into())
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
        for key in &mut profile.registry_keys {
            key.enabled &= self
                .registry
                .iter()
                .any(|approved| ci_eq(approved, &key.path));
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

pub(crate) fn authorize_revision(
    roots: &save_sets::HostRoots<'_>,
    game: &str,
    revision: &save_sets::SaveRevision,
) -> Reply<()> {
    let mut local = Permissions::read(roots.data_dir, game)?;
    // Show all missing approvals together. The player should only need to
    // retry once, even if the save spans several folders and the registry.
    let mut pending = false;
    for group in &revision.groups {
        let hint = &group.hint;
        match local.require(roots.data_dir, game, hint.anchor, &hint.path, hint.kind) {
            Ok(()) => {}
            Err(error) if error == NEEDS_CONFIRMATION => pending = true,
            Err(error) => return Err(error),
        }
    }
    let reg = NativeRegistry {
        data: roots.data_dir,
        game,
    };
    let mut keys = std::collections::HashSet::new();
    for group in &revision.registry_groups {
        registry::validate_tree(&group.tree)?;
        match reg.approved(&group.hint_key) {
            Ok(path) => {
                if !keys.insert(path.to_lowercase()) {
                    return Err("Multiple saves have the same Windows registry key".into());
                }
            }
            Err(error) if error == NEEDS_CONFIRMATION => pending = true,
            Err(error) => return Err(error),
        }
    }
    if pending {
        return Err(NEEDS_CONFIRMATION.into());
    }
    let mut destinations = std::collections::HashSet::new();
    for group in &revision.groups {
        let hint = &group.hint;
        save_sets::validate_save_location(hint.anchor, &hint.path, hint.kind, roots)?;
        for file in &group.files {
            let path = save_sets::group_file_rel(group, file);
            local.require(roots.data_dir, game, hint.anchor, &path, LocationKind::File)?;
            let dest =
                resolve(hint.anchor, &path, roots.game_folder).ok_or("Invalid native save path")?;
            if !destinations.insert(dest.to_string_lossy().to_lowercase()) {
                return Err("Multiple saves have the same Windows destination".into());
            }
        }
    }
    Ok(())
}

pub(crate) fn authorize_removals(
    roots: &save_sets::HostRoots<'_>,
    game: &str,
    removed: &[(Anchor, String)],
) -> Reply<()> {
    let mut local = Permissions::read(roots.data_dir, game)?;
    for (anchor, path) in removed {
        local.require(roots.data_dir, game, *anchor, path, LocationKind::File)?;
    }
    Ok(())
}

/// Resolve the other games' permissions only once per observation, even
/// when many individual slots are saved at exit.
pub(crate) struct Ownership(Vec<String>);

fn physical_key(path: PathBuf) -> String {
    fs::canonicalize(&path)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase()
}

impl Ownership {
    pub(crate) fn others(
        data: &Path,
        game: &str,
        games: &[crate::library::LibraryGame],
    ) -> Reply<Self> {
        let mut occupied = Vec::new();
        for peer in games.iter().filter(|peer| peer.id != game) {
            for file in Permissions::read(data, &peer.id)?.files {
                if let Some(path) = resolve(file.anchor, &file.path, &peer.folder) {
                    occupied.push(physical_key(path));
                }
            }
        }
        Ok(Self(occupied))
    }

    pub(crate) fn check(&self, folder: &Path, anchor: Anchor, path: &str) -> Reply<()> {
        let target = physical_key(resolve(anchor, path, folder).ok_or("Unsafe save location")?);
        if self
            .0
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
