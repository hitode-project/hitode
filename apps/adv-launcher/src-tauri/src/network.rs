//! Games that stay on a NAS or a cloud drive (HOST-NET-1 to HOST-NET-11).
//!
//! `network/config.json` holds the servers and the storage limit,
//! `network/secrets.json` their passwords, and `network/<id>/` what
//! `imports/<id>` takes from which server. Such a copy is a managed copy whose
//! files are sparse.
pub(crate) mod hitode;
pub(crate) mod saves;
pub(crate) mod smb;
mod webdav;

use crate::game_storage::Activity;
use crate::library::LibraryGame;
use adv_shell::network::{Entry, Source, Store, Trouble, Version};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager};
use zeroize::Zeroizing;

type Reply<T> = Result<T, String>;

const DEFAULT_LIMIT: u64 = 512 * 1024 * 1024;
const MIN_LIMIT: u64 = 128 * 1024 * 1024;
/// A pause that the player notices as a fault rather than as loading.
const PATIENCE: Duration = Duration::from_secs(3);
/// More than any game holds; a listing beyond it is a wrong folder.
const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 32;
/// What servers and desktops keep beside the files.
const LITTER: [&str; 6] = [
    "@eaDir",
    "#recycle",
    ".DS_Store",
    ".AppleDouble",
    "Thumbs.db",
    "desktop.ini",
];

/// One child of a server folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub directory: bool,
    pub version: Version,
    /// The server does not say how large the file is.
    pub unsized_file: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server refused the account.
    Denied(String),
    /// The address is not one of a server.
    Address(String),
    /// The address needs the player's consent to an unencrypted connection.
    Insecure,
    Missing,
    /// The file is not the listed version.
    Changed,
    /// The server cannot send a part of a file.
    Unsupported,
    /// The server has two names that Windows does not tell apart.
    Ambiguous,
    /// The server asks for fewer requests.
    Busy,
    /// Another program holds the file open.
    InUse,
    /// Any other HTTP status.
    Refused(reqwest::StatusCode),
    Unreachable(String),
}

impl Failure {
    /// The launcher words these for the player.
    fn code(&self) -> &'static str {
        match self {
            Self::Denied(_) => "network_denied",
            Self::Address(_) => "network_address",
            Self::Insecure => "network_insecure",
            Self::Missing => "network_missing",
            Self::Changed => "network_changed",
            Self::Unsupported => "network_unsupported",
            Self::Ambiguous => "network_ambiguous",
            Self::Busy => "network_busy",
            Self::InUse => "network_file_in_use",
            Self::Refused(_) | Self::Unreachable(_) => "network_unreachable",
        }
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        log::warn!("network: {failure:?}");
        failure.code().into()
    }
}

/// A server. Paths are relative to its root, with `/` separators.
pub trait Remote: Send + Sync {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure>;
    /// Fills `bytes`, which is not empty, from a file of exactly `version`.
    fn read(
        &self,
        path: &str,
        version: &Version,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), Failure>;
    /// The version that the file at `path` has now, or None without one.
    fn version(&self, path: &str) -> Result<Option<Version>, Failure>;
    /// Writes a file that must not exist yet.
    fn create(&self, path: &str, bytes: &[u8]) -> Result<(), Failure>;
    /// Gives a file another name in the same folder in one step. The file that
    /// has the name goes if `replace`, and otherwise stays and fails this.
    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Failure>;
    fn delete(&self, path: &str) -> Result<(), Failure>;
    fn create_folder(&self, path: &str) -> Result<(), Failure>;
}

const STAGED: &str = ".hitode";

/// The name beside `path` for the upload `id`, which no other device uses.
fn staged(path: &str, id: &str) -> String {
    match path.rsplit_once('/') {
        Some((folder, name)) => format!("{folder}/.{name}.{id}{STAGED}"),
        None => format!(".{path}.{id}{STAGED}"),
    }
}

/// Whether a listed file is none of the game's.
fn litter(name: &str) -> bool {
    LITTER.contains(&name) || (name.starts_with('.') && name.ends_with(STAGED))
}

/// Words a failed download for the launcher's pages.
fn code(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::Interrupted {
        return "cancelled".into();
    }
    match error.get_ref().and_then(|error| error.downcast_ref()) {
        Some(Trouble::Offline(code)) => code.clone(),
        Some(Trouble::Changed(_)) => "network_changed".into(),
        Some(Trouble::Storage(_)) => "network_storage".into(),
        None => error.to_string(),
    }
}

fn join(folder: &str, name: &str) -> String {
    match (folder, name) {
        ("", path) | (path, "") => path.into(),
        _ => format!("{folder}/{name}"),
    }
}

/// A game folder on a server. It connects at the first read, so looking at a
/// game's storage costs no connection. The games of a removed server play from
/// what is already here.
struct Folder {
    home: Home,
    server: String,
    path: String,
    remote: OnceLock<Arc<dyn Remote>>,
}

impl Source for Folder {
    fn read(&self, path: &str, version: &Version, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        let remote = match self.remote.get() {
            Some(remote) => remote,
            None => {
                let remote = self.home.connect(&self.server).map_err(io::Error::other)?;
                self.remote.get_or_init(|| remote)
            }
        };
        remote
            .read(&join(&self.path, path), version, at, bytes)
            .map_err(|failure| match failure {
                Failure::Changed | Failure::Missing => io::ErrorKind::InvalidData.into(),
                failure => io::Error::other(failure.code()),
            })
    }
}

/// Every file and folder below `path`.
fn walk(
    remote: &dyn Remote,
    path: &str,
    mut found: impl FnMut(usize) -> bool,
) -> Result<Vec<Entry>, Failure> {
    let mut entries = Vec::new();
    let mut folders = vec![(String::new(), 0)];
    while let Some((folder, depth)) = folders.pop() {
        for child in remote.list(&join(path, &folder))? {
            if litter(&child.name) {
                continue;
            }
            if child.unsized_file {
                return Err(Failure::Unsupported);
            }
            let path = join(&folder, &child.name);
            if child.directory && depth < MAX_DEPTH {
                folders.push((path.clone(), depth + 1));
            }
            entries.push(Entry {
                path,
                directory: child.directory,
                version: child.version,
            });
        }
        if entries.len() > MAX_ENTRIES || !found(entries.len()) {
            return Err(Failure::Unsupported);
        }
    }
    Ok(entries)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Smb,
    WebDav,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    #[serde(default)]
    id: String,
    kind: Kind,
    name: String,
    address: String,
    #[serde(default)]
    username: String,
    /// WebDAV only: the player accepted an unencrypted connection.
    #[serde(default)]
    allow_http: bool,
}

impl Server {
    /// Where a password goes; it is never used for another place.
    fn identity(&self) -> (Kind, &str, &str) {
        (self.kind, &self.address, &self.username)
    }

    /// A local folder name for the whole server.
    fn folder_name(&self) -> String {
        let last = self.name.trim_end_matches('/').rsplit('/').next();
        crate::sync_cloud::percent_decode(last.unwrap_or_default())
            .trim_start_matches('.')
            .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0'], "_")
    }

    fn connect(&self, password: &str) -> Result<Arc<dyn Remote>, Failure> {
        Ok(match self.kind {
            Kind::Smb => Arc::new(smb::Smb::new(&self.address, &self.username, password)?),
            Kind::WebDav => Arc::new(webdav::WebDav::new(
                &self.address,
                &self.username,
                password,
                self.allow_http,
            )?),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default)]
    servers: Vec<Server>,
    #[serde(default = "default_limit")]
    limit: u64,
    /// Frees each game once it ends.
    #[serde(default)]
    clear_after_play: bool,
}

/// A stored password with the account it was entered for.
#[derive(Serialize, Deserialize)]
struct Secret {
    kind: Kind,
    address: String,
    username: String,
    password: Zeroizing<String>,
}

impl Secret {
    fn new(server: &Server, password: Zeroizing<String>) -> Self {
        Self {
            kind: server.kind,
            address: server.address.clone(),
            username: server.username.clone(),
            password,
        }
    }

    fn is_for(&self, server: &Server) -> bool {
        (self.kind, &*self.address, &*self.username) == server.identity()
    }
}

fn default_limit() -> u64 {
    DEFAULT_LIMIT
}

impl Default for Config {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            limit: DEFAULT_LIMIT,
            clear_after_play: false,
        }
    }
}

/// Which server folder `imports/<id>` shows.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Origin {
    /// Paired origins never have a server account or share their folder's saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paired: Option<hitode::Paired>,
    server: String,
    path: String,
    /// The folder's name below `imports/<id>`.
    folder: String,
    #[serde(default)]
    last_used: u64,
    /// Until the library has a game of this copy: whether that game shares its
    /// saves with the server's folder.
    #[serde(default)]
    unfinished: Option<bool>,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The launcher's files about network games.
#[derive(Clone)]
struct Home(PathBuf);

impl Home {
    fn of(app: &AppHandle) -> Reply<Self> {
        app.path()
            .app_data_dir()
            .map(Self)
            .map_err(|error| error.to_string())
    }
    fn dir(&self) -> PathBuf {
        self.0.join("network")
    }
    fn imports(&self) -> PathBuf {
        self.0.join("imports")
    }
    fn config(&self) -> io::Result<Config> {
        Ok(read_json(&self.dir().join("config.json"))?.unwrap_or_default())
    }
    fn save_config(&self, config: &Config) -> io::Result<()> {
        crate::credentials::write_private_json(&self.dir().join("config.json"), config)
    }
    fn secrets(&self) -> io::Result<BTreeMap<String, Secret>> {
        Ok(read_json(&self.dir().join("secrets.json"))?.unwrap_or_default())
    }
    fn save_secrets(&self, secrets: &BTreeMap<String, Secret>) -> io::Result<()> {
        let path = self.dir().join("secrets.json");
        crate::credentials::write_private_json(&path, secrets)?;
        // A backup never holds a password.
        #[cfg(target_os = "ios")]
        crate::game_storage::exclude_from_backup(&self.dir());
        Ok(())
    }
    /// The password stored for exactly this server and account.
    fn password(&self, server: &Server) -> io::Result<Option<Zeroizing<String>>> {
        let secret = self.secrets()?.remove(&server.id);
        Ok(secret
            .filter(|secret| secret.is_for(server))
            .map(|secret| secret.password))
    }
    fn origin(&self, id: &str) -> io::Result<Option<Origin>> {
        read_json(&self.dir().join(id).join("origin.json"))
    }
    fn save_origin(&self, id: &str, origin: &Origin) -> io::Result<()> {
        crate::credentials::write_private_json(&self.dir().join(id).join("origin.json"), origin)
    }
    fn connect(&self, server: &str) -> Reply<Arc<dyn Remote>> {
        let config = self.config().map_err(|e| e.to_string())?;
        let server = config
            .servers
            .iter()
            .find(|known| known.id == server)
            .ok_or("network_no_server")?;
        let password = self.password(server).map_err(|e| e.to_string())?;
        Ok(server.connect(password.as_deref().map_or("", |p| p.as_str()))?)
    }
    /// Ids of network games, the one played longest ago first.
    fn games(&self) -> io::Result<Vec<(String, Origin)>> {
        let mut games = Vec::new();
        let entries = match fs::read_dir(self.dir()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(games),
            entries => entries?,
        };
        for entry in entries {
            let id = entry?.file_name().to_string_lossy().into_owned();
            if crate::game_storage::copy_id(&id) && self.imports().join(&id).is_dir() {
                match self.origin(&id) {
                    Ok(Some(origin)) => games.push((id, origin)),
                    Ok(None) => {}
                    // One damaged game leaves the others playable.
                    Err(error) => log::warn!("network game {id}: {error}"),
                }
            }
        }
        games.sort_by_key(|(_, origin)| origin.last_used);
        Ok(games)
    }
}

#[derive(Default)]
pub struct Network {
    /// A manifest has one owner at a time.
    stores: Mutex<HashMap<String, Weak<Store>>>,
    playing: Mutex<Option<Playing>>,
    /// Held while saves go between this device and a server.
    exchanging: Mutex<()>,
    cancelled: Mutex<Option<Arc<AtomicBool>>>,
    /// Held while servers and settings are read, changed and written.
    settings: Mutex<()>,
    /// The game whose saves stayed here, until the page asks.
    unsent: Mutex<Option<String>>,
}

struct Playing {
    id: String,
    store: Weak<Store>,
    /// The server can exchange saves in its folder and answered at startup.
    online: bool,
}

/// A network game that is ready to start.
struct Ready {
    id: String,
    store: Arc<Store>,
    online: bool,
}

impl Network {
    fn open(&self, home: &Home, id: &str, origin: &Origin, limit: u64) -> Reply<Arc<Store>> {
        let mut stores = self.stores.lock().unwrap();
        if let Some(store) = stores.get(id).and_then(Weak::upgrade) {
            return Ok(store);
        }
        Self::open_new(&mut stores, home, id, origin, limit)
    }

    fn open_new(
        stores: &mut HashMap<String, Weak<Store>>,
        home: &Home,
        id: &str,
        origin: &Origin,
        limit: u64,
    ) -> Reply<Arc<Store>> {
        let source: Box<dyn Source> = match &origin.paired {
            Some(paired) => Box::new(paired.source(home)),
            None => Box::new(Folder {
                home: home.clone(),
                server: origin.server.clone(),
                path: origin.path.clone(),
                remote: OnceLock::new(),
            }),
        };
        let root = home.imports().join(id).join(&origin.folder);
        if origin.paired.is_some()
            && (origin.folder != "game"
                || fs::symlink_metadata(home.imports().join(id))
                    .is_ok_and(|meta| meta.is_symlink())
                || fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_symlink()))
        {
            return Err("network_denied".into());
        }
        let manifest = home.dir().join(id).join("manifest");
        let store =
            Arc::new(Store::open(root, manifest, limit, source).map_err(|e| e.to_string())?);
        stores.insert(id.into(), Arc::downgrade(&store));
        Ok(store)
    }

    /// The store of a game that is read while it does not run, within the shared
    /// limit.
    fn open_within(&self, home: &Home, id: &str, origin: &Origin) -> Reply<Arc<Store>> {
        if let Some(store) = self.stores.lock().unwrap().get(id).and_then(Weak::upgrade) {
            return Ok(store);
        }
        let limit = home.config().map_err(|e| e.to_string())?.limit;
        let limit = self.make_room(home, id, limit)?;
        self.open(home, id, origin, limit)
    }

    fn exchanging(&self) -> MutexGuard<'_, ()> {
        self.exchanging.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn settings(&self) -> MutexGuard<'_, ()> {
        self.settings.lock().unwrap()
    }

    /// The flag that `network_cancel` raises for the work that starts now.
    fn cancellable(&self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        *self.cancelled.lock().unwrap() = Some(flag.clone());
        flag
    }

    /// The store of the game that `exe` belongs to, up to date and ready to start.
    fn refresh(
        &self,
        home: &Home,
        exe: &Path,
        discs: &[PathBuf],
        library: &[LibraryGame],
        running: impl Fn() -> bool,
    ) -> Reply<Option<Ready>> {
        let Some((id, mut origin)) = copy_of(home, exe).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let config = home.config().map_err(|e| e.to_string())?;
        let limit = self.make_room(home, &id, config.limit)?;
        let store = self.open(home, &id, &origin, limit)?;
        store.set_limit(limit).map_err(|e| e.to_string())?;
        if origin.paired.as_ref().is_some_and(|pair| pair.updating) {
            return Err("network_changed".into());
        }
        // Once pinned and complete the local edition plays without contacting
        // the publisher, even if the device was unpaired or the drive removed.
        if origin.paired.is_some() && offline(&store) {
            origin.last_used = crate::library::now();
            home.save_origin(&id, &origin).map_err(|e| e.to_string())?;
            return Ok(Some(Ready {
                id,
                store,
                online: false,
            }));
        }
        // A folder without the game is not the game: its drive may be missing.
        // Only a program that the server never had says nothing.
        let program = exe.strip_prefix(store.root()).ok();
        let program = program.filter(|program| {
            let served = || store.taken().contains_key(&*program.to_string_lossy());
            !exe.exists() || adv_shell::network::is_remote(exe) || served()
        });
        let holds_game = |listing: &[Entry]| {
            program.is_none_or(|exe| listing.iter().any(|e| Path::new(&e.path) == exe))
        };
        let listing = match &origin.paired {
            Some(paired) => paired.source(home).listing(false, |_| running()),
            None => home
                .connect(&origin.server)
                .and_then(|remote| Ok(walk(&*remote, &origin.path, |_| running())?)),
        }
        .and_then(|listing| {
            holds_game(&listing)
                .then_some(listing)
                .ok_or_else(|| Failure::Missing.into())
        });
        let online = listing.is_ok() && origin.paired.is_none();
        if let Ok(listing) = &listing {
            if origin.paired.is_some() {
                hitode::check_tree(store.root(), listing)?;
            }
            let held = saves::held(home, &id, library, &store)?;
            store
                .update_except(listing, held)
                .map_err(|e| e.to_string())?;
        }
        let host_files = store.host_files();
        let host_reads =
            |path: &Path| host_files(path) || discs.iter().any(|disc| disc.ends_with(path));
        match listing {
            Ok(_) => {}
            _ if !running() => return Err("cancelled".into()),
            // Only SMB and WebDAV allow playing until a read misses. Complete
            // retained paired copies already returned above.
            Err(_) if origin.paired.is_none() && !store.is_empty() && store.has(host_reads) => {}
            Err(error) => return Err(error),
        }
        store.complete(host_reads, |_| running()).map_err(code)?;
        origin.last_used = crate::library::now();
        home.save_origin(&id, &origin).map_err(|e| e.to_string())?;
        Ok(Some(Ready { id, store, online }))
    }

    /// Room for `id` within the limit all games share: at least half of it, for
    /// which the games played longest ago give up their blocks first.
    fn make_room(&self, home: &Home, id: &str, limit: u64) -> Reply<u64> {
        let held = self.shrink(home, id, limit / 2)?;
        Ok(limit - held.min(limit / 2))
    }

    /// Frees blocks of all games but `except`, those played longest ago first,
    /// until they hold `target` bytes at most. Returns what they hold.
    fn shrink(&self, home: &Home, except: &str, target: u64) -> Reply<u64> {
        let mut others = Vec::new();
        for (id, origin) in home.games().map_err(|e| e.to_string())? {
            if id == except {
                continue;
            }
            let open = self.stores.lock().unwrap().get(&id).and_then(Weak::upgrade);
            let bytes = match open {
                Some(store) => Ok(store.evictable()),
                None => adv_shell::network::evictable(
                    &home.imports().join(&id).join(&origin.folder),
                    &home.dir().join(&id).join("manifest"),
                ),
            };
            match bytes {
                Ok(bytes) => others.push((bytes, id, origin)),
                Err(error) => log::warn!("network game {id}: {error}"),
            }
        }
        let mut held: u64 = others.iter().map(|(held, ..)| held).sum();
        for (bytes, id, origin) in &others {
            let excess = held.saturating_sub(target);
            if excess == 0 {
                break;
            }
            let freed = excess.min(*bytes);
            let shrunk = self
                .open(home, id, origin, u64::MAX)
                .and_then(|store| store.set_limit(bytes - freed).map_err(|e| e.to_string()));
            // One game that cannot give up its blocks leaves it to the others.
            match shrunk {
                Ok(()) => held -= freed,
                Err(error) => log::warn!("network game {id}: {error}"),
            }
        }
        Ok(held)
    }
}

/// The one owner of every game's files, which code without an app handle
/// shares too.
fn network() -> &'static Network {
    static NETWORK: LazyLock<Network> = LazyLock::new(Network::default);
    &NETWORK
}

/// Reads files of one game folder for save sets. What the server still holds is
/// fetched, so a snapshot never takes the zeros of a missing block.
pub(crate) struct Reader<'a> {
    data_dir: &'a Path,
    store: Option<Arc<Store>>,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data_dir: &'a Path) -> Self {
        Self {
            data_dir,
            store: None,
        }
    }

    pub(crate) fn read(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        if !adv_shell::network::is_remote(path) {
            return fs::read(path);
        }
        let store = match &self.store {
            Some(store) => store,
            None => {
                let home = Home(self.data_dir.into());
                let path = path.canonicalize()?;
                let Some((id, origin)) = copy_of(&home, &path)? else {
                    return Err(io::Error::other("network_missing"));
                };
                let store = network()
                    .open_within(&home, &id, &origin)
                    .map_err(io::Error::other)?;
                self.store.insert(store)
            }
        };
        store
            .contents(&path.canonicalize()?)
            .map_err(|error| io::Error::other(code(error)))
    }
}

/// The managed copy that holds `path`, when a server backs it.
fn copy_of(home: &Home, path: &Path) -> io::Result<Option<(String, Origin)>> {
    let imports = match home.imports().canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        imports => imports?,
    };
    let Ok(below) = path.strip_prefix(&imports) else {
        return Ok(None);
    };
    let Some(Component::Normal(id)) = below.components().next() else {
        return Ok(None);
    };
    let id = id.to_string_lossy().into_owned();
    Ok(home.origin(&id)?.map(|origin| (id, origin)))
}

/// Whether the managed copy that holds `folder` comes from a server.
pub(crate) fn backs(data_dir: &Path, folder: &Path) -> bool {
    let home = Home(data_dir.into());
    let found = folder
        .canonicalize()
        .and_then(|folder| copy_of(&home, &folder));
    match found {
        Ok(copy) => copy.is_some(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            log::warn!("network game: {error}");
            false
        }
    }
}

/// Before `exe` starts: takes the server's current files and downloads what the
/// session reads itself. None for a game that is not on a server.
pub(crate) fn attach(app: &AppHandle, exe: &Path, discs: &[PathBuf]) -> Reply<Option<Arc<Store>>> {
    let network = self::network();
    let cancelled = network.cancellable();
    let running = || !cancelled.load(Ordering::Acquire);
    let library = saves::library(app);
    let Some(ready) = network.refresh(&Home::of(app)?, exe, discs, &library, running)? else {
        return Ok(None);
    };
    let window = app.clone();
    let store = ready.store;
    store
        .watch(PATIENCE, move |status| {
            let _ = window.emit("network_waiting", status.map(Waiting::from));
        })
        .map_err(|e| e.to_string())?;
    *network.playing.lock().unwrap() = Some(Playing {
        id: ready.id,
        store: Arc::downgrade(&store),
        online: ready.online,
    });
    Ok(Some(store))
}

/// Ends the running game's waits for its server, so a forced stop can finish.
pub(crate) fn abandon() {
    let network = self::network();
    let playing = network.playing.lock().unwrap();
    if let Some(store) = playing.as_ref().and_then(|played| played.store.upgrade()) {
        store.close();
    }
}

/// The game that was played, once its session has ended.
pub(crate) fn ended() -> Option<String> {
    let played = network().playing.lock().unwrap().take();
    played.map(|played| played.id)
}

/// Frees a game's blocks after play when the player asked for that.
pub(crate) fn clear_after_play(app: &AppHandle, id: &str) -> Reply<()> {
    let home = Home::of(app)?;
    if !home.config().map_err(|e| e.to_string())?.clear_after_play {
        return Ok(());
    }
    let origin = game(&home, id)?;
    let store = network().open(&home, id, &origin, u64::MAX)?;
    store.set_limit(0).map_err(|e| e.to_string())
}

fn offline(store: &Store) -> bool {
    store.kept() && !store.is_empty() && store.has(|_| true)
}

/// Whether every file of the managed copy `id` is here.
pub(crate) fn complete(data_dir: &Path, id: &str) -> Reply<bool> {
    let home = Home(data_dir.into());
    let Some(origin) = home.origin(id).map_err(|e| e.to_string())? else {
        return Ok(true);
    };
    let store = network().open(&home, id, &origin, u64::MAX)?;
    Ok(!store.is_empty() && store.has(|_| true))
}

/// After the managed copy `id` was deleted.
pub(crate) fn forget(data_dir: &Path, id: &str) -> io::Result<()> {
    let _exchanging = network().exchanging();
    match fs::remove_dir_all(Home(data_dir.into()).dir().join(id)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// After the library got `game`: its folder's addition is finished.
pub(crate) fn joined(data_dir: &Path, game: &LibraryGame) -> Reply<()> {
    let text = |error: io::Error| error.to_string();
    let home = Home(data_dir.into());
    let folder = game.folder.canonicalize().map_err(text)?;
    let Some((copy, mut origin)) = copy_of(&home, &folder).map_err(text)? else {
        return Ok(());
    };
    let Some(sync) = origin.unfinished.take() else {
        return Ok(());
    };
    if sync && origin.paired.is_none() {
        saves::share(&home, &copy, &game.id)?;
    }
    home.save_origin(&copy, &origin).map_err(text)
}

/// Finishes additions that a stopped launcher left, or removes them when the
/// library has no game of theirs. Nothing else lists such a copy.
pub(crate) fn settle(data_dir: &Path, library: &[LibraryGame]) -> io::Result<()> {
    let home = Home(data_dir.into());
    let entries = match fs::read_dir(home.dir()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() || !crate::game_storage::copy_id(&id) {
            continue;
        }
        let copy = home.imports().join(&id);
        if copy.is_dir() {
            match home.origin(&id) {
                Ok(Some(origin)) if origin.unfinished.is_some() => {}
                Err(error) => {
                    log::warn!("network game {id}: {error}");
                    continue;
                }
                _ => continue,
            }
            if let Some(game) = saves::games_in(&home, &id, library).next() {
                if let Err(error) = joined(data_dir, game) {
                    log::warn!("network game {id}: {error}");
                }
                continue;
            }
            fs::remove_dir_all(copy)?;
        }
        fs::remove_dir_all(entry.path())?;
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Reply<T> + Send + 'static) -> Reply<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Servers {
    servers: Vec<Server>,
    /// Servers with a stored password; the password itself stays here.
    with_password: Vec<String>,
    limit: u64,
    clear_after_play: bool,
}

#[tauri::command]
pub async fn network_servers(app: AppHandle) -> Reply<Servers> {
    let home = Home::of(&app)?;
    blocking(move || {
        let config = home.config().map_err(|e| e.to_string())?;
        Ok(Servers {
            with_password: {
                let secrets = home.secrets().map_err(|e| e.to_string())?;
                let usable =
                    |server: &&Server| secrets.get(&server.id).is_some_and(|s| s.is_for(server));
                let known = config.servers.iter().filter(usable);
                known.map(|server| server.id.clone()).collect()
            },
            servers: config.servers,
            limit: config.limit,
            clear_after_play: config.clear_after_play,
        })
    })
    .await
}

fn save_server(
    home: &Home,
    mut server: Server,
    password: Option<Zeroizing<String>>,
) -> io::Result<Server> {
    let mut config = home.config()?;
    let mut secrets = home.secrets()?;
    server.address = server.address.trim().into();
    if server.name.trim().is_empty() {
        server.name = server.address.clone();
    }
    match config.servers.iter_mut().find(|old| old.id == server.id) {
        Some(old) => *old = server.clone(),
        None => {
            server.id = new_id()?;
            config.servers.push(server.clone());
        }
    }
    if let Some(password) = password {
        secrets.insert(server.id.clone(), Secret::new(&server, password));
    }
    // A password names its account, so neither order can send it elsewhere.
    secrets.retain(|id, secret| {
        let mut servers = config.servers.iter();
        servers.any(|server| server.id == *id && secret.is_for(server))
    });
    home.save_secrets(&secrets)?;
    home.save_config(&config)?;
    Ok(server)
}

/// Saves a server once it answers with this account.
#[tauri::command]
pub async fn network_save_server(
    app: AppHandle,
    server: Server,
    password: Option<String>,
) -> Reply<Server> {
    let home = Home::of(&app)?;
    blocking(move || {
        let password = password.map(Zeroizing::new);
        let mut server = server;
        server.address = server.address.trim().into();
        let stored = match &password {
            Some(password) => Some(password.clone()),
            None => home.password(&server).map_err(|e| e.to_string())?,
        };
        server
            .connect(stored.as_deref().map_or("", |p| p.as_str()))?
            .list("")?;
        let _settings = network().settings();
        save_server(&home, server, password).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn network_remove_server(app: AppHandle, id: String) -> Reply<()> {
    let home = Home::of(&app)?;
    blocking(move || {
        let _settings = network().settings();
        // A server added again would be another one to its games.
        let games = home.games().map_err(|e| e.to_string())?;
        if games.iter().any(|(_, origin)| origin.server == id) {
            return Err("network_in_use".into());
        }
        let remove = || -> io::Result<()> {
            let mut secrets = home.secrets()?;
            secrets.remove(&id);
            home.save_secrets(&secrets)?;
            let mut config = home.config()?;
            config.servers.retain(|server| server.id != id);
            home.save_config(&config)
        };
        remove().map_err(|e| e.to_string())
    })
    .await
}

#[derive(Serialize)]
pub struct Child {
    name: String,
    directory: bool,
    size: u64,
}

#[tauri::command]
pub async fn network_browse(app: AppHandle, server: String, path: String) -> Reply<Vec<Child>> {
    let home = Home::of(&app)?;
    blocking(move || {
        let mut children: Vec<_> = home
            .connect(&server)?
            .list(&path)?
            .into_iter()
            .filter(|child| !litter(&child.name))
            .map(|child| Child {
                name: child.name,
                directory: child.directory,
                size: child.version.size,
            })
            .collect();
        children.sort_by_cached_key(|child| (!child.directory, child.name.to_lowercase()));
        Ok(children)
    })
    .await
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// Files listed so far.
    files: usize,
    bytes: u64,
    total: u64,
}

fn new_id() -> io::Result<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Creates the managed copy that shows `path`, without its contents.
fn create(
    home: &Home,
    server: &str,
    path: &str,
    remote: Arc<dyn Remote>,
    sync_saves: bool,
    cancelled: &AtomicBool,
    report: impl Fn(Progress),
) -> Reply<PathBuf> {
    let text = |error: io::Error| error.to_string();
    let path = path.trim_matches('/');
    let mut folder = path.rsplit('/').next().unwrap_or_default().to_owned();
    if folder.is_empty() {
        // The server's address is the game's folder.
        let config = home.config().map_err(text)?;
        let known = config.servers.iter().find(|known| known.id == server);
        folder = known.ok_or("network_no_server")?.folder_name();
    }
    if folder.is_empty() || folder.starts_with('.') {
        return Err("network_missing".into());
    }
    let running = || !cancelled.load(Ordering::Acquire);
    let listing = walk(&*remote, path, |files| {
        report(Progress {
            files,
            bytes: 0,
            total: 0,
        });
        running()
    });
    if !running() {
        return Err("cancelled".into());
    }
    let origin = Origin {
        server: server.into(),
        path: path.into(),
        folder,
        paired: None,
        last_used: crate::library::now(),
        unfinished: Some(sync_saves),
    };
    let source = Folder {
        home: home.clone(),
        server: server.into(),
        path: path.into(),
        remote: OnceLock::from(remote),
    };
    stage_copy(home, origin, listing?, Box::new(source), cancelled, report).map(|(_, path)| path)
}

fn prepare_copy(
    store: &Store,
    listing: &[Entry],
    paired: bool,
    running: impl Fn() -> bool,
    report: impl Fn(Progress),
) -> Reply<()> {
    let host_files = store.host_files();
    let total = listing
        .iter()
        .filter(|entry| !entry.directory && host_files(Path::new(&entry.path)))
        .map(|entry| entry.version.size)
        .sum();
    if paired && !store.has(&host_files) {
        hitode::require_space(store.root(), total)?;
    }
    store
        .complete(host_files, |bytes| {
            report(Progress {
                files: listing.len(),
                bytes,
                total,
            });
            running()
        })
        .map_err(code)?;
    if !running() {
        return Err("cancelled".into());
    }
    Ok(())
}

/// Both sorts of network game use the same sparse store and crash recovery.
fn stage_copy(
    home: &Home,
    origin: Origin,
    listing: Vec<Entry>,
    source: Box<dyn Source>,
    cancelled: &AtomicBool,
    report: impl Fn(Progress),
) -> Reply<(String, PathBuf)> {
    let text = |error: io::Error| error.to_string();
    let running = || !cancelled.load(Ordering::Acquire);
    let folder = &origin.folder;
    let id = new_id().map_err(text)?;
    // Startup removes a dot folder that a crash leaves here.
    let staging = home.imports().join(format!(".{id}"));
    let state = home.dir().join(&id);
    let build = || -> Reply<()> {
        fs::create_dir_all(&state).map_err(text)?;
        let store = Store::open(
            staging.join(folder),
            state.join("manifest"),
            u64::MAX,
            source,
        )
        .map_err(text)?;
        store.update(&listing).map_err(text)?;
        prepare_copy(&store, &listing, origin.paired.is_some(), running, report)?;
        drop(store);
        home.save_origin(&id, &origin).map_err(text)?;
        fs::rename(&staging, home.imports().join(&id)).map_err(text)
    };
    if let Err(error) = build() {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&state);
        return Err(if running() { error } else { "cancelled".into() });
    }
    let folder = home
        .imports()
        .join(&id)
        .join(folder)
        .canonicalize()
        .map_err(text)?;
    Ok((id, folder))
}

/// Adds a server folder and returns the local one that the import page reads.
#[tauri::command]
pub async fn network_add(
    app: AppHandle,
    server: String,
    path: String,
    sync_saves: bool,
    progress: Channel<Progress>,
) -> Reply<PathBuf> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    let cancelled = network().cancellable();
    blocking(move || {
        let _files = files;
        let remote = home.connect(&server)?;
        create(
            &home,
            &server,
            &path,
            remote,
            sync_saves,
            &cancelled,
            |step| {
                let _ = progress.send(step);
            },
        )
    })
    .await
}

#[tauri::command]
pub fn network_cancel() {
    if let Some(cancelled) = network().cancelled.lock().unwrap().take() {
        cancelled.store(true, Ordering::Release);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkGame {
    /// The managed copy's id.
    id: String,
    server: Option<String>,
    path: String,
    cached: u64,
    total: u64,
    /// The player asked for the whole game, so nothing of it is freed.
    kept: bool,
    /// The whole game is here to stay and plays without the server.
    offline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    game_id: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    paired: Option<hitode::Paired>,
    /// Of each game that runs from this copy.
    saves: Vec<saves::View>,
}

#[tauri::command]
pub async fn network_games(app: AppHandle) -> Reply<Vec<NetworkGame>> {
    let home = Home::of(&app)?;
    let library = saves::library(&app);
    blocking(move || {
        let config = home.config().map_err(|e| e.to_string())?;
        let network = self::network();
        let games = home.games().map_err(|e| e.to_string())?;
        let described = games.into_iter().filter_map(|(id, origin)| {
            let store = match network.open(&home, &id, &origin, u64::MAX) {
                Ok(store) => store,
                Err(error) => {
                    log::warn!("network game {id}: {error}");
                    return None;
                }
            };
            let status = store.status();
            Some(NetworkGame {
                game_id: origin.paired.as_ref().and_then(|_| {
                    saves::games_in(&home, &id, &library)
                        .next()
                        .map(|game| game.id.clone())
                }),
                saves: if origin.paired.is_some() {
                    Vec::new()
                } else {
                    saves::games_in(&home, &id, &library)
                        .map(|game| saves::View::of(&home, &id, game))
                        .collect()
                },
                server: if origin.paired.is_some() {
                    Some("Hitode".into())
                } else {
                    config
                        .servers
                        .iter()
                        .find(|server| server.id == origin.server)
                        .map(|server| server.name.clone())
                },
                paired: origin.paired,
                path: origin.path,
                cached: status.cached,
                total: status.total,
                kept: store.kept(),
                offline: offline(&store),
                id,
            })
        });
        Ok(described.collect())
    })
    .await
}

fn game(home: &Home, id: &str) -> Reply<Origin> {
    if !crate::game_storage::copy_id(id) {
        return Err("network_missing".into());
    }
    home.origin(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "network_missing".into())
}

/// Frees what the server can send again. Local changes stay.
#[tauri::command]
pub async fn network_free(app: AppHandle, id: String) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    blocking(move || {
        let _files = files;
        let origin = game(&home, &id)?;
        let store = network().open(&home, &id, &origin, u64::MAX)?;
        store.free().map_err(|e| e.to_string())
    })
    .await
}

/// Downloads a whole game, which the limit leaves alone until it is freed.
/// Stopping pauses the download.
#[tauri::command]
pub async fn network_download(
    app: AppHandle,
    id: String,
    progress: Channel<Progress>,
) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    let cancelled = network().cancellable();
    blocking(move || {
        let _files = files;
        let origin = game(&home, &id)?;
        let store = network().open(&home, &id, &origin, u64::MAX)?;
        if let Some(paired) = &origin.paired {
            if offline(&store) {
                return Ok(());
            }
            return paired.download(&home, &id, &store, &saves::library(&app), |p| {
                let _ = progress.send(p);
                !cancelled.load(Ordering::Acquire)
            });
        }
        let total = store.status().total;
        store
            .download(|bytes| {
                let _ = progress.send(Progress {
                    files: 0,
                    bytes,
                    total,
                });
                !cancelled.load(Ordering::Acquire)
            })
            .map_err(code)
    })
    .await
}

#[tauri::command]
pub async fn network_set_limit(app: AppHandle, limit: u64, clear_after_play: bool) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    blocking(move || {
        let _files = files;
        let _settings = network().settings();
        let limit = limit.max(MIN_LIMIT);
        let mut config = home.config().map_err(|e| e.to_string())?;
        config.limit = limit;
        config.clear_after_play = clear_after_play;
        home.save_config(&config).map_err(|e| e.to_string())?;
        network().shrink(&home, "", limit).map(drop)
    })
    .await
}

/// Why the running game waits for its server.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    /// `offline`, `changed` or `storage`, once a request failed.
    trouble: Option<&'static str>,
    detail: Option<String>,
}

impl From<adv_shell::network::Status> for Waiting {
    fn from(status: adv_shell::network::Status) -> Self {
        let (trouble, detail) = match status.trouble {
            None => (None, None),
            Some(Trouble::Offline(detail)) => (Some("offline"), Some(detail)),
            Some(Trouble::Changed(path)) => (Some("changed"), Some(path)),
            Some(Trouble::Storage(detail)) => (Some("storage"), Some(detail)),
        };
        Self { trouble, detail }
    }
}

#[cfg(all(test, desktop))]
mod tests;
