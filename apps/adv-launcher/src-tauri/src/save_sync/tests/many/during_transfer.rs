//! Simulate a file manager finishing a copy between the two locked phases.
use super::*;
use std::cell::Cell;

fn copy_during_transfer(d: &TestDevice) -> impl Fn() -> bool + '_ {
    let started = Cell::new(false);
    move || {
        if started.replace(true) {
            play(d, "copied");
        }
        false
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn conflict_sizes_follow_the_compared_manifests() {
    let store = MemorySyncTransport::new();
    let pc = device("PC");
    let phone = device("Phone");
    play(&pc, "mine");
    play(&phone, "theirs");
    settled(&phone, &store, "first");
    let choice = conflict(&pc.sync(&store).unwrap());
    let local = choice.local.unwrap();
    let remote = &choice.remote_branches[0];
    assert_eq!((local.file_count, local.total_bytes), (Some(1), Some(4)));
    assert_eq!((remote.file_count, remote.total_bytes), (Some(1), Some(6)));
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn a_copy_during_pull_becomes_a_local_branch() {
    let store = MemorySyncTransport::new();
    let pc = device("PC");
    let phone = device("Phone");
    play(&pc, "base");
    settled(&pc, &store, "base");
    settled(&phone, &store, "base");
    play(&phone, "progress");
    settled(&phone, &store, "progress");
    let report = sync_game_core(
        &pc.game,
        &pc.roots(),
        &pc.reg,
        &store,
        &copy_during_transfer(&pc),
    )
    .unwrap();
    assert_eq!(slot(&pc), "copied");
    assert_eq!(report.disposition(), ReportDisposition::IncompleteRetryable);
    conflict(&pc.sync(&store).unwrap());
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn a_copy_during_resolution_invalidates_the_old_choice() {
    let store = MemorySyncTransport::new();
    let pc = device("PC");
    let phone = device("Phone");
    play(&pc, "mine");
    play(&phone, "theirs");
    settled(&phone, &store, "first");
    let choice = conflict(&pc.sync(&store).unwrap());
    let result = resolve_conflict_core(
        &pc.game,
        &choice,
        &ConflictResolution::UseRemote { rev_id: None },
        &pc.roots(),
        &pc.reg,
        &store,
        &copy_during_transfer(&pc),
    );
    assert_eq!(slot(&pc), "copied");
    assert!(result.is_err());
    conflict(&pc.sync(&store).unwrap());
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn an_incoming_set_during_a_remote_only_choice_cannot_be_shadowed() {
    let store = MemorySyncTransport::new();
    let pc = device("PC");
    let phone = device("Phone");
    let tablet = device("Tablet");
    let one = phone.create_populated_set(WORK, "side", SLOT, b"one");
    let mut two = tablet.create_populated_set(WORK, "side", SLOT, b"two");
    two.sync_set_id.clone_from(&one.sync_set_id);
    save_set_meta(&tablet.data_dir, &two).unwrap();
    settled(&phone, &Unseen(&store), "phone");
    settled(&tablet, &Unseen(&store), "tablet");
    let choice = pc
        .sync(&store)
        .unwrap()
        .outcomes
        .into_iter()
        .find_map(|o| match o {
            SetSyncOutcome::Conflict(c) => Some(*c),
            _ => None,
        })
        .unwrap();
    assert!(choice.local_set_id.is_none());
    let mut incoming = pc.create_populated_set(WORK, "from LAN", SLOT, b"late");
    incoming.sync_set_id.clone_from(&one.sync_set_id);
    save_set_meta(&pc.data_dir, &incoming).unwrap();
    assert!(
        resolve(
            &pc,
            &store,
            &choice,
            &ConflictResolution::UseRemote { rev_id: None }
        )
        .is_err()
    );
    let idx = ensure_game_sets(&pc.data_dir, &pc.game.id, None).unwrap();
    assert_eq!(idx.set_ids.len(), 2);
}

// spec: HOST-SAVE-8, HOST-SAVE-11
#[test]
fn retrying_after_a_durable_fork_keeps_the_original_and_reuses_the_copy() {
    let store = MemorySyncTransport::new();
    let pc = device("PC");
    let phone = device("Phone");
    play(&pc, "mine");
    play(&phone, "theirs");
    settled(&phone, &store, "first");
    let choice = conflict(&pc.sync(&store).unwrap());
    let outcome = ConflictResolution::KeepBoth {
        launch_side: ConflictSide::Local,
        remote_rev_id: None,
        fork_set_name: Some("kept".into()),
    };
    let incoming = store
        .get_revision(&choice.remote_branches[0].rev_id)
        .unwrap()
        .unwrap();
    let identity = load_or_create_device_identity(&pc.data_dir).unwrap();
    let (fork, _, _) = create_or_reuse_fork_set(
        &pc.data_dir,
        &pc.game.id,
        WORK,
        "kept".into(),
        incoming.groups,
        incoming.registry_groups,
        incoming.total_bytes,
        incoming.content_digest,
        incoming.compat,
        (&identity.device_id, &identity.device_name),
        library::now(),
        &choice.sync_set_id,
    )
    .unwrap();
    // Simulate restart at the boundary before the original set can be advanced.
    assert_eq!(slot(&pc), "mine");
    let result = resolve(&pc, &store, &choice, &outcome).unwrap();
    assert_eq!(result.fork_set_ids, [fork.set_id]);
    assert_eq!(sets(&pc).len(), 2);
}
