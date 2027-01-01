//! The player's deferred system files have a real inode and length but no
//! readable data until the distribution owner verifies and publishes them.
//! Resolve by identity so alternate links work and a replacement wins.
use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{LazyLock, PoisonError, RwLock};

// SAFETY: geteuid has no arguments. The player never changes credentials.
pub(super) static PRIVILEGED: LazyLock<bool> = LazyLock::new(|| unsafe { libc::geteuid() == 0 });

type Prepare = fn(u64, u64) -> io::Result<bool>;

struct Source {
    prepare: Prepare,
    mapped: fn(&str),
    identities: HashSet<(u64, u64)>,
}

static SOURCE: RwLock<Option<Source>> = RwLock::new(None);

/// Reads the current source. `read` must not call back into the owner, which
/// may be waiting to replace it.
fn source<T>(read: impl FnOnce(&Source) -> T) -> Option<T> {
    let source = SOURCE.read().unwrap_or_else(PoisonError::into_inner);
    source.as_ref().map(read)
}

/// Names the deferred files of the installations in use. The player calls this
/// before each session, as one half of Wine may come, change or go in between.
pub fn install(prepare: Prepare, mapped: fn(&str), files: impl Iterator<Item = (u64, u64)>) {
    let new = Source {
        prepare,
        mapped,
        identities: files.collect(),
    };
    *SOURCE.write().unwrap_or_else(PoisonError::into_inner) = Some(new);
}

pub(crate) fn mapped(name: &str) {
    if let Some(mapped) = source(|s| s.mapped) {
        mapped(name);
    }
}

fn owner(meta: &Metadata) -> Option<Prepare> {
    source(|s| {
        s.identities
            .contains(&(meta.dev(), meta.ino()))
            .then_some(s.prepare)
    })
    .flatten()
}

fn prepare(path: &Path, retry: bool) -> io::Result<bool> {
    let Ok(meta) = path.metadata() else {
        return Ok(false);
    };
    if !retry && meta.mode() & 0o777 != 0o200 {
        return Ok(false);
    }
    match owner(&meta) {
        Some(prepare) => prepare(meta.dev(), meta.ino()),
        None => Ok(false),
    }
}

/// Check an existing system image before bypassing the NT file server.
pub(super) fn ensure(path: &Path) -> io::Result<bool> {
    prepare(path, false)
}

/// Direct process-image probes run before the process has a server link.
pub fn open(path: &Path) -> io::Result<File> {
    if *PRIVILEGED {
        ensure(path)?;
    }
    match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && denied(path)? => File::open(path),
        result => result,
    }
}

/// An open that lost a race to a second request can retry an already
/// published inode. Never retry an unrelated permission failure.
pub(super) fn denied(path: &Path) -> io::Result<bool> {
    prepare(path, true)
}

pub(crate) fn allocated(meta: &Metadata) -> u64 {
    if meta.mode() & 0o777 == 0o200 && owner(meta).is_some() {
        meta.size().next_multiple_of(4096)
    } else {
        meta.blocks() * 512
    }
}
