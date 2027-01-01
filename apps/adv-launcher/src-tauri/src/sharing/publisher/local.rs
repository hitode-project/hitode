//! Open the local entry under the approved folder. The caller keeps the directory
//! handles until it finishes using each child so Windows denies a rename halfway
//! through the operation.

use super::{BUSY, DENIED, HARDLINK, MISSING, Reply};
use crate::save_archive::sha256_hex;
use std::fs::{self, File};
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo,
    FindCloseChangeNotification, FindFirstChangeNotificationW, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// One-shot invalidation for a cached tree. No worker thread and no event
/// history. A change (including notification overflow) retires the snapshot.
pub(super) struct Watch(isize);

impl Watch {
    pub fn start(path: &Path) -> Option<Self> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let changes = FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_SIZE;
        // SAFETY: path is NUL terminated and valid until the call returns.
        let handle = unsafe { FindFirstChangeNotificationW(path.as_ptr(), 1, changes) };
        if handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle as isize))
        }
    }

    pub fn unchanged(&self) -> bool {
        // SAFETY: the owning watch is borrowed throughout the immediate poll.
        unsafe { WaitForSingleObject(self.0 as HANDLE, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: only a valid notification handle reaches this unique owner.
        unsafe { FindCloseChangeNotification(self.0 as HANDLE) };
    }
}

pub(super) fn component(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with([' ', '.'])
        && !name.contains([':', '/', '\\'])
        && !name.chars().any(char::is_control)
}

pub(super) struct Open {
    pub file: File,
    pub stamp: Stamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    pub size: u64,
    pub modified: i64,
    changed: i64,
    volume: u32,
    index: u64,
    directory: bool,
}

impl Stamp {
    pub fn tag(&self, name: &str) -> String {
        sha256_hex(
            format!(
                "{name}\0{}\0{}\0{}\0{}\0{}",
                self.size, self.modified, self.changed, self.volume, self.index
            )
            .as_bytes(),
        )
    }
}

pub(super) fn stamp(file: &File) -> Reply<Stamp> {
    stamp_with(file, false)
}

fn stamp_with(file: &File, allow_system_dir: bool) -> Reply<Stamp> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut times = FILE_BASIC_INFO::default();
    // SAFETY: both outputs are initialized, sized according to their Windows
    // definitions and borrowed only for this call. The file owns the handle.
    if unsafe {
        GetFileInformationByHandle(handle, &mut info) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut times).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
    } {
        return Err(BUSY.into());
    }
    let pair = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    let directory = times.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let blocked_attrs = if directory && allow_system_dir {
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_REPARSE_POINT
    } else {
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_REPARSE_POINT
    };
    if times.FileAttributes & blocked_attrs != 0 {
        return Err(DENIED.into());
    }
    if !directory && info.nNumberOfLinks != 1 {
        return Err(HARDLINK.into());
    }
    Ok(Stamp {
        size: pair(info.nFileSizeHigh, info.nFileSizeLow),
        modified: times.LastWriteTime,
        changed: times.ChangeTime,
        directory,
        volume: info.dwVolumeSerialNumber,
        index: pair(info.nFileIndexHigh, info.nFileIndexLow),
    })
}

pub(super) fn open(path: &Path, directory: bool) -> Reply<Open> {
    open_with(path, directory, false)
}

fn open_with(path: &Path, directory: bool, allow_system_dir: bool) -> Reply<Open> {
    let mut options = File::options();
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    if directory {
        options
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    } else {
        options
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    let file = options.open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => MISSING,
        _ => BUSY,
    })?;
    let stamp = stamp_with(&file, allow_system_dir)?;
    if stamp.directory != directory {
        return Err(DENIED.into());
    }
    Ok(Open { file, stamp })
}

pub(super) struct Root {
    pub path: PathBuf,
    handle: Open,
}

impl Root {
    /// Library folders are canonical paths. Bind a grant to the directory's
    /// identity as well, so changing a drive or replacing a folder needs consent.
    pub fn new(path: &Path, data: &Path) -> Reply<Self> {
        if path.file_name().is_none()
            || !matches!(
                path.components().next(), Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            )
            || !path.is_absolute()
        {
            return Err(DENIED.into());
        }
        // Windows sets FILE_ATTRIBUTE_SYSTEM on folders with custom icons.
        let handle = open_with(path, true, true)?;
        let path = fs::canonicalize(path).map_err(|_| MISSING)?;
        let private = fs::canonicalize(data).map_err(|_| BUSY)?;
        if private.starts_with(&path) || path.starts_with(&private) {
            return Err(DENIED.into());
        }
        Ok(Self { path, handle })
    }

    pub fn binding(&self) -> String {
        let stamp = self.handle.stamp;
        sha256_hex(format!("{}\0{}\0{}", self.path.display(), stamp.volume, stamp.index).as_bytes())
    }

    pub fn program(&self, exe: &str) -> Reply<Open> {
        if !component(exe) || !exe.to_ascii_lowercase().ends_with(".exe") {
            return Err(DENIED.into());
        }
        open(&self.path.join(exe), false)
    }
}
