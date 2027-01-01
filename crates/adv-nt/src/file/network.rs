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
//! applied the manifest says so, and opening it again finishes the work. A
//! file keeps the server's time, in whole seconds, through every fetch and
//! hole, so a complete file with another time was edited behind the store's
//! back and is local too.
//! A lock beside the manifest keeps a second store out until the first has saved.
//!
//! Every write to a sparse file and every hole happens under the file's gate,
//! and none happens once the file was released to the guest. A [`Hold`] keeps a
//! file's blocks from eviction between the check that they are here and the
//! read.
pub(crate) mod guest;

use std::collections::hash_map::Entry as Slot;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, RwLock};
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
/// What a fetch counts as at least: until the next save, the system may
/// allocate the hole around its blocks, see [`Shared::free_gaps`].
const SAVE_STEP: u64 = SAVE_EVERY / 16;
/// How long a download that the player watches retries before it fails.
const PATIENCE: Duration = Duration::from_secs(10);
const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(8);
/// Host files kept open between fetches.
const OPEN_FILES: usize = 64;
/// The same with deleted files, which the guest may still read.
const OPEN_DELETED: usize = 512;
/// What file systems allocate at least.
const PAGE: u64 = 4096;
const MAGIC: &[u8; 8] = b"HTNETF03";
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

/// Server paths with the version last taken from there, if known.
pub type Taken = BTreeMap<String, Option<Version>>;

/// One entry of a server listing; `path` is relative, with `/` separators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
    pub version: Version,
}

/// A missing range in a download. The owner of the server connection can
/// request several such ranges in one round trip.
pub struct DownloadRange<'a> {
    pub path: &'a str,
    pub version: &'a Version,
    pub offset: u64,
    pub length: u32,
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
    /// A file the host reads itself; never evicted.
    pinned: AtomicBool,
    /// Set under the gate once the file belongs to the guest.
    released: AtomicBool,
    /// Whether a read has asked for blocks and not collected them.
    waiting: AtomicBool,
    /// Holds fetched bytes that were not synced yet.
    dirty: AtomicBool,
    /// A hole of it could not be punched yet.
    leaks: AtomicBool,
    /// Its name is gone or about to go, so `file` must stay open.
    unlinked: AtomicBool,
    present: Vec<AtomicU64>,
    /// The store clock at a block's last use.
    used: Vec<AtomicU32>,
    /// Held shared for a presence check and while a fetch stores blocks; held
    /// alone to clear, punch or release.
    gate: RwLock<()>,
    /// Live [`Hold`]s, taken under the gate.
    holds: AtomicU32,
    /// Opened on demand, see [`Shared::open`]. An open descriptor also keeps
    /// the inode of a deleted file from naming a new one.
    file: Mutex<Option<Arc<File>>>,
    next: AtomicU64,
}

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
            dirty: AtomicBool::new(false),
            leaks: AtomicBool::new(false),
            unlinked: AtomicBool::new(false),
            present: (0..blocks.div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect(),
            used: (0..blocks).map(|_| AtomicU32::new(0)).collect(),
            gate: RwLock::new(()),
            holds: AtomicU32::new(0),
            file: Mutex::new(None),
            next: AtomicU64::new(u64::MAX),
            version,
        }
    }

    pub fn size(&self) -> u64 {
        self.version.size
    }

    /// The path on the server.
    pub fn remote(&self) -> &str {
        &self.remote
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

    /// What the block takes on the device.
    fn block_space(&self, block: u64) -> u64 {
        self.block_len(block).next_multiple_of(PAGE)
    }

    /// The time the host file shows, whatever its blocks went through.
    fn stamp(&self, file: &File) -> io::Result<()> {
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(self.time()))
    }

    fn time(&self) -> u64 {
        const YEAR_1980: u64 = 315_532_800;
        match self.version.modified {
            0 => YEAR_1980,
            modified => modified,
        }
    }

    fn cached(&self) -> u64 {
        self.sum(Self::block_len)
    }

    fn space(&self) -> u64 {
        self.sum(Self::block_space)
    }

    fn sum(&self, size: impl Fn(&Self, u64) -> u64) -> u64 {
        (0..self.blocks())
            .filter(|&block| self.has(block))
            .map(|block| size(self, block))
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

    /// Gives back what the host file takes beyond the present blocks. Nothing
    /// else may store blocks meanwhile.
    fn punch_gaps(&self, host: &File) -> io::Result<()> {
        if !self.leaks.load(Ordering::Acquire)
            && host.metadata()?.blocks() * 512 < self.space() + BLOCK
        {
            return Ok(());
        }
        let mut at = 0;
        while let Some(start) = (at..self.blocks()).find(|&block| !self.has(block)) {
            at = (start..self.blocks())
                .find(|&block| self.has(block))
                .unwrap_or(self.blocks());
            let end = (at * BLOCK).min(self.version.size);
            punch(host, start * BLOCK, end - start * BLOCK)?;
        }
        self.leaks.store(false, Ordering::Release);
        self.stamp(host)
    }

    /// Forgets blocks that a power failure took although the manifest has them.
    fn check_stored(&self, host: &File) -> io::Result<()> {
        let size = self.version.size;
        if host.metadata()?.len() != size {
            return Ok(());
        }
        let mut at = 0;
        while let Some(block) = (at..self.blocks()).find(|&block| self.has(block)) {
            let gap = hole(host, block * BLOCK)?;
            if gap >= size {
                break;
            }
            // Up to the hole the bytes are here; its own block is not.
            self.clear(gap / BLOCK);
            at = gap / BLOCK + 1;
        }
        Ok(())
    }

    /// Nothing of it is here.
    fn forget(&self) {
        for word in &self.present {
            word.store(0, Ordering::Release);
        }
    }

    fn complete(&self, span: std::ops::Range<u64>) -> bool {
        span.into_iter().all(|block| self.has(block))
    }

    fn touch(&self, span: std::ops::Range<u64>, clock: u32) {
        for block in span {
            self.used[block as usize].store(clock, Ordering::Relaxed);
        }
    }

    /// Whether someone other than the store changed this complete file.
    fn edited(&self, metadata: &std::fs::Metadata) -> bool {
        (metadata.mtime(), metadata.mtime_nsec()) != (self.time() as i64, 0)
            && self.complete(0..self.blocks())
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

/// What a worker does next.
enum Task {
    Fetch(u64, std::ops::Range<u64>),
    /// Brings the blocks back below the limit.
    Trim,
}

struct Failing {
    trouble: Trouble,
    delay: Duration,
    until: Instant,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    queued: HashSet<Job>,
    trim: bool,
    wants: Vec<Want>,
    /// Files whose last fetch failed. One of them never holds up the others.
    failing: HashMap<u64, Failing>,
    /// Bumped whenever blocks arrive, trouble changes or the store closes.
    revision: u64,
}

impl Queue {
    fn live(&self) -> impl Iterator<Item = &Want> {
        self.wants
            .iter()
            .filter(|want| want.seen.elapsed() < WANT_LIFE)
    }

    /// Tries a run again later while a read waits for it. Read-ahead that failed
    /// is forgotten, so an idle game leaves an unreachable server alone.
    fn failed(&mut self, file: u64, run: std::ops::Range<u64>, trouble: Trouble) {
        let now = Instant::now();
        let delay = match self.failing.get(&file) {
            // Another run of the same round failed first.
            Some(failing) if failing.until > now => failing.delay,
            Some(failing) => (failing.delay * 2).min(RETRY_MAX),
            None => RETRY_MIN,
        };
        self.failing.insert(
            file,
            Failing {
                trouble,
                delay,
                until: now + delay,
            },
        );
        let wanted = self.live().any(|want| {
            want.file == file && want.span.start < run.end && run.start < want.span.end
        });
        for block in run.rev() {
            let job = Job { file, block };
            if wanted {
                self.jobs.push_front(job);
            } else {
                self.queued.remove(&job);
            }
        }
    }

    /// What a waiting read waits for.
    fn trouble(&self) -> Option<Trouble> {
        self.live()
            .find_map(|want| self.failing.get(&want.file))
            .map(|failing| failing.trouble.clone())
    }
}

#[derive(Default)]
struct Files {
    by_id: BTreeMap<u64, Arc<RemoteFile>>,
    by_inode: HashMap<(u64, u64), Arc<RemoteFile>>,
}

impl Files {
    fn remove<'a>(&mut self, files: impl IntoIterator<Item = &'a Arc<RemoteFile>>) {
        let gone: HashSet<u64> = files.into_iter().map(|file| file.id).collect();
        self.by_id.retain(|id, _| !gone.contains(id));
        self.by_inode.retain(|_, file| !gone.contains(&file.id));
    }
}

struct Shared {
    root: PathBuf,
    manifest: PathBuf,
    limit: AtomicU64,
    /// The player wants the whole game here, so nothing is evicted.
    keep: AtomicBool,
    /// Space of the blocks that may be evicted.
    evictable: AtomicU64,
    unsaved: AtomicU64,
    clock: AtomicU32,
    /// Server paths that this device no longer takes from the server.
    detached: Mutex<Taken>,
    files: RwLock<Files>,
    queue: Mutex<Queue>,
    /// Signals workers that jobs arrived.
    work: Condvar,
    /// Signals waiting readers that `Queue::revision` changed.
    arrived: Condvar,
    closed: AtomicBool,
    /// The files on disk may not match a manifest yet, see [`Store::update`].
    updating: AtomicBool,
    /// Starts the workers at the first request.
    started: Once,
    /// Held shared while a worker stores fetched blocks.
    storing: RwLock<()>,
    /// Serializes manifest writes and eviction. True once the store has gone;
    /// a request still under way then finds nothing left to do.
    saving: Mutex<bool>,
    /// The manifest as it is on disk.
    written: Mutex<Vec<u8>>,
    /// Ids of files with an open descriptor, the oldest first.
    open: Mutex<VecDeque<u64>>,
    /// Locked for as long as this store owns the manifest.
    owned: File,
    source: Box<dyn Source>,
}

/// One network game's files. Dropping it saves, without waiting for requests
/// that are still under way.
pub struct Store {
    shared: Arc<Shared>,
}

/// Keeps a file's blocks from eviction while someone reads them.
pub struct Hold {
    shared: Arc<Shared>,
    file: Arc<RemoteFile>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.file.holds.fetch_sub(1, Ordering::AcqRel);
        // Eviction passed over what this read held.
        if self.shared.over_limit() {
            lock(&self.shared.queue).trim = true;
            self.shared.start();
            self.shared.work.notify_one();
        }
    }
}

/// The result of asking for bytes without blocking.
pub enum Access {
    /// The bytes are in the file and stay there while this is held.
    Ready(Hold),
    /// Missing, for as long as these bytes have been asked for.
    Pending(Duration),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The first byte from `offset` that the file system does not store.
fn hole(file: &File, offset: u64) -> io::Result<u64> {
    // SAFETY: a live descriptor.
    let at = unsafe { libc::lseek(file.as_raw_fd(), offset as libc::off_t, libc::SEEK_HOLE) };
    u64::try_from(at).map_err(|_| io::Error::last_os_error())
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

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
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
    File::open(path).is_ok_and(|file| tag(file.as_raw_fd()).is_some())
}

fn tag(fd: RawFd) -> Option<u64> {
    let mut value = [0u8; 8];
    // SAFETY: a descriptor the caller keeps open, a C string and eight writable bytes.
    let count = unsafe {
        #[cfg(target_vendor = "apple")]
        {
            libc::fgetxattr(
                fd,
                TAG.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            libc::fgetxattr(fd, TAG.as_ptr(), value.as_mut_ptr().cast(), value.len())
        }
    };
    (count == 8).then(|| u64::from_le_bytes(value))
}

/// Makes a network file an ordinary one.
fn untag(file: &File) -> io::Result<()> {
    // SAFETY: a live descriptor and a C string.
    check(unsafe {
        #[cfg(target_vendor = "apple")]
        {
            libc::fremovexattr(file.as_raw_fd(), TAG.as_ptr(), 0)
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            libc::fremovexattr(file.as_raw_fd(), TAG.as_ptr())
        }
    })
}

/// Orders file data before the manifest without draining the drive cache.
fn sync(file: &File) -> io::Result<()> {
    // SAFETY: a live descriptor.
    check(unsafe { libc::fsync(file.as_raw_fd()) })
}

/// Returns a block-aligned range's space to the file system.
fn punch(file: &File, offset: u64, length: u64) -> io::Result<()> {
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

const INSTALLER_STATE: &str = "_inst.xml";

/// Files the host reads itself, outside the guest's file calls: program images,
/// fonts, and the scripts and settings a session prepares from. See also
/// [`Store::host_files`].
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
    name.ends_with(INSTALLER_STATE)
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| KINDS.contains(&extension))
}

impl Shared {
    fn start(self: &Arc<Self>) {
        self.started.call_once(|| {
            for index in 0..WORKERS {
                let shared = self.clone();
                std::thread::Builder::new()
                    .name(format!("network-files-{index}"))
                    .spawn(move || shared.work())
                    .expect("a thread for network files");
            }
        });
    }

    fn over_limit(&self) -> bool {
        self.evictable.load(Ordering::Acquire) > self.limit.load(Ordering::Acquire)
    }

    /// Whether eviction leaves the file alone.
    fn fixed(&self, file: &RemoteFile) -> bool {
        self.keep.load(Ordering::Acquire) || file.pinned.load(Ordering::Acquire)
    }

    fn file(&self, id: u64) -> Option<Arc<RemoteFile>> {
        self.files.read().unwrap().by_id.get(&id).cloned()
    }

    fn open(&self, file: &RemoteFile) -> io::Result<Arc<File>> {
        let opened = {
            let mut slot = lock(&file.file);
            if let Some(file) = slot.as_ref() {
                return Ok(file.clone());
            }
            let path = self.root.join(&*lock(&file.path));
            let opened = Arc::new(OpenOptions::new().read(true).write(true).open(path)?);
            if tag(opened.as_raw_fd()) != Some(file.id) {
                return Err(io::Error::other("a network file was replaced"));
            }
            *slot = Some(opened.clone());
            opened
        };
        let mut open = lock(&self.open);
        open.push_back(file.id);
        if open.len() > OPEN_FILES {
            let files = self.files.read().unwrap();
            let deleted = |id: &u64| {
                let file = files.by_id.get(id);
                file.is_some_and(|file| file.unlinked.load(Ordering::Acquire))
            };
            let earlier = open.len() - 1;
            let oldest = (0..earlier)
                .find(|&at| !deleted(&open[at]))
                .or((open.len() > OPEN_DELETED).then_some(0));
            if let Some(old) = oldest
                .and_then(|at| open.remove(at))
                .and_then(|id| files.by_id.get(&id))
            {
                *lock(&old.file) = None;
            }
        }
        Ok(opened)
    }

    /// Makes the blocks that a manifest is about to name true on disk. Returns
    /// whether the file had new ones.
    fn settle(&self, file: &RemoteFile) -> io::Result<bool> {
        if !file.dirty.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let synced = match self.open_present(file) {
            Ok(opened) => opened.map_or(Ok(()), |opened| sync(&opened)),
            Err(error) => Err(error),
        };
        if synced.is_err() {
            file.dirty.store(true, Ordering::Release);
        }
        synced.map(|()| true)
    }

    /// The host file, or None when it was replaced or deleted behind the store's
    /// back; opening the store again finds that out.
    fn open_present(&self, file: &RemoteFile) -> io::Result<Option<Arc<File>>> {
        match self.open(file) {
            Err(error)
                if error.raw_os_error().is_none() || error.kind() == io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            opened => opened.map(Some),
        }
    }

    /// Frees the space around the blocks: APFS allocates holes of up to about
    /// 16 MiB when it writes a file out. The manifest on disk must not name an
    /// absent block any more: such a hole can read as stored zeros later.
    fn free_gaps(&self, file: &RemoteFile) -> io::Result<()> {
        let Some(opened) = self.open_present(file)? else {
            return Ok(());
        };
        let _gate = file.gate.write().unwrap();
        if file.released.load(Ordering::Acquire) {
            return Ok(());
        }
        file.punch_gaps(&opened)
    }

    /// Queues what is missing. Returns how long this span has been waited for.
    fn request(
        self: &Arc<Self>,
        file: &RemoteFile,
        span: std::ops::Range<u64>,
        ahead: u64,
    ) -> Duration {
        let now = Instant::now();
        let mut queue = lock(&self.queue);
        let queue = &mut *queue;
        let idle = queue.queued.is_empty();
        let mut fresh = false;
        let mut waited = Duration::ZERO;
        let mut added = false;
        if !span.is_empty() {
            file.waiting.store(true, Ordering::Relaxed);
            match queue
                .wants
                .iter_mut()
                .find(|want| want.file == file.id && want.span == span)
            {
                Some(want) => {
                    want.seen = now;
                    waited = want.since.elapsed();
                }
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
                added = true;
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
                added = true;
            }
        }
        if added {
            self.start();
            self.work.notify_all();
            if idle {
                self.arrived.notify_all();
            }
        }
        waited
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

    /// The next run of adjacent queued blocks, or a due eviction.
    fn take(&self) -> Option<Task> {
        let mut queue = lock(&self.queue);
        loop {
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            if std::mem::take(&mut queue.trim) {
                return Some(Task::Trim);
            }
            let now = Instant::now();
            let resting = |job: &Job| {
                queue
                    .failing
                    .get(&job.file)
                    .map(|failing| failing.until)
                    .filter(|&until| until > now)
            };
            let ready = queue.jobs.iter().position(|job| resting(job).is_none());
            let soonest = queue.jobs.iter().filter_map(resting).min();
            if let Some(first) = ready.and_then(|at| queue.jobs.remove(at)) {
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
                return Some(Task::Fetch(first.file, first.block..end));
            }
            queue = match soonest {
                Some(until) => {
                    self.work
                        .wait_timeout(queue, until - now)
                        .unwrap_or_else(|poison| poison.into_inner())
                        .0
                }
                None => self
                    .work
                    .wait(queue)
                    .unwrap_or_else(|poison| poison.into_inner()),
            };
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
        self.write_run(file, run, &bytes)
    }

    /// Both single requests and batches publish blocks through the same gate.
    fn write_run(
        &self,
        file: &RemoteFile,
        run: &std::ops::Range<u64>,
        bytes: &[u8],
    ) -> Result<(), Trouble> {
        let offset = run.start * BLOCK;
        let _storing = self.storing.read().unwrap();
        let _gate = file.gate.read().unwrap();
        if file.released.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.open(file)
            .and_then(|host| {
                host.write_all_at(bytes, offset)?;
                file.stamp(&host)
            })
            .map_err(|error| Trouble::Storage(error.to_string()))?;
        file.dirty.store(true, Ordering::Release);
        // New blocks count as just used, so eviction cannot take them before
        // the read that asked for them.
        let clock = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
        let mut added = 0;
        for block in run.clone() {
            file.used[block as usize].fetch_max(clock, Ordering::Relaxed);
            if file.set(block) {
                added += file.block_space(block);
            }
        }
        if !self.fixed(file) {
            self.evictable.fetch_add(added, Ordering::AcqRel);
        }
        self.unsaved
            .fetch_add(added.max(SAVE_STEP), Ordering::AcqRel);
        Ok(())
    }

    fn work(&self) {
        while let Some(task) = self.take() {
            let Task::Fetch(id, run) = task else {
                self.fit();
                continue;
            };
            let result = self.file(id).map_or(Ok(()), |file| self.fetch(&file, &run));
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            if let Err(trouble) = result {
                // A full device runs below the limit rather than stopping.
                if matches!(trouble, Trouble::Storage(_))
                    && let Err(error) = self.evict(self.evictable.load(Ordering::Acquire) / 2)
                {
                    log::warn!("network files: {error}");
                }
                self.announce(|queue| queue.failed(id, run, trouble));
                continue;
            }
            let mut recovered = false;
            self.announce(|queue| {
                for block in run {
                    queue.queued.remove(&Job { file: id, block });
                }
                queue.failing.remove(&id);
                // The server is back, so what it could not send is due now.
                for failing in queue.failing.values_mut() {
                    if matches!(failing.trouble, Trouble::Offline(_)) {
                        failing.until = Instant::now();
                        recovered = true;
                    }
                }
            });
            if recovered {
                self.work.notify_all();
            }
            if self.over_limit() {
                self.fit();
            } else if self.unsaved.load(Ordering::Acquire) >= SAVE_EVERY
                && let Err(error) = self.save()
            {
                log::warn!("network files: {error}");
            }
        }
    }

    /// Evicts to a little below the limit, so not every fetch has to.
    fn fit(&self) {
        let limit = self.limit.load(Ordering::Acquire);
        if self.over_limit()
            && let Err(error) = self.evict(limit / 8 * 7)
        {
            log::warn!("network files: {error}");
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
            waiting: queue.live().map(|want| want.since.elapsed()).max(),
            trouble: queue.trouble(),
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

    /// Frees the blocks used longest ago until the rest takes `target` at most.
    fn evict(&self, target: u64) -> io::Result<()> {
        let gone = lock(&self.saving);
        if *gone {
            return Ok(());
        }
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
        for file in files.iter().filter(|file| !self.fixed(file)) {
            let spans: Vec<_> = wanted.iter().filter(|want| want.0 == file.id).collect();
            for block in (0..file.blocks()).filter(|&block| file.has(block)) {
                present += file.block_space(block);
                if spans.iter().all(|(_, span)| !span.contains(&block)) {
                    let used = file.used[block as usize].load(Ordering::Relaxed);
                    blocks.push((used, file, block));
                }
            }
        }
        blocks.sort_unstable_by_key(|(used, file, block)| (*used, file.id, *block));
        let mut victims = Vec::new();
        let mut spared = HashMap::new();
        let mut freed = Ok(());
        for (_, file, block) in blocks {
            if present <= target {
                break;
            }
            let _gate = file.gate.write().unwrap();
            let spare = match spared.entry(file.id) {
                Slot::Occupied(known) => *known.get(),
                Slot::Vacant(new) => *new.insert(match self.open_present(file) {
                    // The next opening or refresh makes an edited file local.
                    Ok(Some(host)) if host.metadata().is_ok_and(|found| file.edited(&found)) => {
                        present -= file.space();
                        true
                    }
                    Ok(_) => false,
                    Err(error) => {
                        freed = Err(error);
                        true
                    }
                }),
            };
            if spare {
                continue;
            }
            // Whoever holds the file saw the block present and reads it now.
            if file.holds.load(Ordering::Acquire) == 0 && file.clear(block) {
                present -= file.block_space(block);
                victims.push((file, block));
            }
        }
        // Fetches since the count above make this low until the next eviction.
        self.evictable.store(present, Ordering::Release);
        if victims.is_empty() {
            return freed;
        }
        if let Err(error) = self.write_manifest() {
            // Nothing was punched yet, so the blocks are still here and count.
            for (file, block) in victims {
                file.set(block);
            }
            self.recount();
            return Err(error);
        }
        for (file, block) in victims {
            if let Err(error) = self.discard(file, block) {
                // The next save tries the file's gaps again.
                file.leaks.store(true, Ordering::Release);
                file.dirty.store(true, Ordering::Release);
                freed = Err(error);
            }
        }
        freed
    }

    /// Returns the space of a cleared block that the manifest no longer names.
    fn discard(&self, file: &RemoteFile, block: u64) -> io::Result<()> {
        let _gate = file.gate.write().unwrap();
        // A read may have fetched the block again since.
        if file.has(block) {
            return Ok(());
        }
        let Some(host) = self.open_present(file)? else {
            return Ok(());
        };
        punch(&host, block * BLOCK, file.block_len(block))?;
        file.stamp(&host)
    }

    /// Requires `saving`.
    fn recount(&self) {
        let present = self
            .files
            .read()
            .unwrap()
            .by_id
            .values()
            .filter(|file| !self.fixed(file))
            .map(|file| file.space())
            .sum();
        self.evictable.store(present, Ordering::Release);
    }

    /// Creates the sparse file of a manifest entry in one step, in place of an
    /// older version. Returns false when the path holds something else: a file
    /// of the player's, or another entry whose name this file system does not
    /// tell apart.
    fn materialize(&self, file: &RemoteFile, others: &HashSet<u64>) -> io::Result<bool> {
        let host = self.root.join(&*lock(&file.path));
        if let Some(found) = look(&host)? {
            match tag(found.as_raw_fd()) {
                Some(id) if id == file.id || !others.contains(&id) => {}
                Some(_) => {
                    log::warn!("network files: two names for one file: {}", file.remote);
                    return Ok(false);
                }
                None => {
                    lock(&self.detached).insert(file.remote.clone(), None);
                    return Ok(false);
                }
            }
        }
        std::fs::create_dir_all(host.parent().expect("a path below the root"))?;
        // Beside the manifest, where no name of the game's can be in use.
        let partial = self.manifest.with_extension("new");
        let created = File::create(&partial)?;
        created.set_len(file.version.size)?;
        file.stamp(&created)?;
        set_tag(&created, file.id)?;
        std::fs::rename(&partial, &host)?;
        Ok(true)
    }

    /// The host file `found` of an entry, unless the player deleted, replaced, cut or
    /// edited it. Then it is the player's from now on.
    fn claim(&self, file: &RemoteFile, found: Option<File>) -> io::Result<Option<File>> {
        if let Some(found) = found {
            let metadata = found.metadata()?;
            let tagged = tag(found.as_raw_fd());
            if tagged == Some(file.id)
                && metadata.len() == file.version.size
                && !file.edited(&metadata)
            {
                return Ok(Some(found));
            }
            if tagged == Some(file.id) {
                untag(&found)?;
            }
        }
        lock(&self.detached).insert(file.remote.clone(), Some(file.version.clone()));
        Ok(None)
    }

    /// Finds the files that moved without the store: outside a session, or when
    /// the process ended between a rename and its record. Then deletes files that
    /// no entry backs, whose missing bytes would read as zeros.
    fn follow<'a>(
        &self,
        files: impl Iterator<Item = &'a RemoteFile>,
        here: impl Fn(&RemoteFile, &Path) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut moved = HashMap::new();
        let mut known = HashSet::new();
        for file in files {
            known.insert(file.id);
            let host = self.root.join(&*lock(&file.path));
            if !here(file, &host)? {
                moved.insert(file.id, file);
            }
        }
        if moved.is_empty() && !known.is_empty() {
            return Ok(());
        }
        let mut folders = vec![PathBuf::new()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(self.root.join(&folder))? {
                let entry = entry?;
                let path = folder.join(entry.file_name());
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    folders.push(path);
                } else if kind.is_file()
                    && let Some(id) = tag(File::open(entry.path())?.as_raw_fd())
                {
                    if let Some(file) = moved.remove(&id) {
                        *lock(&file.path) = path;
                    } else if !known.contains(&id) {
                        std::fs::remove_file(entry.path())?;
                    }
                }
            }
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let gone = lock(&self.saving);
        if *gone {
            return Ok(());
        }
        self.write_manifest()
    }

    /// Requires `saving`.
    fn write_manifest(&self) -> io::Result<()> {
        self.unsaved.store(0, Ordering::Release);
        let files: Vec<_> = self.files.read().unwrap().by_id.values().cloned().collect();
        let mut settled = Vec::new();
        let written = self
            .encode_manifest(&files, &mut settled)
            .and_then(|bytes| self.replace_manifest(bytes));
        for file in settled {
            let freed = if written.is_ok() {
                self.free_gaps(file)
            } else {
                Err(io::Error::other("the manifest was not written"))
            };
            if let Err(error) = freed {
                // The next save tries again.
                file.dirty.store(true, Ordering::Release);
                log::warn!("network files: {error}");
            }
        }
        written
    }

    /// The manifest of `files`, whose new blocks are on disk after this. Adds the
    /// files that had some to `settled`.
    fn encode_manifest<'a>(
        &self,
        files: &'a [Arc<RemoteFile>],
        settled: &mut Vec<&'a RemoteFile>,
    ) -> io::Result<Vec<u8>> {
        let mut bytes = MAGIC.to_vec();
        let text = |bytes: &mut Vec<u8>, text: &str| {
            bytes.extend((text.len() as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
        };
        let version = |bytes: &mut Vec<u8>, version: &Version| {
            bytes.extend(version.size.to_le_bytes());
            bytes.extend(version.modified.to_le_bytes());
            text(bytes, &version.tag);
        };
        let updating = u8::from(self.updating.load(Ordering::Acquire));
        bytes.push(updating | u8::from(self.keep.load(Ordering::Acquire)) << 1);
        let detached = lock(&self.detached).clone();
        bytes.extend((detached.len() as u32).to_le_bytes());
        for (path, taken) in &detached {
            text(&mut bytes, path);
            bytes.push(u8::from(taken.is_some()));
            if let Some(taken) = taken {
                version(&mut bytes, taken);
            }
        }
        bytes.extend((files.len() as u32).to_le_bytes());
        for file in files {
            // The bits are read before the sync that makes them true on disk.
            let present: Vec<u64> = file
                .present
                .iter()
                .map(|word| word.load(Ordering::Acquire))
                .collect();
            if self.settle(file)? {
                settled.push(file);
            }
            bytes.extend(file.id.to_le_bytes());
            bytes.push(u8::from(file.pinned.load(Ordering::Acquire)));
            text(&mut bytes, &file.remote);
            let path = lock(&file.path).clone();
            text(&mut bytes, path.to_str().ok_or(io::ErrorKind::InvalidData)?);
            version(&mut bytes, &file.version);
            for word in present {
                bytes.extend(word.to_le_bytes());
            }
        }
        Ok(bytes)
    }

    fn replace_manifest(&self, bytes: Vec<u8>) -> io::Result<()> {
        let mut written = lock(&self.written);
        if *written == bytes {
            return Ok(());
        }
        let partial = self.manifest.with_extension("tmp");
        let mut output = File::create(&partial)?;
        output.write_all(&bytes)?;
        sync(&output)?;
        std::fs::rename(partial, &self.manifest)?;
        sync(&File::open(
            self.manifest.parent().expect("a manifest file"),
        )?)?;
        *written = bytes;
        Ok(())
    }
}

impl Shared {
    fn load(&self, recorded: Vec<RemoteFile>, updating: bool) -> io::Result<()> {
        let _saving = lock(&self.saving);
        let mut files = Files::default();
        let ids: HashSet<u64> = recorded.iter().map(|file| file.id).collect();
        // Until an update has ended, its new files have no names yet.
        if !updating && !recorded.is_empty() {
            self.follow(recorded.iter(), |file, host| {
                Ok(look(host)?.is_some_and(|found| tag(found.as_raw_fd()) == Some(file.id)))
            })?;
        }
        for file in recorded {
            let path = self.root.join(&*lock(&file.path));
            if updating {
                // An interrupted update left no file yet, or an older version.
                let made = look(&path)?.is_some_and(|found| {
                    tag(found.as_raw_fd()) == Some(file.id)
                        && found.metadata().is_ok_and(|m| m.len() == file.version.size)
                });
                if !made {
                    file.forget();
                    if !self.materialize(&file, &ids)? {
                        continue;
                    }
                }
            }
            let found = look(&path)?;
            if let Some(found) = &found {
                file.check_stored(found)?;
            }
            let Some(opened) = self.claim(&file, found)? else {
                continue;
            };
            let metadata = opened.metadata()?;
            // A stopped run may have left space or a time of its own.
            let writable = || OpenOptions::new().write(true).open(&path);
            if metadata.blocks() * 512 >= file.space() + BLOCK {
                file.punch_gaps(&writable()?)?;
            } else if (metadata.mtime(), metadata.mtime_nsec()) != (file.time() as i64, 0) {
                file.stamp(&writable()?)?;
            }
            let file = Arc::new(file);
            files.by_inode.insert(inode(&metadata), file.clone());
            files.by_id.insert(file.id, file);
        }
        *self.files.write().unwrap() = files;
        self.recount();
        if updating {
            self.write_manifest()?;
        }
        Ok(())
    }
}

/// The file at `path`, or None when there is none. Any other failure must not
/// pass for a file the player deleted.
fn look(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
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
    fn version(&mut self) -> io::Result<Version> {
        Ok(Version {
            size: self.long()?,
            modified: self.long()?,
            tag: self.text()?,
        })
    }
}

#[derive(Default)]
struct Manifest {
    updating: bool,
    keep: bool,
    detached: Taken,
    files: Vec<RemoteFile>,
}

/// What the blocks of a closed store take that may be evicted. Costs no look at
/// the game's files, unless the manifest cannot tell.
pub fn evictable(root: &Path, manifest: &Path) -> io::Result<u64> {
    let recorded = std::fs::read(manifest).and_then(|bytes| parse_manifest(&bytes));
    if let Ok(recorded) = recorded {
        let files = recorded.files.iter();
        let loose = files.filter(|file| !recorded.keep && !file.pinned.load(Ordering::Relaxed));
        return Ok(loose.map(RemoteFile::space).sum());
    }
    let mut space = 0;
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() && is_remote(&entry.path()) {
                space += entry.metadata()?.blocks() * 512;
            }
        }
    }
    Ok(space)
}

fn parse_manifest(bytes: &[u8]) -> io::Result<Manifest> {
    let mut reader = Reader(bytes);
    if &reader.bytes::<8>()? != MAGIC {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let [flags] = reader.bytes()?;
    let mut detached = Taken::new();
    for _ in 0..reader.int()? {
        let path = reader.text()?;
        let [known] = reader.bytes()?;
        let taken = (known != 0).then(|| reader.version()).transpose()?;
        detached.insert(path, taken);
    }
    let count = reader.int()?;
    let mut files = Vec::new();
    for _ in 0..count {
        let id = reader.long()?;
        let pinned = reader.bytes::<1>()?[0] != 0;
        let remote = reader.text()?;
        let path = relative(&reader.text()?)?;
        let version = reader.version()?;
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
        updating: flags & 1 != 0,
        keep: flags & 2 != 0,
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
        std::fs::create_dir_all(&root)?;
        // Renames arrive with the names the system resolved.
        let root = root.canonicalize()?;
        let owned = File::create(manifest.with_extension("lock"))?;
        // SAFETY: a live descriptor. A store that is just closing saves first.
        check(unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX) })?;
        let written = match std::fs::read(&manifest) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            written => written?,
        };
        let recorded = if written.is_empty() {
            Manifest::default()
        } else {
            // The next listing builds it again; untagged files stay local.
            parse_manifest(&written).unwrap_or_else(|error| {
                log::warn!("network files: damaged manifest: {error}");
                Manifest::default()
            })
        };
        let shared = Arc::new(Shared {
            root,
            manifest,
            limit: AtomicU64::new(limit),
            keep: AtomicBool::new(recorded.keep),
            evictable: AtomicU64::new(0),
            unsaved: AtomicU64::new(0),
            clock: AtomicU32::new(0),
            detached: Mutex::new(recorded.detached),
            files: RwLock::default(),
            queue: Mutex::default(),
            work: Condvar::new(),
            arrived: Condvar::new(),
            closed: AtomicBool::new(false),
            updating: AtomicBool::new(false),
            started: Once::new(),
            storing: RwLock::new(()),
            saving: Mutex::new(false),
            written: Mutex::new(written),
            open: Mutex::default(),
            owned,
            source,
        });
        shared.load(recorded.files, recorded.updating)?;
        Ok(Self { shared })
    }

    pub fn root(&self) -> &Path {
        &self.shared.root
    }

    /// Makes the folder match a complete server listing. Files that the guest or
    /// the player changed, moved or deleted here stay as they are.
    pub fn update(&self, listing: &[Entry]) -> io::Result<()> {
        self.update_except(listing, |_| false)
    }

    /// The same without the listed files that `held` names: those stay the
    /// version that is here, or away.
    pub fn update_except(
        &self,
        listing: &[Entry],
        held: impl Fn(&Entry) -> bool,
    ) -> io::Result<()> {
        let shared = &self.shared;
        let _saving = lock(&shared.saving);
        let paths = listing
            .iter()
            .map(|entry| relative(&entry.path))
            .collect::<io::Result<Vec<_>>>()?;
        if listing.iter().all(|entry| entry.directory) && !self.is_empty() {
            return Err(invalid("the server lists no files"));
        }
        let (mut known, ready, mut next) = {
            let files = shared.files.read().unwrap();
            let known: HashMap<String, Arc<RemoteFile>> = files
                .by_id
                .values()
                .map(|file| (file.remote.clone(), file.clone()))
                .collect();
            let ready: HashSet<u64> = files.by_inode.values().map(|file| file.id).collect();
            let next = files.by_id.keys().next_back().map_or(1, |id| id + 1);
            (known, ready, next)
        };
        {
            let files = shared.files.read().unwrap();
            let named = files.by_inode.values().map(|file| &**file);
            shared.follow(named, |file, host| match std::fs::metadata(host) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                found => Ok(files
                    .by_inode
                    .get(&inode(&found?))
                    .is_some_and(|found| found.id == file.id)),
            })?;
        }
        let mut created = Vec::new();
        let mut outdated = Vec::new();
        let mut retired = Vec::new();
        // The listing took time, in which files may have become the player's.
        let mut claimed = |file: &Arc<RemoteFile>| -> io::Result<bool> {
            let claimed = !ready.contains(&file.id) || {
                let found = look(&shared.root.join(&*lock(&file.path)))?;
                shared.claim(file, found)?.is_some()
            };
            if !claimed {
                retired.push(file.clone());
            }
            Ok(claimed)
        };
        for (entry, path) in listing.iter().zip(paths) {
            if entry.directory {
                std::fs::create_dir_all(shared.root.join(path))?;
                continue;
            }
            let (path, pinned) = match known.remove(&entry.path) {
                Some(old) if old.version == entry.version => {
                    // An update that failed did not get to it.
                    if !ready.contains(&old.id) {
                        created.push(old);
                    } else if old.complete(0..old.blocks()) {
                        claimed(&old)?;
                    }
                    continue;
                }
                Some(_) | None if held(entry) => continue,
                Some(old) => {
                    if !claimed(&old)? {
                        continue;
                    }
                    let path = lock(&old.path).clone();
                    let pinned = old.pinned.load(Ordering::Acquire);
                    outdated.push(old);
                    (path, pinned)
                }
                None if lock(&shared.detached).contains_key(&entry.path) => continue,
                // An untagged file is the player's own.
                None if look(&shared.root.join(&path))?
                    .is_some_and(|found| tag(found.as_raw_fd()).is_none()) =>
                {
                    lock(&shared.detached).insert(entry.path.clone(), None);
                    continue;
                }
                None => (path, host_reads(Path::new(&entry.path))),
            };
            let file = RemoteFile::new(next, entry.path.clone(), path, entry.version.clone());
            file.pinned.store(pinned, Ordering::Relaxed);
            created.push(Arc::new(file));
            next += 1;
        }
        let mut gone = Vec::new();
        for old in known.into_values() {
            if claimed(&old)? {
                gone.push(old);
            }
        }
        retired.append(&mut outdated);
        // From here to the end the folder may not match the manifest.
        shared.updating.store(true, Ordering::Release);
        if !gone.is_empty() {
            shared.write_manifest()?;
        }
        // Files the server lost were never changed here.
        for old in &gone {
            match std::fs::remove_file(shared.root.join(&*lock(&old.path))) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        for old in retired.iter().chain(&gone) {
            let _gate = old.gate.write().unwrap();
            old.released.store(true, Ordering::Release);
        }
        {
            let mut files = shared.files.write().unwrap();
            files.remove(retired.iter().chain(&gone));
            for file in &created {
                files.by_id.insert(file.id, file.clone());
            }
        }
        if !created.is_empty() {
            shared.write_manifest()?;
        }
        let ids: HashSet<u64> = shared.files.read().unwrap().by_id.keys().copied().collect();
        for file in created {
            if !shared.materialize(&file, &ids)? {
                shared.files.write().unwrap().by_id.remove(&file.id);
                continue;
            }
            let metadata = std::fs::metadata(shared.root.join(&*lock(&file.path)))?;
            shared
                .files
                .write()
                .unwrap()
                .by_inode
                .insert(inode(&metadata), file);
        }
        shared.recount();
        shared.updating.store(false, Ordering::Release);
        shared.write_manifest()
    }

    /// The network file behind a descriptor, if the server still backs it.
    pub fn of_fd(&self, fd: RawFd) -> Option<Arc<RemoteFile>> {
        // SAFETY: a zeroed stat is a valid buffer for fstat to fill.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a descriptor the caller keeps open and a valid buffer.
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return None;
        }
        let inode = (stat.st_dev as u64, stat.st_ino as u64);
        let file = self
            .shared
            .files
            .read()
            .unwrap()
            .by_inode
            .get(&inode)
            .cloned()?;
        // The inode may name another file by now.
        (tag(fd) == Some(file.id)).then_some(file)
    }

    /// The version of each server file that this device took, by server path. A
    /// file changed, replaced or deleted here keeps the last one.
    pub fn taken(&self) -> Taken {
        let mut taken = lock(&self.shared.detached).clone();
        let files = self.shared.files.read().unwrap();
        let versions = files.by_id.values();
        taken.extend(versions.map(|file| (file.remote.clone(), Some(file.version.clone()))));
        taken
    }

    /// Records files that this device put on the server, so that they are its own
    /// like those it changed.
    pub fn sent(&self, files: impl IntoIterator<Item = (String, Version)>) -> io::Result<()> {
        let sent = files
            .into_iter()
            .map(|(path, version)| (path, Some(version)));
        lock(&self.shared.detached).extend(sent);
        self.shared.save()
    }

    pub fn of_path(&self, path: &Path) -> Option<Arc<RemoteFile>> {
        self.of_fd(File::open(path).ok()?.as_raw_fd())
    }

    /// Whether the bytes can be read from the file now. Pending bytes are on
    /// their way; ask again.
    pub fn access(&self, file: &Arc<RemoteFile>, offset: u64, length: u64) -> Access {
        let span = file.span(offset, length);
        let gate = file.gate.read().unwrap();
        let hold = || {
            file.holds.fetch_add(1, Ordering::AcqRel);
            Access::Ready(Hold {
                shared: self.shared.clone(),
                file: file.clone(),
            })
        };
        let sequential = file.next.swap(span.end, Ordering::Relaxed);
        let ahead = if sequential == span.start || sequential == span.start + 1 {
            RUN
        } else {
            0
        };
        // The host file is the truth of a released one.
        if file.released.load(Ordering::Acquire) {
            return hold();
        }
        if file.complete(span.clone()) {
            let clock = self.shared.clock.fetch_add(1, Ordering::Relaxed) + 1;
            file.touch(span.clone(), clock);
            // Keep a sequential stream ahead of the guest.
            if ahead != 0 && span.end < file.blocks() && !file.has(span.end) {
                self.shared.request(file, span.end..span.end, ahead);
            }
            self.shared.answered(file, &span);
            return hold();
        }
        drop(gate);
        // Asking again for the same bytes must still look sequential.
        file.next.store(sequential, Ordering::Relaxed);
        Access::Pending(self.shared.request(file, span, ahead))
    }

    /// Like [`Store::access`], blocking the thread. Fails once the store closes.
    pub fn wait(&self, file: &Arc<RemoteFile>, offset: u64, length: u64) -> io::Result<Hold> {
        loop {
            if let Some(hold) = self.wait_once(file, offset, length)? {
                return Ok(hold);
            }
        }
    }

    /// Like [`Store::wait`] for the launcher's own work: stops when `running`
    /// says so, and fails when the server does not answer for a while.
    fn wait_patiently(
        &self,
        file: &Arc<RemoteFile>,
        offset: u64,
        length: u64,
        mut running: impl FnMut() -> bool,
    ) -> io::Result<Hold> {
        let started = Instant::now();
        loop {
            if let Some(hold) = self.wait_once(file, offset, length)? {
                return Ok(hold);
            }
            if !running() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if started.elapsed() > PATIENCE
                && let Some(failing) = lock(&self.shared.queue).failing.get(&file.id)
            {
                return Err(io::Error::other(failing.trouble.clone()));
            }
        }
    }

    /// The whole of a small file at `path`, for host code outside a session.
    pub fn contents(&self, path: &Path) -> io::Result<Vec<u8>> {
        let Some(file) = self.of_path(path) else {
            return if is_remote(path) {
                Err(invalid("a file whose server is not known"))
            } else {
                std::fs::read(path)
            };
        };
        let _hold = self.wait_patiently(&file, 0, file.size(), || true)?;
        std::fs::read(path)
    }

    /// Waits for one change of the store at most.
    fn wait_once(
        &self,
        file: &Arc<RemoteFile>,
        offset: u64,
        length: u64,
    ) -> io::Result<Option<Hold>> {
        let revision = lock(&self.shared.queue).revision;
        if let Access::Ready(hold) = self.access(file, offset, length) {
            return Ok(Some(hold));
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
    pub fn read(&self, file: &Arc<RemoteFile>, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        let _hold = self.wait(file, offset, bytes.len() as u64)?;
        self.shared.open(file)?.read_at(bytes, offset)
    }

    /// Turns a file into an ordinary local one, so the guest may change it.
    /// Fails unless the caller holds the whole of it.
    pub fn release(&self, file: &Arc<RemoteFile>) -> io::Result<()> {
        self.give_up(std::slice::from_ref(file), |_, file, host| {
            if !file.complete(0..file.blocks()) {
                return Err(invalid("bytes of the file are missing"));
            }
            sync(host)
        })
    }

    /// Downloads `files` and makes them ordinary local ones. `each` gets the
    /// contents of those that the guest did not change meanwhile.
    pub fn adopt(
        &self,
        files: &[Arc<RemoteFile>],
        mut each: impl FnMut(usize, Vec<u8>),
    ) -> io::Result<()> {
        let mut holds = Vec::new();
        for file in files {
            holds.push(self.wait_patiently(file, 0, file.size(), || true)?);
        }
        self.give_up(files, |at, file, host| {
            sync(host)?;
            let mut bytes = vec![0; file.size() as usize];
            host.read_exact_at(&mut bytes, 0)?;
            each(at, bytes);
            Ok(())
        })
    }

    /// Deletes files that nobody changed here and whose server has other ones.
    pub fn drop_files(&self, files: &[Arc<RemoteFile>]) -> io::Result<()> {
        self.give_up(files, |_, file, _| {
            std::fs::remove_file(self.shared.root.join(&*lock(&file.path)))
        })
    }

    /// The same for a file that the guest has just cut to nothing.
    pub fn cut(&self, file: &Arc<RemoteFile>) -> io::Result<()> {
        // A fetch may have written since.
        self.give_up(std::slice::from_ref(file), |_, _, host| host.set_len(0))
    }

    fn give_up(
        &self,
        files: &[Arc<RemoteFile>],
        mut settle: impl FnMut(usize, &RemoteFile, &File) -> io::Result<()>,
    ) -> io::Result<()> {
        let shared = &self.shared;
        let _saving = lock(&shared.saving);
        let mut given = Vec::new();
        let mut result = Ok(());
        for (at, file) in files.iter().enumerate() {
            if shared.file(file.id).is_none() {
                continue;
            }
            result = (|| {
                // Stays open for views that still read through the store.
                let opened = shared.open(file)?;
                let _gate = file.gate.write().unwrap();
                settle(at, file, &opened)?;
                untag(&opened)?;
                file.released.store(true, Ordering::Release);
                Ok(())
            })();
            if result.is_err() {
                break;
            }
            given.push(file);
        }
        if given.is_empty() {
            return result;
        }
        lock(&shared.detached).extend(
            given
                .iter()
                .map(|file| (file.remote.clone(), Some(file.version.clone()))),
        );
        shared.files.write().unwrap().remove(given);
        shared.recount();
        shared.write_manifest()?;
        result
    }

    /// Follows a rename of a file or of a folder above network files.
    pub fn renamed(&self, from: &Path, to: &Path) -> io::Result<()> {
        let shared = &self.shared;
        let (Ok(from), Ok(to)) = (
            from.strip_prefix(&shared.root),
            to.strip_prefix(&shared.root),
        ) else {
            log::warn!("network files: a rename left the game folder");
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
            Some(file) => {
                file.unlinked.store(true, Ordering::Release);
                self.shared.open(&file).map(drop)
            }
            None => Ok(()),
        }
    }

    /// Downloads what matches `select` and keeps it, reporting the bytes present
    /// so far.
    pub fn complete(
        &self,
        select: impl Fn(&Path) -> bool,
        progress: impl FnMut(u64) -> bool,
    ) -> io::Result<()> {
        let files = self.select(select);
        let kept = |file: &Arc<RemoteFile>| {
            file.pinned.swap(true, Ordering::AcqRel) && file.complete(0..file.blocks())
        };
        // `all` would leave files after the first one unpinned.
        if files.iter().filter(|file| !kept(file)).count() == 0 {
            return Ok(());
        }
        self.fetch_all(files, progress)
    }

    /// Downloads the whole game. From the start of this until [`Store::free`],
    /// nothing is evicted, so an interrupted download goes on where it stopped.
    pub fn download(&self, progress: impl FnMut(u64) -> bool) -> io::Result<()> {
        self.shared.keep.store(true, Ordering::Release);
        self.fetch_all(self.select(|_| true), progress)
    }

    /// As in [`Store::download`], but for a server that can concatenate
    /// versioned ranges in request order. Only absent blocks are requested.
    /// The caller owns the store for the duration, before a guest starts.
    pub fn download_batches(
        &self,
        max_ranges: usize,
        mut read: impl FnMut(&[DownloadRange<'_>]) -> io::Result<Vec<u8>>,
        mut progress: impl FnMut(u64) -> bool,
    ) -> io::Result<()> {
        if max_ranges == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.shared.keep.store(true, Ordering::Release);
        let files = self.select(|_| true);
        self.begin_transfer()?;
        let mut done = files.iter().map(|file| file.cached()).sum::<u64>();
        let (mut index, mut block) = (0, 0);
        let mut unsaved = 0;
        while index < files.len() {
            if self.shared.closed.load(Ordering::Acquire) || !progress(done) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut ranges = Vec::new();
            let mut runs = Vec::new();
            let mut size = 0;
            while index < files.len() && ranges.len() < max_ranges {
                let file = &files[index];
                if block == file.blocks() {
                    index += 1;
                    block = 0;
                    continue;
                }
                if file.has(block) {
                    block += 1;
                    continue;
                }
                let first = block;
                let start = size;
                while block < file.blocks()
                    && !file.has(block)
                    && size + file.block_len(block) <= RUN * BLOCK
                {
                    size += file.block_len(block);
                    block += 1;
                }
                if first == block {
                    break;
                }
                ranges.push(DownloadRange {
                    path: &file.remote,
                    version: &file.version,
                    offset: first * BLOCK,
                    length: (size - start) as u32,
                });
                runs.push((file, first..block, start as usize..size as usize));
            }
            if ranges.is_empty() {
                break;
            }
            let bytes = read(&ranges)?;
            if bytes.len() != size as usize {
                return Err(invalid("incomplete download batch"));
            }
            for (file, run, part) in runs {
                self.shared
                    .write_run(file, &run, &bytes[part])
                    .map_err(io::Error::other)?;
            }
            done += size;
            // Checkpoint by batch. Charging a manifest rewrite every sixteen
            // individual voice files would make a directory quadratic.
            unsaved += size.max(SAVE_STEP);
            if unsaved >= SAVE_EVERY {
                self.shared.save()?;
                unsaved = 0;
            }
        }
        self.shared.save()?;
        progress(done);
        Ok(())
    }

    /// Whether the player wants the whole game here.
    pub fn kept(&self) -> bool {
        self.shared.keep.load(Ordering::Acquire)
    }

    fn select(&self, select: impl Fn(&Path) -> bool) -> Vec<Arc<RemoteFile>> {
        let files = self.shared.files.read().unwrap();
        files
            .by_id
            .values()
            .filter(|file| select(&lock(&file.path)))
            .cloned()
            .collect()
    }

    fn begin_transfer(&self) -> io::Result<()> {
        let _saving = lock(&self.shared.saving);
        self.shared.recount();
        self.shared.write_manifest()
    }

    fn fetch_all(
        &self,
        files: Vec<Arc<RemoteFile>>,
        mut progress: impl FnMut(u64) -> bool,
    ) -> io::Result<()> {
        self.begin_transfer()?;
        let mut done = 0;
        for file in files {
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

    /// Names the files that the host reads itself, outside the guest's file
    /// calls. A session copies the `save` folder beside an installer's state
    /// template (HOST-SAVE-5).
    pub fn host_files(&self) -> impl Fn(&Path) -> bool + use<> {
        let lower = |path: &Path| path.to_string_lossy().to_lowercase();
        let files = self.shared.files.read().unwrap();
        let paths = files.by_id.values().map(|file| lower(&lock(&file.path)));
        let saves: Vec<_> = paths
            .filter(|path| path.ends_with(INSTALLER_STATE))
            .map(|path| Path::new(&path).with_file_name("save"))
            .collect();
        move |path| {
            host_reads(path) || {
                let path = lower(path);
                saves.iter().any(|save| Path::new(&path).starts_with(save))
            }
        }
    }

    /// Whether every file that `select` names is here completely.
    pub fn has(&self, select: impl Fn(&Path) -> bool) -> bool {
        let files = self.shared.files.read().unwrap();
        files
            .by_id
            .values()
            .all(|file| !select(&lock(&file.path)) || file.complete(0..file.blocks()))
    }

    /// Whether no listing was applied yet.
    pub fn is_empty(&self) -> bool {
        self.shared.files.read().unwrap().by_id.is_empty()
    }

    /// Space that counts toward the limit.
    pub fn evictable(&self) -> u64 {
        self.shared.evictable.load(Ordering::Acquire)
    }

    /// Downloads the files the host reads itself. A session starts after this.
    pub fn prepare(&self, progress: impl FnMut(u64) -> bool) -> io::Result<()> {
        self.complete(self.host_files(), progress)
    }

    /// Frees every block the server can give again, except [`Store::prepare`]'s.
    pub fn free(&self) -> io::Result<()> {
        self.shared.keep.store(false, Ordering::Release);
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
        let shared = &self.shared;
        // Ends what workers write; those still waiting for the server see
        // `closed` when their bytes arrive.
        drop(shared.storing.write().unwrap());
        // The worker that a large read woke for this may not have run yet.
        shared.fit();
        let mut gone = lock(&shared.saving);
        if let Err(error) = shared.write_manifest() {
            log::warn!("network files: {error}");
        }
        *gone = true;
        // SAFETY: a live descriptor. A late worker keeps it open.
        unsafe { libc::flock(shared.owned.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests;
