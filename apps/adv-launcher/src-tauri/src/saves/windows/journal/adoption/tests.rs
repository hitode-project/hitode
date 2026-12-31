use super::*;
use crate::saves::IgnoredRule;

use crate::saves::windows::tests::Fixture;

fn traced(paths: &[&str]) -> Evidence {
    let mut evidence = Evidence {
        coverage: Coverage::Process,
        ..Default::default()
    };
    for path in paths {
        evidence.add(Anchor::GameDir, path.to_string(), true);
    }
    evidence
}

// spec: HOST-SAVE-13, HOST-SAVE-15
#[test]
fn journal_directory_suggestions_need_local_writes_and_cannot_absorb_siblings() {
    let fixture = Fixture::new();
    let roots = fixture.roots();
    let anchor = Anchor::GameDir;
    let dir = fixture.0.join("chapter");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("slot.sav"), b"save").unwrap();
    let mut pending = Permissions::default();
    assert!(
        pending
            .require(
                &fixture.0,
                "game",
                anchor,
                "chapter",
                LocationKind::Directory
            )
            .is_err()
    );
    let profile = SaveProfile::default();
    let run = |evidence: &Evidence| {
        let mut local = Permissions::read(&fixture.0, "game").unwrap();
        let mut obs = Observation::default();
        evidence.adopt(&roots, "game", &[], &profile, &mut local, &mut obs);
        (local, obs)
    };
    let mut watched = Evidence::default();
    watched.add(anchor, "chapter/slot.sav".into(), false);
    assert!(run(&watched).0.files.is_empty());
    let mut evidence = traced(&["chapter/slot.sav"]);
    evidence.coverage = Coverage::Incomplete;
    assert!(run(&evidence).0.files.is_empty());
    evidence.coverage = Coverage::Process;
    let (local, obs) = run(&evidence);
    assert!(local.allows(anchor, "chapter", LocationKind::Directory));
    assert!(local.hints.is_empty());
    assert_eq!(obs.entries[0].observed_files, ["chapter/slot.sav"]);
    fs::write(dir.join("unrelated.dat"), b"other").unwrap();
    let (local, obs) = run(&evidence);
    assert!(!local.allows(anchor, "chapter", LocationKind::Directory));
    assert!(!local.allows(anchor, "chapter/unrelated.dat", LocationKind::File));
    assert!(local.allows(anchor, "chapter/slot.sav", LocationKind::File));
    assert_eq!(obs.entries.len(), 1);
}

// spec: HOST-SAVE-13, HOST-SAVE-15
#[test]
fn process_slots_skip_settings_ignored_files_and_other_games() {
    let fixture = Fixture::new();
    let roots = fixture.roots();
    let anchor = Anchor::GameDir;
    let files = [
        "SAVE001.DAT",
        "config.dat",
        "SAVE003",
        "slot.sav",
        "SAVE004.BIN",
    ];
    for file in files {
        fs::write(fixture.0.join(file), b"fixture").unwrap();
    }
    let mut profile = SaveProfile::default();
    profile.ignored.push(IgnoredRule {
        anchor,
        path: "save003".into(),
    });
    let mut local = Permissions::default();
    let mut obs = Observation::default();
    traced(&files).adopt(&roots, "game", &[], &profile, &mut local, &mut obs);
    assert_eq!(obs.entries.len(), 3);
    assert!(local.allows(anchor, "save001.dat", LocationKind::File));
    assert!(!local.allows(anchor, "config.dat", LocationKind::File));
    assert!(!local.allows(anchor, "SAVE003", LocationKind::File));
    let occupied = Ownership {
        paths: vec![physical_key(fixture.0.join("slot.sav"))],
        ..Default::default()
    };
    assert!(occupied.check(&fixture.0, anchor, "slot.sav").is_err());
    assert!(occupied.check(&fixture.0, anchor, "other.sav").is_ok());
    assert!(!private_parent(
        Anchor::UserProfile,
        "AppData/Roaming/Vendor"
    ));
    assert!(private_parent(
        Anchor::UserProfile,
        "AppData/Roaming/Vendor/Game"
    ));
    assert!(!private_parent(Anchor::UserProfile, "Documents/My Games"));
    assert!(!private_parent(Anchor::ProgramData, "Vendor"));
}

// spec: HOST-SAVE-13, HOST-SAVE-15
#[test]
fn dedicated_save_dir_with_prior_slots_auto_adopts_but_mixed_assets_fall_back() {
    let fixture = Fixture::new();
    let roots = fixture.roots();
    let anchor = Anchor::GameDir;
    let dir = fixture.0.join("savedata");
    fs::create_dir(&dir).unwrap();
    for name in [
        "Save001",
        "Save001GS",
        "Save001.png",
        "Resume.TitleSave-WillPlus",
        "Save001.TitleSave-WillPlus",
        "System.dat",
        "MessageFlag.dat",
        "Save000",
        "Save000GS",
    ] {
        fs::write(dir.join(name), b"save").unwrap();
    }
    let evidence = traced(&[
        "savedata/MessageFlag.dat",
        "savedata/Save000",
        "savedata/Save000GS",
    ]);
    // Previously auto-tracked loose files inside the same dedicated save folder
    // should consolidate cleanly into the parent directory on the next run.
    let mut profile = SaveProfile::default();
    let mut local = Permissions::default();
    for loose in ["savedata/Save000", "savedata/Save000GS"] {
        local.set_file(anchor, loose, Some(LocationKind::File));
        profile.locations.push(crate::saves::TrackedLocation {
            anchor,
            path: loose.into(),
            kind: LocationKind::File,
            source: TrackSource::Auto,
            enabled: true,
            observed_files: vec![loose.into()],
            last_seen_at: 1,
            write_count: 1,
            shared_split: false,
        });
    }
    local.journal.push(TrackedCandidate {
        anchor,
        path: "savedata".into(),
        kind: LocationKind::Directory,
        reason: CandidateReason::GameWrite,
        last_seen_at: 1,
    });
    let mut obs = Observation::default();
    evidence.adopt(&roots, "game", &[], &profile, &mut local, &mut obs);
    assert!(local.allows(anchor, "savedata", LocationKind::Directory));
    assert_eq!(local.files.len(), 1);
    assert!(local.journal.is_empty());
    assert_eq!(obs.entries.len(), 1);
    assert_eq!(obs.entries[0].path, "savedata");
    assert_eq!(obs.entries[0].kind, LocationKind::Directory);

    // Adding a non-save executable prevents directory adoption and falls back to slots.
    fs::write(dir.join("helper.exe"), b"bin").unwrap();
    let fresh_profile = SaveProfile::default();
    let mut mixed_local = Permissions::default();
    let mut mixed_obs = Observation::default();
    evidence.adopt(
        &roots,
        "game",
        &[],
        &fresh_profile,
        &mut mixed_local,
        &mut mixed_obs,
    );
    assert!(!mixed_local.allows(anchor, "savedata", LocationKind::Directory));
    assert!(mixed_local.allows(anchor, "savedata/Save000", LocationKind::File));
    assert!(mixed_local.allows(anchor, "savedata/Save000GS", LocationKind::File));
    assert!(!mixed_local.allows(anchor, "savedata/MessageFlag.dat", LocationKind::File));
}

// spec: HOST-SAVE-13, HOST-SAVE-15
#[test]
fn complete_etw_adopts_game_specific_registry_keys_and_respects_exclusions() {
    use crate::library::LibraryGame;
    use winreg::{RegKey, enums::*};

    struct RegCleanup(String);
    impl Drop for RegCleanup {
        fn drop(&mut self) {
            let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&self.0);
        }
    }

    let fixture = Fixture::new();
    let roots = fixture.roots();
    let vendor = save_sets::new_random_id("HitodeAdoptReg");
    let vendor_rel = format!(r"Software\{vendor}");
    let _cleanup = RegCleanup(vendor_rel.clone());
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let game_a_sub = format!(r"{vendor_rel}\GameA\Sub");
    let game_b = format!(r"{vendor_rel}\GameB");
    hkcu.create_subkey_with_flags(&game_a_sub, KEY_WRITE | KEY_WOW64_32KEY)
        .unwrap();
    hkcu.create_subkey_with_flags(&game_b, KEY_WRITE | KEY_WOW64_32KEY)
        .unwrap();

    let key_a = format!(r"HKCU\Software\{vendor}\GameA");
    let key_a_sub = format!(r"HKCU\Software\{vendor}\GameA\Sub");
    let key_b = format!(r"HKCU\Software\{vendor}\GameB");
    let key_missing = format!(r"HKCU\Software\{vendor}\Missing");
    let key_driver = r"HKCU\Software\NVIDIA Corporation\GameA".to_string();

    // Another game already owns GameB.
    let mut peer_perms = Permissions::default();
    peer_perms.set_registry(&key_b, true).unwrap();
    peer_perms.write(roots.data_dir, "other-game").unwrap();
    let peer = LibraryGame {
        id: "other-game".into(),
        title: "Other".into(),
        folder: fixture.0.join("other"),
        exe: "other.exe".into(),
        ..Default::default()
    };

    let mut evidence = Evidence {
        coverage: Coverage::Incomplete,
        keys: BTreeSet::from([
            key_a.clone(),
            key_a_sub.clone(),
            key_b.clone(),
            key_missing.clone(),
            key_driver.clone(),
        ]),
        ..Default::default()
    };
    let profile = SaveProfile::default();
    let mut local = Permissions::default();
    let mut obs = Observation::default();
    evidence.adopt(
        &roots,
        "game",
        std::slice::from_ref(&peer),
        &profile,
        &mut local,
        &mut obs,
    );
    assert!(local.registry.is_empty() && obs.registry_keys.is_empty());

    // Complete trace collapses GameA\Sub into GameA, skips driver, missing, and peer-owned keys.
    evidence.coverage = Coverage::Process;
    local.registry_hints.push(key_a.clone());
    local.registry_hints.push(key_a_sub.clone());
    evidence.adopt(
        &roots,
        "game",
        std::slice::from_ref(&peer),
        &profile,
        &mut local,
        &mut obs,
    );
    assert_eq!(obs.registry_keys, vec![key_a.clone()]);
    assert_eq!(local.registry, vec![key_a.clone()]);
    assert!(local.registry_hints.is_empty());

    // Disabled key in profile must never be re-enabled or overlapped.
    let mut disabled_profile = SaveProfile::default();
    disabled_profile.registry_keys.push(TrackedRegistryKey {
        path: key_a,
        source: TrackSource::Auto,
        enabled: false,
        last_seen_at: 1,
        shared_conflict: false,
    });
    let mut disabled_local = Permissions::default();
    let mut disabled_obs = Observation::default();
    evidence.adopt(
        &roots,
        "game",
        std::slice::from_ref(&peer),
        &disabled_profile,
        &mut disabled_local,
        &mut disabled_obs,
    );
    assert!(disabled_local.registry.is_empty() && disabled_obs.registry_keys.is_empty());
}
