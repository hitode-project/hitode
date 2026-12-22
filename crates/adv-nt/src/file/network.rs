//! Game files whose bytes stay on a network server until the guest reads them.
//!
//! A network game is a real folder of sparse files with the server's names and
//! sizes, so lookups, listings, sharing and save tracking need no special case.
//! Only reads do: [`Store`] knows which 64 KiB blocks of a file are present and
//! fetches the missing ones into the sparse file.
//!
//! Blocks are a cache. When they exceed the player's limit, the least recently
//! used ones return their space to the file system by hole punching. A file the
//! guest changes stops being a cache first: it is completed, dropped from the
//! manifest and is an ordinary local file from then on, so eviction can never
//! reach a save.
//!
//! The manifest on disk never claims a block that the file does not hold: data
//! is synced before the manifest names it, and a hole is punched only after the
//! manifest stopped naming the block. An extended attribute ties a file to its
//! entry, so a file that replaced another counts as local. While a listing is
//! applied the manifest says so, and opening it again finishes the work.
//!
//! Every write to a sparse file and every hole happens under the file's gate,
//! and none happens once the file was released to the guest.
pub(crate) mod guest;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime};

/// The unit of presence and eviction.
pub const BLOCK: u64 = 64 * 1024;
/// The longest run one request fetches.
const RUN: u64 = 16;
/// Requests in flight at once.
const WORKERS: usize = 4;
/// How long an unanswered wait keeps its blocks from eviction.
const WANT_LIFE: Duration = Duration::from_secs(2);
/// Fetched bytes after which the manifest is written again.
const SAVE_EVERY: u64 = 32 * 1024 * 1024;
/// How long a download that the player watches retries before it fails.
const PATIENCE: Duration = Duration::from_secs(10);
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(8);
const MAGIC: &[u8; 8] = b"HTNETF02";
const TAG: &CStr = c"user.hitode.network";

/// What identifies one state of a file on the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Version {
    pub size: u64,
    /// Seconds since 1970, or 0 when the server reports none.
    pub modified: u64,
    /// The server's entity tag, or empty.
    pub tag: String,
}

/// One entry of a server listing; `path` is relative, with `/` separators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
    pub version: Version,
}

/// Where a store's bytes come from. Calls block and come from worker threads.
pub trait Source: Send + Sync {
    /// Fills `bytes` from `offset` of `path`. [`io::ErrorKind::InvalidData`]
    /// reports that the file is not the one `version` names.
    fn read(&self, path: &str, version: &Version, offset: u64, bytes: &mut [u8]) -> io::Result<()>;
}

/// Why reads are waiting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The server cannot be reached; the store keeps trying.
    Offline(String),
    /// The server holds another version than the one this game started from.
    Changed(String),
    /// This device cannot store the bytes.
    Storage(String),
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(detail) => write!(f, "the server does not answer: {detail}"),
            Self::Changed(path) => write!(f, "{path} changed on the server"),
            Self::Storage(detail) => write!(f, "cannot store the download: {detail}"),
        }
    }
}

impl std::error::Error for Trouble {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Bytes on this device that the server can give again.
    pub cached: u64,
    /// Bytes of all files the server still backs.
    pub total: u64,
    /// How long the oldest unanswered read has waited.
    pub waiting: Option<Duration>,
    pub trouble: Option<Trouble>,
}

pub struct RemoteFile {
    id: u64,
    remote: String,
    version: Version,
    /// Relative to the store's root.
    path: Mutex<PathBuf>,
    /// A file the host reads itself or the player downloaded; never evicted.
    pinned: AtomicBool,
    /// Set under the gate once the file belongs to the guest.
    released: AtomicBool,
    /// Whether a read has asked for blocks and not collected them.
    waiting: AtomicBool,
    present: Vec<AtomicU64>,
    /// The store clock at a block's last use, with `HOT` once it was reused.
    used: Vec<AtomicU32>,
    /// Held shared from the presence check to the end of a read and while a
    /// fetch stores blocks; held alone to clear, punch or release.
    gate: RwLock<()>,
    /// Opened at the first fetch. An open descriptor also keeps the inode of a
    /// deleted file from naming a new one.
    file: Mutex<Option<Arc<File>>>,
    next: AtomicU64,
}

const HOT: u32 = 1 << 31;
/// Uses this many fetches apart count as separate uses.
const REUSE: u32 = 32;
/// How many fetches longer a reused block stays than one read once, so that a
/// scan or a film does not push out what the game keeps coming back to.
const HOT_LIFE: u32 = 4096;
/// The most blocks one request queues; a longer wait asks again.
const ASK: u64 = 256;

impl RemoteFile {
    fn new(id: u64, remote: String, path: PathBuf, version: Version) -> Self {
        let blocks = version.size.div_ceil(BLOCK) as usize;
        Self {
            id,
            remote,
            path: Mutex::new(path),
            pinned: AtomicBool::new(false),
            released: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            present: (0..blocks.div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect(),
            used: (0..blocks).map(|_| AtomicU32::new(0)).collect(),
            gate: RwLock::new(()),
            file: Mutex::new(None),
            next: AtomicU64::new(u64::MAX),
            version,
        }
    }

    pub fn size(&self) -> u64 {
        self.version.size
    }

    fn blocks(&self) -> u64 {
        self.used.len() as u64
    }

    fn has(&self, block: u64) -> bool {
        self.present[(block / 64) as usize].load(Ordering::Acquire) >> (block % 64) & 1 != 0
    }

    /// Whether the block was absent before.
    fn set(&self, block: u64) -> bool {
        let bit = 1 << (block % 64);
        self.present[(block / 64) as usize].fetch_or(bit, Ordering::AcqRel) & bit == 0
    }

    fn clear(&self, block: u64) -> bool {
        let bit = 1 << (block % 64);
        self.present[(block / 64) as usize].fetch_and(!bit, Ordering::AcqRel) & bit != 0
    }

    fn block_len(&self, block: u64) -> u64 {
        (self.version.size - block * BLOCK).min(BLOCK)
    }

    fn cached(&self) -> u64 {
        (0..self.blocks())
            .filter(|&block| self.has(block))
            .map(|block| self.block_len(block))
            .sum()
    }

    /// The blocks that bytes `offset..offset + length` touch.
    fn span(&self, offset: u64, length: u64) -> std::ops::Range<u64> {
        let end = offset.saturating_add(length).min(self.version.size);
        if offset >= end {
            return 0..0;
        }
        offset / BLOCK..end.div_ceil(BLOCK)
    }

    fn complete(&self, span: std::ops::Range<u64>) -> bool {
        span.into_iter().all(|block| self.has(block))
    }

    fn touch(&self, span: std::ops::Range<u64>, clock: u32) {
        for block in span {
            let cell = &self.used[block as usize];
            let old = cell.load(Ordering::Relaxed);
            let last = old & !HOT;
            let hot = old & HOT != 0 || (last != 0 && clock.saturating_sub(last) >= REUSE);
            cell.store(clock | if hot { HOT } else { 0 }, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Job {
    file: u64,
    block: u64,
}

struct Want {
    file: u64,
    span: std::ops::Range<u64>,
    since: Instant,
    seen: Instant,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    queued: HashSet<Job>,
    wants: Vec<Want>,
    trouble: Option<Trouble>,
    /// Bumped whenever blocks arrive, trouble changes or the store closes.
    revision: u64,
}

#[derive(Default)]
struct Files {
    by_id: BTreeMap<u64, Arc<RemoteFile>>,
    by_inode: HashMap<(u64, u64), Arc<RemoteFile>>,
}

struct Shared {
    root: PathBuf,
    manifest: PathBuf,
    limit: AtomicU64,
    /// Bytes present in files that are not pinned.
    evictable: AtomicU64,
    unsaved: AtomicU64,
    clock: AtomicU32,
    /// Server paths that this device no longer takes from the server.
    detached: Mutex<BTreeSet<String>>,
    files: RwLock<Files>,
    queue: Mutex<Queue>,
    /// Signals workers that jobs arrived.
    work: Condvar,
    /// Signals waiting readers that `Queue::revision` changed.
    arrived: Condvar,
    closed: AtomicBool,
    /// Serializes manifest writes and eviction.
    saving: Mutex<()>,
    source: Box<dyn Source>,
}

/// One network game's files. Dropping it stops the workers and saves.
pub struct Store {
    shared: Arc<Shared>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

/// The result of asking for bytes without blocking.
pub enum Access<'a> {
    /// The bytes are in the file and stay there while this is held.
    Ready(RwLockReadGuard<'a, ()>),
    Pending,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A listing's path as one below the game folder.
fn relative(path: &str) -> io::Result<PathBuf> {
    let result = PathBuf::from(path);
    // `components` drops empty and `.` parts, so check the text itself too.
    let plain = !path.is_empty()
        && !path.contains(['\0', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && result
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !plain {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unusable file name: {path}"),
        ));
    }
    Ok(result)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_tag(file: &File, id: u64) -> io::Result<()> {
    let value = id.to_le_bytes();
    // SAFETY: a live descriptor, a C string and eight readable bytes.
    check(unsafe {
        #[cfg(target_vendor = "apple")]
        {
            libc::fsetxattr(
                file.as_raw_fd(),
                TAG.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            libc::fsetxattr(
                file.as_raw_fd(),
                TAG.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        }
    })
}

/// Whether `path` may lack bytes that only its server has.
pub fn is_remote(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| tag(&file).is_some())
}

fn tag(file: &File) -> Option<u64> {
    let mut value = [0u8; 8];
    // SAFETY: a live descriptor, a C string and eight writable bytes.
    let count = unsafe {
        #[cfg(target_vendor = "apple")]
        {
            libc::fgetxattr(
                file.as_raw_fd(),
                TAG.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            libc::fgetxattr(
                file.as_raw_fd(),
                TAG.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        }
    };
    (count == 8).then(|| u64::from_le_bytes(value))
}

/// Orders file data before the manifest without draining the drive cache.
fn sync(file: &File) -> io::Result<()> {
    // SAFETY: a live descriptor.
    check(unsafe { libc::fsync(file.as_raw_fd()) })
}

/// Returns a block-aligned range's space to the file system.
fn punch(file: &File, offset: u64, length: u64) -> io::Result<()> {
    const PAGE: u64 = 4096;
    let length = length.next_multiple_of(PAGE);
    #[cfg(target_vendor = "apple")]
    {
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: offset as libc::off_t,
            fp_length: length as libc::off_t,
        };
        // SAFETY: a live descriptor and an initialized argument.
        check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) })
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: a live descriptor.
        check(unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset as libc::off_t,
                length as libc::off_t,
            )
        })
    }
}

fn inode(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Files the host reads itself, outside the guest's file calls: program images,
/// fonts, and the scripts and settings a session prepares from.
fn host_reads(path: &Path) -> bool {
    const KINDS: [&str; 10] = [
        "exe", "dll", "ini", "bat", "cmd", "reg", "ttf", "ttc", "otf", "fon",
    ];
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // An installer leaves its state template beside the game.
    name.ends_with("_inst.xml")
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| KINDS.contains(&extension))
}

impl Shared {
    fn file(&self, id: u64) -> Option<Arc<RemoteFile>> {
        self.files.read().unwrap().by_id.get(&id).cloned()
    }

    fn open(&self, file: &RemoteFile) -> io::Result<Arc<File>> {
        let mut slot = lock(&file.file);
        if let Some(file) = slot.as_ref() {
            return Ok(file.clone());
        }
        let path = self.root.join(&*lock(&file.path));
        let opened = Arc::new(OpenOptions::new().read(true).write(true).open(path)?);
        if tag(&opened) != Some(file.id) {
            return Err(io::Error::other("a network file was replaced"));
        }
        *slot = Some(opened.clone());
        Ok(opened)
    }

    fn request(&self, file: &RemoteFile, span: std::ops::Range<u64>, ahead: u64) {
        let now = Instant::now();
        let mut queue = lock(&self.queue);
        let queue = &mut *queue;
        let idle = queue.queued.is_empty();
        let mut fresh = false;
        if !span.is_empty() {
            file.waiting.store(true, Ordering::Relaxed);
            match queue
                .wants
                .iter_mut()
                .find(|want| want.file == file.id && want.span == span)
            {
                Some(want) => want.seen = now,
                None => {
                    fresh = true;
                    queue.wants.push(Want {
                        file: file.id,
                        span: span.clone(),
                        since: now,
                        seen: now,
                    });
                }
            }
        }
        let missing: Vec<_> = span
            .clone()
            .filter(|&block| !file.has(block))
            .take(ASK as usize)
            .collect();
        // Blocks the guest waits for go before read-ahead.
        for &block in missing.iter().rev() {
            let job = Job {
                file: file.id,
                block,
            };
            if queue.queued.insert(job.clone()) {
                queue.jobs.push_front(job);
            } else if fresh && let Some(at) = queue.jobs.iter().position(|other| *other == job) {
                queue.jobs.remove(at);
                queue.jobs.push_front(job);
            }
        }
        for block in (span.end..(span.end + ahead).min(file.blocks())).filter(|&b| !file.has(b)) {
            let job = Job {
                file: file.id,
                block,
            };
            if queue.queued.insert(job.clone()) {
                queue.jobs.push_back(job);
            }
        }
        if !queue.jobs.is_empty() {
            self.work.notify_all();
            if idle {
                self.arrived.notify_all();
            }
        }
    }

    fn answered(&self, file: &RemoteFile, span: &std::ops::Range<u64>) {
        if !file.waiting.load(Ordering::Relaxed) {
            return;
        }
        let mut queue = lock(&self.queue);
        queue
            .wants
            .retain(|want| want.file != file.id || want.span != *span);
        if !queue.wants.iter().any(|want| want.file == file.id) {
            file.waiting.store(false, Ordering::Relaxed);
        }
    }

    fn announce(&self, change: impl FnOnce(&mut Queue)) {
        let mut queue = lock(&self.queue);
        change(&mut queue);
        queue.revision += 1;
        drop(queue);
        self.arrived.notify_all();
    }

    /// The next run of adjacent queued blocks.
    fn take(&self) -> Option<(u64, std::ops::Range<u64>)> {
        let mut queue = lock(&self.queue);
        loop {
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            if let Some(first) = queue.jobs.pop_front() {
                let mut end = first.block + 1;
                while end - first.block < RUN {
                    let next = Job {
                        file: first.file,
                        block: end,
                    };
                    let Some(at) = queue.jobs.iter().position(|job| *job == next) else {
                        break;
                    };
                    queue.jobs.remove(at);
                    end += 1;
                }
                return Some((first.file, first.block..end));
            }
            queue = self
                .work
                .wait(queue)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    fn fetch(&self, file: &RemoteFile, run: &std::ops::Range<u64>) -> Result<(), Trouble> {
        let offset = run.start * BLOCK;
        let length = (run.end * BLOCK).min(file.size()) - offset;
        let mut bytes = vec![0; length as usize];
        self.source
            .read(&file.remote, &file.version, offset, &mut bytes)
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => Trouble::Changed(file.remote.clone()),
                _ => Trouble::Offline(error.to_string()),
            })?;
        let _gate = file.gate.read().unwrap();
        if file.released.load(Ordering::Acquire) {
            return Ok(());
        }
        self.open(file)
            .and_then(|file| file.write_all_at(&bytes, offset))
            .map_err(|error| Trouble::Storage(error.to_string()))?;
        // New blocks count as just used, so eviction cannot take them before
        // the read that asked for them.
        let clock = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
        let mut added = 0;
        for block in run.clone() {
            file.used[block as usize].fetch_max(clock, Ordering::Relaxed);
            if file.set(block) {
                added += file.block_len(block);
            }
        }
        if !file.pinned.load(Ordering::Acquire) {
            self.evictable.fetch_add(added, Ordering::AcqRel);
        }
        self.unsaved.fetch_add(added, Ordering::AcqRel);
        Ok(())
    }

    fn work(&self) {
        while let Some((id, run)) = self.take() {
            let mut delay = RETRY_MIN;
            while let Some(file) = self.file(id) {
                let result = self.fetch(&file, &run);
                if self.closed.load(Ordering::Acquire) {
                    return;
                }
                let Err(trouble) = result else {
                    break;
                };
                // A full device runs below the limit rather than stopping.
                if matches!(trouble, Trouble::Storage(_))
                    && let Err(error) = self.evict(self.evictable.load(Ordering::Acquire) / 2)
                {
                    log::warn!("network files: {error}");
                }
                self.announce(|queue| queue.trouble = Some(trouble));
                let queue = lock(&self.queue);
                drop(
                    self.work
                        .wait_timeout_while(queue, delay, |_| !self.closed.load(Ordering::Acquire))
                        .unwrap_or_else(|poison| poison.into_inner()),
                );
                if self.closed.load(Ordering::Acquire) {
                    return;
                }
                delay = (delay * 2).min(RETRY_MAX);
            }
            self.announce(|queue| {
                for block in run.clone() {
                    queue.queued.remove(&Job { file: id, block });
                }
                queue.trouble = None;
            });
            let limit = self.limit.load(Ordering::Acquire);
            let result = if self.evictable.load(Ordering::Acquire) > limit {
                self.evict(limit / 8 * 7)
            } else if self.unsaved.load(Ordering::Acquire) >= SAVE_EVERY {
                self.save()
            } else {
                Ok(())
            };
            if let Err(error) = result {
                log::warn!("network files: {error}");
            }
        }
    }

    fn status(&self) -> Status {
        let files: Vec<_> = {
            let files = self.files.read().unwrap();
            files.by_id.values().cloned().collect()
        };
        let queue = lock(&self.queue);
        Status {
            cached: files.iter().map(|file| file.cached()).sum(),
            total: files.iter().map(|file| file.size()).sum(),
            waiting: queue
                .wants
                .iter()
                .filter(|want| want.seen.elapsed() < WANT_LIFE)
                .map(|want| want.since.elapsed())
                .max(),
            trouble: queue.trouble.clone(),
        }
    }

    fn watch(&self, patience: Duration, report: impl Fn(Option<Status>)) {
        let mut told: Option<Option<Trouble>> = None;
        loop {
            {
                let queue = lock(&self.queue);
                if self.closed.load(Ordering::Acquire) {
                    return;
                }
                if queue.queued.is_empty() && told.is_none() {
                    drop(self.arrived.wait(queue));
                } else {
                    drop(self.arrived.wait_timeout(queue, WANT_LIFE / 4));
                }
            }
            let status = self.status();
            let now = status
                .waiting
                .is_some_and(|waited| waited > patience)
                .then(|| status.trouble.clone());
            if now != told {
                report(now.is_some().then_some(status));
                told = now;
            }
        }
    }

    /// Frees the least valuable blocks until at most `target` bytes remain.
    fn evict(&self, target: u64) -> io::Result<()> {
        let _saving = lock(&self.saving);
        let files: Vec<_> = self.files.read().unwrap().by_id.values().cloned().collect();
        let wanted: Vec<_> = {
            let mut queue = lock(&self.queue);
            queue.wants.retain(|want| want.seen.elapsed() < WANT_LIFE);
            queue
                .wants
                .iter()
                .map(|want| (want.file, want.span.clone()))
                .collect()
        };
        let mut present = 0;
        let mut blocks = Vec::new();
        for file in files.iter().filter(|f| !f.pinned.load(Ordering::Acquire)) {
            let spans: Vec<_> = wanted.iter().filter(|want| want.0 == file.id).collect();
            for block in (0..file.blocks()).filter(|&block| file.has(block)) {
                present += file.block_len(block);
                if spans.iter().all(|(_, span)| !span.contains(&block)) {
                    let used = file.used[block as usize].load(Ordering::Relaxed);
                    let bonus = if used & HOT != 0 { HOT_LIFE } else { 0 };
                    blocks.push(((used & !HOT) + bonus, file, block));
                }
            }
        }
        blocks.sort_unstable_by_key(|(used, file, block)| (*used, file.id, *block));
        let mut victims = Vec::new();
        for (_, file, block) in blocks {
            if present <= target {
                break;
            }
            // Readers that saw the block present finish before it goes.
            let _gate = file.gate.write().unwrap();
            if file.clear(block) {
                present -= file.block_len(block);
                victims.push((file, block));
            }
        }
        // Fetches since the count above make this low until the next eviction.
        self.evictable.store(present, Ordering::Release);
        if victims.is_empty() {
            return Ok(());
        }
        self.write_manifest(false)?;
        for (file, block) in victims {
            let _gate = file.gate.write().unwrap();
            // A read may have fetched the block again since.
            if !file.has(block) {
                punch(&*self.open(file)?, block * BLOCK, file.block_len(block))?;
            }
        }
        Ok(())
    }

    /// Requires `saving`.
    fn recount(&self) {
        let present = self
            .files
            .read()
            .unwrap()
            .by_id
            .values()
            .filter(|file| !file.pinned.load(Ordering::Acquire))
            .map(|file| file.cached())
            .sum();
        self.evictable.store(present, Ordering::Release);
    }

    /// Creates the sparse file of a manifest entry. The tag comes last: a file
    /// that has it is whole.
    fn materialize(&self, file: &RemoteFile) -> io::Result<()> {
        let host = self.root.join(&*lock(&file.path));
        if let Some(parent) = host.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let created = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&host)?;
        created.set_len(file.version.size)?;
        if file.version.modified != 0 {
            created.set_modified(
                SystemTime::UNIX_EPOCH + Duration::from_secs(file.version.modified),
            )?;
        }
        set_tag(&created, file.id)
    }

    fn save(&self) -> io::Result<()> {
        let _saving = lock(&self.saving);
        self.write_manifest(false)
    }

    /// Requires `saving`. `updating` says that entries may lack their files.
    fn write_manifest(&self, updating: bool) -> io::Result<()> {
        self.unsaved.store(0, Ordering::Release);
        let files: Vec<_> = self.files.read().unwrap().by_id.values().cloned().collect();
        let mut bytes = MAGIC.to_vec();
        let text = |bytes: &mut Vec<u8>, text: &str| {
            bytes.extend((text.len() as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
        };
        bytes.push(u8::from(updating));
        let detached = lock(&self.detached).clone();
        bytes.extend((detached.len() as u32).to_le_bytes());
        for path in &detached {
            text(&mut bytes, path);
        }
        bytes.extend((files.len() as u32).to_le_bytes());
        for file in files {
            // The bits are read before the sync that makes them true on disk.
            let present: Vec<u64> = file
                .present
                .iter()
                .map(|word| word.load(Ordering::Acquire))
                .collect();
            if let Some(file) = lock(&file.file).as_ref() {
                sync(file)?;
            }
            bytes.extend(file.id.to_le_bytes());
            bytes.push(u8::from(file.pinned.load(Ordering::Acquire)));
            text(&mut bytes, &file.remote);
            let path = lock(&file.path).clone();
            text(&mut bytes, path.to_str().ok_or(io::ErrorKind::InvalidData)?);
            bytes.extend(file.version.size.to_le_bytes());
            bytes.extend(file.version.modified.to_le_bytes());
            text(&mut bytes, &file.version.tag);
            for word in present {
                bytes.extend(word.to_le_bytes());
            }
        }
        let partial = self.manifest.with_extension("tmp");
        let mut output = File::create(&partial)?;
        output.write_all(&bytes)?;
        sync(&output)?;
        std::fs::rename(partial, &self.manifest)
    }
}

impl Shared {
    fn load(&self, recorded: Vec<RemoteFile>, updating: bool) -> io::Result<()> {
        let _saving = lock(&self.saving);
        let mut files = Files::default();
        for file in recorded {
            let path = self.root.join(&*lock(&file.path));
            let own = |path: &Path| {
                File::open(path).ok().filter(|opened| {
                    tag(opened) == Some(file.id)
                        && opened
                            .metadata()
                            .is_ok_and(|m| m.len() == file.version.size)
                })
            };
            let mut opened = own(&path);
            if opened.is_none() && updating {
                for word in &file.present {
                    word.store(0, Ordering::Relaxed);
                }
                self.materialize(&file)?;
                opened = own(&path);
            }
            let Some(opened) = opened else {
                // Deleted, replaced or cut short here: the player's from now on.
                lock(&self.detached).insert(file.remote.clone());
                continue;
            };
            let metadata = opened.metadata()?;
            // Space that a stopped run fetched or freed but did not finish.
            if metadata.blocks() * 512 > file.cached().next_multiple_of(BLOCK) {
                let writable = OpenOptions::new().write(true).open(&path)?;
                for block in (0..file.blocks()).filter(|&block| !file.has(block)) {
                    punch(&writable, block * BLOCK, file.block_len(block))?;
                }
            }
            let file = Arc::new(file);
            files.by_inode.insert(inode(&metadata), file.clone());
            files.by_id.insert(file.id, file);
        }
        *self.files.write().unwrap() = files;
        self.recount();
        if updating {
            self.write_manifest(false)?;
        }
        Ok(())
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn long(&mut self) -> io::Result<u64> {
        self.bytes().map(u64::from_le_bytes)
    }
    fn int(&mut self) -> io::Result<u32> {
        self.bytes().map(u32::from_le_bytes)
    }
    fn text(&mut self) -> io::Result<String> {
        let length = self.int()? as usize;
        let (text, rest) = self
            .0
            .split_at_checked(length)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        self.0 = rest;
        String::from_utf8(text.to_vec()).map_err(|_| io::ErrorKind::InvalidData.into())
    }
}

#[derive(Default)]
struct Manifest {
    updating: bool,
    detached: BTreeSet<String>,
    files: Vec<RemoteFile>,
}

fn read_manifest(path: &Path) -> io::Result<Manifest> {
    let bytes = std::fs::read(path)?;
    let mut reader = Reader(&bytes);
    if &reader.bytes::<8>()? != MAGIC {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let updating = reader.bytes::<1>()?[0] != 0;
    let mut detached = BTreeSet::new();
    for _ in 0..reader.int()? {
        detached.insert(reader.text()?);
    }
    let count = reader.int()?;
    let mut files = Vec::new();
    for _ in 0..count {
        let id = reader.long()?;
        let pinned = reader.bytes::<1>()?[0] != 0;
        let remote = reader.text()?;
        let path = relative(&reader.text()?)?;
        let version = Version {
            size: reader.long()?,
            modified: reader.long()?,
            tag: reader.text()?,
        };
        // A damaged size must not reserve memory the manifest cannot fill.
        if version.size.div_ceil(BLOCK).div_ceil(64) > reader.0.len() as u64 / 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = RemoteFile::new(id, remote, path, version);
        file.pinned.store(pinned, Ordering::Relaxed);
        for word in &file.present {
            word.store(reader.long()?, Ordering::Relaxed);
        }
        files.push(file);
    }
    Ok(Manifest {
        updating,
        detached,
        files,
    })
}

impl Store {
    /// Opens the game folder `root`, whose state is in `manifest`. A missing
    /// manifest starts an empty one; [`Store::update`] fills it.
    pub fn open(
        root: PathBuf,
        manifest: PathBuf,
        limit: u64,
        source: Box<dyn Source>,
    ) -> io::Result<Self> {
        let recorded = match read_manifest(&manifest) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Manifest::default(),
            recorded => recorded?,
        };
        let shared = Arc::new(Shared {
            root,
            manifest,
            limit: AtomicU64::new(limit),
            evictable: AtomicU64::new(0),
            unsaved: AtomicU64::new(0),
            clock: AtomicU32::new(0),
            detached: Mutex::new(recorded.detached),
            files: RwLock::default(),
            queue: Mutex::default(),
            work: Condvar::new(),
            arrived: Condvar::new(),
            closed: AtomicBool::new(false),
            saving: Mutex::new(()),
            source,
        });
        shared.load(recorded.files, recorded.updating)?;
        let workers = (0..WORKERS)
            .map(|index| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("network-files-{index}"))
                    .spawn(move || shared.work())
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { shared, workers })
    }

    pub fn root(&self) -> &Path {
        &self.shared.root
    }

    /// Makes the folder match a complete server listing. Files that the guest or
    /// the player changed, moved or deleted here stay as they are.
    pub fn update(&self, listing: &[Entry]) -> io::Result<()> {
        let shared = &self.shared;
        let _saving = lock(&shared.saving);
        let paths = listing
            .iter()
            .map(|entry| relative(&entry.path))
            .collect::<io::Result<Vec<_>>>()?;
        std::fs::create_dir_all(&shared.root)?;
        let mut files = shared.files.write().unwrap();
        let mut known: HashMap<String, Arc<RemoteFile>> = files
            .by_id
            .values()
            .map(|file| (file.remote.clone(), file.clone()))
            .collect();
        let mut next = files.by_id.keys().next_back().map_or(1, |id| id + 1);
        let mut created = Vec::new();
        let mut retired = Vec::new();
        for (entry, path) in listing.iter().zip(paths) {
            if entry.directory {
                std::fs::create_dir_all(shared.root.join(path))?;
                continue;
            }
            let path = match known.remove(&entry.path) {
                Some(old) if old.version == entry.version => continue,
                Some(old) => {
                    let path = lock(&old.path).clone();
                    retired.push(old);
                    path
                }
                None if lock(&shared.detached).contains(&entry.path) => continue,
                // An untagged file is the player's own.
                None if File::open(shared.root.join(&path)).is_ok_and(|f| tag(&f).is_none()) => {
                    lock(&shared.detached).insert(entry.path.clone());
                    continue;
                }
                None => path,
            };
            let file = RemoteFile::new(next, entry.path.clone(), path, entry.version.clone());
            file.pinned
                .store(host_reads(Path::new(&entry.path)), Ordering::Relaxed);
            created.push(Arc::new(file));
            next += 1;
        }
        let gone: Vec<_> = known.into_values().collect();
        for old in retired.iter().chain(&gone) {
            let _gate = old.gate.write().unwrap();
            old.released.store(true, Ordering::Release);
            files.by_id.remove(&old.id);
            files.by_inode.retain(|_, file| file.id != old.id);
        }
        // Files the server lost were never changed here.
        for old in &gone {
            std::fs::remove_file(shared.root.join(&*lock(&old.path)))?;
        }
        for file in &created {
            files.by_id.insert(file.id, file.clone());
        }
        drop(files);
        if !created.is_empty() {
            shared.write_manifest(true)?;
        }
        for file in created {
            shared.materialize(&file)?;
            let metadata = std::fs::metadata(shared.root.join(&*lock(&file.path)))?;
            shared
                .files
                .write()
                .unwrap()
                .by_inode
                .insert(inode(&metadata), file);
        }
        shared.recount();
        shared.write_manifest(false)
    }

    /// The network file behind a descriptor, if the server still backs it.
    pub fn of_fd(&self, fd: RawFd) -> Option<Arc<RemoteFile>> {
        // SAFETY: a zeroed stat is a valid buffer for fstat to fill.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a descriptor the caller keeps open and a valid buffer.
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return None;
        }
        self.of_inode((stat.st_dev as u64, stat.st_ino as u64))
    }

    pub fn of_path(&self, path: &Path) -> Option<Arc<RemoteFile>> {
        self.of_inode(inode(&std::fs::metadata(path).ok()?))
    }

    fn of_inode(&self, inode: (u64, u64)) -> Option<Arc<RemoteFile>> {
        self.shared
            .files
            .read()
            .unwrap()
            .by_inode
            .get(&inode)
            .cloned()
    }

    /// Whether the bytes can be read from the file now. Pending bytes are on
    /// their way; ask again.
    pub fn access<'a>(&self, file: &'a RemoteFile, offset: u64, length: u64) -> Access<'a> {
        let span = file.span(offset, length);
        let gate = file.gate.read().unwrap();
        let sequential = file.next.swap(span.end, Ordering::Relaxed);
        let ahead = if sequential == span.start || sequential == span.start + 1 {
            RUN
        } else {
            0
        };
        // The host file is the truth of a released one.
        if file.released.load(Ordering::Acquire) {
            return Access::Ready(gate);
        }
        if file.complete(span.clone()) {
            file.touch(
                span.clone(),
                self.shared.clock.load(Ordering::Relaxed).max(1),
            );
            // Keep a sequential stream ahead of the guest.
            if ahead != 0 && span.end < file.blocks() && !file.has(span.end) {
                self.shared.request(file, span.end..span.end, ahead);
            }
            self.shared.answered(file, &span);
            return Access::Ready(gate);
        }
        drop(gate);
        // Asking again for the same bytes must still look sequential.
        file.next.store(sequential, Ordering::Relaxed);
        self.shared.request(file, span, ahead);
        Access::Pending
    }

    /// Like [`Store::access`], blocking the thread. Fails once the store closes.
    pub fn wait<'a>(
        &self,
        file: &'a RemoteFile,
        offset: u64,
        length: u64,
    ) -> io::Result<RwLockReadGuard<'a, ()>> {
        loop {
            if let Some(gate) = self.wait_once(file, offset, length)? {
                return Ok(gate);
            }
        }
    }

    /// Like [`Store::wait`] for the launcher's own work: stops when `running`
    /// says so, and fails when the server does not answer for a while.
    fn wait_patiently<'a>(
        &self,
        file: &'a RemoteFile,
        offset: u64,
        length: u64,
        mut running: impl FnMut() -> bool,
    ) -> io::Result<RwLockReadGuard<'a, ()>> {
        let started = Instant::now();
        loop {
            if let Some(gate) = self.wait_once(file, offset, length)? {
                return Ok(gate);
            }
            if !running() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if started.elapsed() > PATIENCE
                && let Some(trouble) = lock(&self.shared.queue).trouble.clone()
            {
                return Err(io::Error::other(trouble));
            }
        }
    }

    /// The whole of a small file at `path`, for host code outside a session.
    pub fn contents(&self, path: &Path) -> io::Result<Vec<u8>> {
        let Some(file) = self.of_path(path) else {
            return std::fs::read(path);
        };
        let gate = self.wait_patiently(&file, 0, file.size(), || true)?;
        let bytes = std::fs::read(path);
        drop(gate);
        bytes
    }

    /// Waits for one change of the store at most.
    fn wait_once<'a>(
        &self,
        file: &'a RemoteFile,
        offset: u64,
        length: u64,
    ) -> io::Result<Option<RwLockReadGuard<'a, ()>>> {
        let revision = lock(&self.shared.queue).revision;
        if let Access::Ready(gate) = self.access(file, offset, length) {
            return Ok(Some(gate));
        }
        let queue = lock(&self.shared.queue);
        // Renews the wait's claim on its blocks well within WANT_LIFE.
        drop(
            self.shared
                .arrived
                .wait_timeout_while(queue, WANT_LIFE / 4, |queue| {
                    queue.revision == revision && !self.shared.closed.load(Ordering::Acquire)
                })
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the game is closing",
            ));
        }
        Ok(None)
    }

    /// Reads what is in the file at `offset`, fetching it first if needed.
    pub fn read(&self, file: &RemoteFile, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        let _gate = self.wait(file, offset, bytes.len() as u64)?;
        self.shared.open(file)?.read_at(bytes, offset)
    }

    /// Turns a file into an ordinary local one, so the guest may change it. With
    /// `keep`, returns false while bytes are missing; ask for the whole file
    /// first. Without it, the caller has just cut the file to nothing.
    pub fn release(&self, file: &RemoteFile, keep: bool) -> io::Result<bool> {
        let shared = &self.shared;
        let _saving = lock(&shared.saving);
        if shared.file(file.id).is_none() {
            return Ok(true);
        }
        let opened = shared.open(file)?;
        {
            let _gate = file.gate.write().unwrap();
            if keep && !file.complete(0..file.blocks()) {
                return Ok(false);
            }
            if keep {
                sync(&opened)?;
            } else {
                // A fetch may have written since the caller cut the file.
                opened.set_len(0)?;
            }
            // SAFETY: a live descriptor and a C string.
            check(unsafe {
                #[cfg(target_vendor = "apple")]
                {
                    libc::fremovexattr(opened.as_raw_fd(), TAG.as_ptr(), 0)
                }
                #[cfg(not(target_vendor = "apple"))]
                {
                    libc::fremovexattr(opened.as_raw_fd(), TAG.as_ptr())
                }
            })?;
            file.released.store(true, Ordering::Release);
        }
        {
            let mut files = shared.files.write().unwrap();
            files.by_id.remove(&file.id);
            files.by_inode.retain(|_, other| other.id != file.id);
        }
        lock(&shared.detached).insert(file.remote.clone());
        shared.recount();
        shared.write_manifest(false)?;
        Ok(true)
    }

    /// Follows a rename of a file or of a folder above network files.
    pub fn renamed(&self, from: &Path, to: &Path) -> io::Result<()> {
        let shared = &self.shared;
        let (Ok(from), Ok(to)) = (
            from.strip_prefix(&shared.root),
            to.strip_prefix(&shared.root),
        ) else {
            return Ok(());
        };
        let mut moved = false;
        for file in shared.files.read().unwrap().by_id.values() {
            let mut path = lock(&file.path);
            if let Ok(rest) = path.strip_prefix(from) {
                *path = if rest.as_os_str().is_empty() {
                    to.to_owned()
                } else {
                    to.join(rest)
                };
                moved = true;
            }
        }
        if moved { shared.save() } else { Ok(()) }
    }

    /// Before the guest deletes or replaces `path`: keeps the file's inode from
    /// naming a new file while handles to the old one may still read it.
    pub fn deleting(&self, path: &Path) -> io::Result<()> {
        match self.of_path(path) {
            Some(file) => self.shared.open(&file).map(drop),
            None => Ok(()),
        }
    }

    /// Downloads what matches `select`, reporting the bytes present so far.
    pub fn complete(
        &self,
        select: impl Fn(&Path) -> bool,
        mut progress: impl FnMut(u64) -> bool,
    ) -> io::Result<()> {
        let files: Vec<_> = self
            .shared
            .files
            .read()
            .unwrap()
            .by_id
            .values()
            .filter(|file| select(&lock(&file.path)))
            .cloned()
            .collect();
        let mut done = 0;
        for file in files {
            file.pinned.store(true, Ordering::Release);
            {
                let _saving = lock(&self.shared.saving);
                self.shared.recount();
            }
            let mut offset = 0;
            while offset < file.size() {
                let length = (file.size() - offset).min(RUN * BLOCK * WORKERS as u64);
                drop(self.wait_patiently(&file, offset, length, || progress(done + offset))?);
                offset += length;
                if !progress(done + offset) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
            done += file.size();
        }
        self.shared.save()
    }

    /// Whether the host reads `path` itself, outside the guest's file calls.
    pub fn host_reads(path: &Path) -> bool {
        host_reads(path)
    }

    /// Whether every file that `select` names is here completely.
    pub fn has(&self, select: impl Fn(&Path) -> bool) -> bool {
        let files = self.shared.files.read().unwrap();
        files
            .by_id
            .values()
            .all(|file| !select(&lock(&file.path)) || file.complete(0..file.blocks()))
    }

    /// Bytes that count toward the limit.
    pub fn evictable(&self) -> u64 {
        self.shared.evictable.load(Ordering::Acquire)
    }

    /// Downloads the files the host reads itself. A session starts after this.
    pub fn prepare(&self, progress: impl FnMut(u64) -> bool) -> io::Result<()> {
        self.complete(host_reads, progress)
    }

    /// Frees every block the server can give again, except [`Store::prepare`]'s.
    pub fn free(&self) -> io::Result<()> {
        for file in self.shared.files.read().unwrap().by_id.values() {
            let kept = host_reads(Path::new(&file.remote));
            file.pinned.store(kept, Ordering::Release);
        }
        self.shared.evict(0)?;
        self.shared.save()
    }

    pub fn set_limit(&self, limit: u64) -> io::Result<()> {
        self.shared.limit.store(limit, Ordering::Release);
        self.shared.evict(limit)
    }

    pub fn status(&self) -> Status {
        self.shared.status()
    }

    /// Reports when reads start to wait longer than `patience`, why, and when
    /// they no longer do. The thread sleeps without a timer while nothing is
    /// being fetched, and ends when the store closes.
    pub fn watch(
        &self,
        patience: Duration,
        report: impl Fn(Option<Status>) + Send + 'static,
    ) -> io::Result<()> {
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("network-files-watch".into())
            .spawn(move || shared.watch(patience, report))?;
        Ok(())
    }

    /// Fails every wait, so a game that waits for the server can stop.
    pub fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.announce(|_| {});
        self.shared.work.notify_all();
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("root", &self.root()).finish()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.close();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if let Err(error) = self.shared.save() {
            log::warn!("network files: {error}");
        }
    }
}

#[cfg(test)]
mod tests;
