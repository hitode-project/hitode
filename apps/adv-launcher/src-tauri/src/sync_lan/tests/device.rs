//! A disposable Windows library and a physically connected Android receiver.
//! Only the test binary runs on the device. Neither installed app participates.
use super::*;

fn received(report: &GameSyncReport, term: &str) {
    assert!(report.subtitles.iter().any(|item| {
        let value = serde_json::to_value(item).unwrap();
        value["vocabulary"]["en"]["terms"] == term
            && value["global"]["lang:en"]["names"] == "月 = Moon"
    }));
}

fn sync(env: &TestPeerEnv) -> GameSyncReport {
    sync_game_over_lan(
        &env.game,
        &env.roots(),
        &NoopRegistryIo,
        &|| false,
        Duration::from_secs(3),
        Duration::ZERO,
    )
    .unwrap()
    .report
}

fn sync_repository(env: &TestPeerEnv, peer: &str) -> GameSyncReport {
    let transport = crate::sync_cloud::hub::device_test_transport(&env.data_dir, peer);
    save_sync::sync_game_core(
        &env.game,
        &env.roots(),
        &NoopRegistryIo,
        &transport,
        &|| false,
    )
    .unwrap()
}

#[cfg(target_os = "android")]
// spec: HOST-NET-17, HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-20
#[test]
#[ignore = "started by windows_to_android_over_usb"]
fn android_receiver() {
    let guest = TestPeerEnv::new("usb_guest", "tablet", "v123");
    let mut input = String::new();
    std::io::stdin().read_line(&mut input).unwrap();
    let peer = pair_with_peer(&guest.data_dir, input.trim(), "", Duration::from_secs(5)).unwrap();
    let program = crate::network::hitode::tests::receive_from_windows(
        &guest.data_dir,
        peer.device_id.clone(),
    );
    fs::copy(program, guest.game_dir.join(&guest.game.exe)).unwrap();
    guest.glossary("");
    received(&sync(&guest), "花 = flower");
    assert_eq!(guest.read_save("slot.sav"), b"desktop");
    guest.write_save("slot.sav", b"tablet");
    guest.glossary("花 = blossom");
    sync(&guest);

    // A distinct revision goes only to the repository after game sharing was
    // revoked. This uses the same pairing and USB port as direct LAN sync.
    guest.write_save("slot.sav", b"repository only");
    guest.glossary("花 = bloom");
    sync_repository(&guest, &peer.device_id);
}

#[cfg(windows)]
// spec: HOST-NET-13, HOST-NET-17, HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-20
#[test]
#[ignore = "needs the matching Android test binary and one authorized USB device"]
fn windows_to_android_over_usb() {
    use crate::sharing::{
        host::publisher,
        protocol::{Access, MAX_READ},
    };
    use std::io::Write;
    use std::process::{Command, Stdio};

    struct Reverse(String);
    impl Drop for Reverse {
        fn drop(&mut self) {
            let _ = Command::new("adb")
                .args(["reverse", "--remove", &self.0])
                .status();
        }
    }
    let host = TestPeerEnv::new("usb_host", "desktop", "v123");
    fs::write(
        host.game_dir.join("game.exe"),
        crate::sharing::test_program(),
    )
    .unwrap();
    fs::write(host.game_dir.join("data.pack"), vec![37; 3 * MAX_READ + 17]).unwrap();
    host.write_save("slot.sav", b"desktop");
    host.glossary("花 = flower");
    let server = LanServerHandle::start(
        host.data_dir.clone(),
        host.games_provider(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        false,
    )
    .unwrap();
    let port = format!("tcp:{}", server.port());
    assert!(
        Command::new("adb")
            .args(["reverse", "--no-rebind", &port, &port])
            .status()
            .unwrap()
            .success()
    );
    let _reverse = Reverse(port);
    let session = server
        .start_pairing(&host.data_dir, Duration::from_secs(90))
        .unwrap();
    let fingerprint = load_or_create_signing_key(&host.data_dir)
        .unwrap()
        .fingerprint_128();
    let uri = format_pairing_uri("127.0.0.1", server.port(), &session.code, &fingerprint);
    let mut device = Command::new("adb").args([
        "shell", "-T",
        "cd /data/local/tmp/hitode-lan && TMPDIR=$PWD timeout 120 ./receiver-tests --ignored --exact sync_lan::tests::device::android_receiver --nocapture",
    ]).stdin(Stdio::piped()).spawn().unwrap();
    writeln!(device.stdin.take().unwrap(), "{uri}").unwrap();

    let publisher = publisher(&host.data_dir);
    let deadline = Instant::now() + Duration::from_secs(130);
    let mut granted: Option<String> = None;
    let mut revoked = false;
    loop {
        if let Some(status) = device.try_wait().unwrap() {
            assert!(
                status.success() && revoked,
                "receiver failed or did not finish"
            );
            break;
        }
        assert!(Instant::now() < deadline, "receiver timed out");
        if let Some(guest) = &granted {
            if !revoked && publisher.grants(guest).unwrap().iter().any(|g| !g.offered) {
                publisher.grant(guest, &host.game, None, false).unwrap();
                revoked = true;
            }
        } else if let Some(peer) = load_lan_config(&host.data_dir).unwrap().peers.pop() {
            save_sync::capture_active_head_after_run(
                &host.data_dir,
                &host.drive_c,
                &host.game,
                &NoopRegistryIo,
            );
            set_hub_access(&host.data_dir, &peer.device_id, true).unwrap();
            publisher
                .grant(&peer.device_id, &host.game, Some(Access::Download), true)
                .unwrap();
            granted = Some(peer.device_id);
        }
        thread::sleep(Duration::from_millis(100));
    }

    assert_eq!(host.read_save("slot.sav"), b"desktop");
    received(&sync(&host), "花 = blossom");
    assert_eq!(host.read_save("slot.sav"), b"tablet");

    // Android has exited. A newly paired device can still pick up the later
    // revision, without applying it to the Windows player's active save.
    let next = TestPeerEnv::new("usb_next", "next", "v123");
    fs::write(
        next.game_dir.join("game.exe"),
        crate::sharing::test_program(),
    )
    .unwrap();
    let session = server
        .start_pairing(&host.data_dir, Duration::from_secs(60))
        .unwrap();
    let peer = pair_with_peer(
        &next.data_dir,
        &format!("127.0.0.1:{}", server.port()),
        &session.code,
        Duration::from_secs(5),
    )
    .unwrap();
    let id = save_sync::load_or_create_device_identity(&next.data_dir).unwrap();
    set_hub_access(&host.data_dir, &id.device_id, true).unwrap();
    next.glossary("");
    received(&sync_repository(&next, &peer.device_id), "花 = bloom");
    assert_eq!(next.read_save("slot.sav"), b"repository only");
    assert_eq!(host.read_save("slot.sav"), b"tablet");
}
