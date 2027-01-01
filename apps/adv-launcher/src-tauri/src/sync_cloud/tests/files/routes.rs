use super::*;
use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};

// spec: HOST-SAVE-22
#[test]
fn audit_synthetic_mixed_auth_and_outage() {
    let pc = TestCloudDevice::new("audit_pc2", "PC", "v4402");
    let other = TestCloudDevice::new("audit_phone2", "Phone", "v4402");
    let a = pc.root.join("first");
    let b = pc.root.join("second");
    let c = pc.root.join("third");
    for dir in [&a, &b, &c] {
        fs::create_dir(dir).unwrap();
    }
    configure_cloud(&other.data_dir, input(&a)).unwrap();
    other.write_save("slot.sav", b"other");
    run(&other).unwrap();
    let mut bad = input(&a);
    bad.passphrase = Some("different passphrase".to_string());
    configure_cloud(&pc.data_dir, bad).unwrap();
    profiles::configure(&pc.data_dir, None, input(&b)).unwrap();
    profiles::configure(&pc.data_dir, None, input(&c)).unwrap();
    fs::rename(&b, pc.root.join("offline")).unwrap();
    pc.write_save("slot.sav", b"pc");
    let r = run(&pc).unwrap();
    let waiting = list_pending_cloud(&pc.data_dir);
    assert_eq!(r.disposition(), IncompleteRetryable);
    assert_eq!(waiting.len(), 1);
    assert_ne!(waiting[0].reason, "auth");
    fs::rename(pc.root.join("offline"), &b).unwrap();
    assert_eq!(run(&pc).unwrap().disposition(), IncompleteRetryable);
    let fresh = TestCloudDevice::new("returning", "Returning", "v4402");
    configure_cloud(&fresh.data_dir, input(&b)).unwrap();
    assert_eq!(run(&fresh).unwrap().disposition(), Confirmed);
    assert_eq!(fresh.read_save("slot.sav"), b"pc");
    let blocked = &list_pending_cloud(&pc.data_dir)[0];
    assert_eq!(blocked.reason, "auth");
    enqueue_from_inbox(&pc.data_dir, &pc.game.id).unwrap();
    let queued = &list_pending_cloud(&pc.data_dir)[0];
    assert_eq!(queued.reason, "offline");
    assert!(queued.generation > blocked.generation);
    mark_pending_cloud(&pc.data_dir, &pc.game.id, "conflict", None).unwrap();
    enqueue_from_inbox(&pc.data_dir, &pc.game.id).unwrap();
    assert_eq!(list_pending_cloud(&pc.data_dir)[0].reason, "conflict");
    mark_pending_cloud(&fresh.data_dir, &fresh.game.id, "auth", None).unwrap();
    enqueue_from_inbox(&fresh.data_dir, &fresh.game.id).unwrap();
    assert_eq!(list_pending_cloud(&fresh.data_dir)[0].reason, "auth");
}

// spec: HOST-SAVE-12, HOST-SAVE-22
#[test]
fn audit_work_key_migration_multiple() {
    for several in [false, true] {
        let d = TestCloudDevice::new("migration", "pc", "v502");
        let dir = d.root.join("one");
        fs::create_dir(&dir).unwrap();
        configure_cloud(&d.data_dir, input(&dir)).unwrap();
        if several {
            let dir = d.root.join("two");
            fs::create_dir(&dir).unwrap();
            profiles::configure(&d.data_dir, None, input(&dir)).unwrap();
        }
        d.write_save("a.sav", b"before");
        run(&d).unwrap();
        save_sync::set_work_key_override(&d.data_dir, &d.game.id, Some("custom:next")).unwrap();
        d.write_save("a.sav", b"after");
        let report = run(&d).unwrap();
        let doc = audit_heads(&d);
        assert_eq!(report.disposition(), Confirmed);
        assert!(doc.works.contains_key("custom:next"));
        assert!(!doc.works.contains_key("vndb:v502"));
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-12, HOST-SAVE-22
#[test]
fn migration_without_new_play_reaches_an_offline_store_later() {
    let pc = TestCloudDevice::new("rename", "PC", "v4099");
    let a = pc.root.join("a");
    let b = pc.root.join("b");
    let away = pc.root.join("away");
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
    }
    configure_cloud(&pc.data_dir, input(&a)).unwrap();
    profiles::configure(&pc.data_dir, None, input(&b)).unwrap();
    pc.write_save(AUDIT_SLOT, AUDIT_VALUE);
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    let before = audit_heads(&pc).works["vndb:v4099"]["default"]
        .head_rev
        .clone();
    let set = ensure_game_sets(&pc.data_dir, &pc.game.id, None)
        .unwrap()
        .active_set_id;
    let mut pin = crate::save_sets::load_revision(&pc.data_dir, &set, &before).unwrap();
    pin.rev_id = new_random_id("manual");
    pin.kind = crate::save_sets::RevisionKind::Manual;
    pin.pinned = true;
    pin.label = Some("Before migration".into());
    crate::save_sets::save_revision(&pc.data_dir, &pin).unwrap();
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    fs::rename(&b, &away).unwrap();
    save_sync::set_work_key_override(&pc.data_dir, &pc.game.id, Some("custom:later")).unwrap();
    assert_eq!(run(&pc).unwrap().disposition(), IncompleteRetryable);
    fs::rename(&away, &b).unwrap();
    assert_eq!(run(&pc).unwrap().disposition(), Confirmed);
    let new = audit_heads(&pc).works["custom:later"]["default"]
        .head_rev
        .clone();
    assert_ne!(before, new);
    let reader = TestCloudDevice::new("fresh", "Tablet", "v4099");
    configure_cloud(&reader.data_dir, input(&b)).unwrap();
    let group = audit_open(&reader);
    let t = group.primary();
    t.ensure_repo().unwrap();
    let owner = save_sync::load_or_create_device_identity(&pc.data_dir).unwrap();
    let HeadFetchResult::Fetched { doc, .. } = t.get_device_heads(&owner.device_id, None).unwrap()
    else {
        panic!("no owner head")
    };
    assert!(!doc.works.contains_key("vndb:v4099"));
    assert_eq!(doc.works["custom:later"]["default"].head_rev, new);
    let wire = &doc.works["custom:later"]["default"].pinned_revs;
    assert_eq!(wire.len(), 1);
    assert_ne!(wire[0], pin.rev_id);
    assert_eq!(
        t.get_revision(&wire[0]).unwrap().unwrap().work_key,
        "custom:later"
    );
    assert_eq!(
        crate::save_sets::load_revision(&pc.data_dir, &set, &pin.rev_id),
        Some(pin)
    );
    assert!(
        t.get_revision(&new)
            .unwrap()
            .unwrap()
            .parent_revs
            .contains(&before)
    );
    save_sync::set_work_key_override(&reader.data_dir, &reader.game.id, Some("custom:later"))
        .unwrap();
    assert_eq!(run(&reader).unwrap().disposition(), Confirmed);
    assert_eq!(audit_live(&reader).as_deref(), Some(AUDIT_VALUE));
    let local = ensure_game_sets(&reader.data_dir, &reader.game.id, None)
        .unwrap()
        .active_set_id;
    assert!(
        crate::save_sets::list_set_revisions(&reader.data_dir, &local)
            .iter()
            .any(|r| r.pinned && r.label.as_deref() == Some("Before migration"))
    );
}
