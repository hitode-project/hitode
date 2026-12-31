use super::*;

// spec: HOST-SAVE-11
#[test]
fn audit_same_identity_late_branch_during_single_resolve() {
    let pc = TestCloudDevice::new("a", "A", "v501");
    let copy = TestCloudDevice::new("b", "B", "v501");
    let third = TestCloudDevice::new("c", "C", "v501");
    let folder = pc.root.join("repo");
    fs::create_dir(&folder).unwrap();
    for d in [&pc, &copy, &third] {
        configure_cloud(&d.data_dir, input(&folder)).unwrap();
    }
    fs::copy(
        pc.data_dir.join("saves-sync/device.json"),
        copy.data_dir.join("saves-sync/device.json"),
    )
    .unwrap();
    copy.write_save("a.sav", b"remote1");
    run(&copy).unwrap();
    pc.write_save("a.sav", b"local");
    let report = run(&pc).unwrap();
    let [SetSyncOutcome::Conflict(conf)] = report.outcomes.as_slice() else {
        panic!("no conflict {report:?}")
    };
    copy.write_save("a.sav", b"remote2");
    assert_eq!(
        run(&copy).unwrap().disposition(),
        save_sync::ReportDisposition::Confirmed
    );
    let late = audit_heads(&copy).works["vndb:v501"]["default"]
        .head_rev
        .clone();
    assert_ne!(late, conf.remote_branches[0].rev_id);
    let g = audit_open(&pc);
    let resolve = g.resolve(|t| {
        save_sync::resolve_conflict_core(
            &pc.game,
            conf,
            &ConflictResolution::KeepLocal,
            &pc.roots(),
            &NoopRegistryIo,
            t,
            &|| false,
        )
    });
    assert!(resolve.unwrap_err().contains("stale"));
    assert_eq!(
        audit_heads(&pc).works["vndb:v501"]["default"].head_rev,
        late
    );
    assert_eq!(pc.read_save("a.sav"), b"local");
    assert_eq!(
        run(&pc).unwrap().disposition(),
        save_sync::ReportDisposition::NeedsResolution
    );
    run(&third).unwrap();
    assert_eq!(third.read_save("a.sav"), b"remote2");
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn another_repository_advancing_invalidates_a_choice_even_after_refresh() {
    let pc = TestCloudDevice::new("pc", "Desktop", "v510");
    let first = TestCloudDevice::new("one", "Phone", "v510");
    let last = TestCloudDevice::new("two", "Tablet", "v510");
    for (i, peer) in [&first, &last].into_iter().enumerate() {
        let dir = peer.root.join("repo");
        fs::create_dir(&dir).unwrap();
        configure_cloud(&peer.data_dir, input(&dir)).unwrap();
        if i == 0 {
            configure_cloud(&pc.data_dir, input(&dir)).unwrap();
        } else {
            profiles::configure(&pc.data_dir, None, input(&dir)).unwrap();
        }
        peer.write_save("a.sav", &[i as u8]);
        run(peer).unwrap();
    }
    pc.write_save("a.sav", b"desktop");
    let ask = || {
        let report = run(&pc).unwrap();
        let [SetSyncOutcome::Conflict(c)] = report.outcomes.as_slice() else {
            panic!("missing multi-store conflict: {report:?}");
        };
        assert_eq!(c.remote_branches.len(), 2);
        c.clone()
    };
    let old = ask();
    last.write_save("a.sav", b"new tablet chapter");
    run(&last).unwrap();
    // The latest local cache is no longer what the first dialog displayed.
    let fresh = ask();
    let choose = |c: &save_sync::SyncConflict| {
        audit_open(&pc).resolve(|t| {
            save_sync::resolve_conflict_core(
                &pc.game,
                c,
                &ConflictResolution::KeepBoth {
                    launch_side: save_sync::ConflictSide::Local,
                    remote_rev_id: None,
                    fork_set_name: None,
                },
                &pc.roots(),
                &NoopRegistryIo,
                t,
                &|| false,
            )
        })
    };
    assert!(choose(&old).unwrap_err().contains("stale"));
    assert_eq!(pc.read_save("a.sav"), b"desktop");
    assert_eq!(choose(&fresh).unwrap().fork_set_ids.len(), 2);
    assert_eq!(
        run(&pc).unwrap().disposition(),
        save_sync::ReportDisposition::Confirmed
    );
}
