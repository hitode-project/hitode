//! Shared launcher game library and executable discovery.
pub(crate) mod play_history;
pub(crate) mod unlinked;

use crate::metadata::Work;
use chrono::{Duration, Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
    time::UNIX_EPOCH,
};
use tauri::Manager;
use tauri::{AppHandle, State};
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;

type Store<'a> = State<'a, Mutex<Library>>;
type Reply<T> = Result<T, String>;
fn reply<T>(result: io::Result<T>) -> Reply<T> {
    result.map_err(|e| e.to_string())
}
const MONTH: u64 = 30 * 24 * 60 * 60 * 1000;
pub fn now() -> u64 {
    UNIX_EPOCH.elapsed().unwrap().as_millis() as u64
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryGame {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub vndb: Option<crate::metadata::Novel>,
    /// The same work at other sources, or all there is without a VNDB entry.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::metadata::known_works"
    )]
    pub works: Vec<Work>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_cover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immersive_cover: Option<String>,
    pub folder: PathBuf,
    pub exe: String,
    pub codepage: u32,
    pub added_at: u64,
    pub last_played: Option<u64>,
    pub play_seconds: u64,
    pub favorite: bool,
    pub nsfw: bool,
    pub sessions: Vec<PlaySession>,
    #[serde(default)]
    pub daily: BTreeMap<String, u64>,
    #[serde(default)]
    pub last_run: Option<LastRun>,
    #[serde(skip_deserializing)]
    pub offline: Option<Offline>,
    /// The files are on a removable volume, a network share or a server.
    #[serde(skip_deserializing)]
    pub external: bool,
    /// Until its setup has run: the setup program on the game's first disc,
    /// as a DOS path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// The host folder `C:\Program Files` shows for this game: where its
    /// setup installed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_files: Option<PathBuf>,
}
#[cfg(any(
    test,
    windows,
    target_os = "macos",
    target_os = "android",
    target_os = "ios"
))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaytimeSegment {
    pub ended: u64,
    pub seconds: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaySession {
    ended: u64,
    seconds: u32,
    #[serde(skip)]
    #[cfg_attr(
        not(any(test, target_os = "macos", target_os = "android", target_os = "ios")),
        allow(dead_code)
    )]
    session_gen: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LastRun {
    pub ended: u64,
    #[serde(default, deserialize_with = "deserialize_summary_lossy")]
    pub summary: Option<adv_report::RunSummary>,
    pub error: Option<String>,
}

fn deserialize_summary_lossy<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<adv_report::RunSummary>, D::Error> {
    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}
type Offline = &'static str;
/// Play history and metadata preserved after a game is removed from the active
/// library, so play statistics, cached covers, save labels, and seamless
/// re-import reconnection survive deletion of local game files.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayRecord {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub vndb: Option<crate::metadata::Novel>,
    /// The same work at other sources, or all there is without a VNDB entry.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::metadata::known_works"
    )]
    pub works: Vec<Work>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_cover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immersive_cover: Option<String>,
    pub exe: String,
    pub codepage: u32,
    pub last_played: Option<u64>,
    pub play_seconds: u64,
    pub favorite: bool,
    pub nsfw: bool,
    #[serde(default)]
    pub sessions: Vec<PlaySession>,
    #[serde(default)]
    pub daily: BTreeMap<String, u64>,
    pub archived_at: u64,
}
impl PlayRecord {
    fn from_game(game: &LibraryGame, archived_at: u64) -> Self {
        Self {
            id: game.id.clone(),
            title: game.title.clone(),
            vndb: game.vndb.clone(),
            works: game.works.clone(),
            custom_cover: game.custom_cover.clone(),
            immersive_cover: game.immersive_cover.clone(),
            exe: game.exe.clone(),
            codepage: game.codepage,
            last_played: game.last_played,
            play_seconds: game.play_seconds,
            favorite: game.favorite,
            nsfw: game.nsfw,
            sessions: game.sessions.clone(),
            daily: game.daily.clone(),
            archived_at,
        }
    }
}
#[derive(Serialize, Deserialize)]
pub struct Library {
    version: u32,
    #[serde(default = "tracking_default")]
    pub(crate) track_play_time: bool,
    pub(crate) games: Vec<LibraryGame>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) records: Vec<PlayRecord>,
    #[serde(skip)]
    path: PathBuf,
}
pub(crate) fn present_game(mut game: LibraryGame) -> LibraryGame {
    if game.folder.as_os_str().is_empty() {
        game.offline = Some("unlinked");
    }
    game.custom_cover = game.custom_cover.as_deref().map(crate::covers::url_for);
    game.immersive_cover = game.immersive_cover.as_deref().map(crate::covers::url_for);
    if let Some(vndb) = &mut game.vndb
        && let Some(cover) = &mut vndb.cover
    {
        *cover = crate::covers::url_for(cover);
    }
    present_works(&mut game.works);
    game
}
pub(crate) fn present_record(mut record: PlayRecord) -> PlayRecord {
    record.custom_cover = record.custom_cover.as_deref().map(crate::covers::url_for);
    record.immersive_cover = record
        .immersive_cover
        .as_deref()
        .map(crate::covers::url_for);
    if let Some(vndb) = &mut record.vndb
        && let Some(cover) = &mut vndb.cover
    {
        *cover = crate::covers::url_for(cover);
    }
    present_works(&mut record.works);
    record
}

fn present_works(works: &mut [Work]) {
    for work in works {
        if let Some(cover) = &mut work.cover {
            *cover = crate::covers::url_for(cover);
        }
        if let Some(banner) = &mut work.banner {
            *banner = crate::covers::url_for(banner);
        }
    }
}

/// The stored cover names an entry refers to (main covers, banners, and immersive art).
fn stored_covers<'a>(
    vndb: &'a Option<crate::metadata::Novel>,
    works: &'a [Work],
    custom: &'a Option<String>,
    immersive: &'a Option<String>,
) -> impl Iterator<Item = &'a str> {
    vndb.iter()
        .filter_map(|vndb| vndb.cover.as_deref())
        .chain(
            works
                .iter()
                .flat_map(|work| [work.cover.as_deref(), work.banner.as_deref()])
                .flatten(),
        )
        .chain(custom.as_deref())
        .chain(immersive.as_deref())
}

impl LibraryGame {
    pub(crate) fn has_cover(&self) -> bool {
        self.custom_cover.is_some()
            || self.vndb.as_ref().is_some_and(|v| v.cover.is_some())
            || self.works.iter().any(|w| w.cover.is_some())
    }

    /// True when the active default cover is already wider than 1.2:1, so
    /// Immersive mode should keep it instead of substituting a scraped banner.
    pub(crate) fn has_wide_cover(&self, data_dir: &Path) -> bool {
        let active = self
            .custom_cover
            .as_deref()
            .or_else(|| self.vndb.as_ref().and_then(|v| v.cover.as_deref()))
            .or_else(|| self.works.iter().find_map(|w| w.cover.as_deref()));
        active.is_some_and(|name| crate::covers::is_wide_file(data_dir, name))
    }
}

fn normalize_vndb_cover(vndb: &mut Option<crate::metadata::Novel>) {
    if let Some(vndb) = vndb
        && let Some(cover) = &mut vndb.cover
    {
        *cover = crate::covers::normalize_stored(cover);
    }
}

fn normalize_game(game: &mut LibraryGame) {
    normalize_vndb_cover(&mut game.vndb);
    for work in &mut game.works {
        if let Some(cover) = &mut work.cover {
            *cover = crate::covers::normalize_stored(cover);
        }
        if let Some(banner) = &mut work.banner {
            *banner = crate::covers::normalize_stored(banner);
        }
    }
    game.custom_cover = game
        .custom_cover
        .as_deref()
        .map(crate::covers::normalize_stored)
        .filter(|name| crate::covers::valid_name(name));
    game.immersive_cover = game
        .immersive_cover
        .as_deref()
        .map(crate::covers::normalize_stored)
        .filter(|name| crate::covers::valid_name(name));
}

fn migrate_vndb_cover(dir: &Path, vndb: &mut Option<crate::metadata::Novel>) -> bool {
    let Some(vndb) = vndb else {
        return false;
    };
    let Some(cover) = &mut vndb.cover else {
        return false;
    };
    if let Some(file) = crate::covers::migrate_data_uri(dir, &vndb.id, cover) {
        *cover = file;
        true
    } else {
        let normalized = crate::covers::normalize_stored(cover);
        if normalized != *cover {
            *cover = normalized;
            true
        } else {
            false
        }
    }
}

/// One entry per source; the newest answer wins and keeps cached artwork.
fn merge(works: &mut Vec<Work>, mut work: Work) {
    if let Some(old) = works.iter_mut().find(|old| old.source == work.source) {
        if old.id == work.id {
            if work.cover.is_none() {
                work.cover = old.cover.take();
            }
            if work.banner.is_none() {
                work.banner = old.banner.take();
            }
        }
        *old = work;
    } else {
        works.push(work);
    }
}

fn normalized_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_lowercase())
}

fn record_matches_name(record: &PlayRecord, candidates: &[String]) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let mut names = Vec::new();
    if let Some(name) = normalized_name(&record.title) {
        names.push(name);
    }
    if let Some(vndb) = &record.vndb {
        if let Some(name) = normalized_name(&vndb.title) {
            names.push(name);
        }
        if let Some(alt) = vndb.alttitle.as_deref().and_then(normalized_name) {
            names.push(alt);
        }
        for alias in &vndb.aliases {
            if let Some(name) = normalized_name(alias) {
                names.push(name);
            }
        }
    }
    names.extend(
        record
            .works
            .iter()
            .flat_map(Work::titles)
            .filter_map(normalized_name),
    );
    candidates.iter().any(|c| names.iter().any(|n| n == c))
}

fn valid_import_id(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn rewrite_prefix(path: &Path, old_a: &Path, old_b: &Path, new_base: &Path) -> Option<PathBuf> {
    let rest = path
        .strip_prefix(old_a)
        .or_else(|_| path.strip_prefix(old_b))
        .ok()?;
    Some(if rest.as_os_str().is_empty() {
        new_base.to_path_buf()
    } else {
        new_base.join(rest)
    })
}

/// Return the iOS app's managed-import root from a saved absolute container path.
#[cfg(any(target_os = "ios", test))]
fn ios_imports_prefix(path: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let components: Vec<_> = path.components().collect();
    if !matches!(components.first(), Some(Component::RootDir))
        || components
            .iter()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    for (index, window) in components.windows(8).enumerate() {
        let normal = |offset: usize, expected: &str| matches!(window[offset], Component::Normal(value) if value == expected);
        let container_id = matches!(window[3], Component::Normal(value) if !value.is_empty());
        if normal(0, "Containers")
            && normal(1, "Data")
            && normal(2, "Application")
            && container_id
            && normal(4, "Library")
            && normal(5, "Application Support")
            && normal(6, "org.hitode.launcher")
            && normal(7, "imports")
        {
            let mut prefix = PathBuf::new();
            for component in &components[..index + 8] {
                prefix.push(component.as_os_str());
            }
            return Some(prefix);
        }
    }
    None
}

/// Resolve a saved managed path under the matching, real `imports/<id>` directory.
#[cfg(any(target_os = "ios", test))]
fn rebound_managed_path(
    old_imports: &Path,
    imports: &Path,
    id: &str,
    path: &Path,
) -> Option<PathBuf> {
    use std::path::Component;

    let relative = path.strip_prefix(old_imports).ok()?;
    let mut components = relative.components();
    let Some(Component::Normal(saved_id)) = components.next() else {
        return None;
    };
    if saved_id != id {
        return None;
    }
    let imports = fs::canonicalize(imports).ok()?;
    let copy_root = imports.join(id);
    if !fs::symlink_metadata(&copy_root).ok()?.file_type().is_dir() {
        return None;
    }
    let copy_root = fs::canonicalize(copy_root).ok()?;
    if !copy_root.starts_with(imports) {
        return None;
    }
    let mut destination = copy_root.clone();
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        destination.push(name);
    }
    let destination = fs::canonicalize(destination).ok()?;
    (destination.starts_with(&copy_root) && destination.is_dir()).then_some(destination)
}

#[cfg(any(target_os = "ios", test))]
fn valid_game_exe(exe: &str) -> bool {
    use std::path::Component;

    !exe.is_empty()
        && Path::new(exe).is_relative()
        && Path::new(exe)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// Rebind managed copies after iOS re-signing changes the app data container
/// path. Preserve the relative path inside `imports/<id>` and validate targets.
#[cfg(any(target_os = "ios", test))]
fn rebind_managed_copies(data_dir: &Path, games: &mut [LibraryGame]) -> bool {
    let imports = data_dir.join("imports");
    let Ok(imports) = fs::canonicalize(&imports) else {
        return false;
    };
    let mut changed = false;
    for game in games {
        if game.folder.exists() {
            continue;
        }
        let old_folder = game.folder.clone();
        let Some(old_imports) = ios_imports_prefix(&old_folder) else {
            continue;
        };
        let Ok(relative) = old_folder.strip_prefix(&old_imports) else {
            continue;
        };
        let Some(std::path::Component::Normal(id)) = relative.components().next() else {
            continue;
        };
        let Some(id) = id.to_str().filter(|id| valid_import_id(id)) else {
            continue;
        };
        let id = id.to_owned();
        let Some(destination) = rebound_managed_path(&old_imports, &imports, &id, &old_folder)
        else {
            continue;
        };
        let exe_exists = if valid_game_exe(&game.exe) {
            fs::canonicalize(destination.join(&game.exe))
                .is_ok_and(|exe| exe.starts_with(&destination) && exe.is_file())
        } else {
            game.exe.is_empty() && game.setup.is_some() && destination == imports.join(&id)
        };
        if exe_exists {
            let rebound_program_files = game.program_files.as_ref().and_then(|program_files| {
                let belongs_to_copy = program_files
                    .strip_prefix(&old_imports)
                    .ok()
                    .and_then(|relative| relative.components().next())
                    .is_some_and(|component| {
                        matches!(component, std::path::Component::Normal(saved_id) if saved_id == id.as_str())
                    });
                if belongs_to_copy {
                    Some(rebound_managed_path(
                        &old_imports,
                        &imports,
                        &id,
                        program_files,
                    ))
                } else {
                    None
                }
            });
            if let Some(rebound_program_files) = rebound_program_files {
                game.program_files = rebound_program_files;
            }
            game.folder = destination;
            changed = true;
        }
    }
    changed
}

/// Moves legacy disc-install folders from `<app_data_dir>/installed/` into
/// `<app_data_dir>/imports/` so managed storage, Android Files, and game
/// removal all recognize them (HOST-LIB-7). Returns whether any library entry
/// was updated.
fn migrate_installed_dir(data_dir: &Path, games: &mut [LibraryGame]) -> bool {
    let installed = data_dir.join("installed");
    let Ok(meta) = fs::symlink_metadata(&installed) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let imports = data_dir.join("imports");
    if fs::create_dir_all(&imports).is_err() {
        return false;
    }
    let installed_canon = fs::canonicalize(&installed).unwrap_or_else(|_| installed.clone());
    let Ok(entries) = fs::read_dir(&installed) else {
        return false;
    };
    let mut changed = false;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let raw_name = file_name.to_string_lossy();
        let base = if valid_import_id(&raw_name) {
            raw_name.into_owned()
        } else {
            "installed".to_owned()
        };
        let mut dest_name = base.clone();
        let mut suffix = 1u32;
        while imports.join(&dest_name).exists() {
            dest_name = format!("{base}-{suffix}");
            suffix += 1;
        }
        let old_path = entry.path();
        let old_canon = installed_canon.join(&file_name);
        let new_path = imports.join(&dest_name);
        if fs::rename(&old_path, &new_path).is_err() {
            continue;
        }
        let new_canon = fs::canonicalize(&new_path).unwrap_or(new_path);
        for game in games.iter_mut() {
            if let Some(next) = rewrite_prefix(&game.folder, &old_path, &old_canon, &new_canon) {
                game.folder = next;
                changed = true;
            }
            if let Some(pf) = &game.program_files
                && let Some(next) = rewrite_prefix(pf, &old_path, &old_canon, &new_canon)
            {
                game.program_files = Some(next);
                changed = true;
            }
        }
    }
    let _ = fs::remove_dir(&installed);
    changed
}

impl Library {
    pub fn load(dir: PathBuf) -> io::Result<Self> {
        let path = dir.join("library.json");
        let mut lib = Self {
            version: 1,
            track_play_time: true,
            games: vec![],
            records: vec![],
            path,
        };
        let mut migrated = false;
        match fs::read(&lib.path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(mut saved) => {
                    let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
                    for (game, fields) in
                        saved.games.iter_mut().zip(raw["games"].as_array().unwrap())
                    {
                        if fields.get("daily").is_none() {
                            for session in &game.sessions {
                                add_daily(&mut game.daily, session.ended, session.seconds, &Local);
                            }
                            migrated = true;
                        }
                        if migrate_vndb_cover(&dir, &mut game.vndb) {
                            migrated = true;
                        }
                    }
                    for record in &mut saved.records {
                        if migrate_vndb_cover(&dir, &mut record.vndb) {
                            migrated = true;
                        }
                    }
                    lib.track_play_time = saved.track_play_time;
                    lib.games = saved.games;
                    lib.records = saved.records;
                }
                Err(e) => {
                    let bad = dir.join(format!("library.json.bad-{}", now()));
                    fs::rename(&lib.path, bad)?;
                    eprintln!("invalid game library moved aside: {e}");
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if migrate_installed_dir(&dir, &mut lib.games) {
            migrated = true;
        }
        #[cfg(any(target_os = "ios", test))]
        if rebind_managed_copies(&dir, &mut lib.games) {
            migrated = true;
        }
        if migrated {
            lib.save()?;
        }
        Ok(lib)
    }
    fn data_dir(&self) -> &Path {
        self.path.parent().unwrap()
    }
    pub(crate) fn game_ids(&self) -> HashSet<String> {
        self.games.iter().map(|g| g.id.clone()).collect()
    }
    pub(crate) fn cover_references(&self) -> impl Iterator<Item = (&str, String)> {
        self.games
            .iter()
            .map(|g| {
                (
                    &g.id,
                    &g.vndb,
                    &g.works,
                    &g.custom_cover,
                    &g.immersive_cover,
                )
            })
            .chain(self.records.iter().map(|r| {
                (
                    &r.id,
                    &r.vndb,
                    &r.works,
                    &r.custom_cover,
                    &r.immersive_cover,
                )
            }))
            .flat_map(|(id, vn, works, custom, immersive)| {
                stored_covers(vn, works, custom, immersive)
                    .map(crate::covers::normalize_stored)
                    .filter(|name| crate::covers::valid_name(name))
                    .map(move |name| (id.as_str(), name))
            })
    }

    pub(crate) fn referenced_covers(&self) -> HashSet<String> {
        self.cover_references().map(|(_, name)| name).collect()
    }
    pub(crate) fn save(&self) -> io::Result<()> {
        fs::create_dir_all(self.data_dir())?;
        let mut value = serde_json::to_value(self)?;
        let normalize_entry = |entry: &mut serde_json::Value, strip_derived: bool| {
            let object = entry.as_object_mut().unwrap();
            if strip_derived {
                object.remove("offline");
                object.remove("external");
            }
            if let Some(cover) = object
                .get_mut("vndb")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|vndb| vndb.get_mut("cover"))
                && let Some(text) = cover.as_str()
            {
                let normalized = crate::covers::normalize_stored(text);
                if normalized != text {
                    *cover = serde_json::Value::String(normalized);
                }
            }
        };
        for game in value["games"].as_array_mut().unwrap() {
            normalize_entry(game, true);
        }
        if let Some(records) = value
            .get_mut("records")
            .and_then(serde_json::Value::as_array_mut)
        {
            for record in records {
                normalize_entry(record, false);
            }
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&value)?).and_then(|()| fs::rename(tmp, &self.path))
    }
    pub(crate) fn game(&self, id: &str) -> io::Result<usize> {
        let index = self.games.iter().position(|g| g.id == id);
        index.ok_or_else(|| io::Error::other("game not found"))
    }
    /// The reply for a game whose folder may be new.
    fn present(&self, mut game: LibraryGame) -> LibraryGame {
        game.external = external(self.data_dir(), &game.folder);
        present_game(game)
    }
    pub(crate) fn metadata_target(&self, id: &str) -> io::Result<LibraryGame> {
        let mut game = self.games[self.game(id)?].clone();
        game.offline = offline(&game.folder);
        Ok(game)
    }
    pub(crate) fn set_custom_cover(
        &mut self,
        id: &str,
        name: Option<String>,
        adult: bool,
    ) -> io::Result<LibraryGame> {
        let novel = self.games[self.game(id)?].vndb.clone();
        self.update_artwork(id, novel, None, Some((name, adult)))
    }

    pub(crate) fn set_immersive_cover(
        &mut self,
        id: &str,
        name: Option<String>,
        adult: bool,
    ) -> io::Result<LibraryGame> {
        self.edit(id, |game| {
            game.immersive_cover = name;
            game.nsfw |= adult;
        })
    }

    pub(crate) fn refresh_cover(
        &mut self,
        id: &str,
        novel: crate::metadata::Novel,
        replace: bool,
    ) -> io::Result<LibraryGame> {
        let game = &self.games[self.game(id)?];
        if game.vndb.as_ref().map(|vn| &vn.id) != Some(&novel.id)
            || novel.cover.is_none()
            || (!replace && game.custom_cover.is_some())
        {
            return Err(io::Error::other("Cover unavailable or selection changed"));
        }
        let adult = novel
            .image
            .as_ref()
            .is_some_and(|image| image.sexual >= 1.0);
        self.update_artwork(id, Some(novel), None, Some((None, adult)))
    }

    // Update the active image and its metadata in one library write.
    pub(crate) fn update_artwork(
        &mut self,
        id: &str,
        mut novel: Option<crate::metadata::Novel>,
        title: Option<String>,
        custom: Option<(Option<String>, bool)>,
    ) -> io::Result<LibraryGame> {
        let dir = self.data_dir().to_path_buf();
        if let Some(next) = &mut novel
            && let Some(cover) = &mut next.cover
        {
            if let Some(file) = crate::covers::migrate_data_uri(&dir, &next.id, cover) {
                *cover = file;
            } else {
                *cover = crate::covers::normalize_stored(cover);
            }
        }
        self.edit(id, |game| {
            let old = game.vndb.as_ref().map(|old| old.id.clone());
            let new = novel.as_ref().map(|next| next.id.clone());
            if old != new {
                if novel
                    .as_ref()
                    .and_then(|next| next.image.as_ref())
                    .is_some_and(|image| image.sexual >= 1.0)
                {
                    game.nsfw = true;
                }
                // Other sources described the work this game was linked to.
                game.works.retain(|work| {
                    new.is_some() && (work.vndb == new || (old.is_none() && work.vndb.is_none()))
                });
            }
            if let Some((name, adult)) = custom {
                game.custom_cover = name;
                game.nsfw |= adult;
            }
            game.vndb = novel;
            if let Some(title) = title {
                game.title = title;
            }
            if game.has_wide_cover(&dir) {
                for work in &mut game.works {
                    work.banner = None;
                }
            }
        })
    }

    /// Links the work the user picked at another source, and the VNDB entry
    /// that source names for it.
    pub(crate) fn link_work(
        &mut self,
        id: &str,
        mut novel: Option<crate::metadata::Novel>,
        work: Work,
        title: String,
    ) -> io::Result<LibraryGame> {
        self.edit(id, |game| {
            if let (Some(next), Some(old)) = (&mut novel, &game.vndb)
                && next.id == old.id
                && next.cover.is_none()
            {
                next.cover = old.cover.clone();
            }
            let same = game.vndb.as_ref().is_some_and(|old| {
                let named = novel.as_ref().map(|next| &next.id).or(work.vndb.as_ref());
                named.is_none_or(|id| *id == old.id)
            });
            if !same {
                game.works.retain(|old| old.joined(&work));
            }
            game.nsfw |= work
                .image
                .iter()
                .chain(
                    work.banner
                        .is_some()
                        .then_some(work.banner_image.as_ref())
                        .flatten(),
                )
                .chain(novel.iter().filter_map(|novel| novel.image.as_ref()))
                .any(|image| image.sexual >= 1.0);
            if novel.is_some() || !same {
                game.vndb = novel;
            }
            game.title = title;
            let source = work.source;
            merge(&mut game.works, work);
            // The first work is the one the user linked, see `metadata::Key`.
            game.works.sort_by_key(|work| work.source != source);
        })
    }

    /// Adds what other sources say about the linked work, unless the user has
    /// linked something else in the meantime.
    pub(crate) fn add_works(
        &mut self,
        id: &str,
        key: &crate::metadata::Key,
        novel: Option<crate::metadata::Novel>,
        found: Vec<Work>,
    ) -> io::Result<LibraryGame> {
        if crate::metadata::Key::of(&self.games[self.game(id)?]).as_ref() != Some(key) {
            return Err(io::Error::other("The linked work changed"));
        }
        if found.is_empty() && novel.is_none() {
            return self.metadata_target(id);
        }
        self.edit(id, |game| {
            if game.vndb.is_none()
                && let Some(novel) = novel
            {
                game.nsfw |= novel
                    .image
                    .as_ref()
                    .is_some_and(|image| image.sexual >= 1.0);
                game.vndb = Some(novel);
            }
            for work in found {
                // Only an entry whose picture was fetched is shown as the cover or banner.
                game.nsfw |= (work.cover.is_some()
                    && work.image.as_ref().is_some_and(|image| image.sexual >= 1.0))
                    || (work.banner.is_some()
                        && work
                            .banner_image
                            .as_ref()
                            .is_some_and(|image| image.sexual >= 1.0));
                merge(&mut game.works, work);
            }
        })
    }

    /// Removes one source, or with none the whole link.
    pub(crate) fn unlink(
        &mut self,
        id: &str,
        source: Option<crate::metadata::Source>,
    ) -> io::Result<LibraryGame> {
        self.edit(id, |game| match source {
            Some(crate::metadata::Source::Vndb) => game.vndb = None,
            Some(source) => game.works.retain(|work| work.source != source),
            None => {
                game.vndb = None;
                game.works.clear();
            }
        })
    }

    /// Changes one game in a single library write, then drops the covers it
    /// no longer refers to.
    fn edit(&mut self, id: &str, change: impl FnOnce(&mut LibraryGame)) -> io::Result<LibraryGame> {
        let index = self.game(id)?;
        let before = self.games[index].clone();
        change(&mut self.games[index]);
        if let Err(error) = self.save() {
            self.games[index] = before;
            return Err(error);
        }
        let dir = self.data_dir().to_path_buf();
        let referenced = self.referenced_covers();
        for cover in stored_covers(
            &before.vndb,
            &before.works,
            &before.custom_cover,
            &before.immersive_cover,
        ) {
            crate::covers::remove_if_unused(&dir, cover, &referenced);
        }
        self.metadata_target(id)
    }
    #[cfg(any(test, target_os = "macos", target_os = "android", target_os = "ios"))]
    pub fn launch(&self, id: &str) -> io::Result<(PathBuf, PathBuf, u32)> {
        let game = &self.games[self.game(id)?];
        let data = self.path.parent().unwrap().join("games").join(id);
        if game.folder.as_os_str().is_empty() {
            return Err(io::Error::other("game is unlinked"));
        }
        Ok((game.folder.join(&game.exe), data, game.codepage))
    }
    /// The setup a pending install runs, and the folder behind its
    /// `C:\Program Files`.
    #[cfg(any(test, target_os = "macos", target_os = "android", target_os = "ios"))]
    pub fn installation(&self, id: &str) -> io::Result<(Option<String>, Option<PathBuf>)> {
        let game = &self.games[self.game(id)?];
        Ok((game.setup.clone(), game.program_files.clone()))
    }
    /// Persists an incremental playtime delta for a live session, updating its
    /// single `sessions` entry in place so checkpoints never fragment history.
    #[cfg(any(test, target_os = "macos", target_os = "android", target_os = "ios"))]
    pub fn checkpoint_play_time(
        &mut self,
        id: &str,
        session_gen: u64,
        segments: &[PlaytimeSegment],
    ) -> io::Result<()> {
        if !self.track_play_time || segments.iter().all(|seg| seg.seconds == 0) {
            return Ok(());
        }
        let i = self.game(id)?;
        let before = self.games[i].clone();
        self.record_play_segments(i, session_gen, segments, None);
        if let Err(error) = self.save() {
            self.games[i] = before;
            return Err(error);
        }
        Ok(())
    }
    /// Seals a session on exit, adding only the remaining unflushed `segments`
    /// to any checkpointed entry for `session_gen`.
    #[cfg(any(
        test,
        windows,
        target_os = "macos",
        target_os = "android",
        target_os = "ios"
    ))]
    pub fn finished_session(
        &mut self,
        id: &str,
        session_gen: u64,
        segments: &[PlaytimeSegment],
        run: LastRun,
    ) -> io::Result<()> {
        let ended = run.ended;
        let i = self.game(id)?;
        self.record_play_segments(i, session_gen, segments, Some(ended));
        self.games[i].last_run = Some(run);
        self.prune(ended);
        self.save()
    }
    #[cfg(any(
        test,
        windows,
        target_os = "macos",
        target_os = "android",
        target_os = "ios"
    ))]
    fn record_play_segments(
        &mut self,
        index: usize,
        session_gen: u64,
        segments: &[PlaytimeSegment],
        seal: Option<u64>,
    ) {
        let mut total = 0u32;
        let mut latest_active = None::<u64>;
        for seg in segments {
            if seg.seconds > 0 {
                total = total.saturating_add(seg.seconds);
                latest_active = Some(latest_active.map_or(seg.ended, |prev| prev.max(seg.ended)));
            }
        }
        let ended = match (seal, latest_active) {
            (Some(seal_ended), Some(active)) => seal_ended.max(active),
            (Some(seal_ended), None) => seal_ended,
            (None, Some(active)) => active,
            (None, None) => return,
        };
        let game = &mut self.games[index];
        let existing = game
            .sessions
            .iter_mut()
            .rev()
            .find(|session| session.session_gen == Some(session_gen));
        if self.track_play_time {
            let next_gen = seal.is_none().then_some(session_gen);
            if let Some(session) = existing {
                session.seconds = session.seconds.saturating_add(total);
                session.ended = session.ended.max(ended);
                session.session_gen = next_gen;
            } else {
                game.sessions.push(PlaySession {
                    ended,
                    seconds: total,
                    session_gen: next_gen,
                });
            }
            game.play_seconds += u64::from(total);
            for seg in segments {
                if seg.seconds > 0 {
                    add_daily(&mut game.daily, seg.ended, seg.seconds, &Local);
                }
            }
        } else if let Some(session) = existing
            && seal.is_some()
        {
            session.session_gen = None;
        }
        if seal.is_some() || self.track_play_time {
            game.last_played = Some(game.last_played.map_or(ended, |prev| prev.max(ended)));
        }
    }
    #[cfg(any(test, windows))]
    pub fn finished(&mut self, id: &str, seconds: u32, run: LastRun) -> io::Result<()> {
        let segment = [PlaytimeSegment {
            ended: run.ended,
            seconds,
        }];
        let segments = if seconds > 0 { &segment[..] } else { &[][..] };
        self.finished_session(id, 0, segments, run)
    }
    fn prune(&mut self, time: u64) -> bool {
        let mut changed = false;
        let cutoff = time.saturating_sub(MONTH);
        for game in &mut self.games {
            let len = game.sessions.len();
            game.sessions.retain(|s| s.ended >= cutoff);
            changed |= len != game.sessions.len();
        }
        for record in &mut self.records {
            let len = record.sessions.len();
            record.sessions.retain(|s| s.ended >= cutoff);
            changed |= len != record.sessions.len();
        }
        changed
    }
    fn find_matching_record(&self, dir: &Path, exe: &str, title: &str) -> Option<usize> {
        if exe.is_empty() {
            return None;
        }
        let mut candidates = Vec::new();
        if let Some(name) = normalized_name(title) {
            candidates.push(name);
        }
        if let Some(folder_name) = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(normalized_name)
            && !candidates.contains(&folder_name)
        {
            candidates.push(folder_name);
        }
        self.records
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                !r.exe.is_empty()
                    && r.exe.eq_ignore_ascii_case(exe)
                    && !self.games.iter().any(|g| g.id == r.id)
                    && record_matches_name(r, &candidates)
            })
            .max_by_key(|(_, r)| (r.archived_at, r.play_seconds))
            .map(|(idx, _)| idx)
    }
    fn game_from_record(
        record: PlayRecord,
        dir: PathBuf,
        exe: String,
        cp: u32,
        fallback_title: &str,
    ) -> LibraryGame {
        LibraryGame {
            id: record.id,
            title: if record.title.trim().is_empty() {
                fallback_title.into()
            } else {
                record.title
            },
            vndb: record.vndb,
            works: record.works,
            custom_cover: record.custom_cover,
            immersive_cover: record.immersive_cover,
            folder: dir,
            exe,
            codepage: cp,
            added_at: now(),
            last_played: record.last_played,
            play_seconds: record.play_seconds,
            favorite: record.favorite,
            nsfw: record.nsfw,
            sessions: record.sessions,
            daily: record.daily,
            ..LibraryGame::default()
        }
    }
    #[cfg(test)]
    fn add(&mut self, folder: &Path, exe: &str, cp: u32, title: &str) -> io::Result<LibraryGame> {
        self.add_with_link(folder, exe, cp, title, LinkMode::Auto)
    }
    #[cfg(test)]
    fn add_with_link(
        &mut self,
        folder: &Path,
        exe: &str,
        cp: u32,
        title: &str,
        mode: LinkMode,
    ) -> io::Result<LibraryGame> {
        let dir = fs::canonicalize(folder)?;
        let exe = exe.replace('\\', "/");
        let resolved = match mode {
            LinkMode::None => None,
            LinkMode::Explicit(id) => unlinked::validate_exe(&dir, &exe)
                .is_ok()
                .then_some((id, true)),
            LinkMode::Auto => {
                if self.games.iter().any(|g| g.folder.as_os_str().is_empty())
                    && !self.games.iter().any(|g| g.folder == dir)
                    && unlinked::validate_exe(&dir, &exe).is_ok()
                {
                    let sync_state =
                        crate::save_sync::load_sync_state(self.data_dir()).unwrap_or_default();
                    unlinked::match_folder(&self.games, &sync_state, &dir, &exe, cp, title)
                        .map(|idx| (self.games[idx].id.clone(), false))
                } else {
                    None
                }
            }
        };
        self.add_canonical(dir, exe, cp, title, resolved)
    }
    fn add_canonical(
        &mut self,
        dir: PathBuf,
        exe: String,
        cp: u32,
        title: &str,
        link: Option<(String, bool)>,
    ) -> io::Result<LibraryGame> {
        if let Some(game) = self
            .games
            .iter()
            .find(|g| g.folder == dir && g.exe.eq_ignore_ascii_case(&exe))
        {
            return Ok(game.clone());
        }
        // Unify ordinary single/batch folder imports with synced unlinked cards:
        // when this folder unambiguously matches an existing unlinked game (by
        // executable fingerprint, linked work metadata, or normalized title),
        // bind the folder in place instead of creating a duplicate card.
        if let Some((target_id, apply_title)) = link
            && !self.games.iter().any(|g| g.folder == dir)
            && let Some(idx) = self
                .games
                .iter()
                .position(|g| g.id == target_id && g.folder.as_os_str().is_empty())
        {
            let previous = self.games[idx].clone();
            let game = &mut self.games[idx];
            let trimmed = title.trim();
            if (apply_title || game.title.trim().is_empty()) && !trimmed.is_empty() {
                game.title = trimmed.into();
            }
            game.folder = dir;
            game.exe = exe;
            game.codepage = cp;
            game.offline = None;
            let linked = game.clone();
            if let Err(err) = self.save() {
                self.games[idx] = previous;
                return Err(err);
            }
            return Ok(linked);
        }
        let game = if let Some(idx) = self.find_matching_record(&dir, &exe, title) {
            let record = self.records.remove(idx);
            Self::game_from_record(record, dir, exe, cp, title)
        } else {
            let mut bytes = [0; 8];
            getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
            LibraryGame {
                id: bytes.iter().map(|b| format!("{b:02x}")).collect(),
                title: title.into(),
                folder: dir,
                exe,
                codepage: cp,
                added_at: now(),
                ..LibraryGame::default()
            }
        };
        self.games.push(game.clone());
        if let Err(err) = self.save() {
            self.games.pop();
            return Err(err);
        }
        Ok(game)
    }
    #[cfg(all(
        test,
        any(target_os = "macos", target_os = "android", target_os = "ios")
    ))]
    pub(crate) fn add_for_test(
        &mut self,
        folder: &Path,
        exe: &str,
        cp: u32,
        title: &str,
    ) -> io::Result<LibraryGame> {
        self.add(folder, exe, cp, title)
    }
    /// Re-imports an archived play record at a new folder, restoring its id,
    /// metadata, play history, and save association.
    fn reimport(
        &mut self,
        record_id: &str,
        folder: &Path,
        exe: &str,
        cp: u32,
    ) -> io::Result<LibraryGame> {
        let dir = fs::canonicalize(folder)?;
        let exe = exe.replace('\\', "/");
        if self.games.iter().any(|g| g.id == record_id) {
            return Err(io::Error::other("game id already exists"));
        }
        let idx = self
            .records
            .iter()
            .position(|r| r.id == record_id)
            .ok_or_else(|| io::Error::other("record not found"))?;
        let record = self.records.remove(idx);
        let fallback = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let game = Self::game_from_record(record, dir, exe, cp, &fallback);
        self.games.push(game.clone());
        self.save()?;
        Ok(game)
    }
    /// A game a disc's `setup` installs into `target`; its program is chosen
    /// once the setup has run.
    /// Without a `target` it installs into managed storage (`imports/<id>`).
    fn add_install(
        &mut self,
        target: Option<&Path>,
        setup: &str,
        cp: u32,
        title: &str,
    ) -> io::Result<LibraryGame> {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let target = match target {
            Some(target) => target.to_owned(),
            None => self.path.parent().unwrap().join("imports").join(&id),
        };
        fs::create_dir_all(&target)?;
        let dir = fs::canonicalize(&target)?;
        let game = LibraryGame {
            id,
            title: title.into(),
            folder: dir.clone(),
            codepage: cp,
            added_at: now(),
            setup: Some(setup.into()),
            program_files: Some(dir),
            ..LibraryGame::default()
        };
        self.games.push(game.clone());
        self.save()?;
        Ok(game)
    }
    fn remove(&mut self, id: &str) -> io::Result<LibraryGame> {
        let i = self.game(id)?;
        let game = self.games.remove(i);
        let has_history =
            game.play_seconds > 0 || game.last_played.is_some() || !game.daily.is_empty();
        let has_saves = self.data_dir().join("saves").join(&game.id).exists();
        if has_history || has_saves {
            self.records.retain(|r| r.id != game.id);
            self.records.push(PlayRecord::from_game(&game, now()));
        }
        self.save()?;
        Ok(game)
    }
    fn restore(&mut self, mut game: LibraryGame, index: usize) -> io::Result<()> {
        if self.games.iter().any(|g| g.id == game.id) {
            return Err(io::Error::other("game id already exists"));
        }
        normalize_game(&mut game);
        self.records.retain(|r| r.id != game.id);
        self.games.insert(index.min(self.games.len()), game);
        self.save()
    }
    fn delete_record(&mut self, id: &str) -> io::Result<()> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| io::Error::other("record not found"))?;
        let removed = self.records.remove(idx);
        if let Err(error) = self.save() {
            self.records.insert(idx, removed);
            return Err(error);
        }
        let dir = self.data_dir().to_path_buf();
        let referenced = self.referenced_covers();
        for cover in stored_covers(
            &removed.vndb,
            &removed.works,
            &removed.custom_cover,
            &removed.immersive_cover,
        ) {
            crate::covers::remove_if_unused(&dir, cover, &referenced);
        }
        Ok(())
    }
    /// Puts the games in the order of `ids`, which must name each game once.
    fn reorder(&mut self, ids: &[String]) -> io::Result<()> {
        let rank: BTreeMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        if rank.len() != ids.len()
            || ids.len() != self.games.len()
            || self.games.iter().any(|g| !rank.contains_key(g.id.as_str()))
        {
            return Err(io::Error::other("order must name every game once"));
        }
        self.games.sort_by_key(|g| rank[g.id.as_str()]);
        self.save()
    }
    /// Folder, executable and id snapshots, so discovery can run unlocked.
    fn known(&self) -> Known {
        self.games
            .iter()
            .map(|g| (g.folder.clone(), g.exe.clone(), g.id.clone()))
            .collect()
    }
}
type Known = Vec<(PathBuf, String, String)>;
/// How programs beside a game are named. Unity's crash handler is larger than
/// the game's own program.
const NOT_MAIN: [&str; 5] = ["setup", "install", "unins", "config", "unitycrashhandler"];

fn inspect(known: &Known, folder: &Path) -> io::Result<FolderInspection> {
    let folder = fs::canonicalize(folder)?;
    let mut exes = Vec::new();
    let mut registry_files = Vec::new();
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !path.is_file() {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".reg") || lower.ends_with(".bat") || lower.ends_with(".cmd") {
            registry_files.push(name);
            continue;
        }
        if !lower.ends_with(".exe") {
            continue;
        }
        // An unreadable executable is not a candidate; it must not hide the others.
        let (Ok(metadata), Ok(codepage)) = (entry.metadata(), adv_codepage::detect_file(&path))
        else {
            continue;
        };
        exes.push(ExeCandidate {
            in_library: known
                .iter()
                .find(|(dir, exe, _)| *dir == folder && exe.eq_ignore_ascii_case(&name))
                .map(|(_, _, id)| id.clone()),
            path: name,
            size: metadata.len(),
            arch: machine(&path),
            codepage,
        });
    }
    exes.sort_by_key(|e| std::cmp::Reverse(e.size));
    registry_files.sort_by_key(|name| registry_file_rank(name));
    let main: Vec<usize> = (0..exes.len())
        .filter(|&i| {
            let e = &exes[i];
            e.supported() && !prefixed(&e.path, &NOT_MAIN) && !packaged(&folder.join(&e.path))
        })
        .collect();
    // A game that ships both widths needs no download for its 32-bit one.
    let suggested = main
        .iter()
        .copied()
        .find(|&i| cfg!(windows) || exes[i].arch == "x86")
        .or(main.first().copied());
    let name = folder.file_name().unwrap_or_default();
    let title = name.to_string_lossy().into();
    let existing = known.iter().find(|(known, _, _)| *known == folder);
    let in_library = existing.map(|(_, _, id)| id.clone());
    Ok(FolderInspection {
        folder,
        title,
        exes,
        suggested,
        in_library,
        link_game_id: None,
        link_game_title: None,
        link_game_exe: None,
        registry_files,
    })
}
fn scan(known: &Known, root: PathBuf, depth: u8) -> io::Result<Vec<ScanFound>> {
    if !(1..=3).contains(&depth) {
        return Err(io::Error::other("depth must be between 1 and 3"));
    }
    let root = fs::canonicalize(root)?;
    let mut queue = VecDeque::from([(root.clone(), 0)]);
    let mut found = Vec::new();
    while let Some((folder, level)) = queue.pop_front() {
        // Only the root's errors are reported; an unreadable subfolder is skipped.
        let info = match inspect(known, &folder) {
            Ok(info) => info,
            Err(e) if level == 0 => return Err(e),
            Err(_) => continue,
        };
        if !info.exes.is_empty() {
            let exes = &info.exes;
            let installer = exes
                .iter()
                .any(|e| prefixed(&e.path, &["setup", "install"]));
            let setup = info.suggested.is_none() && installer;
            let relative = folder.strip_prefix(&root).unwrap().to_string_lossy();
            let exe = info.suggested.map(|i| info.exes[i].clone());
            let in_library = exe.as_ref().and_then(|e| e.in_library.clone());
            found.push(ScanFound {
                relative: relative.replace('\\', "/"),
                folder: info.folder,
                depth: level,
                title: info.title,
                exe,
                exes: info.exes,
                setup,
                in_library,
                link_game_id: None,
                link_game_title: None,
                link_game_exe: None,
            });
            if found.len() == 500 {
                break;
            }
        }
        if level < depth {
            for entry in fs::read_dir(folder)?.flatten() {
                let visible = !entry.file_name().to_string_lossy().starts_with('.');
                if entry.file_type().is_ok_and(|t| t.is_dir()) && visible {
                    queue.push_back((entry.path(), level + 1));
                }
            }
        }
    }
    Ok(found)
}
/// Allocate elapsed whole seconds to local calendar days, including DST boundaries.
fn add_daily<T: TimeZone>(daily: &mut BTreeMap<String, u64>, ended: u64, seconds: u32, tz: &T) {
    let end = tz.timestamp_opt((ended / 1000) as i64, 0).single().unwrap();
    let mut start = end.clone() - Duration::seconds(i64::from(seconds));
    while start < end {
        let day = start.date_naive();
        let mut midnight = day.succ_opt().unwrap().and_hms_opt(0, 0, 0).unwrap();
        // Some local days begin after midnight when clocks advance there.
        let next = loop {
            if let Some(next) = tz.from_local_datetime(&midnight).earliest() {
                break next;
            }
            midnight += Duration::minutes(1);
        };
        let until = next.min(end.clone());
        *daily.entry(day.to_string()).or_default() += (until.clone() - start).num_seconds() as u64;
        start = until;
    }
}

#[tauri::command]
#[cfg(desktop)]
pub fn reveal_path(path: PathBuf) -> Reply<()> {
    if !path.exists() {
        return Err("path does not exist".into());
    }
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string())
}

#[cfg(any(target_os = "ios", test))]
fn mobile_reveal_path() -> Reply<()> {
    Err("revealing paths is not supported on mobile".into())
}

// spec: AND-APP-9
#[test]
fn mobile_reveal_is_unsupported() {
    assert_eq!(
        mobile_reveal_path(),
        Err("revealing paths is not supported on mobile".into())
    );
}

/// Opens shared storage in Files. Managed copies use reveal_game_files.
#[tauri::command]
#[cfg(target_os = "android")]
pub async fn reveal_path(app: AppHandle, path: PathBuf) -> Reply<()> {
    let folder = if path.is_dir() {
        path.as_path()
    } else {
        path.parent().unwrap_or(&path)
    };
    if !folder.is_dir() {
        return Err("path does not exist".into());
    }
    crate::android::reveal_folder(&app, folder).await
}

#[tauri::command]
#[cfg(target_os = "ios")]
pub fn reveal_path(path: PathBuf) -> Reply<()> {
    let _ = path;
    mobile_reveal_path()
}

/// Android external-storage volume root of `path`, and whether it is removable.
pub(crate) fn android_external_volume(path: &Path) -> Option<(&Path, bool)> {
    for ancestor in path.ancestors() {
        match ancestor.parent() {
            Some(p) if p == Path::new("/storage/emulated") => {
                let id = ancestor.file_name()?.to_str()?;
                return (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                    .then_some((ancestor, false));
            }
            Some(p) if p == Path::new("/storage") => {
                let name = ancestor.file_name()?.to_str()?;
                if name != "emulated" && name != "self" {
                    return Some((ancestor, true));
                }
            }
            _ => {}
        }
    }
    None
}

/// The root of the removable or network volume that holds `folder`.
fn removable_volume(folder: &Path) -> Option<&Path> {
    folder
        .ancestors()
        .find(|p| p.parent() == Some(Path::new("/Volumes")))
        .or_else(|| android_external_volume(folder).and_then(|(root, rem)| rem.then_some(root)))
}

/// Whether a game's files are outside this device: on a removable volume, a
/// network share or a server that backs a managed copy.
fn external(data_dir: &Path, folder: &Path) -> bool {
    // iOS mounts USB drives and SMB shares of the Files app here.
    let live_files = ["/private/var", "/var"]
        .iter()
        .any(|var| folder.starts_with(Path::new(var).join("mobile/Library/LiveFiles")));
    if live_files || removable_volume(folder).is_some() {
        return true;
    }
    #[cfg(not(windows))]
    return crate::network::backs(data_dir, folder);
    #[cfg(windows)]
    {
        let _ = data_dir;
        windows_external_folder(folder, windows_drive_type)
    }
}

#[cfg(windows)]
fn windows_drive_type(root: &Path) -> u32 {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide.as_ptr()) }
}

#[cfg(windows)]
fn windows_external_folder(folder: &Path, drive_type: impl FnOnce(&Path) -> u32) -> bool {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    if folder.as_os_str().is_empty() {
        return false;
    }
    let mut comps = folder.components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Prefix(prefix)), _)
            if matches!(
                prefix.kind(),
                std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _)
            ) =>
        {
            true
        }
        (Some(std::path::Component::Prefix(prefix)), Some(std::path::Component::RootDir)) => {
            match prefix.kind() {
                std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
                    let root = PathBuf::from(format!("{}:\\", letter as char));
                    matches!(
                        drive_type(&root),
                        DRIVE_REMOVABLE | DRIVE_REMOTE | DRIVE_CDROM
                    )
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn offline(folder: &Path) -> Option<Offline> {
    if folder.as_os_str().is_empty() {
        return Some("unlinked");
    }
    if folder.exists() {
        return None;
    }
    let disk = removable_volume(folder);
    #[cfg(windows)]
    let (win_unc_offline, win_drive) = {
        let mut comps = folder.components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::Prefix(prefix)), _)
                if matches!(
                    prefix.kind(),
                    std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _)
                ) =>
            {
                (true, None)
            }
            (Some(std::path::Component::Prefix(prefix)), Some(std::path::Component::RootDir))
                if matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ) =>
            {
                let mut root = PathBuf::from(prefix.as_os_str());
                root.push(std::path::MAIN_SEPARATOR_STR);
                (false, Some(root))
            }
            _ => (false, None),
        }
    };
    #[cfg(not(windows))]
    let (win_unc_offline, win_drive): (bool, Option<PathBuf>) = (false, None);
    Some(
        if win_unc_offline
            || disk.is_some_and(|p| !p.exists())
            || win_drive.is_some_and(|p| !p.exists())
        {
            "disk"
        } else {
            "missing"
        },
    )
}
fn prefixed(path: &str, prefixes: &[&str]) -> bool {
    let lower = path.to_ascii_lowercase();
    prefixes.iter().any(|p| lower.starts_with(p))
}
/// Installers, patchers and tool bundles: NSIS (`.ndata`), a payload appended
/// after the sections that outweighs them, or a console program.
fn packaged(path: &Path) -> bool {
    let read = || -> Option<bool> {
        let mut file = fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let mut head = vec![0; 4096];
        let n = file.read(&mut head).ok()?;
        head.truncate(n);
        let u16_at = |at: usize| Some(u16::from_le_bytes(head.get(at..at + 2)?.try_into().ok()?));
        let u32_at = |at: usize| Some(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?));
        let pe = u32_at(60)? as usize;
        let (sections, optional) = (u16_at(pe + 6)? as usize, u16_at(pe + 20)? as usize);
        let console = u16_at(pe + 92)? == 3;
        let mut end = 0u64;
        let mut nsis = false;
        for i in 0..sections {
            let at = pe + 24 + optional + i * 40;
            nsis |= head.get(at..at + 8)? == b".ndata\0\0";
            end = end.max(u64::from(u32_at(at + 16)?) + u64::from(u32_at(at + 20)?));
        }
        // LiveMaker appends its game archive ("vf" ... "lv") to the program.
        let mut overlay = [0; 2];
        let archive = file.seek(SeekFrom::Start(end)).is_ok()
            && file.read_exact(&mut overlay).is_ok()
            && overlay == *b"vf";
        let bundle = sections > 0 && len - end.min(len) > len / 2 && !archive;
        Some(console || nsis || bundle)
    };
    read().unwrap_or(false)
}
pub(crate) fn machine(path: &Path) -> &'static str {
    let read = || {
        let mut file = fs::File::open(path).ok()?;
        let mut dos = [0; 64];
        file.read_exact(&mut dos).ok()?;
        let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap());
        file.seek(SeekFrom::Start(u64::from(offset))).ok()?;
        let mut pe = [0; 6];
        file.read_exact(&mut pe).ok()?;
        (&dos[..2] == b"MZ" && &pe[..4] == b"PE\0\0").then(|| u16::from_le_bytes([pe[4], pe[5]]))
    };
    match read() {
        Some(0x14c) => "x86",
        Some(0x8664) => "x64",
        _ => "other",
    }
}
/// Whether the shared runtime can run programs of this [`machine`].
pub(crate) fn translated(machine: &str) -> bool {
    matches!(machine, "x86" | "x64")
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExeCandidate {
    path: String,
    size: u64,
    arch: &'static str,
    codepage: u32,
    in_library: Option<String>,
}

impl ExeCandidate {
    fn supported(&self) -> bool {
        cfg!(windows) || translated(self.arch)
    }
}

fn registry_file_rank(name: &str) -> (u8, u8, String) {
    let lower = name.to_ascii_lowercase();
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let stem_lower = stem.to_ascii_lowercase();
    let named_registry =
        stem_lower.contains("reg") || stem.contains("注册表") || stem.contains("レジストリ");
    let is_script = lower.ends_with(".bat") || lower.ends_with(".cmd");
    // Prefer registry-named scripts (e.g. `注册表恢复.bat`), then registry `.reg`,
    // then other `.bat`/`.cmd` scripts, then other `.reg` files.
    (u8::from(!named_registry), u8::from(!is_script), lower)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderInspection {
    folder: PathBuf,
    title: String,
    exes: Vec<ExeCandidate>,
    suggested: Option<usize>,
    in_library: Option<String>,
    link_game_id: Option<String>,
    link_game_title: Option<String>,
    link_game_exe: Option<String>,
    registry_files: Vec<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanFound {
    folder: PathBuf,
    relative: String,
    depth: u8,
    title: String,
    /// The suggested main program.
    exe: Option<ExeCandidate>,
    /// Every executable in the folder, so the user can pick another.
    exes: Vec<ExeCandidate>,
    setup: bool,
    in_library: Option<String>,
    link_game_id: Option<String>,
    link_game_title: Option<String>,
    link_game_exe: Option<String>,
}
enum LinkMode {
    Auto,
    None,
    Explicit(String),
}
#[derive(Deserialize)]
pub struct GamePatch {
    title: Option<String>,
    codepage: Option<u32>,
    favorite: Option<bool>,
    nsfw: Option<bool>,
    folder: Option<PathBuf>,
    exe: Option<String>,
}

#[tauri::command]
#[cfg(desktop)]
pub async fn library_pick_folder(app: AppHandle) -> Reply<Option<PathBuf>> {
    tauri::async_runtime::spawn_blocking(move || {
        let folder = app.dialog().file().blocking_pick_folder();
        folder
            .map(|p| p.into_path().map_err(|e| e.to_string()))
            .transpose()
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
#[cfg(mobile)]
pub async fn library_pick_folder(app: AppHandle) -> Reply<Option<PathBuf>> {
    use tauri_plugin_storage::StorageExt;
    let storage = app.storage();
    let folder = storage.pick_folder().await?;
    let Some(uri) = folder.uri else {
        return Ok(None);
    };
    if let Some(path) = folder.path {
        return Ok(Some(path));
    }
    storage
        .copy_folder(uri, None, None, None)
        .await
        .map(|copy| Some(copy.path))
}

#[tauri::command]
pub async fn library_list(_app: AppHandle, state: Store<'_>) -> Reply<Vec<LibraryGame>> {
    #[cfg(target_os = "ios")]
    {
        use tauri_plugin_storage::StorageExt;
        _app.storage().restore_folders().await?;
    }
    let (data_dir, mut games): (_, Vec<_>) = {
        let mut library = state.lock().unwrap();
        if library.prune(now()) {
            library.save().map_err(|e| e.to_string())?;
        }
        let games = library.games.iter().cloned().map(present_game).collect();
        (library.data_dir().to_path_buf(), games)
    };
    tauri::async_runtime::spawn_blocking(move || {
        if let Ok(dir) = _app.path().app_data_dir() {
            crate::save_sync::history::present(&dir, &mut games);
        }
        for game in &mut games {
            game.offline = offline(&game.folder);
            game.external = external(&data_dir, &game.folder);
        }
        games
    })
    .await
    .map_err(|e| e.to_string())
}
// Discovery reads whole executables to detect their code page. Synchronous
// commands run on the main thread, which also runs the game, so these run on
// a blocking worker and release the library lock first.
#[tauri::command]
pub async fn library_inspect(state: Store<'_>, folder: PathBuf) -> Reply<FolderInspection> {
    let (known, games, data) = {
        let lib = state.lock().unwrap();
        (lib.known(), lib.games.clone(), lib.data_dir().to_owned())
    };
    let inspected = tauri::async_runtime::spawn_blocking(move || {
        let mut info = inspect(&known, &folder)?;
        if info.in_library.is_none()
            && let Ok(sync_state) = crate::save_sync::load_sync_state(&data)
        {
            unlinked::annotate_inspection(&games, &sync_state, &mut info);
        }
        Ok::<_, io::Error>(info)
    });
    reply(inspected.await.map_err(|e| e.to_string())?)
}
#[tauri::command]
pub async fn library_scan(state: Store<'_>, root: PathBuf, depth: u8) -> Reply<Vec<ScanFound>> {
    let (known, games, data) = {
        let lib = state.lock().unwrap();
        (lib.known(), lib.games.clone(), lib.data_dir().to_owned())
    };
    let found = tauri::async_runtime::spawn_blocking(move || {
        let mut rows = scan(&known, root, depth)?;
        if let Ok(sync_state) = crate::save_sync::load_sync_state(&data) {
            unlinked::annotate_scan(&games, &sync_state, &mut rows);
        }
        Ok::<_, io::Error>(rows)
    });
    reply(found.await.map_err(|e| e.to_string())?)
}
#[tauri::command]
pub async fn library_add(
    app: AppHandle,
    folder: PathBuf,
    exe: String,
    codepage: u32,
    title: String,
    link_game_id: Option<String>,
) -> Reply<LibraryGame> {
    let mode = match link_game_id {
        None => LinkMode::Auto,
        Some(id) if id.is_empty() => LinkMode::None,
        Some(id) => LinkMode::Explicit(id),
    };
    tauri::async_runtime::spawn_blocking(move || {
        let dir = reply(fs::canonicalize(&folder))?;
        let exe = exe.replace('\\', "/");
        let valid_exe = match &mode {
            LinkMode::None => false,
            LinkMode::Auto | LinkMode::Explicit(_) => unlinked::validate_exe(&dir, &exe).is_ok(),
        };
        let auto_target = if matches!(mode, LinkMode::Auto) && valid_exe {
            let (games, data) = {
                let state = app.state::<Mutex<Library>>();
                let lib = state.lock().unwrap();
                if lib.games.iter().any(|g| g.folder.as_os_str().is_empty())
                    && !lib.games.iter().any(|g| g.folder == dir)
                {
                    (Some(lib.games.clone()), lib.data_dir().to_owned())
                } else {
                    (None, PathBuf::new())
                }
            };
            games.and_then(|games| {
                let sync_state = crate::save_sync::load_sync_state(&data).unwrap_or_default();
                unlinked::match_folder(&games, &sync_state, &dir, &exe, codepage, &title)
                    .map(|idx| games[idx].id.clone())
            })
        } else {
            None
        };
        let resolved = match mode {
            LinkMode::Explicit(id) if valid_exe => Some((id, true)),
            LinkMode::Auto => auto_target.map(|id| (id, false)),
            _ => None,
        };
        let (data_dir, game) = {
            let state = app.state::<Mutex<Library>>();
            let mut library = state.lock().unwrap();
            let game = reply(library.add_canonical(dir, exe, codepage, &title, resolved))?;
            let data_dir = library.data_dir().to_owned();
            (data_dir, game)
        };
        #[cfg(not(windows))]
        if let Err(error) = crate::network::joined(&data_dir, &game) {
            log::warn!("network: {error}");
        }
        #[cfg(windows)]
        crate::game_windows::tray::refresh(&app);
        let mut presented = present_game(game);
        presented.external = external(&data_dir, &presented.folder);
        Ok(presented)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub fn library_update(
    _app: AppHandle,
    _activity: tauri::State<'_, crate::game_storage::Activity>,
    state: Store<'_>,
    id: String,
    patch: GamePatch,
) -> Reply<LibraryGame> {
    let mut library = state.lock().unwrap();
    #[cfg(windows)]
    let _lease = (patch.exe.is_some() || patch.folder.is_some())
        .then(|| _activity.acquire())
        .transpose()?;
    let folder = reply(patch.folder.map(fs::canonicalize).transpose())?;
    let i = library.game(&id).map_err(|e| e.to_string())?;
    let old_folder = library.games[i].folder.clone();
    if old_folder.as_os_str().is_empty()
        && let Some(dir) = &folder
    {
        unlinked::validate(
            &library,
            dir,
            patch.exe.as_deref().unwrap_or(&library.games[i].exe),
        )?;
    }
    let game = &mut library.games[i];
    game.title = patch.title.unwrap_or_else(|| game.title.clone());
    game.codepage = patch.codepage.unwrap_or(game.codepage);
    game.favorite = patch.favorite.unwrap_or(game.favorite);
    game.nsfw = patch.nsfw.unwrap_or(game.nsfw);
    if let Some(next_folder) = folder {
        if next_folder != old_folder {
            let imports_root = library.data_dir().join("imports");
            let imports_canon =
                fs::canonicalize(&imports_root).unwrap_or_else(|_| imports_root.clone());
            let old_in_imports = old_folder.parent().is_some_and(|p| p == imports_canon);
            let still_used = library.games.iter().enumerate().any(|(idx, other)| {
                idx != i
                    && (other.folder.starts_with(&old_folder)
                        || other
                            .program_files
                            .as_ref()
                            .is_some_and(|pf| pf.starts_with(&old_folder)))
            });
            if old_in_imports
                && !still_used
                && fs::read_dir(&old_folder)
                    .ok()
                    .is_some_and(|mut it| it.next().is_none())
                && fs::remove_dir(&old_folder).is_ok()
                && library.games[i].program_files.as_deref() == Some(old_folder.as_path())
            {
                library.games[i].program_files = None;
            }
        }
        library.games[i].folder = next_folder;
    }
    let game = &mut library.games[i];
    if let Some(exe) = patch.exe {
        game.exe = exe.replace('\\', "/");
        // Choosing the installed program completes the install.
        if !game.exe.is_empty() {
            game.setup = None;
        }
    }
    let game = game.clone();
    let game = library.present(game);
    library.save().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    crate::game_windows::tray::refresh(&_app);
    Ok(game)
}
#[cfg(not(windows))]
/// A disc image before anything runs from it: its label and size, the
/// programs its player would start, and the code page of the first.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscInspection {
    label: String,
    bytes: u64,
    programs: Vec<String>,
    codepage: u32,
}
#[cfg(not(windows))]
#[tauri::command]
pub async fn library_inspect_disc(path: PathBuf) -> Reply<DiscInspection> {
    let inspect = move || -> io::Result<DiscInspection> {
        let disc = adv_shell::Disc::open(&path, 'D')?;
        let programs = disc.programs();
        let codepage = match programs.first() {
            Some(program) => disc.codepage(program)?,
            None => 932,
        };
        Ok(DiscInspection {
            label: disc.label().to_owned(),
            bytes: fs::metadata(&path)?.len(),
            programs,
            codepage,
        })
    };
    let found = tauri::async_runtime::spawn_blocking(move || reply(inspect()));
    found.await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub fn library_add_install(
    state: Store<'_>,
    target: Option<PathBuf>,
    setup: String,
    codepage: u32,
    title: String,
) -> Reply<LibraryGame> {
    let mut library = state.lock().unwrap();
    let game = reply(library.add_install(target.as_deref(), &setup, codepage, &title))?;
    Ok(library.present(game))
}
#[tauri::command]
pub fn library_remove(app: AppHandle, state: Store<'_>, id: String) -> Reply<LibraryGame> {
    #[cfg(windows)]
    let _lease = app.state::<crate::game_storage::Activity>().acquire()?;
    let (removed, remaining) = {
        let mut lib = state.lock().unwrap();
        let removed = reply(lib.remove(&id))?;
        (removed, lib.games.clone())
    };
    if let Ok(data_dir) = app.path().app_data_dir() {
        tauri::async_runtime::spawn_blocking(move || {
            let _guard = crate::saves::lock_profiles();
            crate::saves::reconcile_all_shared_conflicts(&data_dir, &remaining);
        });
    }
    #[cfg(windows)]
    crate::game_windows::tray::refresh(&app);
    Ok(present_game(removed))
}
#[tauri::command]
pub fn library_reorder(state: Store<'_>, ids: Vec<String>) -> Reply<()> {
    reply(state.lock().unwrap().reorder(&ids))
}
#[tauri::command]
pub fn library_restore(
    _app: AppHandle,
    state: Store<'_>,
    game: LibraryGame,
    index: usize,
) -> Reply<()> {
    reply(state.lock().unwrap().restore(game, index))?;
    #[cfg(windows)]
    crate::game_windows::tray::refresh(&_app);
    Ok(())
}
#[tauri::command]
pub fn library_records(state: Store<'_>) -> Reply<Vec<PlayRecord>> {
    let mut library = state.lock().unwrap();
    if library.prune(now()) {
        library.save().map_err(|e| e.to_string())?;
    }
    Ok(library
        .records
        .iter()
        .cloned()
        .map(present_record)
        .collect())
}
#[tauri::command]
pub fn library_reimport(
    _app: AppHandle,
    state: Store<'_>,
    record_id: String,
    folder: PathBuf,
    exe: String,
    codepage: u32,
) -> Reply<LibraryGame> {
    let mut library = state.lock().unwrap();
    let game = reply(library.reimport(&record_id, &folder, &exe, codepage))?;
    #[cfg(windows)]
    crate::game_windows::tray::refresh(&_app);
    Ok(library.present(game))
}
#[tauri::command]
pub fn library_delete_record(state: Store<'_>, id: String) -> Reply<()> {
    reply(state.lock().unwrap().delete_record(&id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old_container_path(id: &str, suffix: &str) -> PathBuf {
        Path::new(
            "/private/var/mobile/Containers/Data/Application/old-container/Library/Application Support/org.hitode.launcher/imports",
        )
        .join(id)
        .join(suffix)
    }

    fn stale_game(id: &str, suffix: &str, exe: &str) -> LibraryGame {
        LibraryGame {
            id: id.into(),
            title: "Game".into(),
            folder: old_container_path(id, suffix),
            exe: exe.into(),
            codepage: 932,
            ..LibraryGame::default()
        }
    }

    // spec: HOST-LIB-7
    #[test]
    fn load_rebinds_managed_games_and_program_files_after_container_change() {
        let dir = std::env::temp_dir().join(format!(
            "adv-library-{}-container-rebind",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let app = dir.join("current-app-data");
        let parent_copy = app.join("imports/a1b2c3d4e5f60708");
        let child_copy = app.join("imports/a1b2c3d4e5f60709");
        let pending_copy = app.join("imports/a1b2c3d4e5f60710");
        let missing_program_files_copy = app.join("imports/a1b2c3d4e5f60717");
        fs::create_dir_all(parent_copy.join("Brand/Game")).unwrap();
        fs::write(parent_copy.join("Brand/Game/game.exe"), b"exe").unwrap();
        fs::create_dir_all(child_copy.join("Brand/Game/Installed")).unwrap();
        fs::write(child_copy.join("Brand/Game/game.exe"), b"exe").unwrap();
        fs::create_dir_all(&pending_copy).unwrap();
        fs::create_dir_all(missing_program_files_copy.join("Brand/Game")).unwrap();
        fs::write(
            missing_program_files_copy.join("Brand/Game/game.exe"),
            b"exe",
        )
        .unwrap();

        let mut parent_pf = stale_game("a1b2c3d4e5f60708", "Brand/Game", "game.exe");
        parent_pf.program_files = Some(old_container_path("a1b2c3d4e5f60708", ""));
        let mut child_pf = stale_game("a1b2c3d4e5f60709", "Brand/Game", "game.exe");
        child_pf.program_files = Some(old_container_path(
            "a1b2c3d4e5f60709",
            "Brand/Game/Installed",
        ));
        let mut pending = stale_game("a1b2c3d4e5f60710", "", "");
        pending.setup = Some("SETUP.EXE".into());
        pending.program_files = Some(old_container_path("a1b2c3d4e5f60710", ""));
        let mut missing_program_files = stale_game("a1b2c3d4e5f60717", "Brand/Game", "game.exe");
        missing_program_files.program_files =
            Some(old_container_path("a1b2c3d4e5f60717", "Brand/Game/Deleted"));
        let library = Library {
            version: 1,
            track_play_time: true,
            games: vec![parent_pf, child_pf, pending, missing_program_files],
            records: vec![],
            path: app.join("library.json"),
        };
        library.save().unwrap();

        let loaded = Library::load(app.clone()).unwrap();
        assert_eq!(
            loaded.games[0].folder,
            fs::canonicalize(parent_copy.join("Brand/Game")).unwrap()
        );
        assert_eq!(
            loaded.games[0].program_files,
            Some(fs::canonicalize(&parent_copy).unwrap())
        );
        assert_eq!(
            loaded.games[1].folder,
            fs::canonicalize(child_copy.join("Brand/Game")).unwrap()
        );
        assert_eq!(
            loaded.games[1].program_files,
            Some(fs::canonicalize(child_copy.join("Brand/Game/Installed")).unwrap())
        );
        assert_eq!(
            loaded.games[2].folder,
            fs::canonicalize(&pending_copy).unwrap()
        );
        assert_eq!(
            loaded.games[2].program_files,
            Some(fs::canonicalize(&pending_copy).unwrap())
        );
        assert_eq!(loaded.games[3].program_files, None);
        assert_eq!(offline(&loaded.games[0].folder), None);

        let saved = fs::read_to_string(app.join("library.json")).unwrap();
        assert!(!saved.contains("old-container"));
        let reloaded = Library::load(app).unwrap();
        assert_eq!(reloaded.games[0].folder, loaded.games[0].folder);
        assert_eq!(
            reloaded.games[0].program_files,
            loaded.games[0].program_files
        );
        assert_eq!(reloaded.games[3].program_files, None);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-7
    #[test]
    fn rebind_rejects_missing_or_escaping_executables_and_non_container_paths() {
        let dir = std::env::temp_dir().join(format!(
            "adv-library-{}-container-rebind-invalid",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let app = dir.join("app");
        let ids = ["a1b2c3d4e5f60711", "a1b2c3d4e5f60712", "a1b2c3d4e5f60713"];
        for id in ids {
            let game = app.join("imports").join(id).join("Game");
            fs::create_dir_all(&game).unwrap();
            fs::write(game.join("game.exe"), b"exe").unwrap();
        }
        let outside = dir.join("outside.exe");
        fs::write(&outside, b"exe").unwrap();
        fs::write(app.join("imports/a1b2c3d4e5f60711/outside.exe"), b"exe").unwrap();
        let mut games = vec![
            stale_game(ids[0], "Game", "../outside.exe"),
            stale_game(ids[1], "Game", outside.to_str().unwrap()),
            stale_game(ids[2], "Game", "missing.exe"),
        ];
        assert!(!rebind_managed_copies(&app, &mut games));
        for (game, id) in games.iter().zip(ids) {
            assert_eq!(game.folder, old_container_path(id, "Game"));
        }

        assert!(ios_imports_prefix(Path::new(
            "Containers/Data/Application/container/Library/Application Support/org.hitode.launcher/imports/id/Game"
        ))
        .is_none());
        assert!(
            ios_imports_prefix(Path::new(
                "/mounted/mac/Library/Application Support/org.hitode.launcher/imports/id/Game"
            ))
            .is_none()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    // spec: HOST-LIB-7
    #[test]
    fn rebind_rejects_copy_root_and_executable_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "adv-library-{}-container-rebind-symlinks",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let app = dir.join("app");
        let imports = app.join("imports");
        let linked_copy = imports.join("a1b2c3d4e5f60714");
        let real_copy = imports.join("a1b2c3d4e5f60715");
        let exe_copy = imports.join("a1b2c3d4e5f60716");
        fs::create_dir_all(real_copy.join("Game")).unwrap();
        fs::write(real_copy.join("Game/game.exe"), b"exe").unwrap();
        symlink(&real_copy, &linked_copy).unwrap();
        fs::create_dir_all(exe_copy.join("Game")).unwrap();
        let outside = dir.join("outside.exe");
        fs::write(&outside, b"exe").unwrap();
        symlink(&outside, exe_copy.join("Game/game.exe")).unwrap();

        let mut games = vec![
            stale_game("a1b2c3d4e5f60714", "Game", "game.exe"),
            stale_game("a1b2c3d4e5f60716", "Game", "game.exe"),
        ];
        assert!(!rebind_managed_copies(&app, &mut games));
        assert_eq!(
            games[0].folder,
            old_container_path("a1b2c3d4e5f60714", "Game")
        );
        assert_eq!(
            games[1].folder,
            old_container_path("a1b2c3d4e5f60716", "Game")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn immersive_cover_and_work_banner_join_unified_cover_storage() {
        let base =
            std::env::temp_dir().join(format!("hitode-lib-immersive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let app = base.join("app");
        let game_dir = base.join("game");
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(game_dir.join("game.exe"), b"MZ").unwrap();
        let mut lib = Library::load(app.clone()).unwrap();
        let game = lib.add(&game_dir, "game.exe", 932, "Display").unwrap();

        let banner_file =
            crate::covers::store(&app, "nm11b", "image/webp", b"RIFF1234WEBP").unwrap();
        let mut nm: Work = serde_json::from_value(serde_json::json!({
            "source": "nextmoe",
            "id": "11",
            "title": "Display"
        }))
        .unwrap();
        nm.banner = Some(banner_file.clone());
        lib.link_work(&game.id, None, nm, "Display".into()).unwrap();

        let immersive_file =
            crate::covers::store(&app, "immersive", "image/png", b"\x89PNG\r\n\x1a\nimg").unwrap();
        let updated = lib
            .set_immersive_cover(&game.id, Some(immersive_file.clone()), false)
            .unwrap();
        assert_eq!(
            updated.immersive_cover.as_deref(),
            Some(immersive_file.as_str())
        );

        let refs = lib.referenced_covers();
        assert!(refs.contains(&banner_file));
        assert!(refs.contains(&immersive_file));
        assert_eq!(crate::covers::orphan_bytes(&app, &refs, false).unwrap(), 0);

        lib.set_immersive_cover(&game.id, None, false).unwrap();
        assert!(
            !crate::covers::directory(&app)
                .join(&immersive_file)
                .exists()
        );
        assert!(crate::covers::directory(&app).join(&banner_file).exists());

        fs::remove_dir_all(base).unwrap();
    }
    fn fixture(name: &str) -> (PathBuf, Library) {
        let dir = std::env::temp_dir().join(format!("adv-library-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lib = Library::load(dir.join("app")).unwrap();
        (dir, lib)
    }
    // spec: HOST-LIB-13
    #[test]
    fn replacing_custom_covers_reclaims_previous_images_and_all_upscales() {
        use crate::covers;
        let (dir, mut lib) = fixture("replace-covers");
        let app = dir.join("app");
        let root = covers::directory(&app);
        let game = lib.add(&dir, "game.exe", 932, "Display").unwrap();
        let default = covers::store(&app, "v17", "image/png", b"default").unwrap();
        lib.set_metadata(
            &game.id,
            Some(crate::metadata::Novel {
                id: "v17".into(),
                title: "Title".into(),
                cover: Some(default.clone()),
                ..Default::default()
            }),
            None,
        )
        .unwrap();
        let mut previous = Vec::new();
        for image in [b"A", b"B", b"C"] {
            let current = covers::store(&app, "custom", "image/png", image).unwrap();
            lib.set_custom_cover(&game.id, Some(current.clone()), false)
                .unwrap();
            for path in previous.drain(..) {
                assert!(!Path::new(&path).exists());
            }
            assert!(root.join(&default).is_file());
            previous.push(root.join(&current));
            let name = covers::upscaled_cache_name(&current).unwrap();
            for filter in covers::UPSCALED_FILTERS {
                let path = covers::upscaled_path(&app, filter, &name).unwrap();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"upscaled").unwrap();
                previous.push(path);
            }
            lib = Library::load(app.clone()).unwrap();
            assert_eq!(
                lib.referenced_covers(),
                HashSet::from([default.clone(), current])
            );
            assert!(previous.iter().all(|path| path.is_file()));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-VNDB-1
    #[test]
    fn custom_cover_survives_linking_archival_and_protected_refresh() {
        let (dir, mut lib) = fixture("custom-cover");
        let app = dir.join("app");
        let game = lib.add(&dir, "game.exe", 932, "Display").unwrap();
        let file = crate::covers::store(&app, "custom", "image/png", b"custom").unwrap();
        lib.set_custom_cover(&game.id, Some(file.clone()), false)
            .unwrap();
        let mut vn = crate::metadata::Novel {
            id: "v17".into(),
            title: "Database".into(),
            cover: Some(crate::covers::store(&app, "v17", "image/png", b"default").unwrap()),
            ..Default::default()
        };
        lib.set_metadata(&game.id, Some(vn.clone()), None).unwrap();
        assert!(lib.refresh_cover(&game.id, vn.clone(), false).is_err());
        lib.games[0].play_seconds = 1;
        lib.remove(&game.id).unwrap();
        let mut lib = Library::load(app.clone()).unwrap();
        crate::covers::prune_orphans(&app, &lib.referenced_covers()).unwrap();
        let restored = lib.add(&dir, "game.exe", 932, "Display").unwrap();
        assert_eq!(restored.custom_cover.as_ref(), Some(&file));
        let path = crate::covers::directory(&app).join(&file);
        assert!(path.is_file());
        let cover = vn.cover.take();
        assert!(lib.refresh_cover(&game.id, vn.clone(), true).is_err());
        assert!(path.is_file());
        vn.cover = cover;
        let refreshed = lib.refresh_cover(&game.id, vn, true).unwrap();
        assert_eq!(refreshed.title, "Display");
        assert!(refreshed.custom_cover.is_none());
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    impl Library {
        fn set_metadata(
            &mut self,
            id: &str,
            novel: Option<crate::metadata::Novel>,
            title: Option<String>,
        ) -> io::Result<LibraryGame> {
            self.update_artwork(id, novel, title, None)
        }
    }

    fn work(source: &str, id: &str, vndb: Option<&str>) -> Work {
        serde_json::from_value(serde_json::json!({
            "source": source, "id": id, "title": "Title", "vndb": vndb
        }))
        .unwrap()
    }

    // spec: HOST-VNDB-3
    #[test]
    fn libraries_without_other_sources_load_and_unknown_sources_are_skipped() {
        let (dir, mut lib) = fixture("works-compat");
        let path = dir.join("app/library.json");
        let game = lib.add(&dir, "game.exe", 932, "Display").unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("\"works\""));
        assert!(
            Library::load(dir.join("app")).unwrap().games[0]
                .works
                .is_empty()
        );
        lib.link_work(
            &game.id,
            None,
            work("bangumi", "41", None),
            "Display".into(),
        )
        .unwrap();
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let works = raw["games"][0]["works"].as_array_mut().unwrap();
        works.push(serde_json::json!({"source": "later", "id": 5}));
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let loaded = Library::load(dir.join("app")).unwrap();
        assert_eq!(loaded.games[0].works.len(), 1);
        raw["games"][0]["works"] = serde_json::json!("damaged");
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert_eq!(Library::load(dir.join("app")).unwrap().games.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-VNDB-3
    #[test]
    fn other_sources_follow_the_linked_work() {
        let (dir, mut lib) = fixture("works-link");
        let app = dir.join("app");
        let game = lib.add(&dir, "game.exe", 932, "Display").unwrap();
        let novel = |id: &str| crate::metadata::Novel {
            id: id.into(),
            ..Default::default()
        };
        let key = |lib: &Library| crate::metadata::Key::of(&lib.games[0]).unwrap();
        assert!(!lib.games[0].has_cover());

        // A game VNDB does not list keeps its cover from the other source.
        let mut alone = work("bangumi", "41", None);
        let cover = crate::covers::store(&app, "bangumi41", "image/png", b"cover").unwrap();
        alone.cover = Some(cover.clone());
        lib.link_work(&game.id, None, alone, "Renamed".into())
            .unwrap();
        assert!(lib.referenced_covers().contains(&cover));
        assert!(lib.games[0].has_cover());
        let before = key(&lib);
        lib.add_works(&game.id, &before, None, vec![work("nextmoe", "7", None)])
            .unwrap();
        lib.set_custom_cover(&game.id, None, false).unwrap();
        assert_eq!(lib.games[0].works.len(), 2);

        // Only a picture the game shows can mark it as adult.
        let mut adult = work("nextmoe", "7", None);
        adult.image = Some(crate::metadata::Image {
            sexual: 2.0,
            ..Default::default()
        });
        lib.add_works(&game.id, &before, None, vec![adult.clone()])
            .unwrap();
        assert!(!lib.games[0].nsfw);
        adult.cover = Some(crate::covers::store(&app, "nextmoe7", "image/png", b"n").unwrap());
        lib.add_works(&game.id, &before, None, vec![adult]).unwrap();
        assert!(lib.games[0].nsfw);

        // VNDB lists the work later: its entry joins, and the link, the title
        // and the cover stay.
        let mut listed = Library::load(app.clone()).unwrap();
        listed
            .add_works(&game.id, &before, Some(novel("v1")), vec![])
            .unwrap();
        assert_eq!(listed.games[0].vndb.as_ref().unwrap().id, "v1");
        assert_eq!(listed.games[0].works[0].id, "41");
        assert_eq!(listed.games[0].works[0].cover.as_ref(), Some(&cover));
        assert_eq!(listed.games[0].title, "Renamed");
        lib = Library::load(app.clone()).unwrap();
        lib.unlink(&game.id, None).unwrap();
        let mut alone = work("bangumi", "41", None);
        alone.cover = Some(crate::covers::store(&app, "bangumi41", "image/png", b"cover").unwrap());
        lib.link_work(&game.id, None, alone, "Renamed".into())
            .unwrap();

        // Another entry replaces the link and keeps only what is joined to it.
        let mut nextmoe = work("nextmoe", "9", None);
        nextmoe.bangumi = Some("41".into());
        lib.link_work(&game.id, None, nextmoe.clone(), "Renamed".into())
            .unwrap();
        let ids = |lib: &Library| -> Vec<String> {
            lib.games[0].works.iter().map(|w| w.id.clone()).collect()
        };
        assert_eq!(ids(&lib), ["9", "41"]);
        lib.link_work(
            &game.id,
            None,
            work("bangumi", "50", None),
            "Renamed".into(),
        )
        .unwrap();
        assert_eq!(ids(&lib), ["50"]);
        nextmoe.bangumi = None;
        lib.add_works(&game.id, &key(&lib), None, vec![nextmoe])
            .unwrap();

        // A later VNDB link becomes the key and keeps what the user linked.
        lib.set_metadata(&game.id, Some(novel("v1")), None).unwrap();
        assert_eq!(lib.games[0].works.len(), 2);
        assert!(lib.add_works(&game.id, &before, None, vec![]).is_err());

        // Another work drops the entries of the old one.
        lib.set_metadata(&game.id, Some(novel("v2")), None).unwrap();
        assert!(lib.games[0].works.is_empty());
        assert!(!crate::covers::directory(&app).join(&cover).exists());

        // An entry that names a VNDB work moves the link there.
        lib.link_work(
            &game.id,
            Some(novel("v3")),
            work("nextmoe", "8", Some("v3")),
            "Renamed".into(),
        )
        .unwrap();
        lib.link_work(
            &game.id,
            None,
            work("bangumi", "42", None),
            "Renamed".into(),
        )
        .unwrap();
        assert_eq!(lib.games[0].works.len(), 2);
        lib.unlink(&game.id, Some(crate::metadata::Source::Bangumi))
            .unwrap();
        assert_eq!(lib.games[0].works[0].id, "8");
        lib.games[0].play_seconds = 1;
        lib.remove(&game.id).unwrap();
        let mut lib = Library::load(app).unwrap();
        lib.add(&dir, "game.exe", 932, "Renamed").unwrap();
        assert_eq!(lib.games[0].works.len(), 1);
        let unlinked = lib.unlink(&game.id, None).unwrap();
        assert!(unlinked.vndb.is_none() && unlinked.works.is_empty());
        assert_eq!(unlinked.title, "Renamed");
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-VNDB-1
    #[test]
    fn metadata_round_trip_preserves_display_names_and_game_state() {
        let (dir, mut lib) = fixture("vndb");
        let game = lib.add(&dir, "game.exe", 932, "My title").unwrap();
        let vn = crate::metadata::Novel {
            id: "v17".into(),
            title: "Database title".into(),
            image: Some(crate::metadata::Image {
                sexual: 2.0,
                ..Default::default()
            }),
            cover: Some("data:image/png;base64,AA==".into()),
            ..Default::default()
        };
        lib.set_metadata(&game.id, Some(vn.clone()), None).unwrap();
        let mut loaded = Library::load(dir.join("app")).unwrap();
        assert_eq!(loaded.games[0].title, "My title");
        assert!(loaded.games[0].nsfw);
        loaded.games[0].nsfw = false;
        let stored_cover = loaded.games[0]
            .vndb
            .as_ref()
            .unwrap()
            .cover
            .clone()
            .unwrap();
        assert!(crate::covers::valid_name(&stored_cover));
        let cover_path = crate::covers::directory(&dir.join("app")).join(&stored_cover);
        assert_eq!(fs::read(&cover_path).unwrap(), &[0]);
        let presented = present_game(loaded.games[0].clone());
        assert_eq!(
            presented.vndb.as_ref().unwrap().cover.as_deref(),
            Some(crate::covers::url_for(&stored_cover).as_str())
        );
        // Legacy inline data URI in library.json migrates out to covers/ on load.
        let mut raw: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("app/library.json")).unwrap()).unwrap();
        raw["games"][0]["vndb"]["cover"] =
            serde_json::Value::String("data:image/png;base64,AA==".into());
        fs::write(
            dir.join("app/library.json"),
            serde_json::to_vec(&raw).unwrap(),
        )
        .unwrap();
        let migrated = Library::load(dir.join("app")).unwrap();
        assert_eq!(
            migrated.games[0].vndb.as_ref().unwrap().cover.as_deref(),
            Some(stored_cover.as_str())
        );
        assert!(
            !fs::read_to_string(dir.join("app/library.json"))
                .unwrap()
                .contains("data:image/")
        );
        loaded
            .set_metadata(&game.id, Some(vn), Some("Custom name".into()))
            .unwrap();
        assert_eq!(loaded.games[0].title, "Custom name");
        assert!(!loaded.games[0].nsfw);
        assert!(loaded.games[0].vndb.is_some());
        // Unlinking keeps the display name and game files, and drops the unreferenced cover file.
        loaded.set_metadata(&game.id, None, None).unwrap();
        assert!(loaded.games[0].vndb.is_none());
        assert!(!cover_path.exists());
        assert_eq!(loaded.games[0].title, "Custom name");
        assert_eq!(loaded.games[0].folder, game.folder);
        assert_eq!(loaded.games[0].exe, game.exe);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-VNDB-8, HOST-LIB-6
    #[test]
    fn failed_tracking_change_keeps_the_committed_setting_and_can_retry() {
        let (dir, mut lib) = fixture("tracking-write");
        lib.track_play_time = false;
        lib.save().unwrap();
        let tmp = lib.path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(lib.change_tracking(true).is_err());
        assert!(!lib.track_play_time);
        assert!(!Library::load(dir.join("app")).unwrap().track_play_time);
        fs::remove_dir(tmp).unwrap();
        lib.change_tracking(true).unwrap();
        assert!(Library::load(dir.join("app")).unwrap().track_play_time);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-3, HOST-LIB-6
    #[test]
    fn disabling_tracking_keeps_last_run_but_not_play_statistics() {
        let (dir, mut lib) = fixture("tracking");
        pe(&dir, "game.exe", 0x14c, 100);
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        lib.track_play_time = false;
        lib.save().unwrap();
        let mut lib = Library::load(dir.join("app")).unwrap();
        assert!(!lib.track_play_time);
        let run = LastRun {
            ended: now(),
            summary: None,
            error: None,
        };
        lib.finished(&game.id, 600, run.clone()).unwrap();
        let game = &lib.games[0];
        assert_eq!(game.play_seconds, 0);
        assert!(game.sessions.is_empty() && game.daily.is_empty());
        assert_eq!(game.last_run.as_ref(), Some(&run));
        assert_eq!(game.last_played, Some(run.ended));
        lib.track_play_time = true;
        lib.finished(&lib.games[0].id.clone(), 60, run).unwrap();
        assert_eq!(lib.games[0].play_seconds, 60);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-2
    #[test]
    fn suggestion_skips_installers_bundles_and_console_programs() {
        let dir =
            std::env::temp_dir().join(format!("adv-launcher-packaged-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // One section at file offset 512 of `raw` bytes, subsystem `sub`.
        let exe = |name: &str, section: &[u8; 8], raw: u32, size: usize, sub: u16| {
            let mut bytes = vec![0; size];
            bytes[..2].copy_from_slice(b"MZ");
            bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
            bytes[64..68].copy_from_slice(b"PE\0\0");
            bytes[68..70].copy_from_slice(&0x14cu16.to_le_bytes());
            bytes[70..72].copy_from_slice(&1u16.to_le_bytes());
            bytes[84..86].copy_from_slice(&224u16.to_le_bytes());
            bytes[156..158].copy_from_slice(&sub.to_le_bytes());
            let at = 64 + 24 + 224;
            bytes[at..at + 8].copy_from_slice(section);
            bytes[at + 16..at + 20].copy_from_slice(&raw.to_le_bytes());
            bytes[at + 20..at + 24].copy_from_slice(&512u32.to_le_bytes());
            fs::write(dir.join(name), bytes).unwrap();
        };
        exe("game.exe", b".text\0\0\0", 3000, 3512, 2);
        exe("patch.exe", b".ndata\0\0", 512, 1024 * 8, 2);
        exe("tool.exe", b".text\0\0\0", 512, 1024 * 6, 2);
        exe("console.exe", b".text\0\0\0", 4000, 4512, 3);
        let found = inspect(&Vec::new(), &dir).unwrap();
        let suggested = found.suggested.map(|i| found.exes[i].path.as_str());
        assert_eq!(suggested, Some("game.exe"));
        // A program carrying its engine's archive is still the game.
        fs::remove_file(dir.join("game.exe")).unwrap();
        exe("live.exe", b".text\0\0\0", 512, 1024 * 8, 2);
        let mut live = fs::read(dir.join("live.exe")).unwrap();
        live[1024..1026].copy_from_slice(b"vf");
        fs::write(dir.join("live.exe"), live).unwrap();
        let found = inspect(&Vec::new(), &dir).unwrap();
        let suggested = found.suggested.map(|i| found.exes[i].path.as_str());
        assert_eq!(suggested, Some("live.exe"));
        fs::remove_dir_all(dir).unwrap();
    }
    fn pe(dir: &Path, name: &str, machine: u16, size: usize) {
        let mut bytes = vec![0; size];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        bytes[68..70].copy_from_slice(&machine.to_le_bytes());
        fs::write(dir.join(name), bytes).unwrap();
    }
    // spec: HOST-LIB-1, HOST-LIB-3
    #[test]
    fn storage_and_play_session_lifecycle() {
        let (dir, mut lib) = fixture("storage");
        pe(&dir, "game.exe", 0x14c, 80);
        let game = lib.add(&dir, "game.exe", 936, "Game").unwrap();
        let duplicate = lib.add(&dir.join("."), "GAME.EXE", 932, "X").unwrap();
        assert_eq!(duplicate.id, game.id);
        let (exe, data, cp) = lib.launch(&game.id).unwrap();
        assert_eq!(exe, fs::canonicalize(&dir).unwrap().join("game.exe"));
        assert_eq!(data, dir.join("app/games").join(&game.id));
        assert_eq!(cp, 936);
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("save"), b"save").unwrap();
        for (ended, seconds) in [(1, 10), (MONTH + 1, 20), (MONTH + 2, 30)] {
            lib.finished(
                &game.id,
                seconds,
                LastRun {
                    ended,
                    summary: None,
                    error: None,
                },
            )
            .unwrap();
        }
        let app_dir = dir.join("app");
        let saved = fs::read_to_string(&lib.path).unwrap();
        assert!(!saved.contains("offline") && !saved.contains("external"));
        let loaded = Library::load(app_dir.clone()).unwrap();
        assert_eq!(loaded.games[0].last_played, Some(MONTH + 2));
        assert_eq!(loaded.games[0].play_seconds, 60);
        assert_eq!(loaded.games[0].sessions.len(), 2);
        let removed = lib.remove(&game.id).unwrap();
        assert!(Library::load(app_dir.clone()).unwrap().games.is_empty());
        assert!(exe.exists() && data.join("save").exists());
        lib.restore(removed.clone(), 99).unwrap();
        assert!(lib.restore(removed, 0).is_err());
        assert_eq!(Library::load(app_dir.clone()).unwrap().games[0].id, game.id);
        fs::write(&lib.path, b"broken").unwrap();
        assert!(Library::load(app_dir.clone()).unwrap().games.is_empty());
        let entries = fs::read_dir(app_dir).unwrap();
        for entry in entries.map(|e| e.unwrap()) {
            if entry.path().is_file() {
                let name = entry.file_name();
                assert!(name.to_string_lossy().starts_with("library.json.bad-"));
                assert_eq!(fs::read(entry.path()).unwrap(), b"broken");
            }
        }
        assert_eq!(offline(&dir), None);
        assert_eq!(offline(&dir.join("missing")), Some("missing"));
        let volume = Path::new("/Volumes").join(dir.file_name().unwrap());
        assert_eq!(offline(&volume.join("game")), Some("disk"));
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-10
    // spec: WINE-SES-12
    #[test]
    fn a_pending_install_keeps_its_setup_and_program_files_until_reloaded() {
        let (dir, mut lib) = fixture("install");
        let target = dir.join("Installed Game");
        let game = lib
            .add_install(Some(&target), r"D:\SETUP.EXE", 932, "Disc title") // privacy: allow authored guest path
            .unwrap();
        assert!(target.is_dir());
        assert_eq!(game.exe, "");
        let loaded = Library::load(dir.join("app")).unwrap();
        let (setup, program_files) = loaded.installation(&game.id).unwrap();
        assert_eq!(setup.as_deref(), Some(r"D:\SETUP.EXE")); // privacy: allow authored guest path
        assert_eq!(program_files, Some(fs::canonicalize(&target).unwrap()));
        let beside = lib
            .add_install(None, r"D:\SETUP.EXE", 932, "Other") // privacy: allow authored guest path
            .unwrap();
        assert!(
            beside
                .folder
                .starts_with(fs::canonicalize(dir.join("app/imports")).unwrap())
        );
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-7
    #[test]
    fn load_migrates_legacy_installed_folders_into_managed_imports() {
        let dir = std::env::temp_dir().join(format!(
            "adv-library-{}-migrate-installed",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let app = dir.join("app");
        let legacy_game = app.join("installed/a1b2c3d4e5f60708");
        let legacy_orphan = app.join("installed/deadbeef00001111");
        fs::create_dir_all(legacy_game.join("Brand")).unwrap();
        fs::write(legacy_game.join("Brand/game.exe"), b"exe").unwrap();
        fs::create_dir_all(&legacy_orphan).unwrap();
        fs::write(legacy_orphan.join("leftover.dat"), b"data").unwrap();
        let legacy_canon = fs::canonicalize(&legacy_game).unwrap();
        let lib = Library {
            version: 1,
            track_play_time: true,
            games: vec![LibraryGame {
                id: "a1b2c3d4e5f60708".into(),
                title: "Installed".into(),
                folder: legacy_canon.clone(),
                exe: "Brand/game.exe".into(),
                codepage: 932,
                program_files: Some(legacy_canon),
                ..LibraryGame::default()
            }],
            records: vec![],
            path: app.join("library.json"),
        };
        lib.save().unwrap();

        let loaded = Library::load(app.clone()).unwrap();
        let expected = fs::canonicalize(app.join("imports/a1b2c3d4e5f60708")).unwrap();
        assert_eq!(loaded.games[0].folder, expected);
        assert_eq!(loaded.games[0].program_files, Some(expected));
        assert!(app.join("imports/deadbeef00001111/leftover.dat").is_file());
        assert!(!app.join("installed").exists());

        let reloaded = Library::load(app).unwrap();
        assert_eq!(reloaded.games[0].folder, loaded.games[0].folder);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn reorder_persists_a_full_permutation_only() {
        let (dir, mut lib) = fixture("reorder");
        let ids: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|name| {
                fs::create_dir_all(dir.join(name)).unwrap();
                lib.add(&dir.join(name), "game.exe", 932, name).unwrap().id
            })
            .collect();
        let order = vec![ids[2].clone(), ids[0].clone(), ids[1].clone()];
        lib.reorder(&order).unwrap();
        let ids_of = |lib: &Library| lib.games.iter().map(|g| g.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids_of(&Library::load(dir.join("app")).unwrap()), order);
        for bad in [
            vec![ids[0].clone(), ids[1].clone()],
            vec![ids[0].clone(), ids[0].clone(), ids[1].clone()],
            vec![ids[0].clone(), ids[1].clone(), "other".into()],
        ] {
            assert!(lib.reorder(&bad).is_err());
        }
        assert_eq!(ids_of(&lib), order);
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-2
    #[test]
    fn candidates_suggestion_and_scan() {
        let (dir, mut lib) = fixture("candidates");
        pe(&dir, "Setup.exe", 0x14c, 300);
        pe(&dir, "large.exe", 0x8664, 200);
        pe(&dir, "game_chs.EXE", 0x14c, 100);
        pe(&dir, "config.exe", 0x14c, 90);
        pe(&dir, "odd.exe", 0xaa64, 80);
        fs::write(dir.join("invalid.exe"), b"invalid").unwrap();
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("nested/hidden.exe"), b"invalid").unwrap();
        let game = lib.add(&dir, "game_chs.EXE", 936, "Game").unwrap();
        #[cfg(unix)]
        {
            // An unreadable executable is skipped rather than failing the folder.
            use std::os::unix::fs::PermissionsExt;
            pe(&dir, "locked.exe", 0x14c, 500);
            fs::set_permissions(dir.join("locked.exe"), fs::Permissions::from_mode(0o0)).unwrap();
        }
        let found = inspect(&lib.known(), &dir).unwrap();
        let arch: Vec<_> = found.exes.iter().map(|e| e.arch).collect();
        assert_eq!(arch, ["x86", "x64", "x86", "x86", "other", "other"]);
        let expected = if cfg!(windows) { 1 } else { 2 };
        assert_eq!(found.suggested, Some(expected));
        assert_eq!(found.exes[2].codepage, 936);
        assert_eq!(found.in_library, Some(game.id));
        // A scan offers every candidate, not only the suggestion.
        let row = &scan(&lib.known(), dir.clone(), 1).unwrap()[0];
        assert_eq!(row.exes.len(), found.exes.len());
        assert_eq!(
            row.exe.as_ref().map(|e| &e.path),
            Some(&found.exes[expected].path)
        );
        fs::remove_file(dir.join("game_chs.EXE")).unwrap();
        // Without a 32-bit one the 64-bit program is the game, and not the
        // larger crash handler beside it.
        pe(&dir, "UnityCrashHandler64.exe", 0x8664, 400);
        let row = &scan(&lib.known(), dir.clone(), 1).unwrap()[0];
        assert!(!row.setup);
        assert_eq!(row.exe.as_ref().map(|e| e.path.as_str()), Some("large.exe"));
        fs::remove_file(dir.join("UnityCrashHandler64.exe")).unwrap();
        fs::remove_file(dir.join("large.exe")).unwrap();
        fs::remove_file(dir.join("odd.exe")).unwrap();
        fs::remove_file(dir.join("invalid.exe")).unwrap();
        assert!(inspect(&lib.known(), &dir).unwrap().suggested.is_none());
        assert!(scan(&lib.known(), dir.clone(), 1).unwrap()[0].setup);
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-1 HOST-SAVE-12
    #[cfg(windows)]
    #[test]
    fn library_add_unlinked_work_is_idempotent_by_work_key() {
        use unlinked::add_unlinked_work;
        let (dir, mut lib) = fixture("cloud-unlinked");
        for (key, title, exe) in [
            ("", "Example", ""),
            ("bad/key", "Example", ""),
            ("manual:one", "  ", ""),
            ("manual:one", "Example", "../play.exe"),
        ] {
            assert!(add_unlinked_work(&mut lib, key, title, exe, None).is_err());
        }
        assert!(lib.games.is_empty());
        let game =
            add_unlinked_work(&mut lib, "manual:one", "Example", "play.exe", Some(936)).unwrap();
        assert_eq!(game.offline, Some("unlinked"));
        assert!(game.folder.as_os_str().is_empty());
        let mut lib = Library::load(dir.join("app")).unwrap();
        let again = add_unlinked_work(&mut lib, "manual:one", "Other", "", None).unwrap();
        assert_eq!(again.id, game.id);
        assert_eq!(again.title, "Example");
        assert_eq!(again.codepage, 936);
        assert_eq!(again.offline, Some("unlinked"));
        assert_eq!(lib.games.len(), 1);
        let other = add_unlinked_work(&mut lib, "manual:two", "Example", "", None).unwrap();
        assert_ne!(other.id, game.id);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-1 HOST-LIB-2
    #[test]
    fn unlinked_preview_and_atomic_link() {
        let (dir, mut lib) = fixture("unlinked");
        let folder = dir.join("Test Game");
        fs::create_dir_all(&folder).unwrap();
        pe(&folder, "play.exe", 0x14c, 100);
        lib.games.push(LibraryGame {
            id: "abc".into(),
            title: "Test-Game".into(),
            exe: "PLAY.EXE".into(),
            favorite: true,
            play_seconds: 42,
            ..Default::default()
        });
        lib.save().unwrap();
        let mut lib = Library::load(dir.join("app")).unwrap();
        assert_eq!(present_game(lib.games[0].clone()).offline, Some("unlinked"));
        assert!(lib.launch("abc").is_err());
        let matches = unlinked::preview(
            &lib.games,
            &Default::default(),
            scan(&lib.known(), dir.clone(), 2).unwrap(),
        );
        assert_eq!(matches[0].confidence, "metadata");
        let m = matches[0].input.clone();
        assert!(unlinked::apply(&mut lib, vec![m.clone(), m.clone()]).is_err());
        assert!(lib.games[0].folder.as_os_str().is_empty());
        unlinked::apply(&mut lib, vec![m]).unwrap();
        let lib = Library::load(dir.join("app")).unwrap();
        assert_eq!(lib.games[0].play_seconds, 42);
        assert!(lib.games[0].favorite);
        assert!(lib.launch("abc").unwrap().0.is_file());
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-2
    #[test]
    fn scan_finds_nested_games_below_folders_with_executables() {
        let (dir, lib) = fixture("nested-games");
        pe(&dir, "Setup.exe", 0x14c, 300);
        for folder in ["game", "game/another", ".hidden"] {
            fs::create_dir(dir.join(folder)).unwrap();
            pe(&dir.join(folder), "play.exe", 0x14c, 100);
        }
        for (depth, expected) in [(1, vec!["", "game"]), (2, vec!["", "game", "game/another"])] {
            let found = scan(&lib.known(), dir.clone(), depth).unwrap();
            assert_eq!(
                found
                    .iter()
                    .map(|row| row.relative.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-6
    #[test]
    fn checkpoint_play_time_accumulates_single_session_across_checkpoints_and_completion() {
        let (dir, mut lib) = fixture("playtime-checkpoint");
        pe(&dir, "game.exe", 0x14c, 80);
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        let base = Local
            .with_ymd_and_hms(2026, 10, 14, 0, 0, 10)
            .unwrap()
            .timestamp_millis() as u64;
        lib.checkpoint_play_time(
            &game.id,
            7,
            &[PlaytimeSegment {
                ended: base - 20_000,
                seconds: 30,
            }],
        )
        .unwrap();
        lib.checkpoint_play_time(
            &game.id,
            7,
            &[PlaytimeSegment {
                ended: base,
                seconds: 30,
            }],
        )
        .unwrap();
        assert_eq!(lib.games[0].sessions.len(), 1);
        assert_eq!(lib.games[0].sessions[0].seconds, 60);
        assert_eq!(lib.games[0].play_seconds, 60);
        assert_eq!(lib.games[0].last_played, Some(base));
        assert!(lib.games[0].last_run.is_none());
        let saved = fs::read_to_string(&lib.path).unwrap();
        assert!(!saved.contains("session_gen") && !saved.contains("sessionGen"));

        let run = LastRun {
            ended: base + 15_000,
            summary: None,
            error: None,
        };
        lib.finished_session(
            &game.id,
            7,
            &[PlaytimeSegment {
                ended: base + 15_000,
                seconds: 15,
            }],
            run.clone(),
        )
        .unwrap();
        let loaded = Library::load(dir.join("app")).unwrap();
        assert_eq!(loaded.games[0].sessions.len(), 1);
        assert_eq!(loaded.games[0].sessions[0].seconds, 75);
        assert_eq!(loaded.games[0].sessions[0].ended, base + 15_000);
        assert_eq!(loaded.games[0].play_seconds, 75);
        assert_eq!(loaded.games[0].daily["2026-10-13"], 50);
        assert_eq!(loaded.games[0].daily["2026-10-14"], 25);
        assert_eq!(loaded.games[0].last_run.as_ref(), Some(&run));

        // A later run with a new generation appends a separate session entry.
        lib.checkpoint_play_time(
            &game.id,
            8,
            &[PlaytimeSegment {
                ended: base + 60_000,
                seconds: 20,
            }],
        )
        .unwrap();
        lib.finished_session(
            &game.id,
            8,
            &[],
            LastRun {
                ended: base + 60_500,
                summary: None,
                error: None,
            },
        )
        .unwrap();
        assert_eq!(lib.games[0].sessions.len(), 2);
        assert_eq!(lib.games[0].sessions[0].seconds, 75);
        assert_eq!(lib.games[0].sessions[1].seconds, 20);
        assert_eq!(lib.games[0].play_seconds, 95);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-6
    #[test]
    fn checkpoint_play_time_preserves_segment_dates_across_midnight_retry() {
        let (dir, mut lib) = fixture("playtime-checkpoint-midnight");
        pe(&dir, "game.exe", 0x14c, 80);
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        let day1_end = Local
            .with_ymd_and_hms(2026, 10, 13, 23, 59, 50)
            .unwrap()
            .timestamp_millis() as u64;
        let day2_end = Local
            .with_ymd_and_hms(2026, 10, 14, 0, 1, 20)
            .unwrap()
            .timestamp_millis() as u64;
        let tmp = lib.path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        let day1 = PlaytimeSegment {
            ended: day1_end,
            seconds: 40,
        };
        assert!(lib.checkpoint_play_time(&game.id, 9, &[day1]).is_err());
        assert_eq!(lib.games[0].play_seconds, 0);
        assert!(lib.games[0].daily.is_empty());
        assert!(lib.games[0].last_played.is_none());
        fs::remove_dir(tmp).unwrap();

        // Delayed flush of only day 1's segment keeps day 1's timestamp.
        lib.checkpoint_play_time(&game.id, 9, &[day1]).unwrap();
        assert_eq!(lib.games[0].last_played, Some(day1_end));
        assert_eq!(lib.games[0].sessions[0].ended, day1_end);
        assert_eq!(lib.games[0].daily["2026-10-13"], 40);
        assert!(!lib.games[0].daily.contains_key("2026-10-14"));

        // Retrying multiple segments attributes each to its own active date.
        let day2 = PlaytimeSegment {
            ended: day2_end,
            seconds: 25,
        };
        lib.checkpoint_play_time(&game.id, 10, &[day1, day2])
            .unwrap();
        assert_eq!(lib.games[0].play_seconds, 105);
        assert_eq!(lib.games[0].daily["2026-10-13"], 80);
        assert_eq!(lib.games[0].daily["2026-10-14"], 25);
        assert_eq!(lib.games[0].last_played, Some(day2_end));
        assert_eq!(lib.games[0].sessions[1].ended, day2_end);
        assert_eq!(lib.games[0].sessions[1].seconds, 65);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-6
    #[test]
    fn checkpoint_play_time_respects_disabled_tracking_and_rolls_back_on_save_error() {
        let (dir, mut lib) = fixture("playtime-checkpoint-guard");
        pe(&dir, "game.exe", 0x14c, 80);
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        let base = now();
        lib.track_play_time = false;
        lib.checkpoint_play_time(
            &game.id,
            3,
            &[PlaytimeSegment {
                ended: base,
                seconds: 120,
            }],
        )
        .unwrap();
        assert_eq!(lib.games[0].play_seconds, 0);
        assert!(lib.games[0].sessions.is_empty());
        assert!(lib.games[0].daily.is_empty());
        assert!(lib.games[0].last_played.is_none());

        lib.track_play_time = true;
        lib.checkpoint_play_time(
            &game.id,
            4,
            &[PlaytimeSegment {
                ended: base,
                seconds: 45,
            }],
        )
        .unwrap();
        let tmp = lib.path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(
            lib.checkpoint_play_time(
                &game.id,
                4,
                &[PlaytimeSegment {
                    ended: base + 15_000,
                    seconds: 15,
                }],
            )
            .is_err()
        );
        assert_eq!(lib.games[0].play_seconds, 45);
        assert_eq!(lib.games[0].sessions.len(), 1);
        assert_eq!(lib.games[0].sessions[0].seconds, 45);
        assert_eq!(lib.games[0].sessions[0].ended, base);
        assert_eq!(lib.games[0].daily.values().sum::<u64>(), 45);
        fs::remove_dir(tmp).unwrap();

        // Disabling tracking mid-run seals the existing session without adding more time.
        lib.track_play_time = false;
        lib.finished_session(
            &game.id,
            4,
            &[PlaytimeSegment {
                ended: base + 30_000,
                seconds: 30,
            }],
            LastRun {
                ended: base + 30_000,
                summary: None,
                error: None,
            },
        )
        .unwrap();
        assert_eq!(lib.games[0].play_seconds, 45);
        assert_eq!(lib.games[0].sessions.len(), 1);
        assert_eq!(lib.games[0].sessions[0].seconds, 45);
        assert!(lib.games[0].sessions[0].session_gen.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-1, HOST-LIB-3
    #[test]
    fn daily_splits_elapsed_seconds_at_local_midnight() {
        let tz = chrono::FixedOffset::east_opt(-5 * 3600).unwrap();
        let end = tz.with_ymd_and_hms(2026, 10, 14, 0, 0, 10).unwrap();
        let mut daily = BTreeMap::new();
        add_daily(&mut daily, end.timestamp_millis() as u64 + 500, 30, &tz);
        assert_eq!(daily["2026-10-13"], 20);
        assert_eq!(daily["2026-10-14"], 10);
        add_daily(&mut daily, end.timestamp_millis() as u64, 90_000, &tz);
        assert_eq!(daily.values().sum::<u64>(), 90_030);
    }
    // spec: HOST-LIB-1, HOST-LIB-3
    #[test]
    fn old_library_backfills_daily_once_and_defaults_last_run() {
        let (dir, mut lib) = fixture("migration");
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        let end = Local.with_ymd_and_hms(2026, 10, 13, 12, 0, 0).unwrap();
        lib.games[0].sessions.push(PlaySession {
            ended: end.timestamp_millis() as u64,
            seconds: 15,
            session_gen: None,
        });
        lib.save().unwrap();
        assert!(
            Library::load(dir.join("app")).unwrap().games[0]
                .daily
                .is_empty()
        );
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&lib.path).unwrap()).unwrap();
        let fields = json["games"][0].as_object_mut().unwrap();
        fields.remove("daily");
        fields.remove("lastRun");
        fs::write(&lib.path, serde_json::to_vec(&json).unwrap()).unwrap();
        let mut loaded = Library::load(dir.join("app")).unwrap();
        assert_eq!(loaded.games[0].daily["2026-10-13"], 15);
        assert!(loaded.games[0].last_run.is_none());
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&lib.path).unwrap()).unwrap();
        assert_eq!(stored["games"][0]["daily"]["2026-10-13"], 15);
        loaded.prune(end.timestamp_millis() as u64 + MONTH + 1);
        loaded.save().unwrap();
        let reloaded = Library::load(dir.join("app")).unwrap();
        assert_eq!(reloaded.games[0].daily["2026-10-13"], 15);
        assert!(reloaded.games[0].sessions.is_empty());
        assert_eq!(reloaded.games[0].id, game.id);
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-3
    #[test]
    fn last_run_round_trips_summary_and_error() {
        let (dir, mut lib) = fixture("last-run");
        let game = lib.add(&dir, "game.exe", 932, "Game").unwrap();
        for run in [
            LastRun {
                ended: now(),
                summary: Some(adv_report::RunSummary::default()),
                error: None,
            },
            LastRun {
                ended: now(),
                summary: None,
                error: Some("execution failed".into()),
            },
        ] {
            lib.finished(&game.id, 1, run.clone()).unwrap();
            let loaded = Library::load(dir.join("app")).unwrap();
            assert_eq!(loaded.games[0].last_run, Some(run));
        }
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: HOST-LIB-2
    #[test]
    fn discovery_matches_the_selected_executable() {
        let (dir, mut lib) = fixture("exe-matching");
        pe(&dir, "other.exe", 0x14c, 80);
        pe(&dir, "game.exe", 0x14c, 100);
        let other = lib.add(&dir, "OTHER.EXE", 932, "Other").unwrap();
        let found = inspect(&lib.known(), &dir.join(".")).unwrap();
        assert_eq!(found.in_library, Some(other.id.clone()));
        assert_eq!(found.exes[1].in_library, Some(other.id));
        assert!(found.exes[0].in_library.is_none());
        assert!(
            scan(&lib.known(), dir.clone(), 1).unwrap()[0]
                .in_library
                .is_none()
        );
        let game = lib.add(&dir, "GAME.EXE", 932, "Game").unwrap();
        assert_eq!(
            scan(&lib.known(), dir.clone(), 1).unwrap()[0].in_library,
            Some(game.id)
        );
        fs::remove_dir_all(dir).unwrap();
    }
    // spec: AND-APP-9
    #[test]
    fn android_volumes_classify_primary_and_disconnected_removable_media() {
        let p = Path::new;
        assert_eq!(
            android_external_volume(p("/storage/emulated/0/Games/Novel")),
            Some((p("/storage/emulated/0"), false))
        );
        assert_eq!(
            android_external_volume(p("/storage/9C33-6BBD/Games/Novel")),
            Some((p("/storage/9C33-6BBD"), true))
        );
        for invalid in [
            "/storage",
            "/storage/emulated",
            "/storage/emulated/bad/Games",
            "/storage/self/primary/Games",
            "/data/user/0/org.hitode.launcher/files/imports/1",
        ] {
            assert_eq!(android_external_volume(p(invalid)), None);
        }
        assert_eq!(
            offline(p("/storage/emulated/0/Games/Novel")),
            Some("missing")
        );
        assert_eq!(offline(p("/storage/9C33-6BBD/Games/Novel")), Some("disk"));
    }

    // spec: HOST-LIB-14
    #[test]
    fn removable_and_network_volumes_are_external_storage() {
        let external = |folder: &str| external(Path::new("/no-launcher-data"), Path::new(folder));
        for folder in [
            "/Volumes/Share/Games/Novel",
            "/storage/9C33-6BBD/Games/Novel",
            "/private/var/mobile/Library/LiveFiles/com.apple.filesystems.smbclientd/x/Novel",
        ] {
            assert!(external(folder), "{folder}");
        }
        for folder in [
            "/Applications/Games/Novel",
            "/Volumes",
            "/storage/emulated/0/Games/Novel",
            "/data/user/0/org.hitode.launcher/files/imports/1/Novel",
            "/private/var/mobile/Containers/Data/Application/1/Documents/Novel",
        ] {
            assert!(!external(folder), "{folder}");
        }
    }

    // spec: HOST-LIB-11
    #[test]
    fn inspection_lists_and_ranks_top_level_registry_files() {
        let (dir, lib) = fixture("registry-files");
        pe(&dir, "game.exe", 0x14c, 100);
        fs::write(dir.join("notes.txt"), b"ignore").unwrap();
        fs::write(dir.join("other.REG"), b"").unwrap();
        fs::write(dir.join("launch.bat"), b"").unwrap();
        fs::write(dir.join("注册表.reg"), b"").unwrap();
        fs::write(dir.join("注册表恢复.BAT"), b"").unwrap();
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("nested/deep.reg"), b"").unwrap();
        let found = inspect(&lib.known(), &dir).unwrap();
        assert_eq!(
            found.registry_files,
            vec!["注册表恢复.BAT", "注册表.reg", "launch.bat", "other.REG"]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-1
    #[test]
    fn removing_played_game_archives_record_retains_cover_and_reconnects_on_reimport() {
        let (dir, mut lib) = fixture("records");
        let app_dir = dir.join("app");
        let folder_a = dir.join("first-install");
        let folder_b = dir.join("second-install");
        fs::create_dir_all(&folder_a).unwrap();
        fs::create_dir_all(&folder_b).unwrap();
        pe(&folder_a, "game.exe", 0x14c, 100);
        pe(&folder_b, "GAME.EXE", 0x14c, 100);

        // Unplayed game without saves leaves no archived record.
        let unplayed = lib.add(&folder_a, "game.exe", 932, "Unplayed").unwrap();
        lib.remove(&unplayed.id).unwrap();
        assert!(Library::load(app_dir.clone()).unwrap().records.is_empty());

        // Played game with VNDB cover archives into records on removal.
        let game = lib.add(&folder_a, "game.exe", 932, "Star Island").unwrap();
        let vn = crate::metadata::Novel {
            id: "v42".into(),
            title: "Star Island Original".into(),
            alttitle: Some("スターアイランド".into()),
            aliases: vec!["StarIsland".into()],
            cover: Some("data:image/png;base64,AA==".into()),
            ..Default::default()
        };
        lib.set_metadata(&game.id, Some(vn), None).unwrap();
        let cover_name = lib.games[0].vndb.as_ref().unwrap().cover.clone().unwrap();
        let cover_path = crate::covers::directory(&app_dir).join(&cover_name);
        assert!(cover_path.exists());
        lib.finished(
            &game.id,
            1800,
            LastRun {
                ended: now(),
                summary: None,
                error: None,
            },
        )
        .unwrap();

        let removed = lib.remove(&game.id).unwrap();
        let loaded = Library::load(app_dir.clone()).unwrap();
        assert!(loaded.games.is_empty());
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].id, game.id);
        assert_eq!(loaded.records[0].play_seconds, 1800);
        assert!(!loaded.records[0].daily.is_empty());
        assert!(loaded.referenced_covers().contains(&cover_name));
        crate::covers::prune_orphans(&app_dir, &loaded.referenced_covers()).unwrap();
        assert!(cover_path.exists());

        // Undo restore drops the archived record to prevent double-counting.
        lib.restore(removed.clone(), 0).unwrap();
        assert!(lib.records.is_empty());
        assert_eq!(lib.games.len(), 1);

        // Remove again, then re-import from a different folder using an alias.
        lib.remove(&game.id).unwrap();
        assert_eq!(lib.records.len(), 1);
        let reconnected = lib.add(&folder_b, "GAME.EXE", 932, "StarIsland").unwrap();
        assert_eq!(reconnected.id, game.id);
        assert_eq!(reconnected.title, "Star Island");
        assert_eq!(reconnected.play_seconds, 1800);
        assert_eq!(
            reconnected.vndb.as_ref().map(|v| v.id.as_str()),
            Some("v42")
        );
        assert!(lib.records.is_empty());

        // Explicit reimport command works even when the folder title differs completely.
        lib.remove(&game.id).unwrap();
        let folder_c = dir.join("renamed-folder");
        fs::create_dir_all(&folder_c).unwrap();
        pe(&folder_c, "game.exe", 0x14c, 100);
        let reimported = lib.reimport(&game.id, &folder_c, "game.exe", 936).unwrap();
        assert_eq!(reimported.id, game.id);
        assert_eq!(reimported.codepage, 936);
        assert_eq!(reimported.play_seconds, 1800);
        assert!(lib.records.is_empty());

        // Explicit deletion removes the record and prunes its unreferenced cover.
        lib.remove(&game.id).unwrap();
        lib.delete_record(&game.id).unwrap();
        assert!(Library::load(app_dir.clone()).unwrap().records.is_empty());
        assert!(!cover_path.exists());

        // Removing an unplayed game that still has a saves/<id> directory preserves a record.
        let with_saves = lib.add(&folder_a, "game.exe", 932, "Saved Novel").unwrap();
        fs::create_dir_all(app_dir.join("saves").join(&with_saves.id)).unwrap();
        lib.remove(&with_saves.id).unwrap();
        let loaded = Library::load(app_dir).unwrap();
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].id, with_saves.id);

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_offline_distinguishes_missing_folder_disconnected_drive_and_unc() {
        let dir = std::env::temp_dir().join(format!("hitode-win-offline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert_eq!(offline(Path::new("")), Some("unlinked"));
        assert_eq!(offline(&dir), None);
        assert_eq!(
            offline(&dir.join("definitely-missing-subdir")),
            Some("missing")
        );
        assert_eq!(
            offline(Path::new(r"\\192.0.2.1\unreachable-share\Game")),
            Some("disk")
        );
        assert_eq!(
            offline(Path::new(r"\\?\UNC\192.0.2.1\unreachable-share\Game")),
            Some("disk")
        );

        // Find an unused Windows drive letter to verify disconnected drive detection.
        if let Some(letter) = ('Z'..='D').find(|ch| !Path::new(&format!("{ch}:\\")).exists()) {
            assert_eq!(
                offline(Path::new(&format!(r"{letter}:\Games\Title"))),
                Some("disk")
            );
            assert_eq!(
                offline(Path::new(&format!(r"\\?\{letter}:\Games\Title"))),
                Some("disk")
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_add_links_unlinked_cards_by_fingerprint_and_metadata_without_duplicates() {
        let (dir, mut lib) = fixture("unified-unlinked-add");
        let root = dir.join("smb-mount");
        let folder_fp = root.join("CompletelyDifferentWinFolderName");
        let folder_meta = root.join("Moonlight Story");
        fs::create_dir_all(&folder_fp).unwrap();
        fs::create_dir_all(&folder_meta).unwrap();
        pe(&folder_fp, "engine.exe", 0x14c, 128);
        pe(&folder_meta, "game.exe", 0x14c, 100);

        // Card 1: synced from mobile with a different title/folder name, linked by exe fingerprint.
        let fp = crate::save_sets::compute_launch_fingerprint(&folder_fp.join("engine.exe"), 932)
            .unwrap()
            .exe_sha256;
        lib.games.push(LibraryGame {
            id: "mobile-fp-card".into(),
            title: "Synced Mobile Title".into(),
            exe: "engine.exe".into(),
            codepage: 932,
            favorite: true,
            play_seconds: 5400,
            ..Default::default()
        });
        crate::save_sync::set_work_key_override(
            lib.data_dir(),
            "mobile-fp-card",
            Some(&format!("fp:{fp}")),
        )
        .unwrap();

        // Card 2: synced from mobile with VNDB metadata and no fingerprint.
        lib.games.push(LibraryGame {
            id: "mobile-meta-card".into(),
            title: "月光物語".into(),
            exe: "game.exe".into(),
            codepage: 932,
            vndb: Some(crate::metadata::Novel {
                id: "v555".into(),
                title: "Moonlight Story".into(),
                alttitle: None,
                aliases: vec![],
                released: None,
                description: None,
                developers: vec![],
                image: None,
                cover: None,
            }),
            ..Default::default()
        });
        lib.save().unwrap();

        // Batch scan annotates both rows with the existing unlinked cards.
        let sync_state = crate::save_sync::load_sync_state(lib.data_dir()).unwrap();
        let mut rows = scan(&lib.known(), root.clone(), 2).unwrap();
        unlinked::annotate_scan(&lib.games, &sync_state, &mut rows);
        assert!(
            rows.iter()
                .any(|r| r.link_game_id.as_deref() == Some("mobile-fp-card"))
        );
        assert!(
            rows.iter()
                .any(|r| r.link_game_id.as_deref() == Some("mobile-meta-card"))
        );

        // Ordinary Library::add binds both cards in place instead of creating duplicates.
        let bound_fp = lib
            .add(
                &folder_fp,
                "engine.exe",
                932,
                "CompletelyDifferentWinFolderName",
            )
            .unwrap();
        assert_eq!(bound_fp.id, "mobile-fp-card");
        assert_eq!(bound_fp.title, "Synced Mobile Title");
        assert!(bound_fp.favorite);
        assert_eq!(bound_fp.play_seconds, 5400);
        assert_eq!(bound_fp.folder, fs::canonicalize(&folder_fp).unwrap());

        let bound_meta = lib
            .add(&folder_meta, "game.exe", 932, "Moonlight Story")
            .unwrap();
        assert_eq!(bound_meta.id, "mobile-meta-card");
        assert_eq!(bound_meta.title, "月光物語");
        assert_eq!(
            bound_meta.vndb.as_ref().map(|v| v.id.as_str()),
            Some("v555")
        );
        assert_eq!(
            lib.games.len(),
            2,
            "must bind existing cards in place with zero duplicates"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_add_does_not_guess_when_two_unlinked_cards_tie() {
        let (dir, mut lib) = fixture("unified-unlinked-tie");
        let folder = dir.join("Twin Title");
        fs::create_dir_all(&folder).unwrap();
        pe(&folder, "game.exe", 0x14c, 100);

        for id in ["twin-a", "twin-b"] {
            lib.games.push(LibraryGame {
                id: id.into(),
                title: "Twin Title".into(),
                exe: "game.exe".into(),
                codepage: 932,
                ..Default::default()
            });
        }
        lib.save().unwrap();

        let added = lib.add(&folder, "game.exe", 932, "Twin Title").unwrap();
        assert_ne!(added.id, "twin-a");
        assert_ne!(added.id, "twin-b");
        assert_eq!(lib.games.len(), 3);

        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-1 HOST-LIB-2
    #[test]
    fn annotate_inspection_and_scan_select_matching_exe_and_preserve_synced_codepage() {
        let (dir, mut lib) = fixture("unified-unlinked-multi-exe");
        let root = dir.join("smb-mount");
        let folder = root.join("Moonlight Story");
        fs::create_dir_all(&folder).unwrap();
        // Larger exe is suggested by default, while the synced card targets the smaller chs exe with cp936.
        pe(&folder, "game.exe", 0x14c, 300);
        pe(&folder, "game_chs.exe", 0x14c, 120);

        lib.games.push(LibraryGame {
            id: "mobile-chs-card".into(),
            title: "月光物语".into(),
            exe: "game_chs.exe".into(),
            codepage: 936,
            vndb: Some(crate::metadata::Novel {
                id: "v777".into(),
                title: "Moonlight Story".into(),
                alttitle: None,
                aliases: vec![],
                released: None,
                description: None,
                developers: vec![],
                image: None,
                cover: None,
            }),
            ..Default::default()
        });
        lib.save().unwrap();

        let sync_state = crate::save_sync::load_sync_state(lib.data_dir()).unwrap();
        let mut info = inspect(&lib.known(), &folder).unwrap();
        assert_eq!(
            info.suggested.map(|i| info.exes[i].path.as_str()),
            Some("game.exe")
        );
        unlinked::annotate_inspection(&lib.games, &sync_state, &mut info);
        assert_eq!(info.link_game_id.as_deref(), Some("mobile-chs-card"));
        assert_eq!(info.link_game_title.as_deref(), Some("月光物语"));
        assert_eq!(info.link_game_exe.as_deref(), Some("game_chs.exe"));
        let suggested = info.suggested.expect("matched exe must be suggested");
        assert_eq!(info.exes[suggested].path, "game_chs.exe");
        assert_eq!(info.exes[suggested].codepage, 936);

        let mut rows = scan(&lib.known(), root, 2).unwrap();
        unlinked::annotate_scan(&lib.games, &sync_state, &mut rows);
        let row = rows
            .iter()
            .find(|r| r.link_game_id.as_deref() == Some("mobile-chs-card"))
            .expect("scan row must annotate existing card");
        assert_eq!(row.link_game_exe.as_deref(), Some("game_chs.exe"));
        assert_eq!(
            row.exe.as_ref().map(|e| e.path.as_str()),
            Some("game_chs.exe")
        );
        assert_eq!(row.exe.as_ref().map(|e| e.codepage), Some(936));
        assert_eq!(
            row.exes
                .iter()
                .find(|e| e.path == "game_chs.exe")
                .map(|e| e.codepage),
            Some(936)
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_add_respects_explicit_and_disabled_link_modes() {
        let (dir, mut lib) = fixture("explicit-link-modes");
        let folder_a = dir.join("Moonlight Story");
        let folder_b = dir.join("Moonlight Story Alt");
        fs::create_dir_all(&folder_a).unwrap();
        fs::create_dir_all(&folder_b).unwrap();
        pe(&folder_a, "game.exe", 0x14c, 100);
        pe(&folder_a, "other.exe", 0x14c, 100);
        pe(&folder_b, "game.exe", 0x14c, 100);

        lib.games.push(LibraryGame {
            id: "unlinked-1".into(),
            title: "Moonlight Story".into(),
            exe: "game.exe".into(),
            codepage: 932,
            ..Default::default()
        });
        lib.save().unwrap();

        // Explicit none creates a new card even when folder/title matches an unlinked card.
        let separate = lib
            .add_with_link(
                &folder_a,
                "other.exe",
                932,
                "Moonlight Story",
                LinkMode::None,
            )
            .unwrap();
        assert_ne!(separate.id, "unlinked-1");
        assert!(lib.games[0].folder.as_os_str().is_empty());

        // Explicit link binds the chosen unlinked card and applies an edited title.
        let linked = lib
            .add_with_link(
                &folder_b,
                "game.exe",
                936,
                "Edited Moonlight Title",
                LinkMode::Explicit("unlinked-1".into()),
            )
            .unwrap();
        assert_eq!(linked.id, "unlinked-1");
        assert_eq!(linked.title, "Edited Moonlight Title");
        assert_eq!(linked.codepage, 936);
        assert_eq!(linked.folder, fs::canonicalize(&folder_b).unwrap());
        assert_eq!(lib.games.len(), 2);

        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-LIB-14
    #[cfg(windows)]
    #[test]
    fn windows_external_folder_classifies_unc_and_drive_types() {
        assert!(!windows_external_folder(Path::new(""), |_| 2));
        assert!(windows_external_folder(
            Path::new(r"\\nas\games\Title"),
            |_| panic!("UNC should not query drive type")
        ));
        assert!(windows_external_folder(
            Path::new(r"\\?\UNC\nas\games\Title"),
            |_| panic!("verbatim UNC should not query drive type")
        ));
        assert!(windows_external_folder(
            Path::new(r"\\?\C:\Games\Title"),
            |root| {
                assert_eq!(root, Path::new(r"C:\"));
                2
            }
        ));
        assert!(windows_external_folder(Path::new(r"C:\Games\Title"), |_| 4));
        assert!(windows_external_folder(Path::new(r"C:\Games\Title"), |_| 5));
        assert!(!windows_external_folder(
            Path::new(r"C:\Games\Title"),
            |_| 3
        ));
        assert!(!windows_external_folder(
            Path::new(r"C:\Games\Title"),
            |_| 1
        ));
    }
}

fn tracking_default() -> bool {
    true
}

impl Library {
    fn change_tracking(&mut self, enabled: bool) -> io::Result<()> {
        let previous = self.track_play_time;
        if previous == enabled {
            return Ok(());
        }
        self.track_play_time = enabled;
        if let Err(error) = self.save() {
            self.track_play_time = previous;
            return Err(error);
        }
        crate::save_sync::history::set_tracking(enabled);
        crate::save_sync::bump_local_head_seq(self.data_dir());
        Ok(())
    }
}

#[tauri::command]
pub fn set_tracking(state: Store<'_>, enabled: Option<bool>) -> Reply<bool> {
    let mut library = state.lock().unwrap();
    if let Some(enabled) = enabled {
        reply(library.change_tracking(enabled))?;
    }
    Ok(library.track_play_time)
}
