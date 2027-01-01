use super::*;
use crate::sharing::protocol::File;

/// The real Android store, talking to a disposable Windows publisher over USB.
#[cfg(target_os = "android")]
pub(crate) fn receive_from_windows(data: &Path, peer: String) -> PathBuf {
    let home = Home(data.to_owned());
    let client = Client::new(data, &peer);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let item = loop {
        if let Some(item) = client.catalog(0).unwrap().0.pop() {
            break item;
        }
        assert!(std::time::Instant::now() < deadline, "no download grant");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(item.offered);
    let pair = Paired {
        peer,
        share: item.share.clone(),
        edition: item.edition.clone(),
        updating: false,
    };
    pair.validate(&item).unwrap();
    let source = pair.source(&home);
    let listing = source.listing(false, |_| true).unwrap();
    assert_eq!(listing.len(), 2);
    let origin = Origin {
        paired: Some(pair.clone()),
        server: String::new(),
        path: item.title,
        folder: "game".into(),
        last_used: library::now(),
        unfinished: Some(false),
    };
    let (id, folder) = stage_copy(
        &home,
        origin.clone(),
        listing,
        Box::new(source),
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    let game = LibraryGame {
        id: new_id().unwrap(),
        folder: folder.clone(),
        exe: item.exe,
        codepage: item.codepage,
        ..LibraryGame::default()
    };
    let network = Network::default();
    let store = network.open(&home, &id, &origin, u64::MAX).unwrap();
    assert!(!offline(&store));
    let library = [game];
    let initial = store.status().cached;
    assert_eq!(
        pair.download(&home, &id, &store, &library, |p| p.bytes <= initial)
            .unwrap_err(),
        "cancelled"
    );
    let partial = store.status();
    assert!(partial.cached > initial && partial.cached < partial.total);
    assert!(!offline(&store));
    drop(store);
    let store = network.open(&home, &id, &origin, u64::MAX).unwrap();
    assert_eq!(store.status().cached, partial.cached);
    pair.download(&home, &id, &store, &library, |_| true)
        .unwrap();
    assert!(offline(&store));
    let read = pair.source(&home);
    assert_eq!(read.listing(true, |_| true).unwrap().len(), 2);
    let (response, _) = client
        .request(Request::Accept {
            share: item.share,
            edition: item.edition,
        })
        .unwrap();
    assert!(matches!(response, Response::Accepted));
    while !client.catalog(0).unwrap().0.is_empty() {
        assert!(std::time::Instant::now() < deadline, "grant not revoked");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(matches!(read.listing(true, |_| true), Err(e) if e == "network_denied"));
    drop(store);
    let executable = folder.join("game.exe");
    let ready = network
        .refresh(&home, &executable, &[], &[], || true)
        .unwrap()
        .unwrap();
    assert!(offline(&ready.store) && !ready.online);
    assert_eq!(
        fs::read(folder.join("data.pack")).unwrap(),
        vec![37; 3 * MAX_READ + 17]
    );
    executable
}

fn listing(path: &str, tag: &str, size: u64, next: Option<u32>) -> Reply<(Response, Vec<u8>)> {
    let files = vec![File {
        path: path.into(),
        directory: false,
        size,
        modified: 10,
        tag: tag.into(),
    }];
    Ok((Response::Manifest { files, next }, Vec::new()))
}

// spec: HOST-NET-1, HOST-NET-6, HOST-NET-16
#[test]
fn pages_have_bounded_names_and_versions_before_any_materialization() {
    let files = manifest(
        |n| match n {
            0 => listing("game.exe", "a", 8192, Some(1)),
            1 => listing("音声/音声.pak", "b", 1u64 << 33, Some(2)),
            2 => listing("empty", "c", 0, None),
            _ => unreachable!(),
        },
        |_| true,
    )
    .unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files[1].version.size, 1u64 << 33);
    for name in [
        "",
        ".",
        "../bad",
        "foo//bad",
        "1\\2",
        "./g",
        "foo/../a",
        "/path",
        concat!("D", ":/file"),
    ] {
        assert!(manifest(|_| listing(name, "a", 1, None), |_| true).is_err());
    }
    assert!(manifest(|_| listing("file", "a", 1, Some(0)), |_| true).is_err());
    assert!(manifest(|_| listing("file", "a", u64::MAX, None), |_| true).is_err());
    for (name, tag) in [("GAME.exe", "b"), ("other.exe", "a"), ("other", "../a")] {
        assert!(
            manifest(
                |n| if n == 0 {
                    listing("game.exe", "a", 6, Some(1))
                } else {
                    listing(name, tag, 8, None)
                },
                |_| true
            )
            .is_err()
        );
    }
    let cancelled = manifest(
        |n| {
            assert_eq!(n, 0);
            listing("game.exe", "a", 4, Some(1))
        },
        |n| n == 0,
    );
    assert_eq!(cancelled.unwrap_err(), "cancelled");
}

// spec: HOST-NET-4, HOST-NET-9
#[test]
fn only_exact_binary_responses_can_fill_a_block() {
    let bytes = |len| checked_bytes(Ok((Response::Bytes, vec![91; len])), 2);
    assert!(bytes(1).is_err());
    assert!(bytes(3).is_err());
    assert_eq!(bytes(2).unwrap(), [91, 91]);
    assert!(checked_bytes(Ok((Response::Accepted, vec![91; 2])), 2).is_err());
    assert_eq!(
        checked_bytes(Err("network_changed".into()), 2)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

// spec: HOST-NET-6, HOST-NET-10
#[test]
fn paired_copies_cannot_enable_folder_writes_when_joined() {
    let root = std::env::temp_dir().join(format!("hitode-paired-{}", new_id().unwrap()));
    let home = Home(root.clone());
    let id = new_id().unwrap();
    let mut origin: Origin =
        serde_json::from_str(r#"{"server":"s","folder":"g","path":"sample"}"#).unwrap();
    assert!(origin.paired.is_none());
    let paired = Paired {
        peer: "peer".into(),
        share: "share".into(),
        edition: "first".into(),
        updating: false,
    };
    origin.paired = Some(paired.clone());
    origin.unfinished = Some(true);
    let folder = home.imports().join(&id).join("g");
    fs::create_dir_all(&folder).unwrap();
    home.save_origin(&id, &origin).unwrap();
    let game = LibraryGame {
        id: new_id().unwrap(),
        folder,
        ..LibraryGame::default()
    };
    joined(&home.0, &game).unwrap();
    assert!(home.origin(&id).unwrap().unwrap().unfinished.is_none());
    assert!(!home.dir().join(&id).join("saves").exists());
    let games = vec![game];
    let same = existing(&home, &paired, &games).unwrap().unwrap();
    assert_eq!(same.id, id);
    assert_eq!(same.game.id, games[0].id);
    let mut other = paired.clone();
    other.peer = "another".into();
    assert!(existing(&home, &other, &games).unwrap().is_none());
    other = paired;
    other.edition = "second".into();
    assert!(matches!(existing(&home,&other,&games),Err(e) if e=="network_changed"));
    fs::remove_dir_all(root).unwrap();
}

// spec: HOST-NET-3, HOST-NET-6
#[test]
fn a_link_added_since_import_does_not_redirect_the_next_listing() {
    let root = std::env::temp_dir().join(format!("hitode-paired-link-{}", new_id().unwrap()));
    let game = root.join("game");
    fs::create_dir_all(&game).unwrap();
    let files = manifest(|_| listing("voice/piece", "file", 6, None), |_| true).unwrap();
    check_tree(&game, &files).unwrap();
    std::os::unix::fs::symlink(&root, game.join("voice")).unwrap();
    assert_eq!(check_tree(&game, &files).unwrap_err(), "network_denied");
    fs::remove_dir_all(root).unwrap();
}

// spec: HOST-NET-1 HOST-NET-2 HOST-NET-6 HOST-NET-17 HOST-NET-18
#[test]
fn a_complete_copy_opens_without_a_peer_and_a_partial_upgrade_cannot_start() {
    struct Host;
    impl Source for Host {
        fn read(&self, path: &str, _: &Version, _: u64, bytes: &mut [u8]) -> io::Result<()> {
            assert_eq!(path, "game.exe");
            bytes.fill(31);
            Ok(())
        }
    }
    let root = std::env::temp_dir().join(format!("hitode-offline-{}", new_id().unwrap()));
    let home = Home(root.clone());
    let mut origin = Origin {
        paired: Some(Paired {
            peer: "unknown".into(),
            share: "one".into(),
            edition: "before".into(),
            updating: false,
        }),
        server: String::new(),
        path: "example".into(),
        folder: "game".into(),
        last_used: 0,
        unfinished: Some(false),
    };
    let files = manifest(
        |n| {
            if n == 0 {
                listing("game.exe", "a", 6, Some(1))
            } else {
                listing("voice", "b", 10, None)
            }
        },
        |_| true,
    )
    .unwrap();
    let (id, folder) = stage_copy(
        &home,
        origin.clone(),
        files.clone(),
        Box::new(Host),
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    let network = Network::default();
    let store = network.open(&home, &id, &origin, u64::MAX).unwrap();
    let exe = folder.join("game.exe");
    let refresh = || network.refresh(&home, &exe, &[], &[], || true);
    assert_eq!(store.status().cached, 6);
    // Host files alone cannot start a paired game offline, even though they
    // suffice for an unreachable SMB or WebDAV source (HOST-NET-6).
    assert!(store.has(store.host_files()));
    assert!(!store.has(|_| true));
    assert!(refresh().is_err());
    // Even a fully cached edition may still be subject to eviction.
    store.update(&files[..1]).unwrap();
    assert!(store.has(|_| true) && !store.kept());
    assert!(refresh().is_err());
    store.update(&files).unwrap();
    assert!(
        store
            .download_batches(4, |_| unreachable!(), |_| false)
            .is_err()
    );
    assert!(store.kept());
    assert!(!offline(&store));
    assert!(refresh().is_err());
    store
        .download_batches(
            4,
            |parts| {
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0].path, "voice");
                Ok(vec![32; 10])
            },
            |_| true,
        )
        .unwrap();
    drop(store);

    let ready = refresh().unwrap().unwrap();
    assert!(offline(&ready.store));
    assert!(!ready.online);
    assert_eq!(fs::read(folder.join("voice")).unwrap(), [32; 10]);
    drop(ready);
    origin.paired.as_mut().unwrap().updating = true;
    home.save_origin(&id, &origin).unwrap();
    assert!(matches!(refresh(),Err(e) if e=="network_changed"));
    let edit = folder.join("settings.ini");
    fs::write(&edit, b"local").unwrap();
    let mut patch = files;
    patch[1].version.tag = "patched".into();
    patch.extend(manifest(|_| listing("settings.ini", "defaults", 4, None), |_| true).unwrap());
    let upgrade = |allow: bool| {
        let store = network.open(&home, &id, &origin, u64::MAX).unwrap();
        assert!(store.kept());
        store.update_except(&patch, |_| false).unwrap();
        assert_eq!(store.status().cached, 6);
        Paired::fill_offline(
            &store,
            patch.len(),
            |ranges| {
                assert_eq!(ranges.len(), 1);
                assert_eq!(ranges[0].tag, "patched");
                assert_eq!((ranges[0].offset, ranges[0].length), (0, 10));
                if !allow {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(vec![33; 10])
            },
            |_| true,
        )
    };
    assert!(upgrade(false).is_err());
    assert!(matches!(refresh(),Err(e) if e=="network_changed"));
    upgrade(true).unwrap();
    assert!(matches!(refresh(),Err(e) if e=="network_changed"));
    let pair = origin.paired.as_mut().unwrap();
    pair.edition = "after".into();
    pair.updating = false;
    home.save_origin(&id, &origin).unwrap();
    assert!(offline(&refresh().unwrap().unwrap().store));
    assert_eq!(fs::read(exe).unwrap(), [31; 6]);
    assert_eq!(fs::read(folder.join("voice")).unwrap(), [33; 10]);
    assert_eq!(fs::read(edit).unwrap(), b"local");
    fs::remove_dir_all(root).unwrap();
}
