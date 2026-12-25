//! LAN sync with several peers at a time.

use super::*;

const SLOT: &str = "slot1.sav";

fn listen(peer: &TestPeerEnv) -> LanServerHandle {
    LanServerHandle::start(
        peer.data_dir.clone(),
        peer.games_provider(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        false,
    )
    .unwrap()
}

fn pair(device: &TestPeerEnv, peer: &TestPeerEnv, server: &LanServerHandle) {
    let addr = format!("127.0.0.1:{}", server.port());
    let session = server
        .start_pairing(&peer.data_dir, Duration::from_secs(60))
        .unwrap();
    let code = &session.code;
    pair_with_peer(&device.data_dir, &addr, code, Duration::from_secs(2)).unwrap();
}

/// Plays offline: the save is on disk and recorded, and nobody has seen it.
fn play(device: &TestPeerEnv, bytes: &str) {
    device.write_save(SLOT, bytes.as_bytes());
    save_sync::capture_active_head_after_run(
        &device.data_dir,
        &device.drive_c,
        &device.game,
        &NoopRegistryIo,
    );
}

fn sync(device: &TestPeerEnv) -> LanSyncSummary {
    sync_game_over_lan(
        &device.game,
        &device.roots(),
        &NoopRegistryIo,
        &|| false,
        Duration::from_secs(2),
        Duration::ZERO,
    )
    .unwrap()
}

// spec: HOST-SAVE-11
#[test]
fn lan_one_choice_covers_every_peer() {
    let mac = TestPeerEnv::new("many_mac", "Mac", "v910");
    let peers = ["iPhone", "iPhone", "Tablet"].map(|n| TestPeerEnv::new("many_peer", n, "v910"));
    let servers = peers.each_ref().map(listen);
    for (peer, server) in peers.iter().zip(&servers) {
        pair(&mac, peer, server);
    }
    play(&mac, "mac");
    for (n, peer) in peers.iter().enumerate() {
        play(peer, &format!("peer {n}"));
    }

    let summary = sync(&mac);
    let [SetSyncOutcome::Conflict(conflict)] = summary.report.outcomes.as_slice() else {
        panic!("expected one conflict, got {:?}", summary.report.outcomes);
    };
    assert_eq!(conflict.remote_branches.len(), peers.len());
    resolve_conflict_over_lan(
        &mac.game,
        conflict,
        &ConflictResolution::KeepLocal,
        &mac.roots(),
        &NoopRegistryIo,
        &|| false,
    )
    .unwrap();
    let after = sync(&mac);
    assert!(!report_has_blocker(&after.report), "{:?}", after.report);
    for peer in &peers {
        let applied = sync(peer);
        assert!(!report_has_blocker(&applied.report), "{:?}", applied.report);
        assert_eq!(peer.read_save(SLOT), b"mac");
    }
}

// spec: HOST-SAVE-11
#[test]
fn lan_a_save_taken_from_one_peer_stays_in_the_report() {
    let mac = TestPeerEnv::new("rep_mac", "Mac", "v911");
    let peers = ["Phone", "Tablet"].map(|n| TestPeerEnv::new("rep_peer", n, "v911"));
    let servers = peers.each_ref().map(listen);
    for (peer, server) in peers.iter().zip(&servers) {
        pair(&mac, peer, server);
    }
    play(&mac, "start");
    sync(&mac);
    for peer in &peers {
        sync(peer);
    }
    play(&peers[0], "later");
    let summary = sync(&mac);
    assert_eq!(summary.synced_peers.len(), 2);
    assert_eq!(mac.read_save(SLOT), b"later");
    let outcomes = summary.report.outcomes;
    assert!(
        matches!(outcomes.as_slice(), [SetSyncOutcome::Pulled { .. }]),
        "{outcomes:?}"
    );
}

// spec: HOST-SAVE-11
#[test]
fn lan_absent_peers_do_not_hide_a_present_one() {
    let phone = TestPeerEnv::new("abs_phone", "Phone", "v912");
    let server = listen(&phone);
    let present = format!("127.0.0.1:{}", server.port());
    // A port that was just closed refuses connections.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let absent = closed.local_addr().unwrap().to_string();
    drop(closed);
    let peer = TrustedPeer {
        device_id: "dev_test".into(),
        device_name: "Phone".into(),
        platform: "android".into(),
        pubkey_b64: String::new(),
        mldsa_pubkey_b64: String::new(),
        fingerprint: String::new(),
        last_addr: None,
        paired_at: 0,
        last_seen_at: None,
    };
    let mut targets = vec![(peer.clone(), vec![absent.clone()]); 2 * MAX_PROBES];
    targets.push((peer, vec![absent, present.clone()]));
    let open = reachable_addrs(&targets, Duration::from_secs(1));
    assert_eq!(open, BTreeSet::from([present]));
}
