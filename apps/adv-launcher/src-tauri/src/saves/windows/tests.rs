use super::*;
use crate::save_archive::PortableRegValue;
use crate::save_sets::{HostRoots, RegistryIo};
use crate::saves::{IgnoredRule, windows_observation};
use std::collections::BTreeMap;
use winreg::{RegKey, enums::*};

pub(super) struct Fixture(pub(super) PathBuf);

impl Fixture {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(save_sets::new_random_id("native-saves"));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    pub(super) fn roots(&self) -> HostRoots<'_> {
        HostRoots {
            data_dir: &self.0,
            game_folder: &self.0,
            drive_c: Path::new(""),
            exe: "app.exe",
            program_files: None,
            codepage: 932,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// spec: HOST-SAVE-13
#[test]
fn only_recent_game_local_candidates_are_adopted() {
    let fixture = Fixture::new();
    let roots = fixture.roots();
    let save = roots.game_folder.join("セーブ");
    fs::create_dir(&save).unwrap();
    fs::write(save.join("進行.sav"), b"chapter").unwrap();
    let mut permissions = Permissions::default();
    let mut profile = SaveProfile::default();
    let stale = windows_observation(&roots, &profile, &mut permissions, u64::MAX, false);
    assert!(stale.entries.is_empty());
    assert_eq!(stale.candidates.len(), 1);
    assert!(
        windows_observation(&roots, &profile, &mut permissions, 1, true)
            .entries
            .is_empty()
    );
    let current = windows_observation(&roots, &profile, &mut permissions, 1, false);
    assert_eq!(current.entries[0].path, "セーブ");
    assert_eq!(permissions.files.len(), 1);
    fs::write(save.join("helper.exe"), b"fixture").unwrap();
    assert!(
        windows_observation(&roots, &profile, &mut permissions, 1, false)
            .entries
            .is_empty()
    );
    profile.ignored.push(IgnoredRule {
        anchor: Anchor::GameDir,
        path: "セーブ".into(),
    });
    assert_eq!(
        windows_observation(&roots, &profile, &mut permissions, 1, false),
        Default::default()
    );
}

// spec: HOST-SAVE-13
#[test]
fn native_redirected_folder_and_invalid_components() {
    let fixture = Fixture::new();
    let docs = fixture.0.join("redirected");
    fs::create_dir(&docs).unwrap();
    let rel = relative("documents/Title/slot.sav", "Documents").unwrap();
    let path = beneath(&docs, rel).unwrap();
    assert_eq!(path, docs.join("Title").join("slot.sav"));
    assert_eq!(
        save_sets::rel_under_root(&path, &docs).as_deref(),
        Some(rel)
    );
    for invalid in [
        "../file",
        "other//dir",
        "foo:stream",
        "trailing. ",
        "aux.dat",
        "COM1.sav",
        "x/NUL",
        "x/..",
        "game/./s",
        "x/CONOUT$",
    ] {
        assert!(beneath(&docs, invalid).is_none(), "{invalid}");
    }
    for (prefix, id) in [
        ("AppData/Local", FOLDERID_LocalAppData),
        ("AppData/Roaming", FOLDERID_RoamingAppData),
        ("AppData/LocalLow", FOLDERID_LocalAppDataLow),
        ("Documents", FOLDERID_Documents),
        ("Public/Documents", FOLDERID_PublicDocuments),
        ("Saved Games", FOLDERID_SavedGames),
    ] {
        let path = format!("{prefix}/HitodeFixture/slot.sav");
        assert_eq!(
            resolve(Anchor::UserProfile, &path, &fixture.0),
            known_folder(&id).map(|dir| dir.join("HitodeFixture/slot.sav"))
        );
    }
    assert!(resolve(Anchor::DriveCRoot, "unrelated/file", &fixture.0).is_none());
    assert!(
        resolve(
            Anchor::UserProfile,
            "AppData/Local/Microsoft/file",
            &fixture.0
        )
        .is_none()
    );
}

// spec: HOST-SAVE-13, HOST-SAVE-8
#[test]
fn snapshot_reads_cannot_expand_tracking_outside_a_validated_transaction() {
    let fixture = Fixture::new();
    let data = &fixture.0;
    let anchor = Anchor::UserProfile;
    let path = "Documents/Test/Progress";
    let mut local = Permissions::read(data, "game").unwrap();
    assert!(
        local
            .require(data, "game", anchor, path, LocationKind::Directory)
            .is_err()
    );
    let mut profile = SaveProfile::default();
    Permissions::read(data, "game")
        .unwrap()
        .show_hints(&mut profile);
    assert_eq!(profile.candidates[0].path, path);
    assert!(profile.locations.is_empty());
    local.set_file(anchor, path, Some(LocationKind::Directory));
    local.write(data, "game").unwrap();
    let mut local = Permissions::read(data, "game").unwrap();
    local
        .require(
            data,
            "game",
            anchor,
            &format!("{path}/slot"),
            LocationKind::File,
        )
        .unwrap();
    for other in [
        "Documents/Test",
        "Documents/Test/ProgressMore/file",
        "Documents/Test/Progress/run.exe",
        "Documents/Test/Progress/../bad",
    ] {
        assert!(
            local
                .require(data, "game", anchor, other, LocationKind::File)
                .is_err()
        );
    }
    assert!(Permissions::read(data, "other").unwrap().files.is_empty());
    local.set_file(anchor, path, None);
    assert!(
        local
            .require(data, "game", anchor, path, LocationKind::Directory)
            .is_err()
    );
}

// spec: HOST-SAVE-13
#[test]
fn registry_is_scoped_to_one_approved_user_game() {
    for invalid in [
        r"HKLM\Software\Vendor\Game",
        r"HKCU\Software\Vendor",
        r"HKCU\Software\Microsoft\Game",
        r"HKCU\Software\Classes\Game",
        r"HKCU\Software\Vendor\..\Game",
        r"HKCU\Software\Vendor\\Game",
        "HKCU\\Software\\Vendor\\Game\0suffix",
    ] {
        assert!(logical_key(invalid).is_err(), "{invalid}");
    }
    let fixture = Fixture::new();
    let io = NativeRegistry {
        data: &fixture.0,
        game: "game",
    };
    let root = format!("Software\\{}", save_sets::new_random_id("HitodeFixture"));
    let path = format!("HKCU\\{root}\\Game");
    let selected = std::slice::from_ref(&path);
    assert!(io.export_trees(selected).is_err());
    let mut local = Permissions::read(io.data, io.game).unwrap();
    assert!(local.registry.is_empty());
    assert_eq!(local.registry_hints, selected);
    local.set_registry(&path, true).unwrap();
    local.write(io.data, io.game).unwrap();
    assert!(io.export_trees(selected).unwrap().is_empty());

    let trees = BTreeMap::from([(
        path.clone(),
        BTreeMap::from([
            (
                String::new(),
                vec![PortableRegValue::from_raw(
                    "chapter".into(),
                    4,
                    &7u32.to_le_bytes(),
                )],
            ),
            (
                "Flags".to_owned(),
                vec![PortableRegValue::from_raw(
                    "フラグ".into(),
                    3,
                    &[0, 255, 10],
                )],
            ),
        ]),
    )]);
    assert_eq!(io.restore_trees(selected, &trees).unwrap(), 2);
    // Legacy rollback and retry journals can manage both nested keys.
    let child = format!(r"{path}\Flags");
    local.set_registry(&child, true).unwrap();
    local.write(io.data, io.game).unwrap();
    let nested = [path.clone(), child];
    let backup = io.export_trees(&nested).unwrap();
    io.restore_trees(&nested, &backup).unwrap();
    assert_eq!(backup, io.export_trees(&nested).unwrap());
    io.restore_trees(&nested, &BTreeMap::new()).unwrap();
    assert!(io.export_trees(&nested).unwrap().is_empty());
    io.restore_trees(&nested, &backup).unwrap();
    let result = io.export_trees(selected).unwrap();
    let mut invalid = trees.clone();
    invalid.get_mut(&path).unwrap().insert("..".into(), vec![]);
    let rejected = io.restore_trees(selected, &invalid);
    let after = io.export_trees(selected).unwrap();
    io.restore_trees(selected, &BTreeMap::new()).unwrap();
    let cleared = io.export_trees(selected).unwrap();
    RegKey::predef(HKEY_CURRENT_USER)
        .delete_subkey_with_flags(&root, KEY_WOW64_32KEY)
        .unwrap();
    assert_eq!(trees, result);
    assert!(rejected.is_err());
    assert_eq!(trees, after);
    assert!(cleared.is_empty());
}
