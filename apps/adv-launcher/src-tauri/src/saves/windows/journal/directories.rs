//! One outstanding ReadDirectoryChangesW per known folder. The worker owns
//! every buffer until cancellation has finished, including failed launches.
use super::*;
use std::fs::OpenOptions;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{IO::*, Threading::WaitForMultipleObjects},
};

struct Watch {
    folder: fs::File,
    anchor: Anchor,
    prefix: String,
    buffer: Box<[u32]>,
    operation: Box<OVERLAPPED>,
    pending: bool,
}

impl Watch {
    fn open((anchor, prefix, root): (Anchor, String, PathBuf)) -> io::Result<Self> {
        if reparse(&root.symlink_metadata()?) {
            return Err(io::Error::other("redirected watch"));
        }
        let folder = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)?;
        let mut watch = Self {
            folder,
            anchor,
            prefix,
            buffer: vec![0; 16384].into_boxed_slice(),
            operation: Box::default(),
            pending: false,
        };
        watch.arm()?;
        Ok(watch)
    }
    fn arm(&mut self) -> io::Result<()> {
        *self.operation = OVERLAPPED::default();
        // SAFETY: both allocations are aligned, stable and owned until
        // GetOverlappedResult returns. Only one request uses this handle.
        self.pending = unsafe {
            ReadDirectoryChangesW(
                self.folder.as_raw_handle(),
                self.buffer.as_mut_ptr().cast(),
                size_of_val(&*self.buffer) as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                std::ptr::null_mut(),
                &mut *self.operation,
                None,
            )
        } != 0;
        if !self.pending {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn collect(&mut self, log: &mut Evidence) -> bool {
        let mut count = 0;
        // SAFETY: only called on a signalled handle with a pending operation.
        let ok = unsafe {
            GetOverlappedResult(self.folder.as_raw_handle(), &*self.operation, &mut count, 1)
        };
        self.pending = false;
        if ok == 0 || count == 0 || count as usize > size_of_val(&*self.buffer) {
            log.coverage = Coverage::Incomplete;
            return ok != 0;
        }
        // SAFETY: completion initialized the first count bytes, checked above.
        let mut data = unsafe {
            std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), count as usize)
        };
        while data.len() >= 12 {
            let word = |at| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
            let next = word(0) as usize;
            let len = word(8) as usize;
            let Some(name) = data.get(12..12 + len) else {
                return false;
            };
            if matches!(
                word(4),
                FILE_ACTION_ADDED | FILE_ACTION_MODIFIED | FILE_ACTION_RENAMED_NEW_NAME
            ) && len.is_multiple_of(2)
            {
                let name: Vec<_> = name
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                if let Ok(name) = String::from_utf16(&name) {
                    let name = name.replace('\\', "/");
                    let rel = if self.prefix.is_empty() {
                        name
                    } else {
                        format!("{}/{name}", self.prefix)
                    };
                    log.add(self.anchor, rel, false);
                }
            }
            if next == 0 {
                return true;
            }
            if next < 12 + len || next > data.len() {
                return false;
            }
            data = &data[next..];
        }
        false
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: cancellation can race completion. Drain either result
            // while the I/O buffer, OVERLAPPED and directory are still live.
            unsafe {
                let mut count = 0;
                CancelIoEx(self.folder.as_raw_handle(), &*self.operation);
                GetOverlappedResult(self.folder.as_raw_handle(), &*self.operation, &mut count, 1);
            }
        }
    }
}

pub(super) fn observe(
    roots: Vec<(Anchor, String, PathBuf)>,
    ready: mpsc::SyncSender<()>,
    stopped: mpsc::Receiver<()>,
) -> Evidence {
    let mut log = Evidence::default();
    let count = roots.len();
    let mut watches: Vec<_> = roots
        .into_iter()
        .filter_map(|root| Watch::open(root).ok())
        .collect();
    if watches.len() != count {
        log.coverage = Coverage::Incomplete
    }
    let _ = ready.send(());
    let mut drain = None;
    while !watches.is_empty() {
        let handles: Vec<_> = watches.iter().map(|w| w.folder.as_raw_handle()).collect();
        // SAFETY: handles come from live, distinct directories in watches.
        let result = unsafe {
            WaitForMultipleObjects(
                handles.len() as u32,
                handles.as_ptr(),
                0,
                if drain.is_some() { 15 } else { 125 },
            )
        };
        if result == WAIT_TIMEOUT {
            if drain.is_some() {
                break;
            }
        } else if let Some(watch) = watches.get_mut(result as usize) {
            if !watch.collect(&mut log) || watch.arm().is_err() {
                log.coverage = Coverage::Incomplete;
                watches.swap_remove(result as usize);
            }
        } else {
            log.coverage = Coverage::Incomplete;
            break;
        }
        if stopped.try_recv() != Err(mpsc::TryRecvError::Empty)
            && drain
                .get_or_insert_with(std::time::Instant::now)
                .elapsed()
                .as_millis()
                >= 200
        {
            log.coverage = Coverage::Incomplete;
            break;
        }
    }
    log
}
