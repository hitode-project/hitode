//! A repository blob only counts after CAS verification. Blob objects use
//! create or compare-and-repair, never an unconditional replacement.
use super::*;
use crate::save_sets::CasStore;

const MEDIA: &str = "application/octet-stream";

enum Replica {
    Missing,
    Damaged(Option<String>),
    Verified(Vec<u8>),
    Unchanged,
}

impl RepositoryTransport {
    fn decode_blob(&self, sha: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
        let encoded = match self.current_cipher() {
            Some(c) => c.decrypt_object(&c.blob_key, &format!("blob:{sha}"), &bytes)?,
            None => bytes,
        };
        CasStore::verify_encoded_blob(sha, &encoded)?;
        Ok(encoded)
    }

    fn replica(&self, sha: &str, probe: bool) -> Result<Replica, String> {
        let key = self.blob_key(sha)?;
        let validator = self.validator(&key);
        let known = if probe { validator.known() } else { None };
        let object = self
            .store
            .get(&key, known.as_deref(), MAX_BLOB_RESPONSE_BYTES)?;
        let ObjectGet::Found { bytes, etag } = object else {
            return match object {
                ObjectGet::NotFound => Ok(Replica::Missing),
                ObjectGet::NotModified if known.is_some() => Ok(Replica::Unchanged),
                _ => Err("unexpected repository blob response".into()),
            };
        };
        let tag = etag.filter(|s| strong_tag(s));
        let Ok(encoded) = self.decode_blob(sha, bytes) else {
            validator.remember(None);
            return Ok(Replica::Damaged(tag));
        };
        validator.remember(tag);
        Ok(Replica::Verified(encoded))
    }

    pub(super) fn present(&self, sha: &str) -> Result<bool, String> {
        Ok(matches!(
            self.replica(sha, true)?,
            Replica::Verified(_) | Replica::Unchanged
        ))
    }

    pub(super) fn read_blob(&self, sha: &str) -> Result<Vec<u8>, String> {
        match self.replica(sha, false)? {
            Replica::Verified(bytes) => Ok(bytes),
            Replica::Missing => Err(format!("missing remote blob {sha}")),
            _ => Err(format!("damaged remote blob {sha}")),
        }
    }

    pub(super) fn publish_blob(&self, sha: &str, encoded: &[u8]) -> Result<(), String> {
        let key = self.blob_key(sha)?;
        CasStore::verify_encoded_blob(sha, encoded)?;
        let encrypted;
        let body = if let Some(c) = self.current_cipher() {
            encrypted = c.encrypt_object(&c.blob_key, &format!("blob:{sha}"), encoded)?;
            encrypted.as_slice()
        } else {
            encoded
        };
        match self.store.put_if(&key, body, MEDIA, Condition::Absent)? {
            ConditionalPut::Written(tag) => {
                self.validator(&key).remember(tag);
                return Ok(());
            }
            ConditionalPut::PreconditionFailed | ConditionalPut::Unsupported => {}
        }
        // A second writer can race a repair. Re-evaluate this exact object
        // without a validator and compare against the failed copy only.
        let tag = match self.replica(sha, false)? {
            Replica::Verified(_) => return Ok(()),
            Replica::Damaged(Some(tag)) => tag,
            _ => return Err("cannot conditionally restore the repository blob".into()),
        };
        match self.store.put_if(&key, body, MEDIA, Condition::Tag(&tag))? {
            ConditionalPut::Unsupported => Err("server cannot safely repair this blob".into()),
            ConditionalPut::Written(_) | ConditionalPut::PreconditionFailed => {
                self.read_blob(sha).map(drop)
            }
        }
    }
}
