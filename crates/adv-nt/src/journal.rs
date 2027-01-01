//! Passive write observation for automatic save-path discovery (NT-FILE-6).
//!
//! Only sessions that attach a [`SharedJournal`] to `machine.ext` record
//! mutations; `wineboot` and unmonitored sessions pay a single extension check.
//! Hooks run strictly after successful NT operations (except pre-extension
//! section baselines) and never alter guest I/O semantics or error codes
//! (HOST-SAVE-2).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::file::information::unix_name;
use crate::host::Caller;
use crate::protocol::EnumKeyRequest;
use crate::server;
use crate::status;

/// Maximum chronological file events retained before additional mutations
/// collapse to their parent directories.
const MAX_EVENTS: usize = 16_384;
/// Maximum `DirCreated` events retained independently of [`MAX_EVENTS`] so late
/// directory creation is never dropped after heavy earlier I/O.
const MAX_DIR_CREATED_EVENTS: usize = 256;
/// Maximum overflow parent directories recorded beyond [`MAX_EVENTS`].
const MAX_OVERFLOW_DIRS: usize = 256;
/// Maximum writable file-section candidates retained in one session.
const MAX_MAPPED_CANDIDATES: usize = 1024;
/// Maximum distinct registry keys recorded in one session.
const MAX_REGISTRY_KEYS: usize = 4096;
/// Small-file threshold (1 MiB) for computing a baseline content digest on
/// writable section creation to catch same-second in-place writes.
const DIGEST_LIMIT_BYTES: u64 = 1024 * 1024;
/// Chunk size for `pread_digest` and `fast_digest_path` (128 KiB -> at most 8 syscalls for 1 MiB).
const DIGEST_CHUNK_BYTES: usize = 128 * 1024;

thread_local! {
    static DIGEST_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_digest_buf<T>(f: impl FnOnce(&mut [u8]) -> T) -> T {
    DIGEST_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < DIGEST_CHUNK_BYTES {
            buf.resize(DIGEST_CHUNK_BYTES, 0);
        }
        f(&mut buf[..DIGEST_CHUNK_BYTES])
    })
}

const KEY_NAME_INFORMATION: i32 = 3;
const REG_OPTION_VOLATILE: u32 = 1;
const FILE_DIRECTORY_FILE: u32 = 0x0001;
const FILE_DELETE_ON_CLOSE: u32 = 0x1000;
/// Write/delete/modify access bits checked when caching opened file paths.
const WRITE_OR_DELETE_ACCESS: u32 = 0x5001_0156;

/// One chronological file-system mutation observed on a host path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalEvent {
    /// `NtCreateFile(FILE_DIRECTORY_FILE)` created a new directory (`FILE_CREATED`).
    DirCreated { path: PathBuf },
    /// `NtCreateFile` created (`created == true`), superseded, or overwrote the file.
    CreatedOrOverwritten { path: PathBuf, created: bool },
    /// `NtWriteFile`, `NtWriteFileGather`, or `FILE_END_OF_FILE_INFORMATION`.
    Written { path: PathBuf },
    /// `FILE_RENAME_INFORMATION` moved `from` to `to`.
    Renamed { from: Option<PathBuf>, to: PathBuf },
    /// `NtDeleteFile`, `FILE_DELETE_ON_CLOSE`, or `FILE_DISPOSITION_INFORMATION(delete=true)`.
    Deleted { path: PathBuf },
}

/// A file-backed writable section candidate verified at settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedCandidate {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub baseline_size: u64,
    pub baseline_mtime: (i64, i64),
    pub baseline_digest: Option<u64>,
    pub mapped_rw: bool,
}

/// Session-wide raw mutation log shared by the main process and its children.
#[derive(Clone, Debug, Default)]
pub struct WriteJournal {
    pub events: Vec<JournalEvent>,
    pub mapped_candidates: Vec<MappedCandidate>,
    pub registry_keys: HashSet<String>,
    /// Lowercased NT paths of volatile registry keys observed in this session
    /// so reopening or inheriting them across processes still excludes them.
    pub volatile_registry_keys: HashSet<String>,
    pub overflowed_dirs: HashSet<PathBuf>,
    pub revision: u64,
    dir_created_count: usize,
}

/// Shared handle placed in `Machine::ext` for the main process and children.
pub type SharedJournal = Rc<RefCell<WriteJournal>>;

impl WriteJournal {
    pub fn record_dir_created(&mut self, path: PathBuf) {
        if matches!(self.events.last(), Some(JournalEvent::DirCreated { path: last }) if *last == path)
        {
            return;
        }
        if self.dir_created_count >= MAX_DIR_CREATED_EVENTS {
            self.record_overflow(&path);
            return;
        }
        self.dir_created_count += 1;
        self.events.push(JournalEvent::DirCreated { path });
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn record_created_or_overwritten(&mut self, path: PathBuf, created: bool) {
        self.push_event(JournalEvent::CreatedOrOverwritten { path, created });
    }

    pub fn record_write(&mut self, path: PathBuf) {
        // Collapse consecutive identical write events to keep the log compact.
        if matches!(self.events.last(), Some(JournalEvent::Written { path: last }) if *last == path)
        {
            return;
        }
        self.push_event(JournalEvent::Written { path });
    }

    pub fn record_rename(&mut self, from: Option<PathBuf>, to: PathBuf) {
        self.push_event(JournalEvent::Renamed { from, to });
    }

    pub fn record_delete(&mut self, path: PathBuf) {
        if matches!(self.events.last(), Some(JournalEvent::Deleted { path: last }) if *last == path)
        {
            return;
        }
        self.push_event(JournalEvent::Deleted { path });
    }

    pub fn cached_baseline_digest(
        &self,
        dev: u64,
        ino: u64,
        size: u64,
        mtime: (i64, i64),
    ) -> Option<Option<u64>> {
        self.mapped_candidates
            .iter()
            .find(|item| {
                item.dev == dev
                    && item.ino == ino
                    && item.baseline_size == size
                    && item.baseline_mtime == mtime
            })
            .map(|item| item.baseline_digest)
    }

    pub fn record_mapped_candidate(&mut self, candidate: MappedCandidate) -> Option<usize> {
        if let Some(index) = self
            .mapped_candidates
            .iter()
            .position(|item| item.dev == candidate.dev && item.ino == candidate.ino)
        {
            return Some(index);
        }
        if self.mapped_candidates.len() >= MAX_MAPPED_CANDIDATES {
            self.record_overflow(&candidate.path);
            return None;
        }
        let index = self.mapped_candidates.len();
        self.mapped_candidates.push(candidate);
        Some(index)
    }

    pub fn mark_mapped_rw(&mut self, index: usize) {
        if let Some(candidate) = self.mapped_candidates.get_mut(index)
            && !candidate.mapped_rw
        {
            candidate.mapped_rw = true;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn mark_mapped_rw_by_id(&mut self, dev: u64, ino: u64) {
        if let Some(candidate) = self
            .mapped_candidates
            .iter_mut()
            .find(|item| item.dev == dev && item.ino == ino)
            && !candidate.mapped_rw
        {
            candidate.mapped_rw = true;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn record_volatile_registry_key(&mut self, nt_path: &str) {
        if self.volatile_registry_keys.len() < MAX_REGISTRY_KEYS {
            self.volatile_registry_keys
                .insert(nt_path.to_ascii_lowercase());
        }
    }

    pub fn is_volatile_registry_key(&self, nt_path: &str) -> bool {
        let lower = nt_path.to_ascii_lowercase();
        self.volatile_registry_keys.iter().any(|vol| {
            lower == *vol
                || lower
                    .strip_prefix(vol.as_str())
                    .is_some_and(|rest| rest.starts_with('\\'))
        })
    }

    pub fn record_registry_key(&mut self, nt_path: String) {
        if self.is_volatile_registry_key(&nt_path) {
            return;
        }
        if self.registry_keys.len() < MAX_REGISTRY_KEYS && self.registry_keys.insert(nt_path) {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn push_event(&mut self, event: JournalEvent) {
        if self.events.len().saturating_sub(self.dir_created_count) >= MAX_EVENTS {
            let path = match &event {
                JournalEvent::DirCreated { path }
                | JournalEvent::CreatedOrOverwritten { path, .. }
                | JournalEvent::Written { path }
                | JournalEvent::Deleted { path } => path,
                JournalEvent::Renamed { to, .. } => to,
            };
            self.record_overflow(path);
            return;
        }
        self.events.push(event);
        self.revision = self.revision.wrapping_add(1);
    }

    fn record_overflow(&mut self, path: &Path) {
        if let Some(parent) = path.parent()
            && self.overflowed_dirs.len() < MAX_OVERFLOW_DIRS
            && self.overflowed_dirs.insert(parent.to_path_buf())
        {
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

/// Per-process handle cache to keep repeated writes O(1) without server IPC.
#[derive(Default)]
struct ProcessMarks {
    /// Regular files opened with write/delete access: `handle -> host path`.
    opened_paths: HashMap<u32, PathBuf>,
    /// File handles already recorded as written since open/last rename.
    written_handles: HashSet<u32>,
    /// Registry handles created with `REG_OPTION_VOLATILE`.
    volatile_keys: HashSet<u32>,
    /// Registry handles whose NT path has already been recorded.
    recorded_keys: HashSet<u32>,
}

/// Whether the current machine has an active write journal attached.
#[inline]
pub(crate) fn active(env: &impl Caller) -> bool {
    env.ext().try_get::<SharedJournal>().is_some()
}

/// Called after `NtCreateFile` / `NtOpenFile` succeeds on a non-read-only host
/// file. `information` is `FILE_SUPERSEDED` (0), `FILE_OPENED` (1),
/// `FILE_CREATED` (2), or `FILE_OVERWRITTEN` (3).
pub(crate) fn on_open(
    env: &mut impl Caller,
    handle: u32,
    host: &Path,
    information: u32,
    access: u32,
    options: u32,
) {
    let created_or_overwritten = matches!(information, 0 | 2 | 3);
    let delete_on_close = options & FILE_DELETE_ON_CLOSE != 0;
    let writable_access = access & WRITE_OR_DELETE_ACCESS != 0;
    // Fast path for read-only asset opens: zero stat() calls and zero borrows.
    if !created_or_overwritten && !delete_on_close && !writable_access {
        return;
    }
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    if delete_on_close {
        journal.borrow_mut().record_delete(host.to_path_buf());
    }
    let is_dir = options & FILE_DIRECTORY_FILE != 0 || host.is_dir();
    if is_dir {
        if information == 2 {
            journal.borrow_mut().record_dir_created(host.to_path_buf());
        }
        return;
    }
    if created_or_overwritten {
        journal
            .borrow_mut()
            .record_created_or_overwritten(host.to_path_buf(), information == 2);
        let marks = env.ext_mut().get_or_default::<ProcessMarks>();
        marks.opened_paths.insert(handle, host.to_path_buf());
        marks.written_handles.insert(handle);
    } else if writable_access {
        // Opening an existing file with GENERIC_WRITE does NOT imply a write;
        // cache its path only so an actual write later avoids a server IPC.
        env.ext_mut()
            .get_or_default::<ProcessMarks>()
            .opened_paths
            .insert(handle, host.to_path_buf());
    }
}

/// Called after `NtWriteFile`, `NtWriteFileGather` (with `count > 0`), or
/// `FILE_END_OF_FILE_INFORMATION` succeeds on a regular file handle.
pub(crate) fn on_write(env: &mut impl Caller, handle: u32) {
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    if let Some(marks) = env.ext().try_get::<ProcessMarks>()
        && marks.written_handles.contains(&handle)
    {
        return;
    }
    let cached = env
        .ext()
        .try_get::<ProcessMarks>()
        .and_then(|marks| marks.opened_paths.get(&handle).cloned());
    let path = match cached {
        Some(path) => path,
        None => match unix_name(env, handle) {
            Ok(path) => path,
            Err(_) => return,
        },
    };
    journal.borrow_mut().record_write(path.clone());
    let marks = env.ext_mut().get_or_default::<ProcessMarks>();
    marks.opened_paths.insert(handle, path);
    marks.written_handles.insert(handle);
}

/// Called after `FILE_RENAME_INFORMATION` succeeds.
pub(crate) fn on_rename(
    env: &mut impl Caller,
    handle: u32,
    old_path: Option<PathBuf>,
    new_path: PathBuf,
) {
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    journal
        .borrow_mut()
        .record_rename(old_path.clone(), new_path.clone());
    let marks = env.ext_mut().get_or_default::<ProcessMarks>();
    // Rebase any duplicated handles to the same file or child handles beneath a
    // renamed directory so subsequent writes record against the new path.
    if let Some(ref old) = old_path {
        let mut rebased_handles = Vec::new();
        for (&other_handle, cached) in &mut marks.opened_paths {
            if *cached == *old {
                *cached = new_path.clone();
                rebased_handles.push(other_handle);
            } else if let Ok(rel) = cached.strip_prefix(old) {
                *cached = new_path.join(rel);
                rebased_handles.push(other_handle);
            }
        }
        for h in rebased_handles {
            marks.written_handles.remove(&h);
        }
    }
    marks.opened_paths.insert(handle, new_path);
    // Clear the write mark so subsequent writes through the same handle record
    // against the new path.
    marks.written_handles.remove(&handle);
}

/// Called after `NtDeleteFile` or `FILE_DISPOSITION_INFORMATION` (delete=true)
/// succeeds on a host path.
pub(crate) fn on_delete_path(env: &mut impl Caller, host: PathBuf) {
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    journal.borrow_mut().record_delete(host);
}

/// Captures a pre-mapping baseline for a writable file-backed section BEFORE
/// `CreateMappingRequest` can extend the backing file.
pub(crate) fn prepare_writable_section(
    env: &mut impl Caller,
    file_handle: u32,
) -> Option<MappedCandidate> {
    if !active(env) {
        return None;
    }
    let fd = server::handle_fd(env, file_handle).ok()?;
    if fd.kind != 1 || crate::file::volume::mounts(env).info(fd.fd).is_some() {
        return None;
    }
    let baseline = {
        let journal = env.ext().try_get::<SharedJournal>().map(|j| j.borrow());
        stat_baseline_with_cache(fd.fd, journal.as_deref())?
    };
    drop(fd);
    let cached = env
        .ext()
        .try_get::<ProcessMarks>()
        .and_then(|marks| marks.opened_paths.get(&file_handle).cloned());
    let path = match cached {
        Some(path) => path,
        None => unix_name(env, file_handle).ok()?,
    };
    Some(MappedCandidate {
        path,
        dev: baseline.dev,
        ino: baseline.ino,
        baseline_size: baseline.size,
        baseline_mtime: baseline.mtime,
        baseline_digest: baseline.digest,
        mapped_rw: false,
    })
}

/// Commits a prepared writable section candidate once `CreateMappingRequest`
/// succeeds (including `OBJECT_NAME_EXISTS`). If Wine extended the file beyond
/// its pre-section EOF (`section_size > baseline_size`), record the mutation
/// immediately even if the guest never maps a view.
pub(crate) fn commit_writable_section(
    env: &mut impl Caller,
    candidate: MappedCandidate,
    section_size: u64,
) -> Option<usize> {
    let journal = env.ext().try_get::<SharedJournal>()?;
    let mut journal = journal.borrow_mut();
    if section_size > candidate.baseline_size {
        journal.record_write(candidate.path.clone());
    }
    journal.record_mapped_candidate(candidate)
}

/// Returns `(dev, ino)` for a live regular file descriptor.
pub(crate) fn fd_file_id(fd: RawFd) -> Option<(u64, u64)> {
    // SAFETY: zeroed stat is a valid output buffer for fstat.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a live descriptor owned by the server.
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    Some((stat.st_dev as u64, stat.st_ino as u64))
}

/// Called inside `section::map_data` AFTER `MapViewRequest` succeeds with
/// `PAGE_READWRITE` or `PAGE_EXECUTE_READWRITE`. Falls back to matching
/// `(dev, ino)` when the mapping handle was opened via `NtOpenSection`,
/// inherited, or duplicated across processes.
pub(crate) fn on_map_writable_section(
    env: &mut impl Caller,
    candidate: Option<usize>,
    fd_id: Option<(u64, u64)>,
) {
    let Some(journal) = env.ext().try_get::<SharedJournal>() else {
        return;
    };
    let mut journal = journal.borrow_mut();
    if let Some(index) = candidate {
        journal.mark_mapped_rw(index);
    } else if let Some((dev, ino)) = fd_id {
        journal.mark_mapped_rw_by_id(dev, ino);
    }
}

/// Called after `NtCreateKey` succeeds. Only marks a key volatile when a NEW
/// key was created with `REG_OPTION_VOLATILE` (reopening an existing persistent
/// key with `REG_OPTION_VOLATILE` preserves its persistent flag in Wine).
pub(crate) fn on_registry_create(
    env: &mut impl Caller,
    hkey: u32,
    options: u32,
    created_new: bool,
) {
    if !created_new || options & REG_OPTION_VOLATILE == 0 {
        return;
    }
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    env.ext_mut()
        .get_or_default::<ProcessMarks>()
        .volatile_keys
        .insert(hkey);
    if let Some(path) = query_key_name(env, hkey) {
        journal.borrow_mut().record_volatile_registry_key(&path);
    }
}

/// Called after `NtSetValueKey` or `NtDeleteValueKey` succeeds.
pub(crate) fn on_registry_write(env: &mut impl Caller, hkey: u32) {
    let Some(journal) = env.ext().try_get::<SharedJournal>().cloned() else {
        return;
    };
    if let Some(marks) = env.ext().try_get::<ProcessMarks>()
        && (marks.volatile_keys.contains(&hkey) || marks.recorded_keys.contains(&hkey))
    {
        return;
    }
    let Some(path) = query_key_name(env, hkey) else {
        return;
    };
    if journal.borrow().is_volatile_registry_key(&path) {
        env.ext_mut()
            .get_or_default::<ProcessMarks>()
            .volatile_keys
            .insert(hkey);
        return;
    }
    journal.borrow_mut().record_registry_key(path);
    env.ext_mut()
        .get_or_default::<ProcessMarks>()
        .recorded_keys
        .insert(hkey);
}

/// Called after `NtRenameKey` succeeds.
pub(crate) fn on_registry_rename(env: &mut impl Caller, hkey: u32) {
    if !active(env) {
        return;
    }
    if let Some(marks) = env.ext_mut().try_get_mut::<ProcessMarks>() {
        marks.recorded_keys.remove(&hkey);
    }
    on_registry_write(env, hkey);
}

/// Releases per-process handle caches after `NtClose` successfully retires `handle`.
pub(crate) fn forget(env: &mut impl Caller, handle: u32) {
    if let Some(marks) = env.ext_mut().try_get_mut::<ProcessMarks>() {
        marks.opened_paths.remove(&handle);
        marks.written_handles.remove(&handle);
        marks.volatile_keys.remove(&handle);
        marks.recorded_keys.remove(&handle);
    }
}

/// Synchronizes per-process handle caches across `NtDuplicateObject`.
pub(crate) fn duplicate_handle(
    env: &mut impl Caller,
    src_process: u32,
    src_handle: u32,
    dst_process: u32,
    dst_handle: u32,
    options: u32,
) {
    if !active(env) {
        return;
    }
    if crate::information::current_process(env, src_process).is_err() {
        return;
    }
    let local = dst_handle != 0 && crate::information::current_process(env, dst_process).is_ok();
    let Some(marks) = env.ext_mut().try_get_mut::<ProcessMarks>() else {
        return;
    };
    if local {
        if let Some(path) = marks.opened_paths.get(&src_handle).cloned() {
            marks.opened_paths.insert(dst_handle, path);
        }
        if marks.volatile_keys.contains(&src_handle) {
            marks.volatile_keys.insert(dst_handle);
        }
    }
    // DUPLICATE_CLOSE_SOURCE (0x1)
    if options & 1 != 0 && !(local && src_handle == dst_handle) {
        marks.opened_paths.remove(&src_handle);
        marks.written_handles.remove(&src_handle);
        marks.volatile_keys.remove(&src_handle);
        marks.recorded_keys.remove(&src_handle);
    }
}

/// Queries the full NT path of registry handle `hkey` via `KEY_NAME_INFORMATION`.
fn query_key_name(env: &mut impl Caller, hkey: u32) -> Option<String> {
    let mut capacity = 512usize;
    for _ in 0..4 {
        let mut request = EnumKeyRequest {
            hkey,
            index: -1,
            info_class: KEY_NAME_INFORMATION,
            ..Default::default()
        };
        let mut data = vec![0u8; capacity];
        let (reply, size) = server::request(env, &mut request, &[], &mut data).ok()?;
        if reply.header.error == 0x8000_0005
        /* BUFFER_OVERFLOW */
        {
            let needed = reply.total as usize;
            if needed > capacity && needed <= 65536 {
                capacity = needed;
                continue;
            }
            return None;
        }
        status::check(reply.header.error).ok()?;
        let len = size.min(reply.namelen as usize);
        let units: Vec<u16> = data[..len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    None
}

/// Computes a fast 64-bit FNV-1a digest of a file's contents without moving
/// any open descriptor position.
pub fn fast_digest_path(path: &Path) -> Option<u64> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > DIGEST_LIMIT_BYTES {
        return None;
    }
    let mut reader = file;
    with_digest_buf(|buf| {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        loop {
            let read = reader.read(buf).ok()?;
            if read == 0 {
                break;
            }
            for &byte in &buf[..read] {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
        Some(hash)
    })
}

struct FileBaseline {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    digest: Option<u64>,
}

#[cfg(test)]
fn stat_baseline(fd: RawFd) -> Option<FileBaseline> {
    stat_baseline_with_cache(fd, None)
}

fn stat_baseline_with_cache(fd: RawFd, journal: Option<&WriteJournal>) -> Option<FileBaseline> {
    // SAFETY: zeroed stat is a valid output buffer for fstat.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a live file descriptor owned by the server.
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    let dev = stat.st_dev as u64;
    let ino = stat.st_ino as u64;
    let size = stat.st_size.max(0) as u64;
    #[allow(
        clippy::unnecessary_cast,
        reason = "libc stat time field types differ between Apple and Android hosts"
    )]
    let mtime = (stat.st_mtime as i64, stat.st_mtime_nsec as i64);
    if let Some(digest) = journal.and_then(|j| j.cached_baseline_digest(dev, ino, size, mtime)) {
        return Some(FileBaseline {
            dev,
            ino,
            size,
            mtime,
            digest,
        });
    }
    let digest = (size <= DIGEST_LIMIT_BYTES)
        .then(|| pread_digest(fd, size))
        .flatten();
    Some(FileBaseline {
        dev,
        ino,
        size,
        mtime,
        digest,
    })
}

fn pread_digest(fd: RawFd, size: u64) -> Option<u64> {
    with_digest_buf(|buf| {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut offset = 0u64;
        while offset < size {
            let to_read = (size - offset).min(buf.len() as u64) as usize;
            // SAFETY: `fd` is a live regular file descriptor and `buf[..to_read]` is writable.
            let count =
                unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), to_read, offset as libc::off_t) };
            if count < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return None;
            }
            if count == 0 {
                break;
            }
            for &byte in &buf[..count as usize] {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            offset += count as u64;
        }
        Some(hash)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: NT-FILE-6
    #[test]
    fn journal_caps_events_and_collapses_overflow_to_parent_dirs() {
        let mut journal = WriteJournal::default();
        for i in 0..MAX_EVENTS {
            journal.record_write(PathBuf::from(format!("/game/save/slot_{i}.dat")));
        }
        assert_eq!(journal.events.len(), MAX_EVENTS);
        assert!(journal.overflowed_dirs.is_empty());

        journal.record_write(PathBuf::from("/game/extra/overflow.dat"));
        assert_eq!(journal.events.len(), MAX_EVENTS);
        assert!(journal.overflowed_dirs.contains(Path::new("/game/extra")));

        // DirCreated keeps its own small budget so late save-dir creation survives overflow.
        journal.record_dir_created(PathBuf::from("/game/CustomTitle"));
        assert_eq!(journal.events.len(), MAX_EVENTS + 1);
        assert_eq!(
            journal.events.last(),
            Some(&JournalEvent::DirCreated {
                path: PathBuf::from("/game/CustomTitle"),
            })
        );
    }

    // spec: NT-FILE-6
    #[test]
    fn journal_preserves_event_order_and_blocks_volatile_registry_subtrees() {
        let mut journal = WriteJournal::default();
        let bak = PathBuf::from("/game/save/slot.bak");
        let dst = PathBuf::from("/game/save/slot.sav");
        journal.record_rename(Some(dst.clone()), bak.clone());
        journal.record_created_or_overwritten(dst.clone(), true);
        journal.record_write(dst.clone());
        journal.record_delete(bak.clone());
        assert_eq!(journal.events.len(), 4);
        assert_eq!(
            journal.events[0],
            JournalEvent::Renamed {
                from: Some(dst.clone()),
                to: bak,
            }
        );

        journal.record_volatile_registry_key(r"\Registry\User\S-1\Software\TempVol");
        journal.record_registry_key(r"\Registry\User\S-1\Software\TempVol\Child".into());
        journal.record_registry_key(r"\Registry\User\S-1\Software\Brand\Game".into());
        assert_eq!(journal.registry_keys.len(), 1);
        assert!(
            journal
                .registry_keys
                .contains(r"\Registry\User\S-1\Software\Brand\Game")
        );
    }

    // spec: NT-FILE-6
    #[test]
    fn mapped_section_matches_by_file_identity_for_cross_process_handles() {
        let mut journal = WriteJournal::default();
        let idx = journal
            .record_mapped_candidate(MappedCandidate {
                path: PathBuf::from("/game/save/mapped.dat"),
                dev: 7,
                ino: 42,
                baseline_size: 100,
                baseline_mtime: (1, 0),
                baseline_digest: Some(123),
                mapped_rw: false,
            })
            .unwrap();
        assert_eq!(idx, 0);
        assert!(!journal.mapped_candidates[0].mapped_rw);
        journal.mark_mapped_rw_by_id(7, 42);
        assert!(journal.mapped_candidates[0].mapped_rw);
    }

    // spec: NT-FILE-6
    #[test]
    fn pread_digest_matches_path_digest_without_moving_offset() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!("adv-nt-journal-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.write_all(b"save-header-payload").unwrap();
        file.seek(SeekFrom::Start(5)).unwrap();

        let from_fd = stat_baseline(file.as_raw_fd()).unwrap().digest;
        assert_eq!(file.stream_position().unwrap(), 5);
        assert_eq!(from_fd, fast_digest_path(&path));

        let _ = std::fs::remove_file(path);
    }

    // spec: NT-FILE-6
    #[test]
    fn stat_baseline_reuses_cached_digest_until_file_metadata_changes() {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let path =
            std::env::temp_dir().join(format!("adv-nt-journal-cache-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![0x5au8; 192 * 1024]).unwrap();

        let initial = stat_baseline_with_cache(file.as_raw_fd(), None).unwrap();
        assert_eq!(initial.digest, fast_digest_path(&path));

        let mut journal = WriteJournal::default();
        let sentinel = 0xdead_beef_cafe_babe;
        journal.record_mapped_candidate(MappedCandidate {
            path: path.clone(),
            dev: initial.dev,
            ino: initial.ino,
            baseline_size: initial.size,
            baseline_mtime: initial.mtime,
            baseline_digest: Some(sentinel),
            mapped_rw: false,
        });

        // Matching (dev, ino, size, mtime) returns the recorded baseline without re-hashing.
        let cached = stat_baseline_with_cache(file.as_raw_fd(), Some(&journal)).unwrap();
        assert_eq!(cached.digest, Some(sentinel));

        // Modifying file size invalidates the cache match and recomputes the real digest.
        file.write_all(b"tail").unwrap();
        let refreshed = stat_baseline_with_cache(file.as_raw_fd(), Some(&journal)).unwrap();
        assert_ne!(refreshed.digest, Some(sentinel));
        assert_eq!(refreshed.digest, fast_digest_path(&path));

        let _ = std::fs::remove_file(path);
    }
}
