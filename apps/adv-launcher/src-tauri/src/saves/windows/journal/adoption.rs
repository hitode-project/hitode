//! Native save adoption uses only this session's process-attributed writes.
//! A portable hint may suggest grouping those files, never authorize another
//! file or a broader ancestor (HOST-SAVE-13, HOST-SAVE-15).
use super::*;
use crate::library::LibraryGame;
use crate::saves::{Observation, ObservationEntry};
use std::collections::BTreeMap;

fn slot_name(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.').unwrap_or((&lower, ""));
    !stem.is_empty()
        && (matches!(
            ext,
            "sav" | "save" | "rpgsave" | "rmmzsave" | "rvdata2" | "lsd" | "ksd" | "asd"
        ) || ((matches!(ext, "" | "dat" | "bin" | "json")
            || ext.bytes().all(|c| c.is_ascii_digit()))
            && (stem.starts_with("save")
                || stem.starts_with("slot")
                || matches!(stem, "persistent" | "systemsave" | "gamedata"))))
}

pub(super) fn private_parent(anchor: Anchor, path: &str) -> bool {
    let depth = path.split('/').count();
    match anchor {
        Anchor::GameDir => !path.is_empty(),
        Anchor::UserProfile => {
            let appdata = relative(path, "AppData").is_some();
            depth >= if appdata { 4 } else { 3 }
                || (depth == 2 && relative(path, "Saved Games").is_some())
        }
        Anchor::ProgramData => depth >= 2,
        _ => false,
    }
}

fn save_like_sibling(file: &str) -> bool {
    if file.is_empty() || file.starts_with('.') {
        return false;
    }
    let lower = file.to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.').unwrap_or((&lower, ""));
    if stem.is_empty() || matches!(lower.as_str(), "desktop.ini" | "thumbs.db") {
        return false;
    }
    matches!(
        ext,
        "" | "sav"
            | "save"
            | "rpgsave"
            | "rmmzsave"
            | "rvdata2"
            | "lsd"
            | "ksd"
            | "asd"
            | "dat"
            | "bin"
            | "json"
            | "ini"
            | "cfg"
            | "gdt"
            | "sdt"
            | "sav2"
    ) || ext.bytes().all(|c| c.is_ascii_digit())
        || (matches!(ext, "bmp" | "png" | "jpg")
            && (stem.starts_with("save")
                || stem.starts_with("slot")
                || stem.starts_with("thumb")
                || stem.starts_with("qsave")))
}

fn safe_auto_registry_vendor(key: &str) -> bool {
    let mut parts = key.split('\\');
    let (Some(hive), Some(software), Some(vendor), Some(_game)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !hive.eq_ignore_ascii_case("hkcu") || !software.eq_ignore_ascii_case("software") {
        return false;
    }
    !matches!(
        vendor.to_ascii_lowercase().as_str(),
        "nvidia"
            | "nvidia corporation"
            | "amd"
            | "ati"
            | "intel"
            | "khronos"
            | "vulkan"
            | "directx"
            | "valve"
            | "steam"
            | "discord"
            | "google"
            | "mozilla"
            | "adobe"
            | "apple"
            | "realtek"
            | "razer"
            | "logitech"
            | "corsair"
            | "steelseries"
            | "obs"
            | "obs-studio"
            | "reshade"
            | "specialk"
            | "rtss"
            | "rivatuner"
            | "msi"
            | "magpie"
            | "lunatranslator"
            | "hitode"
            | "org.hitode.launcher"
    )
}

fn eligible_file(roots: &save_sets::HostRoots<'_>, anchor: Anchor, path: &str) -> bool {
    let Some(file) = resolve(anchor, path, roots.game_folder) else {
        return false;
    };
    fs::symlink_metadata(file).is_ok_and(|m| {
        m.is_file() && !reparse(&m) && m.len() > 0 && m.len() <= save_sets::MAX_BLOB_BYTES as u64
    })
}

fn eligible_sibling(roots: &save_sets::HostRoots<'_>, anchor: Anchor, path: &str) -> bool {
    let Some(file) = resolve(anchor, path, roots.game_folder) else {
        return false;
    };
    fs::symlink_metadata(file)
        .is_ok_and(|m| m.is_file() && !reparse(&m) && m.len() <= save_sets::MAX_BLOB_BYTES as u64)
}

// Never turn a single observed write into a grant for mixed or non-save
// directories, nested subdirectories or another game's saves. Dedicated save
// folders may still hold prior save slots alongside this session's writes.
fn exclusive_dir(
    roots: &save_sets::HostRoots<'_>,
    profile: &SaveProfile,
    anchor: Anchor,
    dir: &str,
    writes: &[&str],
    allow_save_siblings: bool,
) -> bool {
    let Some(host) = resolve(anchor, dir, roots.game_folder) else {
        return false;
    };
    let Ok(items) = fs::read_dir(host) else {
        return false;
    };
    let mut seen_writes = 0;
    let mut total = 0;
    for item in items {
        let Ok(item) = item else { return false };
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            return false;
        };
        let rel = format!("{dir}/{name}");
        total += 1;
        if total > LIMIT {
            return false;
        }
        if writes.iter().any(|p| ci_eq(p, &rel)) {
            if !eligible_file(roots, anchor, &rel) {
                return false;
            }
            seen_writes += 1;
        } else if allow_save_siblings
            && save_like_sibling(&name)
            && !is_ignored(profile, anchor, &rel)
            && eligible_sibling(roots, anchor, &rel)
        {
            continue;
        } else {
            return false;
        }
    }
    seen_writes == writes.len()
}

struct Adoption<'a> {
    roots: &'a save_sets::HostRoots<'a>,
    ownership: Ownership,
    profile: &'a SaveProfile,
    local: &'a mut Permissions,
    observation: &'a mut Observation,
}

impl Adoption<'_> {
    fn accept(&mut self, anchor: Anchor, path: &str, kind: LocationKind, files: &[&str]) -> bool {
        if self.local.allows(anchor, path, kind)
            || self.profile.locations.iter().any(|loc| {
                loc.anchor == anchor
                    && ((ci_is_under(path, &loc.path)
                        && (!loc.enabled
                            || loc.shared_split
                            || (ci_eq(&loc.path, path) && loc.kind != kind)))
                        || (ci_is_under(&loc.path, path) && !ci_eq(&loc.path, path)))
            })
            || self
                .profile
                .ignored
                .iter()
                .any(|rule| rule.anchor == anchor && ci_is_under(&rule.path, path))
            || save_sets::validate_save_location(anchor, path, kind, self.roots).is_err()
            || self
                .ownership
                .check(self.roots.game_folder, anchor, path)
                .is_err()
        {
            return false;
        }
        self.local.set_file(anchor, path, Some(kind));
        self.observation.entries.push(ObservationEntry {
            anchor,
            path: path.into(),
            kind,
            observed_files: files.iter().map(|p| (*p).to_owned()).collect(),
        });
        true
    }

    fn group(&mut self, anchor: Anchor, dir: &str, files: &[&str]) {
        let named = is_known_save_dir_name(dir);
        let in_saved_games =
            anchor == Anchor::UserProfile && relative(dir, "Saved Games").is_some();
        let strong = |path: &str| slot_name(path.rsplit('/').next().unwrap_or(path));
        let has_slot = files.iter().any(|file| strong(file));
        let suggested = self.local.hints.iter().any(|hint| {
            hint.anchor == anchor && hint.kind == LocationKind::Directory && ci_eq(&hint.path, dir)
        }) || self.profile.locations.iter().any(|loc| {
            loc.enabled
                && loc.anchor == anchor
                && loc.kind == LocationKind::Directory
                && ci_eq(&loc.path, dir)
        });
        let dedicated_save_dir =
            named || in_saved_games || (anchor != Anchor::GameDir && private_parent(anchor, dir));
        if private_parent(anchor, dir)
            && !self
                .local
                .files
                .iter()
                .any(|f| f.anchor == anchor && ci_is_under(&f.path, dir))
            && (named || in_saved_games || (has_slot && (suggested || files.len() > 1)))
            && exclusive_dir(
                self.roots,
                self.profile,
                anchor,
                dir,
                files,
                dedicated_save_dir,
            )
            && self.accept(anchor, dir, LocationKind::Directory, files)
        {
            return;
        }
        for file in files {
            if strong(file) {
                self.accept(anchor, file, LocationKind::File, &[*file]);
            }
        }
    }

    fn adopt_registry(&mut self, observed: &BTreeSet<String>) {
        if observed.is_empty() || observed.len() > 16 {
            return;
        }
        let mut normalized: Vec<String> = observed
            .iter()
            .filter_map(|raw| logical_key(raw).ok())
            .filter(|key| safe_auto_registry_vendor(key))
            .collect();
        normalized.sort_by(|a, b| {
            a.split('\\')
                .count()
                .cmp(&b.split('\\').count())
                .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
        });
        let mut collapsed = Vec::<String>::new();
        for key in normalized {
            if collapsed
                .iter()
                .any(|existing| reg_keys_overlap(existing, &key))
            {
                continue;
            }
            collapsed.push(key);
        }
        for key in collapsed {
            if self
                .profile
                .registry_keys
                .iter()
                .any(|existing| reg_keys_overlap(&existing.path, &key))
                || self
                    .local
                    .registry
                    .iter()
                    .any(|existing| reg_keys_overlap(existing, &key))
                || self
                    .ownership
                    .registry
                    .iter()
                    .any(|existing| reg_keys_overlap(existing, &key))
            {
                continue;
            }
            if registry_exists(&key) != Ok(true) {
                continue;
            }
            if self.local.set_registry(&key, true).is_ok() {
                self.observation.registry_keys.push(key);
            }
        }
    }
}

impl Evidence {
    pub(crate) fn adopt(
        &self,
        roots: &save_sets::HostRoots<'_>,
        game: &str,
        games: &[LibraryGame],
        profile: &SaveProfile,
        local: &mut Permissions,
        observation: &mut Observation,
    ) {
        if self.coverage != Coverage::Process {
            return;
        }
        let mut groups = BTreeMap::<(Anchor, &str), Vec<&str>>::new();
        if self.writes.len() <= 64 {
            for (anchor, path) in &self.writes {
                let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
                if (*anchor != Anchor::GameDir
                    && save_sets::validate_portable_location(*anchor, parent).is_err())
                    || is_ignored(profile, *anchor, path)
                    || local.allows(*anchor, path, LocationKind::File)
                    || !eligible_file(roots, *anchor, path)
                {
                    continue;
                }
                groups.entry((*anchor, parent)).or_default().push(path);
            }
        }
        if groups.is_empty() && self.keys.is_empty() {
            return;
        }
        let Ok(ownership) = Ownership::others(roots.data_dir, game, games) else {
            return;
        };
        let mut adoption = Adoption {
            roots,
            ownership,
            profile,
            local,
            observation,
        };
        for ((anchor, dir), files) in groups {
            adoption.group(anchor, dir, &files);
        }
        adoption.adopt_registry(&self.keys);
    }
}

#[cfg(test)]
mod tests;
