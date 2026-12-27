use super::*;

pub(super) fn input(root: &Path) -> CloudConfigureInput {
    CloudConfigureInput {
        enabled: true,
        backend: CloudBackendConfig::Directory {
            path: root.to_string_lossy().into_owned(),
        },
        encrypt: true,
        auto_sync_on_launch: true,
        auto_sync_on_exit: true,
        webdav_password: None,
        s3_secret_access_key: None,
        passphrase: Some("synthetic repository fixture".into()),
        clear_passphrase: false,
    }
}

pub(super) fn run(d: &TestCloudDevice) -> Result<GameSyncReport, String> {
    sync_game_over_cloud_with_activity(&d.game, &d.roots(), &NoopRegistryIo, &|| false, None, true)
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-21
#[test]
fn encrypted_folder_survives_device_disconnect_and_refuses_a_replaced_repository() {
    let a = TestCloudDevice::new("dir_source", "Phone", "v133");
    let b = TestCloudDevice::new("dir_target", "Tablet", "v133");
    let path = a.root.join("shared");
    fs::create_dir(&path).unwrap();
    assert!(
        !test_cloud_connection(&a.data_dir, Some(input(&path)))
            .unwrap()
            .repo_existed
    );
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    for d in [&a, &b] {
        configure_cloud(&d.data_dir, input(&path)).unwrap();
        assert!(export_cloud_bundle(&d.data_dir, None).is_err());
    }
    a.write_save("one.sav", b"first progress");
    run(&a).unwrap();
    assert!(
        get_cloud_status(&a.data_dir)
            .unwrap()
            .known_repo_id
            .is_some()
    );
    run(&b).unwrap();
    assert_eq!(b.read_save("one.sav"), b"first progress");
    b.write_save("one.sav", b"second progress");
    run(&b).unwrap();
    run(&a).unwrap();
    assert_eq!(a.read_save("one.sav"), b"second progress");
    fs::rename(&path, a.root.join("previous")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(run(&a).is_err());
    assert!(!path.join("repo.json").exists());
    assert_eq!(a.read_save("one.sav"), b"second progress");
}

// spec: HOST-SAVE-21
#[test]
fn a_repository_path_cannot_escape_a_selected_share() {
    for path in ["../elsewhere", "a/../b", "a//b", "a\\b", "a:b"] {
        assert!(
            validate_and_normalize_backend(CloudBackendConfig::Smb {
                server: "host".into(),
                share: "saves".into(),
                folder: path.into(),
                username: String::new()
            })
            .is_err()
        );
    }
    assert!(
        validate_and_normalize_backend(CloudBackendConfig::Directory {
            path: "relative".into()
        })
        .is_err()
    );
}

// spec: HOST-SAVE-10, HOST-SAVE-22
#[test]
fn additional_slots_keep_legacy_settings_and_never_remove_repository_data() {
    let device = TestCloudDevice::new("slots", "Host", "v901");
    let data = &device.data_dir;
    let configure = |path: &Path| profiles::configure(data, None, input(path));
    let primary = device.root.join("primary");
    let extra = device.root.join("extra");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&extra).unwrap();
    assert!(configure(&extra).is_err());
    configure_cloud(data, input(&primary)).unwrap();
    let old = fs::read(cloud_config_path(data)).unwrap();
    assert!(configure(&primary).is_err());
    let mut invalid = input(&extra);
    invalid.passphrase = None;
    assert!(profiles::configure(data, None, invalid).is_err());
    assert!(profiles::list(data).unwrap().is_empty());
    configure(&extra).unwrap();
    assert!(configure(&extra).is_err());
    assert!(clear_cloud_config(data).is_err());
    assert!(configure_cloud(data, input(&extra)).is_err());
    assert!(profiles::remove(data, "../invalid").is_err());
    assert_eq!(fs::read(cloud_config_path(data)).unwrap(), old);
    device.write_save("slot.sav", b"first");
    run(&device).unwrap();
    let slot = profiles::list(data).unwrap().pop().unwrap();
    assert!(slot.error.is_none());
    assert!(slot.status.known_repo_id.is_some());
    assert_ne!(
        slot.status.known_repo_id,
        get_cloud_status(data).unwrap().known_repo_id
    );
    let mut edit = input(&extra);
    edit.passphrase = None;
    profiles::configure(data, Some(&slot.id), edit).unwrap();
    assert!(profiles::configure(data, Some(&slot.id), input(&device.root)).is_err());
    for i in 0..6 {
        configure(&device.root.join(format!("extra_{i}"))).unwrap();
    }
    assert!(configure(&device.root.join("ninth")).is_err());
    for slot in profiles::list(data).unwrap() {
        profiles::remove(data, &slot.id).unwrap();
    }
    clear_cloud_config(data).unwrap();
    for dir in [primary, extra] {
        assert!(dir.join("repo.json").is_file());
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn offline_primary_does_not_starve_backups_or_acknowledge_partial_delivery() {
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let desktop = TestCloudDevice::new("routes", "Desktop", "v902");
    let phone = TestCloudDevice::new("backup", "Phone", "v902");
    let tablet = TestCloudDevice::new("primary", "Tablet", "v902");
    let a = desktop.root.join("a");
    let b = desktop.root.join("b");
    let offline = desktop.root.join("offline");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(&desktop.data_dir, input(&a)).unwrap();
    profiles::configure(&desktop.data_dir, None, input(&b)).unwrap();
    configure_cloud(&phone.data_dir, input(&b)).unwrap();
    configure_cloud(&tablet.data_dir, input(&a)).unwrap();
    desktop.write_save("slot.sav", b"start");
    assert_eq!(run(&desktop).unwrap().disposition(), Confirmed);
    fs::rename(&a, &offline).unwrap();
    desktop.write_save("slot.sav", b"offline");
    assert_eq!(run(&desktop).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(list_pending_cloud(&desktop.data_dir).len(), 1);
    run(&phone).unwrap();
    assert_eq!(phone.read_save("slot.sav"), b"offline");
    phone.write_save("slot.sav", b"later");
    run(&phone).unwrap();
    assert_eq!(run(&desktop).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(desktop.read_save("slot.sav"), b"later");
    assert_eq!(list_pending_cloud(&desktop.data_dir).len(), 1);
    fs::rename(&offline, &a).unwrap();
    assert_eq!(run(&desktop).unwrap().disposition(), Confirmed);
    assert!(list_pending_cloud(&desktop.data_dir).is_empty());
    run(&tablet).unwrap();
    assert_eq!(tablet.read_save("slot.sav"), b"later");
}
