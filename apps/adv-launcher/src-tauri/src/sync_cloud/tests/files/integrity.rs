use super::*;
use save_sync::ReportDisposition;

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_synthetic_damaged_head_on_second_store() {
    let pc = TestCloudDevice::new("audit_pc", "PC", "v4401");
    let other = TestCloudDevice::new("audit_phone", "Phone", "v4401");
    let a = pc.root.join("first");
    let b = pc.root.join("second");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(&pc.data_dir, input(&a)).unwrap();
    profiles::configure(&pc.data_dir, None, input(&b)).unwrap();
    configure_cloud(&other.data_dir, input(&b)).unwrap();
    pc.write_save("slot.sav", b"base");
    run(&pc).unwrap();
    run(&other).unwrap();
    other.write_save("slot.sav", b"other_chapter");
    run(&other).unwrap();
    let id = save_sync::load_or_create_device_identity(&other.data_dir)
        .unwrap()
        .device_id;
    let file = b.join("devices").join(id).join("heads.json");
    let original = fs::read(&file).unwrap();
    fs::write(&file, &original[..original.len() / 2]).unwrap();
    pc.write_save("slot.sav", b"local_chapter");
    mark_pending_cloud(&pc.data_dir, &pc.game.id, "offline", None).unwrap();
    let r = run(&pc).unwrap();
    let pending = list_pending_cloud(&pc.data_dir).len();
    assert_eq!(fs::read(&file).unwrap(), &original[..original.len() / 2]);
    let fresh = TestCloudDevice::new("healthy", "Reader", "v4401");
    configure_cloud(&fresh.data_dir, input(&a)).unwrap();
    assert_eq!(
        run(&fresh).unwrap().disposition(),
        ReportDisposition::Confirmed
    );
    assert_eq!(fresh.read_save("slot.sav"), b"local_chapter");
    fs::write(&file, &original).unwrap();
    let again = run(&pc).unwrap();
    assert_eq!(pending, 1);
    assert_eq!(again.disposition(), ReportDisposition::NeedsResolution);
    assert_ne!(r.disposition(), save_sync::ReportDisposition::Confirmed);
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_failing_manifest_and_confirmed() {
    let a = TestCloudDevice::new("late", "a", "v505");
    let b = TestCloudDevice::new("bridge", "b", "v505");
    let p = b.root.join("one");
    let q = b.root.join("two");
    fs::create_dir(&p).unwrap();
    fs::create_dir(&q).unwrap();
    configure_cloud(&a.data_dir, input(&p)).unwrap();
    configure_cloud(&b.data_dir, input(&p)).unwrap();
    profiles::configure(&b.data_dir, None, input(&q)).unwrap();
    b.write_save("a.sav", b"main");
    run(&b).unwrap();
    run(&a).unwrap();
    b.write_save("a.sav", b"mine");
    a.write_save("a.sav", b"theirs");
    run(&a).unwrap();
    let rev = audit_heads(&a).works["vndb:v505"]["default"]
        .head_rev
        .clone();
    let path = p.join("revs").join(format!("{rev}.json"));
    let off = b.root.join("off");
    fs::rename(&path, &off).unwrap();
    mark_pending_cloud(&b.data_dir, &b.game.id, "offline", None).unwrap();
    let report = run(&b).unwrap();
    assert_eq!(list_pending_cloud(&b.data_dir).len(), 1);
    fs::rename(&off, &path).unwrap();
    assert_eq!(
        run(&b).unwrap().disposition(),
        ReportDisposition::NeedsResolution
    );
    assert_eq!(
        report.disposition(),
        save_sync::ReportDisposition::IncompleteRetryable
    );
}
// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_mismatched_manifest_does_not_persist_after_repair() {
    use save_sync::ReportDisposition::Confirmed;
    let a = TestCloudDevice::new("cache_source", "Source", "v4502");
    let b = TestCloudDevice::new("cache_reader", "Reader", "v4502");
    let c = TestCloudDevice::new("cache_fresh", "Fresh", "v4502");
    let path = a.root.join("repo");
    fs::create_dir(&path).unwrap();
    for dev in [&a, &b, &c] {
        configure_cloud(&dev.data_dir, audit_repository(&path, false)).unwrap();
    }
    a.write_save(AUDIT_SLOT, b"earlier snapshot");
    run(&a).unwrap();
    let head = || {
        audit_heads(&a).works["vndb:v4502"]["default"]
            .head_rev
            .clone()
    };
    let old = head();
    a.write_save(AUDIT_SLOT, AUDIT_VALUE);
    run(&a).unwrap();
    let new = head();
    let manifest = |id: &str| path.join("revs").join(format!("{id}.json"));
    let original = fs::read(manifest(&new)).unwrap();
    // Simulate a mismatched restore using an earlier complete revision payload.
    let mut mismatched: save_sync::RemoteRevision =
        serde_json::from_slice(&fs::read(manifest(&old)).unwrap()).unwrap();
    mismatched.rev_id = new.clone();
    fs::write(manifest(&new), serde_json::to_vec(&mismatched).unwrap()).unwrap();
    let one = run(&b).unwrap();
    assert!(audit_live(&b).is_none());
    let cached = save_sync::load_cached_remote_revision(&b.data_dir, &new).is_some();
    fs::write(manifest(&new), original).unwrap();
    let attempts = (0..3)
        .map(|_| run(&b).unwrap().disposition())
        .collect::<Vec<_>>();
    let control = run(&c).unwrap();
    assert_eq!(audit_live(&c).as_deref(), Some(AUDIT_VALUE));
    assert!(!cached);
    assert_eq!(one.disposition(), ReportDisposition::IncompleteRetryable);
    assert_eq!(control.disposition(), Confirmed);
    assert!(attempts.iter().all(|d| *d == Confirmed));
    assert_eq!(attempts.last(), Some(&Confirmed));
    assert_eq!(audit_live(&b).as_deref(), Some(AUDIT_VALUE));
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-22
#[test]
fn audit_pollution_foreign_store_cannot_seed_a_pinned_bridge() {
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let d = TestCloudDevice::new("swap_bridge", "Bridge", "v4513");
    let other = TestCloudDevice::new("swap_other", "Other", "v4513");
    let isolated = TestCloudDevice::new("swap_reader", "Reader", "v4513");
    let a = d.root.join("a");
    let b = d.root.join("b");
    let c = d.root.join("replaced");
    let off = d.root.join("saved");
    for path in [&a, &b, &c] {
        fs::create_dir(path).unwrap();
    }
    configure_cloud(&d.data_dir, input(&a)).unwrap();
    profiles::configure(&d.data_dir, None, input(&b)).unwrap();
    configure_cloud(&other.data_dir, input(&c)).unwrap();
    configure_cloud(&isolated.data_dir, input(&a)).unwrap();
    d.write_save(AUDIT_SLOT, AUDIT_VALUE);
    other.write_save(AUDIT_SLOT, b"different collection");
    run(&d).unwrap();
    run(&other).unwrap();
    let pin = profiles::list(&d.data_dir).unwrap()[0]
        .status
        .known_repo_id
        .clone();
    assert!(pin.is_some());
    fs::rename(&b, &off).unwrap();
    fs::rename(&c, &b).unwrap();
    for _ in 0..3 {
        assert_eq!(run(&d).unwrap().disposition(), IncompleteRetryable);
        assert_eq!(audit_live(&d).as_deref(), Some(AUDIT_VALUE));
        assert_eq!(
            profiles::list(&d.data_dir).unwrap()[0].status.known_repo_id,
            pin
        );
        assert_eq!(list_pending_cloud(&d.data_dir).len(), 1);
    }
    assert_eq!(run(&isolated).unwrap().disposition(), Confirmed);
    assert_eq!(audit_live(&isolated).as_deref(), Some(AUDIT_VALUE));
    assert_eq!(fs::read_dir(b.join("devices")).unwrap().count(), 1);
    fs::rename(&b, &c).unwrap();
    fs::rename(&off, &b).unwrap();
    assert_eq!(run(&d).unwrap().disposition(), Confirmed);
    assert!(list_pending_cloud(&d.data_dir).is_empty());
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_unreadable_revision_cannot_replace_live_save() {
    let a = TestCloudDevice::new("newer", "Author", "v4515");
    let b = TestCloudDevice::new("earlier", "Reader", "v4515");
    let path = a.root.join("one");
    fs::create_dir(&path).unwrap();
    for d in [&a, &b] {
        configure_cloud(&d.data_dir, input(&path)).unwrap();
    }
    a.write_save(AUDIT_SLOT, b"earlier");
    run(&a).unwrap();
    run(&b).unwrap();
    a.write_save(AUDIT_SLOT, AUDIT_VALUE);
    run(&a).unwrap();
    let id = audit_heads(&a).works["vndb:v4515"]["default"]
        .head_rev
        .clone();
    let file = path.join("revs").join(format!("{id}.json"));
    let content = fs::read(&file).unwrap();
    fs::write(&file, &content[..8]).unwrap();
    for _ in 0..3 {
        let _ = run(&b);
        assert_eq!(b.read_save(AUDIT_SLOT), b"earlier");
        assert!(save_sync::load_cached_remote_revision(&b.data_dir, &id).is_none());
    }
    fs::write(&file, content).unwrap();
    assert_eq!(
        run(&b).unwrap().disposition(),
        save_sync::ReportDisposition::Confirmed
    );
    assert_eq!(audit_live(&b).as_deref(), Some(AUDIT_VALUE));
}

// spec: HOST-SAVE-7, HOST-SAVE-8, HOST-SAVE-22
#[test]
fn malformed_lineage_or_ambiguous_destinations_never_reach_another_store() {
    let source = TestCloudDevice::new("source", "Source", "v6080");
    let reader = TestCloudDevice::new("reader", "Reader", "v6080");
    let first = source.root.join("first");
    let other = source.root.join("other");
    for dir in [&first, &other] {
        fs::create_dir(dir).unwrap();
    }
    for d in [&source, &reader] {
        configure_cloud(&d.data_dir, audit_repository(&first, false)).unwrap();
    }
    profiles::configure(&reader.data_dir, None, audit_repository(&other, false)).unwrap();
    source.write_save(AUDIT_SLOT, AUDIT_VALUE);
    run(&source).unwrap();
    let id = audit_heads(&source).works["vndb:v6080"]["default"]
        .head_rev
        .clone();
    let path = first.join("revs").join(format!("{id}.json"));
    let bytes = fs::read(&path).unwrap();
    let valid: save_sync::RemoteRevision = serde_json::from_slice(&bytes).unwrap();
    let mut cycle = valid.clone();
    cycle.parent_revs.push(id.clone());
    let mut kind = valid.clone();
    kind.kind = save_sync::SyncRevisionKind::ManualPinned;
    let mut duplicate = valid.clone();
    let mut shadow = duplicate.groups[0].files[0].clone();
    shadow.sha256 = "0".repeat(64);
    duplicate.groups[0].files.insert(0, shadow);
    let mut foreign = valid.clone();
    foreign.work_key = "vndb:v6081".into();
    let mut invalid = valid.clone();
    invalid.groups[0].hint.path = "savedata.".into();
    for rev in [cycle, kind, duplicate, foreign, invalid] {
        fs::write(&path, serde_json::to_vec(&rev).unwrap()).unwrap();
        assert_eq!(
            run(&reader).unwrap().disposition(),
            ReportDisposition::IncompleteRetryable
        );
        assert!(audit_live(&reader).is_none());
        assert!(save_sync::load_cached_remote_revision(&reader.data_dir, &id).is_none());
        assert!(!other.join("revs").join(format!("{id}.json")).exists());
        assert_eq!(list_pending_cloud(&reader.data_dir).len(), 1);
    }
    fs::write(path, bytes).unwrap();
    assert_eq!(
        run(&reader).unwrap().disposition(),
        ReportDisposition::Confirmed
    );
    assert_eq!(audit_live(&reader).as_deref(), Some(AUDIT_VALUE));
    assert!(list_pending_cloud(&reader.data_dir).is_empty());
}
