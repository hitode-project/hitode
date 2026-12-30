//! Repeated attribute queries by name are answered from memory. The server
//! counts its host calls that create, remove or rename names; global metadata
//! or namespace mutations start a new revision on this execution owner, while
//! regular `NtWriteFile` writes record file-identity invalidations so unrelated
//! cached probes survive across the process family (WINE-SYS-14).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::status::Status;

/// Maximum per-file invalidation records retained before a lagging process
/// falls back to a full cache clear.
const MAX_FILE_EVENTS: usize = 256;

thread_local! {
    static REVISION: Cell<u64> = const { Cell::new(0) };
    static FILE_REVISION: Cell<u64> = const { Cell::new(0) };
    static FILE_EVENTS: RefCell<VecDeque<(u64, u64, u64)>> = const { RefCell::new(VecDeque::new()) };
}

fn bump() {
    REVISION.set(REVISION.get().wrapping_add(1));
}

pub(crate) fn invalidate_all() {
    bump();
}

/// Invalidate cached probes matching regular file `(dev, ino)` across every
/// process on this execution owner without wiping unrelated asset probes.
pub(crate) fn invalidate_file(dev: u64, ino: u64) {
    let seq = FILE_REVISION.get().wrapping_add(1);
    FILE_REVISION.set(seq);
    FILE_EVENTS.with(|events| {
        let mut events = events.borrow_mut();
        if events.len() >= MAX_FILE_EVENTS {
            events.pop_front();
        }
        events.push_back((seq, dev, ino));
    });
}

pub(crate) fn invalidate_syscall(name: &str) {
    if matches!(
        name,
        "NtDeleteFile"
            | "NtWriteFileGather"
            | "NtSetInformationFile"
            | "NtSetEaFile"
            | "NtSetVolumeInformationFile"
            | "NtFsControlFile"
            | "NtDeviceIoControlFile"
            | "NtFlushBuffersFile"
            | "NtFlushBuffersFileEx"
            | "NtFlushVirtualMemory"
            | "NtUnmapViewOfSection"
            | "NtUnmapViewOfSectionEx"
            | "NtCreateSymbolicLinkObject"
            | "NtMakeTemporaryObject"
    ) {
        bump();
    }
}

pub(crate) fn invalidate_request(number: i32) {
    use crate::protocol::{
        CreateMappingRequest, CreateSymlinkRequest, FlushRequest, Request, SetFdDispInfoRequest,
        SetFdEofInfoRequest, SetFdNameInfoRequest, UnmapViewRequest,
    };
    if matches!(
        number,
        CreateMappingRequest::NUMBER
            | UnmapViewRequest::NUMBER
            | FlushRequest::NUMBER
            | SetFdDispInfoRequest::NUMBER
            | SetFdNameInfoRequest::NUMBER
            | SetFdEofInfoRequest::NUMBER
            | CreateSymlinkRequest::NUMBER
    ) {
        bump();
    }
}

/// Names one process keeps; a fuller cache starts over.
const NAMES: usize = 16384;

/// An NT name as a query gave it: root handle, object attributes and name.
pub(crate) type Key = (u32, u32, Vec<u16>);
pub(crate) type Found = Result<(PathBuf, Metadata, Metadata), Status>;

/// The revision a probe starts in; its result is kept only if nothing changed.
pub(crate) type Revision = (u64, u64, u64);

pub(crate) fn revision() -> Revision {
    (
        REVISION.get(),
        adv_wineserver::names_revision(),
        FILE_REVISION.get(),
    )
}

#[derive(Default)]
pub(crate) struct Probes {
    revision: (u64, u64),
    file_revision: u64,
    names: HashMap<Key, Found>,
    by_file: HashMap<(u64, u64), Vec<Key>>,
}

impl Probes {
    fn index_file(&mut self, id: (u64, u64), key: &Key) {
        let entry = self.by_file.entry(id).or_default();
        if !entry.contains(key) {
            entry.push(key.clone());
        }
    }

    fn sync_with(&mut self, names_rev: u64) {
        let global = (REVISION.get(), names_rev);
        if self.revision != global {
            self.names.clear();
            self.by_file.clear();
            self.revision = global;
            self.file_revision = FILE_REVISION.get();
            return;
        }
        let current_file = FILE_REVISION.get();
        if self.file_revision == current_file {
            return;
        }
        let delta = current_file.wrapping_sub(self.file_revision) as usize;
        let overflowed = FILE_EVENTS.with(|events| {
            let events = events.borrow();
            if delta > events.len() {
                return true;
            }
            for &(seq, dev, ino) in events.iter().rev().take(delta) {
                if seq.wrapping_sub(self.file_revision) == 0 {
                    break;
                }
                if let Some(keys) = self.by_file.remove(&(dev, ino)) {
                    for key in keys {
                        self.names.remove(&key);
                    }
                }
            }
            false
        });
        if overflowed {
            self.names.clear();
            self.by_file.clear();
        }
        self.file_revision = current_file;
    }

    pub(crate) fn get(&mut self, key: &Key) -> Option<Found> {
        self.get_at(key, adv_wineserver::names_revision())
    }

    fn get_at(&mut self, key: &Key, names_rev: u64) -> Option<Found> {
        self.sync_with(names_rev);
        self.names.get(key).cloned()
    }

    pub(crate) fn insert(&mut self, since: Revision, key: Key, found: Found) {
        self.insert_at(since, key, found, adv_wineserver::names_revision());
    }

    fn insert_at(&mut self, since: Revision, key: Key, found: Found, names_rev: u64) {
        self.sync_with(names_rev);
        if self.revision != (since.0, since.1) || self.file_revision != since.2 {
            return;
        }
        if self.names.len() == NAMES {
            self.names.clear();
            self.by_file.clear();
        }
        if let Ok((_, ref link, ref target)) = found {
            let target_id = (target.dev(), target.ino());
            let link_id = (link.dev(), link.ino());
            self.index_file(target_id, &key);
            if link_id != target_id {
                self.index_file(link_id, &key);
            }
        }
        self.names.insert(key, found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        CloseHandleRequest, CreateFileRequest, GetFileInfoRequest, Request, SetFdDispInfoRequest,
    };

    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    unsafe extern "C" {
        fn hitode_rmdir(path: *const std::ffi::c_char) -> std::ffi::c_int;
    }

    // spec: WINE-SYS-14
    #[test]
    fn probes_last_until_a_mutation() {
        let mut probes = Probes::default();
        let key = (0, 0x40, "\\??\\C:\\a".encode_utf16().collect::<Vec<_>>());
        probes.insert(revision(), key.clone(), Err(0xc000_0034));
        assert_eq!(
            probes.get(&key).map(|found| found.err()),
            Some(Some(0xc000_0034))
        );
        // Opening and closing names, as existence checks do, keeps them.
        for name in [
            "NtQueryAttributesFile",
            "NtCreateFile",
            "NtOpenFile",
            "NtClose",
        ] {
            invalidate_syscall(name);
        }
        for number in [
            GetFileInfoRequest::NUMBER,
            CreateFileRequest::NUMBER,
            CloseHandleRequest::NUMBER,
        ] {
            invalidate_request(number);
        }
        assert!(probes.get(&key).is_some());
        invalidate_syscall("NtSetInformationFile");
        assert!(probes.get(&key).is_none());
        probes.insert(revision(), key.clone(), Err(0xc000_0034));
        invalidate_request(SetFdDispInfoRequest::NUMBER);
        assert!(probes.get(&key).is_none());
        // The embedded server's own removal of a name, such as a delete on close.
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        {
            probes.insert(revision(), key.clone(), Err(0xc000_0034));
            unsafe { hitode_rmdir(c"/nonexistent-adv-probe".as_ptr()) };
            assert!(probes.get(&key).is_none());
        }
        // A probe that a mutation overtook is not kept.
        let since = revision();
        invalidate_syscall("NtDeleteFile");
        probes.insert(since, key.clone(), Err(0xc000_0034));
        assert!(probes.get(&key).is_none());
        // Other tests may end the shared server revision meanwhile; either
        // way the cache never exceeds its capacity.
        for index in 0..=NAMES as u16 {
            probes.insert(revision(), (0, 0, vec![index]), Err(0));
        }
        assert!(probes.names.len() < NAMES);
    }

    // spec: WINE-SYS-14
    #[test]
    fn regular_file_write_invalidates_matching_file_without_wiping_unrelated_probes() {
        let dir = std::env::temp_dir().join(format!("adv-nt-probes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path_a = dir.join("save.dat");
        let path_b = dir.join("asset.pak");
        std::fs::write(&path_a, b"initial").unwrap();
        std::fs::write(&path_b, b"readonly").unwrap();
        let meta_a = std::fs::metadata(&path_a).unwrap();
        let meta_b = std::fs::metadata(&path_b).unwrap();

        let key_a1 = (0, 0x40, "\\??\\C:\\save.dat".encode_utf16().collect());
        let key_a2 = (0, 0x40, "\\??\\C:\\SAVE.DAT".encode_utf16().collect());
        let key_b = (0, 0x40, "\\??\\C:\\asset.pak".encode_utf16().collect());
        let key_missing = (0, 0x40, "\\??\\C:\\missing.pak".encode_utf16().collect());

        let mut proc1 = Probes::default();
        let mut proc2 = Probes::default();
        // Pin the process-global wineserver names revision so concurrent tests
        // mutating the filesystem cannot wipe these caches mid-assertion.
        const NAMES_REV: u64 = 0;
        let rev = (REVISION.get(), NAMES_REV, FILE_REVISION.get());
        for probes in [&mut proc1, &mut proc2] {
            probes.insert_at(
                rev,
                key_a1.clone(),
                Ok((path_a.clone(), meta_a.clone(), meta_a.clone())),
                NAMES_REV,
            );
            probes.insert_at(
                rev,
                key_a2.clone(),
                Ok((path_a.clone(), meta_a.clone(), meta_a.clone())),
                NAMES_REV,
            );
            probes.insert_at(
                rev,
                key_b.clone(),
                Ok((path_b.clone(), meta_b.clone(), meta_b.clone())),
                NAMES_REV,
            );
            probes.insert_at(rev, key_missing.clone(), Err(0xc000_0034), NAMES_REV);
        }

        // Writing file A invalidates every spelling of file A in both processes,
        // while preserving unrelated file B and missing-file probes.
        invalidate_file(meta_a.dev(), meta_a.ino());
        for probes in [&mut proc1, &mut proc2] {
            assert!(probes.get_at(&key_a1, NAMES_REV).is_none());
            assert!(probes.get_at(&key_a2, NAMES_REV).is_none());
            assert!(probes.get_at(&key_b, NAMES_REV).is_some());
            assert!(probes.get_at(&key_missing, NAMES_REV).is_some());
        }

        // A probe overtaken by a scoped file write is not kept.
        let since = (REVISION.get(), NAMES_REV, FILE_REVISION.get());
        invalidate_file(meta_b.dev(), meta_b.ino());
        proc1.insert_at(
            since,
            key_b.clone(),
            Ok((path_b.clone(), meta_b.clone(), meta_b.clone())),
            NAMES_REV,
        );
        assert!(proc1.get_at(&key_b, NAMES_REV).is_none());

        // A global wineserver names revision bump still clears all remaining probes.
        assert!(proc2.get_at(&key_missing, NAMES_REV + 1).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
