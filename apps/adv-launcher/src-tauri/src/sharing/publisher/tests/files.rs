//! Local library tests with disposable synthetic data.
use super::*;
use crate::saves::{Anchor, IgnoredRule, SaveProfile};
use crate::sharing::protocol::{File, MAX_RANGES, MAX_READ, Range};

impl Fixture {
    fn publish(&self, access: Access) -> (Publisher, Game) {
        let server = Publisher::new(&self.data);
        server
            .grant("phone", &self.game, Some(access), false)
            .unwrap();
        let game = self.catalog(&server, "phone").pop().unwrap();
        (server, game)
    }

    fn listing(&self, server: &Publisher, item: &Game) -> Vec<File> {
        let mut cursor = 0;
        let mut all = vec![];
        loop {
            let (Response::Manifest { files, next }, tail) = self
                .request(
                    server,
                    "phone",
                    Request::Manifest {
                        share: item.share.clone(),
                        edition: item.edition.clone(),
                        cursor,
                        offline: false,
                    },
                )
                .unwrap()
            else {
                panic!()
            };
            assert!(tail.is_empty());
            all.extend(files);
            let Some(next) = next else { return all };
            cursor = next;
            assert_eq!(cursor as usize, all.len());
        }
    }

    fn read(&self, server: &Publisher, item: &Game, ranges: Vec<Range>) -> Reply<Vec<u8>> {
        self.request(
            server,
            "phone",
            Request::Read {
                share: item.share.clone(),
                edition: item.edition.clone(),
                offline: false,
                ranges,
            },
        )
        .map(|r| r.1)
    }
}

fn range(file: &File, offset: u64, length: u32) -> Range {
    Range {
        tag: file.tag.clone(),
        offset,
        length,
    }
}

// spec: HOST-NET-15, HOST-NET-17, HOST-NET-18
#[test]
fn a_resource_patch_invalidates_the_edition_and_old_download_receipt() {
    let f = Fixture::new();
    let folder = f.game.folder.join("audio");
    fs::create_dir(&folder).unwrap();
    let patch = folder.join("voice.bin");
    fs::write(&patch, b"first").unwrap();
    let (server, first) = f.publish(Access::Download);
    let files = f.listing(&server, &first);
    let ask = Request::Manifest {
        share: first.share.clone(),
        edition: first.edition.clone(),
        cursor: 0,
        offline: false,
    };
    let catalog = || f.catalog(&server, "phone").pop().unwrap();
    let accept = |item: &Game| {
        f.request(
            &server,
            "phone",
            Request::Accept {
                share: item.share.clone(),
                edition: item.edition.clone(),
            },
        )
    };
    fs::write(folder.join("slot.sav"), b"private").unwrap();
    assert_eq!(catalog().edition, first.edition);
    fs::write(&patch, b"second").unwrap();
    server
        .grant("phone", &f.game, Some(Access::Download), true)
        .unwrap();
    assert_eq!(accept(&first).unwrap_err(), CHANGED);
    assert!(server.grants("phone").unwrap()[0].offered);
    assert_eq!(f.request(&server, "phone", ask).unwrap_err(), CHANGED);
    let exe = files.iter().find(|file| file.path == f.game.exe).unwrap();
    assert_eq!(
        f.read(&server, &first, vec![range(exe, 0, 2)]).unwrap_err(),
        CHANGED
    );
    let current = catalog();
    assert_ne!(current.edition, first.edition);
    assert_eq!(first.share, current.share);
    let patched = f.listing(&server, &current);
    let tag = |path: &str| patched.iter().find(|f| f.path == path).unwrap().tag.clone();
    assert_eq!(tag(&exe.path), exe.tag);
    let voice = files.iter().find(|f| f.path == "audio/voice.bin").unwrap();
    assert_ne!(tag(&voice.path), voice.tag);
    assert_eq!(
        f.catalog(&Publisher::new(&f.data), "phone")[0].edition,
        current.edition
    );
    assert!(accept(&current).is_ok());
    fs::write(folder.join("added.dat"), b"third").unwrap();
    let added = catalog();
    assert_ne!(added.edition, current.edition);
    fs::remove_file(patch).unwrap();
    assert_ne!(catalog().edition, added.edition);
}

// spec: HOST-NET-15
#[test]
fn manifest_excludes_saves_private_files_and_links_even_after_grant() {
    let f = Fixture::new();
    let folder = &f.game.folder;
    fs::create_dir(folder.join("Savedata")).unwrap();
    fs::write(folder.join("Savedata/slot.bin"), b"private").unwrap();
    for name in [
        ".hidden",
        "progress.sav",
        "private.pem",
        "session.log",
        "old.bin",
        "new.bin",
    ] {
        fs::write(folder.join(name), b"private").unwrap();
    }
    fs::hard_link(folder.join("old.bin"), folder.join("unrelated.bin")).unwrap();
    let exclude = |names: &[&str]| {
        let profile = SaveProfile {
            ignored: names
                .iter()
                .map(|s| IgnoredRule {
                    anchor: Anchor::GameDir,
                    path: s.to_string(),
                })
                .collect(),
            ..SaveProfile::default()
        };
        crate::saves::save_profile(&f.data, &f.game.id, &profile).unwrap();
    };
    exclude(&["old.bin"]);
    let (server, item) = f.publish(Access::Play);
    let files = f.listing(&server, &item);
    assert_eq!(files.len(), 2);
    let named = files.iter().find(|file| file.path == "new.bin").unwrap();
    exclude(&["old.bin", "NEW.bin"]);
    assert_eq!(
        f.read(&server, &item, vec![range(named, 0, 1)])
            .unwrap_err(),
        CHANGED
    );
    let refreshed = f.catalog(&server, "phone").pop().unwrap();
    assert_ne!(refreshed.edition, item.edition);
    let files = f.listing(&server, &refreshed);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "game.exe");
}

// spec: HOST-NET-15, HOST-SAVE-16
#[test]
fn a_local_write_hint_revokes_a_cached_resource_before_approval() {
    let f = Fixture::new();
    fs::write(f.game.folder.join("progress.bin"), b"private").unwrap();
    let (server, item) = f.publish(Access::Play);
    let files = f.listing(&server, &item);
    let named = files
        .iter()
        .find(|file| file.path == "progress.bin")
        .unwrap();
    let hint = crate::saves::TrackedCandidate {
        anchor: Anchor::GameDir,
        path: named.path.clone(),
        kind: crate::saves::LocationKind::File,
        reason: crate::saves::CandidateReason::GameWrite,
        last_seen_at: 1,
    };
    let mut data = serde_json::to_value(crate::saves::windows::Permissions::default()).unwrap();
    data["journal"] = serde_json::json!([hint]);
    let local: crate::saves::windows::Permissions = serde_json::from_value(data).unwrap();
    local.write(&f.data, &f.game.id).unwrap();
    assert_eq!(
        f.read(&server, &item, vec![range(named, 0, 1)])
            .unwrap_err(),
        CHANGED
    );
    let refreshed = f.catalog(&server, "phone").pop().unwrap();
    assert_ne!(refreshed.edition, item.edition);
    assert_eq!(f.listing(&server, &refreshed).len(), 1);
}

// spec: HOST-NET-15
#[test]
fn resource_permissions_apply_to_each_operation_including_cache_hits() {
    let mut f = Fixture::new();
    let image = b"\xff\xd8\xffsample";
    f.game.custom_cover =
        Some(crate::covers::store(&f.data, "sample", "image/jpeg", image).unwrap());
    let (server, item) = f.publish(Access::Browse);
    let request = Request::Cover {
        share: item.share.clone(),
    };
    assert_eq!(
        f.request(&server, "phone", request.clone()).unwrap().1,
        image
    );
    assert_eq!(f.request(&server, "other", request).unwrap_err(), DENIED);
    let listing = |offline| Request::Manifest {
        share: item.share.clone(),
        edition: item.edition.clone(),
        cursor: 0,
        offline,
    };
    assert_eq!(
        f.request(&server, "phone", listing(false)).unwrap_err(),
        DENIED
    );
    server
        .grant("phone", &f.game, Some(Access::Play), false)
        .unwrap();
    assert_eq!(
        f.request(&server, "phone", listing(true)).unwrap_err(),
        DENIED
    );
    let files = f.listing(&server, &item);
    server
        .grant("phone", &f.game, Some(Access::Download), false)
        .unwrap();
    assert!(f.request(&server, "phone", listing(true)).is_ok());
    server.grant("phone", &f.game, None, false).unwrap();
    assert_eq!(
        f.read(&server, &item, vec![range(&files[0], 0, 1)])
            .unwrap_err(),
        DENIED
    );
}

// spec: HOST-NET-15
#[test]
fn reads_are_versioned_bounded_and_in_batch_order() {
    let f = Fixture::new();
    let folder = &f.game.folder;
    let path = "audio/\u{65e5}\u{6587}.ogg";
    fs::create_dir(folder.join("audio")).unwrap();
    fs::write(folder.join("empty"), b"").unwrap();
    fs::write(folder.join(path), b"abcdef").unwrap();
    let (server, item) = f.publish(Access::Play);
    let files = f.listing(&server, &item);
    let file = |name: &str| files.iter().find(|f| f.path == name).unwrap();
    assert_eq!(file("empty").size, 0);
    assert!(file("audio").directory);
    let audio = file(path);
    let batch = vec![
        range(audio, 1, 2),
        range(file("game.exe"), 0, 3),
        range(audio, 5, 1),
    ];
    assert_eq!(f.read(&server, &item, batch.clone()).unwrap(), b"bcMZ\0f");
    let restarted = Publisher::new(&f.data);
    assert_eq!(f.read(&restarted, &item, batch).unwrap(), b"bcMZ\0f");
    for invalid in [
        vec![],
        vec![range(audio, 0, 0)],
        vec![range(audio, u64::MAX, 1)],
        vec![range(audio, 5, 2)],
        vec![range(audio, 0, (MAX_READ + 1) as u32)],
        vec![range(audio, 0, 1); MAX_RANGES + 1],
        vec![range(file("audio"), 0, 1)],
        vec![Range {
            tag: "../private".into(),
            offset: 0,
            length: 1,
        }],
    ] {
        assert!(f.read(&server, &item, invalid).is_err());
    }
    fs::rename(folder.join(path), folder.join("old")).unwrap();
    fs::write(folder.join(path), b"uvwxyz").unwrap();
    assert_eq!(
        f.read(&server, &item, vec![range(audio, 0, 1)])
            .unwrap_err(),
        CHANGED
    );
    fs::write(folder.join("game.exe"), b"new edition").unwrap();
    assert_eq!(
        f.read(&server, &item, vec![range(file("game.exe"), 0, 1)])
            .unwrap_err(),
        CHANGED
    );
}

// spec: HOST-NET-15
#[test]
fn sparse_resources_keep_offsets_above_four_gib() {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let f = Fixture::new();
    let mut file = fs::File::create(f.game.folder.join("large.bin")).unwrap();
    let mut returned = 0;
    const FSCTL_SET_SPARSE: u32 = 0x900c4;
    // SAFETY: the synchronously opened test file is live. SET_SPARSE takes no
    // input or output here apart from the number of bytes returned.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    } == 0
    {
        // FAT volumes do not support sparse files. Never allocate 4 GiB there.
        return;
    }
    let offset = (1u64 << 32) + 128;
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(b"end").unwrap();
    drop(file);
    let (server, item) = f.publish(Access::Download);
    let files = f.listing(&server, &item);
    let large = files.iter().find(|f| f.path == "large.bin").unwrap();
    assert_eq!(large.size, offset + 3);
    assert_eq!(
        f.read(&server, &item, vec![range(large, offset, 3)])
            .unwrap(),
        b"end"
    );
}

// spec: HOST-NET-15
#[test]
#[ignore = "creates 20,000 disposable files for the Windows transfer gate"]
fn twenty_thousand_small_files_are_paged_and_batch_read() {
    let f = Fixture::new();
    let folder = f.game.folder.join("small");
    fs::create_dir(&folder).unwrap();
    for n in 0..20_000 {
        fs::write(folder.join(format!("{n}.dat")), b"b").unwrap();
    }
    let (server, item) = f.publish(Access::Download);
    let files = f.listing(&server, &item);
    assert_eq!(files.len(), 20_002);
    let small: Vec<_> = files
        .iter()
        .filter(|f| f.size == 1)
        .map(|f| range(f, 0, 1))
        .collect();
    assert_eq!(small.len(), 20_000);
    for batch in small.chunks(MAX_RANGES) {
        assert_eq!(
            f.read(&server, &item, batch.to_vec()).unwrap(),
            vec![b'b'; batch.len()]
        );
    }
}
