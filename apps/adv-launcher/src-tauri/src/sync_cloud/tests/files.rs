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
