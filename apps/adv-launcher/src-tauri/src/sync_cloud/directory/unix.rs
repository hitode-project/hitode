//! Every operation below the selected root is relative to a pinned directory
//! descriptor. No path traversal follows links in the shared repository.
use std::ffi::{CStr, CString};
use std::fs::{File, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Dir(Arc<File>);

const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_RDONLY;
const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;

fn regular(file: File) -> io::Result<File> {
    let info = file.metadata()?;
    if info.is_file() && info.nlink() == 1 {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

impl Dir {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        File::options()
            .read(true)
            .custom_flags(DIRECTORY | FLAGS)
            .open(path)
            .map(|file| Self(Arc::new(file)))
    }

    fn at(&self, name: &str, flags: i32) -> io::Result<File> {
        let name = CString::new(name)?;
        // SAFETY: the descriptor and NUL-terminated name are live for this call.
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                FLAGS | flags,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this call.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub(super) fn child(&self, name: &str, create: bool) -> io::Result<Self> {
        if create {
            let dir = CString::new(name)?;
            // SAFETY: as in at(). Existing directories are verified by openat below.
            if unsafe { libc::mkdirat(self.0.as_raw_fd(), dir.as_ptr(), 0o700) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            } else {
                self.0.sync_all()?;
            }
        }
        self.at(name, DIRECTORY).map(|f| Self(Arc::new(f)))
    }

    pub(super) fn check(&self) -> io::Result<()> {
        self.at(".", DIRECTORY).map(drop)
    }

    pub(super) fn names(&self) -> io::Result<Vec<String>> {
        let dir = self.at(".", DIRECTORY)?;
        // SAFETY: the fresh descriptor is transferred only on success.
        let stream = unsafe { libc::fdopendir(dir.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _ = dir.into_raw_fd();
        let mut names = Vec::new();
        // SAFETY: stream is unique, names are copied before advancing and the
        // current thread's errno distinguishes end-of-directory from failure.
        unsafe {
            #[cfg(target_os = "android")]
            let errno = libc::__errno();
            #[cfg(target_vendor = "apple")]
            let errno = libc::__error();
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            loop {
                *errno = 0;
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    let status = *errno;
                    libc::closedir(stream);
                    return if status == 0 {
                        Ok(names)
                    } else {
                        Err(io::Error::from_raw_os_error(status))
                    };
                }
                if let Ok(name) = CStr::from_ptr((*entry).d_name.as_ptr()).to_str() {
                    names.push(name.to_owned());
                }
            }
        }
    }

    pub(super) fn read(&self, name: &str) -> io::Result<File> {
        regular(self.at(name, libc::O_RDONLY)?)
    }

    pub(super) fn create(&self, name: &str) -> io::Result<File> {
        self.at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
    }

    pub(super) fn lock(&self, name: &str) -> io::Result<File> {
        // Concurrent openat(..., O_CREAT | O_NOFOLLOW) on macOS APFS can
        // spuriously return ENOENT when two writers race to create the lock file.
        let mut opened = None;
        for attempt in 0..8 {
            match self.at(name, libc::O_RDWR | libc::O_CREAT) {
                Ok(file) => {
                    opened = Some(file);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && attempt < 7 => {
                    std::thread::yield_now();
                }
                Err(e) => return Err(e),
            }
        }
        let file = regular(opened.unwrap())?;
        for _ in 0..500 {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Err(io::ErrorKind::WouldBlock.into())
    }

    pub(super) fn replace(&self, from: &str, name: &str) -> io::Result<()> {
        let fd = self.0.as_raw_fd();
        let from = CString::new(from)?;
        let name = CString::new(name)?;
        // SAFETY: both names and the directory descriptor are live for this call.
        if unsafe { libc::renameat(fd, from.as_ptr(), fd, name.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.0.sync_all()
    }

    pub(super) fn discard(&self, temp: &str) {
        if let Ok(name) = CString::new(temp) {
            // SAFETY: only removes our temporary name under the pinned directory.
            unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) };
        }
    }
}
