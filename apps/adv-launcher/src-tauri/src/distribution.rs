//! Bundled Wine files. Every name has a real inode, including files reached
//! through multiple prefix links. Only the distribution owner can populate
//! a deferred inode. The same descriptor publishes its verified contents by
//! granting read access, so mappings and guest file IDs never change.
#[path = "distribution/predict.rs"]
mod predict;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

struct Entry {
    name: &'static str,
    len: usize,
    hash: [u8; 32],
    pinned: bool,
    deps: &'static [usize],
}

struct Block {
    start: usize,
    len: usize,
    hash: [u8; 32],
    files: &'static [usize],
}

include!(concat!(env!("OUT_DIR"), "/wine.rs"));

const MIB: u64 = 1 << 20;
const DEFERRED: u32 = 0o200;
const PUBLISHED: u32 = 0o600;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

pub(crate) fn path(data: &Path) -> PathBuf {
    data.join("runtime").join(ID)
}

pub(crate) fn current_id() -> Option<&'static str> {
    (!FILES.is_empty()).then_some(ID)
}

fn archive<T>(f: impl FnOnce(&[u8]) -> io::Result<T>) -> io::Result<T> {
    #[cfg(target_os = "android")]
    return adv_shell::android_asset::with_bytes(c"wine.xz", f)?;
    #[cfg(not(target_os = "android"))]
    f(ARCHIVE)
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

struct Cache {
    root: PathBuf,
    _guard: File,
    deferred: HashMap<(u64, u64), usize>,
    ready: Vec<bool>,
    modules: HashMap<String, usize>,
    history: History,
    active: Option<u64>,
    seen: HashSet<usize>,
}

impl Cache {
    fn start(root: &Path, game: Option<u64>, predicted: &[String]) -> io::Result<Self> {
        if FILES.is_empty() || BLOCKS.is_empty() {
            return Err(invalid("Wine runtime is missing from this player build"));
        }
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
        let first = !fs::read(&marker).is_ok_and(|s| s == ID.as_bytes());
        let mut cache = Self {
            root: root.to_owned(),
            _guard: guard,
            deferred: HashMap::new(),
            ready: vec![false; FILES.len()],
            modules: FILES
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    Some((
                        f.name
                            .strip_prefix("lib/wine/i386-windows/")?
                            .to_ascii_lowercase(),
                        i,
                    ))
                })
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
            ids.retain(|&id| id < FILES.len());
        }
        for dir in DIRS {
            private_dir(&root.join(dir))?;
        }
        let mut wanted = cache.request(game, predicted);
        wanted.extend(
            FILES
                .iter()
                .enumerate()
                .filter_map(|(id, f)| f.pinned.then_some(id)),
        );
        let mut allocated = vec![0; FILES.len()];
        let mut buf = vec![0; 65536];
        for (id, f) in FILES.iter().enumerate() {
            let path = root.join(f.name);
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
        // Only once per process, before the first server can own a handle.
        cache.trim(&wanted, &allocated);
        let existing: HashSet<_> = cache.deferred.values().copied().collect();
        for (id, f) in FILES.iter().enumerate() {
            if cache.ready[id] || existing.contains(&id) {
                continue;
            }
            let path = root.join(f.name);
            let file = open_private(&path)?;
            file.set_permissions(Permissions::from_mode(DEFERRED))?;
            file.set_len(0)?;
            file.set_len(f.len as u64)?;
            let meta = file.metadata()?;
            cache.deferred.insert((meta.dev(), meta.ino()), id);
        }
        if first {
            archive(|bytes| cache.initialize(bytes, &wanted))?;
        } else {
            cache.prepare(&wanted)?;
        }
        Ok(cache)
    }

    fn initialize(&mut self, bytes: &[u8], wanted: &HashSet<usize>) -> io::Result<()> {
        self.decode(bytes, wanted, true)?;
        record(&self.root.join(".ready"), ID.as_bytes())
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
                todo.extend(FILES[id].deps);
            }
        }
        ids
    }

    fn trim(&mut self, wanted: &HashSet<usize>, allocated: &[u64]) {
        let mut used: u64 = allocated.iter().sum();
        if used <= 80 * MIB {
            return;
        }
        let mut weight = vec![1u64; FILES.len()];
        for (age, (_, ids)) in self.history.iter().enumerate() {
            for &i in ids {
                weight[i] += 64 >> (age / 3);
            }
        }
        let mut candidates = Vec::new();
        for block in BLOCKS {
            let mut cost = 0;
            for &id in block.files {
                cost += FILES[id].len as u64;
                if allocated[id] > 0 && !FILES[id].pinned && !wanted.contains(&id) {
                    candidates.push((weight[id] * cost * 1024 / allocated[id], id));
                }
            }
        }
        candidates.sort_unstable();
        for (_, id) in candidates {
            if used <= 70 * MIB {
                break;
            }
            self.ready[id] = false;
            used -= allocated[id];
        }
    }

    fn decode(&mut self, bytes: &[u8], targets: &HashSet<usize>, first: bool) -> io::Result<()> {
        if BLOCKS.last().map(|b| b.start + b.len) != Some(bytes.len()) {
            return Err(invalid("wrong Wine archive size"));
        }
        let mut buf = vec![0; 65536];
        for block in BLOCKS {
            let needs = |i: &usize| targets.contains(i) && !self.ready[*i];
            let limit = if first {
                block.files.len()
            } else if let Some(end) = block.files.iter().rposition(needs) {
                end + 1
            } else {
                continue;
            };
            let packed = bytes
                .get(block.start..block.start + block.len)
                .ok_or_else(|| invalid("short Wine archive"))?;
            if digest(packed) != block.hash {
                return Err(invalid("damaged Wine block"));
            }
            let mut reader = lzma_rust2::XzReader::new(packed, false);
            for &id in &block.files[..limit] {
                let f = &FILES[id];
                if self.ready[id] || !targets.contains(&id) {
                    let n =
                        std::io::copy(&mut reader.by_ref().take(f.len as u64), &mut io::sink())?;
                    if n != f.len as u64 {
                        return Err(invalid("short Wine file"));
                    }
                    continue;
                }
                let out = open_private(&self.root.join(f.name))?;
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
            }
            if limit == block.files.len() && reader.read(&mut [0])? != 0 {
                return Err(invalid("unexpected Wine block tail"));
            }
        }
        Ok(())
    }

    fn prepare(&mut self, ids: &HashSet<usize>) -> io::Result<()> {
        if ids.iter().all(|&i| self.ready[i]) {
            return Ok(());
        }
        archive(|bytes| self.decode(bytes, ids, false))
    }
}

fn on_open(dev: u64, ino: u64) -> io::Result<bool> {
    let mut guard = CACHE.lock().unwrap();
    let Some(cache) = guard.as_mut() else {
        return Ok(false);
    };
    let Some(&id) = cache.deferred.get(&(dev, ino)) else {
        return Ok(false);
    };
    cache.prepare(&cache.closure(vec![id]))?;
    cache.seen.insert(id);
    Ok(true)
}

fn mapped(module: &str) {
    if let Some(cache) = CACHE.lock().unwrap().as_mut()
        && cache.active.is_some()
        && let Some(&id) = cache.modules.get(module)
        && !FILES[id].pinned
    {
        cache.seen.insert(id);
    }
}

fn game_key(id: &str) -> u64 {
    u64::from_le_bytes(digest(id.as_bytes())[..8].try_into().unwrap())
}

/// Commit the observations before the next launch can reuse the game key.
pub(crate) fn finish_session(id: &str) -> bool {
    let mut guard = CACHE.lock().unwrap();
    let Some(cache) = guard.as_mut() else {
        return false;
    };
    let key = game_key(id);
    if cache.active != Some(key) {
        return false;
    }
    cache.active = None;
    let mut seen: Vec<_> = cache.seen.drain().collect();
    seen.sort_unstable();
    cache.history.insert(0, (key, seen));
    cache.history.truncate(16);
    true
}

pub(crate) fn persist_history() {
    // Serialize writers before taking a snapshot. Even a late worker saves
    // the latest completed sessions and never touches the active session.
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap();
    let (path, history) = {
        let guard = CACHE.lock().unwrap();
        let Some(cache) = guard.as_ref() else {
            return;
        };
        (cache.root.join(".history"), cache.history.clone())
    };
    if let Ok(bytes) = serde_json::to_vec(&history) {
        let _ = record(&path, &bytes);
    }
}

#[cfg(test)]
pub(crate) fn prepare_in(data: &Path) -> Result<PathBuf, String> {
    prepare_for(data, None, None)
}

pub(crate) fn prepare_for(
    data: &Path,
    game: Option<&str>,
    exe: Option<&Path>,
) -> Result<PathBuf, String> {
    let root = path(data);
    let predicted = exe.map(predict::imports).unwrap_or_default();
    let game = game.map(game_key);
    let mut guard = CACHE.lock().unwrap();
    if let Some(cache) = guard.as_mut() {
        if cache.root != root {
            return Err("Wine installation changed during execution".into());
        }
        if game.is_some() {
            cache
                .prepare(&cache.request(game, &predicted))
                .map_err(|e| e.to_string())?;
            cache.active = game;
            cache.seen.clear();
        }
    } else {
        let cache = Cache::start(&root, game, &predicted)
            .map_err(|e| format!("prepare Wine distribution: {e}"))?;
        adv_nt::file::bundled::install(on_open, mapped, cache.deferred.keys().copied());
        *guard = Some(cache);
    }
    drop(guard);
    let runtime_root = data.join("runtime");
    #[cfg(target_os = "ios")]
    crate::game_storage::exclude_from_backup(&runtime_root);
    let _ = prune_stale(&runtime_root, ID);
    Ok(root)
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

    // spec: HOST-SES-12, HOST-SES-15, HOST-SES-16, NAT-ID-1, NAT-ID-2, NT-FILE-5
    #[test]
    fn embedded_runtime_is_available_without_a_host_installation() {
        if FILES.is_empty() {
            return;
        }
        let base = std::env::temp_dir().join(format!("adv-wine-embedded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let stale = base.join("runtime/old-revision");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("ntdll.dll"), b"stale").unwrap();
        let start = std::time::Instant::now();
        let root = prepare_in(&base).unwrap();
        eprintln!("Wine initial preparation {:?}", start.elapsed());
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
            let file = &FILES[id];
            assert!(file.pinned && cache.ready[id], "{}", file.name);
            assert_eq!(
                digest(&fs::read(cache.root.join(file.name)).unwrap()),
                file.hash
            );
        }
    }

    fn verify_deferred(root: &Path, base: &Path) {
        verify_startup_modules(CACHE.lock().unwrap().as_ref().unwrap());
        let mut logical = 0;
        let mut allocated = 0;
        let mut cold = Vec::new();
        for (id, f) in FILES.iter().enumerate() {
            let file = root.join(f.name);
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
            BLOCKS.len(),
            cold.len()
        );
        let Some(&id) = cold.first() else { return };
        let alias = base.join("alias");
        let file = root.join(FILES[id].name);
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
        archive(|bytes| {
            let mut damaged = bytes.to_vec();
            let block = BLOCKS
                .iter()
                .find(|block| block.files.contains(&id))
                .unwrap();
            damaged[block.start + block.len - 1] ^= 1;
            let mut guard = CACHE.lock().unwrap();
            let cache = guard.as_mut().unwrap();
            let marker = root.join(".ready");
            fs::remove_file(&marker)?;
            assert!(
                cache
                    .initialize(&bytes[..bytes.len() - 1], &targets)
                    .is_err()
            );
            assert!(!marker.exists());
            assert!(cache.decode(&damaged, &targets, false).is_err());
            cache.initialize(bytes, &HashSet::new())?;
            assert_eq!(fs::read(&marker)?, ID.as_bytes());
            assert!(!cache.ready[id]);
            Ok(())
        })
        .unwrap();

        prepare_for(base, Some("test"), None).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut bytes = Vec::new();
                    adv_nt::file::bundled::open(&alias)
                        .unwrap()
                        .read_to_end(&mut bytes)
                        .unwrap();
                    assert_eq!(digest(&bytes), FILES[id].hash);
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
        let name = FILES[id]
            .name
            .rsplit('/')
            .next()
            .unwrap()
            .to_ascii_lowercase();
        // A delayed save from the previous session can run after either a
        // restart or a game switch. It must not consume the new observations.
        for game in ["test", "other"] {
            prepare_for(base, Some(game), None).unwrap();
            mapped(&name);
            persist_history();
            assert!(finish_session(game));
        }
        std::thread::scope(|scope| {
            scope.spawn(persist_history);
            scope.spawn(persist_history);
        });
        let cache = CACHE.lock().unwrap().take().unwrap();
        let saved: History =
            serde_json::from_slice(&fs::read(root.join(".history")).unwrap()).unwrap();
        assert_eq!(saved, cache.history);
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0], (game_key("other"), vec![id]));
        assert_eq!(saved[1], (game_key("test"), vec![id]));
        assert_eq!(saved[2], (game_key("test"), vec![id]));
        drop(cache);
        let start = std::time::Instant::now();
        let mut cache = Cache::start(root, Some(game_key("test")), &[]).unwrap();
        eprintln!("Wine cached preparation {:?}", start.elapsed());
        assert!(cache.ready[id]);
        cache.prepare(&cold.iter().copied().collect()).unwrap();
        let allocated: Vec<_> = FILES
            .iter()
            .map(|f| root.join(f.name).metadata().unwrap().blocks() * 512)
            .collect();
        let full: u64 = allocated.iter().sum();
        eprintln!("Wine fully populated {full} allocated bytes");
        for &i in &cold {
            assert_eq!(
                digest(&fs::read(root.join(FILES[i].name)).unwrap()),
                FILES[i].hash
            );
        }
        // Make a file that would otherwise be reclaimed read-only, as a
        // guest can do through the system32 link.
        let wanted = cache.request(Some(game_key("test")), &[]);
        cache.trim(&wanted, &allocated);
        let protected = cold.iter().copied().find(|&i| !cache.ready[i]);
        if let Some(i) = protected {
            fs::set_permissions(root.join(FILES[i].name), Permissions::from_mode(0o400)).unwrap();
        }
        drop(cache);
        // Simulate a write interrupted before the publication chmod.
        fs::set_permissions(&file, Permissions::from_mode(DEFERRED)).unwrap();
        fs::write(&file, b"partial").unwrap();
        let damaged = root.join("lib/wine/i386-windows/ntdll.dll");
        fs::write(&damaged, b"damaged").unwrap();
        fs::set_permissions(&damaged, Permissions::from_mode(0o400)).unwrap();
        let cache = Cache::start(root, Some(game_key("test")), &[]).unwrap();
        verify_startup_modules(&cache);
        assert_eq!(
            digest(&fs::read(damaged).unwrap()),
            FILES[cache.modules["ntdll.dll"]].hash
        );
        assert_eq!(digest(&fs::read(&file).unwrap()), FILES[id].hash);
        assert!(cache.ready[id]);
        if let Some(i) = protected {
            let path = root.join(FILES[i].name);
            assert!(cache.ready[i]);
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o400);
            assert_eq!(digest(&fs::read(path).unwrap()), FILES[i].hash);
        }
        if FILES.iter().map(|f| f.len).sum::<usize>() > 80 << 20 && logical < 70 << 20 {
            assert!(cold.iter().any(|&id| !cache.ready[id]));
        }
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
            name: "module.dll",
            len: bytes.len(),
            hash: digest(&bytes),
            pinned: false,
            deps: &[],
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
