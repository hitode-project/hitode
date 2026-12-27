//! A paired library publishes immutable editions. This source has no folder
//! write API, and never needs an SMB/WebDAV account. Saves travel separately.
use super::*;
use crate::library::{self, Library};
use crate::sharing::Client;
use crate::sharing::protocol::{Access, Game, MAX_RANGES, MAX_READ, Range, Request, Response};
use std::collections::HashSet;

/// Stable keys for a managed copy. The title never selects a game or its saves.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Paired {
    peer: String,
    share: String,
    edition: String,
}

pub(super) fn require_space(path: &Path, needed: u64) -> Reply<()> {
    if needed > 0
        && crate::save_sets::available_space(path)
            .is_none_or(|bytes| bytes < needed.saturating_add(1 << 20))
    {
        return Err("network_storage".into());
    }
    Ok(())
}

/// A failed acknowledgement leaves the invitation on the host for a retry.
/// The receiver must have a complete local copy of the offered edition.
#[tauri::command]
pub async fn network_accept_shared(app: AppHandle, id: String) -> Reply<()> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    blocking(move || {
        let _files = files;
        let origin = game(&home, &id)?;
        let pair = origin.paired.as_ref().ok_or("network_missing")?;
        let store = network().open(&home, &id, &origin, u64::MAX)?;
        if !offline(&store) {
            return Err("network_incomplete".into());
        }
        let (Response::Accepted, bytes) = pair.source(&home).client.request(Request::Accept {
            share: pair.share.clone(),
            edition: pair.edition.clone(),
        })?
        else {
            return Err("network_unsupported".into());
        };
        if !bytes.is_empty() {
            return Err("network_unsupported".into());
        }
        Ok(())
    })
    .await
}

impl Paired {
    pub(super) fn source(&self, home: &Home) -> LibrarySource {
        LibrarySource {
            paired: self.clone(),
            client: Client::new(&home.0, &self.peer),
        }
    }

    /// Download requests always carry their own access mode, including
    /// retries. Ordinary reads from the same open Store remain play requests.
    pub(super) fn download(
        &self,
        home: &Home,
        id: &str,
        store: &Store,
        library: &[LibraryGame],
        progress: impl Fn(Progress) -> bool,
    ) -> Reply<()> {
        let source = self.source(home);
        let listing = source.listing(true, |files| {
            progress(Progress {
                files,
                bytes: 0,
                total: 0,
            })
        })?;
        if !saves::games_in(home, id, library).any(|game| {
            listing.iter().any(|entry| {
                !entry.directory && store.root().join(&entry.path) == game.folder.join(&game.exe)
            })
        }) {
            return Err("network_missing".into());
        }
        let held = saves::held(home, id, library, store)?;
        store
            .update_except(&listing, held)
            .map_err(|e| e.to_string())?;
        let status = store.status();
        require_space(store.root(), status.total.saturating_sub(status.cached))?;
        store
            .download_batches(
                MAX_RANGES,
                |runs| {
                    let ranges = runs
                        .iter()
                        .map(|run| Range {
                            tag: run.version.tag.clone(),
                            offset: run.offset,
                            length: run.length,
                        })
                        .collect();
                    source.read_ranges(ranges, true).map_err(|error| {
                        if error.kind() == io::ErrorKind::InvalidData {
                            io::Error::other(Trouble::Changed(runs[0].path.to_owned()))
                        } else {
                            error
                        }
                    })
                },
                |bytes| {
                    progress(Progress {
                        files: listing.len(),
                        bytes,
                        total: status.total,
                    })
                },
            )
            .map_err(code)?;
        if !offline(store) {
            return Err("network_incomplete".into());
        }
        Ok(())
    }

    fn validate(&self, game: &Game) -> Reply<()> {
        if self.share != game.share || self.edition != game.edition {
            return Err("network_changed".into());
        }
        if !game.available {
            return Err("network_missing".into());
        }
        if game.access == Access::Browse {
            return Err("network_denied".into());
        }
        if !matches!(game.codepage, 932 | 936 | 950)
            || !valid_path(&game.exe)
            || !game.exe.to_ascii_lowercase().ends_with(".exe")
            || game.title.trim().is_empty()
            || game.title.len() > 2048
            || game.title.chars().any(char::is_control)
            || game
                .work_key
                .as_deref()
                .is_some_and(|key| !crate::save_sync::valid_work_key(key))
        {
            return Err("network_unsupported".into());
        }
        Ok(())
    }
}

pub(super) struct LibrarySource {
    paired: Paired,
    client: Client,
}

fn valid_path(path: &str) -> bool {
    path.len() <= 4096
        && !path.contains([':', '\\'])
        && !path.chars().any(char::is_control)
        && path.split('/').count() <= MAX_DEPTH + 1
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..") && part.len() <= 255 && !part.ends_with(['.', ' '])
        })
}

/// Validate all pages before giving the sparse store any names. A malformed
/// last page must not retire the files of a previously playable copy.
fn manifest(
    mut page: impl FnMut(u32) -> Reply<(Response, Vec<u8>)>,
    mut running: impl FnMut(usize) -> bool,
) -> Reply<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut paths = HashSet::new();
    let mut tags = HashSet::new();
    let mut cursor = 0;
    let mut total = 0u64;
    let mut text = 0usize;
    loop {
        if !running(entries.len()) {
            return Err("cancelled".into());
        }
        let (Response::Manifest { files, next }, tail) = page(cursor)? else {
            return Err("network_unsupported".into());
        };
        if !tail.is_empty() || files.is_empty() || entries.len() + files.len() > MAX_ENTRIES {
            return Err("network_unsupported".into());
        }
        for file in files {
            // Every block has an in-memory age. Bound those allocations and
            // the aggregate path data independently of the page limit.
            total = total.saturating_add(file.size);
            text = text.saturating_add(file.path.len() + file.tag.len());
            if total > 1 << 40
                || text > 64 << 20
                || !valid_path(&file.path)
                || file.tag.len() > 128
                || !file
                    .tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                || file.modified > 253_402_300_799
                || (file.directory && file.size != 0)
                || (!file.directory && (file.tag.is_empty() || !tags.insert(file.tag.clone())))
            {
                return Err("network_unsupported".into());
            }
            if !paths.insert(crate::saves::normalize_nfc(&file.path).to_lowercase()) {
                return Err("network_ambiguous".into());
            }
            entries.push(Entry {
                path: file.path,
                directory: file.directory,
                version: Version {
                    size: file.size,
                    modified: file.modified,
                    tag: file.tag,
                },
            });
        }
        match next {
            Some(n) if n > cursor && n as usize == entries.len() => cursor = n,
            Some(_) => return Err("network_unsupported".into()),
            None => break,
        }
    }
    if !running(entries.len()) {
        return Err("cancelled".into());
    }
    Ok(entries)
}

impl LibrarySource {
    pub(super) fn listing(
        &self,
        offline: bool,
        running: impl FnMut(usize) -> bool,
    ) -> Reply<Vec<Entry>> {
        manifest(
            |cursor| {
                self.client.request(Request::Manifest {
                    share: self.paired.share.clone(),
                    edition: self.paired.edition.clone(),
                    cursor,
                    offline,
                })
            },
            running,
        )
    }

    fn read_ranges(&self, ranges: Vec<Range>, offline: bool) -> io::Result<Vec<u8>> {
        let len: usize = ranges.iter().map(|r| r.length as usize).sum();
        if len == 0 || len > MAX_READ {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let result = self.client.request(Request::Read {
            share: self.paired.share.clone(),
            edition: self.paired.edition.clone(),
            ranges,
            offline,
        });
        checked_bytes(result, len)
    }
}

fn checked_bytes(result: Reply<(Response, Vec<u8>)>, len: usize) -> io::Result<Vec<u8>> {
    match result {
        Ok((Response::Bytes, bytes)) if bytes.len() == len => Ok(bytes),
        Err(error) if !matches!(error.as_str(), "network_missing" | "network_changed") => {
            Err(io::Error::other(error))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

impl Source for LibrarySource {
    fn read(&self, _: &str, version: &Version, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if bytes.len() > MAX_READ
            || offset > version.size
            || bytes.len() as u64 > version.size - offset
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let range = Range {
            tag: version.tag.clone(),
            offset,
            length: bytes.len() as u32,
        };
        bytes.copy_from_slice(&self.read_ranges(vec![range], false)?);
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Added {
    game: LibraryGame,
    /// The managed copy, used for download, pause and freeing blocks.
    id: String,
}

fn existing(home: &Home, paired: &Paired, games: &[LibraryGame]) -> Reply<Option<Added>> {
    for (id, origin) in home.games().map_err(|e| e.to_string())? {
        let Some(old) = &origin.paired else {
            continue;
        };
        if old.peer != paired.peer || old.share != paired.share {
            continue;
        }
        if old.edition != paired.edition {
            return Err("network_changed".into());
        }
        let game = saves::games_in(home, &id, games).next();
        if let Some(game) = game {
            return Ok(Some(Added {
                id,
                game: library::present_game(game.clone()),
            }));
        }
    }
    Ok(None)
}

/// A remote title and a common name like game.exe alone cannot reclaim an
/// archived play history. Allocate a fresh local library identity.
fn register(home: &Home, library: &Mutex<Library>, game: LibraryGame) -> Reply<LibraryGame> {
    let mut library = library.lock().unwrap();
    library.games.push(game.clone());
    if let Err(error) = library.save() {
        library.games.pop();
        return Err(error.to_string());
    }
    // Settle retries this if the origin cannot be written after library.json.
    if let Err(error) = joined(&home.0, &game) {
        log::warn!("network: {error}");
    }
    Ok(library::present_game(game))
}

#[tauri::command]
pub async fn network_add_shared(
    app: AppHandle,
    peer: String,
    share: String,
    edition: String,
    progress: Channel<Progress>,
) -> Reply<Added> {
    let files = app.state::<Activity>().acquire()?;
    let home = Home::of(&app)?;
    let cancelled = network().cancellable();
    blocking(move || {
        let _files = files;
        let paired = Paired {
            peer,
            share,
            edition,
        };
        if let Some(added) = existing(&home, &paired, &saves::library(&app))? {
            return Ok(added);
        }
        let source = paired.source(&home);
        let item = source.client.game(&paired.share)?;
        paired.validate(&item)?;
        let report = |p| {
            let _ = progress.send(p);
        };
        let listing = source.listing(false, |files| {
            report(Progress {
                files,
                bytes: 0,
                total: 0,
            });
            !cancelled.load(Ordering::Acquire)
        })?;
        if !listing.iter().any(|f| f.path == item.exe && !f.directory) {
            return Err("network_missing".into());
        }
        let origin = Origin {
            paired: Some(paired),
            server: String::new(),
            path: item.title.clone(),
            folder: "game".into(),
            last_used: library::now(),
            unfinished: Some(false),
        };
        let game_id = new_id().map_err(|e| e.to_string())?;
        let (id, folder) =
            stage_copy(&home, origin, listing, Box::new(source), &cancelled, report)?;
        let add = || {
            if library::machine(&folder.join(&item.exe)) != "x86" {
                return Err("network_unsupported".into());
            }
            let game = LibraryGame {
                id: game_id,
                title: item.title,
                folder,
                exe: item.exe,
                codepage: item.codepage,
                nsfw: item.nsfw,
                added_at: library::now(),
                ..LibraryGame::default()
            };
            register(&home, &app.state::<Mutex<Library>>(), game)
        };
        match add() {
            Ok(game) => Ok(Added { id, game }),
            Err(error) => {
                if fs::remove_dir_all(home.imports().join(&id)).is_ok() {
                    let _ = forget(&home.0, &id);
                }
                Err(error)
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests;
