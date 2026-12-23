//! Saves of a network game that lie in its folder, kept the same here and on
//! the server (HOST-NET-10, HOST-NET-11).
//!
//! The PC plays the original game there, so the server holds plain files and
//! nothing says who wrote them. `network/<copy>/saves/<game>.json` records the
//! files both sides had last. A side whose files differ from that has changed.
//! All files of a game go one way together, because its slots and its global
//! flags belong together.
use super::{
    Failure, Home, Listed, MAX_DEPTH, Origin, Remote, Reply, blocking, copy_of, join, litter,
    network, read_json,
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
use crate::saves::{Anchor, LocationKind, TrackedLocation, lock_profiles, normalize_nfc};
use adv_shell::network::{Store, Version, is_remote};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Conflict {
    here: u64,
    there: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// The save set that the server's folder holds.
    set_id: String,
    /// By [`fold`]ed path in the server's folder.
    base: BTreeMap<String, Known>,
    /// Why the saves are not the same on both sides.
    trouble: Option<String>,
    conflict: Option<Conflict>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// Takes newer saves of the server too.
    Starting,
    /// Only sends: the next start takes what the server has.
    Ended,
    /// The player chose this device's saves or the server's.
    Chosen { here: bool },
}

struct Local {
    path: String,
    host: PathBuf,
    sha256: String,
    /// In milliseconds since 1970.
    modified: u64,
}

/// A file that differs between the two sides.
struct Change {
    /// In the server's folder.
    path: String,
    here: Option<Local>,
    there: Option<Known>,
    changed_here: bool,
    changed_there: bool,
    /// Both sides once had what the server holds now.
    seen: bool,
}

/// Windows and the server tell names apart in different ways.
fn fold(path: &str) -> String {
    normalize_nfc(path).to_lowercase()
}

fn text(error: io::Error) -> String {
    error.to_string()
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
    crate::sync_cloud::write_private_json(&state_path(home, copy, game), state).map_err(text)
}

/// The server's folders, each listed once.
struct Shelf<'a> {
    remote: &'a dyn Remote,
    root: &'a str,
    folders: BTreeMap<String, Vec<Listed>>,
}

impl Shelf<'_> {
    fn list(&mut self, folder: &str) -> Result<&[Listed], Failure> {
        if !self.folders.contains_key(folder) {
            let children = self.remote.list(&join(self.root, folder))?;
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
            let child = children.iter().find(|child| child.name == name);
            let alike = || children.iter().find(|c| fold(&c.name) == fold(name));
            let Some(child) = child.or_else(alike).cloned() else {
                return Ok(None);
            };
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
                if !entry.unsized_file {
                    files.insert(fold(&path), (path, entry.version));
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
                self.remote.create_folder(&join(self.root, &folder))?;
                self.folders.clear();
                folder
            }
        };
        Ok(join(&folder, name))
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
    fn run(&self, when: When) -> Reply<()> {
        let mut state = state(self.home, self.copy, &self.game.id)?;
        let before = state.clone();
        let result = self.exchange(&mut state, when);
        state.trouble = result.as_ref().err().cloned();
        if state.trouble.as_deref() != Some(CONFLICT) {
            state.conflict = None;
        }
        if state != before {
            save_state(self.home, self.copy, &self.game.id, &state)?;
        }
        result
    }

    fn exchange(&self, state: &mut State, when: When) -> Reply<()> {
        let data_dir = &self.home.0;
        let meta = {
            let _profiles = lock_profiles();
            // A borrowed set is not the player's progress.
            if save_sets::has_temporary_revert(data_dir, &self.game.id) {
                return Ok(());
            }
            save_sets::load_existing_active_set_meta(data_dir, &self.game.id)
        };
        let Some(meta) = meta else {
            return Ok(());
        };
        let locations: Vec<_> = meta.profile.locations.iter().filter(in_folder).collect();
        if locations.is_empty() {
            return Ok(());
        }
        if state.set_id != meta.set_id {
            if save_sets::load_set_meta(data_dir, &state.set_id).is_some() {
                return Err(OTHER_SET.into());
            }
            *state = State {
                set_id: meta.set_id.clone(),
                ..State::default()
            };
        }
        let folder = self.roots.game_folder.canonicalize().map_err(text)?;
        let prefix = folder
            .strip_prefix(self.store.root())
            .ok()
            .and_then(Path::to_str)
            .ok_or("network_missing")?;
        let allowed = |path: &str| {
            let below = path.get(prefix.len()..).unwrap_or_default();
            let below = below.trim_start_matches('/');
            !is_unsafe_import_target(Anchor::GameDir, below)
                && !save_sets::is_ignored_in(&meta.profile.ignored, Anchor::GameDir, below)
        };
        let (mut here, streamed) = self.here(&folder, prefix, &locations)?;
        here.retain(|_, file| allowed(&file.path));
        if when == When::Ended
            && here
                .iter()
                .all(|(key, file)| known_as(state.base.get(key), &file.sha256))
        {
            return Ok(());
        }

        let remote = (self.connect)()?;
        let mut shelf = Shelf {
            remote: &*remote,
            root: &self.origin.path,
            folders: BTreeMap::new(),
        };
        // A folder without the game is not the game: its drive may be missing.
        if shelf.find(&join(prefix, &self.game.exe))?.is_none()
            && (is_remote(&folder.join(&self.game.exe)) || shelf.list("")?.is_empty())
        {
            return Err(Failure::Missing.into());
        }
        let mut there = BTreeMap::new();
        for location in &locations {
            shelf.collect(&join(prefix, &location.path), &mut there)?;
        }
        there.retain(|key, (path, version)| {
            allowed(path) && !streamed.contains(key) && version.size <= MAX_SIZE
        });
        let changes = self.compare(state, &*remote, here, there)?;

        let changed_here = changes.iter().any(|change| change.changed_here);
        let changed_there = changes.iter().any(|change| change.changed_there);
        match when {
            When::Chosen { here: true } => {
                self.back_up_server(&meta, prefix, &*remote, &changes)?;
                // The player has seen these, so only a later change is one. The
                // start that follows sends, and does not depend on it.
                for change in &changes {
                    if let Some(there) = &change.there {
                        state.base.insert(fold(&change.path), there.clone());
                    }
                }
                Ok(())
            }
            When::Chosen { here: false } => self.take(state, &meta, prefix, &*remote, &changes),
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
                });
                Err(CONFLICT.into())
            }
            _ if changed_here => {
                // What the server had before its first save from here stays
                // restorable.
                if changes.iter().any(|c| c.there.is_some() && !c.seen) {
                    self.back_up_server(&meta, prefix, &*remote, &changes)?;
                }
                self.send(state, &mut shelf, &changes)
            }
            When::Starting if changed_there => self.take(state, &meta, prefix, &*remote, &changes),
            _ => Ok(()),
        }
    }

    /// The save files that are this device's own, and the names of those that
    /// still come from the server.
    fn here(
        &self,
        folder: &Path,
        prefix: &str,
        locations: &[&TrackedLocation],
    ) -> Reply<(BTreeMap<String, Local>, BTreeSet<String>)> {
        let mut files = BTreeMap::new();
        let mut streamed = BTreeSet::new();
        for location in locations {
            let Some(host) = crate::saves::resolve_host_path(
                Anchor::GameDir,
                &location.path,
                folder,
                self.roots.drive_c,
                None,
            ) else {
                continue;
            };
            let mut open = vec![host];
            while let Some(host) = open.pop() {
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
                if !metadata.is_file() {
                    continue;
                }
                let below = host.strip_prefix(folder).ok().and_then(Path::to_str);
                let path = join(prefix, below.ok_or("a save file has an unusable name")?);
                let key = fold(&path);
                if is_remote(&host) || metadata.len() > MAX_SIZE {
                    streamed.insert(key);
                    continue;
                }
                let modified = metadata.modified().map_err(text)?;
                let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
                let file = Local {
                    sha256: sha256_hex(&fs::read(&host).map_err(text)?),
                    modified: since.as_millis() as u64,
                    path,
                    host,
                };
                files.insert(key, file);
            }
        }
        Ok((files, streamed))
    }

    /// The files whose contents differ. Those that are the same become the base.
    fn compare(
        &self,
        state: &mut State,
        remote: &dyn Remote,
        mut here: BTreeMap<String, Local>,
        there: BTreeMap<String, (String, Version)>,
    ) -> Reply<Vec<Change>> {
        let taken: BTreeMap<_, _> = self
            .store
            .taken()
            .into_iter()
            .map(|(path, version)| (fold(&path), version))
            .collect();
        let mut changes = Vec::new();
        for (key, (path, version)) in there {
            let here = here.remove(&key);
            let base = state.base.get(&key);
            let unchanged = match base {
                Some(base) => base.version() == version,
                None => taken
                    .get(&key)
                    .is_some_and(|v| v.as_ref() == Some(&version)),
            };
            // A file that is new on the server arrives with the next start, and
            // one that was deleted here stays away until the server changes it.
            if here.is_none() && (unchanged || (base.is_none() && !taken.contains_key(&key))) {
                continue;
            }
            let sha256 = match base {
                Some(base) if unchanged => base.sha256.clone(),
                _ => self.fetch(remote, &path, &version)?,
            };
            if here.as_ref().is_some_and(|file| file.sha256 == sha256) {
                state.base.insert(key, Known::new(&version, sha256));
                continue;
            }
            // Some servers give a file that did not change another time.
            let seen = known_as(base, &sha256);
            let changed_here = here
                .as_ref()
                .is_some_and(|file| !known_as(base, &file.sha256));
            changes.push(Change {
                changed_here,
                changed_there: !unchanged && !seen,
                seen,
                there: Some(Known::new(&version, sha256)),
                here,
                path,
            });
        }
        // Files that the server lacks. One it deleted is not sent again.
        changes.extend(here.into_iter().filter_map(|(key, file)| {
            let changed_here = !known_as(state.base.get(&key), &file.sha256);
            changed_here.then(|| Change {
                path: file.path.clone(),
                here: Some(file),
                there: None,
                changed_here,
                changed_there: false,
                seen: false,
            })
        }));
        Ok(changes)
    }

    /// Downloads one version of a file into the snapshot storage.
    fn fetch(&self, remote: &dyn Remote, path: &str, version: &Version) -> Reply<String> {
        let mut bytes = vec![0; version.size as usize];
        let full = join(&self.origin.path, path);
        for (index, piece) in bytes.chunks_mut(PIECE).enumerate() {
            remote.read(&full, version, (index * PIECE) as u64, piece)?;
        }
        let (sha256, _) = CasStore::new(&self.home.0).put_blob(path, &bytes)?;
        Ok(sha256)
    }

    /// The server's contents of `change` as one snapshot group.
    fn group(&self, remote: &dyn Remote, prefix: &str, change: &Change) -> Reply<SnapshotGroup> {
        let there = change.there.as_ref().expect("a file of the server");
        if !CasStore::new(&self.home.0).has_valid_blob(&there.sha256)
            && self.fetch(remote, &change.path, &there.version())? != there.sha256
        {
            return Err(Failure::Changed.into());
        }
        let below = change.path[prefix.len()..].trim_start_matches('/');
        Ok(SnapshotGroup {
            group_id: format!("network-{}", &there.sha256[..8]),
            hint: GroupHint {
                anchor: Anchor::GameDir,
                path: below.into(),
                kind: LocationKind::File,
            },
            files: vec![SnapshotFile {
                rel: below.rsplit('/').next().unwrap_or(below).into(),
                sha256: there.sha256.clone(),
                size: there.size,
                mtime_ms: there.modified * 1000,
            }],
        })
    }

    /// Keeps the whole save set as the server has it among the backups.
    fn back_up_server(
        &self,
        meta: &SaveSetMeta,
        prefix: &str,
        remote: &dyn Remote,
        changes: &[Change],
    ) -> Reply<()> {
        let on_server = changes.iter().filter(|change| change.there.is_some());
        let mut groups: Vec<_> = on_server
            .map(|change| self.group(remote, prefix, change))
            .collect::<Reply<_>>()?;
        if groups.is_empty() {
            return Ok(());
        }
        let _profiles = lock_profiles();
        let live = save_sets::capture_live_snapshot(
            &mut meta.clone(),
            self.roots,
            self.registry,
            RevisionKind::ActiveHead,
            None,
            false,
            &[],
            &[],
        )?;
        let differs: BTreeSet<_> = changes.iter().map(|change| fold(&change.path)).collect();
        for group in &live.groups {
            let mut group = group.clone();
            let hint = group.hint.clone();
            if hint.anchor == Anchor::GameDir {
                group.files.retain(|file| {
                    let below = match hint.kind {
                        LocationKind::Directory => join(&hint.path, &file.rel),
                        LocationKind::File => hint.path.clone(),
                    };
                    !differs.contains(&fold(&join(prefix, &below)))
                });
            }
            groups.push(group);
        }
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

    fn server_name(&self) -> Option<String> {
        let config = self.home.config().ok()?;
        let mut servers = config.servers.into_iter();
        let server = servers.find(|server| server.id == self.origin.server)?;
        Some(server.name)
    }

    /// Puts this device's version of every change on the server. All of them are
    /// there before the first one takes its place.
    fn send(&self, state: &mut State, shelf: &mut Shelf<'_>, changes: &[Change]) -> Reply<()> {
        let word = |failure| match failure {
            Failure::Denied(_) => "network_saves_read_only".into(),
            failure => String::from(failure),
        };
        let remote = shelf.remote;
        let mut uploads: Vec<Upload> = Vec::new();
        let mut sent = Vec::new();
        let result = (|| -> Reply<()> {
            for change in changes {
                let Some(here) = &change.here else { continue };
                let bytes = fs::read(&here.host).map_err(text)?;
                let path = match change.there {
                    Some(_) => change.path.clone(),
                    None => shelf.place(&change.path).map_err(word)?,
                };
                let full = join(&self.origin.path, &path);
                // Known before it is sent: a failure can leave a part of it.
                uploads.push(Upload {
                    path,
                    full: full.clone(),
                    size: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                    replaces: change.there.as_ref().map(Known::version),
                });
                remote.stage(&full, &bytes).map_err(word)?;
            }
            for upload in &uploads {
                let version = remote
                    .commit(&upload.full, upload.size, upload.replaces.as_ref())
                    .map_err(word)?;
                let known = Known::new(&version, upload.sha256.clone());
                state.base.insert(fold(&upload.path), known);
                sent.push((upload.path.clone(), version));
            }
            Ok(())
        })();
        for upload in &uploads[sent.len()..] {
            if let Err(Failure::Unreachable(_)) = remote.discard(&upload.full) {
                // The next upload replaces what is left.
                break;
            }
        }
        self.store.sent(sent).map_err(text)?;
        result
    }

    /// Puts the server's version of every change in this device's folder. The
    /// files it replaces are backed up first.
    fn take(
        &self,
        state: &mut State,
        meta: &SaveSetMeta,
        prefix: &str,
        remote: &dyn Remote,
        changes: &[Change],
    ) -> Reply<()> {
        let arriving = changes.iter().filter(|change| change.there.is_some());
        let groups: Vec<_> = arriving
            .map(|change| self.group(remote, prefix, change))
            .collect::<Reply<_>>()?;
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
        let _profiles = lock_profiles();
        save_sets::save_revision(&self.home.0, &revision).map_err(text)?;
        save_sets::apply_revision_transactional(
            &self.game.id,
            &mut meta.clone(),
            meta,
            &revision,
            self.roots,
            self.registry,
            &TxOptions {
                op: "network",
                backup_kind: RevisionKind::PreSync,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::Keep,
                extra_reg_imports: &[],
            },
            || {
                // Saves that only this device has do not belong to the others.
                for change in changes.iter().filter(|change| change.there.is_none()) {
                    if let Some(here) = &change.here {
                        fs::remove_file(&here.host).map_err(text)?;
                    }
                }
                Ok(())
            },
        )?;
        for change in changes {
            if let Some(there) = &change.there {
                state.base.insert(fold(&change.path), there.clone());
            }
        }
        Ok(())
    }
}

struct Upload {
    path: String,
    full: String,
    size: u64,
    sha256: String,
    replaces: Option<Version>,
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

/// Requires `exchanging`, or a running session could start in between.
fn exchange(app: &AppHandle, copy: &str, game: &str, when: When) -> Reply<()> {
    let home = Home::of(app)?;
    let Some(origin) = home.origin(copy).map_err(text)? else {
        return Ok(());
    };
    if !origin.sync_saves {
        return Ok(());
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
        .run(when)
    })
}

/// Makes the saves of `game` current before it starts. Only a choice that the
/// player has to make stops the start.
pub(crate) fn before_start(app: &AppHandle, game: &str) -> Reply<()> {
    let copy = {
        let playing = network().playing.lock().unwrap();
        // Without an answer to the listing there is none to this either.
        let online = playing.as_ref().filter(|playing| playing.online);
        online.map(|playing| playing.id.clone())
    };
    let Some(copy) = copy else {
        return Ok(());
    };
    let _exchanging = network().exchanging();
    match exchange(app, &copy, game, When::Starting) {
        Err(error) if error == CONFLICT => Err(error),
        Err(error) => {
            log::warn!("network saves: {error}");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Sends the saves of the game that was played. The next session can start at
/// once and waits for this before it touches a save.
pub(crate) fn after_play(
    app: &AppHandle,
    copy: &str,
    game: &str,
    lease: Option<Lease>,
    quitting: bool,
) {
    let _exchanging = network().exchanging();
    drop(lease);
    // Stays if the launcher ends before the saves have arrived.
    let marked = Home::of(app).and_then(|home| {
        let origin = home.origin(copy).map_err(text)?;
        if origin.is_none_or(|origin| !origin.sync_saves) {
            return Ok(());
        }
        let mut state = state(&home, copy, game)?;
        state.trouble = Some(PENDING.into());
        save_state(&home, copy, game, &state)
    });
    if let Err(error) = marked {
        log::warn!("network saves: {error}");
    }
    if quitting {
        return;
    }
    if let Err(error) = exchange(app, copy, game, When::Ended) {
        log::warn!("network saves: {error}");
    }
    let _ = app.emit("network_saves_sent", ());
}

/// Sends what earlier runs of the launcher could not.
pub(crate) fn resume(app: &AppHandle, lease: Lease) {
    let _exchanging = network().exchanging();
    drop(lease);
    let unsent = || -> Reply<Vec<(String, String)>> {
        let home = Home::of(app)?;
        let library = library(app);
        let mut unsent = Vec::new();
        for (copy, _) in home.games().map_err(text)? {
            for game in games_in(&home, &copy, &library) {
                let trouble = state(&home, &copy, &game.id)?.trouble;
                if trouble.is_some_and(|code| code != CONFLICT && code != OTHER_SET) {
                    unsent.push((copy.clone(), game.id.clone()));
                }
            }
        }
        Ok(unsent)
    };
    for (copy, game) in unsent().unwrap_or_default() {
        if let Err(error) = exchange(app, &copy, &game, When::Ended) {
            log::warn!("network saves: {error}");
        }
    }
}

pub(super) fn library(app: &AppHandle) -> Vec<LibraryGame> {
    let library = app.state::<Mutex<Library>>();
    let library = library.lock().unwrap();
    library.games.clone()
}

/// The library's games that run from the managed copy `copy`.
fn games_in<'a>(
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

/// What the storage page says about the saves of a network game.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    sync: bool,
    /// Why the saves are not the same on both sides.
    trouble: Option<String>,
    /// All known saves lie outside the game's folder.
    elsewhere: bool,
}

impl View {
    pub(super) fn of(home: &Home, copy: &str, origin: &Origin, library: &[LibraryGame]) -> Self {
        let mut view = Self {
            sync: origin.sync_saves,
            trouble: None,
            elsewhere: false,
        };
        for game in games_in(home, copy, library) {
            let trouble = state(home, copy, &game.id).unwrap_or_default().trouble;
            view.trouble = view.trouble.or(trouble.filter(|_| view.sync));
            if let Some(meta) = save_sets::load_existing_active_set_meta(&home.0, &game.id) {
                let mut known = meta.profile.locations.iter().filter(|l| l.enabled);
                view.elsewhere |= known.clone().next().is_some() && !known.any(|l| in_folder(&l));
            }
        }
        view
    }
}

/// Sends the saves of a copy's games now. [`View`] tells the outcome.
#[tauri::command]
pub async fn network_send_saves(app: AppHandle, id: String) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let _files = files;
        let home = Home::of(&app)?;
        let _exchanging = network().exchanging();
        for game in games_in(&home, &id, &library(&app)) {
            if let Err(error) = exchange(&app, &id, &game.id, When::Ended) {
                log::warn!("network saves: {error}");
            }
        }
        Ok(())
    })
    .await
}

/// Marks a copy's saves unsent, as they can have changed while syncing was off.
/// From now on the server holds the set in use.
fn begin(home: &Home, copy: &str, library: &[LibraryGame]) -> Reply<()> {
    for game in games_in(home, copy, library) {
        let mut state = state(home, copy, &game.id)?;
        let active = save_sets::active_set_id(&home.0, &game.id);
        if state.set_id != active.unwrap_or_default() {
            state = State::default();
        }
        state.trouble = Some(PENDING.into());
        save_state(home, copy, &game.id, &state)?;
    }
    Ok(())
}

/// The caller sends the saves next ([`network_send_saves`]).
#[tauri::command]
pub async fn network_sync_saves(app: AppHandle, id: String, on: bool) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let _files = files;
        let home = Home::of(&app)?;
        let _exchanging = network().exchanging();
        let mut origin = super::game(&home, &id)?;
        origin.sync_saves = on;
        home.save_origin(&id, &origin).map_err(text)?;
        if !on {
            return Ok(());
        }
        begin(&home, &id, &library(&app))
    })
    .await
}

/// The two sides between which the player chooses.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sides {
    set_name: String,
    server: String,
    here: u64,
    there: u64,
}

fn copy_with(app: &AppHandle, home: &Home, game: &str) -> Reply<(String, Origin)> {
    let folder = save_sets::lookup_game(app, game)?.folder;
    let folder = folder.canonicalize().map_err(text)?;
    let copy = copy_of(home, &folder).map_err(text)?;
    copy.ok_or_else(|| "network_missing".into())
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
            set_name: meta.map(|meta| meta.name).unwrap_or_default(),
            server: server.map(|server| server.name).unwrap_or_default(),
            here: conflict.here,
            there: conflict.there,
        }))
    })
    .await
}

/// Keeps this device's saves or the server's; the others are backed up.
#[tauri::command]
pub async fn network_resolve_saves(app: AppHandle, game_id: String, here: bool) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    blocking(move || {
        let _files = files;
        let home = Home::of(&app)?;
        let (copy, _) = copy_with(&app, &home, &game_id)?;
        let _exchanging = network().exchanging();
        exchange(&app, &copy, &game_id, When::Chosen { here })
    })
    .await
}

#[cfg(all(test, desktop))]
mod tests;
