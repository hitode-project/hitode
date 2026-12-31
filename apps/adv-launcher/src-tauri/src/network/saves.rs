//! Saves of a network game that lie in its folder, kept the same here and on
//! the server (HOST-NET-10, HOST-NET-11).
//!
//! The PC plays the original game there, so the server holds plain files and
//! nothing says who wrote them. `network/<copy>/saves/<game>.json` records the
//! files both sides had last. A side whose files differ from that has changed.
//! All files of a game go one way together, because its slots and its global
//! flags belong together. The saves of a game that syncs are therefore whole,
//! ordinary files here, and only an exchange takes newer ones.
//!
//! An exchange works on a copy of the saves that it takes first, while nothing
//! else may change them. The game can start and another set can become active
//! before the server has them all.
use super::{
    Failure, Home, Listed, MAX_DEPTH, Origin, Remote, Reply, blocking, code, copy_of, join, litter,
    network, new_id, read_json, staged,
};
use crate::game_storage::{Activity, Lease};
use crate::library::{Library, LibraryGame};
use crate::save_archive::{
    GroupHint, SnapshotFile, SnapshotGroup, is_unsafe_import_target, sha256_hex,
};
use crate::save_sets::{
    self, CasStore, HostRoots, RegistryIo, RemoveScope, RevisionKind, SaveRevision, SaveSetMeta,
    TxOptions,
};
use crate::saves::{
    Anchor, IgnoredRule, LocationKind, TrackedLocation, lock_profiles, normalize_nfc,
};
use adv_shell::network::{Entry, RemoteFile, Store, Version, is_remote};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tauri::{AppHandle, Emitter, Manager};

const CONFLICT: &str = "network_saves_conflict";
const PENDING: &str = "network_saves_pending";
const OTHER_SET: &str = "network_saves_other_set";
/// Larger files are no saves; the tracker leaves them out too.
const MAX_SIZE: u64 = 32 * 1024 * 1024;
/// How much of a file one read asks for.
const PIECE: usize = 1024 * 1024;

/// One state of a file that both sides had.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    size: u64,
    modified: u64,
    tag: String,
    /// Empty for a version whose contents nobody looked at.
    sha256: String,
}

impl Known {
    fn new(version: &Version, sha256: String) -> Self {
        Self {
            size: version.size,
            modified: version.modified,
            tag: version.tag.clone(),
            sha256,
        }
    }

    fn version(&self) -> Version {
        Version {
            size: self.size,
            modified: self.modified,
            tag: self.tag.clone(),
        }
    }
}

/// When each side last saved, in milliseconds since 1970.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Conflict {
    here: u64,
    there: u64,
    /// Names the contents of both sides, so that a choice is about these.
    id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Whether the player shares this game's saves with the server's folder.
    sync: bool,
    /// The save set that the server's folder holds.
    set_id: String,
    /// By [`fold`]ed path in the game's folder.
    base: BTreeMap<String, Known>,
    /// Why the saves are not the same on both sides.
    trouble: Option<String>,
    conflict: Option<Conflict>,
    /// What the server had before the first upload is among the backups.
    backed_up: bool,
    /// Files of this device on the server that an upload may have left there.
    staged: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum When {
    /// Takes newer saves of the server too.
    Starting,
    /// Only sends: the next start takes what the server has.
    Ended,
    /// The player chose a side of the conflict `id`.
    Chosen { here: bool, id: String },
}

struct Local {
    /// In the game's folder.
    path: String,
    sha256: String,
    /// In milliseconds since 1970.
    modified: u64,
    /// Only of a file that this device changed.
    bytes: Vec<u8>,
}

/// A save that this device never changed and still takes from the server.
struct Streamed {
    path: String,
    /// In milliseconds since 1970.
    modified: u64,
    file: Arc<RemoteFile>,
}

/// The saves of one game here, as they were at one moment.
struct Snapshot {
    meta: SaveSetMeta,
    scope: Scope,
    here: BTreeMap<String, Local>,
    streamed: BTreeMap<String, Streamed>,
    /// Files here that take no part, so nothing may replace them.
    left: BTreeSet<String>,
}

/// A save as the server has it.
struct Served {
    path: String,
    /// As the server spells it.
    served: String,
    known: Known,
}

/// A file that differs between the two sides. Its path is one in the game's
/// folder, as this device spells it if it has the file.
#[derive(Default)]
struct Change {
    path: String,
    here: Option<Local>,
    there: Option<Known>,
    /// As the server spells it.
    served: String,
    changed_here: bool,
    changed_there: bool,
    /// The older version that this device still streams.
    outdated: Option<Arc<RemoteFile>>,
}

struct Compared {
    /// The streamed files that the server still has, by key.
    current: Vec<(String, Streamed)>,
    /// The files whose contents differ.
    changes: Vec<Change>,
    /// All saves that the server has.
    served: Vec<Served>,
}

/// Windows and the server tell names apart in different ways.
fn fold(path: &str) -> String {
    normalize_nfc(path).to_lowercase()
}

/// `path` below `folder`, whatever the spelling of the folder.
fn below(path: &str, folder: &str) -> Option<String> {
    let mut names = path.split('/');
    for name in folder.split('/').filter(|name| !name.is_empty()) {
        if fold(names.next()?) != fold(name) {
            return None;
        }
    }
    let rest: Vec<_> = names.collect();
    (!rest.is_empty()).then(|| rest.join("/"))
}

/// Adds one of two sides' files, whose names must differ for Windows too.
fn add<T>(files: &mut BTreeMap<String, T>, path: &str, file: T) -> Result<(), Failure> {
    match files.insert(fold(path), file) {
        Some(_) => Err(Failure::Ambiguous),
        None => Ok(()),
    }
}

fn text(error: io::Error) -> String {
    error.to_string()
}

/// Which files of a store are saves of one game.
struct Scope {
    /// The game's folder in the store.
    prefix: String,
    locations: Vec<TrackedLocation>,
    ignored: Vec<IgnoredRule>,
}

impl Scope {
    fn new(meta: &SaveSetMeta, folder: &Path, store: &Store) -> Option<Self> {
        let prefix = folder.strip_prefix(store.root()).ok()?;
        let locations = meta.profile.locations.iter().filter(in_folder);
        Some(Self {
            prefix: prefix.to_str()?.into(),
            locations: locations.cloned().collect(),
            ignored: meta.profile.ignored.clone(),
        })
    }

    /// Whether `path` in the game's folder is a save.
    fn holds(&self, path: &str) -> bool {
        self.locations.iter().any(|location| match location.kind {
            LocationKind::File => fold(&location.path) == fold(path),
            LocationKind::Directory => below(path, &location.path).is_some(),
        }) && !is_unsafe_import_target(Anchor::GameDir, path)
            && !save_sets::is_ignored_in(&self.ignored, Anchor::GameDir, path)
    }

    fn holds_entry(&self, entry: &Entry) -> bool {
        let path = below(&entry.path, &self.prefix);
        entry.version.size <= MAX_SIZE && path.is_some_and(|path| self.holds(&path))
    }
}

fn state_path(home: &Home, copy: &str, game: &str) -> PathBuf {
    home.dir()
        .join(copy)
        .join("saves")
        .join(format!("{game}.json"))
}

fn state(home: &Home, copy: &str, game: &str) -> Reply<State> {
    let state = read_json(&state_path(home, copy, game)).map_err(text)?;
    Ok(state.unwrap_or_default())
}

fn save_state(home: &Home, copy: &str, game: &str, state: &State) -> Reply<()> {
    crate::credentials::write_private_json(&state_path(home, copy, game), state).map_err(text)
}

/// One game's folder on the server, whose folders are listed once each.
struct Shelf<'a> {
    remote: &'a dyn Remote,
    root: String,
    folders: BTreeMap<String, Vec<Listed>>,
}

impl<'a> Shelf<'a> {
    fn new(remote: &'a dyn Remote, root: &str) -> Self {
        Self {
            remote,
            root: root.into(),
            folders: BTreeMap::new(),
        }
    }

    fn list(&mut self, folder: &str) -> Result<&[Listed], Failure> {
        if !self.folders.contains_key(folder) {
            let children = self.remote.list(&join(&self.root, folder))?;
            self.folders.insert(folder.into(), children);
        }
        Ok(&self.folders[folder])
    }

    /// The entry of `path` and its path as the server spells it.
    fn find(&mut self, path: &str) -> Result<Option<(String, Listed)>, Failure> {
        let mut found = None;
        let mut folder = String::new();
        for name in path.split('/') {
            if found.is_some_and(|child: Listed| !child.directory) {
                return Ok(None);
            }
            let children = self.list(&folder)?;
            let mut alike = children.iter().filter(|c| fold(&c.name) == fold(name));
            let Some(child) = alike.next().cloned() else {
                return Ok(None);
            };
            if alike.next().is_some() {
                return Err(Failure::Ambiguous);
            }
            folder = join(&folder, &child.name);
            found = Some(child);
        }
        Ok(found.map(|child| (folder, child)))
    }

    /// Adds the files at and below `path` to `files`.
    fn collect(
        &mut self,
        path: &str,
        files: &mut BTreeMap<String, (String, Version)>,
    ) -> Result<(), Failure> {
        let Some((path, found)) = self.find(path)? else {
            return Ok(());
        };
        let mut open = vec![(path, found, 0)];
        while let Some((path, entry, depth)) = open.pop() {
            if !entry.directory {
                let known = files
                    .get(&fold(&path))
                    .is_some_and(|(known, _)| *known == path);
                if !entry.unsized_file && !known {
                    add(files, &path.clone(), (path, entry.version))?;
                }
            } else if depth < MAX_DEPTH {
                let children = self.list(&path)?.iter().filter(|c| !litter(&c.name));
                open.extend(children.map(|c| (join(&path, &c.name), c.clone(), depth + 1)));
            }
        }
        Ok(())
    }

    /// Creates what is missing of the folder of `path`, and returns `path` below
    /// the server's own spelling of it.
    fn place(&mut self, path: &str) -> Result<String, Failure> {
        let Some((folder, name)) = path.rsplit_once('/') else {
            return Ok(path.into());
        };
        let folder = match self.find(folder)? {
            Some((folder, _)) => folder,
            None => {
                let folder = self.place(folder)?;
                self.remote.create_folder(&join(&self.root, &folder))?;
                self.folders.clear();
                folder
            }
        };
        Ok(join(&folder, name))
    }

    /// Downloads one version of a file into the snapshot storage.
    fn fetch(&self, cas: &CasStore<'_>, path: &str, version: &Version) -> Reply<String> {
        let mut bytes = vec![0; version.size as usize];
        let full = join(&self.root, path);
        for (index, piece) in bytes.chunks_mut(PIECE).enumerate() {
            self.remote
                .read(&full, version, (index * PIECE) as u64, piece)?;
        }
        // An answer can leave out which version its bytes are of.
        if self.remote.version(&full)?.as_ref() != Some(version) {
            return Err(Failure::Changed.into());
        }
        let (sha256, _) = cas.put_blob(path, &bytes)?;
        Ok(sha256)
    }
}

/// One game's saves here and on the server.
struct Exchange<'a> {
    home: &'a Home,
    copy: &'a str,
    origin: &'a Origin,
    store: &'a Store,
    connect: &'a dyn Fn() -> Reply<Arc<dyn Remote>>,
    game: &'a LibraryGame,
    roots: &'a HostRoots<'a>,
    registry: &'a dyn RegistryIo,
}

impl Exchange<'_> {
    /// `lease` ends once this no longer reads or writes the saves here.
    fn run(&self, when: When, lease: Option<Lease>) -> Reply<()> {
        let mut state = state(self.home, self.copy, &self.game.id)?;
        let before = state.clone();
        let result = self.exchange(&mut state, when, lease);
        state.trouble = match &result {
            Ok(true) => None,
            Ok(false) => Some(PENDING.into()),
            Err(error) => Some(error.clone()),
        };
        if state.trouble.as_deref() != Some(CONFLICT) {
            state.conflict = None;
        }
        if state != before {
            save_state(self.home, self.copy, &self.game.id, &state)?;
        }
        result.map(drop)
    }

    fn cas(&self) -> CasStore<'_> {
        CasStore::new(&self.home.0)
    }

    /// What this device has. None when there is nothing to exchange.
    fn snapshot(&self, state: &mut State) -> Reply<Option<Snapshot>> {
        let data_dir = &self.home.0;
        let _profiles = lock_profiles();
        if save_sets::load_pending_tx(data_dir, &self.game.id).is_some() {
            return Err(PENDING.into());
        }
        // A borrowed set is not the player's progress.
        if save_sets::has_temporary_revert(data_dir, &self.game.id) {
            return Ok(None);
        }
        let Some(meta) = save_sets::load_existing_active_set_meta(data_dir, &self.game.id) else {
            return Ok(None);
        };
        let folder = self.roots.game_folder.canonicalize().map_err(text)?;
        let scope = Scope::new(&meta, &folder, self.store).ok_or("network_missing")?;
        if scope.locations.is_empty() {
            return Ok(None);
        }
        if state.set_id != meta.set_id {
            if save_sets::load_set_meta(data_dir, &state.set_id).is_some() {
                return Err(OTHER_SET.into());
            }
            state.set_id = meta.set_id.clone();
            state.base.clear();
            state.backed_up = false;
        }
        // What the game's files were made from is what both sides had.
        for (path, version) in self.store.taken() {
            if let Some(path) = below(&path, &scope.prefix)
                && let Some(version) = version.filter(|version| version.size <= MAX_SIZE)
                && scope.holds(&path)
            {
                let known = || Known::new(&version, String::new());
                state.base.entry(fold(&path)).or_insert_with(known);
            }
        }
        let (mut here, mut streamed) = (BTreeMap::new(), BTreeMap::new());
        let mut left = BTreeSet::new();
        let resolve = |location: &TrackedLocation| {
            let (anchor, drive_c) = (Anchor::GameDir, self.roots.drive_c);
            crate::saves::resolve_host_path(anchor, &location.path, &folder, drive_c, None)
        };
        let mut open: Vec<_> = scope.locations.iter().filter_map(resolve).collect();
        let mut seen = HashSet::new();
        while let Some(host) = open.pop() {
            // Locations can overlap.
            if !seen.insert(host.clone()) {
                continue;
            }
            let metadata = match fs::symlink_metadata(&host) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                metadata => metadata.map_err(text)?,
            };
            if metadata.is_dir() {
                for entry in fs::read_dir(&host).map_err(text)? {
                    open.push(entry.map_err(text)?.path());
                }
                continue;
            }
            let path = host.strip_prefix(&folder).ok().and_then(Path::to_str);
            let path = path.ok_or("a save file has an unusable name")?.to_owned();
            if !metadata.is_file() || metadata.len() > MAX_SIZE || !scope.holds(&path) {
                left.insert(fold(&path));
                continue;
            }
            let modified = metadata.modified().map_err(text)?;
            let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
            let modified = since.as_millis() as u64;
            if is_remote(&host) {
                let file = self.store.of_path(&host).ok_or(PENDING)?;
                let saved = Streamed {
                    path,
                    modified,
                    file,
                };
                add(&mut streamed, &saved.path.clone(), saved)?;
                continue;
            }
            let file = local(state, path, fs::read(&host).map_err(text)?, modified);
            add(&mut here, &file.path.clone(), file)?;
        }
        Ok(Some(Snapshot {
            meta,
            scope,
            here,
            streamed,
            left,
        }))
    }

    /// Returns whether both sides have the same saves now.
    fn exchange(&self, state: &mut State, when: When, lease: Option<Lease>) -> Reply<bool> {
        let snapshot = self.snapshot(state)?;
        drop(lease);
        let Some(mut snapshot) = snapshot else {
            return Ok(true);
        };
        // A streamed file that was renamed here is one that the server lacks.
        let streamed = std::mem::take(&mut snapshot.streamed).into_iter();
        let (moved, streamed): (Vec<_>, _) = streamed.partition(|(key, streamed)| {
            let remote = below(streamed.file.remote(), &snapshot.scope.prefix);
            remote.is_none_or(|remote| fold(&remote) != *key)
        });
        snapshot.streamed = streamed.into_iter().collect();
        if when == When::Ended
            && moved.is_empty()
            && state.staged.is_empty()
            && snapshot
                .here
                .iter()
                .all(|(key, file)| known_as(state.base.get(key), &file.sha256))
        {
            return Ok(true);
        }

        let remote = (self.connect)()?;
        let mut top = Shelf::new(&*remote, &self.origin.path);
        let served = match &*snapshot.scope.prefix {
            "" => String::new(),
            prefix => top.find(prefix)?.ok_or(Failure::Missing)?.0,
        };
        let mut shelf = Shelf::new(&*remote, &join(&self.origin.path, &served));
        // A folder without the game is not the game: its drive may be missing.
        let program = shelf.find(&self.game.exe)?;
        if program.is_none_or(|(_, program)| program.directory) {
            return Err(Failure::Missing.into());
        }
        self.discard(state, &shelf)?;
        for (at, bytes) in self.adopt(&moved)? {
            let (key, streamed) = &moved[at];
            let file = local(state, streamed.path.clone(), bytes, streamed.modified);
            snapshot.here.insert(key.clone(), file);
        }
        let mut there = BTreeMap::new();
        for location in &snapshot.scope.locations {
            shelf.collect(&location.path, &mut there)?;
        }
        there.retain(|key, (path, version)| {
            snapshot.scope.holds(path) && version.size <= MAX_SIZE && !snapshot.left.contains(key)
        });
        let Compared {
            current,
            changes,
            served: whole,
        } = self.compare(state, &shelf, &mut snapshot, there)?;
        // The server's next save would leave this device without the rest.
        for (at, bytes) in self.adopt(&current)? {
            let known = state.base.get_mut(&current[at].0);
            known.expect("a streamed file has one").sha256 = sha256_hex(&bytes);
        }

        let meta = &snapshot.meta;
        let changed_here = changes.iter().any(|change| change.changed_here);
        let changed_there = changes.iter().any(|change| change.changed_there);
        match when {
            When::Chosen { here, id } if id == name_of(&changes) => {
                if !here {
                    self.take(state, meta, &shelf, &served, &changes)?;
                    return Ok(true);
                }
                // Nothing is left here of the older version of these.
                let (lost, changes): (Vec<_>, Vec<_>) =
                    changes.into_iter().partition(|c| c.outdated.is_some());
                if !lost.is_empty() {
                    self.take(state, meta, &shelf, &served, &lost)?;
                }
                self.back_up_server(meta, &shelf, &whole)?;
                state.backed_up = true;
                // The player has seen these, so only a later change is one. The
                // start that follows sends, and does not depend on it.
                for change in &changes {
                    if let Some(there) = &change.there {
                        state.base.insert(fold(&change.path), there.clone());
                    }
                }
                Ok(!changed_here)
            }
            _ if changed_here && changed_there => {
                let latest_here = changes.iter().filter(|change| change.changed_here);
                let latest_there = changes.iter().filter(|change| change.changed_there);
                state.conflict = Some(Conflict {
                    here: latest_here
                        .filter_map(|change| Some(change.here.as_ref()?.modified))
                        .max()
                        .unwrap_or(0),
                    there: latest_there
                        .filter_map(|change| Some(change.there.as_ref()?.modified * 1000))
                        .max()
                        .unwrap_or(0),
                    id: name_of(&changes),
                });
                Err(CONFLICT.into())
            }
            _ if changed_here => {
                if !state.backed_up {
                    self.back_up_server(meta, &shelf, &whole)?;
                    state.backed_up = true;
                }
                self.send(state, &mut shelf, &served, &changes)?;
                Ok(true)
            }
            When::Ended => Ok(true),
            _ if changed_there => {
                let newer: Vec<_> = changes.into_iter().filter(|c| c.changed_there).collect();
                self.take(state, meta, &shelf, &served, &newer)?;
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    /// Makes streamed saves ordinary files, and returns their contents by index.
    fn adopt(&self, files: &[(String, Streamed)]) -> Reply<Vec<(usize, Vec<u8>)>> {
        let list: Vec<_> = files.iter().map(|(_, saved)| saved.file.clone()).collect();
        let mut contents = Vec::new();
        self.store
            .adopt(&list, |at, bytes| contents.push((at, bytes)))
            .map_err(code)?;
        Ok(contents)
    }

    /// Compares both sides. Files that are the same become the base.
    fn compare(
        &self,
        state: &mut State,
        shelf: &Shelf<'_>,
        snapshot: &mut Snapshot,
        there: BTreeMap<String, (String, Version)>,
    ) -> Reply<Compared> {
        let mut current = Vec::new();
        let mut changes = Vec::new();
        let mut whole = Vec::new();
        for (key, (served, version)) in there {
            let base = state.base.get(&key);
            let unchanged = base.is_some_and(|base| base.version() == version);
            let streamed = snapshot.streamed.remove(&key);
            if let Some(streamed) = streamed {
                if unchanged {
                    whole.push(Served {
                        path: streamed.path.clone(),
                        served,
                        known: Known::new(&version, String::new()),
                    });
                    current.push((key, streamed));
                    continue;
                }
                let sha256 = shelf.fetch(&self.cas(), &served, &version)?;
                whole.push(Served {
                    path: streamed.path.clone(),
                    served: served.clone(),
                    known: Known::new(&version, sha256.clone()),
                });
                changes.push(Change {
                    path: streamed.path,
                    there: Some(Known::new(&version, sha256)),
                    served,
                    changed_there: true,
                    outdated: Some(streamed.file),
                    ..Change::default()
                });
                continue;
            }
            let here = snapshot.here.remove(&key);
            // The size and the time can miss a change, so whatever this device
            // replaces is read again.
            let kept = here
                .as_ref()
                .is_none_or(|file| known_as(base, &file.sha256));
            let sha256 = match base {
                Some(base) if unchanged && kept && !base.sha256.is_empty() => base.sha256.clone(),
                _ => shelf.fetch(&self.cas(), &served, &version)?,
            };
            let path = here.as_ref().map_or(&served, |file| &file.path).clone();
            whole.push(Served {
                path: path.clone(),
                served: served.clone(),
                known: Known::new(&version, sha256.clone()),
            });
            if here.as_ref().is_some_and(|file| file.sha256 == sha256) {
                state.base.insert(key, Known::new(&version, sha256));
                continue;
            }
            let unread = unchanged && base.is_some_and(|base| base.sha256.is_empty());
            let seen = known_as(base, &sha256);
            if here.is_none() && (unread || seen) {
                state.base.insert(key, Known::new(&version, sha256.clone()));
            }
            changes.push(Change {
                changed_here: !kept,
                // Some servers give a file that did not change another time. One
                // that was deleted here stays away until the server changes it.
                changed_there: !unread && !seen,
                path,
                there: Some(Known::new(&version, sha256)),
                here,
                served,
                outdated: None,
            });
        }
        // Files that the server lacks. One it deleted is not sent again.
        let here = std::mem::take(&mut snapshot.here);
        changes.extend(here.into_iter().filter_map(|(key, file)| {
            (!known_as(state.base.get(&key), &file.sha256)).then(|| Change {
                path: file.path.clone(),
                here: Some(file),
                changed_here: true,
                ..Change::default()
            })
        }));
        Ok(Compared {
            current,
            changes,
            served: whole,
        })
    }

    /// The server's file `served` as a snapshot group for `path`.
    fn group(
        &self,
        shelf: &Shelf<'_>,
        path: &str,
        served: &str,
        there: &Known,
    ) -> Reply<SnapshotGroup> {
        let mut sha256 = there.sha256.clone();
        if sha256.is_empty() || !self.cas().has_valid_blob(&sha256) {
            sha256 = shelf.fetch(&self.cas(), served, &there.version())?;
            if !there.sha256.is_empty() && sha256 != there.sha256 {
                return Err(Failure::Changed.into());
            }
        }
        Ok(SnapshotGroup {
            group_id: format!("network-{}", &sha256[..8]),
            hint: GroupHint {
                anchor: Anchor::GameDir,
                path: path.into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: path.rsplit('/').next().unwrap_or(path).into(),
                sha256,
                size: there.size,
                mtime_ms: there.modified * 1000,
            }],
        })
    }

    /// The server's files among `changes`. Once they are here, those that this
    /// device could no longer read give way.
    fn groups(&self, shelf: &Shelf<'_>, changes: &[Change]) -> Reply<Vec<SnapshotGroup>> {
        let groups = changes.iter().filter_map(|change| {
            let there = change.there.as_ref()?;
            Some(self.group(shelf, &change.path, &change.served, there))
        });
        let groups = groups.collect::<Reply<_>>()?;
        let outdated = changes.iter().filter_map(|change| change.outdated.clone());
        let outdated: Vec<_> = outdated.collect();
        self.store.drop_files(&outdated).map_err(text)?;
        Ok(groups)
    }

    /// Keeps the whole save set as the server has it among the backups. Its
    /// saves outside the game's folder are this device's.
    fn back_up_server(
        &self,
        meta: &SaveSetMeta,
        shelf: &Shelf<'_>,
        served: &[Served],
    ) -> Reply<()> {
        if served.is_empty() {
            return Ok(());
        }
        let groups = served
            .iter()
            .map(|file| self.group(shelf, &file.path, &file.served, &file.known));
        let mut groups: Vec<_> = groups.collect::<Reply<_>>()?;
        let _profiles = lock_profiles();
        let live = save_sets::capture_live_snapshot(
            &mut self.active(meta)?,
            self.roots,
            self.registry,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
            &[],
        )?;
        let outside = live
            .groups
            .iter()
            .filter(|g| g.hint.anchor != Anchor::GameDir);
        groups.extend(outside.cloned());
        let revision = SaveRevision {
            rev_id: save_sets::new_random_id("rev"),
            kind: RevisionKind::PreSync,
            origin_device_name: self.server_name(),
            total_bytes: size_of(&groups),
            content_digest: save_sets::compute_content_digest(&groups, &live.registry_groups),
            groups,
            ..live
        };
        save_sets::save_revision(&self.home.0, &revision).map_err(text)
    }

    /// `meta` as it is now. Fails once another set is in use, whose saves are
    /// the ones here. Requires the profiles' lock.
    fn active(&self, meta: &SaveSetMeta) -> Reply<SaveSetMeta> {
        let active = save_sets::load_existing_active_set_meta(&self.home.0, &self.game.id);
        let same = active.filter(|active| active.set_id == meta.set_id);
        same.ok_or_else(|| PENDING.into())
    }

    fn server_name(&self) -> Option<String> {
        let config = self.home.config().ok()?;
        let mut servers = config.servers.into_iter();
        let server = servers.find(|server| server.id == self.origin.server)?;
        Some(server.name)
    }

    /// Deletes what earlier uploads left on the server.
    fn discard(&self, state: &mut State, shelf: &Shelf<'_>) -> Result<(), Failure> {
        while let Some(path) = state.staged.last() {
            match shelf.remote.delete(&join(&shelf.root, path)) {
                Ok(()) | Err(Failure::Missing) => state.staged.pop(),
                Err(failure) => return Err(failure),
            };
        }
        Ok(())
    }

    /// Puts this device's version of every change on the server. All of them are
    /// there before the first one takes its place. When one cannot, the others
    /// go back, so that the PC does not find half of a save.
    fn send(
        &self,
        state: &mut State,
        shelf: &mut Shelf<'_>,
        served: &str,
        changes: &[Change],
    ) -> Reply<()> {
        let word = |failure| match failure {
            Failure::Denied(_) => "network_saves_read_only".into(),
            failure => String::from(failure),
        };
        let id = new_id().map_err(text)?;
        let mut uploads = Vec::new();
        for change in changes {
            let Some(here) = &change.here else { continue };
            let path = match change.there {
                Some(_) => change.served.clone(),
                None => shelf.place(&change.path).map_err(word)?,
            };
            uploads.push(Upload {
                staged: staged(&path, &id),
                path,
                here,
                replaces: change.there.as_ref(),
            });
        }
        let shelf = &*shelf;
        let full = |path: &str| join(&shelf.root, path);
        // Known before anything is sent: a failure can leave a part of it.
        state.staged = uploads.iter().map(|upload| upload.staged.clone()).collect();
        save_state(self.home, self.copy, &self.game.id, state)?;
        let mut done = Vec::new();
        let result = (|| -> Reply<()> {
            for upload in &uploads {
                let sent = shelf
                    .remote
                    .create(&full(&upload.staged), &upload.here.bytes);
                sent.map_err(word)?;
                // A lost connection can cut the file short.
                let arrived = shelf.remote.version(&full(&upload.staged))?;
                if arrived.is_none_or(|version| version.size != upload.here.bytes.len() as u64) {
                    return Err(Failure::Changed.into());
                }
            }
            let still = |upload: &Upload| -> Result<(), Failure> {
                let current = shelf.remote.version(&full(&upload.path))?;
                if current != upload.replaces.map(Known::version) {
                    return Err(Failure::Changed);
                }
                Ok(())
            };
            for upload in &uploads {
                still(upload)?;
            }
            for upload in &uploads {
                still(upload)?;
                let version = self.place(shelf, upload).map_err(word)?;
                state.staged.retain(|staged| *staged != upload.staged);
                done.push((upload, version.clone()));
                // The PC may have saved at the same moment.
                if shelf.fetch(&self.cas(), &upload.path, &version)? != upload.here.sha256 {
                    done.pop();
                    return Err(Failure::Changed.into());
                }
                let known = Known::new(&version, upload.here.sha256.clone());
                state.base.insert(fold(&upload.path), known);
            }
            Ok(())
        })();
        if result.is_err() {
            while let Some((upload, version)) = done.last() {
                if let Err(error) = self.put_back(state, shelf, upload, version) {
                    log::warn!("network saves: {error}");
                    break;
                }
                done.pop();
            }
        }
        // What stays is the next exchange's to delete.
        let _ = self.discard(state, shelf);
        let sent = done
            .into_iter()
            .map(|(upload, version)| (join(served, &upload.path), version));
        self.store.sent(sent).map_err(text)?;
        result
    }

    /// Gives an uploaded file its name, and returns its version.
    fn place(&self, shelf: &Shelf<'_>, upload: &Upload) -> Result<Version, Failure> {
        let (from, to) = (
            join(&shelf.root, &upload.staged),
            join(&shelf.root, &upload.path),
        );
        shelf.remote.rename(&from, &to, upload.replaces.is_some())?;
        shelf.remote.version(&to)?.ok_or(Failure::Missing)
    }

    /// Undoes one upload, unless the server's file is another one by now.
    fn put_back(
        &self,
        state: &mut State,
        shelf: &Shelf<'_>,
        upload: &Upload,
        version: &Version,
    ) -> Reply<()> {
        let path = join(&shelf.root, &upload.path);
        let key = fold(&upload.path);
        if let Some(replaced) = upload.replaces {
            let bytes = self.cas().get_blob(&replaced.sha256)?;
            state.staged.push(upload.staged.clone());
            let staged = join(&shelf.root, &upload.staged);
            shelf.remote.create(&staged, &bytes)?;
            if shelf.remote.version(&path)?.as_ref() != Some(version) {
                return Err(Failure::Changed.into());
            }
            let version = self.place(shelf, upload)?;
            state
                .base
                .insert(key, Known::new(&version, replaced.sha256.clone()));
        } else {
            if shelf.remote.version(&path)?.as_ref() != Some(version) {
                return Err(Failure::Changed.into());
            }
            shelf.remote.delete(&path)?;
            state.base.remove(&key);
        }
        Ok(())
    }

    /// Puts the server's version of every change in this device's folder, and
    /// removes what only this device has. All of it is backed up first.
    fn take(
        &self,
        state: &mut State,
        meta: &SaveSetMeta,
        shelf: &Shelf<'_>,
        served: &str,
        changes: &[Change],
    ) -> Reply<()> {
        let groups = self.groups(shelf, changes)?;
        let revision = SaveRevision {
            version: meta.version,
            rev_id: save_sets::new_random_id("rev"),
            parent_rev: meta.head_rev.clone(),
            extra_parents: Vec::new(),
            set_id: meta.set_id.clone(),
            kind: RevisionKind::ActiveHead,
            pinned: false,
            label: None,
            origin_device_id: None,
            origin_device_name: self.server_name(),
            created_at: crate::library::now(),
            total_bytes: size_of(&groups),
            content_digest: save_sets::compute_content_digest(&groups, &[]),
            groups,
            registry_groups: Vec::new(),
        };
        // Saves that only this device has do not belong to the others.
        let alone = changes.iter().filter(|change| change.there.is_none());
        let removed: Vec<_> = alone
            .map(|change| (Anchor::GameDir, change.path.clone()))
            .collect();
        let _profiles = lock_profiles();
        let meta = self.active(meta)?;
        save_sets::save_revision(&self.home.0, &revision).map_err(text)?;
        save_sets::apply_revision_transactional(
            &self.game.id,
            &mut meta.clone(),
            &meta,
            &revision,
            self.roots,
            self.registry,
            &TxOptions {
                op: "network",
                selection: None,
                backup_kind: RevisionKind::PreSync,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::Keep,
                removed: &removed,
                extra_reg_imports: &[],
            },
            || Ok(()),
        )?;
        let mut taken = Vec::new();
        for change in changes {
            if let Some(there) = &change.there {
                state.base.insert(fold(&change.path), there.clone());
                taken.push((join(served, &change.served), there.version()));
            }
        }
        self.store.sent(taken).map_err(text)
    }
}

struct Upload<'a> {
    /// In the game's folder, as the server spells it.
    path: String,
    staged: String,
    here: &'a Local,
    replaces: Option<&'a Known>,
}

fn local(state: &State, path: String, bytes: Vec<u8>, modified: u64) -> Local {
    let sha256 = sha256_hex(&bytes);
    let known = known_as(state.base.get(&fold(&path)), &sha256);
    Local {
        path,
        sha256,
        modified,
        bytes: if known { Vec::new() } else { bytes },
    }
}

/// Names the contents that differ between the two sides.
fn name_of(changes: &[Change]) -> String {
    let mut names = String::new();
    for change in changes.iter().filter(|c| c.changed_here || c.changed_there) {
        let here = change.here.as_ref().map_or("", |file| &file.sha256);
        let there = change.there.as_ref().map_or("", |file| &file.sha256);
        names += &format!("{}\n{here}\n{there}\n", fold(&change.path));
    }
    sha256_hex(names.as_bytes())
}

fn in_folder(location: &&TrackedLocation) -> bool {
    location.enabled && location.anchor == Anchor::GameDir
}

fn known_as(base: Option<&Known>, sha256: &str) -> bool {
    base.is_some_and(|base| base.sha256 == sha256)
}

fn size_of(groups: &[SnapshotGroup]) -> u64 {
    let files = groups.iter().flat_map(|group| &group.files);
    files.map(|file| file.size).sum()
}

/// Names the files of `store` that only an exchange takes from the server.
pub(super) fn held(
    home: &Home,
    copy: &str,
    library: &[LibraryGame],
    store: &Store,
) -> Reply<impl Fn(&Entry) -> bool + use<>> {
    let mut scopes = Vec::new();
    let paired = home
        .origin(copy)
        .map_err(text)?
        .is_some_and(|o| o.paired.is_some());
    for game in games_in(home, copy, library) {
        if (paired || state(home, copy, &game.id)?.sync)
            && let Some(meta) = save_sets::load_existing_active_set_meta(&home.0, &game.id)
        {
            let folder = game.folder.canonicalize().map_err(text)?;
            scopes.extend(Scope::new(&meta, &folder, store));
        }
    }
    Ok(move |entry: &Entry| scopes.iter().any(|scope| scope.holds_entry(entry)))
}

/// Requires `exchanging`, or a running session could start in between. `lease`
/// is the one of a caller that does not need it any more.
fn exchange(
    app: &AppHandle,
    copy: &str,
    game: &str,
    when: When,
    lease: Option<Lease>,
) -> Reply<()> {
    let home = Home::of(app)?;
    if !state(&home, copy, game)?.sync {
        return Ok(());
    }
    let result = (|| {
        let origin = super::game(&home, copy)?;
        if origin.paired.is_some() {
            return Err("network_saves_read_only".into());
        }
        let game = save_sets::lookup_game(app, game)?;
        let drive_c = save_sets::drive_c_for(app);
        let store = network().open_within(&home, copy, &origin)?;
        save_sets::with_registry_io(app, &home.0, &game, |registry| {
            Exchange {
                home: &home,
                copy,
                origin: &origin,
                store: &store,
                connect: &|| home.connect(&origin.server),
                game: &game,
                roots: &save_sets::build_roots(&home.0, &drive_c, &game),
                registry,
            }
            .run(when, lease)
        })
    })();
    match &result {
        Ok(()) => drop(network().unsent.lock().unwrap().take_if(|id| id == game)),
        Err(error) => {
            log::warn!("network saves: {error}");
            mark(&home, copy, game, error)?;
        }
    }
    result
}

/// Keeps for the player why the saves are not the same on both sides.
fn mark(home: &Home, copy: &str, game: &str, trouble: &str) -> Reply<()> {
    let mut state = state(home, copy, game)?;
    if state.trouble.as_deref() != Some(trouble) {
        state.trouble = Some(trouble.into());
        save_state(home, copy, game, &state)?;
    }
    Ok(())
}

/// Makes the saves of `game` current before it starts. Only what the player has
/// to decide stops the start.
pub(crate) fn before_start(app: &AppHandle, game: &str) -> Reply<()> {
    let copy = {
        let playing = network().playing.lock().unwrap();
        playing
            .as_ref()
            .map(|playing| (playing.id.clone(), playing.online))
    };
    let Some((copy, online)) = copy else {
        return Ok(());
    };
    let _exchanging = network().exchanging();
    // Without an answer to the listing there is none to this either.
    if online {
        match exchange(app, &copy, game, When::Starting, None) {
            Err(error) if error == CONFLICT => return Err(error),
            _ => whole(app, game)?,
        }
    }
    if let Err(error) = Home::of(app).and_then(|home| expect(&home, &copy, game)) {
        log::warn!("network saves: {error}");
    }
    Ok(())
}

/// Counts the saves of a session as unsent until they have arrived, also if the
/// system ends the launcher before that. Returns whether they are to be sent.
fn expect(home: &Home, copy: &str, game: &str) -> Reply<bool> {
    let sync = state(home, copy, game)?.sync;
    if sync {
        mark(home, copy, game, PENDING)?;
    }
    Ok(sync)
}

/// Fails while the files here are partly of one save and partly of another.
fn whole(app: &AppHandle, game: &str) -> Reply<()> {
    match save_sets::load_pending_tx(&Home::of(app)?.0, game) {
        Some(_) => Err("save_tx_pending".into()),
        None => Ok(()),
    }
}

/// Sends the saves of the game that was played. The next session can start as
/// soon as these are read, and waits for the rest before it touches a save.
pub(crate) fn after_play(
    app: &AppHandle,
    copy: &str,
    game: &str,
    lease: Option<Lease>,
    quitting: bool,
) {
    let _exchanging = network().exchanging();
    let expected = Home::of(app).and_then(|home| expect(&home, copy, game));
    if expected == Ok(false) || quitting {
        return;
    }
    let sent = exchange(app, copy, game, When::Ended, lease);
    tell(app, sent.err().map(|_| game));
}

/// Tells the player whose saves stayed here.
fn tell(app: &AppHandle, unsent: Option<&str>) {
    *network().unsent.lock().unwrap() = unsent.map(str::to_owned);
    let _ = app.emit("network_saves_sent", unsent);
}

/// What was told before the page could listen.
#[tauri::command]
pub fn network_unsent() -> Option<String> {
    network().unsent.lock().unwrap().take()
}

/// Sends what earlier runs of the launcher could not.
pub(crate) fn resume(app: &AppHandle, lease: Lease) {
    let _exchanging = network().exchanging();
    let library = library(app);
    let mut lease = Some(lease);
    let Ok(home) = Home::of(app) else { return };
    let copies = home.games().unwrap_or_default();
    for (copy, origin) in copies {
        if origin.paired.is_some() {
            continue;
        }
        for game in games_in(&home, &copy, &library) {
            let trouble = match state(&home, &copy, &game.id) {
                Ok(state) => state.trouble.filter(|_| state.sync),
                Err(error) => {
                    log::warn!("network saves of {}: {error}", game.id);
                    None
                }
            };
            if trouble.is_none_or(|code| code == CONFLICT || code == OTHER_SET) {
                continue;
            }
            // Another game or file operation goes first. Its end or the next
            // start sends the rest.
            let free = || app.state::<Activity>().acquire().ok();
            let Some(lease) = lease.take().or_else(free) else {
                return;
            };
            if exchange(app, &copy, &game.id, When::Ended, Some(lease)).is_err() {
                tell(app, Some(&game.id));
            }
        }
    }
}

pub(crate) fn library(app: &AppHandle) -> Vec<LibraryGame> {
    let library = app.state::<Mutex<Library>>();
    let library = library.lock().unwrap();
    library.games.clone()
}

/// The library's games that run from the managed copy `copy`.
pub(super) fn games_in<'a>(
    home: &Home,
    copy: &str,
    library: &'a [LibraryGame],
) -> impl Iterator<Item = &'a LibraryGame> {
    let folder = home.imports().join(copy).canonicalize().ok();
    library.iter().filter(move |game| {
        let inside = |folder: &PathBuf| {
            let path = game.folder.canonicalize();
            path.is_ok_and(|path| path.starts_with(folder))
        };
        folder.as_ref().is_some_and(inside)
    })
}

/// What the storage page says about the saves of one game.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    game_id: String,
    sync: bool,
    /// Why the saves are not the same on both sides.
    trouble: Option<String>,
    /// All known saves lie outside the game's folder.
    elsewhere: bool,
}

impl View {
    pub(super) fn of(home: &Home, copy: &str, game: &LibraryGame) -> Self {
        // A state that cannot be read is no consent to write to the server.
        let state = state(home, copy, &game.id).unwrap_or_default();
        let meta = save_sets::load_existing_active_set_meta(&home.0, &game.id);
        let locations = meta.map(|meta| meta.profile.locations).unwrap_or_default();
        let mut known = locations.iter().filter(|location| location.enabled);
        Self {
            game_id: game.id.clone(),
            sync: state.sync,
            trouble: state.trouble.filter(|_| state.sync),
            elsewhere: known.clone().next().is_some() && !known.any(|l| in_folder(&l)),
        }
    }
}

/// Sends the saves of a game now. [`View`] tells the outcome.
#[tauri::command]
pub async fn network_send_saves(app: AppHandle, game_id: String) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let home = Home::of(&app)?;
        let (copy, _) = copy_with(&app, &home, &game_id)?;
        let _exchanging = network().exchanging();
        match exchange(&app, &copy, &game_id, When::Ended, Some(files)) {
            Err(error) if state(&home, &copy, &game_id)?.trouble != Some(error.clone()) => {
                Err(error)
            }
            _ => Ok(()),
        }
    })
    .await
}

/// Shares the saves of a game that the player has just added.
pub(super) fn share(home: &Home, copy: &str, game: &str) -> Reply<()> {
    let state = State {
        sync: true,
        ..State::default()
    };
    save_state(home, copy, game, &state)
}

/// Turns syncing on or off for one game. Its saves count as unsent, as they can
/// have changed while it was off, and the server holds the set in use.
fn set_sync(home: &Home, copy: &str, game: &str, on: bool) -> Reply<()> {
    let mut state = state(home, copy, game)?;
    state.sync = on;
    if on {
        let active = save_sets::active_set_id(&home.0, game);
        if state.set_id != active.unwrap_or_default() {
            state.set_id.clear();
            state.base.clear();
            state.backed_up = false;
        }
        state.conflict = None;
        state.trouble = Some(PENDING.into());
    }
    save_state(home, copy, game, &state)
}

/// The caller sends the saves next ([`network_send_saves`]).
#[tauri::command]
pub async fn network_sync_saves(app: AppHandle, game_id: String, on: bool) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let _files = files;
        let home = Home::of(&app)?;
        let (copy, _) = copy_with(&app, &home, &game_id)?;
        let _exchanging = network().exchanging();
        set_sync(&home, &copy, &game_id, on)
    })
    .await
}

/// The two sides between which the player chooses.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sides {
    id: String,
    set_name: String,
    server: String,
    here: u64,
    there: u64,
}

fn copy_with(app: &AppHandle, home: &Home, game: &str) -> Reply<(String, Origin)> {
    let folder = save_sets::lookup_game(app, game)?.folder;
    let folder = folder.canonicalize().map_err(text)?;
    let copy = copy_of(home, &folder).map_err(text)?;
    match copy {
        Some((_, origin)) if origin.paired.is_some() => Err("network_saves_read_only".into()),
        Some(copy) => Ok(copy),
        None => Err("network_missing".into()),
    }
}

#[tauri::command]
pub async fn network_saves_conflict(app: AppHandle, game_id: String) -> Reply<Option<Sides>> {
    blocking(move || {
        let home = Home::of(&app)?;
        let (copy, origin) = copy_with(&app, &home, &game_id)?;
        let Some(conflict) = state(&home, &copy, &game_id)?.conflict else {
            return Ok(None);
        };
        let config = home.config().map_err(text)?;
        let mut servers = config.servers.into_iter();
        let server = servers.find(|server| server.id == origin.server);
        let meta = save_sets::load_existing_active_set_meta(&home.0, &game_id);
        Ok(Some(Sides {
            id: conflict.id,
            set_name: meta.map(|meta| meta.name).unwrap_or_default(),
            server: server.map(|server| server.name).unwrap_or_default(),
            here: conflict.here,
            there: conflict.there,
        }))
    })
    .await
}

/// Keeps this device's saves or the server's; the others are backed up. Fails
/// with another conflict when either side is no longer what `id` names.
#[tauri::command]
pub async fn network_resolve_saves(
    app: AppHandle,
    game_id: String,
    id: String,
    here: bool,
) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let _files = files;
        let home = Home::of(&app)?;
        let (copy, _) = copy_with(&app, &home, &game_id)?;
        let _exchanging = network().exchanging();
        let result = exchange(&app, &copy, &game_id, When::Chosen { here, id }, None);
        whole(&app, &game_id)?;
        result
    })
    .await
}

#[cfg(all(test, desktop))]
mod tests;
