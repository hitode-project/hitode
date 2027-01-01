//! What an installation consists of and where its contents come from: the
//! archive compiled into the player, or the one of a downloaded Win64 layer.
use super::{MIB, digest, invalid};
use crate::redist::archive;
use crate::redist::components::{X64_LAYER, X64_MANIFEST, X64_SCHEMA, hex, on_the_way};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

/// The manifest and the folders, compressed.
const MAX_HEAD_BYTES: u64 = 4 * MIB;
const MAX_MANIFEST_BYTES: u64 = 8 * MIB;
const MAX_FILES: usize = 8000;
const MAX_BYTES: u64 = 600 * MIB;
/// The bundled half next to a Win64 layer.
const ROOMY: (u64, u64) = (192 * MIB, 176 * MIB);
/// A tar header and the unit that a member's contents fill up.
const TAR_BLOCK: usize = 512;

pub(super) struct Entry {
    pub name: String,
    pub len: usize,
    pub hash: [u8; 32],
    /// Unpacked at once: a host may read it without asking for it first.
    pub pinned: bool,
    pub deps: Vec<usize>,
}

/// A stream that decodes on its own.
pub(super) struct Block {
    pub start: usize,
    pub len: usize,
    pub hash: [u8; 32],
    pub files: Vec<usize>,
}

mod bundled {
    pub struct Entry {
        pub name: &'static str,
        pub len: usize,
        pub hash: [u8; 32],
        pub pinned: bool,
        pub deps: &'static [usize],
    }

    pub struct Block {
        pub start: usize,
        pub len: usize,
        pub hash: [u8; 32],
        pub files: &'static [usize],
    }

    // Public within this file, whatever the build script writes.
    include!(concat!(env!("OUT_DIR"), "/wine.rs"));

    pub const PARTS: (&[&str], &[Entry], &[Block], &str) = (DIRS, FILES, BLOCKS, ID);
    #[cfg(not(target_os = "android"))]
    pub const PACKED: &[u8] = ARCHIVE;
}

pub(super) const BUNDLED_ID: &str = bundled::PARTS.3;

pub(super) fn has_bundled() -> bool {
    !bundled::PARTS.1.is_empty()
}

/// The build already requires the i386 loader. The other loader identifies
/// a unified distribution even before the first session unpacks it.
pub(crate) fn bundled_win64() -> bool {
    bundled::PARTS
        .1
        .iter()
        .any(|file| file.name == "lib/wine/x86_64-windows/ntdll.dll")
}

enum Source {
    Bundled,
    /// Tar members, from this offset on.
    Layer(File, u64),
}

pub(crate) struct Image {
    pub(super) id: String,
    pub(super) dirs: Vec<String>,
    pub(super) files: Vec<Entry>,
    pub(super) blocks: Vec<Block>,
    /// The folder of the modules that may be deferred, with a slash.
    modules: &'static str,
    /// Reclaim files of earlier sessions above the first size, down to the
    /// second.
    pub(super) budget: (u64, u64),
    source: Source,
}

/// The compressed blocks while they are being read.
pub(super) enum Packed<'a> {
    Memory(&'a [u8]),
    File(&'a File, u64),
}

impl Packed<'_> {
    fn len(&self) -> io::Result<u64> {
        match self {
            Self::Memory(bytes) => Ok(bytes.len() as u64),
            Self::File(file, base) => file
                .metadata()?
                .len()
                .checked_sub(*base)
                .ok_or_else(|| invalid("short Wine archive")),
        }
    }

    /// The compressed bytes of `block`, which match its digest.
    pub(super) fn block(&self, block: &Block) -> io::Result<Cow<'_, [u8]>> {
        let bytes = match self {
            Self::Memory(bytes) => Cow::Borrowed(
                bytes
                    .get(block.start..block.start + block.len)
                    .ok_or_else(|| invalid("short Wine archive"))?,
            ),
            Self::File(file, base) => {
                let mut bytes = vec![0; block.len];
                file.read_exact_at(&mut bytes, base + block.start as u64)?;
                Cow::Owned(bytes)
            }
        };
        if digest(&bytes) != block.hash {
            return Err(invalid("damaged Wine block"));
        }
        Ok(bytes)
    }
}

impl Image {
    /// Whether `path` is listed in the image as eagerly unpacked.
    pub fn is_pinned(&self, path: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.name == path && file.pinned)
    }

    /// All file paths listed in this image's manifest.
    pub fn file_paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|file| file.name.as_str())
    }

    /// `roomy`: the player also has the Win64 layer, whose programs use both
    /// halves of Wine and have room for more of either.
    pub(super) fn bundled(roomy: bool) -> io::Result<Self> {
        let (dirs, files, blocks, id) = bundled::PARTS;
        if files.is_empty() || blocks.is_empty() {
            return Err(invalid("Wine runtime is missing from this player build"));
        }
        Ok(Self {
            id: id.to_owned(),
            dirs: dirs.iter().map(|&dir| dir.to_owned()).collect(),
            files: files
                .iter()
                .map(|f| Entry {
                    name: f.name.to_owned(),
                    len: f.len,
                    hash: f.hash,
                    pinned: f.pinned,
                    deps: f.deps.to_vec(),
                })
                .collect(),
            blocks: blocks
                .iter()
                .map(|b| Block {
                    start: b.start,
                    len: b.len,
                    hash: b.hash,
                    files: b.files.to_vec(),
                })
                .collect(),
            modules: "lib/wine/i386-windows/",
            budget: if roomy { ROOMY } else { (80 * MIB, 70 * MIB) },
            source: Source::Bundled,
        })
    }

    /// The lowercase name of a file that may be deferred.
    pub(super) fn module(&self, id: usize) -> Option<String> {
        let name = self.files[id].name.strip_prefix(self.modules)?;
        Some(name.to_ascii_lowercase())
    }

    /// Whether a new installation decodes every block. A layer's blocks only
    /// match their digests then: its archive already matched its own, and each
    /// file still has to match before anything can read it.
    pub(super) fn decodes_all(&self) -> bool {
        matches!(self.source, Source::Bundled)
    }

    /// What an entry has before its contents in a block, and after them.
    pub(super) fn frame(&self, entry: &Entry) -> (usize, usize) {
        match self.source {
            Source::Bundled => (0, 0),
            Source::Layer(..) => (TAR_BLOCK, entry.len.next_multiple_of(TAR_BLOCK) - entry.len),
        }
    }

    /// The zeros after the last member.
    pub(super) fn trailer(&self) -> usize {
        match self.source {
            Source::Bundled => 0,
            Source::Layer(..) => 2 * TAR_BLOCK,
        }
    }

    pub(super) fn packed<T>(
        &self,
        read: impl FnOnce(Packed<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        match &self.source {
            #[cfg(target_os = "android")]
            Source::Bundled => adv_shell::android_asset::with_bytes(c"wine.xz", |bytes| {
                read(Packed::Memory(bytes))
            })?,
            #[cfg(not(target_os = "android"))]
            Source::Bundled => read(Packed::Memory(bundled::PACKED)),
            Source::Layer(file, base) => read(Packed::File(file, *base)),
        }
    }

    pub(super) fn check_size(&self, packed: &Packed<'_>) -> io::Result<()> {
        let end = self.blocks.last().map(|b| (b.start + b.len) as u64);
        if end != Some(packed.len()?) {
            return Err(invalid("wrong Wine archive size"));
        }
        Ok(())
    }

    /// The Win64 layer in `archive`, a tar file whose first stream lists what
    /// the others hold, with the text of that manifest.
    pub(crate) fn layer(archive: File) -> io::Result<(Self, Manifest, Vec<u8>)> {
        let size = archive.metadata()?.len();
        let mut head = vec![0; size.min(MAX_HEAD_BYTES) as usize];
        archive.read_exact_at(&mut head, 0)?;
        let mut rest = &head[..];
        let text = archive::first(&mut rest, X64_MANIFEST, MAX_MANIFEST_BYTES)?;
        let base = (head.len() - rest.len()) as u64;
        let mut manifest: Manifest =
            serde_json::from_slice(&text).map_err(|_| invalid("the manifest is damaged"))?;
        manifest.check().map_err(|e| invalid(&e))?;
        let hash = |text: &str| unhex(text).ok_or_else(|| invalid("the manifest is damaged"));
        let pinned: u64 = manifest
            .files
            .iter()
            .filter(|f| f.pinned)
            .map(|f| f.bytes.next_multiple_of(4096) as u64)
            .sum();
        let image = Self {
            id: hex(&digest(&text)),
            dirs: std::mem::take(&mut manifest.folders),
            files: std::mem::take(&mut manifest.files)
                .into_iter()
                .map(|f| {
                    Ok(Entry {
                        hash: hash(&f.sha256)?,
                        name: f.path,
                        len: f.bytes,
                        pinned: f.pinned,
                        deps: f.deps,
                    })
                })
                .collect::<io::Result<_>>()?,
            blocks: std::mem::take(&mut manifest.blocks)
                .into_iter()
                .map(|b| {
                    Ok(Block {
                        hash: hash(&b.sha256)?,
                        start: b.start,
                        len: b.bytes,
                        files: b.files,
                    })
                })
                .collect::<io::Result<_>>()?,
            modules: MODULES,
            budget: (pinned + 128 * MIB, pinned + 112 * MIB),
            source: Source::Layer(archive, base),
        };
        image.packed(|packed| image.check_size(&packed))?;
        Ok((image, manifest, text))
    }
}

const MODULES: &str = "lib/wine/x86_64-windows/";

/// `share/hitode/wine-x64.json`; the lists move into the [`Image`].
#[derive(Deserialize)]
pub(crate) struct Manifest {
    pub schema: u32,
    pub component: String,
    pub wine: String,
    folders: Vec<String>,
    files: Vec<ManifestFile>,
    blocks: Vec<ManifestBlock>,
}

#[derive(Deserialize)]
struct ManifestFile {
    path: String,
    sha256: String,
    bytes: usize,
    pinned: bool,
    deps: Vec<usize>,
}

#[derive(Deserialize)]
struct ManifestBlock {
    start: usize,
    bytes: usize,
    sha256: String,
    files: Vec<usize>,
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for (byte, digits) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    }
    Some(hash)
}

impl Manifest {
    /// Checks everything that later code relies on. An archive the player
    /// picked says all this itself.
    fn check(&self) -> Result<(), String> {
        if self.schema != X64_SCHEMA || self.component != "wine-x64" {
            return Err("it is not a wine-x64 component this version knows".into());
        }
        let damaged = |what: &str| Err(format!("the manifest lists {what}"));
        if self.files.len() + self.folders.len() > MAX_FILES {
            return damaged("too many files");
        }
        let plain = |path: &str| matches!(archive::relative(path), Ok(Some(same)) if same == path);
        let mut names = HashSet::new();
        for folder in &self.folders {
            if !plain(folder) || !X64_LAYER.iter().any(|layer| on_the_way(folder, layer)) {
                return damaged(&format!("a folder of something else: {folder:?}"));
            }
            if !names.insert(folder.to_ascii_lowercase()) {
                return damaged(&format!("{folder:?} twice"));
            }
        }
        let mut total = 0u64;
        for file in &self.files {
            let path = &file.path;
            let layered = X64_LAYER
                .iter()
                .any(|layer| path.strip_prefix(layer).is_some_and(|p| p.starts_with('/')));
            if !plain(path) || !layered {
                return damaged(&format!("files of something else: {path:?}"));
            }
            if !names.insert(path.to_ascii_lowercase()) {
                return damaged(&format!("{path:?} twice"));
            }
            // Only opens of modules go through the player.
            if !file.pinned && !path.starts_with(MODULES) {
                return damaged(&format!("{path:?} as deferred"));
            }
            if file.deps.iter().any(|&id| id >= self.files.len()) {
                return damaged("an unknown dependency");
            }
            total = total.saturating_add(file.bytes as u64);
        }
        if total > MAX_BYTES {
            return damaged("more than expected");
        }
        let mut found = vec![false; self.files.len()];
        let mut end = 0usize;
        for block in &self.blocks {
            if block.start != end || block.files.is_empty() {
                return damaged("a damaged block");
            }
            end = match end.checked_add(block.bytes) {
                Some(end) => end,
                None => return damaged("a damaged block"),
            };
            for &id in &block.files {
                if found.get(id) != Some(&false) {
                    return damaged("a file in no block or in two");
                }
                found[id] = true;
            }
        }
        if found.contains(&false) {
            return damaged("a file in no block or in two");
        }
        Ok(())
    }
}
