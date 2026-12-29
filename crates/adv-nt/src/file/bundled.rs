//! The player's deferred system files have a real inode and length but no
//! readable data until the distribution owner verifies and publishes them.
//! Resolve by identity so alternate links work and a replacement wins.
use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{LazyLock, OnceLock};

// SAFETY: geteuid has no arguments. The player never changes credentials.
pub(super) static PRIVILEGED: LazyLock<bool> = LazyLock::new(|| unsafe { libc::geteuid() == 0 });

type Prepare = fn(u64, u64) -> io::Result<bool>;

struct Source {
    prepare: Prepare,
    mapped: fn(&str),
    identities: HashSet<(u64, u64)>,
}

static SOURCE: OnceLock<Source> = OnceLock::new();

/// The player has one installation and one persistent Wine host.
pub fn install(prepare: Prepare, mapped: fn(&str), files: impl Iterator<Item = (u64, u64)>) {
    SOURCE.get_or_init(|| Source {
        prepare,
        mapped,
        identities: files.collect(),
    });
}

pub(crate) fn mapped(name: &str) {
    if let Some(source) = SOURCE.get() {
        (source.mapped)(name);
    }
}

fn prepare(path: &Path, retry: bool) -> io::Result<bool> {
    let Some(source) = SOURCE.get() else {
        return Ok(false);
    };
    let Ok(meta) = path.metadata() else {
        return Ok(false);
    };
    if (!retry && meta.mode() & 0o777 != 0o200)
        || !source.identities.contains(&(meta.dev(), meta.ino()))
    {
        return Ok(false);
    }
    (source.prepare)(meta.dev(), meta.ino())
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
    if meta.mode() & 0o777 == 0o200
        && SOURCE
            .get()
            .is_some_and(|s| s.identities.contains(&(meta.dev(), meta.ino())))
    {
        meta.size().next_multiple_of(4096)
    } else {
        meta.blocks() * 512
    }
}
