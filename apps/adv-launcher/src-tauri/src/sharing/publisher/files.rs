//! Each read names the exact file version advertised by the manifest. The
//! peer never supplies a local path, even when reconnecting after a restart.

use super::private::Exclusions;
use super::{
    Access, BUSY, CHANGED, DENIED, LibraryGame, MISSING, Publisher, Reply, Request, Response, Root,
    edition, local,
};
use crate::covers;
use crate::sharing::protocol::{File, MAX_RANGES, MAX_READ, Range};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
};

const PAGE: usize = 512;
const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 32;
const MAX_TEXT: usize = 64 << 20;
const MAX_SIZE: u64 = 1 << 40;

#[derive(Default)]
pub(super) struct Cache(Mutex<VecDeque<Arc<Manifest>>>);

struct Manifest {
    share: String,
    edition: String,
    files: Vec<File>,
    by_tag: HashMap<String, usize>,
    excludes: Exclusions,
    text: usize,
    size: u64,
}

impl Manifest {
    fn walk(&mut self, dir: &Path, relative: &str, depth: usize) -> Reply<()> {
        let mut names = HashSet::new();
        for item in fs::read_dir(dir).map_err(|_| MISSING)? {
            let item = item.map_err(|_| BUSY)?;
            let name = item.file_name().into_string().map_err(|_| DENIED)?;
            if !local::component(&name) {
                continue;
            }
            let meta = item.metadata().map_err(|_| BUSY)?;
            if meta.file_attributes()
                & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_REPARSE_POINT)
                != 0
            {
                continue;
            }
            let directory = meta.is_dir();
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if self.excludes.contains(&path, &name, directory) {
                continue;
            }
            if self.files.len() >= MAX_ENTRIES
                || depth > MAX_DEPTH
                || name.len() > 255
                || path.len() > 4096
                || !names.insert(name.to_lowercase())
            {
                return Err(DENIED.into());
            }
            let node = match local::open(&item.path(), directory) {
                Ok(node) => node,
                Err(error) if error == DENIED => continue,
                Err(error) => return Err(error),
            };
            let tag = node.stamp.tag(&path);
            let size = if directory { 0 } else { node.stamp.size };
            self.text += path.len() + tag.len();
            self.size = self.size.saturating_add(size);
            if self.text > MAX_TEXT || self.size > MAX_SIZE {
                return Err(DENIED.into());
            }
            if !directory {
                self.by_tag.insert(tag.clone(), self.files.len());
            }
            // Windows records 100 ns intervals since 1601, Store uses Unix seconds.
            let modified = ((node.stamp.modified / 10_000_000) - 11_644_473_600).max(0) as u64;
            self.files.push(File {
                path: path.clone(),
                directory,
                size,
                modified,
                tag,
            });
            if directory {
                self.walk(&item.path(), &path, depth + 1)?;
            }
        }
        Ok(())
    }

    fn page(&self, cursor: u32) -> Reply<Response> {
        let start = cursor as usize;
        if start >= self.files.len() {
            return Err(CHANGED.into());
        }
        let end = (start + PAGE).min(self.files.len());
        Ok(Response::Manifest {
            files: self.files[start..end].to_vec(),
            next: (end < self.files.len()).then_some(end as u32),
        })
    }

    fn read(&self, root: &Root, ranges: &[Range]) -> Reply<Vec<u8>> {
        if ranges.is_empty() || ranges.len() > MAX_RANGES {
            return Err(DENIED.into());
        }
        let mut total = 0;
        let mut selected = Vec::with_capacity(ranges.len());
        for range in ranges {
            let index = *self.by_tag.get(&range.tag).ok_or(CHANGED)?;
            let file = &self.files[index];
            let len = range.length as usize;
            if len == 0
                || len > MAX_READ - total
                || range.offset > file.size
                || u64::from(range.length) > file.size - range.offset
            {
                return Err(DENIED.into());
            }
            total += len;
            selected.push((file, range));
        }
        let mut out = Vec::with_capacity(total);
        for (file, range) in selected {
            let mut path = root.path.clone();
            let mut guards = Vec::new();
            let mut parts = file.path.split('/');
            let leaf = parts.next_back().ok_or(DENIED)?;
            for part in parts {
                path.push(part);
                guards.push(local::open(&path, true)?);
            }
            path.push(leaf);
            let mut node = local::open(&path, false)?;
            if node.stamp.tag(&file.path) != file.tag {
                return Err(CHANGED.into());
            }
            node.file
                .seek(SeekFrom::Start(range.offset))
                .map_err(|_| BUSY)?;
            let start = out.len();
            out.resize(start + range.length as usize, 0);
            node.file
                .read_exact(&mut out[start..])
                .map_err(|_| CHANGED)?;
            if local::stamp(&node.file)? != node.stamp {
                return Err(CHANGED.into());
            }
        }
        Ok(out)
    }
}

impl Cache {
    fn get(
        &self,
        share: &str,
        edition: &str,
        excludes: &Exclusions,
    ) -> Reply<Option<Arc<Manifest>>> {
        let mut cache = self.0.lock().map_err(|_| BUSY)?;
        let Some(i) = cache
            .iter()
            .position(|m| m.share == share && m.edition == edition)
        else {
            return Ok(None);
        };
        let item = cache.remove(i).ok_or(BUSY)?;
        if item.excludes != *excludes {
            return Err(CHANGED.into());
        }
        cache.push_front(Arc::clone(&item));
        Ok(Some(item))
    }

    fn insert(&self, manifest: Manifest) -> Reply<Arc<Manifest>> {
        let mut cache = self.0.lock().map_err(|_| BUSY)?;
        cache.retain(|entry| entry.share != manifest.share);
        let manifest = Arc::new(manifest);
        cache.push_front(Arc::clone(&manifest));
        while cache.len() > 4
            || cache.iter().map(|m| m.files.len()).sum::<usize>() > MAX_ENTRIES
            || cache.iter().map(|m| m.text).sum::<usize>() > MAX_TEXT
        {
            cache.pop_back();
        }
        Ok(manifest)
    }
}

impl Publisher {
    pub(super) fn resource(
        &self,
        peer: &str,
        library: &[LibraryGame],
        request: Request,
    ) -> Reply<(Response, Vec<u8>)> {
        let (share, expected, offline) = match &request {
            Request::Read {
                share,
                edition,
                offline,
                ..
            }
            | Request::Manifest {
                share,
                edition,
                offline,
                ..
            } => (share, edition, *offline),
            Request::Cover { share } => {
                let (_, game, _) = self.lookup(peer, library, share)?;
                let bytes = cover(&self.data, game)?;
                self.rule(peer, share)?;
                return Ok((Response::Bytes, bytes));
            }
            _ => return Err(DENIED.into()),
        };
        let (rule, game, root) = self.lookup(peer, library, share)?;
        if rule.grant.access == Access::Browse || (offline && rule.grant.access != Access::Download)
        {
            return Err(DENIED.into());
        }
        let program = root.program(&game.exe)?;
        if edition(game, &program) != *expected {
            return Err(CHANGED.into());
        }
        let excludes = Exclusions::load(&self.data, game, library)?;
        let fresh = matches!(request, Request::Manifest { cursor: 0, .. });
        let cached = if fresh {
            None
        } else {
            self.cache.get(share, expected, &excludes)?
        };
        let manifest = if let Some(manifest) = cached {
            manifest
        } else {
            if !fresh && matches!(request, Request::Manifest { .. }) {
                return Err(CHANGED.into());
            }
            let mut manifest = Manifest {
                share: share.clone(),
                edition: expected.clone(),
                files: vec![],
                by_tag: HashMap::new(),
                excludes,
                text: 0,
                size: 0,
            };
            manifest.walk(&root.path, "", 0)?;
            if !manifest
                .files
                .iter()
                .any(|f| !f.directory && f.path == game.exe)
                || local::stamp(&program.file)? != program.stamp
            {
                return Err(CHANGED.into());
            }
            self.cache.insert(manifest)?
        };
        let result = match &request {
            Request::Manifest { cursor, .. } => (manifest.page(*cursor)?, Vec::new()),
            Request::Read { ranges, .. } => (Response::Bytes, manifest.read(&root, ranges)?),
            _ => return Err(DENIED.into()),
        };
        // A long first listing must not complete under a revoked grant.
        if self.rule(peer, share)?.grant.access != rule.grant.access {
            return Err(DENIED.into());
        }
        if Exclusions::load(&self.data, game, library)? != manifest.excludes {
            return Err(CHANGED.into());
        }
        Ok(result)
    }
}

fn cover(data: &Path, game: &LibraryGame) -> Reply<Vec<u8>> {
    let name = game
        .custom_cover
        .as_deref()
        .or_else(|| game.vndb.as_ref()?.cover.as_deref())
        .or_else(|| game.works.iter().find_map(|w| w.cover.as_deref()))
        .ok_or(MISSING)?;
    let mime = covers::content_type(name).ok_or(DENIED)?;
    let dir = covers::directory(data);
    let _directory = local::open(&dir, true)?;
    let node = local::open(&dir.join(name), false)?;
    if node.stamp.size > covers::MAX_COVER_BYTES as u64 {
        return Err(DENIED.into());
    }
    let mut bytes = vec![0; node.stamp.size as usize];
    (&node.file).read_exact(&mut bytes).map_err(|_| MISSING)?;
    covers::validate(mime, &bytes).map_err(|_| DENIED)?;
    Ok(bytes)
}
