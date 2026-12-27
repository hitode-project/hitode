use super::protocol::{Game, Request, Response};
use crate::sync_lan::LanPeerTransport;
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(crate) struct Client {
    data: PathBuf,
    peer: String,
    session: Mutex<Option<LanPeerTransport>>,
}

impl Client {
    pub(crate) fn new(data: &Path, peer: &str) -> Self {
        Self {
            data: data.to_owned(),
            peer: peer.to_owned(),
            session: Mutex::new(None),
        }
    }

    pub(crate) fn request(&self, req: Request) -> Result<(Response, Vec<u8>), String> {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let retry = session.is_some();
        if session.is_none() {
            *session = Some(LanPeerTransport::for_library(&self.data, &self.peer)?);
        }
        let result = session.as_ref().unwrap().library(&req);
        if matches!(&result,Err(err) if err=="network_unreachable") {
            *session = None;
            if retry {
                let next = LanPeerTransport::for_library(&self.data, &self.peer)?;
                let result = next.library(&req);
                *session = Some(next);
                return result;
            }
        }
        result
    }

    pub(crate) fn catalog(&self, cursor: u32) -> Result<(Vec<Game>, Option<u32>), String> {
        let (Response::Catalog { games, next }, bytes) =
            self.request(Request::Catalog { cursor })?
        else {
            return Err("network_unsupported".into());
        };
        let mut shares = std::collections::HashSet::new();
        if !bytes.is_empty()
            || games.len() > super::protocol::PAGE
            || next.is_some_and(|n| n <= cursor || n > 200_000 || n - cursor != games.len() as u32)
            || games.iter().any(|game| {
                !shares.insert(&game.share)
                    || !(Request::Cover {
                        share: game.share.clone(),
                    })
                    .valid()
                    || game.title.len() > 2048
                    || game.title.chars().any(char::is_control)
                    || (game.available
                        && !(Request::Accept {
                            share: game.share.clone(),
                            edition: game.edition.clone(),
                        })
                        .valid())
            })
        {
            return Err("network_unsupported".into());
        }
        Ok((games, next))
    }

    pub(crate) fn game(&self, share: &str) -> Result<Game, String> {
        let mut cursor = 0;
        loop {
            let (games, next) = self.catalog(cursor)?;
            if let Some(game) = games.into_iter().find(|game| game.share == share) {
                return Ok(game);
            }
            cursor = next
                .filter(|n| *n > cursor && *n <= 200_000)
                .ok_or("network_missing")?;
        }
    }
}
