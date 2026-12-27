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
        fs::write(folder.join("game.exe"), b"sample").unwrap();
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
        .edit(|rules| {
            rules.extend(library.iter().map(|game| Rule {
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
    fs::write(f.game.folder.join("game.exe"), b"other").unwrap();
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
