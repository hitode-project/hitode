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

// spec: HOST-SAVE-13, HOST-SAVE-7, HOST-SAVE-8
#[test]
fn matched_save_tracks_native_files_and_registry_and_backs_up_first_overwrite() {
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
    pc.write_save("slot.sav", b"untracked");
    let selected = std::slice::from_ref(&key);
    // Ignoring just one file vetoes the entire install, including registry changes.
    profile.profile.ignored.push(crate::saves::IgnoredRule {
        anchor: Anchor::GameDir,
        path: "savedata/slot.sav".into(),
    });
    crate::saves::save_profile(&pc.data_dir, &pc.game.id, &profile.profile).unwrap();
    assert!(matches!(sync().unwrap().outcomes.as_slice(),
        [SetSyncOutcome::Skipped { reason, .. }] if reason.contains("save_location_unavailable")));
    assert_eq!(pc.read_save("slot.sav").unwrap(), b"untracked");
    assert!(!crate::saves::windows::registry_exists(&key).unwrap());
    profile.profile.ignored.clear();
    crate::saves::save_profile(&pc.data_dir, &pc.game.id, &profile.profile).unwrap();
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

    let mut projected = save_sets::load_active_profile(native.data, native.game);
    Permissions::read(native.data, native.game)
        .unwrap()
        .show_hints(&mut projected);
    assert!(projected.candidates.is_empty());
    assert!(projected.locations[0].enabled);
    assert!(projected.registry_keys[0].enabled);
    assert!(
        save_sets::list_set_revisions(native.data, &profile.set_id)
            .iter()
            .any(|r| r.kind == RevisionKind::PreSync
                && r.groups
                    .iter()
                    .flat_map(|g| &g.files)
                    .any(|f| f.sha256 == crate::save_archive::sha256_hex(b"untracked")))
    );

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
