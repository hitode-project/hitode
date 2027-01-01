//! Keep every open directory pinned during a path-based Windows operation.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};

#[derive(Clone)]
pub(super) struct Dir {
    path: PathBuf,
    guards: Vec<Arc<File>>,
}

fn regular(file: File) -> io::Result<File> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns a live handle and info is writable throughout the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.nNumberOfLinks != 1
        || !file.metadata()?.is_file()
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

impl Dir {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let mut root = Self {
            path: path.to_owned(),
            guards: Vec::new(),
        };
        root.pin()?;
        Ok(root)
    }

    fn pin(&mut self) -> io::Result<()> {
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&self.path)?;
        let info = file.metadata()?;
        if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.guards.push(Arc::new(file));
        Ok(())
    }

    pub(super) fn child(&self, name: &str, create: bool) -> io::Result<Self> {
        let mut child = self.clone();
        child.path.push(name);
        if create
            && let Err(e) = fs::create_dir(&child.path)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        child.pin()?;
        Ok(child)
    }

    pub(super) fn check(&self) -> io::Result<()> {
        fs::read_dir(&self.path).map(drop)
    }

    pub(super) fn names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(id) = entry.file_name().into_string()
            {
                names.push(id);
            }
        }
        Ok(names)
    }

    pub(super) fn read(&self, name: &str) -> io::Result<File> {
        regular(
            File::options()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))?,
        )
    }

    pub(super) fn create(&self, name: &str) -> io::Result<File> {
        File::create_new(self.path.join(name))
    }

    pub(super) fn lock(&self, name: &str) -> io::Result<File> {
        let path = self.path.join(name);
        let mut open = OpenOptions::new();
        open.read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(0);
        for _ in 0..100 {
            match open.open(&path) {
                Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return regular(other?),
            }
        }
        Err(io::ErrorKind::WouldBlock.into())
    }

    pub(super) fn replace(&self, from: &str, name: &str) -> io::Result<()> {
        fs::rename(self.path.join(from), self.path.join(name))
    }

    pub(super) fn discard(&self, temp: &str) {
        let _ = fs::remove_file(self.path.join(temp));
    }
}
