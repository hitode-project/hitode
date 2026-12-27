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

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11, HOST-SAVE-20, HOST-SAVE-22
#[test]
fn one_decision_preserves_every_branch_across_lan_hosted_folder_and_webdav() {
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
