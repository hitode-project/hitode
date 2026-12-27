//! The save repository format is independent of its object store. All stores
//! share the same identity pin, encrypted objects and conditional head updates.
use super::*;

pub(super) enum ObjectGet {
    NotFound,
    NotModified,
    Found {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

pub(super) enum ConditionalPut {
    Written(Option<String>),
    PreconditionFailed,
    /// The server knows no such condition.
    Unsupported,
}

#[derive(Clone, Copy)]
pub(super) enum Condition<'a> {
    Absent,
    Tag(&'a str),
}

impl<'a> Condition<'a> {
    pub(super) fn header(self) -> (&'static str, &'a str) {
        match self {
            Self::Absent => ("if-none-match", "*"),
            Self::Tag(etag) => ("if-match", etag),
        }
    }
}

pub(super) trait RepositoryStore: Sync {
    fn transport_id(&self) -> &str;
    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String>;
    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String>;
    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String>;
    fn exists(&self, key: &str) -> Result<bool, String>;
    fn list_child_dirs(&self, dir_prefix: &str) -> Result<Vec<String>, String>;
    /// Read-only reachability and authentication probe (used by Test Connection).
    fn probe_auth_readonly(&self) -> Result<(), String>;
}

pub(super) struct RepositoryTransport {
    pub(super) store: Box<dyn RepositoryStore>,
    data_dir: Option<PathBuf>,
    expected_backend: Option<CloudBackendConfig>,
    known_repo_id: Option<String>,
    want_encrypt: bool,
    passphrase: Option<String>,
    kdf_memory_kib: u32,
    kdf_iterations: u32,
    kdf_parallelism: u32,
    cipher: Mutex<Option<RepoCipher>>,
    effective_transport_id: String,
}

impl Drop for RepositoryTransport {
    fn drop(&mut self) {
        if let Some(p) = self.passphrase.as_mut() {
            p.zeroize();
        }
    }
}

impl RepositoryTransport {
    pub(super) fn new(
        store: Box<dyn RepositoryStore>,
        data_dir: Option<PathBuf>,
        known_repo_id: Option<String>,
        want_encrypt: bool,
        passphrase: Option<String>,
    ) -> Self {
        let effective_transport_id = match known_repo_id.as_deref() {
            Some(rid) => format!("{}:{rid}", store.transport_id()),
            None => store.transport_id().to_owned(),
        };
        Self {
            store,
            data_dir,
            expected_backend: None,
            known_repo_id,
            want_encrypt,
            passphrase,
            kdf_memory_kib: DEFAULT_ARGON2_MEM_KIB,
            kdf_iterations: DEFAULT_ARGON2_ITERATIONS,
            kdf_parallelism: DEFAULT_ARGON2_PARALLELISM,
            cipher: Mutex::new(None),
            effective_transport_id,
        }
    }

    pub(super) fn with_expected_backend(mut self, backend: CloudBackendConfig) -> Self {
        self.expected_backend = Some(backend);
        self
    }

    #[cfg(test)]
    pub(super) fn with_test_kdf_iterations(mut self, iterations: u32) -> Self {
        self.kdf_memory_kib = MIN_ARGON2_MEM_KIB;
        self.kdf_iterations = iterations;
        self
    }

    fn current_cipher(&self) -> Option<RepoCipher> {
        self.cipher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_cipher(&self, cipher: Option<RepoCipher>) {
        *self.cipher.lock().unwrap_or_else(|p| p.into_inner()) = cipher;
    }

    fn adopt_existing_repo(&self, bytes: &[u8]) -> Result<RemoteRepoMeta, String> {
        let meta = serde_json::from_slice::<RemoteRepoMeta>(bytes)
            .map_err(|e| format!("invalid remote repo.json: {e}"))?;
        if meta.version != SYNC_SCHEMA_VERSION {
            return Err(format!("unsupported remote repo version {}", meta.version));
        }
        if !valid_id(&meta.repo_id) {
            return Err("invalid remote repo_id in repo.json".into());
        }
        if let Some(expected) = self.known_repo_id.as_deref()
            && meta.repo_id != expected
        {
            return Err(
                "remote repository ID changed unexpectedly; clear cloud settings to reconnect"
                    .into(),
            );
        }
        match &meta.encryption {
            Some(enc) => {
                let pp = self.passphrase.as_deref().unwrap_or("");
                let cipher = RepoCipher::unlock_repo_encryption(&meta.repo_id, enc, pp)?;
                self.set_cipher(Some(cipher));
            }
            None => {
                if self.want_encrypt {
                    return Err(
                        "remote folder already holds an unencrypted sync repo; disable encryption or choose a new folder"
                            .into(),
                    );
                }
                self.set_cipher(None);
            }
        }
        if let Some(ref dir) = self.data_dir {
            record_known_repo_id(dir, self.expected_backend.as_ref(), &meta.repo_id)?;
        }
        Ok(meta)
    }

    fn blob_key(&self, sha256: &str) -> Result<String, String> {
        if !save_sync::valid_sha256(sha256) {
            return Err(format!("invalid blob sha256: {sha256}"));
        }
        if let Some(c) = self.current_cipher() {
            let opaque = c.opaque_blob_name(sha256);
            Ok(format!("blobs/{}/{opaque}", &opaque[..2]))
        } else {
            Ok(format!("blobs/{}/{sha256}", &sha256[..2]))
        }
    }

    fn rev_key(rev_id: &str) -> Result<String, String> {
        if !valid_id(rev_id) {
            return Err(format!("invalid revision id: {rev_id}"));
        }
        Ok(format!("revs/{rev_id}.json"))
    }

    /// Whether an object is still the one that was `seen`. Some servers refuse
    /// every write with a condition.
    fn still(&self, key: &str, seen: Seen<'_>) -> Result<bool, String> {
        let tag = match seen {
            Seen::Tag(tag) => Some(tag),
            _ => None,
        };
        Ok(match self.store.get(key, tag, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::NotFound => seen == Seen::Absent,
            ObjectGet::NotModified => true,
            ObjectGet::Found { etag, .. } => tag.is_some() && etag.as_deref() == tag,
        })
    }

    fn heads_key(device_id: &str) -> Result<String, String> {
        if !valid_id(device_id) {
            return Err(format!("invalid device id: {device_id}"));
        }
        Ok(format!("devices/{device_id}/heads.json"))
    }
}

impl SyncTransport for RepositoryTransport {
    fn protected(&self) -> bool {
        self.current_cipher().is_some()
    }

    fn transport_id(&self) -> &str {
        &self.effective_transport_id
    }

    fn ensure_existing_repo(&self) -> Result<RemoteRepoMeta, String> {
        match self.store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::Found { bytes, .. } => self.adopt_existing_repo(&bytes),
            ObjectGet::NotFound | ObjectGet::NotModified => Err(
                "remote repo.json is missing; refusing to initialize a new repository during conflict resolution"
                    .into(),
            ),
        }
    }

    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        match self.store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::Found { bytes, .. } => self.adopt_existing_repo(&bytes),
            ObjectGet::NotFound | ObjectGet::NotModified => {
                // CRITICAL: NEVER silently recreate repo.json if we already know a repo_id!
                // Another pass might have pinned or removed this destination
                // after the transport was constructed.
                if let (Some(dir), Some(expected)) = (&self.data_dir, &self.expected_backend) {
                    let cfg = load_cloud_config(dir);
                    if !cfg.enabled
                        || !backend_identity_matches(&cfg.backend, expected)
                        || cfg.known_repo_id.is_some()
                    {
                        return Err(
                            "repository is missing or its settings changed during sync".into()
                        );
                    }
                }
                if self.known_repo_id.is_some() {
                    return Err(
                        "remote repo.json is missing for a known cloud repository; refusing to recreate to avoid key mismatch"
                            .into(),
                    );
                }
                let repo_id = new_random_id("repo");
                let (encryption, cipher) = if self.want_encrypt {
                    let pp = self
                        .passphrase
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .ok_or("encryption requires a non-empty passphrase")?;
                    let (enc, c) = RepoCipher::create_repo_encryption(
                        &repo_id,
                        pp,
                        self.kdf_memory_kib,
                        self.kdf_iterations,
                        self.kdf_parallelism,
                    )?;
                    (Some(enc), Some(c))
                } else {
                    (None, None)
                };
                let meta = RemoteRepoMeta {
                    version: SYNC_SCHEMA_VERSION,
                    repo_id: repo_id.clone(),
                    created_at: library::now(),
                    encryption,
                };
                let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
                let absent = Condition::Absent;
                match self
                    .store
                    .put_if("repo.json", &bytes, "application/json", absent)?
                {
                    ConditionalPut::Unsupported => {
                        Err("this server cannot create a repository safely (HTTP 501)".into())
                    }
                    ConditionalPut::Written(_) => {
                        self.set_cipher(cipher);
                        if let Some(ref dir) = self.data_dir {
                            record_known_repo_id(dir, self.expected_backend.as_ref(), &repo_id)?;
                        }
                        Ok(meta)
                    }
                    ConditionalPut::PreconditionFailed => {
                        // Another device created repo.json concurrently; fetch & adopt it!
                        match self.store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
                            ObjectGet::Found { bytes, .. } => self.adopt_existing_repo(&bytes),
                            _ => Err("concurrent repo.json creation failed; retry sync".into()),
                        }
                    }
                }
            }
        }
    }

    fn list_devices(&self) -> Result<Vec<String>, String> {
        let mut ids = self.store.list_child_dirs("devices/")?;
        ids.retain(|id| valid_id(id));
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    fn get_device_heads(
        &self,
        device_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadFetchResult, String> {
        let key = Self::heads_key(device_id)?;
        match self
            .store
            .get(&key, if_none_match, MAX_META_RESPONSE_BYTES)?
        {
            ObjectGet::NotFound => Ok(HeadFetchResult::NotFound),
            ObjectGet::NotModified => Ok(HeadFetchResult::NotModified),
            ObjectGet::Found { bytes, etag } => {
                let plain = match self.current_cipher() {
                    Some(c) => {
                        c.decrypt_object(&c.heads_key, &format!("heads:{device_id}"), &bytes)?
                    }
                    None => bytes,
                };
                let doc = serde_json::from_slice::<DeviceHeadsDoc>(&plain)
                    .map_err(|e| format!("decode remote heads for {device_id}: {e}"))?;
                Ok(HeadFetchResult::Fetched {
                    doc: Box::new(doc),
                    etag,
                })
            }
        }
    }

    fn put_device_heads(&self, doc: &DeviceHeadsDoc, seen: Seen<'_>) -> Result<HeadPut, String> {
        let key = Self::heads_key(&doc.device_id)?;
        let json = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
        let (payload, ct) = match self.current_cipher() {
            Some(c) => (
                c.encrypt_object(&c.heads_key, &format!("heads:{}", doc.device_id), &json)?,
                "application/octet-stream",
            ),
            None => (json, "application/json"),
        };
        let condition = match seen {
            Seen::Absent => Some(Condition::Absent),
            // A weak tag never matches.
            Seen::Tag(etag) if !etag.starts_with("W/") => Some(Condition::Tag(etag)),
            Seen::Tag(_) | Seen::Untagged => None,
        };
        if let Some(condition) = condition {
            match self.store.put_if(&key, &payload, ct, condition)? {
                ConditionalPut::Written(etag) => return Ok(HeadPut::Written(etag)),
                ConditionalPut::PreconditionFailed if self.still(&key, seen)? => {}
                ConditionalPut::PreconditionFailed => return Ok(HeadPut::Changed),
                ConditionalPut::Unsupported => {}
            }
        }
        self.store.put(&key, &payload, ct).map(HeadPut::Written)
    }

    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
        let key = Self::rev_key(rev_id)?;
        match self.store.get(&key, None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::NotFound | ObjectGet::NotModified => Ok(None),
            ObjectGet::Found { bytes, .. } => {
                let plain = match self.current_cipher() {
                    Some(c) => c.decrypt_object(&c.rev_key, &format!("rev:{rev_id}"), &bytes)?,
                    None => bytes,
                };
                let rev = serde_json::from_slice::<RemoteRevision>(&plain)
                    .map_err(|e| format!("decode remote revision {rev_id}: {e}"))?;
                Ok(Some(rev))
            }
        }
    }

    fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
        let key = Self::rev_key(&rev.rev_id)?;
        let json = serde_json::to_vec(rev).map_err(|e| e.to_string())?;
        let (payload, ct) = match self.current_cipher() {
            Some(c) => (
                c.encrypt_object(&c.rev_key, &format!("rev:{}", rev.rev_id), &json)?,
                "application/octet-stream",
            ),
            None => (json, "application/json"),
        };
        match self.store.put_if(&key, &payload, ct, Condition::Absent)? {
            ConditionalPut::Written(_) => Ok(()),
            ConditionalPut::Unsupported => {
                let _ = self.store.put(&key, &payload, ct)?;
                Ok(())
            }
            ConditionalPut::PreconditionFailed => {
                // Immutable manifest already exists remotely; verify identity & content
                // match before idempotently reusing it (`HOST-SAVE-8` / RFC 9110).
                let existing = self.get_revision(&rev.rev_id)?.ok_or_else(|| {
                    format!(
                        "remote revision {} disappeared after precondition failure",
                        rev.rev_id
                    )
                })?;
                if existing.work_key == rev.work_key
                    && existing.sync_set_id == rev.sync_set_id
                    && existing.content_digest == rev.content_digest
                {
                    Ok(())
                } else {
                    Err(format!(
                        "immutable remote revision {} conflicts with existing manifest scope or digest",
                        rev.rev_id
                    ))
                }
            }
        }
    }

    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        let mut present = BTreeSet::new();
        for sha in shas {
            let key = self.blob_key(sha)?;
            if self.store.exists(&key)? {
                present.insert(sha.clone());
            }
        }
        Ok(present)
    }

    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        let key = self.blob_key(sha256)?;
        match self.store.get(&key, None, MAX_BLOB_RESPONSE_BYTES)? {
            ObjectGet::Found { bytes, .. } => match self.current_cipher() {
                Some(c) => c.decrypt_object(&c.blob_key, &format!("blob:{sha256}"), &bytes),
                None => Ok(bytes),
            },
            ObjectGet::NotFound | ObjectGet::NotModified => {
                Err(format!("missing remote blob {sha256}"))
            }
        }
    }

    fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
        let key = self.blob_key(sha256)?;
        let payload = match self.current_cipher() {
            Some(c) => c.encrypt_object(&c.blob_key, &format!("blob:{sha256}"), encoded)?,
            None => encoded.to_vec(),
        };
        let _ = self.store.put(&key, &payload, "application/octet-stream")?;
        Ok(())
    }
}
