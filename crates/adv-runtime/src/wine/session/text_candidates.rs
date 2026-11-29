//! Local dependency candidates. Their offsets only propose what to verify.
use adv_cpu::memory::WriterCode;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Directory {
    pub root: PathBuf,
    entries: BTreeMap<u64, Vec<(u32, PathBuf)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    writer_offset: u32,
    reader_offset: u32,
    code_len: u32,
    fingerprint: u64,
}

const MAGIC: [u8; 4] = *b"TXC1";
const FILE_BYTES: usize = 24;

impl Candidate {
    fn key(code: &WriterCode) -> u64 {
        adv_nt::identity::fnv1a64(&code.bytes)
    }

    pub fn new(code: &WriterCode, reader: u32) -> Self {
        Self {
            writer_offset: code.writer - code.base,
            reader_offset: reader - code.base,
            code_len: code.bytes.len() as u32,
            fingerprint: Self::key(code),
        }
    }

    pub fn proposed_reader(self, code: &WriterCode) -> Option<u32> {
        if code.writer.checked_sub(code.base)? != self.writer_offset
            || self.reader_offset >= self.writer_offset
            || code.bytes.len() != self.code_len as usize
            || Self::key(code) != self.fingerprint
        {
            return None;
        }
        code.base.checked_add(self.reader_offset)
    }

    fn encode(self) -> [u8; FILE_BYTES] {
        let mut record = [0; FILE_BYTES];
        record[..4].copy_from_slice(&MAGIC);
        record[4..8].copy_from_slice(&self.writer_offset.to_le_bytes());
        record[8..12].copy_from_slice(&self.reader_offset.to_le_bytes());
        record[12..16].copy_from_slice(&self.code_len.to_le_bytes());
        record[16..24].copy_from_slice(&self.fingerprint.to_le_bytes());
        record
    }

    fn decode(record: &[u8; FILE_BYTES]) -> Option<Self> {
        if record[..4] != MAGIC {
            return None;
        }
        Some(Self {
            writer_offset: u32::from_le_bytes(record[4..8].try_into().unwrap()),
            reader_offset: u32::from_le_bytes(record[8..12].try_into().unwrap()),
            code_len: u32::from_le_bytes(record[12..16].try_into().unwrap()),
            fingerprint: u64::from_le_bytes(record[16..24].try_into().unwrap()),
        })
    }
}

impl Directory {
    pub fn new(prefix: &Path) -> Self {
        let root = prefix.join("hitode-text-candidates");
        let mut entries = BTreeMap::<u64, Vec<(u32, PathBuf)>>::new();
        for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some((image, writer)) = name.to_str().and_then(|name| name.split_once('-')) else {
                continue;
            };
            let (Ok(image), Ok(writer)) = (
                u64::from_str_radix(image, 16),
                u32::from_str_radix(writer, 16),
            ) else {
                continue;
            };
            entries
                .entry(image)
                .or_default()
                .push((writer, entry.path()));
        }
        for files in entries.values_mut() {
            files.sort_unstable_by_key(|(rva, _)| *rva);
            files.truncate(256);
        }
        Self { root, entries }
    }

    pub fn path(&self, image: u64, writer_rva: u32) -> PathBuf {
        self.root.join(format!("{image:016x}-{writer_rva:08x}"))
    }

    pub fn read(path: &Path) -> Option<Candidate> {
        let mut file = std::fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() != FILE_BYTES as u64 {
            return None;
        }
        let mut record = [0; FILE_BYTES];
        file.read_exact(&mut record).ok()?;
        Candidate::decode(&record)
    }

    pub fn save(path: &Path, candidate: Candidate) {
        write_record(path, &candidate.encode());
    }
}

pub(super) fn write_record(path: &Path, record: &[u8]) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap();
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{}-{serial}", std::process::id()));
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
    {
        Ok(file) => file,
        Err(_) => return,
    };
    if file.write_all(record).is_err() || std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(temporary);
    }
}

impl Directory {
    pub fn names_image(&self, image: u64) -> bool {
        self.entries.contains_key(&image)
    }

    /// Recipes in this user's cache for the named build.
    pub fn mapped(&self, image: u64) -> Vec<(u32, Candidate, PathBuf)> {
        self.entries
            .get(&image)
            .into_iter()
            .flatten()
            .filter_map(|(rva, path)| {
                let candidate = Self::read(path)?;
                Some((*rva, candidate, path.clone()))
            })
            .collect()
    }

    pub fn retire(path: &Path, old: Candidate) {
        if Self::read(path) == Some(old) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Candidate {
    pub fn span(self, writer_rva: u32, image_size: u32) -> Option<(u32, u32)> {
        let start = writer_rva.checked_sub(self.writer_offset)?;
        if self.code_len > 64 * 15
            || self.writer_offset >= self.code_len
            || self.code_len > image_size.checked_sub(start)?
        {
            return None;
        }
        Some((start, self.code_len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-14
    #[test]
    fn a_local_candidate_matches_relocated_code_and_rejects_changed_bytes() {
        let directory = Directory::new(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("text-candidates-{}", std::process::id())),
        );
        let path = directory.path(19, 16);
        let code = WriterCode {
            base: 10,
            writer: 15,
            bytes: vec![0xbe, 0, 0, 0, 0, 0x89, 7],
        };
        let candidate = Candidate::new(&code, 10);
        Directory::save(&path, candidate);
        let loaded = Directory::read(&path).unwrap();
        assert_eq!(loaded, candidate);

        let mut relocated = WriterCode {
            base: 30,
            writer: 35,
            ..code
        };
        assert_eq!(loaded.proposed_reader(&relocated), Some(30));
        relocated.bytes[0] = 0xbf;
        assert_eq!(loaded.proposed_reader(&relocated), None);
        std::fs::write(&path, [0; FILE_BYTES - 1]).unwrap();
        assert_eq!(Directory::read(&path), None);
        std::fs::remove_dir_all(directory.root).unwrap();
    }
}
