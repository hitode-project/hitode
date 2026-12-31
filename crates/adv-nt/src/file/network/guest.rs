//! Network files under the guest's file calls: a read that misses parks only its
//! own guest thread, and a change first makes the file an ordinary one.
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adv_cpu::backend::FilePage;
use adv_machine::Wait;

use super::{Access, Hold, RemoteFile, Store};
use crate::file::volume::{Mounts, ReadFile, mounts};
use crate::host::{Caller, Host, Reply, World};
use crate::server::HandleFd;
use crate::status;
use crate::status::Error;

/// How soon a parked read looks again: below any server's round trip at first,
/// and seldom once the server is slow to answer.
const POLL_US: u64 = 2_000;
const POLL_MAX_US: u64 = 50_000;
const PAGE: u64 = 4096;
const DISK_FULL: u32 = 0xc000_007f;
const ACCESS_DENIED: u32 = 0xc000_0022;

/// The call to make again, as the continuation of a parked thread.
type Call<W> = for<'a, 'b> fn(&'b mut <W as World>::Env<'a>, &[u64]) -> <W as World>::Outcome;

pub(crate) struct Files {
    store: Arc<Store>,
    /// One reader per file, so that every view of it shares its pages.
    readers: RefCell<HashMap<u64, Rc<Reader>>>,
}

struct Reader {
    store: Arc<Store>,
    file: Arc<RemoteFile>,
    pages: RefCell<HashMap<u64, Weak<FilePage>>>,
}

impl Files {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            readers: RefCell::default(),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn reader(&self, fd: RawFd) -> Option<Rc<dyn ReadFile>> {
        let file = self.store.of_fd(fd)?;
        let mut readers = self.readers.borrow_mut();
        let reader = readers.entry(file.id).or_insert_with(|| {
            Rc::new(Reader {
                store: self.store.clone(),
                file,
                pages: RefCell::default(),
            })
        });
        Some(reader.clone())
    }
}

impl ReadFile for Reader {
    fn read_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        self.store.read(&self.file, offset, bytes)
    }

    fn page(&self, index: u64) -> Rc<FilePage> {
        let mut pages = self.pages.borrow_mut();
        if let Some(page) = pages.get(&index).and_then(Weak::upgrade) {
            return page;
        }
        let (store, file) = (self.store.clone(), self.file.clone());
        let page = FilePage::lazy(move || {
            let mut bytes = [0; PAGE as usize];
            store
                .read(&file, index * PAGE, &mut bytes)
                .map_err(|error| error.to_string())?;
            Ok(bytes)
        });
        pages.insert(index, Rc::downgrade(&page));
        page
    }
}

/// Parks the calling guest thread, then makes the call again.
fn again<H: Caller>(env: &mut H, waited: Duration, args: &[u64], call: Call<H::World>) -> Reply<H> {
    let args = args.to_vec();
    let poll = (waited.as_micros() as u64 / 16).clamp(POLL_US, POLL_MAX_US);
    let until = Wait::Until(env.services_mut().clock.now_us().saturating_add(poll));
    // The bytes take real time to arrive.
    H::World::block(until, false, move |env, _| call(env, &args))
}

/// Keeps the bytes of a read here until it is done, or says what to do instead
/// while they have not arrived.
pub(crate) fn before_read<H: Host>(
    env: &mut H,
    fd: &HandleFd,
    offset: u64,
    length: u32,
    args: &[u64],
    call: Call<H::World>,
) -> Result<Option<Hold>, Reply<H>> {
    let mounts = mounts(env);
    let Some((store, file)) = mounts
        .network()
        .and_then(|store| Some((store, store.of_fd(fd.fd)?)))
    else {
        return Ok(None);
    };
    let given = if offset == 0 {
        None
    } else {
        // The call itself reports an unreadable offset.
        let mut bytes = [0; 8];
        if env.load(offset, &mut bytes).is_err() {
            return Ok(None);
        }
        Some(i64::from_le_bytes(bytes))
            .filter(|&at| at != super::super::FILE_USE_FILE_POINTER_POSITION)
    };
    let at = given.unwrap_or_else(|| match &fd.file {
        Some(file) => file.position.get(),
        // SAFETY: the server descriptor is live.
        None => unsafe { libc::lseek(fd.fd, 0, libc::SEEK_CUR) },
    });
    let Ok(at) = u64::try_from(at) else {
        return Ok(None);
    };
    match store.access(&file, at, u64::from(length)) {
        Access::Ready(hold) => Ok(Some(hold)),
        Access::Pending(waited) => Err(again(env, waited, args, call)),
    }
}

/// What to do instead of a change to a file that is still a cache. None once it
/// is an ordinary file (HOST-NET-3).
pub(crate) fn before_change<H: Caller>(
    env: &mut H,
    fd: RawFd,
    args: &[u64],
    call: Call<H::World>,
) -> Option<Reply<H>> {
    let mounts = mounts(env);
    let store = mounts.network()?;
    let file = store.of_fd(fd)?;
    let _hold = match store.access(&file, 0, file.size()) {
        Access::Ready(hold) => hold,
        Access::Pending(waited) => return Some(again(env, waited, args, call)),
    };
    match store.release(&file) {
        Ok(()) => None,
        Err(error) => {
            log::warn!("network files: {error}");
            Some(status::done(DISK_FULL))
        }
    }
}

/// Like [`before_read`] for a whole program image, which the server reads.
pub(crate) fn before_image<H: Caller>(
    env: &mut H,
    fd: RawFd,
    args: &[u64],
    call: Call<H::World>,
) -> Result<Option<Hold>, Reply<H>> {
    let mounts = mounts(env);
    let Some((store, file)) = mounts
        .network()
        .and_then(|store| Some((store, store.of_fd(fd)?)))
    else {
        return Ok(None);
    };
    match store.access(&file, 0, file.size()) {
        Access::Ready(hold) => Ok(Some(hold)),
        Access::Pending(waited) => Err(again(env, waited, args, call)),
    }
}

/// Before `host` is cut, deleted or replaced. Returns its network file.
pub(crate) fn before_replace(
    mounts: &Mounts,
    host: &Path,
) -> Result<Option<Arc<RemoteFile>>, Error> {
    let Some(store) = mounts.network() else {
        return Ok(None);
    };
    store.deleting(host).map_err(failed)?;
    Ok(store.of_path(host))
}

/// After the guest cut a network file to nothing.
pub(crate) fn cut(mounts: &Mounts, file: &Arc<RemoteFile>) -> Result<(), Error> {
    if let Some(store) = mounts.network() {
        store.cut(file).map_err(failed)?;
    }
    Ok(())
}

pub(crate) fn renamed(mounts: &Mounts, from: &Path, to: &Path) -> Result<(), Error> {
    match mounts.network() {
        Some(store) => store.renamed(from, to).map_err(failed),
        None => Ok(()),
    }
}

fn failed(error: io::Error) -> Error {
    log::warn!("network files: {error}");
    ACCESS_DENIED.into()
}
