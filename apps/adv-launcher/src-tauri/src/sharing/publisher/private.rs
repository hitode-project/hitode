//! Saves are exchanged only by Save Sync. A disabled or ignored location is
//! still private, as are locations claimed by another set in the same folder.
use super::{DENIED, LibraryGame, Reply, save_sets};
use crate::saves::{self, Anchor, SaveProfile};
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Default, PartialEq, Eq)]
pub(super) struct Exclusions(HashSet<String>);

fn existing<T: DeserializeOwned>(path: std::io::Result<std::path::PathBuf>) -> Reply<Option<T>> {
    match fs::read(path.map_err(|_| DENIED)?) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| DENIED.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(DENIED.into()),
    }
}

impl Exclusions {
    pub fn load(data: &Path, game: &LibraryGame, library: &[LibraryGame]) -> Reply<Self> {
        let mut excluded = Self::default();
        // Keep the lock local to the snapshot. Never hold up an exit backup
        // while walking a library tree or serving a network transfer.
        let _guard = saves::lock_profiles();
        for entry in library {
            if entry.folder != game.folder {
                if let Ok(path) = entry.folder.strip_prefix(&game.folder) {
                    excluded
                        .0
                        .insert(path.to_string_lossy().replace('\\', "/").to_lowercase());
                }
                continue;
            }
            let local = saves::windows::Permissions::read(data, &entry.id).map_err(|_| DENIED)?;
            for path in local.private_game_paths() {
                excluded.0.insert(
                    saves::sanitize_rel_path(path)
                        .map_err(|_| DENIED)?
                        .to_lowercase(),
                );
            }
            if let Some(profile) = existing(saves::profile_path(data, &entry.id))? {
                excluded.add(profile)?;
            }
            if let Some(index) =
                existing::<save_sets::GameSaveSets>(save_sets::game_sets_path(data, &entry.id))?
            {
                for id in &index.set_ids {
                    let meta = save_sets::load_set_meta(data, id).ok_or(DENIED)?;
                    excluded.add(meta.profile)?;
                }
            }
        }
        Ok(excluded)
    }

    fn add(&mut self, profile: SaveProfile) -> Reply<()> {
        let locations = profile
            .locations
            .iter()
            .map(|l| (l.anchor, &l.path))
            .chain(profile.ignored.iter().map(|l| (l.anchor, &l.path)))
            .chain(profile.candidates.iter().map(|l| (l.anchor, &l.path)));
        for (anchor, path) in locations {
            if anchor == Anchor::GameDir {
                let clean = saves::sanitize_rel_path(path).map_err(|_| DENIED)?;
                self.0.insert(clean.to_lowercase());
            }
        }
        Ok(())
    }

    /// Called before descent, so omitting a directory also omits its children.
    pub fn contains(&self, path: &str, name: &str, directory: bool) -> bool {
        if self.0.contains(&path.to_lowercase()) {
            return true;
        }
        let name = name.to_ascii_lowercase();
        if directory {
            return saves::is_known_save_dir_name(&name)
                || matches!(
                    name.as_str(),
                    "screenshots"
                        | "logs"
                        | "crashdumps"
                        | "__macosx"
                        | "$recycle.bin"
                        | "system volume information"
                );
        }
        matches!(
            name.as_str(),
            "desktop.ini"
                | "thumbs.db"
                | "library.json"
                | "windows-saves.json"
                | "save-profile.json"
                | "library-shares.json"
                | "save.dat"
                | "global.sav"
                | "savedata.dat"
        ) || name.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "sav"
                    | "save"
                    | "bak"
                    | "log"
                    | "dmp"
                    | "pem"
                    | "pfx"
                    | "p12"
                    | "key"
                    | "lnk"
                    | "url"
                    | "tmp"
                    | "hitode"
            )
        })
    }
}
