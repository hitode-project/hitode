use super::*;
use std::os::windows::fs::OpenOptionsExt;

struct Fixture {
    dir: PathBuf,
    game: LibraryGame,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(new_random_id("native-sets"));
        let game = LibraryGame {
            id: "synthetic".into(),
            title: "Test".into(),
            folder: dir.join("program"),
            exe: "fixture.exe".into(),
            codepage: 932,
            ..Default::default()
        };
        fs::create_dir_all(game.folder.join("savedata")).unwrap();
        fs::write(game.folder.join(&game.exe), b"edition A").unwrap();
        fs::write(game.folder.join("savedata/slot.sav"), b"first").unwrap();
        write_json_atomic(
            &save_sync::sync_dir(&dir).join("device.json"),
            &save_sync::DeviceIdentity {
                version: 1,
                device_id: "test-device".into(),
                device_name: "Fixture".into(),
                custom_name: Some(true),
                platform: "windows".into(),
                created_at: 1,
            },
        )
        .unwrap();
        let mut permissions = windows::Permissions::default();
        permissions.set_file(Anchor::GameDir, "savedata", Some(LocationKind::Directory));
        permissions.write(&dir, &game.id).unwrap();
        let index = ensure_game_sets(&dir, &game.id, None).unwrap();
        let mut meta = load_set_meta(&dir, &index.active_set_id).unwrap();
        meta.profile
            .locations
            .push(crate::save_sets::tests::tracked_dir(
                Anchor::GameDir,
                "savedata",
            ));
        save_set_meta(&dir, &meta).unwrap();
        Self { dir, game }
    }

    fn roots(&self) -> HostRoots<'_> {
        build_roots(&self.dir, Path::new(""), &self.game)
    }

    fn slot(&self) -> PathBuf {
        self.game.folder.join("savedata/slot.sav")
    }

    fn backup(&self) -> Reply<()> {
        backup_core(&self.game, &self.roots(), &NoopRegistryIo)
    }

    fn active(&self) -> SaveSetMeta {
        load_existing_active_set_meta(&self.dir, &self.game.id).unwrap()
    }

    fn backups(&self) -> Vec<SaveRevision> {
        list_set_revisions(&self.dir, &self.active().set_id)
            .into_iter()
            .filter(|r| r.kind != RevisionKind::ActiveHead)
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// spec: HOST-SAVE-14
#[test]
fn exit_backup_is_visible_deduplicated_bounded_and_restorable() {
    let f = Fixture::new();
    f.backup().unwrap();
    f.backup().unwrap();
    let backups = f.backups();
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].label.as_deref(), Some("Automatic backup"));
    assert_eq!(backups[0].origin_device_id.as_deref(), Some("test-device"));
    fs::write(f.slot(), b"second").unwrap();
    let before = restore_backup_core(
        &f.game.id,
        &backups[0].set_id,
        &backups[0].rev_id,
        false,
        &f.roots(),
        &NoopRegistryIo,
    )
    .unwrap();
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    assert_ne!(before.content_digest, backups[0].content_digest);
    for n in 0..8 {
        fs::write(f.slot(), [n]).unwrap();
        f.backup().unwrap();
    }
    assert_eq!(f.backups().len(), MAX_AUTO_BACKUPS_PER_GAME);
    assert!(check_disk_space(&f.slot(), u64::MAX).is_err());
}

// spec: HOST-SAVE-14
#[test]
fn new_set_and_back_preserve_progress_and_block_a_changed_program() {
    let f = Fixture::new();
    let roots = f.roots();
    let exe = f.game.folder.join(&f.game.exe);
    let launch = || prepare_launch_save_set(&f.game, &exe, &roots, &NoopRegistryIo);
    let original = launch().unwrap().0;
    let next = create_save_set_core(
        &f.dir,
        &f.game.id,
        None,
        "Other".into(),
        Some(&original),
        None,
    )
    .unwrap();
    let switch = |set: &str, empty| {
        switch_active_set_core(&f.game.id, set, false, empty, &roots, &NoopRegistryIo)
    };
    assert!(switch(&next.set_id, false).is_err());
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    assert!(switch(&next.set_id, true).unwrap());
    assert!(!f.slot().exists());
    assert_eq!(launch().unwrap().0, next.set_id);
    fs::create_dir_all(f.slot().parent().unwrap()).unwrap();
    fs::write(f.slot(), b"second").unwrap();
    f.backup().unwrap();
    assert!(switch(&original, false).unwrap());
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    assert_eq!(launch().unwrap().0, original);
    fs::write(&exe, b"other edition").unwrap();
    assert_eq!(launch().unwrap_err(), "save_variant_mismatch");
    assert_eq!(f.backup().unwrap_err(), "save_variant_mismatch");
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
}

// spec: HOST-SAVE-7, HOST-SAVE-8, HOST-SAVE-14
#[test]
fn one_shot_return_to_an_empty_set_requires_confirmation_and_keeps_progress() {
    let f = Fixture::new();
    let roots = f.roots();
    let original = f.active().set_id;
    let next = create_save_set_core(
        &f.dir,
        &f.game.id,
        None,
        "Fresh".into(),
        Some(&original),
        None,
    )
    .unwrap();
    let switch = |set: &str, temporary, confirmed| {
        switch_active_set_core(
            &f.game.id,
            set,
            temporary,
            confirmed,
            &roots,
            &NoopRegistryIo,
        )
    };
    switch(&next.set_id, false, true).unwrap();
    assert!(!f.slot().exists());
    switch(&original, true, false).unwrap();
    assert!(delete_save_set_core(&f.dir, &f.game.id, &next.set_id).is_err());
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    fs::write(f.slot(), b"one shot").unwrap();
    let empty = load_set_meta(&f.dir, &next.set_id).unwrap();
    let revisions = list_set_revisions(&f.dir, &next.set_id);
    assert!(empty.head_rev.is_some());
    assert_eq!(visible_head(&empty, &revisions), None);
    assert!(switch(&next.set_id, false, false).is_err());
    assert_eq!(fs::read(f.slot()).unwrap(), b"one shot");
    assert!(has_temporary_revert(&f.dir, &f.game.id));

    // Losing the revision never turns a damaged set into a fresh one.
    let mut damaged =
        load_revision(&f.dir, &next.set_id, empty.head_rev.as_ref().unwrap()).unwrap();
    let good = damaged.clone();
    damaged.content_digest.clear();
    save_revision(&f.dir, &damaged).unwrap();
    assert!(visible_head(&empty, &[damaged]).is_some());
    assert!(switch(&next.set_id, false, true).is_err());
    assert_eq!(fs::read(f.slot()).unwrap(), b"one shot");
    save_revision(&f.dir, &good).unwrap();

    switch(&next.set_id, false, true).unwrap();
    assert!(!has_temporary_revert(&f.dir, &f.game.id));
    let outgoing = load_set_meta(&f.dir, &original).unwrap();
    assert!(outgoing.head_rev.is_some());
    assert_eq!(outgoing.suppressed_push_rev, outgoing.head_rev);
    assert!(!f.slot().exists());
    switch(&original, false, false).unwrap();
    assert!(f.active().suppressed_push_rev.is_none());
    assert_eq!(fs::read(f.slot()).unwrap(), b"one shot");
}

// spec: HOST-SAVE-7, HOST-SAVE-14
#[test]
fn an_unreadable_or_damaged_journal_cannot_look_idle() {
    let f = Fixture::new();
    let id = &f.game.id;
    f.backup().unwrap();
    let backup = f.backups().remove(0);
    let path = pending_tx_path(&f.dir, id).unwrap();
    for unreadable in [false, true] {
        if unreadable {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, b"{").unwrap();
        }
        assert!(matches!(load_pending_tx(&f.dir, id), Some(Err(_))));
        assert!(
            inspect_launch_save_set(
                &f.dir,
                &f.game,
                &f.game.folder.join(&f.game.exe),
                &f.roots()
            )
            .is_err()
        );
        assert!(f.backup().is_err());
        assert!(delete_backup_core(&f.dir, id, &backup.set_id, &backup.rev_id).is_err());
        assert!(
            recover_pending_tx_core(id, RecoveryAction::Retry, &f.roots(), &NoopRegistryIo)
                .is_err()
        );
        assert_eq!(prune_game_revisions(&f.dir, id), 0);
        delete_orphans_core(&f.dir, &[], Some(id)).unwrap();
        assert!(load_revision(&f.dir, &backup.set_id, &backup.rev_id).is_some());
        assert!(path.exists());
    }
}

// spec: HOST-SAVE-7, HOST-SAVE-8, HOST-SAVE-14
#[test]
fn interrupted_one_shot_return_keeps_both_recovery_options() {
    for action in [RecoveryAction::Retry, RecoveryAction::Rollback] {
        let f = Fixture::new();
        let roots = f.roots();
        let id = &f.game.id;
        f.backup().unwrap();
        let original = f.active();
        let target = f.backups().remove(0);
        let mut trial = create_save_set_core(
            &f.dir,
            id,
            None,
            "Trial".into(),
            Some(&original.set_id),
            None,
        )
        .unwrap();
        switch_active_set_core(id, &trial.set_id, true, true, &roots, &NoopRegistryIo).unwrap();
        fs::write(f.slot(), b"private").unwrap();
        let index = ensure_game_sets(&f.dir, id, None).unwrap();
        let change = SelectionChange::new(&index, &original.set_id, false);
        trial = f.active();
        let result = apply_revision_transactional(
            id,
            &mut trial,
            &original,
            &target,
            &roots,
            &NoopRegistryIo,
            &TxOptions {
                op: "switch",
                selection: Some(&change),
                backup_kind: RevisionKind::PreSwitch,
                allow_empty_overwrite: false,
                remove_scope: RemoveScope::All,
                removed: &[],
                extra_reg_imports: &[],
            },
            || Err("interrupted".into()),
        );
        assert_eq!(result.unwrap_err(), "interrupted");
        let tx = load_pending_tx(&f.dir, id).unwrap().unwrap();
        for (set, rev) in tx.dependencies() {
            assert!(delete_backup_core(&f.dir, id, set, rev).is_err());
            assert!(delete_save_set_core(&f.dir, id, set).is_err());
        }
        prune_and_gc(&f.dir, Some(id), Duration::ZERO).unwrap();
        if action == RecoveryAction::Retry {
            // Keep the outgoing metadata readable, but deny replacement.
            let lock = File::options()
                .read(true)
                .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
                .open(set_meta_path(&f.dir, &trial.set_id).unwrap())
                .unwrap();
            assert!(recover_pending_tx_core(id, action, &roots, &NoopRegistryIo).is_err());
            assert!(has_temporary_revert(&f.dir, id));
            assert!(load_pending_tx(&f.dir, id).is_some());
            drop(lock);
        }
        recover_pending_tx_core(id, action, &roots, &NoopRegistryIo).unwrap();
        assert!(load_pending_tx(&f.dir, id).is_none());
        if action == RecoveryAction::Rollback {
            assert_eq!(fs::read(f.slot()).unwrap(), b"private");
            assert!(has_temporary_revert(&f.dir, id));
            switch_active_set_core(id, &original.set_id, false, false, &roots, &NoopRegistryIo)
                .unwrap();
        }
        assert_eq!(fs::read(f.slot()).unwrap(), b"first");
        assert_eq!(f.active().set_id, original.set_id);
        assert!(!has_temporary_revert(&f.dir, id));
        let temp = load_set_meta(&f.dir, &trial.set_id).unwrap();
        assert!(temp.head_rev.is_some());
        assert_eq!(temp.head_rev, temp.suppressed_push_rev);
    }
}

// spec: HOST-SAVE-7, HOST-SAVE-14
#[test]
fn recovery_rechecks_external_process_and_rollback_preserves_original() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    const HELPER: &str = "recovery-fixture.exe";
    let exe = std::env::current_exe().unwrap();
    if exe.file_name().is_some_and(|name| name == HELPER) {
        // Stay alive until the test closes its end of the pipe.
        io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
        return;
    }
    let f = Fixture::new();
    f.backup().unwrap();
    let target = f.backups().remove(0);
    fs::write(f.slot(), b"later").unwrap();
    let lock = File::options()
        .read(true)
        .share_mode(0)
        .open(f.slot())
        .unwrap();
    assert!(f.backup().is_err());
    assert_eq!(f.backups().len(), 1);
    drop(lock);
    let meta = f.active();
    let result = apply_revision_transactional(
        &f.game.id,
        &mut meta.clone(),
        &meta,
        &target,
        &f.roots(),
        &NoopRegistryIo,
        &TxOptions {
            op: "restore",
            selection: None,
            backup_kind: RevisionKind::PreRestore,
            allow_empty_overwrite: false,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &[],
        },
        || Err("interrupted".into()),
    );
    assert_eq!(result.unwrap_err(), "interrupted");
    let tx = load_pending_tx(&f.dir, &f.game.id).unwrap().unwrap();
    for (set, rev) in tx.dependencies() {
        assert!(delete_backup_core(&f.dir, &f.game.id, set, rev).is_err());
    }
    prune_and_gc(&f.dir, Some(&f.game.id), Duration::ZERO).unwrap();
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    assert_eq!(f.backup().unwrap_err(), "save_tx_pending");
    let helper = f.game.folder.join(HELPER);
    if fs::hard_link(&exe, &helper).is_err() {
        fs::copy(&exe, &helper).unwrap();
    }
    let mut child = Command::new(helper)
        .args(["--exact", "save_sets::native::tests::recovery_rechecks_external_process_and_rollback_preserves_original"])
        .current_dir(&f.game.folder)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let running = HostRoots {
        exe: HELPER,
        ..f.roots()
    };
    let recover = |roots: &HostRoots<'_>| {
        recover_pending_tx_core(&f.game.id, RecoveryAction::Rollback, roots, &NoopRegistryIo)
    };
    let blocked = recover(&running);
    assert!(child.wait().unwrap().success());
    assert!(blocked.unwrap_err().contains("running game"));
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    recover(&f.roots()).unwrap();
    assert_eq!(fs::read(f.slot()).unwrap(), b"later");
    assert!(load_pending_tx(&f.dir, &f.game.id).is_none());
}

// spec: HOST-SAVE-11, HOST-SAVE-14
#[test]
fn offline_exits_keep_the_lineage_served_to_a_returning_lan_peer() {
    let f = Fixture::new();
    f.backup().unwrap();
    let start = f.active().head_rev.unwrap();
    for n in 0..4 {
        fs::write(f.slot(), format!("progress {n}")).unwrap();
        f.backup().unwrap();
    }
    let active = f.active();
    assert!(load_revision(&f.dir, &active.set_id, &start).is_none());
    let manifest = save_sync::load_local_remote_revision(
        &f.dir,
        std::slice::from_ref(&f.game),
        active.head_rev.as_deref().unwrap(),
    )
    .unwrap();
    assert!(manifest.recent_ancestors.iter().any(|a| a.rev_id == start));
}

// spec: HOST-SAVE-6, HOST-SAVE-7, HOST-SAVE-13
#[test]
fn invalid_native_revision_never_grants_partial_access() {
    let fixture = Fixture::new();
    let roots = fixture.roots();
    let game = &fixture.game.id;
    let mut profile = SaveProfile::default();
    profile.ignored.push(IgnoredRule {
        anchor: Anchor::GameDir,
        path: "new/ignored.sav".into(),
    });
    let key = r"HKCU\Software\HitodeFixture\Disabled";
    ensure_registry_in_profile(&mut profile, std::iter::once(key), 1);
    profile.registry_keys[0].enabled = false;
    let mut rev = empty_revision("fixture");
    let group = |anchor, path: &str, file: &str| SnapshotGroup {
        group_id: path.into(),
        hint: crate::save_archive::GroupHint {
            anchor,
            path: path.into(),
            kind: LocationKind::Directory,
        },
        files: vec![SnapshotFile {
            rel: file.into(),
            size: 1,
            sha256: sha256_hex(b"x"),
            mtime_ms: 0,
        }],
    };
    rev.groups.push(group(Anchor::GameDir, "new", "valid.sav"));
    let check = |rev: &SaveRevision| {
        assert!(windows::authorize_revision(&roots, game, rev, &[&profile]).is_err());
        let local = windows::Permissions::read(roots.data_dir, game).unwrap();
        assert_eq!(local.private_game_paths().collect::<Vec<_>>(), ["savedata"]);
    };
    for (anchor, path, file) in [
        (Anchor::GameDir, "new", "IGNORED.sav"),
        (Anchor::GameDir, "slots", "run.exe"),
        (Anchor::GameDir, "slots", "data.xp3"),
        (Anchor::GameDir, "slots", "../slot.sav"),
        (Anchor::UserProfile, "Desktop/Game", "slot.sav"),
        (
            Anchor::UserProfile,
            "AppData/Roaming/Microsoft/Game",
            "slot.sav",
        ),
        (Anchor::DriveCRoot, "Windows", "slot.sav"),
    ] {
        rev.groups.push(group(anchor, path, file));
        check(&rev);
        rev.groups.pop();
    }
    for path in [
        key,
        r"HKEY_CURRENT_USER\Software\HitodeFixture\Disabled",
        r"HKLM\Software\Vendor\Title",
        r"HKCU\Software\Vendor",
        r"HKCU\Software\Microsoft\Title",
    ] {
        rev.registry_groups.push(SnapshotRegistryGroup {
            group_id: "settings".into(),
            hint_key: path.into(),
            tree: Default::default(),
        });
        check(&rev);
        rev.registry_groups.clear();
    }
    let junction = std::process::Command::new("cmd.exe")
        .current_dir(roots.game_folder)
        .args(["/d", "/c", "mklink", "/J", "redirect", "savedata"])
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    rev.groups
        .push(group(Anchor::GameDir, "redirect", "slot.sav"));
    check(&rev);
    assert_eq!(fs::read(fixture.slot()).unwrap(), b"first");
}

// spec: HOST-SAVE-7 HOST-SAVE-8
#[test]
fn registry_union_rejects_nested_grants_but_recovers_legacy_backups() {
    let f = Fixture::new();
    let game = &f.game.id;
    let parent = r"HKCU\Software\Vendor\Game";
    let child = r"HKEY_CURRENT_USER\Software\VENDOR\Game\Save";
    let mut local = windows::Permissions::read(&f.dir, game).unwrap();
    let file = f.dir.join("games").join(game).join("windows-saves.json");
    let mut rev = empty_revision("fixture");
    for (a, b) in [(parent, child), (child, parent)] {
        local.set_registry(a, true).unwrap();
        local.write(&f.dir, game).unwrap();
        let before = fs::read(&file).unwrap();
        assert!(
            windows::authorize_removals(
                &f.roots(),
                game,
                &[(Anchor::GameDir, "extra/slot.sav".into())]
            )
            .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), before);
        rev.registry_groups.push(SnapshotRegistryGroup {
            group_id: "reg".into(),
            hint_key: b.into(),
            tree: Default::default(),
        });
        assert!(
            windows::authorize_revision(&f.roots(), game, &rev, &[&SaveProfile::default()])
                .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(fs::read(f.slot()).unwrap(), b"first");
        local.set_registry(a, false).unwrap();
        rev.registry_groups.clear();
    }
    for key in [parent, child] {
        local.set_registry(key, true).unwrap();
        rev.registry_groups.push(SnapshotRegistryGroup {
            group_id: key.into(),
            hint_key: key.into(),
            tree: Default::default(),
        });
    }
    local.write(&f.dir, game).unwrap();
    assert!(windows::authorize_revision(&f.roots(), game, &rev, &[]).is_ok());
}

// spec: HOST-SAVE-7 HOST-SAVE-13
#[test]
fn failed_blob_staging_revokes_new_native_permissions() {
    let f = Fixture::new();
    let game = &f.game.id;
    let file = f.dir.join("games").join(game).join("windows-saves.json");
    let before = fs::read(&file).unwrap();
    let target = f.active();
    let mut rev = empty_revision(&target.set_id);
    rev.registry_groups.push(SnapshotRegistryGroup {
        group_id: "reg".into(),
        hint_key: format!(r"HKCU\Software\{}\Game", new_random_id("HitodeFixture")),
        tree: Default::default(),
    });
    rev.groups.push(SnapshotGroup {
        group_id: "slots".into(),
        hint: crate::save_archive::GroupHint {
            anchor: Anchor::GameDir,
            path: "extra".into(),
            kind: LocationKind::Directory,
        },
        files: vec![SnapshotFile {
            rel: "slot.sav".into(),
            size: 1,
            sha256: sha256_hex(b"x"),
            mtime_ms: 0,
        }],
    });
    let result = apply_revision_transactional(
        game,
        &mut f.active(),
        &target,
        &rev,
        &f.roots(),
        &windows::NativeRegistry { data: &f.dir, game },
        &TxOptions {
            op: "sync",
            selection: None,
            backup_kind: RevisionKind::PreSync,
            allow_empty_overwrite: false,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &[],
        },
        || panic!("cannot commit missing blobs"),
    );
    let error = result.unwrap_err();
    assert!(error.contains("blob"), "{error}");
    assert_eq!(fs::read(file).unwrap(), before);
    assert_eq!(fs::read(f.slot()).unwrap(), b"first");
    assert!(load_pending_tx(&f.dir, game).is_none());
}
