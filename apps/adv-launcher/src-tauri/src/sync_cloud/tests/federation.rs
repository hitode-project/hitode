//! Devices share one work but only the desktop can see all routes.
use super::*;
use crate::save_sets::{CasStore, load_revision};
use crate::save_sync::{ConflictSide, ReportDisposition};
use crate::sync_lan::{self, LanPeerTransport, LanServerHandle};
use std::net::Ipv4Addr;

const SLOT: &str = "slot.sav";

fn synced(d: &TestCloudDevice) {
    let report = files::run(d).unwrap();
    assert_eq!(
        report.disposition(),
        ReportDisposition::Confirmed,
        "{report:?}"
    );
}

fn copies(d: &TestCloudDevice) -> Vec<Vec<u8>> {
    let index = ensure_game_sets(&d.data_dir, &d.game.id, None).unwrap();
    let mut all = Vec::new();
    for id in index.set_ids {
        let meta = load_set_meta(&d.data_dir, &id).unwrap();
        let head = load_revision(&d.data_dir, &id, meta.head_rev.as_deref().unwrap()).unwrap();
        let sha = &head.groups[0].files[0].sha256;
        all.push(CasStore::new(&d.data_dir).get_blob(sha).unwrap());
    }
    all.sort();
    all
}

fn direct(client: &TestCloudDevice, host: &TestCloudDevice, server: &LanServerHandle) {
    let address = format!("127.0.0.1:{}", server.port());
    let id = save_sync::load_or_create_device_identity(&host.data_dir).unwrap();
    let t = LanPeerTransport::connect(
        &client.data_dir,
        &address,
        Some(&id.device_id),
        Duration::from_secs(3),
    )
    .unwrap();
    let report =
        save_sync::sync_game_core(&client.game, &client.roots(), &NoopRegistryIo, &t, &|| {
            false
        })
        .unwrap();
    assert_eq!(
        report.disposition(),
        ReportDisposition::Confirmed,
        "{report:?}"
    );
}

struct Federation {
    server: LanServerHandle,
    _dav: MockHttpServer,
    pc: TestCloudDevice,
    lan: TestCloudDevice,
    hosted: TestCloudDevice,
    folder: TestCloudDevice,
    web: TestCloudDevice,
    directory: PathBuf,
}

fn federation() -> Federation {
    let pc = TestCloudDevice::new("bridge", "Windows", "v944");
    let lan = TestCloudDevice::new("direct", "Phone", "v944");
    let hosted = TestCloudDevice::new("hosted", "Phone", "v944");
    let folder = TestCloudDevice::new("folder", "Tablet", "v944");
    let web = TestCloudDevice::new("dav", "Mac", "v944");
    let game = pc.game.clone();
    let server = LanServerHandle::start(
        pc.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    hub::pair(&pc.data_dir, &server, &lan);
    let (peer, client) = hub::pair(&pc.data_dir, &server, &hosted);
    sync_lan::set_hub_access(&pc.data_dir, &client, true).unwrap();
    let directory = pc.root.join("nas");
    fs::create_dir(&directory).unwrap();
    let hub_input = |peer| CloudConfigureInput {
        backend: CloudBackendConfig::Hub { peer },
        passphrase: Some("hosted fixture".into()),
        ..files::input(&directory)
    };
    let dav = MockHttpServer::start(MockKind::WebDav);
    let dav_input = || CloudConfigureInput {
        backend: CloudBackendConfig::WebDav {
            url: format!("http://127.0.0.1:{}/dav/hitode", dav.port),
            username: "fixture".into(),
            allow_insecure_http: true,
        },
        webdav_password: Some("test password".into()),
        passphrase: Some("webdav fixture".into()),
        ..files::input(&directory)
    };
    configure_cloud(&pc.data_dir, hub_input(String::new())).unwrap();
    profiles::configure(&pc.data_dir, None, files::input(&directory)).unwrap();
    profiles::configure(&pc.data_dir, None, dav_input()).unwrap();
    configure_cloud(&hosted.data_dir, hub_input(peer)).unwrap();
    configure_cloud(&folder.data_dir, files::input(&directory)).unwrap();
    configure_cloud(&web.data_dir, dav_input()).unwrap();

    Federation {
        server,
        _dav: dav,
        pc,
        lan,
        hosted,
        folder,
        web,
        directory,
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn one_decision_preserves_every_branch_across_lan_hosted_folder_and_webdav() {
    let Federation {
        server,
        _dav,
        pc,
        lan,
        hosted,
        folder,
        web,
        ..
    } = federation();
    lan.write_save(SLOT, b"direct");
    direct(&lan, &pc, &server);
    pc.write_save(SLOT, b"desktop");
    for (d, bytes) in [(&hosted, "hosted"), (&folder, "folder"), (&web, "remote")] {
        d.write_save(SLOT, bytes.as_bytes());
        synced(d);
    }
    assert_eq!(pc.read_save(SLOT), b"desktop");
    let branches = |expected| {
        let report = files::run(&pc).unwrap();
        let [SetSyncOutcome::Conflict(conflict)] = report.outcomes.as_slice() else {
            panic!("one conflict expected: {report:?}");
        };
        assert_eq!(conflict.remote_branches.len(), expected, "{conflict:?}");
        assert_eq!(pc.read_save(SLOT), b"desktop");
        conflict.clone()
    };
    sync_lan::set_lan_enabled(&pc.data_dir, false).unwrap();
    branches(3);
    sync_lan::set_lan_enabled(&pc.data_dir, true).unwrap();
    let conflict = branches(4);
    assert_eq!(list_pending_cloud(&pc.data_dir)[0].reason, "conflict");
    let group = build_active_cloud_transport(
        &pc.data_dir,
        Duration::from_secs(3),
        Duration::from_secs(10),
    )
    .unwrap();
    group
        .resolve(|transport| {
            save_sync::resolve_conflict_core(
                &pc.game,
                &conflict,
                &ConflictResolution::KeepBoth {
                    launch_side: ConflictSide::Local,
                    remote_rev_id: None,
                    fork_set_name: None,
                },
                &pc.roots(),
                &NoopRegistryIo,
                transport,
                &|| false,
            )
        })
        .unwrap();
    let expected =
        ["desktop", "direct", "folder", "hosted", "remote"].map(|v| v.as_bytes().to_vec());
    assert_eq!(copies(&pc), expected);
    for _ in 0..3 {
        synced(&pc);
        assert!(list_pending_cloud(&pc.data_dir).is_empty());
        direct(&lan, &pc, &server);
        for d in [&web, &folder, &hosted] {
            synced(d);
        }
        for d in [&pc, &hosted, &folder, &web, &lan] {
            assert_eq!(d.read_save(SLOT), b"desktop");
            assert_eq!(copies(d), expected, "{}", d.game.id);
        }
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn rotating_writers_repair_a_returning_store_without_forking_stale_devices() {
    let Federation {
        server,
        _dav,
        pc,
        lan,
        hosted,
        folder,
        web,
        directory,
    } = federation();
    let offline = pc.root.join("offline");
    pc.write_save(SLOT, b"initial");
    synced(&pc);
    direct(&lan, &pc, &server);
    for d in [&hosted, &folder, &web] {
        synced(d);
    }
    for (round, writer) in [&lan, &hosted, &web, &pc].into_iter().enumerate() {
        let before = files::data_files(&directory);
        fs::rename(&directory, &offline).unwrap();
        let slot = format!("progress {round}").into_bytes();
        writer.write_save(SLOT, &slot);
        if std::ptr::eq(writer, &lan) {
            direct(&lan, &pc, &server);
        } else if !std::ptr::eq(writer, &pc) {
            synced(writer);
        }
        let partial = files::run(&pc).unwrap();
        assert_eq!(
            partial.disposition(),
            ReportDisposition::IncompleteRetryable,
            "{partial:?}"
        );
        assert!(!list_pending_cloud(&pc.data_dir).is_empty());
        fs::rename(&offline, &directory).unwrap();
        synced(&pc);
        assert_eq!(pc.read_save(SLOT), slot);

        damage_after_receipt(&pc, &directory, before, round);
        synced(&pc);
        assert!(list_pending_cloud(&pc.data_dir).is_empty());
        let reader = TestCloudDevice::new("isolated_reader", "Tablet", "v944");
        configure_cloud(&reader.data_dir, files::input(&directory)).unwrap();
        direct(&lan, &pc, &server);
        for d in [&reader, &folder, &web, &hosted] {
            synced(d);
        }
        for d in [&reader, &folder, &web, &hosted, &pc, &lan] {
            assert_eq!(d.read_save(SLOT), slot, "round {round}: {}", d.game.id);
            assert_eq!(
                copies(d),
                std::slice::from_ref(&slot),
                "round {round}: {}",
                d.game.id
            );
        }
    }

    // Reuse the original bytes deliberately, on the device that previously
    // lagged behind. This is new progress and reuses an existing blob.
    let count = files::data_files(&directory).len();
    files::copy_slot(&folder, SLOT, b"initial");
    for d in [&folder, &pc, &web, &hosted] {
        synced(d);
    }
    direct(&lan, &pc, &server);
    for d in [&folder, &web, &hosted, &pc, &lan] {
        assert_eq!(d.read_save(SLOT), b"initial");
        assert_eq!(copies(d).len(), 1);
    }
    assert_eq!(files::data_files(&directory).len(), count);
}

// A different subset of the acknowledged publication disappears each round.
// The caller checks recovery from this store alone on a fresh installation.
fn damage_after_receipt(
    pc: &TestCloudDevice,
    directory: &Path,
    before: Vec<PathBuf>,
    round: usize,
) {
    let mut new = files::data_files(directory);
    new.retain(|path| !before.contains(path));
    assert_eq!(new.len(), 1);
    fs::write(&new[0], b"incomplete").unwrap();
    let doc = files::audit_heads(pc);
    if round & 1 != 0 {
        let rev = &doc.works["vndb:v944"]["default"].head_rev;
        fs::remove_file(directory.join("revs").join(format!("{rev}.json"))).unwrap();
    }
    if round & 2 != 0 {
        fs::remove_file(
            directory
                .join("devices")
                .join(doc.device_id)
                .join("heads.json"),
        )
        .unwrap();
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn audit_synthetic_windows_hub_after_migration_and_stale_choice() {
    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let e = entry.unwrap();
            let dest = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_tree(&e.path(), &dest);
            } else {
                fs::copy(e.path(), dest).unwrap();
            }
        }
    }
    let pc = TestCloudDevice::new("audit_host6", "Windows", "v4406");
    let phone = TestCloudDevice::new("audit_player6", "Phone", "v4406");
    let other = TestCloudDevice::new("audit_player6", "New phone", "v4406");
    let game = pc.game.clone();
    let server = LanServerHandle::start(
        pc.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    let (host, client) = hub::pair(&pc.data_dir, &server, &phone);
    sync_lan::set_hub_access(&pc.data_dir, &client, true).unwrap();
    let cfg = |peer| CloudConfigureInput {
        backend: CloudBackendConfig::Hub { peer },
        ..files::input(&pc.root)
    };
    configure_cloud(&pc.data_dir, cfg(String::new())).unwrap();
    configure_cloud(&phone.data_dir, cfg(host)).unwrap();
    pc.write_save(SLOT, b"shared base");
    synced(&pc);
    synced(&phone);
    assert_eq!(phone.read_save(SLOT), b"shared base");
    fs::rename(&other.data_dir, other.root.join("unused")).unwrap();
    copy_tree(&phone.data_dir, &other.data_dir);
    copy_tree(&phone.game_dir, &other.game_dir);
    other.write_save(SLOT, b"new phone chosen chapter");
    phone.write_save(SLOT, b"old phone chapter 1");
    synced(&phone);
    let first = files::run(&other).unwrap();
    let [SetSyncOutcome::Conflict(c)] = first.outcomes.as_slice() else {
        panic!("not a conflict: {first:?}")
    };
    phone.write_save(SLOT, b"old phone chapter 2");
    synced(&phone);
    let group = build_active_cloud_transport(
        &other.data_dir,
        Duration::from_secs(3),
        Duration::from_secs(10),
    )
    .unwrap();
    let result = group.resolve(|t| {
        save_sync::resolve_conflict_core(
            &other.game,
            c,
            &ConflictResolution::KeepLocal,
            &other.roots(),
            &NoopRegistryIo,
            t,
            &|| false,
        )
    });
    assert!(result.unwrap_err().contains("stale"));
    assert_eq!(
        files::run(&other).unwrap().disposition(),
        ReportDisposition::NeedsResolution
    );
    assert_eq!(other.read_save(SLOT), b"new phone chosen chapter");
    assert_eq!(pc.read_save(SLOT), b"shared base");
    synced(&pc);
    assert_eq!(pc.read_save(SLOT), b"old phone chapter 2");
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn audit_pollution_host_heals_damaged_inbox_from_separate_encrypted_copy() {
    let pc = TestCloudDevice::new("repair_host", "Windows", "v4511");
    let phone = TestCloudDevice::new("repair_phone", "Phone", "v4511");
    let tablet = TestCloudDevice::new("repair_tablet", "Tablet", "v4511");
    let game = pc.game.clone();
    let server = LanServerHandle::start(
        pc.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    let (host, client) = hub::pair(&pc.data_dir, &server, &phone);
    let (_, viewer) = hub::pair(&pc.data_dir, &server, &tablet);
    sync_lan::set_hub_access(&pc.data_dir, &client, true).unwrap();
    sync_lan::set_hub_access(&pc.data_dir, &viewer, true).unwrap();
    let cfg = |peer| CloudConfigureInput {
        backend: CloudBackendConfig::Hub { peer },
        ..files::input(&pc.root)
    };
    configure_cloud(&pc.data_dir, cfg(String::new())).unwrap();
    configure_cloud(&phone.data_dir, cfg(host.clone())).unwrap();
    configure_cloud(&tablet.data_dir, cfg(host)).unwrap();
    phone.write_save(SLOT, b"phone revision");
    direct(&phone, &pc, &server);
    let file = files::audit_data_file(&pc.data_dir.join("save-store"));
    let original = fs::read(&file).unwrap();
    fs::write(&file, &original[..2]).unwrap();
    let initial = files::run(&pc).unwrap();
    assert_ne!(initial.disposition(), ReportDisposition::Confirmed);
    assert!(!pc.game_dir.join("savedata").join(SLOT).exists());
    assert!(!list_pending_cloud(&pc.data_dir).is_empty());
    // Only the undamaged peer publishes. Hosting must leave local saves alone.
    synced(&phone);
    synced(&tablet);
    assert_eq!(tablet.read_save(SLOT), b"phone revision");
    assert!(!pc.game_dir.join("savedata").join(SLOT).exists());
    synced(&pc);
    assert_eq!(pc.read_save(SLOT), b"phone revision");
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(list_pending_cloud(&pc.data_dir).is_empty());
}

// spec: HOST-SAVE-9, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn audit_synthetic_passive_bridge_does_not_wake() {
    let pc = TestCloudDevice::new("passive_pc", "Windows", "v4407");
    let phone = TestCloudDevice::new("passive_phone", "Phone", "v4407");
    let tablet = TestCloudDevice::new("passive_tablet", "Tablet", "v4407");
    let game = pc.game.clone();
    let server = LanServerHandle::start(
        pc.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    let _ = hub::pair(&pc.data_dir, &server, &phone);
    let (host, client) = hub::pair(&pc.data_dir, &server, &tablet);
    sync_lan::set_hub_access(&pc.data_dir, &client, true).unwrap();
    let cfg = |peer| CloudConfigureInput {
        backend: CloudBackendConfig::Hub { peer },
        ..files::input(&pc.root)
    };
    configure_cloud(&pc.data_dir, cfg(String::new())).unwrap();
    configure_cloud(&tablet.data_dir, cfg(host)).unwrap();
    pc.write_save(SLOT, b"base");
    synced(&pc);
    direct(&phone, &pc, &server);
    phone.write_save(SLOT, b"phone progress");
    direct(&phone, &pc, &server);
    assert!(sync_lan::has_inbox_heads(&pc.data_dir));
    let queued = list_pending_cloud(&pc.data_dir);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].game_id, pc.game.id);
    assert_eq!(queued[0].reason, "offline");
    // Receiving a save neither runs a game nor edits the hosted repository.
    assert_eq!(pc.read_save(SLOT), b"base");
    synced(&tablet);
    assert_eq!(tablet.read_save(SLOT), b"base");
    direct(&phone, &pc, &server);
    assert_eq!(list_pending_cloud(&pc.data_dir), queued);
    // The regular worker takes its turn after the phone goes offline.
    synced(&pc);
    assert!(list_pending_cloud(&pc.data_dir).is_empty());
    synced(&tablet);
    assert_eq!(pc.read_save(SLOT), b"phone progress");
    assert_eq!(tablet.read_save(SLOT), b"phone progress");

    let mut manual = cfg(String::new());
    manual.auto_sync_on_exit = false;
    configure_cloud(&pc.data_dir, manual).unwrap();
    phone.write_save(SLOT, b"manual only");
    direct(&phone, &pc, &server);
    assert!(list_pending_cloud(&pc.data_dir).is_empty());
    assert_eq!(pc.read_save(SLOT), b"phone progress");
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn audit_synthetic_lan_conflict_when_inbox_copy_is_incomplete() {
    let pc = TestCloudDevice::new("audit_launch_pc", "PC", "v4403");
    let phone = TestCloudDevice::new("audit_launch_phone", "Phone", "v4403");
    let game = phone.game.clone();
    let server = LanServerHandle::start(
        phone.data_dir.clone(),
        Arc::new(move |_| vec![game.clone()]),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap();
    hub::pair(&phone.data_dir, &server, &pc);
    let a = pc.root.join("repo");
    fs::create_dir(&a).unwrap();
    configure_cloud(&pc.data_dir, files::input(&a)).unwrap();
    pc.write_save(SLOT, b"pc local chapter");
    synced(&pc);
    phone.write_save(SLOT, b"phone latest chapter");
    save_sync::capture_active_head_after_run(
        &phone.data_dir,
        &phone.drive_c,
        &phone.game,
        &NoopRegistryIo,
    );
    let root = phone.data_dir.join("save-store").join("blobs");
    let folder = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    let blob = fs::read_dir(folder)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let off = phone.root.join("unavailable");
    fs::rename(&blob, &off).unwrap();
    let check = || {
        sync_lan::sync_game_over_lan(
            &pc.game,
            &pc.roots(),
            &NoopRegistryIo,
            &|| false,
            Duration::from_secs(3),
            Duration::ZERO,
        )
        .unwrap()
        .report
    };
    let lan = check();
    let peer = save_sync::load_or_create_device_identity(&phone.data_dir).unwrap();
    let inbox = pc
        .data_dir
        .join("saves-sync/lan-inbox")
        .join(peer.device_id);
    assert!(!inbox.join("heads.json").exists());
    assert!(inbox.join("observed.json").is_file());
    let repo = files::run(&pc).unwrap();
    fs::rename(&off, &blob).unwrap();
    let retry = check();
    let retry_repo = files::run(&pc).unwrap();
    assert!(inbox.join("heads.json").is_file());
    assert!(!inbox.join("observed.json").exists());
    assert_eq!(retry.disposition(), ReportDisposition::NeedsResolution);
    assert_eq!(retry_repo.disposition(), ReportDisposition::NeedsResolution);
    assert_eq!(pc.read_save(SLOT), b"pc local chapter");
    assert_eq!(lan.disposition(), ReportDisposition::NeedsResolution);
    assert_eq!(repo.disposition(), ReportDisposition::NeedsResolution);
}

// spec: HOST-SAVE-11
#[test]
fn a_lan_deletion_reaches_all_stores_after_the_sender_goes_offline() {
    use files::deletion::{audit_play_side, audit_side};
    let Federation {
        server,
        _dav,
        pc,
        lan,
        hosted,
        folder,
        web,
        ..
    } = federation();
    pc.write_save(SLOT, b"main");
    synced(&pc);
    audit_play_side(&pc, b"side");
    synced(&pc);
    for d in [&hosted, &folder, &web] {
        synced(d);
        assert!(audit_side(d).is_some());
    }
    direct(&lan, &pc, &server);
    let side = audit_side(&lan).unwrap();
    crate::save_sets::delete_save_set_core(&lan.data_dir, &lan.game.id, &side.set_id).unwrap();
    direct(&lan, &pc, &server);
    assert!(audit_side(&pc).is_some());
    for d in [&pc, &hosted, &web, &folder] {
        synced(d);
        assert!(audit_side(d).is_none(), "{}", d.game.id);
        assert_eq!(d.read_save(SLOT), b"main");
    }
}
