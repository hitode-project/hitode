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

fn snapshot(device: &TestPeerEnv) -> DeviceHeadsDoc {
    save_sync::build_local_device_heads_doc(&device.data_dir, std::slice::from_ref(&device.game))
        .unwrap()
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn lan_late_peer_keeps_its_pending_save_until_conflict_is_settled() {
    let player = TestPeerEnv::new("late_player", "Laptop", "v914");
    let online = TestPeerEnv::new("late_online", "Phone", "v914");
    let late = TestPeerEnv::new("late_offline", "Phone", "v914");
    let first = listen(&online);
    let second = listen(&late);
    pair(&player, &online, &first);
    pair(&player, &late, &second);
    play(&player, "start");
    assert_eq!(sync(&player).synced_peers.len(), 2);
    for device in [&online, &late] {
        sync(device);
        assert_eq!(device.read_save(SLOT), b"start");
    }

    drop(second);
    let ids = [snapshot(&online).device_id, snapshot(&late).device_id];
    let pending = || list_pending_lan(&player.data_dir);
    for save in ["first", "latest"] {
        play(&player, save);
        mark_pending_lan(&player.data_dir, &player.game.id, &ids);
        let result = sync(&player);
        assert_eq!(result.synced_peers.len(), 1);
        assert_eq!(result.unreachable_peers.len(), 1);
        assert_eq!(pending()[0].peer_ids, ids[1..]);
    }
    sync(&online);
    assert_eq!(online.read_save(SLOT), b"latest");

    // The offline phone advanced independently. Rediscover it on a new port
    // without pairing again. A completed handshake is not a save receipt.
    play(&late, "away");
    let second = listen(&late);
    let address = format!("127.0.0.1:{}", second.port());
    touch_peer_seen(&player.data_dir, &ids[1], "Phone", Some(&address));
    let blocked = sync(&player);
    let [SetSyncOutcome::Conflict(conflict)] = blocked.report.outcomes.as_slice() else {
        panic!("expected late conflict, got {:?}", blocked.report.outcomes);
    };
    assert_eq!(pending()[0].peer_ids, ids[1..]);
    assert_eq!(conflict.remote_branches.len(), 1);
    assert_eq!(conflict.remote_branches[0].device_id, ids[1]);
    resolve_conflict_over_lan(
        &player.game,
        conflict,
        &ConflictResolution::UseRemote { rev_id: None },
        &player.roots(),
        &NoopRegistryIo,
        &|| false,
    )
    .unwrap();
    assert!(!report_has_blocker(&sync(&player).report));
    assert!(pending().is_empty());
    for device in [&online, &late, &player] {
        assert!(!report_has_blocker(&sync(device).report));
        assert_eq!(device.read_save(SLOT), b"away");
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn lan_concurrent_retries_preserve_all_branches_for_one_offline_choice() {
    const WORK: &str = "vndb:v913";
    let receiver = TestPeerEnv::new("retry_receiver", "Laptop", "v913");
    let server = listen(&receiver);
    let address = format!("127.0.0.1:{}", server.port());
    let peers = ["Phone", "Phone", "Tablet"].map(|name| TestPeerEnv::new("retry", name, "v913"));
    let mut branches = Vec::new();
    for (index, sender) in peers.iter().enumerate() {
        pair(sender, &receiver, &server);
        play(sender, &format!("before {index}"));
        let sent = sync(sender);
        assert!(sent.report.head_published);
        let sender_id = snapshot(sender).device_id;
        let old = load_inbox_heads(&receiver.data_dir, &sender_id).unwrap();
        play(sender, &format!("route {index}"));
        let new = snapshot(sender);
        assert!(new.seq > old.seq);
        let head = &new.works[WORK][DEFAULT_SET_NAME];
        let revision = save_sync::load_local_remote_revision(
            &sender.data_dir,
            std::slice::from_ref(&sender.game),
            &head.head_rev,
        )
        .unwrap();
        branches.push((old, new, revision));
    }

    // Independent TCP sessions can overlap even though in-process sync_game_core
    // calls serialize. Disconnect after sending the revision but before its head.
    let start = std::sync::Barrier::new(peers.len());
    thread::scope(|scope| {
        let (start, address, receiver) = (&start, address.as_str(), &receiver);
        for (sender, (old, new, revision)) in peers.iter().zip(&branches) {
            scope.spawn(move || {
                start.wait();
                let connect = || {
                    LanPeerTransport::connect(
                        &sender.data_dir,
                        address,
                        None,
                        Duration::from_secs(5),
                    )
                    .unwrap()
                };
                let first = connect();
                let cas = CasStore::new(&sender.data_dir);
                let blob = &revision.groups[0].files[0].sha256;
                first
                    .put_blob(blob, &cas.get_raw_blob(blob).unwrap())
                    .unwrap();
                first.put_revision(revision).unwrap();
                drop(first);
                let received = || load_inbox_heads(&receiver.data_dir, &new.device_id).unwrap();
                assert_eq!(received().seq, old.seq);

                let retry = connect();
                assert!(
                    retry
                        .existing_blobs(std::slice::from_ref(blob))
                        .unwrap()
                        .contains(blob)
                );
                retry.put_revision(revision).unwrap();
                for doc in [new, new, old] {
                    let receipt = retry.put_device_heads(doc, Seen::Untagged);
                    assert_eq!(receipt.is_ok(), doc.seq == new.seq);
                    let after = received();
                    assert_eq!(after.seq, new.seq);
                    assert_eq!(
                        after.works[WORK][DEFAULT_SET_NAME].head_rev,
                        revision.rev_id
                    );
                }
            });
        }
    });

    // Only the receiver listens. All three senders have gone offline and even
    // aggressive garbage collection must leave each acknowledged save usable.
    assert_eq!(inbox_docs(&receiver.data_dir).len(), peers.len());
    assert!(!receiver.game_dir.join("savedata").join(SLOT).exists());
    prune_and_gc(&receiver.data_dir, None, Duration::ZERO).unwrap();
    let summary = sync(&receiver);
    let [SetSyncOutcome::Conflict(conflict)] = summary.report.outcomes.as_slice() else {
        panic!("expected one conflict, got {:?}", summary.report.outcomes);
    };
    assert_eq!(conflict.kind, ConflictKind::RemoteDivergence);
    assert_eq!(conflict.remote_branches.len(), peers.len());
    let resolved = resolve_conflict_over_lan(
        &receiver.game,
        conflict,
        &ConflictResolution::KeepAllRemote {
            launch_rev_id: branches[1].2.rev_id.clone(),
            fork_set_names: BTreeMap::new(),
        },
        &receiver.roots(),
        &NoopRegistryIo,
        &|| false,
    )
    .unwrap();
    assert_eq!(resolved.fork_set_ids.len(), peers.len() - 1);

    // Two rounds exercise both first delivery and retries of the same merge.
    let expected: BTreeSet<_> = branches
        .iter()
        .map(|(_, _, rev)| rev.content_digest.clone())
        .collect();
    for _ in 0..2 {
        for device in std::iter::once(&receiver).chain(&peers) {
            let report = sync(device).report;
            assert!(!report_has_blocker(&report), "{report:?}");
            assert_eq!(device.read_save(SLOT), b"route 1");
            let doc = snapshot(device);
            let sets = &doc.works[WORK];
            assert_eq!(sets.len(), peers.len());
            let actual: BTreeSet<_> = sets.values().map(|s| s.content_digest.clone()).collect();
            assert_eq!(actual, expected);
        }
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn lan_bridge_keeps_an_offline_recipient_pending_after_a_pull() {
    let bridge = TestPeerEnv::new("relay", "Desktop", "v918");
    let phone = TestPeerEnv::new("source", "Phone", "v918");
    let tablet = TestPeerEnv::new("absent", "Phone", "v918");
    let offline = listen(&tablet);
    let source = listen(&phone);
    pair(&bridge, &tablet, &offline);
    pair(&bridge, &phone, &source);
    drop(offline);
    play(&phone, "new progress");
    let pulled = sync(&bridge);
    assert!(pulled.report.has_adopted_remote());
    let recipient = snapshot(&tablet).device_id;
    let pending = || list_pending_lan(&bridge.data_dir);
    assert_eq!(pending()[0].peer_ids, std::slice::from_ref(&recipient));
    drop(source);
    let back = listen(&tablet);
    let address = format!("127.0.0.1:{}", back.port());
    touch_peer_seen(&bridge.data_dir, &recipient, "Phone", Some(&address));
    assert_eq!(sync(&bridge).synced_peers.len(), 1);
    assert!(pending().is_empty());
    sync(&tablet);
    assert_eq!(tablet.read_save(SLOT), b"new progress");
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn audit_synthetic_sender_restore_gets_false_ack() {
    let pc = TestPeerEnv::new("audit_pc5", "PC", "v4405");
    let phone = TestPeerEnv::new("audit_phone5", "Phone", "v4405");
    let server = listen(&pc);
    pair(&phone, &pc, &server);
    let recipient = snapshot(&pc).device_id;
    play(&phone, "initial");
    let ident = snapshot(&phone).device_id;
    let state = save_sync::sync_dir(&phone.data_dir).join("state.json");
    let previous = std::fs::read(&state).unwrap();
    for n in 0..4 {
        play(&phone, &format!("before {n}"));
        let _ = sync(&phone);
    }
    let old_head = load_inbox_heads(&pc.data_dir, &ident).unwrap();
    std::fs::write(&state, previous).unwrap();
    play(&phone, "last chapter");
    mark_pending_lan(&phone.data_dir, &phone.game.id, &[recipient]);
    let sent = sync(&phone);
    let remote = load_inbox_heads(&pc.data_dir, &ident).unwrap();
    let current = snapshot(&phone);
    assert!(current.seq < old_head.seq);
    assert_eq!(remote, old_head);
    assert!(!list_pending_lan(&phone.data_dir).is_empty());
    assert!(sent.synced_peers.is_empty());
    assert_eq!(
        sent.report.disposition(),
        save_sync::ReportDisposition::IncompleteRetryable
    );
    assert_eq!(phone.read_save(SLOT), b"last chapter");
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn inbox_retries_fill_gaps_but_cannot_change_a_known_head_at_the_same_sequence() {
    let receiver = TestPeerEnv::new("partial_recv", "Desktop", "v4450");
    let sender = TestPeerEnv::new("partial_send", "Tablet", "v4450");
    play(&sender, "chapter");
    let base = snapshot(&sender);
    let id = &base.device_id;
    let save = || load_inbox_heads(&receiver.data_dir, id).unwrap();
    let write = |doc: &DeviceHeadsDoc, full| store_inbox_heads(&receiver.data_dir, id, doc, full);
    write(&base, true).unwrap();
    let mut retry = base.clone();
    let mut extra = retry.works["vndb:v4450"]["default"].clone();
    extra.sync_set_id = "side".into();
    retry
        .works
        .get_mut("vndb:v4450")
        .unwrap()
        .insert("side".into(), extra);
    write(&retry, false).unwrap();
    write(&base, true).unwrap();
    assert_eq!(save().works, retry.works);
    for full in [true, false] {
        let mut changed = retry.clone();
        let head = changed
            .works
            .get_mut("vndb:v4450")
            .unwrap()
            .get_mut("side")
            .unwrap();
        head.content_digest = "0".repeat(64);
        assert!(write(&changed, full).is_err());
        let mut deleted = retry.clone();
        deleted
            .works
            .get_mut("vndb:v4450")
            .unwrap()
            .get_mut("side")
            .unwrap()
            .deleted_at = Some(1);
        assert!(write(&deleted, full).is_err());
        assert_eq!(save().works, retry.works);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-22
#[test]
fn incomplete_or_misplaced_heads_cannot_replace_an_acknowledged_save() {
    let desktop = TestPeerEnv::new("receipt", "Desktop", "v4491");
    let phone = TestPeerEnv::new("sender", "Phone", "v4491");
    let server = listen(&desktop);
    pair(&phone, &desktop, &server);
    play(&phone, "known");
    assert_eq!(sync(&phone).synced_peers.len(), 1);
    let peer = snapshot(&phone).device_id;
    let received = || load_inbox_heads(&desktop.data_dir, &peer).unwrap();
    let original = received();
    let transport = LanPeerTransport::connect(
        &phone.data_dir,
        &format!("127.0.0.1:{}", server.port()),
        None,
        Duration::from_secs(2),
    )
    .unwrap();
    let send = |doc: &DeviceHeadsDoc| transport.put_device_heads(doc, Seen::Untagged);
    for case in 0..4 {
        let mut changed = original.clone();
        changed.seq += 1;
        let sets = changed.works.get_mut("vndb:v4491").unwrap();
        let head = sets.get_mut("default").unwrap();
        match case {
            0 => head.head_rev = "rev_missing".into(),
            1 => head.content_digest = "0".repeat(64),
            2 => head.pinned_revs.push("rev_missing".into()),
            _ => {
                let wrong = sets.clone();
                changed.works.insert("vndb:v4492".into(), wrong);
            }
        }
        assert!(send(&changed).is_err());
        assert_eq!(received(), original);
    }
    play(&phone, "verified replacement");
    assert_eq!(sync(&phone).synced_peers.len(), 1);
    assert!(received().seq > original.seq);
    assert!(sync(&desktop).applied_from_inbox);
    assert_eq!(desktop.read_save(SLOT), b"verified replacement");
}

fn setup_repository(pc: &TestPeerEnv) -> PathBuf {
    use crate::sync_cloud::{self, CloudBackendConfig, CloudConfigureInput};
    let dir = pc.root.join("folder");
    fs::create_dir(&dir).unwrap();
    sync_cloud::configure_cloud(
        &pc.data_dir,
        CloudConfigureInput {
            enabled: true,
            backend: CloudBackendConfig::Directory {
                path: dir.to_string_lossy().into_owned(),
            },
            auto_sync_on_launch: true,
            auto_sync_on_exit: true,
            encrypt: true,
            passphrase: Some("synthetic prefetch fixture".into()),
            webdav_password: None,
            s3_secret_access_key: None,
            reuse_passphrase_from: None,
            clear_passphrase: false,
        },
    )
    .unwrap();
    dir
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-22
#[test]
fn prefetch_requeues_only_new_heads_and_keeps_a_pending_choice() {
    use crate::sync_cloud;

    let pc = TestPeerEnv::new("prefetch", "Desktop", "v4492");
    let phone = TestPeerEnv::new("player", "Phone", "v4492");
    let server = listen(&phone);
    pair(&pc, &phone, &server);
    let dir = setup_repository(&pc);
    let peer = snapshot(&phone).device_id;
    let t = LanPeerTransport::connect(
        &pc.data_dir,
        &format!("127.0.0.1:{}", server.port()),
        Some(&peer),
        Duration::from_secs(2),
    )
    .unwrap();
    let fetch = |transfer: prefetch::Transfer<'_>| {
        transfer
            .pull(
                &peer,
                None,
                &BTreeSet::from(["vndb:v4492".to_owned()]),
                &pc.games_provider(),
            )
            .unwrap()
    };
    let pull = || fetch(prefetch::Transfer::new(&pc.data_dir, &t)).changed;
    let queued = || sync_cloud::list_pending_cloud(&pc.data_dir);
    phone.write_save("second.sav", b"extra");
    play(&phone, "first");
    let mut limited = prefetch::Transfer::new(&pc.data_dir, &t);
    limited.bytes_left = 1;
    let partial = fetch(limited);
    assert!(partial.retry);
    assert!(partial.etag.is_none());
    assert!(queued().is_empty());
    let complete = fetch(prefetch::Transfer::new(&pc.data_dir, &t));
    assert!(!complete.retry);
    assert!(complete.etag.is_some());
    assert_eq!(complete.changed, 1);
    let initial = queued();
    assert_eq!(initial.len(), 1);
    assert_eq!(pull(), 0);
    assert_eq!(queued(), initial);
    let (dest, old) = sync_cloud::mark_pending_cloud(&pc.data_dir, &pc.game.id, "conflict", None)
        .unwrap()
        .unwrap();
    play(&phone, "second");
    assert_eq!(pull(), 1);
    sync_cloud::confirm_pending_cloud(&pc.data_dir, &pc.game.id, Some(&dest), Some(old));
    let latest = queued();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].reason, "conflict");
    assert!(latest[0].generation > old);
    assert!(!pc.game_dir.join("savedata").join(SLOT).exists());
    assert!(!dir.join("repo.json").exists());
}

// spec: HOST-SAVE-9, HOST-SAVE-11
#[test]
fn partial_prefetch_can_finish_a_changed_set_at_the_same_sequence() {
    let pc = TestPeerEnv::new("partial_pc", "Desktop", "v4480");
    let phone = TestPeerEnv::new("partial_phone", "Phone", "v4480");
    play(&phone, "base");
    let mut old = snapshot(&phone);
    let work = "vndb:v4480";
    let mut side = old.works[work][DEFAULT_SET_NAME].clone();
    side.sync_set_id = "side".into();
    old.works.get_mut(work).unwrap().insert("side".into(), side);
    let peer = &old.device_id;
    // Existing installations have an ordinary heads document on disk.
    write_json_atomic(&lan_inbox_head_path(&pc.data_dir, peer).unwrap(), &old).unwrap();
    let send = |doc: &DeviceHeadsDoc, full| store_inbox_heads(&pc.data_dir, peer, doc, full);
    let read = || load_inbox_heads(&pc.data_dir, peer).unwrap();
    let mut latest = old.clone();
    latest.seq += 1;
    for (set, head) in latest.works.get_mut(work).unwrap() {
        head.head_rev = format!("rev_{set}");
    }
    // The first page stopped before the side set's files were available.
    let mut partial = latest.clone();
    partial.works.get_mut(work).unwrap().remove("side");
    send(&partial, false).unwrap();
    assert_eq!(read().works[work]["side"], old.works[work]["side"]);
    assert!(send(&old, false).is_err());
    send(&latest, true).unwrap();
    assert_eq!(read().works, latest.works);
    let mut divergent = latest;
    divergent
        .works
        .get_mut(work)
        .unwrap()
        .get_mut("side")
        .unwrap()
        .head_rev = "another".into();
    assert!(send(&divergent, false).is_err());
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn a_push_cannot_replay_cached_receipts_for_another_game() {
    let pc = TestPeerEnv::new("games_pc", "Desktop", "v4481");
    let phone = TestPeerEnv::new("games_phone", "Phone", "v4481");
    let server = listen(&pc);
    pair(&phone, &pc, &server);
    play(&phone, "first");
    assert_eq!(sync(&phone).synced_peers.len(), 1);

    // The PC fetches progress independently, without a push from the phone.
    let peer = snapshot(&phone).device_id;
    play(&phone, "second");
    let sender = listen(&phone);
    let t = LanPeerTransport::connect(
        &pc.data_dir,
        &format!("127.0.0.1:{}", sender.port()),
        Some(&peer),
        Duration::from_secs(2),
    )
    .unwrap();
    let pulled = prefetch::Transfer::new(&pc.data_dir, &t)
        .pull(&peer, None, &BTreeSet::new(), &pc.games_provider())
        .unwrap();
    assert_eq!(pulled.changed, 1);
    let latest = snapshot(&phone).works;

    // A fresh work on the same device shares its identity and receipt cache.
    let mut other = TestPeerEnv::new("games_other", "Phone", "v4482");
    other.data_dir.clone_from(&phone.data_dir);
    let first = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
    let index =
        ensure_game_sets(&other.data_dir, &other.game.id, Some("vndb:v4482".into())).unwrap();
    let mut meta = load_set_meta(&other.data_dir, &index.active_set_id).unwrap();
    meta.profile = load_set_meta(&phone.data_dir, &first.active_set_id)
        .unwrap()
        .profile;
    save_set_meta(&other.data_dir, &meta).unwrap();
    play(&other, "different game");
    assert_eq!(sync(&other).synced_peers.len(), 1);
    let received = load_inbox_heads(&pc.data_dir, &peer).unwrap();
    assert_eq!(received.works["vndb:v4481"], latest["vndb:v4481"]);
    assert_eq!(
        received.works["vndb:v4482"],
        snapshot(&other).works["vndb:v4482"]
    );
}

// spec: HOST-SAVE-9, HOST-SAVE-22
#[test]
fn a_repeated_receipt_or_offline_restart_retries_a_failed_relay() {
    for offline in [false, true] {
        let pc = TestPeerEnv::new("queue_pc", "Desktop", "v4483");
        let phone = TestPeerEnv::new("queue_phone", "Phone", "v4483");
        let server = listen(&pc);
        pair(&phone, &pc, &server);
        let dir = setup_repository(&pc);
        let blocked = save_sync::sync_dir(&pc.data_dir).join("pending-cloud.json");
        fs::create_dir(&blocked).unwrap();
        play(&phone, "first");
        assert_eq!(sync(&phone).synced_peers.len(), 1);
        let queued = || crate::sync_cloud::list_pending_cloud(&pc.data_dir);
        assert!(queued().is_empty());
        fs::remove_dir(&blocked).unwrap();

        let peer = snapshot(&phone).device_id;
        let doc = load_inbox_heads(&pc.data_dir, &peer).unwrap();
        let cfg = load_lan_config(&pc.data_dir).unwrap();
        if offline {
            drop(server);
            drop(phone);
            relay::recover(&pc.data_dir, &cfg, &pc.games_provider(), true);
        } else {
            let transport = LanPeerTransport::connect(
                &phone.data_dir,
                &format!("127.0.0.1:{}", server.port()),
                None,
                Duration::from_secs(2),
            )
            .unwrap();
            transport.put_device_heads(&doc, Seen::Untagged).unwrap();
        }
        let expected = queued();
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].game_id, pc.game.id);
        relay::recover(&pc.data_dir, &cfg, &pc.games_provider(), true);
        assert_eq!(queued(), expected);
        assert!(!pc.game_dir.join("savedata").join(SLOT).exists());
        assert!(!dir.join("repo.json").exists());
    }
}

// spec: HOST-SAVE-9, HOST-SAVE-22
#[test]
fn partial_observations_never_hide_delivered_progress_after_a_restart() {
    let pc = TestPeerEnv::new("observed_pc", "Desktop", "v4484");
    let phone = TestPeerEnv::new("observed_phone", "Phone", "v4484");
    play(&phone, "first");
    let prior = snapshot(&phone);
    let peer = &prior.device_id;
    let observed = lan_inbox_head_path(&pc.data_dir, peer)
        .unwrap()
        .with_file_name(observation::NAME);
    play(&phone, "second");
    let delivered = snapshot(&phone);
    store_inbox_heads(&pc.data_dir, peer, &delivered, false).unwrap();
    // A previous process committed the second save before removing the observation.
    write_json_atomic(&observed, &prior).unwrap();
    let mut other = delivered.clone();
    other.seq += 1;
    let sets = other.works.remove("vndb:v4484").unwrap();
    other.works.insert("vndb:v4485".into(), sets);
    store_inbox_heads(&pc.data_dir, peer, &other, false).unwrap();
    let visible = observation::view(&pc.data_dir, peer).unwrap().unwrap();
    assert_eq!(visible.works["vndb:v4484"], delivered.works["vndb:v4484"]);
    assert_eq!(visible.works["vndb:v4485"], other.works["vndb:v4485"]);
}

// spec: HOST-SAVE-8, HOST-SAVE-9
#[test]
fn legacy_pins_never_replace_the_primary_digest_check() {
    let phone = TestPeerEnv::new("legacy_pin", "Phone", "v4486");
    play(&phone, "chapter");
    let mut doc = snapshot(&phone);
    let head = doc
        .works
        .get_mut("vndb:v4486")
        .unwrap()
        .get_mut(DEFAULT_SET_NAME)
        .unwrap();
    head.pinned_revs = vec![head.head_rev.clone(), "standalone".into()];
    assert_eq!(
        inbox::revisions(head).collect::<Vec<_>>(),
        [
            (head.head_rev.as_str(), Some(head.content_digest.as_str())),
            ("standalone", None)
        ]
    );
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-OVL-11
#[test]
fn subtitle_only_prefetch_is_available_before_the_first_save_and_after_disconnect() {
    let pc = TestPeerEnv::new("glossary_pc", "Desktop", "v4433");
    let phone = TestPeerEnv::new("glossary_phone", "Phone", "v4433");
    pc.glossary("");
    phone.glossary("花 = flower");
    let server = listen(&phone);
    pair(&pc, &phone, &server);
    let peer = snapshot(&phone).device_id;
    let transport = LanPeerTransport::connect(
        &pc.data_dir,
        &format!("127.0.0.1:{}", server.port()),
        Some(&peer),
        Duration::from_secs(2),
    )
    .unwrap();
    let fetch = |work: &str| {
        prefetch::Transfer::new(&pc.data_dir, &transport)
            .pull(
                &peer,
                None,
                &BTreeSet::from([work.to_owned()]),
                &pc.games_provider(),
            )
            .unwrap()
    };
    fetch("vndb:v9999");
    assert!(load_inbox_heads(&pc.data_dir, &peer).is_none());
    fetch("vndb:v4433");
    assert!(
        load_inbox_heads(&pc.data_dir, &peer)
            .unwrap()
            .subtitles
            .has_work("vndb:v4433")
    );
    phone.glossary("花 = bloom");
    fetch("vndb:v4433");
    drop(transport);
    drop(server);
    let inbox = LocalInboxTransport::new(pc.data_dir.clone());
    let read = || {
        save_sync::sync_game_core(&pc.game, &pc.roots(), &NoopRegistryIo, &inbox, &|| false)
            .unwrap()
    };
    let report = read();
    let shared = serde_json::to_value(&report.subtitles).unwrap();
    assert_eq!(shared[0]["vocabulary"]["en"]["terms"], "花 = bloom");
    save_sync::subtitles::store(&pc.data_dir, Default::default()).unwrap();
    assert!(read().subtitles.is_empty());
}
