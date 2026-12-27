//! An existing directory as a repository. Each object is installed by rename.
//! One OS-owned lock per directory covers the comparison and replacement.
//! A crashed writer leaves no live lock and no partially published object.
use super::{
    Condition, ConditionalPut, MAX_BLOB_RESPONSE_BYTES, MAX_META_RESPONSE_BYTES, ObjectGet,
    RepositoryStore, valid_id,
};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::Dir;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Dir;
#[cfg(test)]
mod tests;

pub(crate) struct DirectoryStore {
    root: Dir,
    id: String,
}

pub(super) const LOCK: &str = ".hitode-write.lock";
const DEVICES: &str = "devices/";

pub(super) fn portable_id(id: &str) -> bool {
    if id.len() > 200 || !valid_id(id) {
        return false;
    }
    let upper = id.to_ascii_uppercase();
    !matches!(upper.as_str(), "CON" | "PRN" | "NUL" | "AUX")
        && !(upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit())
}

/// Allow only objects in the shared repository layout, including on Windows
/// where a device alias remains special even with a file extension.
pub(crate) fn validate_key(key: &str) -> Result<(), String> {
    let mut names = key.split('/');
    let valid = match (names.next(), names.next(), names.next(), names.next()) {
        (Some("repo.json"), None, None, None) => true,
        (Some("devices"), Some(id), Some("heads.json"), None) => portable_id(id),
        (Some("revs"), Some(file), None, None) => {
            file.strip_suffix(".json").is_some_and(portable_id)
        }
        (Some("blobs"), Some(prefix), Some(id), None) => {
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) && prefix == &id[..2]
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err("invalid repository object name".into())
    }
}

pub(super) fn object_limit(key: &str) -> usize {
    if key.starts_with("blobs/") {
        MAX_BLOB_RESPONSE_BYTES
    } else {
        MAX_META_RESPONSE_BYTES
    }
}

pub(super) fn tag(bytes: &[u8]) -> String {
    format!("\"{:x}\"", Sha256::digest(bytes))
}

pub(super) fn temporary() -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let id = u128::from_le_bytes(bytes);
    Ok(format!(".hitode-{id:032x}.tmp"))
}

fn error(e: io::Error) -> String {
    format!("repository directory: {e}")
}

fn optional<T>(result: io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(item) => Ok(Some(item)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(error(e)),
    }
}

fn read(file: File, limit: usize) -> Result<Vec<u8>, String> {
    if file.metadata().map_err(error)?.len() > limit as u64 {
        return Err("oversized repository object".into());
    }
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > limit {
        return Err("oversized repository object".into());
    }
    Ok(bytes)
}

impl DirectoryStore {
    pub(crate) fn new(root: &Path, transport_id: &str) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err("choose an absolute repository directory".into());
        }
        Ok(Self {
            root: Dir::open(root).map_err(error)?,
            id: transport_id.to_owned(),
        })
    }

    fn parent<'a>(&self, key: &'a str, create: bool) -> Result<Option<(Dir, &'a str)>, String> {
        validate_key(key)?;
        let mut dir = self.root.clone();
        let mut parts = key.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                return Ok(Some((dir, part)));
            }
            match optional(dir.child(part, create))? {
                Some(child) => dir = child,
                None if !create => return Ok(None),
                None => return Err("repository directory went away".into()),
            }
        }
        unreachable!("validated object key")
    }

    fn object(&self, key: &str) -> Result<Option<File>, String> {
        let Some((parent, name)) = self.parent(key, false)? else {
            return Ok(None);
        };
        optional(parent.read(name))
    }

    fn commit(
        &self,
        key: &str,
        bytes: &[u8],
        condition: Option<Condition<'_>>,
    ) -> Result<ConditionalPut, String> {
        let (dir, name) = self
            .parent(key, true)?
            .ok_or("missing repository directory")?;
        let temp = temporary()?;
        let mut output = dir.create(&temp).map_err(error)?;
        let result = (|| {
            output
                .write_all(bytes)
                .and_then(|()| output.sync_all())
                .map_err(error)?;
            drop(output);
            // Keep the OS lock across the read, comparison and atomic rename.
            let _lock = dir.lock(LOCK).map_err(error)?;
            let current = optional(dir.read(name))?;
            match condition {
                Some(Condition::Absent) if current.is_some() => {
                    return Ok(ConditionalPut::PreconditionFailed);
                }
                Some(Condition::Tag(expected)) => {
                    let Some(file) = current else {
                        return Ok(ConditionalPut::PreconditionFailed);
                    };
                    if tag(&read(file, object_limit(key))?) != expected {
                        return Ok(ConditionalPut::PreconditionFailed);
                    }
                }
                _ => drop(current),
            }
            dir.replace(&temp, name).map_err(error)?;
            Ok(ConditionalPut::Written(Some(tag(bytes))))
        })();
        if !matches!(result, Ok(ConditionalPut::Written(_))) {
            dir.discard(&temp);
        }
        result
    }
}

impl RepositoryStore for DirectoryStore {
    fn transport_id(&self) -> &str {
        &self.id
    }

    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String> {
        let Some(file) = self.object(key)? else {
            return Ok(ObjectGet::NotFound);
        };
        let bytes = read(file, max_bytes)?;
        let etag = tag(&bytes);
        if if_none_match == Some(&etag) {
            Ok(ObjectGet::NotModified)
        } else {
            Ok(ObjectGet::Found {
                bytes,
                etag: Some(etag),
            })
        }
    }

    fn put(&self, key: &str, bytes: &[u8], _: &str) -> Result<Option<String>, String> {
        match self.commit(key, bytes, None)? {
            ConditionalPut::Written(etag) => Ok(etag),
            _ => Err("repository write did not commit".into()),
        }
    }

    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        _: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        self.commit(key, bytes, Some(condition))
    }

    fn exists(&self, key: &str) -> Result<bool, String> {
        self.object(key).map(|f| f.is_some())
    }

    fn list_child_dirs(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix != DEVICES {
            return Err("invalid repository listing".into());
        }
        let Some(dir) = optional(self.root.child("devices", false))? else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::new();
        for id in dir.names().map_err(error)? {
            if portable_id(&id) && self.exists(&format!("devices/{id}/heads.json"))? {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    fn probe_auth_readonly(&self) -> Result<(), String> {
        self.root.check().map_err(error)
    }
}
