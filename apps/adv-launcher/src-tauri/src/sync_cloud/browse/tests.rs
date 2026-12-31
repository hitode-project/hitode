use super::*;

// spec: HOST-SAVE-10
#[test]
fn repository_picker_never_falls_back_to_imports() {
    assert_eq!(direct_folder(false, None).unwrap(), None);
    assert!(direct_folder(true, None).is_err());
    let path = Some(PathBuf::from("repo"));
    assert_eq!(direct_folder(true, path.clone()).unwrap(), path);
}
use crate::save_archive::{
    GroupHint, PortableRegValue, SnapshotFile, SnapshotGroup, SnapshotRegistryGroup, read_zip,
};
use crate::saves::{Anchor, LocationKind};
use crate::sync_cloud::tests::{TestCloudDevice, files::input};

fn folder(root: &Path, passphrase: Option<String>) -> CloudBrowseSource {
    CloudBrowseSource::Directory {
        saved_passphrase_slot: None,
        path: root.to_string_lossy().into_owned(),
        passphrase: passphrase.map(Zeroizing::new),
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for e in fs::read_dir(root).unwrap() {
        let path = e.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
            files.insert(path, vec![]);
        } else {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    files
}

fn fixture() -> (TestCloudDevice, PathBuf, RepositoryTransport) {
    let d = TestCloudDevice::new("browse", "Desktop", "v921");
    let root = d.root.join("repo");
    fs::create_dir(&root).unwrap();
    configure_cloud(&d.data_dir, input(&root)).unwrap();
    let repo = RepositoryTransport::new(
        Box::new(directory::DirectoryStore::new(&root, "test").unwrap()),
        None,
        None,
        true,
        input(&root).passphrase.take(),
    )
    .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS);
    repo.ensure_repo().unwrap();
    let hash = sha256_hex(b"save");
    repo.put_blob(&hash, b"\0save").unwrap();
    let mut doc = DeviceHeadsDoc {
        version: SYNC_SCHEMA_VERSION,
        device_id: "phone".into(),
        device_name: "Phone".into(),
        platform: "android".into(),
        seq: 1,
        updated_at: 1,
        works: BTreeMap::new(),
        subtitles: Default::default(),
        portable_library: Default::default(),
        portable_settings: Default::default(),
        play_history: Default::default(),
    };
    for (i, (work, set)) in [
        ("vndb:v921", "default"),
        ("vndb:v921", "other"),
        ("vndb_v921", "default"),
    ]
    .into_iter()
    .enumerate()
    {
        let groups = vec![SnapshotGroup {
            group_id: "primary".into(),
            hint: GroupHint {
                anchor: Anchor::DriveCRoot,
                path: "Studio/Saves".into(),
                kind: LocationKind::Directory,
            },
            files: vec![SnapshotFile {
                rel: "one.sav".into(),
                sha256: hash.clone(),
                size: 4,
                mtime_ms: 0,
            }],
        }];
        let registry_groups = vec![SnapshotRegistryGroup {
            group_id: "reg-primary".into(),
            hint_key: r"HKLM\Software\Studio\Example".into(),
            tree: BTreeMap::from([(
                String::new(),
                vec![
                    PortableRegValue::from_raw("notes".into(), 1, b"a\0\n\0b\0\0\0"),
                    PortableRegValue::from_raw("score".into(), 4, &42u32.to_le_bytes()),
                ],
            )]),
        }];
        let rev = RemoteRevision {
            version: SYNC_SCHEMA_VERSION,
            rev_id: format!("rev{i}"),
            work_key: work.into(),
            sync_set_id: set.into(),
            set_name: "Slot".into(),
            kind: save_sync::SyncRevisionKind::Head,
            origin_device_id: "phone".into(),
            origin_device_name: "Phone".into(),
            parent_revs: vec![],
            recent_ancestors: vec![],
            compat: None,
            label: None,
            created_at: 1,
            total_bytes: 4,
            content_digest: save_sets::compute_content_digest(&groups, &registry_groups),
            groups,
            registry_groups,
        };
        repo.put_revision(&rev).unwrap();
        doc.works.entry(work.into()).or_default().insert(
            set.into(),
            save_sync::RemoteSetHead {
                sync_set_id: set.into(),
                set_name: rev.set_name,
                head_rev: rev.rev_id,
                content_digest: rev.content_digest,
                updated_at: i as u64 + 1,
                name_updated_at: 0,
                compat: None,
                pinned_revs: vec![],
                deleted_at: None,
            },
        );
    }
    repo.put_device_heads(&doc, Seen::Absent).unwrap();
    doc.device_id = "tablet".into();
    doc.device_name = "Tablet".into();
    doc.works
        .get_mut("vndb:v921")
        .unwrap()
        .get_mut("default")
        .unwrap()
        .updated_at = 10;
    repo.put_device_heads(&doc, Seen::Absent).unwrap();
    (d, root, repo)
}

// spec: HOST-SAVE-10, HOST-SAVE-22
#[test]
fn credentials_are_optional_only_for_plaintext_and_never_written() {
    let (d, root, _) = fixture();
    let empty = d.root.join("empty");
    fs::create_dir(&empty).unwrap();
    let other = d.root.join("extra");
    fs::create_dir(&other).unwrap();
    profiles::configure(&d.data_dir, None, input(&other)).unwrap();
    let id = profiles::list(&d.data_dir).unwrap().pop().unwrap().id;
    for (path, bytes) in snapshot(&root) {
        let dest = other.join(path.strip_prefix(&root).unwrap());
        if path.is_dir() {
            fs::create_dir_all(dest).unwrap();
        } else {
            fs::write(dest, bytes).unwrap();
        }
    }
    let before = snapshot(&d.root);
    let extra = CloudBrowseSource::Configured {
        id: Some(id),
        passphrase: None,
    }
    .open(&d.data_dir)
    .unwrap();
    assert_eq!(extra.list(&d.data_dir, &[]).unwrap().entries.len(), 3);
    assert!(folder(&empty, None).open(&d.data_dir).is_err());
    for source in [
        folder(&root, None),
        folder(&root, Some("wrong".into())),
        CloudBrowseSource::Configured {
            id: None,
            passphrase: Some(Zeroizing::new("wrong".into())),
        },
    ] {
        assert!(
            source
                .open(&d.data_dir)
                .err()
                .unwrap()
                .contains("passphrase")
        );
    }
    for source in [
        CloudBrowseSource::Configured {
            id: None,
            passphrase: None,
        },
        folder(&root, input(&root).passphrase.take()),
    ] {
        let view = source
            .open(&d.data_dir)
            .unwrap()
            .list(&d.data_dir, std::slice::from_ref(&d.game))
            .unwrap();
        assert!(view.encrypted);
        assert!(view.failed.is_empty(), "{:?}", view.failed);
        assert_eq!(view.entries.len(), 3);
        let first = &view.entries[0];
        assert_eq!(first.head.device_name, "Tablet");
        assert_eq!(first.head.updated_at, 10);
        assert_eq!(first.matched_game_id.as_ref(), Some(&d.game.id));
        assert!(view.entries[1].matched_game_id.is_none());
        assert_eq!(
            (first.file_count, first.total_bytes, first.locations.len()),
            (1, 4, 2)
        );
    }
    assert_eq!(snapshot(&d.root), before);
    RepositoryTransport::new(
        Box::new(directory::DirectoryStore::new(&empty, "plain").unwrap()),
        None,
        None,
        false,
        None,
    )
    .ensure_repo()
    .unwrap();
    assert!(
        folder(&empty, None)
            .open(&d.data_dir)
            .unwrap()
            .meta
            .encryption
            .is_none()
    );
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-22
#[test]
fn decrypts_archives_without_materialization_and_isolates_damage() {
    let (d, root, repo) = fixture();
    let out = d.root.join("exports");
    fs::create_dir(&out).unwrap();
    let before = snapshot(&root);
    let live = snapshot(&d.game_dir);
    let reader = folder(&root, input(&root).passphrase.take())
        .open(&d.data_dir)
        .unwrap();
    let view = reader.list(&d.data_dir, &[]).unwrap();
    let h = &view.entries[0].head;
    let revision = || {
        reader
            .revision(&h.work_key, &h.sync_set_id, &h.rev_id, &h.content_digest)
            .unwrap()
    };
    assert!(
        reader
            .revision(&h.work_key, &h.sync_set_id, &h.rev_id, "wrong")
            .is_err()
    );
    assert!(
        reader
            .export(revision(), &root.join("bad.zip"), true)
            .is_err()
    );
    for raw in [true, false] {
        let dest = out.join(format!("one.{}", save_sets::export_extension(raw)));
        reader.export(revision(), &dest, raw).unwrap();
        let files = read_zip(&fs::read(&dest).unwrap(), 932).unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.path.ends_with("/one.sav") && f.data == b"save")
        );
        assert!(
            files
                .iter()
                .any(|f| f.path == "registry.reg" && f.data.len() > 100)
        );
        let reg = &files
            .iter()
            .find(|f| f.path == "registry.reg")
            .unwrap()
            .data;
        let units: Vec<_> = reg
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let text = String::from_utf16(&units).unwrap();
        assert!(text.contains(r#""notes"=hex(1):61,00,0a,00,62,00,00,00"#));
        assert!(text.contains(r#""score"=dword:0000002a"#));
        if !raw {
            let manifest: PackageManifest = serde_json::from_slice(
                &files
                    .iter()
                    .find(|f| f.path == "hitode-save.json")
                    .unwrap()
                    .data,
            )
            .unwrap();
            assert_eq!(manifest.work_key.as_ref(), Some(&h.work_key));
        }
    }
    let existing = out.join("vndb_v921_Slot.zip");
    fs::write(&existing, b"keep").unwrap();
    let batch = reader.batch(&out, true).unwrap();
    assert_eq!(batch.count, 3);
    assert!(batch.failed.is_empty());
    assert_eq!(fs::read(existing).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 6);
    assert_eq!(snapshot(&root), before);
    assert_eq!(snapshot(&d.game_dir), live);
    let mut bad = revision();
    bad.rev_id = "bad".into();
    // A File hint passes portable target checks, but the package would use rel.
    bad.groups[0].hint.kind = LocationKind::File;
    bad.groups[0].hint.path = "Studio/one.sav".into();
    bad.groups[0].files[0].rel = "run.exe".into();
    bad.content_digest = save_sets::compute_content_digest(&bad.groups, &bad.registry_groups);
    repo.put_revision(&bad).unwrap();
    assert!(
        reader
            .revision(&h.work_key, &h.sync_set_id, "bad", &bad.content_digest)
            .is_err()
    );
    fs::write(root.join("revs/rev1.json"), b"damaged").unwrap();
    let view = reader.list(&d.data_dir, &[]).unwrap();
    assert_eq!((view.entries.len(), view.failed.len()), (2, 1));
    let blob = before
        .keys()
        .find(|path| {
            path.starts_with(root.join("blobs"))
                && path.is_file()
                && path.file_name().unwrap().len() == 64
        })
        .unwrap();
    fs::write(blob, b"tampered").unwrap();
    let dest = out.join("bad.zip");
    assert!(reader.export(revision(), &dest, true).is_err());
    assert!(!dest.exists());
}

// spec: HOST-SAVE-10, HOST-SAVE-22
#[cfg(windows)]
#[test]
fn local_host_recovery_does_not_create_a_device_identity() {
    let (d, root, repo) = fixture();
    drop(repo);
    fs::rename(&root, hub::local_root(&d.data_dir)).unwrap();
    let mut settings = input(&root);
    settings.backend = CloudBackendConfig::Hub {
        peer: String::new(),
    };
    configure_cloud(&d.data_dir, settings).unwrap();
    fs::remove_file(save_sync::device_identity_path(&d.data_dir)).unwrap();
    let before = snapshot(&d.root);
    let reader = CloudBrowseSource::Configured {
        id: None,
        passphrase: None,
    }
    .open(&d.data_dir)
    .unwrap();
    assert_eq!(reader.list(&d.data_dir, &[]).unwrap().entries.len(), 3);
    assert_eq!(snapshot(&d.root), before);
}

// spec: HOST-SAVE-10 HOST-SAVE-22
#[test]
fn downloaded_folder_can_use_saved_passphrase_without_writing() {
    let (d, path, _) = fixture();
    let before = snapshot(&d.data_dir);
    let source: CloudBrowseSource = serde_json::from_value(serde_json::json!({
        "kind": "directory", "path": path, "savedPassphraseSlot": "primary"
    }))
    .unwrap();
    source.open(&d.data_dir).unwrap();
    assert_eq!(before, snapshot(&d.data_dir));
}
