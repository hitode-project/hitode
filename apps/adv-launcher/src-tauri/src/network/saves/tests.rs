use super::*;
use crate::network::{Config, Folder, Kind, Server, create};
use crate::save_sets::NoopRegistryIo;
use crate::saves::TrackSource;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{OnceLock, Weak};

/// A PC's folder in memory, whose failures the test controls.
#[derive(Default)]
struct Pc {
    files: Mutex<BTreeMap<String, (Version, Vec<u8>)>>,
    folders: Mutex<BTreeSet<String>>,
    clock: AtomicU64,
    offline: AtomicBool,
    read_only: AtomicBool,
    /// A program holds this file open.
    held: Mutex<Option<String>>,
    /// The PC saves this file once all uploads are staged.
    races: Mutex<Option<String>>,
    /// The PC saves this file right after an upload took its place.
    late: Mutex<Option<String>>,
    requests: AtomicU64,
}

impl Pc {
    fn put(&self, path: &str, bytes: &[u8]) -> Version {
        let version = Version {
            size: bytes.len() as u64,
            modified: self.clock.fetch_add(1, Ordering::SeqCst) + 1000,
            tag: String::new(),
        };
        let file = (version.clone(), bytes.to_vec());
        self.files.lock().unwrap().insert(path.into(), file);
        version
    }
    fn get(&self, path: &str) -> Option<Vec<u8>> {
        let files = self.files.lock().unwrap();
        files.get(path).map(|(_, bytes)| bytes.clone())
    }
    fn staged(&self) -> usize {
        let files = self.files.lock().unwrap();
        files.keys().filter(|path| path.contains(".hitode")).count()
    }
    fn answer(&self) -> Result<(), Failure> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        match self.offline.load(Ordering::SeqCst) {
            true => Err(Failure::Unreachable("offline".into())),
            false => Ok(()),
        }
    }
    fn write(&self) -> Result<(), Failure> {
        self.answer()?;
        match self.read_only.load(Ordering::SeqCst) {
            true => Err(Failure::Denied("read-only".into())),
            false => Ok(()),
        }
    }
}

impl Remote for Pc {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure> {
        self.answer()?;
        let mut children = BTreeMap::new();
        let below = match path {
            "" => String::new(),
            _ => format!("{path}/"),
        };
        let folders = self.folders.lock().unwrap();
        let folders = folders.iter().map(|path| (path, None));
        let files = self.files.lock().unwrap();
        for (path, version) in files.iter().map(|(p, (v, _))| (p, Some(v))).chain(folders) {
            let Some(rest) = path.strip_prefix(&below) else {
                continue;
            };
            let (name, version) = match rest.split_once('/') {
                Some((name, _)) => (name, None),
                None => (rest, version),
            };
            children.entry(name.to_owned()).or_insert(Listed {
                name: name.into(),
                directory: version.is_none(),
                version: version.cloned().unwrap_or_default(),
                unsized_file: false,
            });
        }
        Ok(children.into_values().collect())
    }
    fn read(&self, path: &str, version: &Version, at: u64, out: &mut [u8]) -> Result<(), Failure> {
        self.answer()?;
        let files = self.files.lock().unwrap();
        let (current, bytes) = files.get(path).ok_or(Failure::Missing)?;
        if current != version {
            return Err(Failure::Changed);
        }
        out.copy_from_slice(&bytes[at as usize..at as usize + out.len()]);
        Ok(())
    }
    fn version(&self, path: &str) -> Result<Option<Version>, Failure> {
        self.answer()?;
        let mut races = self.races.lock().unwrap();
        if self.staged() > 0 && races.as_deref() == Some(path) {
            races.take();
            self.put(path, b"saved meanwhile");
        }
        let files = self.files.lock().unwrap();
        Ok(files.get(path).map(|(version, _)| version.clone()))
    }
    fn create(&self, path: &str, bytes: &[u8]) -> Result<(), Failure> {
        self.write()?;
        if self.get(path).is_some() {
            return Err(Failure::Changed);
        }
        self.put(path, bytes);
        Ok(())
    }
    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Failure> {
        self.write()?;
        if self.held.lock().unwrap().as_deref() == Some(to) {
            return Err(Failure::InUse);
        }
        {
            let mut files = self.files.lock().unwrap();
            if !replace && files.contains_key(to) {
                return Err(Failure::Changed);
            }
            let file = files.remove(from).ok_or(Failure::Missing)?;
            files.insert(to.into(), file);
        }
        let mut late = self.late.lock().unwrap();
        if late.as_deref() == Some(to) {
            late.take();
            self.put(to, b"saved right after");
        }
        Ok(())
    }
    fn delete(&self, path: &str) -> Result<(), Failure> {
        self.write()?;
        let removed = self.files.lock().unwrap().remove(path);
        removed.map(drop).ok_or(Failure::Missing)
    }
    fn create_folder(&self, path: &str) -> Result<(), Failure> {
        self.write()?;
        assert!(self.folders.lock().unwrap().insert(path.into()));
        Ok(())
    }
}

/// A phone with one game of the PC.
struct Phone {
    home: Home,
    copy: String,
    folder: PathBuf,
    pc: Arc<Pc>,
    game: LibraryGame,
}

impl Phone {
    /// The PC has played already: two slots and the flags of both.
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("hitode-saves-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("imports")).unwrap();
        let home = Home(root.canonicalize().unwrap());
        let server = Server {
            id: "pc".into(),
            kind: Kind::Smb,
            name: "Study".into(),
            address: "study".into(),
            username: String::new(),
            allow_http: false,
        };
        home.save_config(&Config {
            servers: vec![server],
            ..Config::default()
        })
        .unwrap();
        let pc = Arc::new(Pc::default());
        pc.put("vn/a/game.exe", b"MZ");
        pc.put("vn/a/data.xp3", &[7; 5000]);
        pc.put("vn/a/SaveData/1.sav", b"pc slot 1");
        pc.put("vn/a/SaveData/2.sav", b"pc slot 2");
        pc.put("vn/a/SaveData/global.dat", b"pc flags");
        let go = AtomicBool::new(false);
        let folder = create(&home, "pc", "vn/a", pc.clone(), true, &go, |_| {}).unwrap();
        let copy = folder.parent().unwrap().file_name().unwrap();
        let phone = Self {
            copy: copy.to_str().unwrap().into(),
            game: LibraryGame {
                id: "g".into(),
                folder: folder.clone(),
                exe: "game.exe".into(),
                ..LibraryGame::default()
            },
            home,
            folder,
            pc,
        };
        phone.track(Anchor::GameDir, "savedata");
        super::super::joined(&phone.home.0, &phone.game).unwrap();
        phone
    }

    fn track(&self, anchor: Anchor, path: &str) {
        let location = TrackedLocation {
            anchor,
            path: path.into(),
            kind: LocationKind::Directory,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: Vec::new(),
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        };
        save_sets::update_set_profile(&self.home.0, "g", None, None, None, |profile| {
            profile.locations.push(location);
            true
        })
        .unwrap();
    }

    /// The one owner of the game's files, which snapshots read through too.
    fn store(&self) -> Arc<Store> {
        let mut stores = network().stores.lock().unwrap();
        if let Some(store) = stores.get(&self.copy).and_then(Weak::upgrade) {
            return store;
        }
        let origin = self.home.origin(&self.copy).unwrap().unwrap();
        let store = Store::open(
            self.folder.clone(),
            self.home.dir().join(&self.copy).join("manifest"),
            u64::MAX,
            Box::new(Folder {
                home: self.home.clone(),
                server: origin.server,
                path: origin.path,
                remote: OnceLock::from(self.pc.clone() as Arc<dyn Remote>),
            }),
        );
        let store = Arc::new(store.unwrap());
        stores.insert(self.copy.clone(), Arc::downgrade(&store));
        store
    }

    fn run(&self, store: &Store, when: When) -> Reply<()> {
        self.run_with(store, when, &|| Ok(self.pc.clone()))
    }

    fn run_with(
        &self,
        store: &Store,
        when: When,
        connect: &dyn Fn() -> Reply<Arc<dyn Remote>>,
    ) -> Reply<()> {
        let origin = self.home.origin(&self.copy).unwrap().unwrap();
        let drive_c = self.home.0.join("drive_c");
        Exchange {
            home: &self.home,
            copy: &self.copy,
            origin: &origin,
            store,
            connect,
            game: &self.game,
            roots: &save_sets::build_roots(&self.home.0, &drive_c, &self.game),
            registry: &NoopRegistryIo,
        }
        .run(when, None)
    }

    fn state(&self) -> State {
        state(&self.home, &self.copy, "g").unwrap()
    }

    /// Chooses a side of the conflict that waits.
    fn choose(&self, here: bool) -> Reply<()> {
        let id = self.state().conflict.unwrap().id;
        self.run(&self.store(), When::Chosen { here, id })
    }

    /// Starts the game, which writes `saves`, and ends it.
    fn play(&self, saves: &[(&str, &[u8])]) -> Reply<()> {
        let store = self.store();
        if !self.pc.offline.load(Ordering::SeqCst) {
            let listing = super::super::walk(&*self.pc, "vn/a", |_| true).unwrap();
            let library = std::slice::from_ref(&self.game);
            let held = held(&self.home, &self.copy, library, &store).unwrap();
            store.update_except(&listing, held).unwrap();
            self.run(&store, When::Starting)?;
        }
        for (path, bytes) in saves {
            let path = self.folder.join("SaveData").join(path);
            if let Some(file) = store.of_path(&path) {
                store.cut(&file).unwrap();
            }
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        self.run(&store, When::Ended)
    }

    fn here(&self, path: &str) -> Option<Vec<u8>> {
        let path = self.folder.join("SaveData").join(path);
        path.exists().then(|| self.store().contents(&path).unwrap())
    }

    fn there(&self, path: &str) -> Option<Vec<u8>> {
        self.pc.get(&format!("vn/a/SaveData/{path}"))
    }

    fn save_there(&self, path: &str, bytes: &[u8]) {
        self.pc.put(&format!("vn/a/SaveData/{path}"), bytes);
    }

    fn trouble(&self) -> Option<String> {
        self.state().trouble
    }

    /// The contents of `path` in each backup, the oldest first.
    fn backups(&self, path: &str) -> Vec<Vec<u8>> {
        let set = save_sets::active_set_id(&self.home.0, "g").unwrap();
        let mut revisions = save_sets::list_set_revisions(&self.home.0, &set);
        revisions.retain(|revision| revision.kind == RevisionKind::PreSync);
        revisions.sort_by_key(|revision| revision.created_at);
        let files = revisions.iter().flat_map(|r| &r.groups);
        let files = files.flat_map(|group| &group.files);
        files
            .filter(|file| file.rel.eq_ignore_ascii_case(path))
            .map(|file| CasStore::new(&self.home.0).get_blob(&file.sha256).unwrap())
            .collect()
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home.0);
    }
}

// spec: HOST-NET-10
#[test]
fn saves_go_to_the_pc_after_play_and_come_back_before_it() {
    let phone = Phone::new("both-ways");
    let others = ["game.exe", "data.xp3", "SaveData/2.sav"].map(|p| format!("vn/a/{p}"));
    let untouched = || {
        others
            .clone()
            .map(|path| phone.pc.files.lock().unwrap()[&path].clone())
    };
    let before = untouched();
    phone
        .play(&[("1.sav", b"phone 1"), ("global.dat", b"phone flags")])
        .unwrap();
    assert_eq!(phone.there("1.sav").unwrap(), b"phone 1");
    assert_eq!(phone.there("global.dat").unwrap(), b"phone flags");
    assert_eq!(untouched(), before);
    // The PC's own progress stays restorable, as a whole.
    for (path, bytes) in [
        ("1.sav", "pc slot 1"),
        ("2.sav", "pc slot 2"),
        ("global.dat", "pc flags"),
    ] {
        assert_eq!(phone.backups(path), [bytes.as_bytes()], "{path}");
    }

    phone.save_there("1.sav", b"pc again");
    phone.save_there("3.sav", b"pc slot 3");
    let mut kept = phone.play(&[]).map(|()| phone.here("1.sav").unwrap());
    assert_eq!(kept, Ok(b"pc again".to_vec()));
    assert_eq!(phone.here("3.sav").unwrap(), b"pc slot 3");
    assert_eq!(phone.here("global.dat").unwrap(), b"phone flags");
    assert_eq!(phone.backups("1.sav")[1], b"phone 1");
    // Nothing changed since, and an ended game that saved nothing asks nobody.
    let store = phone.store();
    let requests = phone.pc.requests.load(Ordering::SeqCst);
    phone.run(&store, When::Ended).unwrap();
    assert_eq!(phone.pc.requests.load(Ordering::SeqCst), requests);
    drop(store);
    // Its slots go on from there.
    kept = phone
        .play(&[("1.sav", b"phone 2")])
        .map(|()| phone.there("1.sav").unwrap());
    assert_eq!(kept, Ok(b"phone 2".to_vec()));
    assert_eq!(phone.trouble(), None);
}

// spec: HOST-NET-10
#[test]
fn saves_changed_on_both_sides_wait_for_the_players_choice() {
    for keep_here in [true, false] {
        let phone = Phone::new(if keep_here {
            "choose-here"
        } else {
            "choose-there"
        });
        phone
            .play(&[("1.sav", b"both"), ("global.dat", b"both")])
            .unwrap();
        phone.pc.offline.store(true, Ordering::SeqCst);
        let offline = phone.play(&[("1.sav", b"phone"), ("9.sav", b"phone 9")]);
        assert_eq!(offline, Err("network_unreachable".into()));
        phone.pc.offline.store(false, Ordering::SeqCst);
        phone.save_there("global.dat", b"pc");

        assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
        assert_eq!(phone.trouble().as_deref(), Some(CONFLICT));
        let sides = phone.state().conflict.unwrap();
        assert!(sides.here > 1_700_000_000_000 && sides.there >= 1_000_000);
        // Until then both sides stay as they are.
        assert_eq!(phone.there("1.sav").unwrap(), b"both");
        assert_eq!(phone.here("global.dat").unwrap(), b"both");
        assert_eq!(phone.there("9.sav"), None);

        phone.choose(keep_here).unwrap();
        // The start that follows sends them.
        let unsent = keep_here.then(|| PENDING.to_owned());
        assert_eq!(phone.trouble(), unsent);
        phone.play(&[]).unwrap();
        let sides = |path| (phone.here(path), phone.there(path));
        let same = |bytes: &[u8]| (Some(bytes.to_vec()), Some(bytes.to_vec()));
        if keep_here {
            assert_eq!(sides("1.sav"), same(b"phone"));
            assert_eq!(sides("global.dat"), same(b"both"));
            assert_eq!(sides("9.sav"), same(b"phone 9"));
            assert!(phone.backups("global.dat").contains(&b"pc".to_vec()));
        } else {
            assert_eq!(sides("1.sav"), same(b"both"));
            assert_eq!(sides("global.dat"), same(b"pc"));
            assert_eq!(sides("9.sav"), (None, None));
            assert!(phone.backups("9.sav").contains(&b"phone 9".to_vec()));
            assert!(phone.backups("1.sav").contains(&b"phone".to_vec()));
        }
        assert_eq!(phone.trouble(), None);
    }
}

// spec: HOST-NET-11
#[test]
fn a_save_that_could_not_be_sent_leaves_the_pc_whole_and_goes_later() {
    let phone = Phone::new("later");
    let saves: [(&str, &[u8]); 2] = [("1.sav", b"phone 1"), ("2.sav", b"phone 2")];
    phone.pc.read_only.store(true, Ordering::SeqCst);
    assert_eq!(phone.play(&saves), Err("network_saves_read_only".into()));
    assert_eq!(phone.trouble().as_deref(), Some("network_saves_read_only"));
    phone.pc.read_only.store(false, Ordering::SeqCst);

    *phone.pc.held.lock().unwrap() = Some("vn/a/SaveData/2.sav".into());
    let store = phone.store();
    let sent = phone.run(&store, When::Ended);
    assert_eq!(sent, Err("network_file_in_use".into()));
    // The one that had arrived went back, so the PC finds no half of a save.
    assert_eq!(phone.there("1.sav").unwrap(), b"pc slot 1");
    assert_eq!(phone.there("2.sav").unwrap(), b"pc slot 2");
    assert_eq!(phone.pc.staged(), 0);
    *phone.pc.held.lock().unwrap() = None;

    // The PC saves at the last moment: its file is not lost.
    *phone.pc.races.lock().unwrap() = Some("vn/a/SaveData/2.sav".into());
    let sent = phone.run(&store, When::Ended);
    assert_eq!(sent, Err("network_changed".into()));
    assert_eq!(phone.there("2.sav").unwrap(), b"saved meanwhile");
    assert_eq!(phone.pc.staged(), 0);
    assert_eq!(phone.run(&store, When::Ended), Err(CONFLICT.into()));
    phone.choose(true).unwrap();
    phone.run(&store, When::Ended).unwrap();
    assert_eq!(phone.there("1.sav").unwrap(), b"phone 1");
    assert_eq!(phone.there("2.sav").unwrap(), b"phone 2");
    assert_eq!(phone.trouble(), None);
}

// spec: HOST-NET-11
#[test]
fn only_saves_are_sent_and_deletions_stay_where_they_are() {
    let phone = Phone::new("only-saves");
    let big = vec![1; MAX_SIZE as usize + 1];
    phone
        .play(&[
            ("extra/new.sav", b"new"),
            ("patch.dll", b"MZ"),
            ("big.sav", &big),
        ])
        .unwrap();
    // Below the PC's own spelling of the folder, which had no `extra`.
    assert_eq!(phone.there("extra/new.sav").unwrap(), b"new");
    assert_eq!(
        (phone.there("patch.dll"), phone.there("big.sav")),
        (None, None)
    );
    let names = phone.pc.list("vn/a").unwrap();
    assert_eq!(names.len(), 3, "{names:?}");

    fs::remove_file(phone.folder.join("SaveData/2.sav")).unwrap();
    fs::remove_file(phone.folder.join("SaveData/extra/new.sav")).unwrap();
    phone.play(&[]).unwrap();
    assert!(phone.there("2.sav").is_some() && phone.there("extra/new.sav").is_some());
    assert_eq!(phone.here("extra/new.sav"), None);
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    phone.pc.files.lock().unwrap().remove("vn/a/SaveData/1.sav");
    phone.play(&[]).unwrap();
    assert_eq!(phone.here("1.sav").unwrap(), b"phone 1");
    assert_eq!(phone.there("1.sav"), None);
    // A slot that the PC saves again is new progress.
    phone.save_there("extra/new.sav", b"newer");
    phone.play(&[]).unwrap();
    assert_eq!(phone.here("extra/new.sav").unwrap(), b"newer");
}

// spec: HOST-NET-10
#[test]
fn another_time_alone_is_no_change() {
    let phone = Phone::new("time");
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    phone.save_there("1.sav", b"phone 1");
    phone.play(&[("1.sav", b"phone 2")]).unwrap();
    assert_eq!(phone.there("1.sav").unwrap(), b"phone 2");
}

// spec: HOST-NET-11
#[test]
fn a_missing_drive_or_another_save_set_receives_nothing() {
    let phone = Phone::new("other");
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    let files = std::mem::take(&mut *phone.pc.files.lock().unwrap());
    let store = phone.store();
    fs::write(phone.folder.join("SaveData/1.sav"), b"phone 2").unwrap();
    assert_eq!(
        phone.run(&store, When::Ended),
        Err("network_missing".into())
    );
    assert!(phone.pc.files.lock().unwrap().is_empty());
    *phone.pc.files.lock().unwrap() = files;

    // The server holds the first set's saves.
    let mut index = save_sets::ensure_game_sets(&phone.home.0, "g", None).unwrap();
    let first = index.active_set_id.clone();
    let mut other = save_sets::load_set_meta(&phone.home.0, &first).unwrap();
    other.set_id = "set_other".into();
    save_sets::save_set_meta(&phone.home.0, &other).unwrap();
    index.set_ids.push(other.set_id.clone());
    index.active_set_id = other.set_id;
    save_sets::save_game_sets(&phone.home.0, "g", &index).unwrap();
    assert_eq!(phone.run(&store, When::Ended), Err(OTHER_SET.into()));
    index.temporary_revert_to = Some(first.clone());
    save_sets::save_game_sets(&phone.home.0, "g", &index).unwrap();
    assert_eq!(phone.run(&store, When::Ended), Ok(()));
    assert_eq!(phone.there("1.sav").unwrap(), b"phone 1");
    index.temporary_revert_to = None;
    index.active_set_id = first;
    save_sets::save_game_sets(&phone.home.0, "g", &index).unwrap();
    phone.run(&store, When::Ended).unwrap();
    assert_eq!(phone.there("1.sav").unwrap(), b"phone 2");
}

// spec: HOST-NET-11
#[test]
fn the_storage_page_knows_which_saves_stay_here() {
    let phone = Phone::new("view");
    let view = || View::of(&phone.home, &phone.copy, &phone.game);
    phone.track(Anchor::UserProfile, "Documents/Game");
    assert!(view().sync && !view().elsewhere);
    save_sets::update_set_profile(&phone.home.0, "g", None, None, None, |profile| {
        profile.locations[0].enabled = false;
        true
    })
    .unwrap();
    assert!(view().elsewhere);
    // Nothing to send, so an unreachable server is no trouble.
    phone.pc.offline.store(true, Ordering::SeqCst);
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    assert_eq!(view().trouble, None);
}

// spec: HOST-NET-10
#[test]
fn a_session_that_the_system_ends_leaves_its_saves_marked() {
    let phone = Phone::new("cut-off");
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    assert_eq!(phone.trouble(), None);
    assert_eq!(expect(&phone.home, &phone.copy, "g"), Ok(true));
    fs::write(phone.folder.join("SaveData/1.sav"), b"cut off").unwrap();
    // The next start of the launcher looks for this mark.
    assert_eq!(phone.trouble().as_deref(), Some(PENDING));
    phone.run(&phone.store(), When::Ended).unwrap();
    assert_eq!(phone.trouble(), None);
    assert_eq!(phone.there("1.sav").as_deref(), Some(&b"cut off"[..]));

    set_sync(&phone.home, &phone.copy, "g", false).unwrap();
    assert_eq!(expect(&phone.home, &phone.copy, "g"), Ok(false));
}

// spec: HOST-NET-10
#[test]
fn turning_syncing_on_sends_what_was_saved_while_it_was_off() {
    let phone = Phone::new("turned-on");
    phone.play(&[("1.sav", b"phone 1")]).unwrap();
    fs::write(phone.folder.join("SaveData/2.sav"), b"while off").unwrap();
    assert_eq!(phone.trouble(), None);

    // The mark stays if the launcher ends before the saves have arrived.
    set_sync(&phone.home, &phone.copy, "g", false).unwrap();
    assert!(!View::of(&phone.home, &phone.copy, &phone.game).sync);
    set_sync(&phone.home, &phone.copy, "g", true).unwrap();
    assert_eq!(phone.trouble().as_deref(), Some(PENDING));
    phone.run(&phone.store(), When::Ended).unwrap();
    assert_eq!(phone.trouble(), None);
    assert_eq!(phone.there("2.sav").as_deref(), Some(&b"while off"[..]));
}

// spec: HOST-NET-11
#[test]
fn a_choice_is_about_the_saves_that_the_player_saw() {
    let phone = Phone::new("seen");
    phone.play(&[("1.sav", b"both")]).unwrap();
    fs::write(phone.folder.join("SaveData/1.sav"), b"phone").unwrap();
    phone.save_there("1.sav", b"pc");
    assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
    // The PC goes on playing while the question is open.
    phone.save_there("1.sav", b"pc later");
    assert_eq!(phone.choose(true), Err(CONFLICT.into()));
    assert_eq!(phone.there("1.sav").unwrap(), b"pc later");
    phone.choose(true).unwrap();
    phone.save_there("1.sav", b"pc much later");
    assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
    phone.choose(false).unwrap();
    assert_eq!(phone.here("1.sav").unwrap(), b"pc much later");
    assert!(phone.backups("1.sav").contains(&b"phone".to_vec()));
}

// spec: HOST-NET-10
#[test]
fn the_flags_of_the_pc_never_join_the_slots_of_this_device() {
    let phone = Phone::new("together");
    phone.play(&[("1.sav", b"same")]).unwrap();
    phone.pc.offline.store(true, Ordering::SeqCst);
    phone.play(&[("1.sav", b"phone")]).unwrap_err();
    phone.pc.offline.store(false, Ordering::SeqCst);
    phone.save_there("global.dat", b"pc flags 2");
    assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
    assert_eq!(phone.here("global.dat").unwrap(), b"pc flags");
    assert_eq!(phone.there("1.sav").unwrap(), b"same");
}

// spec: HOST-NET-10
#[test]
fn a_change_that_size_and_time_miss_is_not_overwritten() {
    let phone = Phone::new("same-version");
    phone.play(&[("1.sav", b"base")]).unwrap();
    let mut files = phone.pc.files.lock().unwrap();
    files.get_mut("vn/a/SaveData/1.sav").unwrap().1 = b"pc!!".to_vec();
    drop(files);
    assert_eq!(phone.play(&[("1.sav", b"cell")]), Err(CONFLICT.into()));
    assert_eq!(phone.there("1.sav").unwrap(), b"pc!!");
}

// spec: HOST-NET-11
#[test]
fn a_program_that_was_patched_here_does_not_vouch_for_the_drive() {
    let phone = Phone::new("patched");
    phone.play(&[("1.sav", b"base")]).unwrap();
    let exe = phone.folder.join("game.exe");
    fs::remove_file(&exe).unwrap();
    fs::write(exe, b"patched").unwrap();
    phone.pc.files.lock().unwrap().remove("vn/a/game.exe");
    fs::write(phone.folder.join("SaveData/1.sav"), b"phone").unwrap();
    let sent = phone.run(&phone.store(), When::Ended);
    assert_eq!(sent, Err("network_missing".into()));
    assert_eq!(phone.there("1.sav").unwrap(), b"base");
}

// spec: HOST-NET-11
#[test]
fn names_that_windows_does_not_tell_apart_stop_the_exchange() {
    let phone = Phone::new("alias");
    phone.play(&[("1.sav", b"base")]).unwrap();
    phone.save_there("1.SAV", b"UPPER");
    let sent = phone.play(&[("1.sav", b"lower")]);
    assert_eq!(sent, Err("network_ambiguous".into()));
    assert_eq!(phone.there("1.SAV").unwrap(), b"UPPER");
    assert_eq!(phone.there("1.sav").unwrap(), b"base");
}

// spec: HOST-NET-10
#[test]
fn what_is_sent_is_what_was_read_when_play_ended() {
    let phone = Phone::new("moment");
    phone.play(&[("1.sav", b"base")]).unwrap();
    let slot = phone.folder.join("SaveData/1.sav");
    fs::write(&slot, b"ended").unwrap();
    let connect = || -> Reply<Arc<dyn Remote>> {
        fs::write(&slot, b"the next session").unwrap();
        Ok(phone.pc.clone())
    };
    let sent = phone.run_with(&phone.store(), When::Ended, &connect);
    assert_eq!(sent, Ok(()));
    assert_eq!(phone.there("1.sav").unwrap(), b"ended");
    phone.play(&[]).unwrap();
    assert_eq!(phone.there("1.sav").unwrap(), b"the next session");
}

// spec: HOST-NET-11
#[test]
fn a_file_deleted_here_stays_away_until_the_pc_changes_it() {
    let phone = Phone::new("deletion");
    phone
        .play(&[("1.sav", b"base"), ("global.dat", b"flags")])
        .unwrap();
    fs::remove_file(phone.folder.join("SaveData/1.sav")).unwrap();
    // The same contents with another time are no change.
    phone.save_there("1.sav", b"base");
    phone.save_there("global.dat", b"pc");
    phone.play(&[]).unwrap();
    assert_eq!(phone.here("1.sav"), None);
    assert_eq!(phone.here("global.dat").unwrap(), b"pc");
    phone.save_there("1.sav", b"pc 1");
    phone.play(&[]).unwrap();
    assert_eq!(phone.here("1.sav").unwrap(), b"pc 1");
}

// spec: HOST-NET-11
#[test]
fn a_save_of_the_pc_right_after_an_upload_survives() {
    let phone = Phone::new("right-after");
    *phone.pc.late.lock().unwrap() = Some("vn/a/SaveData/global.dat".into());
    let sent = phone.play(&[("1.sav", b"phone 1"), ("global.dat", b"phone flags")]);
    assert_eq!(sent, Err("network_changed".into()));
    assert_eq!(phone.there("global.dat").unwrap(), b"saved right after");
    assert_eq!(phone.there("1.sav").unwrap(), b"pc slot 1");
    assert_eq!(phone.pc.staged(), 0);
    assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
}

// spec: HOST-NET-11
#[test]
fn uploads_that_a_lost_connection_left_are_deleted_later() {
    let phone = Phone::new("left");
    phone.play(&[]).unwrap();
    // One of this device, which knows it, and one that another device is sending.
    let (own, other) = ["1", "2"].map(|id| staged("SaveData/1.sav", id)).into();
    for path in [&own, &other] {
        phone.pc.put(&format!("vn/a/{path}"), b"part");
    }
    let mut state = phone.state();
    state.staged = vec![own.clone()];
    save_state(&phone.home, &phone.copy, "g", &state).unwrap();
    phone.play(&[]).unwrap();
    assert_eq!(phone.pc.get(&format!("vn/a/{own}")), None);
    assert!(phone.pc.get(&format!("vn/a/{other}")).is_some());
    assert!(phone.state().staged.is_empty());
    assert_eq!(phone.here(".1.sav.2.hitode"), None);
}

// spec: HOST-NET-11
#[test]
fn a_file_too_large_to_exchange_is_not_replaced() {
    let phone = Phone::new("large");
    phone.play(&[("1.sav", b"base")]).unwrap();
    let large = vec![1; MAX_SIZE as usize + 1];
    fs::write(phone.folder.join("SaveData/1.sav"), &large).unwrap();
    phone.save_there("1.sav", b"pc");
    phone.play(&[]).unwrap();
    assert!(phone.here("1.sav").unwrap() == large);
    assert_eq!(phone.there("1.sav").unwrap(), b"pc");
}

// spec: HOST-NET-10
#[test]
fn a_game_without_the_switch_never_writes_to_the_server() {
    let phone = Phone::new("switch");
    set_sync(&phone.home, &phone.copy, "g", false).unwrap();
    let library = std::slice::from_ref(&phone.game);
    let store = phone.store();
    let held = held(&phone.home, &phone.copy, library, &store).unwrap();
    let listing = super::super::walk(&*phone.pc, "vn/a", |_| true).unwrap();
    assert!(!listing.iter().any(held));
    // A state that cannot be read is no consent either.
    fs::write(state_path(&phone.home, &phone.copy, "g"), b"{").unwrap();
    assert!(!View::of(&phone.home, &phone.copy, &phone.game).sync);
    assert!(state(&phone.home, &phone.copy, "g").is_err());
}

// spec: HOST-NET-11
#[test]
fn an_interrupted_choice_finishes_with_its_removals() {
    let phone = Phone::new("interrupted");
    phone.play(&[("1.sav", b"base")]).unwrap();
    fs::write(phone.folder.join("SaveData/9.sav"), b"only here").unwrap();
    phone.save_there("1.sav", b"pc");
    assert_eq!(phone.play(&[]), Err(CONFLICT.into()));
    // Storage that takes no writes stops it halfway.
    let folder = phone.folder.join("SaveData");
    let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    phone.choose(false).unwrap_err();
    mode(0o755);
    assert!(save_sets::load_pending_tx(&phone.home.0, "g").is_some());
    assert_eq!(phone.run(&phone.store(), When::Ended), Err(PENDING.into()));
    let drive_c = phone.home.0.join("drive_c");
    let roots = save_sets::build_roots(&phone.home.0, &drive_c, &phone.game);
    let retry = save_sets::RecoveryAction::Retry;
    save_sets::recover_pending_tx_core("g", retry, &roots, &NoopRegistryIo).unwrap();
    phone.play(&[]).unwrap();
    assert_eq!((phone.here("9.sav"), phone.there("9.sav")), (None, None));
    assert_eq!(phone.here("1.sav").unwrap(), b"pc");
}
