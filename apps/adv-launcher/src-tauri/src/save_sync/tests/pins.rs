//! Locked backups are independent of changes in the playable save.
use super::*;
use ReportDisposition::{Confirmed, IncompleteRetryable};

const WORK: &str = "vndb:v4387";
const SLOT: &str = "slot.sav";

fn device(name: &str) -> TestDevice {
    TestDevice::new(name, name, Some("v4387"), b"tiny exe", 932)
}

fn active(d: &TestDevice) -> SaveSetMeta {
    let index = ensure_game_sets(&d.data_dir, &d.game.id, None).unwrap();
    load_set_meta(&d.data_dir, &index.active_set_id).unwrap()
}

fn backup(d: &TestDevice) -> SaveRevision {
    capture_live_snapshot(
        &mut active(d),
        &d.roots(),
        &d.reg,
        RevisionKind::Manual,
        Some("Checkpoint".into()),
        true,
        &[],
        &[],
    )
    .unwrap()
}

fn locks(d: &TestDevice) -> Vec<SaveRevision> {
    list_set_revisions(&d.data_dir, &active(d).set_id)
        .into_iter()
        .filter(|rev| rev.kind == RevisionKind::Manual && rev.pinned)
        .collect()
}

fn sync(d: &TestDevice, net: &MemorySyncTransport) {
    let report = d.sync(net).unwrap();
    assert_eq!(report.disposition(), Confirmed, "{report:?}");
}

fn passive(d: &TestDevice) -> RemoteSetHead {
    let doc = build_local_device_heads_doc(&d.data_dir, std::slice::from_ref(&d.game)).unwrap();
    doc.works[WORK][DEFAULT_SET_NAME].clone()
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn first_manual_capture_has_two_distinct_wire_roles_even_before_sync() {
    let net = MemorySyncTransport::new();
    let a = device("A");
    let b = device("B");
    a.write_save(SLOT, b"first");
    let manual = backup(&a);
    let head = passive(&a);
    assert_eq!(head.head_rev, manual.rev_id);
    let pin = &head.pinned_revs[0];
    assert_ne!(pin, &head.head_rev);
    for (id, kind) in [
        (&head.head_rev, SyncRevisionKind::Head),
        (pin, SyncRevisionKind::ManualPinned),
    ] {
        let rev =
            load_local_remote_revision(&a.data_dir, std::slice::from_ref(&a.game), id).unwrap();
        assert_eq!(rev.kind, kind);
        assert_eq!(&rev.rev_id, id);
    }
    sync(&a, &net);
    sync(&b, &net);
    assert_eq!(b.read_save(SLOT).unwrap(), b"first");
    assert_eq!(&locks(&b)[0].rev_id, pin);
    a.write_save(SLOT, b"next");
    sync(&a, &net);
    sync(&b, &net);
    assert_eq!(b.read_save(SLOT).unwrap(), b"next");
    assert_eq!(locks(&a).len(), 1);
    assert_eq!(locks(&b).len(), 1);
    assert_eq!(&passive(&a).pinned_revs[0], pin);
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn legacy_head_also_listed_as_a_pin_is_split_only_after_verification() {
    for valid in [true, false] {
        let net = MemorySyncTransport::new();
        let a = device("A");
        let b = device("B");
        a.write_save(SLOT, b"first");
        sync(&a, &net);
        let old = passive(&a).head_rev;
        {
            let mut store = net.inner.lock().unwrap();
            let head = &mut store
                .heads
                .values_mut()
                .next()
                .unwrap()
                .1
                .works
                .get_mut(WORK)
                .unwrap()
                .get_mut(DEFAULT_SET_NAME)
                .unwrap();
            head.pinned_revs = vec![old.clone()];
            let rev = store.revs.get_mut(&old).unwrap();
            rev.label = Some("Checkpoint".into());
            if !valid {
                rev.kind = SyncRevisionKind::ManualPinned;
            }
        }
        if !valid {
            assert_eq!(b.sync(&net).unwrap().disposition(), IncompleteRetryable);
            assert!(b.read_save(SLOT).is_none());
            assert!(locks(&b).is_empty());
            continue;
        }
        sync(&b, &net);
        sync(&b, &net);
        assert_eq!(active(&b).head_rev.as_ref(), Some(&old));
        let pins = locks(&b);
        assert_eq!(pins.len(), 1);
        assert_ne!(pins[0].rev_id, old);
        assert_eq!(pins[0].label.as_deref(), Some("Checkpoint"));
        // A converted peer can serve the independent backup over passive LAN
        // even though no peer sent it a separate alias manifest.
        let pin = &pins[0].rev_id;
        let copy = load_local_remote_revision(&b.data_dir, std::slice::from_ref(&b.game), pin)
            .expect("converted locked backup must remain available");
        assert_eq!(&copy.rev_id, pin);
        assert_eq!(copy.kind, SyncRevisionKind::ManualPinned);
        assert_eq!(
            net.inner.lock().unwrap().revs[&old].kind,
            SyncRevisionKind::Head
        );
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn same_playable_head_receives_every_new_lock_once() {
    let net = MemorySyncTransport::new();
    let [a, b, c] = ["A", "B", "C"].map(device);
    a.write_save(SLOT, b"first");
    for d in [&a, &b, &c] {
        sync(d, &net);
    }
    let head = active(&c).head_rev;
    let first = backup(&a);
    let second = backup(&b);
    sync(&a, &net);
    sync(&b, &net);
    let received = c.sync(&net).unwrap();
    assert_eq!(received.disposition(), Confirmed);
    assert!(received.has_adopted_remote());
    sync(&c, &net);
    assert_eq!(active(&c).head_rev, head);
    let pins: BTreeSet<_> = locks(&c).into_iter().map(|rev| rev.rev_id).collect();
    assert_eq!(pins, BTreeSet::from([first.rev_id, second.rev_id]));
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn a_missing_pin_cannot_leave_an_incomplete_set_linked() {
    let net = MemorySyncTransport::new();
    let a = device("A");
    let b = device("B");
    let set = a.create_populated_set(WORK, "Side", SLOT, b"side");
    let mut pin = load_revision(&a.data_dir, &set.set_id, set.head_rev.as_ref().unwrap()).unwrap();
    pin.rev_id = new_random_id("manual");
    pin.kind = RevisionKind::Manual;
    pin.pinned = true;
    save_revision(&a.data_dir, &pin).unwrap();
    sync(&a, &net);
    let removed = net.inner.lock().unwrap().revs.remove(&pin.rev_id).unwrap();
    let index = || ensure_game_sets(&b.data_dir, &b.game.id, None).unwrap();
    assert_eq!(b.sync(&net).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(index().set_ids.len(), 1);
    net.inner
        .lock()
        .unwrap()
        .revs
        .insert(pin.rev_id.clone(), removed);
    sync(&b, &net);
    assert_eq!(index().set_ids.len(), 2);
    assert!(
        load_revision(&b.data_dir, &index().set_ids[1], &pin.rev_id)
            .unwrap()
            .pinned
    );
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn a_failed_pin_write_leaves_live_files_untouched_until_retry() {
    let net = MemorySyncTransport::new();
    let a = device("A");
    let b = device("B");
    a.write_save(SLOT, b"first");
    sync(&a, &net);
    let manual = backup(&a);
    sync(&a, &net);
    let blocked = b
        .data_dir
        .join("save-store/sets")
        .join(active(&b).set_id)
        .join("revs")
        .join(format!("{}.json", manual.rev_id));
    fs::create_dir_all(&blocked).unwrap();
    let report = b.sync(&net).unwrap();
    assert_eq!(report.disposition(), IncompleteRetryable);
    assert!(!report.head_published);
    assert!(b.read_save(SLOT).is_none());
    fs::remove_dir(&blocked).unwrap();
    sync(&b, &net);
    assert_eq!(locks(&b)[0].rev_id, manual.rev_id);
    assert_eq!(b.read_save(SLOT).unwrap(), b"first");
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn unchanged_progress_does_not_authorize_an_unrelated_pin() {
    for error in ["work", "set", "kind", "missing"] {
        let net = MemorySyncTransport::new();
        let [a, b] = ["A", "B"].map(device);
        a.write_save(SLOT, b"first");
        sync(&a, &net);
        sync(&b, &net);
        let id = backup(&a).rev_id;
        sync(&a, &net);
        let good = {
            let mut store = net.inner.lock().unwrap();
            let rev = store.revs.get_mut(&id).unwrap();
            let good = rev.clone();
            match error {
                "work" => rev.work_key = "vndb:v101".into(),
                "set" => rev.sync_set_id = "another".into(),
                "kind" => rev.kind = SyncRevisionKind::Head,
                _ => {
                    store.revs.remove(&id);
                }
            }
            good
        };
        assert_eq!(b.sync(&net).unwrap().disposition(), IncompleteRetryable);
        assert!(locks(&b).is_empty());
        assert_eq!(b.read_save(SLOT).unwrap(), b"first");
        assert!(load_cached_remote_revision(&b.data_dir, &id).is_none());
        net.inner.lock().unwrap().revs.insert(id.clone(), good);
        sync(&b, &net);
        assert_eq!(locks(&b)[0].rev_id, id);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-9, HOST-SAVE-11
#[test]
fn a_removed_alias_source_does_not_hide_a_new_replica() {
    let net = MemorySyncTransport::new();
    let [a, b] = ["A", "B"].map(device);
    a.write_save(SLOT, b"first");
    let mut original = backup(&a);
    sync(&a, &net);
    sync(&b, &net);
    a.write_save(SLOT, b"next");
    sync(&a, &net);
    sync(&b, &net);
    let wire = passive(&b).pinned_revs[0].clone();
    assert_ne!(wire, original.rev_id);

    // An unlocked copy is an explicit local choice, even while B keeps it.
    original.pinned = false;
    save_revision(&a.data_dir, &original).unwrap();
    let reads = || net.inner.lock().unwrap().get_rev_calls;
    let before = reads();
    sync(&a, &net);
    sync(&a, &net);
    assert_eq!(reads(), before);
    assert!(locks(&a).is_empty());

    // Once the old file is gone B's independent lock can travel back.
    let old = a
        .data_dir
        .join("save-store/sets")
        .join(&original.set_id)
        .join("revs")
        .join(format!("{}.json", original.rev_id));
    fs::remove_file(&old).unwrap();
    sync(&a, &net);
    let received = reads();
    sync(&a, &net);
    assert_eq!(reads(), received);
    assert_eq!(locks(&a).len(), 1);
    assert_eq!(locks(&a)[0].rev_id, wire);
    assert_eq!(a.read_save(SLOT).unwrap(), b"next");
    assert!(!old.exists());
    let state = load_sync_state(&a.data_dir).unwrap();
    let (pin, kind) =
        crate::save_sync::pins::resolve(&a.data_dir, &state, &active(&a), WORK, &wire)
            .expect("passive LAN must serve the newly received replica");
    assert_eq!(kind, SyncRevisionKind::ManualPinned);
    assert_eq!(pin.rev_id, wire);
}
