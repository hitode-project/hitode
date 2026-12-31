//! Each read names the exact file version advertised by the manifest. The
//! peer never supplies a local path, even when reconnecting after a restart.

use super::private::Exclusions;
use super::{
    Access, BUSY, CHANGED, DENIED, HARDLINK, LibraryGame, MISSING, Publisher, Reply, Request,
    Response, Root, local, program_tag,
};
use crate::covers;
use crate::sharing::protocol::{File, MAX_RANGES, MAX_READ, Range};
use sha2::{Digest, Sha256};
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
    binding: String,
    program: String,
    watch: Option<local::Watch>,
    edition: String,
    files: Vec<File>,
    by_tag: HashMap<String, usize>,
    excludes: Exclusions,
    text: usize,
    size: u64,
}

impl Manifest {
    fn build(
        game: &LibraryGame,
        root: &Root,
        program: &local::Open,
        excludes: Exclusions,
    ) -> Reply<Self> {
        let mut manifest = Self {
            binding: root.binding(),
            program: program_tag(game, program),
            watch: local::Watch::start(&root.path),
            edition: String::new(),
            files: Vec::new(),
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
        // A stable order also keeps pages aligned if the cache was evicted.
        // Directory times can change when an excluded save or log is written.
        // Only the names of visible directories are part of the edition.
        manifest.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut digest = Sha256::new();
        digest.update(manifest.program.as_bytes());
        for (index, file) in manifest.files.iter().enumerate() {
            if file.directory {
                digest.update(b"d");
                digest.update(file.path.as_bytes());
            } else {
                digest.update(b"f");
                digest.update(file.tag.as_bytes());
                manifest.by_tag.insert(file.tag.clone(), index);
            }
            digest.update([0]);
        }
        manifest.edition = format!("{:x}", digest.finalize());
        Ok(manifest)
    }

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
                Err(error) if error == DENIED || error == HARDLINK => continue,
                Err(error) => return Err(error),
            };
            let tag = node.stamp.tag(&path);
            let size = if directory { 0 } else { node.stamp.size };
            self.text += path.len() + tag.len();
            self.size = self.size.saturating_add(size);
            if self.text > MAX_TEXT || self.size > MAX_SIZE {
                return Err(DENIED.into());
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
    /// Drop the directory watch when the last grant to its root is revoked.
    pub(super) fn retain_grants(&self, rules: &[super::Rule]) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|m| rules.iter().any(|rule| rule.binding == m.binding));
    }

    fn get(
        &self,
        binding: &str,
        program: &str,
        excludes: &Exclusions,
        fresh: bool,
    ) -> Reply<Option<Arc<Manifest>>> {
        let mut cache = self.0.lock().map_err(|_| BUSY)?;
        let Some(i) = cache
            .iter()
            .position(|m| m.binding == binding && m.program == program)
        else {
            return Ok(None);
        };
        let item = cache.remove(i).ok_or(BUSY)?;
        // Where notifications are unavailable, refresh on catalog, first
        // manifest page and acknowledgement. Individual reads always verify
        // the requested file tags against newly opened handles.
        if item.excludes != *excludes
            || !item.watch.as_ref().map_or(!fresh, local::Watch::unchanged)
        {
            return Ok(None);
        }
        cache.push_front(Arc::clone(&item));
        Ok(Some(item))
    }

    fn insert(&self, manifest: Manifest) -> Reply<Arc<Manifest>> {
        let mut cache = self.0.lock().map_err(|_| BUSY)?;
        cache
            .retain(|entry| entry.binding != manifest.binding || entry.program != manifest.program);
        let manifest = Arc::new(manifest);
        cache.push_front(Arc::clone(&manifest));
        while cache.len() > super::PAGE
            || cache.iter().map(|m| m.files.len()).sum::<usize>() > MAX_ENTRIES
            || cache.iter().map(|m| m.text).sum::<usize>() > MAX_TEXT
        {
            cache.pop_back();
        }
        Ok(manifest)
    }
}

impl Publisher {
    fn manifest(
        &self,
        game: &LibraryGame,
        library: &[LibraryGame],
        root: &Root,
        program: &local::Open,
        fresh: bool,
    ) -> Reply<Arc<Manifest>> {
        let excludes = Exclusions::load(&self.data, game, library)?;
        if let Some(snapshot) = self.cache.get(
            &root.binding(),
            &program_tag(game, program),
            &excludes,
            fresh,
        )? {
            return Ok(snapshot);
        }
        let mut snapshot = Manifest::build(game, root, program, excludes)?;
        // The first enumeration can flush pending timestamps from recently
        // created subdirectories. Retry once, but never serve a moving tree.
        if snapshot.watch.as_ref().is_some_and(|w| !w.unchanged()) {
            snapshot = Manifest::build(game, root, program, snapshot.excludes)?;
            if snapshot.watch.as_ref().is_some_and(|w| !w.unchanged()) {
                return Err(BUSY.into());
            }
        }
        self.cache.insert(snapshot)
    }

    pub(super) fn edition(
        &self,
        game: &LibraryGame,
        library: &[LibraryGame],
        root: &Root,
        program: &local::Open,
    ) -> Reply<String> {
        Ok(self
            .manifest(game, library, root, program, true)?
            .edition
            .clone())
    }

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
        let fresh = matches!(request, Request::Manifest { cursor: 0, .. });
        let manifest = self.manifest(game, library, &root, &program, fresh)?;
        if manifest.edition != *expected {
            return Err(CHANGED.into());
        }
        if !self.assess(game, &root, &program).supported() {
            return Err("network_program_unsupported".into());
        }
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
