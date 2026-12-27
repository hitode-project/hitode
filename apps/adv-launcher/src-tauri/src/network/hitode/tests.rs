use super::*;
use crate::sharing::protocol::File;

fn listing(path: &str, tag: &str, size: u64, next: Option<u32>) -> Reply<(Response, Vec<u8>)> {
    let files = vec![File {
        path: path.into(),
        directory: false,
        size,
        modified: 10,
        tag: tag.into(),
    }];
    Ok((Response::Manifest { files, next }, Vec::new()))
}

// spec: HOST-NET-1, HOST-NET-6, HOST-NET-16
#[test]
fn pages_have_bounded_names_and_versions_before_any_materialization() {
    let files = manifest(
        |n| match n {
            0 => listing("game.exe", "a", 8192, Some(1)),
            1 => listing("音声/音声.pak", "b", 1u64 << 33, Some(2)),
            2 => listing("empty", "c", 0, None),
            _ => unreachable!(),
        },
        |_| true,
    )
    .unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files[1].version.size, 1u64 << 33);
    for name in [
        "",
        ".",
        "../bad",
        "foo//bad",
        "1\\2",
        "./g",
        "foo/../a",
        "/path",
        concat!("D", ":/file"),
    ] {
        assert!(manifest(|_| listing(name, "a", 1, None), |_| true).is_err());
    }
    assert!(manifest(|_| listing("file", "a", 1, Some(0)), |_| true).is_err());
    assert!(manifest(|_| listing("file", "a", u64::MAX, None), |_| true).is_err());
    for (name, tag) in [("GAME.exe", "b"), ("other.exe", "a"), ("other", "../a")] {
        assert!(
            manifest(
                |n| if n == 0 {
                    listing("game.exe", "a", 6, Some(1))
                } else {
                    listing(name, tag, 8, None)
                },
                |_| true
            )
            .is_err()
        );
    }
    let cancelled = manifest(
        |n| {
            assert_eq!(n, 0);
            listing("game.exe", "a", 4, Some(1))
        },
        |n| n == 0,
    );
    assert_eq!(cancelled.unwrap_err(), "cancelled");
}

// spec: HOST-NET-4, HOST-NET-9
#[test]
fn only_exact_binary_responses_can_fill_a_block() {
    let bytes = |len| checked_bytes(Ok((Response::Bytes, vec![91; len])), 2);
    assert!(bytes(1).is_err());
    assert!(bytes(3).is_err());
    assert_eq!(bytes(2).unwrap(), [91, 91]);
    assert!(checked_bytes(Ok((Response::Accepted, vec![91; 2])), 2).is_err());
    assert_eq!(
        checked_bytes(Err("network_changed".into()), 2)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

// spec: HOST-NET-6, HOST-NET-10
#[test]
fn paired_copies_cannot_enable_folder_writes_when_joined() {
    let root = std::env::temp_dir().join(format!("hitode-paired-{}", new_id().unwrap()));
    let home = Home(root.clone());
    let id = new_id().unwrap();
    let mut origin: Origin =
        serde_json::from_str(r#"{"server":"s","folder":"g","path":"sample"}"#).unwrap();
    assert!(origin.paired.is_none());
    let paired = Paired {
        peer: "peer".into(),
        share: "share".into(),
        edition: "first".into(),
    };
    origin.paired = Some(paired.clone());
    origin.unfinished = Some(true);
    let folder = home.imports().join(&id).join("g");
    fs::create_dir_all(&folder).unwrap();
    home.save_origin(&id, &origin).unwrap();
    let game = LibraryGame {
        id: new_id().unwrap(),
        folder,
        ..LibraryGame::default()
    };
    joined(&home.0, &game).unwrap();
    assert!(home.origin(&id).unwrap().unwrap().unfinished.is_none());
    assert!(!home.dir().join(&id).join("saves").exists());
    let games = vec![game];
    let same = existing(&home, &paired, &games).unwrap().unwrap();
    assert_eq!(same.id, id);
    assert_eq!(same.game.id, games[0].id);
    let mut other = paired.clone();
    other.peer = "another".into();
    assert!(existing(&home, &other, &games).unwrap().is_none());
    other = paired;
    other.edition = "second".into();
    assert!(matches!(existing(&home,&other,&games),Err(e) if e=="network_changed"));
    fs::remove_dir_all(root).unwrap();
}
