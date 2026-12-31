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
