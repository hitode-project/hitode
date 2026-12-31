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
        let _hold = store.wait(&file, at, length as u64).unwrap();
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

// spec: WINE-SYS-12, HOST-NET-1
#[test]
fn equivalent_names_read_the_original_server_path() {
    let f = Fixture::new("unicode");
    let names = [("ハ\u{309a}.png", "パ.PNG"), ("ガ.png", "カ\u{3099}.PNG")];
    for (stored, _) in names {
        f.put(stored, 1, stored.as_bytes().to_vec());
    }
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    for (stored, requested) in names {
        let found = crate::path::entry(store.root(), requested).unwrap();
        assert_eq!(found, stored);
        assert_eq!(
            f.read(&store, found.to_str().unwrap(), 0, stored.len()),
            stored.as_bytes()
        );
    }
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
    store.release(&file).unwrap_err();
    drop(store.wait(&file, 0, file.size()).unwrap());
    store.release(&file).unwrap();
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
    store.cut(&file).unwrap();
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

// spec: HOST-NET-10
#[test]
fn a_local_file_remembers_the_version_it_was_made_from() {
    let f = Fixture::new("taken");
    for path in ["cut", "replaced", "streamed", "deleted"] {
        f.put(path, 5, pattern(1, 100));
    }
    std::fs::create_dir_all(f.dir.join("game")).unwrap();
    f.put("own", 5, pattern(1, 100));
    std::fs::write(f.path("own"), b"mine").unwrap();
    let store = f.open(u64::MAX);
    store.update(&f.listing()).unwrap();
    store.cut(&store.of_path(&f.path("cut")).unwrap()).unwrap();
    std::fs::write(f.path("new"), b"local").unwrap();
    std::fs::rename(f.path("new"), f.path("replaced")).unwrap();
    std::fs::remove_file(f.path("deleted")).unwrap();
    let version = |modified| {
        Some(Version {
            size: 100,
            modified,
            tag: String::new(),
        })
    };
    let expected = |streamed| {
        Taken::from([
            ("cut".into(), version(5)),
            ("deleted".into(), version(5)),
            ("own".into(), None),
            ("replaced".into(), version(5)),
            ("streamed".into(), version(streamed)),
        ])
    };
    assert_eq!(store.taken(), expected(5));
    for path in ["cut", "replaced", "streamed", "deleted", "own"] {
        f.put(path, 9, pattern(2, 100));
    }
    store.update(&f.listing()).unwrap();
    assert_eq!(store.taken(), expected(9));
    drop(store);
    assert_eq!(f.open(u64::MAX).taken(), expected(9));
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
    punch(&host, 5 * BLOCK, 4096).unwrap();
    host.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let store = f.open(u64::MAX);
    assert_eq!(f.read(&store, "a.pak", 0, MB), data);
    drop(store);
    std::fs::write(f.dir.join("manifest"), b"HTNETF03\0\x01").unwrap();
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

impl Fixture {
    /// A store that took the listing.
    fn updated(&self, limit: u64) -> Store {
        let store = self.open(limit);
        store.update(&self.listing()).unwrap();
        store
    }
}

fn settled(done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

// spec: HOST-NET-9
#[test]
fn a_file_without_an_entry_is_never_read_as_zeros() {
    let f = Fixture::new("orphan");
    let data = pattern(3, 1000);
    f.put("old/a.dat", 1, data.clone());
    drop(f.updated(u64::MAX));
    std::fs::rename(f.path("old"), f.path("moved")).unwrap();
    std::fs::write(f.dir.join("manifest"), b"damaged").unwrap();
    let store = f.open(u64::MAX);
    store.contents(&f.path("moved/a.dat")).unwrap_err();
    store.update(&f.listing()).unwrap();
    assert!(!f.path("moved/a.dat").exists());
    assert_eq!(store.contents(&f.path("old/a.dat")).unwrap(), data);
}

// spec: HOST-NET-2
#[test]
fn a_small_file_that_lost_its_block_is_fetched_again() {
    let f = Fixture::new("small");
    let data = pattern(3, 1024);
    f.put("a.dat", 1, data.clone());
    let store = f.updated(u64::MAX);
    store.complete(|_| true, |_| true).unwrap();
    drop(store);
    let host = OpenOptions::new()
        .write(true)
        .open(f.path("a.dat"))
        .unwrap();
    punch(&host, 0, 1024).unwrap();
    host.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let store = f.open(u64::MAX);
    assert!(!store.has(|_| true));
    assert_eq!(store.contents(&f.path("a.dat")).unwrap(), data);
}

// spec: HOST-NET-3
#[test]
fn files_that_become_local_during_a_refresh_stay() {
    let f = Fixture::new("refresh");
    for name in [
        "new.dat",
        "edited.dat",
        "deleted.dat",
        "lost.dat",
        "same.dat",
    ] {
        f.put(name, 1_700_000_000, pattern(1, 128));
    }
    let store = f.updated(u64::MAX);
    store.complete(|_| true, |_| true).unwrap();
    // The listing is under way; the player's changes come before its end.
    for name in ["new.dat", "lost.dat"] {
        std::fs::write(f.path("mine"), b"mine").unwrap();
        std::fs::rename(f.path("mine"), f.path(name)).unwrap();
    }
    // In place, with the same size and within the same second.
    std::fs::write(f.path("edited.dat"), pattern(7, 128)).unwrap();
    File::open(f.path("edited.dat"))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 700_000_000))
        .unwrap();
    std::fs::remove_file(f.path("deleted.dat")).unwrap();
    for name in ["new.dat", "edited.dat", "deleted.dat"] {
        f.put(name, 1_700_000_001, pattern(9, 128));
    }
    lock(&f.server.files).remove("lost.dat");
    store.update(&f.listing()).unwrap();
    store.free().unwrap();
    drop(store);
    for _ in 0..2 {
        assert_eq!(std::fs::read(f.path("new.dat")).unwrap(), b"mine");
        assert_eq!(std::fs::read(f.path("lost.dat")).unwrap(), b"mine");
        assert_eq!(
            std::fs::read(f.path("edited.dat")).unwrap(),
            pattern(7, 128)
        );
        assert!(!f.path("deleted.dat").exists());
        assert!(is_remote(&f.path("same.dat")));
        drop(f.updated(u64::MAX));
    }
}

// spec: HOST-NET-3
#[test]
fn names_that_the_file_system_does_not_tell_apart_share_no_file() {
    let f = Fixture::new("names");
    f.put("data.xp3", 1, pattern(7, 1024));
    f.put("DATA.xp3", 1, pattern(8, 1024));
    let mut listing = f.listing();
    listing.sort_by(|a, b| b.path.cmp(&a.path));
    let store = f.open(u64::MAX);
    std::fs::write(f.path(".hitode-1"), b"mine").unwrap();
    for _ in 0..2 {
        store.update(&listing).unwrap();
        assert_eq!(
            store.contents(&f.path("data.xp3")).unwrap(),
            pattern(7, 1024)
        );
    }
    assert_eq!(std::fs::read(f.path(".hitode-1")).unwrap(), b"mine");
}

// spec: HOST-NET-2
#[test]
fn a_download_stays_until_the_player_frees_it() {
    let f = Fixture::new("download");
    f.put("a.pak", 1, pattern(5, 10 * MB));
    let store = f.updated(0);
    let paused = store.download(|done| done < 4 * MB as u64).unwrap_err();
    assert_eq!(paused.kind(), io::ErrorKind::Interrupted);
    drop(store);
    let store = f.open(0);
    assert!(store.kept() && store.status().cached >= 4 * MB as u64);
    store.download(|_| true).unwrap();
    // The new version of a file belongs to the download too.
    f.put("a.pak", 2, pattern(6, 10 * MB));
    store.update(&f.listing()).unwrap();
    f.read(&store, "a.pak", 0, 2 * MB);
    assert!(store.kept() && !store.has(|_| true));
    assert!(f.space("a.pak") >= 2 * MB as u64);
    store.free().unwrap();
    assert!(!store.kept());
    assert_eq!(f.space("a.pak"), 0);
}

// spec: HOST-NET-2
#[test]
fn a_read_larger_than_the_limit_leaves_nothing_above_it() {
    let f = Fixture::new("large");
    let data = pattern(4, 16 * MB);
    f.put("a.pak", 1, data.clone());
    let store = f.updated(MB as u64);
    assert_eq!(f.read(&store, "a.pak", 0, 16 * MB), data);
    settled(|| f.space("a.pak") <= MB as u64);
}

// spec: HOST-NET-2
#[test]
fn space_counts_as_the_device_allocates_it() {
    let f = Fixture::new("allocated");
    for i in 0..100 {
        f.put(&format!("{i}"), 1, vec![1]);
    }
    let store = f.updated(16 * 4096);
    for i in 0..100 {
        f.read(&store, &format!("{i}"), 0, 1);
    }
    settled(|| (0..100).map(|i| f.space(&format!("{i}"))).sum::<u64>() <= 16 * 4096);
}

// spec: HOST-NET-2
#[test]
fn the_block_used_longest_ago_goes_first() {
    let f = Fixture::new("lru");
    f.put("a.pak", 1, pattern(1, 3 * MB));
    let store = f.updated(u64::MAX);
    let file = store.of_path(&f.path("a.pak")).unwrap();
    for block in [0, 20, 0] {
        drop(store.wait(&file, block * BLOCK, 1).unwrap());
    }
    settled(|| lock(&store.shared.queue).queued.is_empty());
    store.set_limit(BLOCK).unwrap();
    assert!(file.has(0) && !file.has(20));
    drop(store);
    // Known without opening the store, and also when its manifest is damaged.
    let held = || evictable(&f.dir.join("game"), &f.dir.join("manifest")).unwrap();
    assert_eq!(held(), BLOCK);
    std::fs::write(f.dir.join("manifest"), b"?").unwrap();
    assert_eq!(held(), BLOCK);
}

// spec: HOST-NET-1
#[test]
fn a_held_read_needs_the_server_no_more() {
    let f = Fixture::new("held");
    f.put("a.pak", 1, pattern(2, 100));
    let store = f.updated(u64::MAX);
    let file = store.of_path(&f.path("a.pak")).unwrap();
    let hold = store.wait(&file, 0, 100).unwrap();
    f.server.offline.store(true, Ordering::SeqCst);
    store.set_limit(0).unwrap();
    let mut bytes = [0; 100];
    store.read(&file, 0, &mut bytes).unwrap();
    assert_eq!(bytes[..], pattern(2, 100));
    drop(hold);
    settled(|| f.space("a.pak") == 0);
}

// spec: HOST-NET-2
#[test]
fn space_that_could_not_be_freed_still_counts() {
    let f = Fixture::new("failed-free");
    let data = pattern(1, MB);
    f.put("a.pak", 1, data.clone());
    let store = f.updated(u64::MAX);
    f.read(&store, "a.pak", 0, MB);
    store.shared.save().unwrap();
    // Nothing can be written where the next manifest goes.
    std::fs::create_dir(f.dir.join("manifest.tmp")).unwrap();
    store.free().unwrap_err();
    assert_eq!(store.evictable(), MB as u64);
    std::fs::remove_dir(f.dir.join("manifest.tmp")).unwrap();
    assert_eq!(f.read(&store, "a.pak", 0, MB), data);
    store.free().unwrap();
    assert_eq!((store.evictable(), f.space("a.pak")), (0, 0));
}

// spec: HOST-NET-1
#[test]
fn deleted_files_hold_a_bounded_number_of_descriptors() {
    let f = Fixture::new("unlinked");
    let count = OPEN_DELETED + 20;
    for i in 0..count {
        f.put(&format!("{i}"), 1, vec![1; 3]);
    }
    let store = f.updated(u64::MAX);
    // One that the guest still reads after it is gone.
    let host = File::open(f.path("0")).unwrap();
    let file = store.of_fd(host.as_raw_fd()).unwrap();
    for i in 0..count {
        store.deleting(&f.path(&format!("{i}"))).unwrap();
        std::fs::remove_file(f.path(&format!("{i}"))).unwrap();
        if i == OPEN_FILES + 10 {
            let mut bytes = [0; 3];
            store.read(&file, 0, &mut bytes).unwrap();
            assert_eq!(bytes, [1; 3]);
        }
    }
    let files = store.shared.files.read().unwrap();
    let held = files.by_id.values().filter(|f| lock(&f.file).is_some());
    assert_eq!(held.count(), OPEN_DELETED);
}

// spec: HOST-NET-1
#[test]
fn a_store_that_only_reports_starts_nothing_and_writes_nothing() {
    let f = Fixture::new("report");
    f.put("a.pak", 1, pattern(1, MB));
    drop(f.updated(u64::MAX));
    let written = || {
        std::fs::metadata(f.dir.join("manifest"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let before = written();
    let store = f.open(u64::MAX);
    assert_eq!(store.status().total, MB as u64);
    assert!(!store.shared.started.is_completed());
    drop(store);
    assert_eq!(written(), before);
}

// spec: HOST-NET-2
#[test]
fn holes_between_scattered_blocks_take_no_space() {
    let f = Fixture::new("gaps");
    let data = pattern(5, 40 * MB);
    f.put("a.pak", 1, data.clone());
    let store = f.updated(u64::MAX);
    // APFS allocates holes of a few megabytes when it writes a file out.
    for i in 0..40 {
        let at = (i * 17 % 40) * MB + 5;
        assert_eq!(f.read(&store, "a.pak", at as u64, 10), data[at..at + 10]);
    }
    settled(|| lock(&store.shared.queue).queued.is_empty());
    store.shared.save().unwrap();
    assert_eq!(f.space("a.pak"), store.evictable());
    assert!(store.evictable() < 10 * MB as u64);
    store.complete(|_| true, |_| true).unwrap();
    assert!(std::fs::read(f.path("a.pak")).unwrap() == data);
}

// spec: HOST-NET-2
#[test]
fn a_block_keeps_its_bytes_until_no_manifest_names_it() {
    let f = Fixture::new("order");
    let data = pattern(1, 2 * MB);
    f.put("a.pak", 1, data.clone());
    let store = f.updated(u64::MAX);
    f.read(&store, "a.pak", 0, MB);
    store.shared.save().unwrap();
    // New bytes make the next save look at the file's gaps.
    f.read(&store, "a.pak", MB as u64, MB);
    std::fs::create_dir(f.dir.join("manifest.tmp")).unwrap();
    store.set_limit(0).unwrap_err();
    // A power failure here leaves the old manifest and what it names.
    assert!(std::fs::read(f.path("a.pak")).unwrap()[..MB] == data[..MB]);
    std::fs::remove_dir(f.dir.join("manifest.tmp")).unwrap();
    store.set_limit(0).unwrap();
    assert_eq!(f.space("a.pak"), 0);
}

// spec: HOST-NET-2
#[test]
fn a_store_that_closes_after_a_large_read_keeps_to_the_limit() {
    let f = Fixture::new("close-large");
    f.put("a.pak", 1, pattern(4, 4 * MB));
    let store = f.updated(BLOCK);
    let file = store.of_path(&f.path("a.pak")).unwrap();
    let hold = store.wait(&file, 0, file.size()).unwrap();
    settled(|| lock(&store.shared.queue).queued.is_empty());
    drop(hold);
    drop(store);
    assert!(f.space("a.pak") <= BLOCK, "{}", f.space("a.pak"));
}

// spec: HOST-NET-2
#[test]
fn a_small_file_that_could_not_be_opened_is_freed_later() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("small-free");
    f.put("a.dat", 1, pattern(2, 500));
    let store = f.updated(u64::MAX);
    f.read(&store, "a.dat", 0, 500);
    store.shared.save().unwrap();
    let file = store.of_path(&f.path("a.dat")).unwrap();
    *lock(&file.file) = None;
    let allow = |mode| std::fs::set_permissions(f.path("a.dat"), PermissionsExt::from_mode(mode));
    allow(0o400).unwrap();
    store.free().unwrap_err();
    assert_eq!(store.evictable(), 4096);
    allow(0o600).unwrap();
    store.free().unwrap();
    assert_eq!((store.evictable(), f.space("a.dat")), (0, 0));
}

// spec: HOST-NET-3
#[test]
fn a_file_edited_while_the_store_is_open_keeps_its_bytes() {
    let f = Fixture::new("edited-open");
    for name in ["evicted", "refreshed", "other"] {
        f.put(name, 1, pattern(1, 100));
    }
    let store = f.updated(u64::MAX);
    for name in ["evicted", "refreshed"] {
        f.read(&store, name, 0, 100);
        std::fs::write(f.path(name), vec![8; 100]).unwrap();
    }
    store.set_limit(0).unwrap();
    assert_eq!(std::fs::read(f.path("evicted")).unwrap(), [8; 100]);
    // The server still has the version that this device took.
    store.update(&f.listing()).unwrap();
    store.free().unwrap();
    for name in ["evicted", "refreshed"] {
        assert!(!is_remote(&f.path(name)));
        assert_eq!(std::fs::read(f.path(name)).unwrap(), [8; 100]);
    }
}

// spec: HOST-NET-9
#[test]
fn a_file_that_moved_without_the_store_still_comes_from_the_server() {
    let f = Fixture::new("moved");
    for name in ["a/1.dat", "a/2.dat", "b.dat"] {
        f.put(name, 1, pattern(7, 123));
    }
    drop(f.updated(u64::MAX));
    // As when the process ends between a rename and its record.
    std::fs::rename(f.path("a"), f.path("c")).unwrap();
    std::fs::rename(f.path("b.dat"), f.path("b.bak")).unwrap();
    std::fs::write(f.path("b.dat"), b"mine").unwrap();
    let store = f.updated(u64::MAX);
    for name in ["c/1.dat", "c/2.dat", "b.bak"] {
        assert_eq!(f.read(&store, name, 0, 123), pattern(7, 123), "{name}");
    }
    assert_eq!(std::fs::read(f.path("b.dat")).unwrap(), b"mine");
    std::fs::rename(f.path("c/1.dat"), f.path("d.dat")).unwrap();
    store.update(&f.listing()).unwrap();
    assert_eq!(f.read(&store, "d.dat", 0, 123), pattern(7, 123));
    assert!(!f.path("a/1.dat").exists());
}

// spec: HOST-NET-1
#[test]
fn the_save_templates_of_an_installer_are_here_before_a_session() {
    let f = Fixture::new("template");
    for name in [
        "vn/Game_inst.xml",
        "vn/Save/a.dat",
        "save/b.dat",
        "vn/c.dat",
    ] {
        f.put(name, 1, pattern(7, 100));
    }
    let store = f.updated(u64::MAX);
    store.prepare(|_| true).unwrap();
    let here = |name: &str| {
        let file = store.of_path(&f.path(name)).unwrap();
        file.complete(0..file.blocks())
    };
    assert!(here("vn/Game_inst.xml") && here("vn/Save/a.dat"));
    assert!(!here("save/b.dat") && !here("vn/c.dat"));
    // A second preparation asks and writes nothing.
    let reads = f.server.reads.load(Ordering::SeqCst);
    store.prepare(|_| unreachable!()).unwrap();
    assert_eq!(f.server.reads.load(Ordering::SeqCst), reads);
}

// spec: HOST-NET-10
#[test]
fn held_files_stay_the_version_that_is_here() {
    let f = Fixture::new("hold");
    f.put("1.sav", 1, pattern(1, 100));
    f.put("a.pak", 1, pattern(1, 100));
    let store = f.updated(u64::MAX);
    f.read(&store, "1.sav", 0, 100);
    f.put("1.sav", 2, pattern(2, 100));
    f.put("2.sav", 2, pattern(2, 100));
    f.put("a.pak", 2, pattern(2, 100));
    let held = |entry: &Entry| entry.path.ends_with(".sav");
    store.update_except(&f.listing(), held).unwrap();
    assert_eq!(f.read(&store, "1.sav", 0, 100), pattern(1, 100));
    assert!(!f.path("2.sav").exists());
    assert_eq!(f.read(&store, "a.pak", 0, 100), pattern(2, 100));

    let file = store.of_path(&f.path("1.sav")).unwrap();
    let mut contents = Vec::new();
    store
        .adopt(&[file], |at, bytes| contents.push((at, bytes)))
        .unwrap();
    assert_eq!(contents, [(0, pattern(1, 100))]);
    assert!(!is_remote(&f.path("1.sav")));
    assert_eq!(std::fs::read(f.path("1.sav")).unwrap(), pattern(1, 100));
    assert_eq!(store.taken()["1.sav"].as_ref().unwrap().modified, 1);
}

// spec: HOST-NET-2, HOST-NET-3, HOST-NET-4, HOST-NET-17
#[test]
fn batches_resume_only_missing_blocks_and_preserve_local_edits() {
    let f = Fixture::new("batch-resume");
    let mut entries = Vec::new();
    for i in 0..257 {
        let name = format!("voice/{i}.ogg");
        f.put(&name, 7, pattern(i as u8, 257));
    }
    f.put("game.exe", 7, pattern(0, 200));
    f.put("large.bin", 7, pattern(1, 3 * MB + 1));
    entries.extend(f.listing());
    entries.sort_by_key(|e| (e.version.size, e.path.clone()));
    let store = f.open(0);
    store.update(&entries).unwrap();
    store.prepare(|_| true).unwrap();
    let mut seen = HashSet::new();
    let mut requests = 0;
    let mut batch = |parts: &[DownloadRange<'_>]| {
        requests += 1;
        assert!(parts.len() <= 128);
        let mut bytes = Vec::new();
        let files = lock(&f.server.files);
        for part in parts {
            assert_ne!(part.path, "game.exe");
            assert_ne!(part.path, "voice/99.ogg");
            let (version, data) = files.get(part.path).unwrap();
            assert_eq!(*version, *part.version);
            let at = part.offset as usize;
            for offset in (at..at + part.length as usize).step_by(BLOCK as usize) {
                assert!(seen.insert((part.path.to_owned(), offset)));
            }
            bytes.extend(&data[at..at + part.length as usize]);
        }
        assert!(bytes.len() <= MB);
        Ok(bytes)
    };
    let path = f.path("voice/99.ogg");
    store.cut(&store.of_path(&path).unwrap()).unwrap();
    std::fs::write(&path, b"local change").unwrap();
    let result = store.download_batches(128, &mut batch, |done| done == 200);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(store.kept());
    assert_eq!(store.status().cached, 200 + 128 * 257);
    drop(store);
    let store = f.open(0);
    assert!(store.kept());
    assert!(!store.has(|_| true));
    store.download_batches(128, &mut batch, |_| true).unwrap();
    assert!(requests <= 6);
    assert!(store.has(|_| true));
    assert_eq!(std::fs::read(&path).unwrap(), b"local change");
    assert_eq!(
        std::fs::read(f.path("large.bin")).unwrap(),
        pattern(1, 3 * MB + 1)
    );
    assert_eq!(
        std::fs::read(f.path("voice/42.ogg")).unwrap(),
        pattern(42, 257)
    );
}

// spec: HOST-NET-2, HOST-NET-4, HOST-NET-9
#[test]
fn a_truncated_batch_never_publishes_partial_bytes() {
    let f = Fixture::new("batch-short");
    f.put("part1", 1, vec![42; 8]);
    f.put("part2", 1, vec![43; 9]);
    let store = f.updated(0);
    let error = store
        .download_batches(8, |_| Ok(vec![0; 16]), |_| true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    drop(store);
    let store = f.open(0);
    assert!(store.kept());
    assert_eq!(store.status().cached, 0);
    assert!(!store.has(|_| true));
}
