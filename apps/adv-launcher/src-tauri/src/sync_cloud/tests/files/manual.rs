//! Files copied by the player have no sync metadata. Their contents count as
//! local progress under the tracked save directory, independent of file time.
use super::*;
use save_sync::ReportDisposition::{Confirmed, NeedsResolution};

fn devices() -> (TestCloudDevice, TestCloudDevice, TestCloudDevice) {
    let player = TestCloudDevice::new("manual_player", "PC", "v6082");
    let tablet = TestCloudDevice::new("manual_tablet", "Tablet", "v6082");
    let phone = TestCloudDevice::new("manual_phone", "Phone", "v6082");
    let one = player.root.join("one");
    let two = player.root.join("two");
    for path in [&one, &two] {
        fs::create_dir(path).unwrap();
    }
    configure_cloud(&player.data_dir, input(&one)).unwrap();
    profiles::configure(&player.data_dir, None, input(&two)).unwrap();
    configure_cloud(&tablet.data_dir, input(&one)).unwrap();
    configure_cloud(&phone.data_dir, input(&two)).unwrap();
    (player, tablet, phone)
}

fn sync(devices: &[&TestCloudDevice], expected: &[u8]) {
    for d in devices {
        let report = run(d).unwrap();
        assert_eq!(report.disposition(), Confirmed, "{report:?}");
        assert_eq!(d.read_save(AUDIT_SLOT), expected);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn manual_older_files_and_new_slots_relay_through_both_repositories() {
    let (player, tablet, phone) = devices();
    let all = [&player, &tablet, &phone];
    copy_slot(&player, AUDIT_SLOT, b"chapter1");
    sync(&all, b"chapter1");
    player.write_save(AUDIT_SLOT, b"chapter2");
    sync(&all, b"chapter2");
    // Copy the exact bytes of a superseded revision. This is a new decision.
    copy_slot(&player, AUDIT_SLOT, b"chapter1");
    sync(&all, b"chapter1");
    copy_slot(&player, "second.sav", b"bonus");
    sync(&all, b"chapter1");
    let before = audit_heads(&player).works["vndb:v6082"]["default"]
        .head_rev
        .clone();
    copy_slot(&player, AUDIT_SLOT, b"chapter1");
    sync(&all, b"chapter1");
    for d in all {
        assert_eq!(d.read_save("second.sav"), b"bonus");
    }
    assert_eq!(
        audit_heads(&player).works["vndb:v6082"]["default"].head_rev,
        before
    );
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn manual_rollback_and_independent_play_remain_two_branches() {
    let (pc, tablet, phone) = devices();
    pc.write_save(AUDIT_SLOT, b"old");
    sync(&[&pc, &tablet, &phone], b"old");
    pc.write_save(AUDIT_SLOT, b"new");
    sync(&[&pc, &tablet, &phone], b"new");
    copy_slot(&pc, AUDIT_SLOT, b"old");
    tablet.write_save(AUDIT_SLOT, b"another");
    sync(&[&tablet], b"another");
    let report = run(&pc).unwrap();
    assert_eq!(report.disposition(), NeedsResolution, "{report:?}");
    assert_eq!(pc.read_save(AUDIT_SLOT), b"old");
    assert_eq!(tablet.read_save(AUDIT_SLOT), b"another");
    let [SetSyncOutcome::Conflict(conflict)] = report.outcomes.as_slice() else {
        panic!("missing choice")
    };
    let decision = ConflictResolution::KeepBoth {
        launch_side: save_sync::ConflictSide::Local,
        remote_rev_id: None,
        fork_set_name: None,
    };
    let result = audit_open(&pc)
        .resolve(|t| {
            save_sync::resolve_conflict_core(
                &pc.game,
                conflict,
                &decision,
                &pc.roots(),
                &NoopRegistryIo,
                t,
                &|| false,
            )
        })
        .unwrap();
    assert_eq!(result.fork_set_ids.len(), 1);
    sync(&[&pc, &tablet, &phone], b"old");
    for d in [&pc, &tablet, &phone] {
        let index = ensure_game_sets(&d.data_dir, &d.game.id, None).unwrap();
        assert_eq!(index.set_ids.len(), 2);
        let fork = index
            .set_ids
            .iter()
            .find(|s| **s != index.active_set_id)
            .unwrap();
        let head = load_set_meta(&d.data_dir, fork).unwrap().head_rev.unwrap();
        let other = crate::save_sets::load_revision(&d.data_dir, fork, &head).unwrap();
        let data = crate::save_sets::CasStore::new(&d.data_dir)
            .get_blob(&other.groups[0].files[0].sha256)
            .unwrap();
        assert_eq!(data, b"another");
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn repeated_manual_restores_are_not_stale_devices_or_concurrent_progress() {
    let (pc, tablet, phone) = devices();
    pc.write_save(AUDIT_SLOT, b"start");
    sync(&[&pc, &tablet, &phone], b"start");
    let mut previous = audit_heads(&pc).works["vndb:v6082"]["default"]
        .head_rev
        .clone();
    for n in 0..6 {
        let chapter = format!("progress {n}");
        // The phone sleeps while the tablet and PC advance.
        tablet.write_save(AUDIT_SLOT, chapter.as_bytes());
        sync(&[&tablet, &pc], chapter.as_bytes());
        // A stale phone must catch up without prompting, even with a changed mtime.
        copy_slot(&phone, AUDIT_SLOT, b"start");
        sync(&[&phone], chapter.as_bytes());
        let advanced = audit_heads(&pc).works["vndb:v6082"]["default"]
            .head_rev
            .clone();
        assert_ne!(advanced, previous);
        // Identical old bytes copied over the new slot are an intentional rollback.
        copy_slot(&pc, AUDIT_SLOT, b"start");
        sync(&[&pc, &phone, &tablet], b"start");
        let restored = audit_heads(&pc).works["vndb:v6082"]["default"]
            .head_rev
            .clone();
        assert_ne!(restored, previous);
        assert_ne!(restored, advanced);
        let group = audit_open(&pc);
        group.primary().ensure_repo().unwrap();
        assert!(
            group
                .primary()
                .get_revision(&restored)
                .unwrap()
                .unwrap()
                .parent_revs
                .contains(&advanced)
        );
        previous = restored;
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn copying_another_devices_old_slot_is_new_local_progress() {
    let (pc, tablet, _phone) = devices();
    pc.write_save(AUDIT_SLOT, b"base");
    sync(&[&pc, &tablet], b"base");
    for slot in [b"chapter 1", b"chapter 2"] {
        tablet.write_save(AUDIT_SLOT, slot);
        sync(&[&tablet], slot);
    }
    // Only the tablet has ever played chapter 1.
    copy_slot(&pc, AUDIT_SLOT, b"chapter 1");
    let report = run(&pc).unwrap();
    assert_eq!(report.disposition(), NeedsResolution, "{report:?}");
    assert_eq!(pc.read_save(AUDIT_SLOT), b"chapter 1");
    assert_eq!(tablet.read_save(AUDIT_SLOT), b"chapter 2");
}
