//! The files of the bundled Wine and of the downloaded Win64 layer. Every name
//! has a real inode, including files reached through multiple prefix links. Only the distribution owner can populate
//! a deferred inode. The same descriptor publishes its verified contents by
//! granting read access, so mappings and guest file IDs never change.
#[path = "distribution/image.rs"]
mod image;
#[path = "distribution/predict.rs"]
mod predict;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::redist::{archive, components};
use sha2::{Digest, Sha256};

use image::{BUNDLED_ID as ID, Entry, Packed};
pub(crate) use image::{Image, bundled_win64};

const MIB: u64 = 1 << 20;
const DEFERRED: u32 = 0o200;
const PUBLISHED: u32 = 0o600;
static STATE: Mutex<State> = Mutex::new(State {
    bundled: None,
    layer: None,
});

pub(crate) fn path(data: &Path) -> PathBuf {
    data.join("runtime").join(ID)
}

pub(crate) fn current_id() -> Option<&'static str> {
    image::has_bundled().then_some(ID)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

// One bounded buffer serves both cached-file checks and extraction. No
// complete PE image has to live alongside the decoder's dictionary.
fn transfer(
    mut input: impl Read,
    mut output: impl Write,
    buf: &mut [u8],
    size: usize,
) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut remaining = size;
    while remaining != 0 {
        let n = remaining.min(buf.len());
        input.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        output.write_all(&buf[..n])?;
        remaining -= n;
    }
    Ok(hash.finalize().into())
}

/// Until chmod succeeds readers cannot open this inode. On failure release
/// any blocks already written and leave the same sparse file for a retry.
fn publish(
    input: impl Read,
    mut out: File,
    entry: &Entry,
    modified: std::time::SystemTime,
    buf: &mut [u8],
) -> io::Result<()> {
    let result = (|| {
        if transfer(input, &mut out, buf, entry.len)? != entry.hash {
            return Err(invalid("damaged Wine file"));
        }
        out.set_modified(modified)?;
        out.set_permissions(Permissions::from_mode(PUBLISHED))
    })();
    if result.is_err() {
        // Keep the original error (especially ENOSPC) if recovery also fails.
        let _ = out.set_len(0);
        let _ = out.set_len(entry.len as u64);
        let _ = out.set_modified(modified);
    }
    result
}

fn open_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(DEFERRED)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid("invalid Wine cache file"));
    }
    Ok(file)
}

fn private_dir(path: &Path) -> io::Result<()> {
    if let Err(e) = fs::create_dir(path)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    if !path.symlink_metadata()?.is_dir() {
        return Err(invalid("invalid Wine cache directory"));
    }
    Ok(())
}

fn record(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut file = open_private(&temp)?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.set_permissions(Permissions::from_mode(PUBLISHED))?;
    fs::rename(temp, path)
}

fn lock(root: &Path) -> io::Result<File> {
    let guard = open_private(&root.join(".lock"))?;
    guard.try_lock().map_err(io::Error::from)?;
    Ok(guard)
}

// Only an opaque profile key and numeric package IDs are retained.
type History = Vec<(u64, Vec<usize>)>;

/// What this process prepared. The bundled half stays until the app ends; the
/// layer may be installed, replaced and removed between sessions.
struct State {
    bundled: Option<Cache>,
    layer: Option<Cache>,
}

impl State {
    fn caches(&mut self) -> impl Iterator<Item = &mut Cache> {
        self.bundled.iter_mut().chain(&mut self.layer)
    }

    fn prepare_layer(
        &mut self,
        layer: &Path,
        game: Option<u64>,
        predicted: &[String],
    ) -> Result<(), String> {
        prepare_cache(&mut self.layer, layer, game, predicted, || {
            let archive = File::open(layer.with_file_name(components::X64_ARCHIVE))?;
            Ok(Image::layer(archive)?.0)
        })
    }

    /// Lets the next session ask for the deferred files there are now.
    fn announce(&mut self) {
        let files: Vec<_> = self
            .caches()
            .flat_map(|cache| cache.deferred.keys().copied())
            .collect();
        adv_nt::file::bundled::install(on_open, mapped, files.into_iter());
    }
}

struct Cache {
    root: PathBuf,
    image: Arc<Image>,
    guard: File,
    deferred: HashMap<(u64, u64), usize>,
    ready: Vec<bool>,
    modules: HashMap<String, usize>,
    history: History,
    active: Option<u64>,
    seen: HashSet<usize>,
}

impl Drop for Cache {
    fn drop(&mut self) {
        // A concurrent process launch can hold a duplicate until exec.
        // End ownership here, even if this is not the last descriptor.
        let _ = self.guard.unlock();
    }
}

impl Cache {
    fn start(
        root: &Path,
        image: Arc<Image>,
        game: Option<u64>,
        predicted: &[String],
    ) -> io::Result<Self> {
        let files = &image.files;
        let parent = root
            .parent()
            .ok_or_else(|| invalid("no runtime directory"))?;
        if let Some(data) = parent.parent() {
            fs::create_dir_all(data)?;
        }
        private_dir(parent)?;
        private_dir(root)?;
        let guard = lock(root)?;
        let marker = root.join(".ready");
        let first = !fs::read(&marker).is_ok_and(|s| s == image.id.as_bytes());
        let mut cache = Self {
            root: root.to_owned(),
            image: image.clone(),
            guard,
            deferred: HashMap::new(),
            ready: vec![false; files.len()],
            modules: (0..files.len())
                .filter_map(|id| Some((image.module(id)?, id)))
                .collect(),
            history: fs::read(root.join(".history"))
                .ok()
                .and_then(|s| serde_json::from_slice::<History>(&s).ok())
                .unwrap_or_default(),
            active: game,
            seen: HashSet::new(),
        };
        cache.history.truncate(16);
        for (_, ids) in &mut cache.history {
            ids.retain(|&id| id < files.len());
        }
        for dir in &image.dirs {
            private_dir(&root.join(dir))?;
        }
        let mut wanted = cache.request(game, predicted);
        wanted.extend(
            files
                .iter()
                .enumerate()
                .filter_map(|(id, f)| f.pinned.then_some(id)),
        );
        let mut allocated = vec![0; files.len()];
        let mut buf = vec![0; 65536];
        for (id, f) in files.iter().enumerate() {
            let path = root.join(&f.name);
            match path.symlink_metadata() {
                Ok(meta) if !meta.is_file() || meta.nlink() != 1 => {
                    return Err(invalid("invalid Wine cache entry"));
                }
                Ok(meta)
                    if meta.mode() & 0o777 == DEFERRED
                        && meta.len() == f.len as u64
                        && meta.blocks() == 0 =>
                {
                    cache.deferred.insert((meta.dev(), meta.ino()), id);
                }
                Ok(meta)
                    if meta.mode() & 0o400 != 0
                        && meta.len() == f.len as u64
                        && transfer(File::open(&path)?, io::sink(), &mut buf, f.len)? == f.hash =>
                {
                    cache.ready[id] = true;
                    allocated[id] = meta.blocks() * 512;
                    // A guest can mark a DLL read-only through a prefix link.
                    // Keep its attributes and count it toward the cache size.
                    if meta.mode() & 0o200 == 0 {
                        wanted.insert(id);
                    }
                }
                // Invalid read-only entries cannot be truncated. Recreate them
                // before the server starts, after the single-link check above.
                Ok(meta) if meta.mode() & 0o200 == 0 => fs::remove_file(&path)?,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // Before the first session can own a handle to any of these files.
        cache.trim(&wanted, &allocated);
        let existing: HashSet<_> = cache.deferred.values().copied().collect();
        for (id, f) in files.iter().enumerate() {
            if cache.ready[id] || existing.contains(&id) {
                continue;
            }
            let path = root.join(&f.name);
            let file = open_private(&path)?;
            file.set_permissions(Permissions::from_mode(DEFERRED))?;
            file.set_len(0)?;
            file.set_len(f.len as u64)?;
            let meta = file.metadata()?;
            cache.deferred.insert((meta.dev(), meta.ino()), id);
        }
        if first {
            image.packed(|packed| cache.initialize(&packed, &wanted))?;
        } else {
            cache.prepare(&wanted)?;
        }
        Ok(cache)
    }

    fn initialize(&mut self, packed: &Packed<'_>, wanted: &HashSet<usize>) -> io::Result<()> {
        self.decode(packed, wanted, true)?;
        record(&self.root.join(".ready"), self.image.id.as_bytes())
    }

    fn request(&self, game: Option<u64>, predicted: &[String]) -> HashSet<usize> {
        let mut todo: Vec<_> = predicted
            .iter()
            .filter_map(|n| self.modules.get(n).copied())
            .collect();
        if let Some(game) = game {
            for (_, ids) in self.history.iter().filter(|(g, _)| *g == game).take(3) {
                todo.extend(ids);
            }
        }
        self.closure(todo)
    }

    fn closure(&self, mut todo: Vec<usize>) -> HashSet<usize> {
        let mut ids = HashSet::new();
        while let Some(id) = todo.pop() {
            if ids.insert(id) {
                todo.extend(&self.image.files[id].deps);
            }
        }
        ids
    }

    fn trim(&mut self, wanted: &HashSet<usize>, allocated: &[u64]) {
        let files = &self.image.files;
        let mut used: u64 = allocated.iter().sum();
        let (high, low) = self.image.budget;
        if used <= high {
            return;
        }
        let mut weight = vec![1u64; files.len()];
        for (age, (_, ids)) in self.history.iter().enumerate() {
            for &i in ids {
                weight[i] += 64 >> (age / 3);
            }
        }
        let mut candidates = Vec::new();
        for block in &self.image.blocks {
            let mut cost = 0;
            for &id in &block.files {
                cost += files[id].len as u64;
                if allocated[id] > 0 && !files[id].pinned && !wanted.contains(&id) {
                    candidates.push((weight[id] * cost * 1024 / allocated[id], id));
                }
            }
        }
        candidates.sort_unstable();
        for (_, id) in candidates {
            if used <= low {
                break;
            }
            self.ready[id] = false;
            used -= allocated[id];
        }
    }

    fn decode(
        &mut self,
        packed: &Packed<'_>,
        targets: &HashSet<usize>,
        first: bool,
    ) -> io::Result<()> {
        let image = self.image.clone();
        image.check_size(packed)?;
        let mut buf = vec![0; 65536];
        for (index, block) in image.blocks.iter().enumerate() {
            let needs = |i: &usize| targets.contains(i) && !self.ready[*i];
            let end = block.files.iter().rposition(needs).map_or(0, |i| i + 1);
            let limit = if first && image.decodes_all() {
                block.files.len()
            } else {
                end
            };
            if limit == 0 && !first {
                continue;
            }
            let bytes = packed.block(block)?;
            if limit == 0 {
                continue;
            }
            let mut reader =
                lzma_rust2::XzReader::new_mem_limit(&bytes[..], false, archive::MAX_DECODER_KIB);
            let skip = |reader: &mut dyn Read, n: usize| {
                if io::copy(&mut reader.take(n as u64), &mut io::sink())? != n as u64 {
                    return Err(invalid("short Wine file"));
                }
                Ok(())
            };
            for &id in &block.files[..limit] {
                let f = &image.files[id];
                let (before, after) = image.frame(f);
                skip(&mut reader, before)?;
                if self.ready[id] || !targets.contains(&id) {
                    skip(&mut reader, f.len + after)?;
                    continue;
                }
                let out = open_private(&self.root.join(&f.name))?;
                let meta = out.metadata()?;
                if self.deferred.get(&(meta.dev(), meta.ino())) != Some(&id)
                    || meta.len() != f.len as u64
                {
                    return Err(invalid("Wine file replaced during preparation"));
                }
                if meta.mode() & 0o777 != DEFERRED {
                    return Err(invalid("Wine file already published"));
                }
                publish(&mut reader, out, f, meta.modified()?, &mut buf)?;
                self.ready[id] = true;
                skip(&mut reader, after)?;
            }
            if limit == block.files.len() {
                if index + 1 == image.blocks.len() {
                    skip(&mut reader, image.trailer())?;
                }
                if reader.read(&mut [0])? != 0 {
                    return Err(invalid("unexpected Wine block tail"));
                }
            }
        }
        Ok(())
    }

    fn prepare(&mut self, ids: &HashSet<usize>) -> io::Result<()> {
        if ids.iter().all(|&i| self.ready[i]) {
            return Ok(());
        }
        let image = self.image.clone();
        image.packed(|packed| self.decode(&packed, ids, false))
    }

    /// Prepares the next session of `game`.
    fn resume(&mut self, game: Option<u64>, predicted: &[String]) -> io::Result<()> {
        if game.is_some() {
            self.prepare(&self.request(game, predicted))?;
            self.active = game;
            self.seen.clear();
        }
        Ok(())
    }

    /// Notes what the session of `game` used; false when it has none here.
    fn finish(&mut self, game: u64) -> bool {
        if self.active != Some(game) {
            return false;
        }
        self.active = None;
        let mut seen = std::mem::take(&mut self.seen);
        // Nothing reports a use of the layer's modules but the first one, so
        // keep what earlier sessions found.
        if !self.image.decodes_all() {
            self.history.retain(|(key, ids)| {
                if *key == game {
                    seen.extend(ids);
                }
                *key != game
            });
        }
        let mut seen: Vec<_> = seen.into_iter().collect();
        seen.sort_unstable();
        self.history.insert(0, (game, seen));
        self.history.truncate(16);
        true
    }
}

fn on_open(dev: u64, ino: u64) -> io::Result<bool> {
    let mut state = STATE.lock().unwrap();
    for cache in state.caches() {
        if let Some(&id) = cache.deferred.get(&(dev, ino)) {
            cache.prepare(&cache.closure(vec![id]))?;
            cache.seen.insert(id);
            return Ok(true);
        }
    }
    Ok(false)
}

/// Only modules of the bundled half report that they are mapped.
fn mapped(module: &str) {
    if let Some(cache) = STATE.lock().unwrap().bundled.as_mut()
        && cache.active.is_some()
        && let Some(&id) = cache.modules.get(module)
        && !cache.image.files[id].pinned
    {
        cache.seen.insert(id);
    }
}

fn game_key(id: &str) -> u64 {
    u64::from_le_bytes(digest(id.as_bytes())[..8].try_into().unwrap())
}

/// Commit the observations before the next launch can reuse the game key.
pub(crate) fn finish_session(id: &str) -> bool {
    let key = game_key(id);
    let mut finished = false;
    for cache in STATE.lock().unwrap().caches() {
        finished |= cache.finish(key);
    }
    finished
}

pub(crate) fn persist_history() {
    // Serialize writers before taking a snapshot. Even a late worker saves
    // the latest completed sessions and never touches the active session.
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap();
    let histories: Vec<_> = STATE
        .lock()
        .unwrap()
        .caches()
        .map(|cache| (cache.root.join(".history"), cache.history.clone()))
        .collect();
    for (path, history) in histories {
        if let Ok(bytes) = serde_json::to_vec(&history) {
            let _ = record(&path, &bytes);
        }
    }
}

/// What [`prepare_for`] does for the layer, in a build without a bundled Wine.
#[cfg(test)]
pub(crate) fn prepare_layer_in(layer: &Path) -> Result<(), String> {
    let mut state = STATE.lock().unwrap();
    state.prepare_layer(layer, None, &[])?;
    state.announce();
    Ok(())
}

#[cfg(test)]
pub(crate) fn prepare_in(data: &Path) -> Result<PathBuf, String> {
    prepare_for(data, None, None, None)
}

/// Unpacks the bundled Wine for a session, as far as it needs it now, and the
/// installed Win64 `layer` with it (HOST-LIB-18).
pub(crate) fn prepare_for(
    data: &Path,
    game: Option<&str>,
    exe: Option<&Path>,
    layer: Option<&Path>,
) -> Result<PathBuf, String> {
    let root = path(data);
    let (wide, predicted) = exe.map(predict::imports).unwrap_or_default();
    let hints = |half: bool| if wide == half { &predicted[..] } else { &[] };
    let game = game.map(game_key);
    {
        let mut state = STATE.lock().unwrap();
        let state = &mut *state;
        prepare_cache(&mut state.bundled, &root, game, hints(false), || {
            // 32-bit games keep what 64-bit ones share.
            Image::bundled(components::Package::WineX64.version(data).is_some())
        })?;
        if let Some(layer) = layer {
            state.prepare_layer(layer, game, hints(true))?;
        }
        state.announce();
    }
    let runtime_root = data.join("runtime");
    #[cfg(target_os = "ios")]
    crate::game_storage::exclude_from_backup(&runtime_root);
    let _ = prune_stale(&runtime_root, ID);
    Ok(root)
}

fn prepare_cache(
    slot: &mut Option<Cache>,
    root: &Path,
    game: Option<u64>,
    predicted: &[String],
    image: impl FnOnce() -> io::Result<Image>,
) -> Result<(), String> {
    match slot {
        Some(cache) if cache.root != root => {
            Err("Wine installation changed during execution".into())
        }
        Some(cache) => cache.resume(game, predicted).map_err(|e| e.to_string()),
        None => {
            let cache = image()
                .and_then(|image| Cache::start(root, Arc::new(image), game, predicted))
                .map_err(|e| format!("prepare Wine distribution: {e}"))?;
            *slot = Some(cache);
            Ok(())
        }
    }
}

/// Unpacks what `image` pins into the new folder `root` and leaves the rest of
/// its files deferred.
pub(crate) fn unpack_layer(image: Image, root: &Path) -> io::Result<()> {
    Cache::start(root, Arc::new(image), None, &[]).map(drop)
}

/// Lets go of the Win64 layer, which is about to be replaced or removed.
/// Requires that no session runs.
pub(crate) fn forget_layer() {
    STATE.lock().unwrap().layer = None;
}

/// Removes obsolete unpacked Wine runtimes beside `keep_id` without following symlinks.
pub(crate) fn prune_stale(runtime_root: &Path, keep_id: &str) -> std::io::Result<()> {
    match std::fs::symlink_metadata(runtime_root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(runtime_root)? {
        let entry = entry?;
        if entry.file_name().to_str() == Some(keep_id) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            let Ok(_guard) = lock(&entry.path()) else {
                continue;
            };
            std::fs::remove_dir_all(entry.path())?;
        } else if kind.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-18, HOST-SES-12, HOST-SES-15, HOST-SES-16, NAT-ID-1, NAT-ID-2, NT-FILE-5
    #[test]
    fn embedded_runtime_is_available_without_a_host_installation() {
        if !image::has_bundled() {
            return;
        }
        let base = std::env::temp_dir().join(format!("adv-wine-embedded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let stale = base.join("runtime/old-revision");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("ntdll.dll"), b"stale").unwrap();
        let before_launch = crate::redist::win64::for_launch(&base);
        let start = std::time::Instant::now();
        let root = prepare_in(&base).unwrap();
        eprintln!("Wine initial preparation {:?}", start.elapsed());
        assert_eq!(
            before_launch.as_ref(),
            root.join("lib/wine/x86_64-windows/ntdll.dll")
                .is_file()
                .then_some(&root)
        );
        assert!(!stale.exists());
        assert!(
            std::fs::read(root.join("lib/wine/i386-windows/ntdll.dll"))
                .unwrap()
                .starts_with(b"MZ")
        );
        assert!(
            std::fs::read(root.join("lib/wine/i386-unix/win32u.so"))
                .unwrap()
                .starts_with(b"\x7fELF")
        );
        assert!(
            std::fs::read_to_string(root.join("share/hitode/prefix/system.reg"))
                .unwrap()
                .starts_with("WINE REGISTRY")
        );
        verify_deferred(&root, &base);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn verify_startup_modules(cache: &Cache) {
        let mut roots = Vec::new();
        for name in [
            // Host fronts read the originals directly during Wine startup.
            "version.dll",
            "winmm.dll",
            "quartz.dll",
            "wmvcore.dll",
            "qasf.dll",
            "evr.dll",
            "mf.dll",
            "xaudio2_7.dll",
            "xaudio2_8.dll",
            "xaudio2_9.dll",
            "imm32.dll",
            "windowscodecs.dll",
            "devenum.dll",
            "winegstreamer.dll",
            "d2d1.dll",
        ] {
            if let Some(&id) = cache.modules.get(name) {
                roots.push(id);
            }
        }
        for id in cache.closure(roots) {
            let file = &cache.image.files[id];
            assert!(file.pinned && cache.ready[id], "{}", file.name);
            assert_eq!(
                digest(&fs::read(cache.root.join(&file.name)).unwrap()),
                file.hash
            );
        }
    }

    fn verify_deferred(root: &Path, base: &Path) {
        let image = {
            let state = STATE.lock().unwrap();
            let cache = state.bundled.as_ref().unwrap();
            verify_startup_modules(cache);
            cache.image.clone()
        };
        let files = &image.files;
        let mut logical = 0;
        let mut allocated = 0;
        let mut cold = Vec::new();
        for (id, f) in files.iter().enumerate() {
            let file = root.join(&f.name);
            let meta = file.metadata().unwrap();
            assert_eq!(meta.len(), f.len as u64);
            allocated += meta.blocks() * 512;
            if f.pinned {
                assert_eq!(digest(&fs::read(file).unwrap()), f.hash);
                logical += f.len;
            } else {
                assert_eq!(meta.mode() & 0o777, DEFERRED);
                assert!(f.name.starts_with("lib/wine/i386-windows/"));
                cold.push(id);
            }
        }
        eprintln!(
            "{} blocks, {} cold files, {logical} pinned bytes, {allocated} allocated bytes",
            image.blocks.len(),
            cold.len()
        );
        let Some(&id) = cold.first() else { return };
        let alias = base.join("alias");
        let file = root.join(&files[id].name);
        std::os::unix::fs::symlink(&file, &alias).unwrap();
        let before = alias.metadata().unwrap();
        // SAFETY: geteuid has no arguments. Root bypasses access checks.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                File::open(&alias).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        assert!(lock(root).is_err());
        let targets = HashSet::from([id]);
        image
            .packed(|packed| {
                let Packed::Memory(bytes) = packed else {
                    unreachable!()
                };
                let mut damaged = bytes.to_vec();
                let block = image
                    .blocks
                    .iter()
                    .find(|block| block.files.contains(&id))
                    .unwrap();
                damaged[block.start + block.len - 1] ^= 1;
                let mut state = STATE.lock().unwrap();
                let cache = state.bundled.as_mut().unwrap();
                let marker = root.join(".ready");
                fs::remove_file(&marker)?;
                assert!(
                    cache
                        .initialize(&Packed::Memory(&bytes[..bytes.len() - 1]), &targets)
                        .is_err()
                );
                assert!(!marker.exists());
                assert!(
                    cache
                        .decode(&Packed::Memory(&damaged), &targets, false)
                        .is_err()
                );
                cache.initialize(&Packed::Memory(bytes), &HashSet::new())?;
                assert_eq!(fs::read(&marker)?, ID.as_bytes());
                assert!(!cache.ready[id]);
                Ok(())
            })
            .unwrap();

        prepare_for(base, Some("test"), None, None).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut bytes = Vec::new();
                    adv_nt::file::bundled::open(&alias)
                        .unwrap()
                        .read_to_end(&mut bytes)
                        .unwrap();
                    assert_eq!(digest(&bytes), files[id].hash);
                });
            }
        });
        assert_eq!(alias.metadata().unwrap().ino(), before.ino());
        fs::remove_file(&alias).unwrap();
        fs::write(&alias, b"replacement").unwrap();
        let mut bytes = Vec::new();
        adv_nt::file::bundled::open(&alias)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"replacement");
        assert!(finish_session("test"));
        assert!(!root.join(".history").exists());
        let name = files[id]
            .name
            .rsplit('/')
            .next()
            .unwrap()
            .to_ascii_lowercase();
        // A delayed save from the previous session can run after either a
        // restart or a game switch. It must not consume the new observations.
        for game in ["test", "other"] {
            prepare_for(base, Some(game), None, None).unwrap();
            mapped(&name);
            persist_history();
            assert!(finish_session(game));
        }
        std::thread::scope(|scope| {
            scope.spawn(persist_history);
            scope.spawn(persist_history);
        });
        let cache = STATE.lock().unwrap().bundled.take().unwrap();
        let saved: History =
            serde_json::from_slice(&fs::read(root.join(".history")).unwrap()).unwrap();
        assert_eq!(saved, cache.history);
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0], (game_key("other"), vec![id]));
        assert_eq!(saved[1], (game_key("test"), vec![id]));
        assert_eq!(saved[2], (game_key("test"), vec![id]));
        let inherited = cache.guard.try_clone().unwrap();
        drop(cache);
        let start = std::time::Instant::now();
        let mut cache = Cache::start(root, image.clone(), Some(game_key("test")), &[]).unwrap();
        drop(inherited);
        eprintln!("Wine cached preparation {:?}", start.elapsed());
        assert!(cache.ready[id]);
        cache.prepare(&cold.iter().copied().collect()).unwrap();
        let allocated: Vec<_> = files
            .iter()
            .map(|f| root.join(&f.name).metadata().unwrap().blocks() * 512)
            .collect();
        let full: u64 = allocated.iter().sum();
        eprintln!("Wine fully populated {full} allocated bytes");
        for &i in &cold {
            assert_eq!(
                digest(&fs::read(root.join(&files[i].name)).unwrap()),
                files[i].hash
            );
        }
        // Make a file that would otherwise be reclaimed read-only, as a
        // guest can do through the system32 link.
        let wanted = cache.request(Some(game_key("test")), &[]);
        cache.trim(&wanted, &allocated);
        let protected = cold.iter().copied().find(|&i| !cache.ready[i]);
        if let Some(i) = protected {
            fs::set_permissions(root.join(&files[i].name), Permissions::from_mode(0o400)).unwrap();
        }
        drop(cache);
        // Simulate a write interrupted before the publication chmod.
        fs::set_permissions(&file, Permissions::from_mode(DEFERRED)).unwrap();
        fs::write(&file, b"partial").unwrap();
        let damaged = root.join("lib/wine/i386-windows/ntdll.dll");
        fs::write(&damaged, b"damaged").unwrap();
        fs::set_permissions(&damaged, Permissions::from_mode(0o400)).unwrap();
        let cache = Cache::start(root, image.clone(), Some(game_key("test")), &[]).unwrap();
        verify_startup_modules(&cache);
        assert_eq!(
            digest(&fs::read(damaged).unwrap()),
            files[cache.modules["ntdll.dll"]].hash
        );
        assert_eq!(digest(&fs::read(&file).unwrap()), files[id].hash);
        assert!(cache.ready[id]);
        if let Some(i) = protected {
            let path = root.join(&files[i].name);
            assert!(cache.ready[i]);
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o400);
            assert_eq!(digest(&fs::read(path).unwrap()), files[i].hash);
        }
        if files.iter().map(|f| f.len).sum::<usize>() > 80 << 20 && logical < 70 << 20 {
            assert!(cold.iter().any(|&id| !cache.ready[id]));
        }
    }

    // spec: HOST-LIB-18, HOST-SES-12, HOST-SES-15, HOST-SES-16
    #[test]
    fn a_win64_layer_reclaims_only_what_later_sessions_can_spare() {
        use crate::redist::components::tests::{COLD, data_dir, install_x64};
        let data = data_dir("reclaim");
        let layer = install_x64(&data);
        let image = |budget| {
            let archive = File::open(layer.with_file_name(components::X64_ARCHIVE)).unwrap();
            let mut image = Image::layer(archive).unwrap().0;
            image.budget = budget;
            Arc::new(image)
        };
        let start = |budget, game| Cache::start(&layer, image(budget), game, &[]).unwrap();
        let path = |name: &str| layer.join("lib/wine/x86_64-windows").join(name);
        let state = |name: &str| {
            let meta = path(name).metadata().unwrap();
            (meta.mode() & 0o777, meta.ino(), meta.blocks())
        };
        let restrict = |name: &str| {
            fs::set_permissions(path(name), Permissions::from_mode(0o400)).unwrap();
        };

        let mut cache = start((MIB, MIB), Some(1));
        let all: HashSet<_> = (0..cache.image.files.len()).collect();
        cache.prepare(&all).unwrap();
        cache.seen.insert(cache.modules["cold.dll"]);
        assert!(cache.finish(1));
        // A later session of the same game sees none of its modules again.
        cache.resume(Some(1), &[]).unwrap();
        assert!(cache.finish(1));
        assert!(!cache.finish(1));
        assert_eq!(cache.history, [(1, vec![cache.modules["cold.dll"]])]);
        let history = serde_json::to_vec(&cache.history).unwrap();
        record(&layer.join(".history"), &history).unwrap();
        drop(cache);

        // A guest can mark a module read-only through a prefix link.
        let inodes = COLD.map(|(name, _)| state(name).1);
        restrict("other.dll");
        fs::write(path("ntdll.dll"), b"bad").unwrap();
        restrict("ntdll.dll");
        let mut cache = start((0, 0), Some(1));
        assert_eq!(fs::read(path("ntdll.dll")).unwrap(), b"dll");
        assert_eq!(state("ntdll.dll").0, PUBLISHED);
        // The game's own modules and the read-only one stay, the last goes.
        for (index, mode) in [PUBLISHED, PUBLISHED, 0o400, DEFERRED]
            .into_iter()
            .enumerate()
        {
            let (name, contents) = &COLD[index];
            let found = state(name);
            assert_eq!((found.0, found.1), (mode, inodes[index]), "{name}");
            if mode == DEFERRED {
                assert_eq!(found.2, 0, "{name}");
            } else {
                assert_eq!(fs::read(path(name)).unwrap(), contents, "{name}");
            }
        }
        cache.prepare(&all).unwrap();
        assert_eq!(fs::read(path("spare.dll")).unwrap(), COLD[3].1);
        drop(cache);

        // A damaged read-only module is made anew, deferred as at first.
        fs::write(path("spare.dll"), b"damaged").unwrap();
        restrict("spare.dll");
        let cache = start((0, 0), None);
        assert_eq!((state("spare.dll").0, state("spare.dll").2), (DEFERRED, 0));
        assert_eq!(path("spare.dll").metadata().unwrap().len(), 20000);
        assert_eq!(state("other.dll").0, 0o400);
        drop(cache);

        // A missing marker checks the archive again before it returns.
        fs::remove_file(layer.join(".ready")).unwrap();
        drop(start((MIB, MIB), None));
        assert!(layer.join(".ready").is_file());
        fs::remove_dir_all(data).unwrap();
    }

    // spec: HOST-SES-15
    #[test]
    fn failed_publication_releases_blocks_and_allows_an_immediate_retry() {
        struct NoSpace;
        impl Read for NoSpace {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }
        let temp = std::env::temp_dir().join(format!("adv-publish-{}", std::process::id()));
        fs::create_dir_all(&temp).unwrap();
        let path = temp.join("module.dll");
        let bytes = [42; 16384];
        let entry = Entry {
            name: "module.dll".into(),
            len: bytes.len(),
            hash: digest(&bytes),
            pinned: false,
            deps: Vec::new(),
        };
        let file = open_private(&path).unwrap();
        file.set_len(bytes.len() as u64).unwrap();
        let before = file.metadata().unwrap();
        let modified = before.modified().unwrap();
        let check = || {
            let meta = path.metadata().unwrap();
            assert_eq!(meta.ino(), before.ino());
            assert_eq!(meta.mode() & 0o777, DEFERRED);
            assert_eq!(meta.len(), before.len());
            assert_eq!(meta.blocks(), before.blocks());
            assert_eq!(meta.modified().unwrap(), modified);
        };
        let mut buf = [0; 4096];
        // Two buffers reach disk before the injected failure.
        let partial = bytes[..8192].chain(NoSpace);
        let err = publish(partial, file, &entry, modified, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
        check();
        let mut retry = |input: &[u8]| {
            publish(
                input,
                open_private(&path).unwrap(),
                &entry,
                modified,
                &mut buf,
            )
        };
        assert_eq!(
            retry(&[0; 16384]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        check();
        retry(&bytes).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(path.metadata().unwrap().ino(), before.ino());
        fs::remove_dir_all(temp).unwrap();
    }

    // spec: HOST-SES-12, HOST-SES-15
    #[test]
    fn active_installations_survive_cleanup_and_symlinks_cannot_be_published() {
        let temp = std::env::temp_dir().join(format!("adv-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        let old = temp.join("active");
        fs::create_dir_all(&old).unwrap();
        let lease = lock(&old).unwrap();
        prune_stale(&temp, "new").unwrap();
        assert!(old.exists());
        let outside = old.join("outside");
        fs::write(&outside, b"unchanged").unwrap();
        let link = old.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(open_private(&link).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"unchanged");
        drop(lease);
        fs::remove_dir_all(temp).unwrap();
    }

    // spec: HOST-SES-12
    #[test]
    fn stale_runtime_installations_are_pruned_without_following_links() {
        let base = std::env::temp_dir().join(format!("adv-runtime-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime = base.join("runtime");
        let outside = base.join("outside");
        std::fs::create_dir_all(runtime.join("current")).unwrap();
        std::fs::create_dir_all(runtime.join("old-build")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(runtime.join("current/.ready"), []).unwrap();
        std::fs::write(runtime.join("old-build/ntdll.dll"), b"old").unwrap();
        std::fs::write(outside.join("keep"), b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, runtime.join("linked")).unwrap();

        prune_stale(&runtime, "current").unwrap();

        assert!(runtime.join("current/.ready").is_file());
        assert!(!runtime.join("old-build").exists());
        assert!(outside.join("keep").is_file());
        std::fs::remove_dir_all(base).unwrap();
    }
}
