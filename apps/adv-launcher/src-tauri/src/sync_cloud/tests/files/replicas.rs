//! A new replica must be independently restorable even after a partial failure.
use super::*;

mod manifests;

// Each store holds the same verified revision. The damaged copy is only
// truncated locally after a completed publication, using disposable data.
fn audit_bad_copy(encrypted: bool, first_bad: bool, both: bool) {
    use save_sync::ReportDisposition::Confirmed;
    let author = TestCloudDevice::new("damaged_author", "PC", "v4501");
    let bridge = TestCloudDevice::new("damaged_bridge", "Bridge", "v4501");
    let isolated = TestCloudDevice::new("damaged_only", "Tablet", "v4501");
    let fresh = TestCloudDevice::new("damaged_new", "Phone", "v4501");
    let a = author.root.join("a");
    let b = author.root.join("b");
    let c = author.root.join("c");
    for path in [&a, &b, &c] {
        fs::create_dir(path).unwrap();
    }
    let config = |p: &Path| audit_repository(p, encrypted);
    configure_cloud(&author.data_dir, config(&a)).unwrap();
    profiles::configure(&author.data_dir, None, config(&b)).unwrap();
    author.write_save(AUDIT_SLOT, AUDIT_VALUE);
    assert_eq!(run(&author).unwrap().disposition(), Confirmed);
    let bad = audit_data_file(&a);
    let good = audit_data_file(&b);
    let original = fs::read(&bad).unwrap();
    let healthy = fs::read(&good).unwrap();
    fs::write(&bad, &original[..original.len() / 2]).unwrap();
    if both {
        fs::write(&good, &healthy[..healthy.len() / 2]).unwrap();
    }
    let (first, next) = if first_bad { (&a, &b) } else { (&b, &a) };
    configure_cloud(&bridge.data_dir, config(first)).unwrap();
    profiles::configure(&bridge.data_dir, None, config(next)).unwrap();
    profiles::configure(&bridge.data_dir, None, config(&c)).unwrap();
    let initial = run(&bridge).unwrap();
    let before = audit_live(&bridge);
    let queued = list_pending_cloud(&bridge.data_dir).len();
    assert!(before.as_deref().is_none_or(|bytes| bytes == AUDIT_VALUE));
    configure_cloud(&isolated.data_dir, config(&a)).unwrap();
    let damaged_alone = run(&isolated).unwrap();

    assert!(
        audit_live(&isolated)
            .as_deref()
            .is_none_or(|v| v == AUDIT_VALUE)
    );
    configure_cloud(&fresh.data_dir, config(&c)).unwrap();
    let _ = run(&fresh).unwrap();
    let propagated = audit_live(&fresh);
    assert!(
        propagated
            .as_deref()
            .is_none_or(|bytes| bytes == AUDIT_VALUE)
    );
    if both {
        fs::write(&bad, original).unwrap();
        fs::write(&good, healthy).unwrap();
    } else {
        assert_eq!(fs::read(&good).unwrap(), healthy);
    }
    let after = run(&bridge).unwrap();
    assert_eq!(run(&fresh).unwrap().disposition(), Confirmed);
    assert_eq!(after.disposition(), Confirmed);
    assert_eq!(audit_live(&bridge).as_deref(), Some(AUDIT_VALUE));
    assert_eq!(audit_live(&fresh).as_deref(), Some(AUDIT_VALUE));
    if both {
        assert_eq!(
            initial.disposition(),
            save_sync::ReportDisposition::IncompleteRetryable
        );
        assert_eq!(
            damaged_alone.disposition(),
            save_sync::ReportDisposition::IncompleteRetryable
        );
        assert!(before.is_none() && propagated.is_none() && queued > 0);
    } else {
        assert_eq!(initial.disposition(), Confirmed);
        assert_eq!(queued, 0);
        assert_eq!(before.as_deref(), Some(AUDIT_VALUE));
        assert_eq!(propagated.as_deref(), Some(AUDIT_VALUE));
        assert_eq!(damaged_alone.disposition(), Confirmed);
        assert_eq!(audit_live(&isolated).as_deref(), Some(AUDIT_VALUE));
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_encrypted_corrupt_first() {
    audit_bad_copy(true, true, false)
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_encrypted_corrupt_last() {
    audit_bad_copy(true, false, false)
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_plain_corrupt_first() {
    audit_bad_copy(false, true, false)
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_plain_corrupt_last() {
    audit_bad_copy(false, false, false)
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_all_encrypted_copies_corrupt() {
    audit_bad_copy(true, true, true)
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_all_plain_copies_corrupt() {
    audit_bad_copy(false, true, true)
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-22
#[test]
fn eight_replicas_rotate_the_only_healthy_copy_without_rewriting_it() {
    use save_sync::ReportDisposition::Confirmed;
    let author = TestCloudDevice::new("many_author", "Desktop", "v4512");
    let dirs = (0..8)
        .map(|n| {
            let dir = author.root.join(format!("replica_{n}"));
            fs::create_dir(&dir).unwrap();
            dir
        })
        .collect::<Vec<_>>();
    let connect = |d: &TestCloudDevice| {
        for (n, dir) in dirs.iter().enumerate() {
            let cfg = audit_repository(dir, n % 2 == 0);
            if n == 0 {
                configure_cloud(&d.data_dir, cfg).unwrap();
            } else {
                profiles::configure(&d.data_dir, None, cfg).unwrap();
            }
        }
    };
    connect(&author);
    author.write_save(AUDIT_SLOT, AUDIT_VALUE);
    assert_eq!(run(&author).unwrap().disposition(), Confirmed);
    let files = dirs
        .iter()
        .map(|dir| audit_data_file(dir))
        .collect::<Vec<_>>();
    for survivor in 0..files.len() {
        let original = fs::read(&files[survivor]).unwrap();
        for (n, path) in files.iter().enumerate() {
            if n == survivor {
                continue;
            }
            if (n + survivor) % 3 == 0 {
                fs::remove_file(path).unwrap();
            } else {
                let mut data = fs::read(path).unwrap();
                *data.last_mut().unwrap() ^= 1;
                fs::write(path, data).unwrap();
            }
        }
        // This player has no local history or previously verified data.
        let bridge = TestCloudDevice::new("many_bridge", "Tablet", "v4512");
        connect(&bridge);
        let report = run(&bridge).unwrap();
        assert_eq!(report.disposition(), Confirmed, "{report:?}");
        assert_eq!(audit_live(&bridge).as_deref(), Some(AUDIT_VALUE));
        assert!(list_pending_cloud(&bridge.data_dir).is_empty());
        assert_eq!(fs::read(&files[survivor]).unwrap(), original);
        let reader = TestCloudDevice::new("offline", "Phone", "v4512");
        let index = (survivor + 1) % files.len();
        configure_cloud(
            &reader.data_dir,
            audit_repository(&dirs[index], index % 2 == 0),
        )
        .unwrap();
        assert_eq!(run(&reader).unwrap().disposition(), Confirmed);
        assert_eq!(audit_live(&reader).as_deref(), Some(AUDIT_VALUE));
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-20, HOST-SAVE-22
#[cfg(windows)]
#[test]
fn paired_player_cannot_replace_a_blob_but_its_local_host_can_repair_it() {
    use crate::sync_lan::{self, LanServerHandle};
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let pc = TestCloudDevice::new("repair_pc", "Desktop", "v4513");
    let phone = TestCloudDevice::new("repair_handset", "Phone", "v4513");
    let game = pc.game.clone();
    let server = LanServerHandle::start(
        pc.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        std::net::Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    let (peer, writer) = super::super::hub::pair(&pc.data_dir, &server, &phone);
    sync_lan::set_hub_access(&pc.data_dir, &writer, true).unwrap();
    let cfg = |peer| CloudConfigureInput {
        backend: CloudBackendConfig::Hub { peer },
        ..input(&pc.root)
    };
    configure_cloud(&pc.data_dir, cfg(String::new())).unwrap();
    configure_cloud(&phone.data_dir, cfg(peer)).unwrap();
    pc.write_save(AUDIT_SLOT, AUDIT_VALUE);
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    let key = audit_data_file(&save_sync::sync_dir(&pc.data_dir).join("hosted-repository"));
    let mut corrupt = fs::read(&key).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    fs::write(&key, &corrupt).unwrap();
    let blocked = run(&phone).unwrap();
    assert_eq!(blocked.disposition(), IncompleteRetryable, "{blocked:?}");
    assert!(!list_pending_cloud(&phone.data_dir).is_empty());
    assert_eq!(fs::read(&key).unwrap(), corrupt);
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    assert_ne!(fs::read(&key).unwrap(), corrupt);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_eq!(audit_live(&phone).as_deref(), Some(AUDIT_VALUE));
    assert!(list_pending_cloud(&phone.data_dir).is_empty());

    // The host has the same exclusive repair right for manifests.
    let id = &audit_heads(&pc).works["vndb:v4513"]["default"].head_rev;
    let manifest = save_sync::sync_dir(&pc.data_dir)
        .join("hosted-repository")
        .join("revs")
        .join(format!("{id}.json"));
    let original = fs::read(&manifest).unwrap();
    let fragment = &original[..original.len() / 2];
    fs::write(&manifest, fragment).unwrap();
    assert_eq!(run(&phone).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(fs::read(&manifest).unwrap(), fragment);
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_ne!(fs::read(&manifest).unwrap(), fragment);
}

// spec: HOST-SAVE-10, HOST-SAVE-11
#[test]
fn audit_synthetic_same_device_conditional_fallback() {
    let server = MockHttpServer::start(MockKind::WebDav);
    let store = WebDavStore::new(
        &format!("http://127.0.0.1:{}/dav", server.port),
        "",
        "",
        true,
        Duration::from_secs(2),
        Duration::from_secs(5),
    )
    .unwrap();
    let t = RepositoryTransport::new(Box::new(store), None, None, false, None);
    let doc = |seq| DeviceHeadsDoc {
        portable_library: Default::default(),
        portable_settings: Default::default(),
        play_history: BTreeMap::new(),
        subtitles: Default::default(),
        version: SYNC_SCHEMA_VERSION,
        device_id: "phone".into(),
        device_name: "Phone".into(),
        platform: "android".into(),
        seq,
        updated_at: seq,
        works: BTreeMap::new(),
    };
    let HeadPut::Written(Some(tag)) = t.put_device_heads(&doc(1), Seen::Absent).unwrap() else {
        panic!()
    };
    let HeadPut::Written(Some(current)) = t.put_device_heads(&doc(3), Seen::Tag(&tag)).unwrap()
    else {
        panic!("missing updated validator")
    };
    server.if_match.store(501, Ordering::Release);
    assert_eq!(
        t.put_device_heads(&doc(2), Seen::Tag(&current)).unwrap(),
        HeadPut::Changed
    );
    assert_eq!(
        t.put_device_heads(&doc(4), Seen::Tag(&tag)).unwrap(),
        HeadPut::Changed
    );
    assert_eq!(
        t.put_device_heads(&doc(4), Seen::Tag("*")).unwrap(),
        HeadPut::Changed
    );
    let late = t.put_device_heads(&doc(2), Seen::Tag(&tag)).unwrap();
    let HeadFetchResult::Fetched { doc, .. } = t.get_device_heads("phone", None).unwrap() else {
        panic!()
    };
    assert_eq!(late, HeadPut::Changed);
    assert_eq!(doc.seq, 3);
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-22
#[test]
fn unchanged_cloud_replicas_transfer_no_blob_bodies_and_failed_repairs_stay_pending() {
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let dav = MockHttpServer::start(MockKind::WebDav);
    let phone = TestCloudDevice::new("traffic", "Phone", "v4514");
    configure_cloud(
        &phone.data_dir,
        CloudConfigureInput {
            backend: CloudBackendConfig::WebDav {
                url: format!("http://127.0.0.1:{}/dav/traffic", dav.port),
                username: "fixture".into(),
                allow_insecure_http: true,
            },
            webdav_password: Some("fixture".into()),
            ..input(&phone.root)
        },
    )
    .unwrap();
    for n in 0..8 {
        phone.write_save(&format!("slot{n}.sav"), &[n + 1; 1024]);
    }
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_eq!(dav.blobs.lock().unwrap().writes, 8);
    *dav.blobs.lock().unwrap() = BlobTraffic::default();
    for _ in 0..2 {
        assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    }
    {
        let count = dav.blobs.lock().unwrap();
        assert!(count.reads <= 16);
        assert_eq!(count.bytes, 0);
        assert_eq!(count.writes, 0);
    }

    // Simulate a backup that restored one complete envelope at the wrong path.
    let (key, wrong) = {
        let mut objects = dav.objects.lock().unwrap();
        let keys = objects
            .keys()
            .filter(|key| key.contains("/blobs/"))
            .cloned()
            .collect::<Vec<_>>();
        let wrong = objects[&keys[1]].clone();
        objects.insert(keys[0].clone(), wrong.clone());
        (keys[0].clone(), wrong)
    };
    dav.if_match.store(501, Ordering::Release);
    let pending = run(&phone).unwrap();
    assert_eq!(pending.disposition(), IncompleteRetryable, "{pending:?}");
    assert_eq!(dav.objects.lock().unwrap()[&key], wrong);
    assert!(!list_pending_cloud(&phone.data_dir).is_empty());

    dav.if_match.store(0, Ordering::Release);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_ne!(dav.objects.lock().unwrap()[&key], wrong);
    assert!(list_pending_cloud(&phone.data_dir).is_empty());

    let (key, fragment) = {
        let mut objects = dav.objects.lock().unwrap();
        let (key, data) = objects
            .iter_mut()
            .find(|(key, _)| key.contains("/revs/"))
            .unwrap();
        data.truncate(data.len() / 2);
        (key.clone(), data.clone())
    };
    dav.if_match.store(501, Ordering::Release);
    assert_eq!(run(&phone).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(dav.objects.lock().unwrap()[&key], fragment);
    dav.if_match.store(0, Ordering::Release);
    assert_eq!(run(&phone).unwrap().disposition(), Confirmed);
    assert_ne!(dav.objects.lock().unwrap()[&key], fragment);
    assert!(list_pending_cloud(&phone.data_dir).is_empty());
    for n in 0..8 {
        assert_eq!(phone.read_save(&format!("slot{n}.sav")), [n + 1; 1024]);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-21, HOST-SAVE-22
#[test]
fn wrong_local_payload_never_creates_or_repairs_a_repository_blob() {
    use crate::save_sets::CasStore;
    let owner = TestCloudDevice::new("bad_local", "Desktop", "v4515");
    let dir = owner.root.join("repo");
    fs::create_dir(&dir).unwrap();
    configure_cloud(&owner.data_dir, input(&dir)).unwrap();
    let group = audit_open(&owner);
    let t = group.primary();
    t.ensure_repo().unwrap();
    let cas = CasStore::new(&owner.data_dir);
    let (sha, _) = cas.put_blob("slot.sav", AUDIT_VALUE).unwrap();
    let (other, _) = cas.put_blob("other.sav", b"unrelated data").unwrap();
    let wrong = cas.get_raw_blob(&other).unwrap();
    let good = cas.get_raw_blob(&sha).unwrap();
    assert!(t.put_blob(&sha, &wrong).is_err());
    assert!(!dir.join("blobs").exists());
    t.put_blob(&sha, &good).unwrap();
    let object = audit_data_file(&dir);
    fs::write(&object, b"short").unwrap();
    for bytes in [&wrong[..], b"", b"invalid"] {
        assert!(t.put_blob(&sha, bytes).is_err());
        assert_eq!(fs::read(&object).unwrap(), b"short");
    }
    t.put_blob(&sha, &good).unwrap();
    assert_eq!(t.get_blob(&sha).unwrap(), good);
}
