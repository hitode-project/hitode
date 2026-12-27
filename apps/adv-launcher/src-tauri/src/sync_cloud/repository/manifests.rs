//! A head needs both its data and a usable manifest at this destination.
//! Never use a local manifest cache to prove a remote object still exists.
use super::*;
use validators::Validator;

enum Replica {
    Verified,
    Missing,
    Damaged(String),
}

impl RepositoryTransport {
    fn revision_bytes(&self, id: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
        match self.current_cipher() {
            Some(c) => c.decrypt_object(&c.rev_key, &format!("rev:{id}"), &bytes),
            None => Ok(bytes),
        }
    }

    pub(super) fn read_revision(&self, id: &str) -> Result<Option<RemoteRevision>, String> {
        let key = Self::rev_key(id)?;
        match self.store.get(&key, None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::NotFound => Ok(None),
            ObjectGet::NotModified => Err("unexpected repository manifest response".into()),
            ObjectGet::Found { bytes, .. } => {
                serde_json::from_slice(&self.revision_bytes(id, bytes)?)
                    .map(Some)
                    .map_err(|e| format!("decode remote revision {id}: {e}"))
            }
        }
    }

    fn check_revision(
        &self,
        key: &str,
        expected: &RemoteRevision,
        validator: &Validator,
    ) -> Result<Replica, String> {
        let known = validator.known();
        let (bytes, tag) = match self
            .store
            .get(key, known.as_deref(), MAX_META_RESPONSE_BYTES)?
        {
            ObjectGet::NotFound => return Ok(Replica::Missing),
            ObjectGet::NotModified if known.is_some() => return Ok(Replica::Verified),
            ObjectGet::NotModified => return Err("unexpected repository manifest response".into()),
            ObjectGet::Found { bytes, etag } => (bytes, etag),
        };
        // Never replace a different readable revision, even at a matching key.
        if let Ok(plain) = self.revision_bytes(&expected.rev_id, bytes) {
            let actual: RemoteRevision = match serde_json::from_slice(&plain) {
                Ok(rev) => rev,
                // Truncated data can be restored. Preserve unknown formats.
                Err(e) if e.is_eof() || e.is_syntax() => return Self::damaged(validator, tag),
                Err(_) => return Err("unrecognized repository manifest".into()),
            };
            if actual.rev_id != expected.rev_id
                || actual.work_key != expected.work_key
                || actual.sync_set_id != expected.sync_set_id
                || actual.kind != expected.kind
                || actual.content_digest != expected.content_digest
                || actual.version != expected.version
            {
                return Err(
                    "immutable remote revision conflicts with the advertised manifest".into(),
                );
            }
            save_sync::validate_remote_revision(&actual)?;
            validator.remember(tag);
            return Ok(Replica::Verified);
        }
        Self::damaged(validator, tag)
    }

    fn damaged(validator: &Validator, tag: Option<String>) -> Result<Replica, String> {
        validator.remember(None);
        tag.filter(|tag| strong_tag(tag))
            .map(Replica::Damaged)
            .ok_or_else(|| "cannot conditionally restore a damaged manifest".into())
    }

    /// New revisions go straight to create-only PUT. On retry, a successful
    /// publication only counts if this exact repository can serve it again.
    pub(super) fn publish_revision(
        &self,
        rev: &RemoteRevision,
        verify_first: bool,
    ) -> Result<(), String> {
        let key = Self::rev_key(&rev.rev_id)?;
        let validator = self.revision_validator(&key, rev);
        let state = if verify_first {
            self.check_revision(&key, rev, &validator)?
        } else {
            Replica::Missing
        };
        let damaged = match state {
            Replica::Verified => return Ok(()),
            Replica::Damaged(tag) => Some(tag),
            Replica::Missing => None,
        };
        save_sync::validate_remote_revision(rev)?;
        let json = serde_json::to_vec(rev).map_err(|e| e.to_string())?;
        let (payload, ct) = match self.current_cipher() {
            Some(c) => (
                c.encrypt_object(&c.rev_key, &format!("rev:{}", rev.rev_id), &json)?,
                "application/octet-stream",
            ),
            None => (json, "application/json"),
        };
        let tag = match damaged {
            Some(tag) => tag,
            None => {
                if let ConditionalPut::Written(tag) =
                    self.store.put_if(&key, &payload, ct, Condition::Absent)?
                {
                    validator.remember(tag);
                    return Ok(());
                }
                match self.check_revision(&key, rev, &validator)? {
                    Replica::Verified => return Ok(()),
                    Replica::Damaged(tag) => tag,
                    Replica::Missing => return Err("cannot create missing remote revision".into()),
                }
            }
        };
        self.store
            .put_if(&key, &payload, ct, Condition::Tag(&tag))?;
        // A concurrent repair by another replica is also acceptable.
        if matches!(
            self.check_revision(&key, rev, &validator)?,
            Replica::Verified
        ) {
            Ok(())
        } else {
            Err("repository manifest repair is incomplete".into())
        }
    }
}
