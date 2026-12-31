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

fn eligible_file(roots: &save_sets::HostRoots<'_>, anchor: Anchor, path: &str) -> bool {
    let Some(file) = resolve(anchor, path, roots.game_folder) else {
        return false;
    };
    fs::symlink_metadata(file).is_ok_and(|m| {
        m.is_file() && !reparse(&m) && m.len() > 0 && m.len() <= save_sets::MAX_BLOB_BYTES as u64
    })
}

// Never turn a single observed write into a grant for unobserved siblings,
// nested directories or another game's saves. Fall back to individual slots.
fn exclusive_dir(
    roots: &save_sets::HostRoots<'_>,
    anchor: Anchor,
    dir: &str,
    writes: &[&str],
) -> bool {
    let Some(host) = resolve(anchor, dir, roots.game_folder) else {
        return false;
    };
    let Ok(items) = fs::read_dir(host) else {
        return false;
    };
    let mut count = 0;
    for item in items {
        let Ok(item) = item else { return false };
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            return false;
        };
        let rel = format!("{dir}/{name}");
        if !writes.iter().any(|p| ci_eq(p, &rel)) || !eligible_file(roots, anchor, &rel) {
            return false;
        }
        count += 1;
        if count > writes.len() {
            return false;
        }
    }
    count == writes.len()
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
        if private_parent(anchor, dir)
            && !self
                .local
                .files
                .iter()
                .any(|f| f.anchor == anchor && ci_is_under(&f.path, dir))
            && (named || (has_slot && (suggested || files.len() > 1)))
            && exclusive_dir(self.roots, anchor, dir, files)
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
        if self.coverage != Coverage::Process || self.writes.len() > 64 {
            return;
        }
        let mut groups = BTreeMap::<(Anchor, &str), Vec<&str>>::new();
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
        if groups.is_empty() {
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
    }
}

#[cfg(test)]
mod tests;
