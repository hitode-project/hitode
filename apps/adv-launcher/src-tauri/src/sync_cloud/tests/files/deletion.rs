use super::*;

fn audit_default(d: &TestCloudDevice) -> String {
    ensure_game_sets(&d.data_dir, &d.game.id, None)
        .unwrap()
        .active_set_id
}
pub(in crate::sync_cloud::tests) fn audit_side(
    d: &TestCloudDevice,
) -> Option<crate::save_sets::SaveSetMeta> {
    ensure_game_sets(&d.data_dir, &d.game.id, None)
        .unwrap()
        .set_ids
        .iter()
        .filter_map(|id| load_set_meta(&d.data_dir, id))
        .find(|m| m.name == "Side")
}
pub(in crate::sync_cloud::tests) fn audit_play_side(d: &TestCloudDevice, value: &[u8]) {
    use crate::save_sets::{create_save_set_core, switch_active_set_core};
    let old = audit_default(d);
    let side = audit_side(d).unwrap_or_else(|| {
        create_save_set_core(
            &d.data_dir,
            &d.game.id,
            load_set_meta(&d.data_dir, &old).unwrap().work_key,
            "Side".to_string(),
            Some(&old),
            None,
        )
        .unwrap()
    });
    switch_active_set_core(
        &d.game.id,
        &side.set_id,
        false,
        true,
        &d.roots(),
        &NoopRegistryIo,
    )
    .unwrap();
    d.write_save("side.sav", value);
    save_sync::capture_active_head_after_run(&d.data_dir, &d.drive_c, &d.game, &NoopRegistryIo);
    switch_active_set_core(&d.game.id, &old, false, true, &d.roots(), &NoopRegistryIo).unwrap();
}

// spec: HOST-SAVE-11, HOST-SAVE-22
#[test]
fn audit_delete_after_descendant_in_other_store() {
    audit_side_case(false, false, false);
}

// spec: HOST-SAVE-11, HOST-SAVE-22
#[test]
fn audit_pollution_delete_reversed_stores() {
    audit_side_case(true, false, false);
}

// spec: HOST-SAVE-11, HOST-SAVE-22
#[test]
fn audit_pollution_delete_with_existing_replica() {
    audit_side_case(false, true, false);
}

// spec: HOST-SAVE-11, HOST-SAVE-22
#[test]
fn audit_pollution_delete_with_pinned_replica() {
    audit_side_case(false, true, true);
}

fn audit_side_case(reverse: bool, existing: bool, pinned: bool) {
    let a = TestCloudDevice::new("del", "a", "v504");
    let b = TestCloudDevice::new("bridge", "b", "v504");
    let c = TestCloudDevice::new("other", "c", "v504");
    let p = b.root.join("one");
    let q = b.root.join("two");
    let off = b.root.join("off");
    fs::create_dir(&p).unwrap();
    fs::create_dir(&q).unwrap();
    configure_cloud(&a.data_dir, input(&p)).unwrap();
    configure_cloud(&b.data_dir, input(if reverse { &q } else { &p })).unwrap();
    profiles::configure(&b.data_dir, None, input(if reverse { &p } else { &q })).unwrap();
    configure_cloud(&c.data_dir, input(&q)).unwrap();
    a.write_save("main.sav", b"main");
    run(&a).unwrap();
    audit_play_side(&a, b"before");
    run(&a).unwrap();
    run(&b).unwrap();
    let base = audit_side(&a).unwrap();
    let ssid = base.sync_set_id.clone().unwrap();
    let id1 = base.head_rev.unwrap();
    fs::rename(&p, &off).unwrap();
    audit_play_side(&b, b"descendant");
    let id2 = audit_side(&b).unwrap().head_rev.unwrap();
    let report = run(&b).unwrap();
    assert_eq!(
        report.disposition(),
        save_sync::ReportDisposition::IncompleteRetryable
    );
    let rev = crate::save_sets::load_revision(&b.data_dir, &audit_side(&b).unwrap().set_id, &id2)
        .unwrap();
    assert_eq!(rev.parent_rev, Some(id1.clone()));
    if existing {
        run(&c).unwrap();
        let set = audit_side(&c).unwrap();
        assert_eq!(set.head_rev.as_deref(), Some(id2.as_str()));
        if pinned {
            let mut copy = crate::save_sets::load_revision(&c.data_dir, &set.set_id, &id2).unwrap();
            copy.rev_id = new_random_id("rev");
            copy.pinned = true;
            copy.kind = crate::save_sets::RevisionKind::Manual;
            crate::save_sets::save_revision(&c.data_dir, &copy).unwrap();
        }
    }
    fs::rename(&off, &p).unwrap();
    std::thread::sleep(Duration::from_millis(10));
    crate::save_sets::delete_save_set_core(&a.data_dir, &a.game.id, &base.set_id).unwrap();
    run(&a).unwrap();
    let deleted = &audit_heads(&a).works["vndb:v504"][&ssid];
    assert_eq!(deleted.head_rev, id1);
    assert!(deleted.deleted_at.is_some());
    for _ in 0..3 {
        run(&b).unwrap();
        assert_eq!(audit_side(&b).and_then(|m| m.head_rev).as_ref(), Some(&id2));
    }
    run(&c).unwrap();
    let c_kept = audit_side(&c).and_then(|m| m.head_rev).as_ref() == Some(&id2);
    if pinned {
        assert!(c_kept, "locked backup must prevent deletion");
        return;
    }
    assert!(c_kept);
}
