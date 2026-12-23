use super::*;
use std::sync::atomic::AtomicUsize;

/// A server in memory whose failures the test controls.
#[derive(Default)]
struct Server {
    files: Mutex<HashMap<String, (Version, Vec<u8>)>>,
    offline: AtomicBool,
    reads: AtomicUsize,
    /// Holds reads until the test lets them through.
    held: Mutex<bool>,
    freed: Condvar,
}

impl Source for Arc<Server> {
    fn read(&self, path: &str, version: &Version, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        drop(self.freed.wait_while(lock(&self.held), |held| *held));
        if self.offline.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let files = lock(&self.files);
        let (current, data) = files.get(path).ok_or(io::ErrorKind::NotFound)?;
        if current != version {
            return Err(io::ErrorKind::InvalidData.into());
        }
        bytes.copy_from_slice(&data[at as usize..at as usize + bytes.len()]);
        Ok(())
    }
}

struct Fixture {
    dir: PathBuf,
    server: Arc<Server>,
}

fn pattern(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3] ^ seed | 1)
        .collect()
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("network-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            dir: dir.canonicalize().unwrap(),
            server: Arc::default(),
        }
    }
    fn put(&self, path: &str, modified: u64, data: Vec<u8>) {
        let version = Version {
            size: data.len() as u64,
            modified,
            tag: String::new(),
        };
        lock(&self.server.files).insert(path.into(), (version, data));
    }
    fn listing(&self) -> Vec<Entry> {
        lock(&self.server.files)
            .iter()
            .map(|(path, (version, _))| Entry {
                path: path.clone(),
                directory: false,
                version: version.clone(),
            })
            .collect()
    }
    fn open(&self, limit: u64) -> Store {
        Store::open(
            self.dir.join("game"),
            self.dir.join("manifest"),
            limit,
            Box::new(self.server.clone()),
        )
        .unwrap()
    }
    fn path(&self, path: &str) -> PathBuf {
        self.dir.join("game").join(path)
    }
    /// What the guest sees at `path`.
    fn read(&self, store: &Store, path: &str, at: u64, length: usize) -> Vec<u8> {
        let host = File::open(self.path(path)).unwrap();
        let file = store.of_fd(host.as_raw_fd()).expect("a network file");
        let _gate = store.wait(&file, at, length as u64).unwrap();
        let mut bytes = vec![0; length];
        host.read_exact_at(&mut bytes, at).unwrap();
        bytes
    }
    fn space(&self, path: &str) -> u64 {
        std::fs::metadata(self.path(path)).unwrap().blocks() * 512
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const MB: usize = 1024 * 1024;

/// Ends a store as a killed process does: nothing more reaches the disk.
fn kill(store: Store) {
    store.close();
    *lock(&store.shared.saving) = true;
    // SAFETY: a live descriptor.
    unsafe { libc::flock(store.shared.owned.as_raw_fd(), libc::LOCK_UN) };
    std::mem::forget(store);
}

// spec: HOST-NET-1
#[test]
fn reads_fetch_only_what_they_touch_and_survive_reopening() {
    let f = Fixture::new("touch");
    let data = pattern(3, 8 * MB + 777);
    f.put("data/bgm.pak", 5, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    assert_eq!(
        std::fs::metadata(f.path("data/bgm.pak")).unwrap().len(),
        data.len() as u64
    );
    assert_eq!(f.space("data/bgm.pak"), 0);
    let at = 3 * MB + 5;
    assert_eq!(
        f.read(&store, "data/bgm.pak", at as u64, 70_000),
        data[at..at + 70_000]
    );
    assert!(f.space("data/bgm.pak") <= 3 * BLOCK);
    let tail = data.len() - 100;
    assert_eq!(
        f.read(&store, "data/bgm.pak", tail as u64, 100),
        data[tail..]
    );
    drop(store);

    f.server.offline.store(true, Ordering::SeqCst);
    let store = f.open(u64::MAX);
    assert_eq!(
        f.read(&store, "data/bgm.pak", at as u64, 70_000),
        data[at..at + 70_000]
    );
}

// spec: HOST-NET-2
#[test]
fn the_limit_bounds_the_space_and_evicted_blocks_come_back() {
    let f = Fixture::new("limit");
    let data = pattern(9, 24 * MB + 4097);
    f.put("a.pak", 1, data.clone());
    let store = f.open(4 * MB as u64);
    store.update(&f.listing()).unwrap();
    for round in 0..2 {
        for at in (0..data.len()).step_by(300_000) {
            let length = 200_000.min(data.len() - at);
            assert_eq!(
                f.read(&store, "a.pak", at as u64, length),
                data[at..at + length],
                "round {round} at {at}"
            );
        }
    }
    drop(store);
    // One run per worker may be in flight above the limit.
    let slack = RUN * BLOCK * WORKERS as u64;
    assert!(
        f.space("a.pak") <= 4 * MB as u64 + slack,
        "{}",
        f.space("a.pak")
    );
    let store = f.open(4 * MB as u64);
    store.free().unwrap();
    assert_eq!(f.space("a.pak"), 0);
    assert_eq!(f.read(&store, "a.pak", 0, data.len().min(MB)), data[..MB]);
}

// spec: HOST-NET-2
#[test]
fn concurrent_reads_and_evictions_never_see_a_hole() {
    let f = Fixture::new("race");
    let data = pattern(1, 6 * MB);
    f.put("a.pak", 1, data.clone());
    let store = f.open(MB as u64);
    store.update(&f.listing()).unwrap();
    std::thread::scope(|scope| {
        for seed in 1..=4u64 {
            let (f, store, data) = (&f, &store, &data);
            scope.spawn(move || {
                let mut random = seed;
                for _ in 0..400 {
                    random = random.wrapping_mul(6_364_136_223_846_793_005) + 1;
                    let at = (random >> 33) as usize % (data.len() - 90_000);
                    assert_eq!(
                        f.read(store, "a.pak", at as u64, 90_000),
                        data[at..at + 90_000]
                    );
                }
            });
        }
    });
}

// spec: HOST-NET-3
#[test]
fn a_released_file_is_never_evicted_overwritten_or_refreshed() {
    let f = Fixture::new("release");
    let data = pattern(7, 300_000);
    f.put("save.dat", 1, data.clone());
    f.put("big.pak", 1, pattern(2, 4 * MB));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    let file = store.of_path(&f.path("save.dat")).unwrap();
    assert!(!store.release(&file, true).unwrap());
    drop(store.wait(&file, 0, file.size()).unwrap());
    assert!(store.release(&file, true).unwrap());
    assert!(store.of_path(&f.path("save.dat")).is_none());
    std::fs::write(f.path("save.dat"), b"my save").unwrap();

    store.free().unwrap();
    f.put("save.dat", 2, pattern(8, 300_000));
    store.update(&f.listing()).unwrap();
    assert_eq!(std::fs::read(f.path("save.dat")).unwrap(), b"my save");
    drop(store);
    let store = f.open(0);
    store.update(&f.listing()).unwrap();
    store.free().unwrap();
    assert_eq!(std::fs::read(f.path("save.dat")).unwrap(), b"my save");
}

// spec: HOST-NET-3
#[test]
fn a_fetch_in_flight_cannot_write_into_a_file_the_guest_cut() {
    let f = Fixture::new("cut");
    f.put("save.dat", 1, pattern(7, 500_000));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    let file = store.of_path(&f.path("save.dat")).unwrap();
    *lock(&f.server.held) = true;
    assert!(matches!(
        store.access(&file, 0, 500_000),
        Access::Pending(_)
    ));
    while f.server.reads.load(Ordering::SeqCst) == 0 {
        std::thread::yield_now();
    }
    std::fs::write(f.path("save.dat"), b"").unwrap();
    assert!(store.release(&file, false).unwrap());
    std::fs::write(f.path("save.dat"), b"new").unwrap();
    *lock(&f.server.held) = false;
    f.server.freed.notify_all();
    drop(store);
    assert_eq!(std::fs::read(f.path("save.dat")).unwrap(), b"new");
}

// spec: HOST-NET-3
#[test]
fn local_deletes_replacements_and_renames_outlive_a_refresh() {
    let f = Fixture::new("local");
    let data = pattern(5, 200_000);
    for name in ["gone.dat", "swapped.dat", "sub/moved.dat"] {
        f.put(name, 1, data.clone());
    }
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    store.deleting(&f.path("gone.dat")).unwrap();
    std::fs::remove_file(f.path("gone.dat")).unwrap();
    store.deleting(&f.path("swapped.dat")).unwrap();
    std::fs::write(f.path("other"), b"patched").unwrap();
    std::fs::rename(f.path("other"), f.path("swapped.dat")).unwrap();
    std::fs::rename(f.path("sub"), f.path("new")).unwrap();
    store.renamed(&f.path("sub"), &f.path("new")).unwrap();
    drop(store);

    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    assert!(!f.path("gone.dat").exists());
    assert_eq!(std::fs::read(f.path("swapped.dat")).unwrap(), b"patched");
    assert!(!f.path("sub/moved.dat").exists());
    assert_eq!(
        f.read(&store, "new/moved.dat", 1000, 5000),
        data[1000..6000]
    );
}

// spec: HOST-NET-4
#[test]
fn an_unreachable_server_delays_a_read_and_a_changed_one_never_mixes() {
    let f = Fixture::new("offline");
    let data = pattern(4, 400_000);
    f.put("a.pak", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.server.offline.store(true, Ordering::SeqCst);
    let file = store.of_path(&f.path("a.pak")).unwrap();
    assert!(matches!(store.access(&file, 0, 10), Access::Pending(_)));
    while store.status().trouble.is_none() {
        std::thread::yield_now();
    }
    assert!(matches!(store.status().trouble, Some(Trouble::Offline(_))));
    f.server.offline.store(false, Ordering::SeqCst);
    assert_eq!(f.read(&store, "a.pak", 0, 10), data[..10]);
    assert_eq!(store.status().trouble, None);

    let newer = pattern(6, 500_000);
    f.put("a.pak", 2, newer.clone());
    assert!(matches!(
        store.access(&file, 300_000, 10),
        Access::Pending(_)
    ));
    while !matches!(store.status().trouble, Some(Trouble::Changed(_))) {
        std::thread::yield_now();
    }
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| store.wait(&file, 300_000, 10).map(drop));
        store.close();
        assert!(waiting.join().unwrap().is_err());
    });
    drop(store);
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    assert_eq!(f.read(&store, "a.pak", 0, newer.len()), newer);
}

// spec: HOST-NET-2
#[test]
fn an_interrupted_update_finishes_when_the_store_opens() {
    let f = Fixture::new("update");
    let data = pattern(4, 400_000);
    f.put("a.pak", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    // As if the app was killed before the files existed.
    store.shared.updating.store(true, Ordering::Release);
    store.shared.write_manifest().unwrap();
    kill(store);
    std::fs::remove_file(f.path("a.pak")).unwrap();
    let store = f.open(u64::MAX);
    assert_eq!(f.read(&store, "a.pak", 9, 400), data[9..409]);
}

#[test]
fn unusable_names_are_refused() {
    for path in ["", "/a", "a//b", "../a", "a/../b", "a/.", "a\\b", "a\0b"] {
        assert!(relative(path).is_err(), "{path:?}");
    }
    assert!(relative("データ/音声.xp3").is_ok());
}

// spec: HOST-NET-4
#[test]
fn a_long_wait_is_reported_once_and_its_end_too() {
    let fixture = Fixture::new("watch");
    fixture.put("a.dat", 1, pattern(1, 3 * BLOCK as usize));
    let store = fixture.open(u64::MAX);
    store.update(&fixture.listing()).unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    store
        .watch(Duration::from_millis(100), move |status| {
            tell.send(status.map(|status| status.trouble)).unwrap();
        })
        .unwrap();
    let file = store.of_path(&store.root().join("a.dat")).unwrap();
    let mut byte = [0];
    store.read(&file, 0, &mut byte).unwrap();
    let long = Duration::from_secs(20);
    std::thread::scope(|scope| {
        fixture.server.offline.store(true, Ordering::SeqCst);
        store.free().unwrap();
        scope.spawn(|| store.read(&file, 0, &mut byte).unwrap());
        let mut reason = told.recv_timeout(long).unwrap();
        if reason == Some(None) {
            reason = told.recv_timeout(long).unwrap();
        }
        assert!(matches!(reason, Some(Some(Trouble::Offline(_)))));
        fixture.server.offline.store(false, Ordering::SeqCst);
        while told.recv_timeout(long).unwrap().is_some() {}
    });
    // The watcher drops its end once the store closes.
    drop(store);
    assert_eq!(
        told.recv_timeout(long),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
}

// spec: HOST-NET-4
#[test]
fn a_download_that_the_player_watches_can_be_cancelled_or_fails() {
    let fixture = Fixture::new("patience");
    fixture.put("a.dat", 1, pattern(1, BLOCK as usize));
    let store = fixture.open(u64::MAX);
    store.update(&fixture.listing()).unwrap();
    fixture.server.offline.store(true, Ordering::SeqCst);
    let cancelled = store.complete(|_| true, |_| false).unwrap_err();
    assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
    let failed = store.complete(|_| true, |_| true).unwrap_err();
    let trouble = failed.get_ref().and_then(|error| error.downcast_ref());
    assert!(matches!(trouble, Some(Trouble::Offline(_))));
}

// spec: HOST-NET-2
#[test]
fn a_failed_update_is_finished_later_without_losing_a_file() {
    let f = Fixture::new("failed-update");
    f.put("a.pak", 1, pattern(1, 100_000));
    f.put("b.pak", 1, pattern(2, 100_000));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.put("a.pak", 2, pattern(3, 100_000));
    f.put("b.pak", 2, pattern(4, 100_000));
    f.put("c.pak", 2, pattern(5, 100_000));
    let mut blocked = f.listing();
    blocked.sort_by(|a, b| a.path.cmp(&b.path));
    // A name no file system takes stands for any file that cannot be created.
    blocked.insert(
        1,
        Entry {
            path: "x".repeat(300),
            directory: false,
            version: Version::default(),
        },
    );
    store.update(&blocked).unwrap_err();
    let intact = |store: &Store| {
        store.update(&f.listing()).unwrap();
        for (name, seed) in [("a.pak", 3), ("b.pak", 4), ("c.pak", 5)] {
            assert_eq!(
                f.read(store, name, 9, 5000),
                pattern(seed, 100_000)[9..5009]
            );
        }
    };
    // In the same store, and after opening it again.
    intact(&store);
    drop(store);
    intact(&f.open(u64::MAX));
}

// spec: HOST-NET-4
#[test]
fn a_listing_without_files_is_refused() {
    let f = Fixture::new("empty");
    let data = pattern(5, MB);
    f.put("a.pak", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    store.complete(|_| true, |_| true).unwrap();
    let folder = Entry {
        path: "data".into(),
        directory: true,
        version: Version::default(),
    };
    for listing in [&[][..], &[folder]] {
        let refused = store.update(listing).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    }
    assert_eq!(std::fs::read(f.path("a.pak")).unwrap(), data);
}

// spec: HOST-NET-4
#[test]
fn one_changed_file_does_not_hold_up_the_others() {
    let f = Fixture::new("changed");
    f.put("bgm.pak", 1, pattern(1, 16 * MB));
    f.put("other.pak", 1, pattern(2, MB));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.put("bgm.pak", 2, pattern(3, 16 * MB));
    let bgm = store.of_path(&f.path("bgm.pak")).unwrap();
    let all = || store.access(&bgm, 0, 16 * MB as u64);
    assert!(matches!(all(), Access::Pending(_)));
    while store.status().trouble.is_none() {
        assert!(matches!(all(), Access::Pending(_)));
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    assert_eq!(f.read(&store, "other.pak", 0, 10), pattern(2, MB)[..10]);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(all(), Access::Pending(_)));
    assert_eq!(
        store.status().trouble,
        Some(Trouble::Changed("bgm.pak".into()))
    );
}

// spec: HOST-NET-4
#[test]
fn an_idle_game_leaves_an_unreachable_server_alone() {
    let f = Fixture::new("idle");
    f.put("a.pak", 1, pattern(5, 8 * MB));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.server.offline.store(true, Ordering::SeqCst);
    let file = store.of_path(&f.path("a.pak")).unwrap();
    // Read-ahead alone, as a sequential reader leaves it behind.
    store.shared.request(&file, 0..0, 4 * RUN);
    while !lock(&store.shared.queue).queued.is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let asked = f.server.reads.load(Ordering::SeqCst);
    assert!(asked <= 8, "{asked}");
    std::thread::sleep(2 * RETRY_MIN);
    assert_eq!(f.server.reads.load(Ordering::SeqCst), asked);
}

// spec: HOST-NET-2
#[test]
fn closing_does_not_wait_for_a_request_and_its_late_bytes_change_nothing() {
    let f = Fixture::new("handover");
    let data = pattern(5, MB);
    f.put("a.pak", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.read(&store, "a.pak", 0, 1000);
    let reads = f.server.reads.load(Ordering::SeqCst);
    *lock(&f.server.held) = true;
    let file = store.of_path(&f.path("a.pak")).unwrap();
    assert!(matches!(
        store.access(&file, 900_000, 10),
        Access::Pending(_)
    ));
    while f.server.reads.load(Ordering::SeqCst) == reads {
        std::thread::yield_now();
    }
    // Neither the drop nor the next owner may need the held request.
    drop(store);
    let store = f.open(u64::MAX);
    let space = f.space("a.pak");
    *lock(&f.server.held) = false;
    f.server.freed.notify_all();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(f.space("a.pak"), space);
    assert_eq!(f.read(&store, "a.pak", 0, 1000), data[..1000]);
    assert_eq!(f.read(&store, "a.pak", 900_000, 10), data[900_000..900_010]);
}

// spec: HOST-NET-2
#[test]
fn a_second_owner_waits_until_the_first_has_saved() {
    let f = Fixture::new("owner");
    f.put("a.pak", 1, pattern(5, MB));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    std::thread::scope(|scope| {
        let (tell, told) = std::sync::mpsc::channel();
        let f = &f;
        scope.spawn(move || {
            let second = f.open(u64::MAX);
            tell.send(second.status().cached).unwrap();
        });
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        f.read(&store, "a.pak", 0, 1000);
        drop(store);
        assert!(told.recv_timeout(Duration::from_secs(20)).unwrap() >= BLOCK);
    });
}

// spec: HOST-NET-1
#[test]
fn files_keep_the_servers_time_and_few_stay_open() {
    let f = Fixture::new("times");
    for i in 0..3 * OPEN_FILES {
        f.put(&format!("f{i}.dat"), 1_000_000_000, pattern(i as u8, 10));
    }
    f.put("big.pak", 1_000_000_000, pattern(1, MB));
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    store.complete(|_| true, |_| true).unwrap();
    let held = |store: &Store| {
        let files = store.shared.files.read().unwrap();
        files
            .by_id
            .values()
            .filter(|file| lock(&file.file).is_some())
            .count()
    };
    assert!(held(&store) <= OPEN_FILES);
    let time = || std::fs::metadata(f.path("big.pak")).unwrap().mtime();
    assert_eq!(time(), 1_000_000_000);
    store.free().unwrap();
    assert_eq!((f.space("big.pak"), time()), (0, 1_000_000_000));
    for i in 0..3 * OPEN_FILES {
        let name = format!("f{i}.dat");
        assert_eq!(f.read(&store, &name, 0, 10), pattern(i as u8, 10));
    }
}

// spec: HOST-NET-3
#[test]
fn a_file_edited_outside_a_session_becomes_local() {
    let f = Fixture::new("edited");
    let data = pattern(5, 100_000);
    f.put("save.dat", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    f.read(&store, "save.dat", 0, data.len());
    drop(store);
    let mut mine = data;
    mine[..4].copy_from_slice(b"MINE");
    std::fs::write(f.path("save.dat"), &mine).unwrap();
    let store = f.open(u64::MAX);
    f.put("save.dat", 2, pattern(6, 100_000));
    store.update(&f.listing()).unwrap();
    store.free().unwrap();
    assert!(!is_remote(&f.path("save.dat")));
    assert_eq!(std::fs::read(f.path("save.dat")).unwrap(), mine);
}

// spec: HOST-NET-3
#[test]
fn renames_are_followed_below_a_linked_folder() {
    let f = Fixture::new("linked");
    let data = pattern(5, 100_000);
    f.put("data/save.dat", 1, data.clone());
    let real = f.dir.join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, f.dir.join("link")).unwrap();
    let store = Store::open(
        f.dir.join("link/game"),
        f.dir.join("manifest"),
        u64::MAX,
        Box::new(f.server.clone()),
    )
    .unwrap();
    store.update(&f.listing()).unwrap();
    let game = real.join("game");
    std::fs::rename(game.join("data"), game.join("old")).unwrap();
    store
        .renamed(&game.join("data"), &game.join("old"))
        .unwrap();
    assert_eq!(store.contents(&game.join("old/save.dat")).unwrap(), data);
}

// spec: HOST-NET-2
#[test]
fn a_damaged_manifest_and_lost_blocks_are_fetched_again() {
    let f = Fixture::new("damaged");
    let data = pattern(5, MB);
    f.put("a.pak", 1, data.clone());
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    std::fs::write(f.path("save.dat"), b"mine").unwrap();
    store.complete(|_| true, |_| true).unwrap();
    drop(store);
    // A power failure kept the manifest but not the data.
    let host = OpenOptions::new()
        .write(true)
        .open(f.path("a.pak"))
        .unwrap();
    punch(&host, 0, MB as u64).unwrap();
    host.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let store = f.open(u64::MAX);
    assert_eq!(f.read(&store, "a.pak", 0, MB), data);
    drop(store);
    std::fs::write(f.dir.join("manifest"), b"HTNETF02\0\x01").unwrap();
    let store = f.open(u64::MAX);
    assert!(store.is_empty());
    store.update(&f.listing()).unwrap();
    assert_eq!(f.read(&store, "a.pak", 0, MB), data);
    assert_eq!(std::fs::read(f.path("save.dat")).unwrap(), b"mine");
}

// spec: HOST-NET-2
#[test]
fn a_new_version_of_a_downloaded_game_stays_downloaded() {
    let f = Fixture::new("pinned");
    f.put("a.pak", 1, pattern(5, MB));
    let store = f.open(0);
    store.update(&f.listing()).unwrap();
    store.complete(|_| true, |_| true).unwrap();
    f.put("a.pak", 2, pattern(6, MB));
    store.update(&f.listing()).unwrap();
    assert!(!store.has(|_| true));
    f.read(&store, "a.pak", 0, MB);
    assert_eq!(store.evictable(), 0);
    assert!(store.has(|_| true));
}
