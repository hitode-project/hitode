//! A TCP host with no installed games. Phone and tablet never communicate.
use super::*;
use crate::sync_cloud::hub::HubStore;
use crate::sync_lan::{self, LanPeerTransport, LanServerHandle};
use std::net::Ipv4Addr;

fn listen(host: &Path) -> LanServerHandle {
    LanServerHandle::start(
        host.to_owned(),
        Arc::new(|_| panic!("repository access consulted the installed library")),
        Ipv4Addr::LOCALHOST.into(),
        false,
    )
    .unwrap()
}

pub(super) fn pair(
    host: &Path,
    server: &LanServerHandle,
    client: &TestCloudDevice,
) -> (String, String) {
    let pairing = server.start_pairing(host, Duration::from_secs(60)).unwrap();
    let address = format!("127.0.0.1:{}", server.port());
    let peer = sync_lan::pair_with_peer(
        &client.data_dir,
        &address,
        &pairing.code,
        Duration::from_secs(2),
    )
    .unwrap();
    let id = save_sync::load_or_create_device_identity(&client.data_dir)
        .unwrap()
        .device_id;
    (peer.device_id, id)
}

fn open(client: &TestCloudDevice, peer: &str) -> RepositoryTransport {
    RepositoryTransport::new(
        Box::new(HubStore::new(&client.data_dir, peer).unwrap()),
        None,
        None,
        true,
        Some("synthetic sync fixture".into()),
    )
    .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS)
}

fn sync(client: &TestCloudDevice, transport: &RepositoryTransport) {
    save_sync::sync_game_core(
        &client.game,
        &client.roots(),
        &NoopRegistryIo,
        transport,
        &|| false,
    )
    .unwrap();
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-20
#[test]
fn disconnected_devices_exchange_saves_through_a_restarted_empty_host() {
    let phone = TestCloudDevice::new("hub_phone", "Phone", "v611");
    let tablet = TestCloudDevice::new("hub_tablet", "Tablet", "v611");
    let host = phone.root.join("desktop");
    fs::create_dir_all(&host).unwrap();
    save_sync::rename_device_identity(&host, "Desktop").unwrap();
    let server = listen(&host);
    let (desktop, a) = pair(&host, &server, &phone);
    sync_lan::set_hub_access(&host, &a, true).unwrap();
    let first = open(&phone, &desktop);
    first.store.probe_auth_readonly().unwrap();
    assert!(
        !save_sync::sync_dir(&host)
            .join("hosted-repository")
            .exists()
    );
    phone.write_save("slot.sav", b"chapter 1");
    sync(&phone, &first);
    let repo = first.ensure_existing_repo().unwrap();
    assert!(repo.encryption.is_some());
    drop(first);
    drop(server);

    let server = listen(&host);
    let (desktop, b) = pair(&host, &server, &tablet);
    sync_lan::set_hub_access(&host, &b, true).unwrap();
    let second = open(&tablet, &desktop);
    assert_eq!(second.ensure_existing_repo().unwrap().repo_id, repo.repo_id);
    sync(&tablet, &second);
    assert_eq!(tablet.read_save("slot.sav"), b"chapter 1");
    tablet.write_save("slot.sav", b"chapter 2");
    sync(&tablet, &second);
    drop(second);

    // The phone discovers the new listener port. Its original grant survives.
    let (desktop, _) = pair(&host, &server, &phone);
    let last = open(&phone, &desktop);
    sync(&phone, &last);
    assert_eq!(phone.read_save("slot.sav"), b"chapter 2");
    assert!(!sync_lan::has_inbox_heads(&host));
    assert!(!host.join("save-store").exists());
}

// spec: HOST-SAVE-9, HOST-SAVE-20
#[test]
fn a_hub_grant_is_separate_revocable_and_scoped_on_every_request() {
    let phone = TestCloudDevice::new("hub_scope", "Phone", "v612");
    let host = phone.root.join("desktop");
    fs::create_dir_all(&host).unwrap();
    let server = listen(&host);
    let (desktop, id) = pair(&host, &server, &phone);
    let peer = open(&phone, &desktop);
    let store = &peer.store;
    assert!(store.probe_auth_readonly().is_err());
    assert!(sync_lan::set_hub_access(&host, "unknown", true).is_err());
    sync_lan::set_hub_access(&host, &id, true).unwrap();
    store.probe_auth_readonly().unwrap();
    assert!(
        store
            .put_if("repo.json", b"{}", "application/json", Condition::Absent)
            .is_err()
    );
    peer.ensure_repo().unwrap();
    assert!(store.get("../lan-peers-v2.json", None, 128).is_err());
    let own = format!("devices/{id}/heads.json");
    let other = format!("devices/{desktop}/heads.json");
    let mut envelope = vec![0; 64];
    envelope[..4].copy_from_slice(ENVELOPE_MAGIC);
    let create = |key: &str, data: &[u8]| store.put_if(key, data, "", Condition::Absent);
    assert!(create(&other, &envelope).is_err());
    assert!(create(&own, b"plaintext").is_err());
    assert!(matches!(
        create(&own, &envelope),
        Ok(ConditionalPut::Written(_))
    ));
    assert!(matches!(
        create(&own, &envelope),
        Ok(ConditionalPut::PreconditionFailed)
    ));
    assert!(matches!(
        store.put_if(&own, &envelope, "", Condition::Tag("stale")),
        Ok(ConditionalPut::PreconditionFailed)
    ));
    sync_lan::set_hub_access(&host, &id, false).unwrap();
    assert!(store.probe_auth_readonly().is_err());
    assert!(store.get(&own, None, 128).is_err());
    let address = format!("127.0.0.1:{}", server.port());
    let direct = LanPeerTransport::connect(
        &phone.data_dir,
        &address,
        Some(&desktop),
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(direct.companion_access(), (false, false, false));
    assert_eq!(direct.list_devices().unwrap(), [desktop]);
    sync_lan::set_hub_access(&host, &id, true).unwrap();
    assert_eq!(direct.companion_access(), (true, false, false));
    sync_lan::remove_trusted_peer(&host, &id).unwrap();
    assert_eq!(direct.companion_access(), (false, false, false));
    assert!(store.probe_auth_readonly().is_err());
    let (desktop, _) = pair(&host, &server, &phone);
    assert!(open(&phone, &desktop).store.probe_auth_readonly().is_err());
}
