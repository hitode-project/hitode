//! Check recovery with a new library which has never cached the author's saves.
use super::*;
use crate::save_sets::{RevisionKind, list_set_revisions, load_revision, save_revision};
use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};

const GAME: &str = "v4921";
const WORK: &str = "vndb:v4921";

fn fixture(encrypted: bool) -> (TestCloudDevice, PathBuf) {
    let pc = TestCloudDevice::new("manifest_author", "PC", GAME);
    let dir = pc.root.join("repo");
    fs::create_dir(&dir).unwrap();
    configure_cloud(&pc.data_dir, audit_repository(&dir, encrypted)).unwrap();
    pc.write_save(AUDIT_SLOT, b"old progress");
    synced(&pc);
    pc.write_save(AUDIT_SLOT, AUDIT_VALUE);
    synced(&pc);
    (pc, dir)
}

fn synced(d: &TestCloudDevice) {
    let report = run(d).unwrap();
    assert_eq!(report.disposition(), Confirmed, "{report:?}");
    assert!(list_pending_cloud(&d.data_dir).is_empty());
}

fn fresh(dir: &Path, encrypted: bool) -> TestCloudDevice {
    let d = TestCloudDevice::new("manifest_reader", "Handheld", GAME);
    configure_cloud(&d.data_dir, audit_repository(dir, encrypted)).unwrap();
    synced(&d);
    assert_eq!(audit_live(&d).as_deref(), Some(AUDIT_VALUE));
    d
}

fn head_path(pc: &TestCloudDevice, dir: &Path) -> PathBuf {
    let identity = save_sync::load_or_create_device_identity(&pc.data_dir).unwrap();
    dir.join("devices")
        .join(identity.device_id)
        .join("heads.json")
}

fn manifest(pc: &TestCloudDevice, dir: &Path) -> PathBuf {
    let id = &audit_heads(pc).works[WORK]["default"].head_rev;
    dir.join("revs").join(format!("{id}.json"))
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn missing_own_index_is_not_a_delivery_receipt() {
    let (pc, dir) = fixture(true);
    let head = head_path(&pc, &dir);
    fs::remove_file(&head).unwrap();
    synced(&pc);
    assert!(head.is_file());
    fresh(&dir, true);
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn lost_and_corrupt_manifests_are_repaired_even_when_blobs_are_intact() {
    for encrypted in [true, false] {
        let (pc, dir) = fixture(encrypted);
        let file = manifest(&pc, &dir);
        let original = fs::read(&file).unwrap();
        let healthy = fs::read(head_path(&pc, &dir)).unwrap();
        fs::remove_file(&file).unwrap();
        synced(&pc);
        assert!(file.is_file());
        fs::write(&file, &original[..original.len() / 2]).unwrap();
        synced(&pc);
        assert_eq!(fs::read(head_path(&pc, &dir)).unwrap(), healthy);
        fresh(&dir, encrypted);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn a_different_intact_revision_is_never_clobbered_by_repair() {
    let (pc, dir) = fixture(false);
    let file = manifest(&pc, &dir);
    let original = fs::read(&file).unwrap();
    let rev: RemoteRevision = serde_json::from_slice(&original).unwrap();
    let old = dir
        .join("revs")
        .join(format!("{}.json", rev.parent_revs[0]));
    let unexpected = fs::read(old).unwrap();
    fs::write(&file, &unexpected).unwrap();
    assert_eq!(run(&pc).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(fs::read(&file).unwrap(), unexpected);
    assert!(!list_pending_cloud(&pc.data_dir).is_empty());
    fs::write(&file, original).unwrap();
    synced(&pc);
    fresh(&dir, false);
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn pinned_manifests_survive_partial_restore_and_a_new_publication() {
    for advance in [false, true] {
        let (pc, dir) = fixture(true);
        let set = ensure_game_sets(&pc.data_dir, &pc.game.id, None)
            .unwrap()
            .active_set_id;
        let mut pin = load_revision(
            &pc.data_dir,
            &set,
            &audit_heads(&pc).works[WORK]["default"].head_rev,
        )
        .unwrap();
        pin.rev_id = new_random_id("manual");
        pin.kind = RevisionKind::Manual;
        pin.pinned = true;
        pin.label = Some("Locked".into());
        save_revision(&pc.data_dir, &pin).unwrap();
        synced(&pc);
        let key = dir.join("revs").join(format!("{}.json", pin.rev_id));
        fs::remove_file(&key).unwrap();
        if advance {
            pc.write_save("second.sav", b"later");
        }
        synced(&pc);
        assert!(key.is_file());
        let d = fresh(&dir, true);
        let set = ensure_game_sets(&d.data_dir, &d.game.id, None)
            .unwrap()
            .active_set_id;
        assert!(
            list_set_revisions(&d.data_dir, &set)
                .iter()
                .any(|rev| rev.pinned && rev.label == pin.label)
        );
        if advance {
            assert_eq!(d.read_save("second.sav"), b"later");
        }
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn each_repository_recovers_its_own_missing_objects() {
    let (pc, first) = fixture(true);
    let second = pc.root.join("second");
    fs::create_dir(&second).unwrap();
    profiles::configure(&pc.data_dir, None, audit_repository(&second, false)).unwrap();
    synced(&pc);
    synced(&pc);
    let first_head = head_path(&pc, &first);
    let second_manifest = manifest(&pc, &second);
    fs::remove_file(&first_head).unwrap();
    fs::remove_file(&second_manifest).unwrap();
    synced(&pc);
    assert!(first_head.is_file());
    assert!(second_manifest.is_file());
    fresh(&first, true);
    fresh(&second, false);
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn a_manifest_validator_belongs_to_one_scope_and_kind() {
    let (pc, dir) = fixture(false);
    let path = manifest(&pc, &dir);
    let bytes = fs::read(&path).unwrap();
    let rev: RemoteRevision = serde_json::from_slice(&bytes).unwrap();
    let active = audit_open(&pc);
    let t = active.primary();
    t.ensure_repo().unwrap();
    t.put_revision(&rev).unwrap();
    let mut other = rev.clone();
    other.work_key = "vndb:v4922".into();
    assert!(t.put_revision(&other).is_err());
    other = rev.clone();
    other.kind = save_sync::SyncRevisionKind::ManualPinned;
    assert!(t.put_revision(&other).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn new_bridge_restores_a_fragment_from_the_other_repository() {
    let (pc, first) = fixture(true);
    let second = pc.root.join("second");
    fs::create_dir(&second).unwrap();
    profiles::configure(&pc.data_dir, None, audit_repository(&second, false)).unwrap();
    synced(&pc);
    let good = manifest(&pc, &second);
    let expected = fs::read(&good).unwrap();
    let damaged = manifest(&pc, &first);
    let mut fragment = fs::read(&damaged).unwrap();
    fragment.truncate(fragment.len() / 2);
    fs::write(&damaged, &fragment).unwrap();

    // No prior local save and no access to the author.
    let bridge = TestCloudDevice::new("manifest_relay", "Tablet", GAME);
    configure_cloud(&bridge.data_dir, input(&first)).unwrap();
    profiles::configure(&bridge.data_dir, None, audit_repository(&second, false)).unwrap();
    synced(&bridge);
    assert_eq!(audit_live(&bridge).as_deref(), Some(AUDIT_VALUE));
    assert_eq!(fs::read(good).unwrap(), expected);
    assert_ne!(fs::read(damaged).unwrap(), fragment);
    fresh(&first, true);
}
