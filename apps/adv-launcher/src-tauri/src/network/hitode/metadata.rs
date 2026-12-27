//! Import only public catalog identifiers and validated artwork. A paired
//! machine never supplies a filesystem name for artwork or a metadata URL.
use super::{Client, Game, LibraryGame, Path, Reply, Request, Response};
use crate::{
    covers,
    metadata::{self, Novel, Source, Work},
    save_sets, save_sync,
};

pub(super) fn cover(client: &Client, item: &Game) -> Option<(&'static str, Vec<u8>)> {
    if !item.cover {
        return None;
    }
    let (Response::Bytes, bytes) = client
        .request(Request::Cover {
            share: item.share.clone(),
        })
        .ok()?
    else {
        return None;
    };
    let mime = ["image/jpeg", "image/png", "image/webp"]
        .into_iter()
        .find(|mime| covers::validate(mime, &bytes).is_ok())?;
    Some((mime, bytes))
}

pub(super) fn link(game: &mut LibraryGame, keys: &[String]) {
    let find = |prefix: &str| {
        keys.iter()
            .take(8)
            .filter_map(|key| key.strip_prefix(prefix))
            .find(|id| {
                !id.is_empty()
                    && id.len() <= 20
                    && !id.starts_with('0')
                    && id.bytes().all(|b| b.is_ascii_digit())
            })
            .map(str::to_owned)
    };
    let vndb = find("vndb:v").map(|id| format!("v{id}"));
    if let Some(id) = &vndb {
        game.vndb = Some(Novel {
            id: id.clone(),
            title: game.title.clone(),
            ..Novel::default()
        });
    }
    let bangumi = find("bangumi:");
    for (source, id) in [
        (Source::Bangumi, bangumi.clone()),
        (Source::Nextmoe, find("nextmoe:")),
    ] {
        let Some(id) = id else {
            continue;
        };
        game.works.push(Work {
            source,
            id,
            title: game.title.clone(),
            translated: None,
            aliases: Vec::new(),
            released: None,
            developers: Vec::new(),
            intros: Vec::new(),
            image: None,
            cover: None,
            banner_image: None,
            banner: None,
            vndb: vndb.clone(),
            bangumi: if source == Source::Nextmoe {
                bangumi.clone()
            } else {
                None
            },
            steam: None,
        });
    }
}

/// Called once for a fresh library identity, never over a player's selection.
/// Automatic identifiers remain automatic so later catalog edits can rebind.
pub(super) fn bind(data: &Path, game: &LibraryGame, key: Option<&str>) -> Reply<Option<String>> {
    let Some(key) = key else {
        return Ok(None);
    };
    if let Some(expected) = key.strip_prefix("exe:") {
        let actual =
            save_sets::compute_launch_fingerprint(&game.folder.join(&game.exe), game.codepage)
                .map_err(|_| "network_missing")?;
        if expected != actual.exe_sha256 {
            return Err("network_changed".into());
        }
    } else if !metadata::work_keys(game).iter().any(|known| known == key) {
        save_sync::set_work_key_override(data, &game.id, Some(key))?;
        return Ok(Some(game.id.clone()));
    }
    Ok(None)
}

// spec: HOST-SAVE-12, HOST-NET-18
#[test]
fn catalog_ids_survive_without_accepting_urls_or_title_matches() {
    let mut game = LibraryGame {
        title: "A".into(),
        ..LibraryGame::default()
    };
    let keys = ["vndb:v123", "bangumi:34", "nextmoe:45"].map(String::from);
    link(&mut game, &keys);
    assert_eq!(metadata::work_keys(&game), keys);
    assert!(
        game.works
            .iter()
            .all(|w| w.image.is_none() && w.cover.is_none())
    );
    let mut other = LibraryGame {
        title: "A".into(),
        ..LibraryGame::default()
    };
    link(
        &mut other,
        &["vndb:../a".into(), "bangumi:https://example.invalid".into()],
    );
    assert!(metadata::work_keys(&other).is_empty());
}
