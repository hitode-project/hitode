//! Sync among more devices than the two that most tests use.

use super::*;

const WORK: &str = "vndb:v900";
const SLOT: &str = "slot01.sav";

fn device(name: &str) -> TestDevice {
    TestDevice::new(name, "game", Some("v900"), b"EXE", 932)
}

fn play(device: &TestDevice, bytes: &str) {
    device.write_save(SLOT, bytes.as_bytes());
}

fn slot(device: &TestDevice) -> String {
    String::from_utf8(device.read_save(SLOT).unwrap_or_default()).unwrap()
}

/// Syncs and fails on anything the player would have to decide or that was left out.
fn settled(device: &TestDevice, remote: &dyn SyncTransport, when: &str) -> GameSyncReport {
    let report = device.sync(remote).unwrap();
    for outcome in &report.outcomes {
        assert!(
            !matches!(
                outcome,
                SetSyncOutcome::Conflict(_)
                    | SetSyncOutcome::CompatForkRequired(_)
                    | SetSyncOutcome::Skipped { .. }
            ),
            "{when}: {outcome:?}"
        );
    }
    report
}

fn conflict(report: &GameSyncReport) -> SyncConflict {
    match report.outcomes.as_slice() {
        [SetSyncOutcome::Conflict(conflict)] => (**conflict).clone(),
        other => panic!("expected a conflict, got {other:?}"),
    }
}

fn resolve(
    device: &TestDevice,
    remote: &dyn SyncTransport,
    conflict: &SyncConflict,
    resolution: &ConflictResolution,
) -> Result<ConflictResolutionResult, String> {
    resolve_conflict_core(
        &device.game,
        conflict,
        resolution,
        &device.roots(),
        &device.reg,
        remote,
        &|| false,
    )
}

/// Every save set of the device by name, with what its first slot holds.
fn sets(device: &TestDevice) -> Vec<(String, String)> {
    let index = ensure_game_sets(&device.data_dir, &device.game.id, None).unwrap();
    let cas = CasStore::new(&device.data_dir);
    let mut out: Vec<(String, String)> = index
        .set_ids
        .iter()
        .map(|id| {
            let meta = load_set_meta(&device.data_dir, id).unwrap();
            let head = load_revision(&device.data_dir, id, meta.head_rev.as_deref().unwrap());
            let sha = head.unwrap().groups[0].files[0].sha256.clone();
            let bytes = cas.get_blob(&sha).unwrap();
            (meta.name, String::from_utf8(bytes).unwrap())
        })
        .collect();
    out.sort();
    out
}

/// The remote as a device sees it that uploads before it has seen the others.
struct Unseen<'a>(&'a MemorySyncTransport);

impl SyncTransport for Unseen<'_> {
    fn transport_id(&self) -> &str {
        self.0.transport_id()
    }
    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        self.0.ensure_repo()
    }
    fn list_devices(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn get_device_heads(&self, id: &str, tag: Option<&str>) -> Result<HeadFetchResult, String> {
        self.0.get_device_heads(id, tag)
    }
    fn put_device_heads(&self, doc: &DeviceHeadsDoc, seen: Seen<'_>) -> Result<HeadPut, String> {
        self.0.put_device_heads(doc, seen)
    }
    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
        self.0.get_revision(rev_id)
    }
    fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
        self.0.put_revision(rev)
    }
    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        self.0.existing_blobs(shas)
    }
    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.0.get_blob(sha256)
    }
    fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
        self.0.put_blob(sha256, encoded)
    }
}

// spec: HOST-SAVE-11
#[test]
fn a_device_that_rests_for_a_long_time_is_behind_and_not_in_conflict() {
    let remote = MemorySyncTransport::new();
    let (mac, phone, old) = (device("Mac"), device("Phone"), device("Old phone"));
    let tablet = device("Tablet");
    play(&mac, "start");
    for each in [&mac, &phone, &old, &tablet] {
        settled(each, &remote, "start");
    }
    // Two devices take turns for longer than the recorded lineage reaches back.
    // The tablet joins once near the start.
    for turn in 0..MAX_RECENT_ANCESTORS + 8 {
        let (from, to) = if turn % 2 == 0 {
            (&mac, &phone)
        } else {
            (&phone, &mac)
        };
        play(from, &format!("turn {turn}"));
        settled(from, &remote, &format!("send {turn}"));
        settled(to, &remote, &format!("take {turn}"));
        if turn == 2 {
            settled(&tablet, &remote, "tablet");
        }
    }
    let known = |device: &TestDevice| {
        let state = load_sync_state(&device.data_dir).unwrap();
        state.set_ancestors.values().map(Vec::len).max().unwrap()
    };
    assert!(known(&mac) > MAX_RECENT_ANCESTORS);
    for each in [&old, &tablet] {
        settled(each, &remote, "return");
        assert_eq!(slot(each), slot(&mac));
    }
}

// spec: HOST-SAVE-11
#[test]
fn one_choice_settles_a_conflict_among_very_many_devices() {
    let remote = MemorySyncTransport::new();
    let fleet: Vec<TestDevice> = (0..34).map(|n| device(&format!("Device {n}"))).collect();
    for (n, each) in fleet.iter().enumerate() {
        play(each, &format!("own {n}"));
        settled(each, &Unseen(&remote), "alone");
    }
    let asked = conflict(&fleet[0].sync(&remote).unwrap());
    assert_eq!(asked.remote_branches.len(), fleet.len() - 1);
    resolve(&fleet[0], &remote, &asked, &ConflictResolution::KeepLocal).unwrap();
    for each in &fleet {
        settled(each, &remote, "after the choice");
        assert_eq!(slot(each), "own 0");
    }
}

// spec: HOST-SAVE-11
#[test]
fn keeping_both_keeps_the_save_of_every_device() {
    let remote = MemorySyncTransport::new();
    // Phones may all report the same name.
    let fleet = ["Mac", "iPhone", "iPhone", "iPad"].map(device);
    for (n, each) in fleet.iter().enumerate() {
        play(each, &format!("own {n}"));
        settled(each, &Unseen(&remote), "alone");
    }
    let asked = conflict(&fleet[0].sync(&remote).unwrap());
    let keep = ConflictResolution::KeepBoth {
        launch_side: ConflictSide::Local,
        remote_rev_id: None,
        fork_set_name: None,
    };
    resolve(&fleet[0], &remote, &asked, &keep).unwrap();
    let kept = sets(&fleet[0]);
    let held: BTreeSet<&str> = kept.iter().map(|(_, bytes)| bytes.as_str()).collect();
    assert_eq!(held, BTreeSet::from(["own 0", "own 1", "own 2", "own 3"]));
    let names: BTreeSet<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.len(), kept.len(), "{kept:?}");
}

// spec: HOST-SAVE-11
#[test]
fn a_deleted_set_does_not_come_back_through_a_device_that_never_had_it() {
    let remote = MemorySyncTransport::new();
    let (mac, phone, tablet) = (device("Mac"), device("Phone"), device("Tablet"));
    play(&mac, "main");
    let side = mac.create_populated_set(WORK, "Side", "s.sav", b"side");
    settled(&mac, &remote, "send");
    settled(&phone, &remote, "take");
    std::thread::sleep(Duration::from_millis(5));
    delete_save_set_core(&mac.data_dir, &mac.game.id, &side.set_id).unwrap();
    mac.sync(&remote).unwrap();

    // The phone still lists the set, and the tablet sees the game for the first time.
    settled(&tablet, &remote, "first");
    assert_eq!(sets(&tablet).len(), 1);
    settled(&mac, &remote, "again");
    assert_eq!(sets(&mac).len(), 1);
}

// spec: HOST-SAVE-11
#[test]
fn many_locked_backups_do_not_hide_a_device_from_the_others() {
    let remote = MemorySyncTransport::new();
    let (mac, phone) = (device("Mac"), device("Phone"));
    play(&mac, "start");
    settled(&mac, &remote, "send");
    settled(&phone, &remote, "take");

    let index = ensure_game_sets(&mac.data_dir, &mac.game.id, None).unwrap();
    let meta = load_set_meta(&mac.data_dir, &index.active_set_id).unwrap();
    let head = load_revision(&mac.data_dir, &meta.set_id, &meta.head_rev.unwrap()).unwrap();
    for n in 0..MAX_PINNED_REVS + 1 {
        let backup = SaveRevision {
            rev_id: new_random_id("rev"),
            kind: RevisionKind::Manual,
            pinned: true,
            created_at: head.created_at + n as u64,
            ..head.clone()
        };
        save_revision(&mac.data_dir, &backup).unwrap();
    }
    play(&mac, "later");
    settled(&mac, &remote, "send");
    settled(&phone, &remote, "take");
    assert_eq!(slot(&phone), "later");
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

// spec: HOST-SAVE-11
#[test]
fn a_device_moved_to_a_new_one_and_still_used_loses_nothing() {
    let remote = MemorySyncTransport::new();
    let (old, new) = (device("Phone"), device("New phone"));
    play(&old, "start");
    settled(&old, &remote, "send");
    // Moving to a new device copies the identity too.
    fs::remove_dir_all(&new.data_dir).unwrap();
    copy_tree(&old.data_dir, &new.data_dir);
    copy_tree(&old.game_dir, &new.game_dir);

    play(&new, "on the new one");
    settled(&new, &remote, "send");
    settled(&old, &remote, "take");
    assert_eq!(slot(&old), "on the new one");
    play(&old, "on the old one");
    settled(&old, &remote, "send");

    // Now both play before they see each other.
    play(&new, "new again");
    play(&old, "old again");
    settled(&old, &remote, "send");
    // An answer that is still open is asked for again.
    for _ in 0..2 {
        let asked = conflict(&new.sync(&remote).unwrap());
        assert_eq!(asked.kind, ConflictKind::LocalVsRemote);
    }
}

// spec: HOST-SAVE-11
#[test]
fn a_known_state_costs_no_manifest_however_many_devices_hold_it() {
    let remote = MemorySyncTransport::new();
    let fleet: Vec<TestDevice> = (0..6).map(|n| device(&format!("Device {n}"))).collect();
    play(&fleet[0], "start");
    for each in &fleet {
        settled(each, &remote, "start");
    }
    play(&fleet[0], "later");
    settled(&fleet[0], &remote, "send");
    // A device that lost its cache still knows what its own save came from.
    let _ = fs::remove_dir_all(rev_cache_dir(&fleet[0].data_dir));
    let before = remote.inner.lock().unwrap().get_rev_calls;
    settled(&fleet[0], &remote, "again");
    assert_eq!(remote.inner.lock().unwrap().get_rev_calls, before);
}

// spec: HOST-SAVE-11
#[test]
fn cached_manifests_go_once_no_device_names_them() {
    let remote = MemorySyncTransport::new();
    let (mac, phone) = (device("Mac"), device("Phone"));
    for turn in 0..6 {
        play(&mac, &format!("turn {turn}"));
        settled(&mac, &remote, "send");
        settled(&phone, &remote, "take");
    }
    let cached = || {
        fs::read_dir(rev_cache_dir(&phone.data_dir))
            .unwrap()
            .count()
    };
    assert_eq!(cached(), 6);
    // A manifest that just arrived may belong to an upload that is still under way.
    drop_unnamed_revisions(&phone.data_dir, Duration::from_secs(3600));
    assert_eq!(cached(), 6);
    drop_unnamed_revisions(&phone.data_dir, Duration::ZERO);
    assert_eq!(cached(), 1);
    play(&mac, "last");
    settled(&mac, &remote, "send");
    settled(&phone, &remote, "take");
    assert_eq!(slot(&phone), "last");
}

/// A set that the phone knows and the Mac deletes, and its sync id.
fn deleted_set(remote: &MemorySyncTransport, mac: &TestDevice, phone: &TestDevice) -> String {
    play(mac, "main");
    let side = mac.create_populated_set(WORK, "Side", "s.sav", b"side");
    settled(mac, remote, "send");
    settled(phone, remote, "take");
    std::thread::sleep(Duration::from_millis(5));
    delete_save_set_core(&mac.data_dir, &mac.game.id, &side.set_id).unwrap();
    mac.sync(remote).unwrap();
    side.sync_set_id.unwrap()
}

fn device_id(device: &TestDevice) -> String {
    load_or_create_device_identity(&device.data_dir)
        .unwrap()
        .device_id
}

// spec: HOST-SAVE-11
#[test]
fn a_deletion_seen_alone_is_remembered() {
    let remote = MemorySyncTransport::new();
    let (mac, phone, tablet) = (device("Mac"), device("Phone"), device("Tablet"));
    deleted_set(&remote, &mac, &phone);
    let take = |id: &str| remote.inner.lock().unwrap().heads.remove(id).unwrap();
    let phones = take(&device_id(&phone));
    settled(&tablet, &remote, "the Mac only");
    take(&device_id(&mac));
    let mut inner = remote.inner.lock().unwrap();
    inner.heads.insert(device_id(&phone), phones);
    drop(inner);
    settled(&tablet, &remote, "the phone only");
    assert_eq!(sets(&tablet).len(), 1);
}

// spec: HOST-SAVE-11
#[test]
fn a_clock_does_not_decide_whether_a_save_is_newer_than_a_deletion() {
    let remote = MemorySyncTransport::new();
    let (mac, phone, tablet) = (device("Mac"), device("Phone"), device("Tablet"));
    let side = deleted_set(&remote, &mac, &phone);
    let shift = |by: i64| {
        let mut doc = remote.inner.lock().unwrap().heads[&device_id(&phone)]
            .1
            .clone();
        let head = doc.works.get_mut(WORK).unwrap().get_mut(&side).unwrap();
        head.updated_at = head.updated_at.checked_add_signed(by).unwrap();
        remote.put_device_heads(&doc, Seen::Untagged).unwrap();
    };
    // The phone's clock is an hour ahead, but its save is the deleted one.
    shift(3_600_000);
    for each in [&tablet, &mac] {
        settled(each, &remote, "deleted");
        assert_eq!(sets(each).len(), 1);
    }

    // The phone goes on with the set before it hears of the deletion.
    let index = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
    let load = |id: &String| load_set_meta(&phone.data_dir, id).unwrap();
    let mut meta = index
        .set_ids
        .iter()
        .map(load)
        .find(|m| m.name == "Side")
        .unwrap();
    let head = load_revision(
        &phone.data_dir,
        &meta.set_id,
        meta.head_rev.as_ref().unwrap(),
    );
    let head = head.unwrap();
    let mut groups = head.groups.clone();
    let cas = CasStore::new(&phone.data_dir);
    let (sha256, size) = cas.put_blob("s.sav", b"further").unwrap();
    groups[0].files[0] = SnapshotFile {
        sha256,
        size,
        ..groups[0].files[0].clone()
    };
    let next = SaveRevision {
        rev_id: new_random_id("rev"),
        parent_rev: Some(head.rev_id.clone()),
        content_digest: compute_content_digest(&groups, &head.registry_groups),
        groups,
        ..head
    };
    save_revision(&phone.data_dir, &next).unwrap();
    meta.head_rev = Some(next.rev_id);
    save_set_meta(&phone.data_dir, &meta).unwrap();
    settled(&phone, &remote, "further");
    // Its clock is behind this time.
    shift(-7_200_000);
    settled(&tablet, &remote, "further");
    let kept = sets(&tablet);
    assert!(
        kept.contains(&("Side".into(), "further".into())),
        "{kept:?}"
    );
}

// spec: HOST-SAVE-11
#[test]
fn two_devices_with_one_identity_publish_at_the_same_time() {
    /// Lets another device publish right before the first document arrives.
    struct Racing<'a>(
        &'a MemorySyncTransport,
        Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>,
    );
    impl SyncTransport for Racing<'_> {
        fn transport_id(&self) -> &str {
            self.0.transport_id()
        }
        fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
            self.0.ensure_repo()
        }
        fn list_devices(&self) -> Result<Vec<String>, String> {
            self.0.list_devices()
        }
        fn get_device_heads(&self, id: &str, tag: Option<&str>) -> Result<HeadFetchResult, String> {
            self.0.get_device_heads(id, tag)
        }
        fn put_device_heads(
            &self,
            doc: &DeviceHeadsDoc,
            seen: Seen<'_>,
        ) -> Result<HeadPut, String> {
            let other = self.1.lock().unwrap().take();
            if let Some(other) = other {
                other();
            }
            self.0.put_device_heads(doc, seen)
        }
        fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
            self.0.get_revision(rev_id)
        }
        fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
            self.0.put_revision(rev)
        }
        fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
            self.0.existing_blobs(shas)
        }
        fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
            self.0.get_blob(sha256)
        }
        fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
            self.0.put_blob(sha256, encoded)
        }
    }

    let remote = MemorySyncTransport::new();
    let (old, new) = (device("Phone"), device("New phone"));
    play(&old, "start");
    settled(&old, &remote, "send");
    fs::remove_dir_all(&new.data_dir).unwrap();
    copy_tree(&old.data_dir, &new.data_dir);
    copy_tree(&old.game_dir, &new.game_dir);
    play(&old, "Alice");
    play(&new, "Bob");
    // What the new one publishes in between, as its own sync does it.
    let published = {
        let shadow = MemorySyncTransport::new();
        {
            let from = remote.inner.lock().unwrap();
            let mut to = shadow.inner.lock().unwrap();
            to.repo = from.repo.clone();
            to.heads = from.heads.clone();
            to.revs = from.revs.clone();
            to.blobs = from.blobs.clone();
        }
        settled(&new, &shadow, "send");
        shadow
    };
    let between = || {
        let mut from = published.inner.lock().unwrap();
        let mut to = remote.inner.lock().unwrap();
        to.revs.append(&mut from.revs);
        to.blobs.append(&mut from.blobs);
        let (_, doc) = from.heads.pop_first().unwrap().1;
        to.heads
            .insert(doc.device_id.clone(), ("etag-new".into(), doc));
    };
    let racing = Racing(&remote, Mutex::new(Some(Box::new(between))));
    let asked = conflict(&old.sync(&racing).unwrap());
    assert_eq!(asked.kind, ConflictKind::LocalVsRemote);
    resolve(&old, &remote, &asked, &ConflictResolution::KeepLocal).unwrap();
    settled(&new, &remote, "settled");
    assert_eq!((slot(&old), slot(&new)), ("Alice".into(), "Alice".into()));
}

// spec: HOST-SAVE-11
#[test]
fn a_new_locked_backup_alone_reaches_the_other_devices() {
    let remote = MemorySyncTransport::new();
    let mac = device("Mac");
    play(&mac, "start");
    settled(&mac, &remote, "send");
    let index = ensure_game_sets(&mac.data_dir, &mac.game.id, None).unwrap();
    let meta = load_set_meta(&mac.data_dir, &index.active_set_id).unwrap();
    let head = load_revision(&mac.data_dir, &meta.set_id, &meta.head_rev.unwrap()).unwrap();
    let mut backup = SaveRevision {
        rev_id: new_random_id("rev"),
        kind: RevisionKind::Manual,
        pinned: true,
        ..head
    };
    let listed = || {
        let inner = remote.inner.lock().unwrap();
        let sets = &inner.heads.values().next().unwrap().1.works[WORK];
        sets.values().next().unwrap().pinned_revs.clone()
    };
    save_revision(&mac.data_dir, &backup).unwrap();
    settled(&mac, &remote, "locked");
    assert_eq!(listed(), [backup.rev_id.clone()]);
    assert!(!settled(&mac, &remote, "again").head_published);
    backup.pinned = false;
    save_revision(&mac.data_dir, &backup).unwrap();
    settled(&mac, &remote, "unlocked");
    assert!(listed().is_empty());
}

// spec: HOST-SAVE-11
#[test]
fn keeping_all_works_with_names_of_the_greatest_length() {
    let remote = MemorySyncTransport::new();
    let name = "\u{540d}".repeat(MAX_NAME_LEN / 3);
    let fleet = ["Mac", &name, &name, &name].map(device);
    for (n, each) in fleet.iter().enumerate() {
        play(each, &format!("own {n}"));
        settled(each, &Unseen(&remote), "alone");
    }
    let asked = conflict(&fleet[0].sync(&remote).unwrap());
    let keep = ConflictResolution::KeepBoth {
        launch_side: ConflictSide::Local,
        remote_rev_id: None,
        fork_set_name: None,
    };
    resolve(&fleet[0], &remote, &asked, &keep).unwrap();
    let kept = sets(&fleet[0]);
    assert_eq!(kept.len(), 4);
    assert!(kept.iter().all(|(name, _)| name.len() <= MAX_NAME_LEN));
    settled(&fleet[1], &remote, "take");
}

// spec: HOST-SAVE-7, HOST-SAVE-11
#[test]
fn a_remote_deletion_keeps_a_local_recovery_snapshot() {
    let remote = MemorySyncTransport::new();
    let (mac, phone) = (device("Mac"), device("Phone"));
    deleted_set(&remote, &mac, &phone);
    settled(&phone, &remote, "delete");
    assert_eq!(sets(&phone).len(), 1);
    let index = ensure_game_sets(&phone.data_dir, &phone.game.id, None).unwrap();
    let copies = list_set_revisions(&phone.data_dir, &index.active_set_id);
    let backup = copies
        .iter()
        .find(|r| r.kind == RevisionKind::PreSync && r.label.as_deref() == Some("Side"))
        .unwrap();
    let sha = &backup.groups[0].files[0].sha256;
    assert_eq!(
        CasStore::new(&phone.data_dir).get_blob(sha).unwrap(),
        b"side"
    );
    assert_eq!(slot(&phone), "main");
}

mod during_transfer;

// spec: HOST-SAVE-11
#[test]
fn a_deletion_waits_until_the_recovery_copy_is_readable() {
    let remote = MemorySyncTransport::new();
    let (mac, phone) = (device("Mac"), device("Phone"));
    deleted_set(&remote, &mac, &phone);
    let cas = CasStore::new(&phone.data_dir);
    let (sha, _) = cas.put_blob("s.sav", b"side").unwrap();
    let blob = phone
        .data_dir
        .join("save-store/blobs")
        .join(&sha[..2])
        .join(format!("{sha}.blob"));
    let bytes = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, b"incomplete").unwrap();
    let failed = phone.sync(&remote);
    assert!(
        failed.is_err() || failed.unwrap().disposition() == ReportDisposition::IncompleteRetryable
    );
    std::fs::write(&blob, bytes).unwrap();
    assert_eq!(sets(&phone).len(), 2);
    settled(&phone, &remote, "retry");
    assert_eq!(sets(&phone).len(), 1);
    assert_eq!(slot(&phone), "main");
}
