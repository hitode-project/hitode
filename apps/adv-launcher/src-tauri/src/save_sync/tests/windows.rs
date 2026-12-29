//! Real native Windows file and registry IO against a virtual-prefix peer.
use super::*;
use crate::save_archive::PortableRegValue;
use crate::saves::windows::{NativeRegistry, Permissions};
use winreg::{RegKey, enums::*};

/// The unique parent only exists for this test. The fixture cannot address
/// another application's keys, including when an assertion unwinds.
struct TestHive(String);

impl Drop for TestHive {
    fn drop(&mut self) {
        if let Ok(parent) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags("Software", KEY_READ | KEY_WRITE | DELETE | KEY_WOW64_32KEY)
        {
            let _ = parent.delete_subkey_all(&self.0);
        }
    }
}

fn progress(chapter: u32) -> PortableRegTree {
    BTreeMap::from([(
        String::new(),
        vec![PortableRegValue::from_raw(
            "chapter".into(),
            4,
            &chapter.to_le_bytes(),
        )],
    )])
}

// spec: HOST-SAVE-13, HOST-SAVE-15
#[test]
fn remote_save_requires_confirmation_before_native_files_and_registry_round_trip() {
    let remote = MemorySyncTransport::new();
    let phone = TestDevice::new("Phone", "phone", Some("v765"), b"test edition", 932);
    let pc = TestDevice::new("Windows", "desktop", Some("v765"), b"test edition", 936);
    let hive = TestHive(new_random_id("HitodeFixture"));
    let key = format!(r"HKCU\Software\{}\Game", hive.0);
    let native = NativeRegistry {
        data: &pc.data_dir,
        game: &pc.game.id,
    };
    let roots = HostRoots {
        drive_c: Path::new(""),
        ..pc.roots()
    };
    let sync = || sync_game_core(&pc.game, &roots, &native, &remote, &|| false);
    let mut profile = save_sets::load_existing_active_set_meta(&pc.data_dir, &pc.game.id).unwrap();
    profile.profile.locations.clear();
    save_set_meta(&pc.data_dir, &profile).unwrap();

    let mut source =
        save_sets::load_existing_active_set_meta(&phone.data_dir, &phone.game.id).unwrap();
    save_sets::ensure_registry_in_profile(&mut source.profile, std::iter::once(key.as_str()), 1);
    save_set_meta(&phone.data_dir, &source).unwrap();
    phone
        .reg
        .trees
        .lock()
        .unwrap()
        .insert(key.clone(), progress(1));
    phone.write_save("slot.sav", b"first");
    phone.sync(&remote).unwrap();

    let exe = pc.game_dir.join(&pc.game.exe);
    fs::write(&exe, b"a different edition").unwrap();
    assert!(matches!(
        sync().unwrap().outcomes.as_slice(),
        [SetSyncOutcome::CompatForkRequired(_)]
    ));
    assert!(pc.read_save("slot.sav").is_none());
    fs::write(&exe, b"test edition").unwrap();
    let check_blocked = || {
        let report = sync().unwrap();
        assert!(matches!(
            report.outcomes.as_slice(),
            [SetSyncOutcome::Skipped { reason, .. }] if reason == "save_location_confirmation_required"
        ));
        assert!(pc.read_save("slot.sav").is_none());
    };
    check_blocked();
    assert!(pc.read_save("slot.sav").is_none());
    let mut hints = crate::saves::SaveProfile::default();
    Permissions::read(native.data, native.game)
        .unwrap()
        .show_hints(&mut hints);
    assert_eq!(hints.candidates[0].path, "savedata");
    assert_eq!(hints.registry_keys[0].path, key);
    assert!(!hints.registry_keys[0].enabled);
    use crate::saves::windows::needs_review;
    let empty = crate::saves::SaveProfile::default();
    assert!(needs_review(&empty, &hints));
    assert!(!needs_review(&hints, &hints));
    let mut registry_only = hints.clone();
    registry_only.candidates.clear();
    assert!(needs_review(&empty, &registry_only));
    assert!(needs_review(&registry_only, &hints));
    registry_only.registry_keys[0].enabled = true;
    assert!(!needs_review(&empty, &registry_only));
    check_blocked();
    let mut projected = source.profile.clone();
    Permissions::read(native.data, native.game)
        .unwrap()
        .show_hints(&mut projected);
    assert!(projected.locations.is_empty());
    assert_eq!(projected.candidates.len(), 1);
    assert!(!projected.registry_keys[0].enabled);
    let mut consent = Permissions::read(native.data, native.game).unwrap();
    consent.set_file(Anchor::GameDir, "savedata", Some(LocationKind::Directory));
    consent.write(native.data, native.game).unwrap();
    check_blocked();
    let selected = std::slice::from_ref(&key);
    assert!(native.export_trees(selected).is_err());
    consent.set_registry(&key, true).unwrap();
    consent.write(native.data, native.game).unwrap();
    let report = sync().unwrap();
    assert!(matches!(
        report.outcomes.as_slice(),
        [SetSyncOutcome::Pulled {
            materialized: true,
            ..
        }]
    ));
    assert_eq!(pc.read_save("slot.sav").unwrap(), b"first");
    assert_eq!(native.export_trees(selected).unwrap()[&key], progress(1));

    pc.write_save("slot.sav", b"second");
    native
        .restore_trees(selected, &BTreeMap::from([(key.clone(), progress(2))]))
        .unwrap();
    sync().unwrap();
    phone.sync(&remote).unwrap();
    assert_eq!(phone.read_save("slot.sav").unwrap(), b"second");
    assert_eq!(phone.reg.trees.lock().unwrap()[&key], progress(2));

    // A later pull must keep the exact file and registry state it replaces.
    phone.write_save("slot.sav", b"third");
    phone
        .reg
        .trees
        .lock()
        .unwrap()
        .insert(key.clone(), progress(3));
    phone.sync(&remote).unwrap();
    sync().unwrap();
    assert_eq!(pc.read_save("slot.sav").unwrap(), b"third");
    let previous = save_sets::list_set_revisions(native.data, &profile.set_id)
        .into_iter()
        .find(|r| {
            r.kind == RevisionKind::PreSync
                && r.registry_groups.iter().any(|g| g.tree == progress(2))
        })
        .unwrap();
    save_sets::restore_backup_core(
        native.game,
        &profile.set_id,
        &previous.rev_id,
        false,
        &roots,
        &native,
    )
    .unwrap();
    assert_eq!(pc.read_save("slot.sav").unwrap(), b"second");
    assert_eq!(native.export_trees(selected).unwrap()[&key], progress(2));
}
