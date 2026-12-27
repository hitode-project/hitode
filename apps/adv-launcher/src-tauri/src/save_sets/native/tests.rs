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

// spec: HOST-SAVE-14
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
    assert!(!f.slot().exists());
    switch(&original, false, false).unwrap();
    assert_eq!(fs::read(f.slot()).unwrap(), b"one shot");
}

// spec: HOST-SAVE-14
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
            backup_kind: RevisionKind::PreRestore,
            allow_empty_overwrite: false,
            remove_scope: RemoveScope::All,
            removed: &[],
            extra_reg_imports: &[],
        },
        || Err("interrupted".into()),
    );
    assert_eq!(result.unwrap_err(), "interrupted");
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
