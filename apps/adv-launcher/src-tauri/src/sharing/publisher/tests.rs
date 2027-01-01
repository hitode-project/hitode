use super::*;
mod files;

struct Fixture {
    path: PathBuf,
    data: PathBuf,
    game: LibraryGame,
}

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(save_sets::new_random_id("catalog"));
        let data = path.join("data");
        let folder = path.join("private-location");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("game.exe"), crate::sharing::test_program()).unwrap();
        let game = LibraryGame {
            id: "local_id".into(),
            folder: folder.canonicalize().unwrap(),
            title: "Shared title".into(),
            exe: "game.exe".into(),
            codepage: 932,
            ..LibraryGame::default()
        };
        Self { path, data, game }
    }

    fn request(
        &self,
        server: &Publisher,
        peer: &str,
        request: Request,
    ) -> Reply<(Response, Vec<u8>)> {
        server.handle(peer, std::slice::from_ref(&self.game), request)
    }

    fn catalog(&self, server: &Publisher, peer: &str) -> Vec<Game> {
        let (Response::Catalog { games, next }, bytes) = self
            .request(server, peer, Request::Catalog { cursor: 0 })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(next, None);
        assert!(bytes.is_empty());
        games
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// spec: HOST-NET-13, HOST-NET-14
#[test]
fn grants_check_the_program_before_any_offer_without_a_ui_probe() {
    let mut f = Fixture::new();
    let server = Publisher::new(&f.data);
    let path = f.game.folder.join(&f.game.exe);
    let mut arm64 = crate::sharing::test_program();
    arm64[0x84..0x86].copy_from_slice(&0xaa64u16.to_le_bytes());
    for (image, codepage) in [
        (arm64, 932),
        (b"unrecognized".to_vec(), 932),
        (crate::sharing::test_program(), 1252),
    ] {
        fs::write(&path, image).unwrap();
        f.game.codepage = codepage;
        server
            .grant("phone", &f.game, Some(Access::Browse), false)
            .unwrap();
        for (access, offer) in [
            (Access::Play, false),
            (Access::Download, false),
            (Access::Download, true),
        ] {
            assert_eq!(
                server
                    .grant("phone", &f.game, Some(access), offer)
                    .unwrap_err(),
                "network_program_unsupported",
            );
            let rule = server.grants("phone").unwrap().pop().unwrap();
            assert_eq!(rule.access, Access::Browse);
            assert!(!rule.offered);
        }
    }
    fs::write(&path, crate::sharing::compatibility::tests::image64(false)).unwrap();
    f.game.codepage = 932;
    server
        .grant("phone", &f.game, Some(Access::Download), true)
        .unwrap();
    let item = f.catalog(&server, "phone").pop().unwrap();
    assert!(item.offered && item.readiness.machine == "x64" && item.readiness.supported());
    fs::write(
        &path,
        crate::sharing::compatibility::tests::image(Some(true)),
    )
    .unwrap();
    f.game.codepage = 950;
    server
        .grant("phone", &f.game, Some(Access::Download), true)
        .unwrap();
    let item = f.catalog(&server, "phone").pop().unwrap();
    assert!(item.offered && item.readiness.opengl && item.readiness.supported());
}

// spec: HOST-NET-13, HOST-NET-16
#[test]
fn five_hundred_titles_keep_page_order_when_an_offer_is_accepted() {
    let f = Fixture::new();
    let publisher = Publisher::new(&f.data);
    let library: Vec<_> = (0..500)
        .map(|i| LibraryGame {
            id: format!("game-{i}"),
            ..f.game.clone()
        })
        .collect();
    let binding = Root::new(&f.game.folder, &f.data).unwrap().binding();
    publisher
        .edit(|policy| {
            policy.rules.extend(library.iter().map(|game| Rule {
                peer: "phone".into(),
                share: format!("share-{}", game.id),
                binding: binding.clone(),
                grant: Grant {
                    game_id: game.id.clone(),
                    access: Access::Play,
                    offered: false,
                },
            }));
            Ok(())
        })
        .unwrap();
    publisher
        .grant("phone", &library[499], Some(Access::Download), true)
        .unwrap();
    let mut cursor = 0;
    let mut seen = std::collections::HashSet::new();
    loop {
        let Response::Catalog { games, next } =
            publisher.catalog("phone", &library, cursor).unwrap()
        else {
            panic!()
        };
        assert!(games.len() <= PAGE);
        if cursor == 0 {
            let first = &games[0];
            assert!(first.offered);
            assert_eq!(first.share, "share-game-499");
            publisher
                .handle(
                    "phone",
                    &library,
                    Request::Accept {
                        share: first.share.clone(),
                        edition: first.edition.clone(),
                    },
                )
                .unwrap();
        }
        for game in games {
            assert!(seen.insert(game.share));
        }
        let Some(next) = next else { break };
        assert!(next > cursor);
        cursor = next;
    }
    assert_eq!(seen.len(), library.len());
}

// spec: HOST-NET-13
#[test]
fn catalog_is_per_device_persistent_and_has_no_host_paths() {
    let f = Fixture::new();
    let server = Publisher::new(&f.data);
    assert!(f.catalog(&server, "phone").is_empty());
    server
        .grant("phone", &f.game, Some(Access::Download), true)
        .unwrap();
    let server = Publisher::new(&f.data);
    let item = f.catalog(&server, "phone").pop().unwrap();
    assert!(item.available && item.offered);
    let json = serde_json::to_string(&item).unwrap();
    assert!(!json.contains("private-location") && !json.contains("local_id"));
    assert!(f.catalog(&server, "other").is_empty());
    let accept = Request::Accept {
        share: item.share,
        edition: item.edition,
    };
    assert_eq!(
        f.request(&server, "other", accept.clone()).unwrap_err(),
        DENIED
    );
    assert!(matches!(
        f.request(&server, "phone", accept.clone()),
        Ok((Response::Accepted, _))
    ));
    assert!(!server.grants("phone").unwrap()[0].offered);
    server.revoke_peer("phone").unwrap();
    assert!(f.catalog(&Publisher::new(&f.data), "phone").is_empty());
    assert_eq!(f.request(&server, "phone", accept).unwrap_err(), DENIED);
}

// spec: HOST-NET-13
#[test]
fn detached_and_replaced_folders_do_not_publish_new_files() {
    let f = Fixture::new();
    let server = Publisher::new(&f.data);
    server
        .grant("phone", &f.game, Some(Access::Play), false)
        .unwrap();
    let original = f.catalog(&server, "phone").pop().unwrap();
    fs::rename(&f.game.folder, f.path.join("old")).unwrap();
    assert!(!f.catalog(&server, "phone")[0].available);
    fs::create_dir(&f.game.folder).unwrap();
    fs::write(
        f.game.folder.join("game.exe"),
        crate::sharing::test_program(),
    )
    .unwrap();
    assert!(!f.catalog(&server, "phone")[0].available);
    server
        .grant("phone", &f.game, Some(Access::Play), false)
        .unwrap();
    assert_ne!(f.catalog(&server, "phone")[0].share, original.share);
}

// spec: HOST-NET-13
#[test]
fn broken_or_invalid_grants_fail_closed() {
    let mut f = Fixture::new();
    let server = Publisher::new(&f.data);
    assert!(
        server
            .grant("phone", &f.game, Some(Access::Browse), true)
            .is_err()
    );
    f.game.exe = "../game.exe".into();
    assert!(
        server
            .grant("phone", &f.game, Some(Access::Play), false)
            .is_err()
    );
    fs::write(f.data.join("library-shares.json"), b"invalid").unwrap();
    let server = Publisher::new(&f.data);
    assert!(server.grants("phone").is_err());
    assert!(server.revoke_peer("phone").is_err());
}

// spec: HOST-NET-13 HOST-NET-14 HOST-NET-15
#[test]
fn full_library_tracks_new_titles_and_respects_exclusions_after_restart() {
    let mut f = Fixture::new();
    let server = Publisher::new(&f.data);
    server.share_library("phone").unwrap();
    assert_eq!(f.catalog(&server, "phone")[0].access, Access::Download);
    server.grant("phone", &f.game, None, false).unwrap();
    let server = Publisher::new(&f.data);
    assert!(f.catalog(&server, "phone").is_empty());
    f.game.id = "new_game".into();
    f.game.codepage = 1252;
    assert!(f.catalog(&server, "phone").is_empty());
    assert!(server.grants("phone").unwrap().is_empty());
    f.game.codepage = 932;
    assert_eq!(f.catalog(&server, "phone")[0].access, Access::Download);
    f.game.codepage = 1252;
    let item = f.catalog(&server, "phone").pop().unwrap();
    assert_eq!(item.access, Access::Browse);
    assert!(
        f.request(
            &server,
            "phone",
            Request::Manifest {
                share: item.share,
                edition: item.edition,
                cursor: 0,
                offline: true,
            }
        )
        .is_err()
    );
    server.revoke_peer("phone").unwrap();
    assert!(!server.permissions("phone").unwrap().full_library);
    assert!(server.permissions("phone").unwrap().excluded.is_empty());
    assert!(f.catalog(&server, "phone").is_empty());
}

// spec: HOST-NET-14 HOST-NET-15
#[test]
fn system_icon_folder_is_allowed_and_hardlinked_program_reports_distinct_error() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_SYSTEM, GetFileAttributesW, SetFileAttributesW,
    };
    let f = Fixture::new();
    let server = Publisher::new(&f.data);
    let wide: Vec<u16> = f.game.folder.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: NUL-terminated path valid for the duration of the call.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    assert_ne!(attrs, u32::MAX);
    assert_ne!(
        unsafe { SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_SYSTEM) },
        0
    );
    let ready = server.readiness(&f.game).unwrap();
    assert!(ready.supported());
    server
        .grant("phone", &f.game, Some(Access::Download), true)
        .unwrap();
    // Restore attribute so TempDir cleanup always succeeds.
    let _ = unsafe { SetFileAttributesW(wide.as_ptr(), attrs) };

    let sibling = f.path.join("hardlink-copy.exe");
    fs::hard_link(f.game.folder.join(&f.game.exe), &sibling).unwrap();
    assert_eq!(server.readiness(&f.game).unwrap_err(), HARDLINK);
    assert_eq!(
        server
            .grant("phone", &f.game, Some(Access::Download), true)
            .unwrap_err(),
        HARDLINK
    );
}
