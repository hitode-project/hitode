//! A bounded record of regular file reads and their guest destinations.

use std::{cell::RefCell, collections::VecDeque, fs::File, os::fd::BorrowedFd, rc::Rc, sync::Arc};

use crate::server::HandleFd;

#[derive(Clone)]
pub struct ReadSource {
    pub file: Arc<File>,
    pub offset: u64,
}

struct ReadRange {
    source: ReadSource,
    length: u32,
    destination: u64,
}

/// Clones share one record.
#[derive(Clone, Default)]
pub struct RecentReads(Rc<RefCell<VecDeque<ReadRange>>>);

impl RecentReads {
    /// An owned descriptor for the file, shared while a record retains it.
    pub(crate) fn source(fd: &HandleFd) -> Option<Arc<File>> {
        let cached = fd.file.as_ref().map(|file| &file.read_source);
        cached.and_then(|file| file.borrow().upgrade()).or_else(|| {
            // SAFETY: the server descriptor is live for this call.
            let fd = unsafe { BorrowedFd::borrow_raw(fd.fd) };
            let file = Arc::new(File::from(fd.try_clone_to_owned().ok()?));
            if let Some(cached) = cached {
                *cached.borrow_mut() = Arc::downgrade(&file);
            }
            Some(file)
        })
    }

    /// Record bytes that a guest read copied from `offset`.
    pub fn record(&self, file: Arc<File>, destination: u64, offset: u64, length: u32) {
        let mut reads = self.0.borrow_mut();
        if reads.len() == 16 {
            reads.pop_front();
        }
        reads.push_back(ReadRange {
            source: ReadSource { file, offset },
            destination,
            length,
        });
    }

    pub fn direct(&self, address: u64, length: u32) -> Option<ReadSource> {
        self.0.borrow().iter().rev().find_map(|read| {
            let delta = address.checked_sub(read.destination)?;
            (delta.checked_add(length.into())? <= read.length.into()).then(|| ReadSource {
                file: Arc::clone(&read.source.file),
                offset: read.source.offset + delta,
            })
        })
    }

    /// Source ranges, latest first.
    pub fn ranges(&self) -> Vec<(ReadSource, u32)> {
        self.0
            .borrow()
            .iter()
            .rev()
            .map(|read| (read.source.clone(), read.length))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: CODEC-CALL-3
    #[test]
    fn finds_the_file_range_for_a_direct_read() {
        let file =
            Arc::new(File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap());
        let reads = RecentReads::default();
        for base in [1000, 1 << 33] {
            reads.record(Arc::clone(&file), base, 600, 80);
            let direct = reads.direct(base + 20, 60).unwrap();
            assert_eq!(direct.offset, 620);
            assert!(Arc::ptr_eq(&direct.file, &file));
            assert!(reads.direct(base + 20, 61).is_none());
            assert!(reads.direct(base + 100, 60).is_none());
        }
    }
}
