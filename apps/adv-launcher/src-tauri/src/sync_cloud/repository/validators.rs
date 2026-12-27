//! Reuse strong validators only for previously verified repository objects.
use super::*;

const MAX_TAGS: usize = 16384;

// Strong validators only save bandwidth. Keep no save bytes, paths or
// credentials in this bounded process cache. A pull always verifies the body.
static VERIFIED: LazyLock<Mutex<HashMap<[u8; 32], String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct Validator([u8; 32]);

impl Validator {
    pub(super) fn known(&self) -> Option<String> {
        VERIFIED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&self.0)
            .cloned()
    }

    pub(super) fn remember(&self, tag: Option<String>) {
        let mut tags = VERIFIED.lock().unwrap_or_else(|p| p.into_inner());
        tags.remove(&self.0);
        if let Some(tag) = tag.filter(|tag| strong_tag(tag)) {
            if tags.len() >= MAX_TAGS {
                tags.clear();
            }
            tags.insert(self.0, tag);
        }
    }
}

impl RepositoryTransport {
    pub(super) fn validator(&self, key: &str) -> Validator {
        Validator(
            Sha256::new()
                .chain_update(self.store.transport_id())
                .chain_update([0])
                .chain_update(self.known_repo_id.get().map_or("", String::as_str))
                .chain_update([0])
                .chain_update(key)
                .finalize()
                .into(),
        )
    }

    /// A 304 only confirms the scope, type and content validated on this read path.
    pub(super) fn revision_validator(&self, key: &str, rev: &RemoteRevision) -> Validator {
        Validator(
            Sha256::new()
                .chain_update(self.validator(key).0)
                .chain_update(rev.work_key.as_bytes())
                .chain_update([0])
                .chain_update(rev.sync_set_id.as_bytes())
                .chain_update([0])
                .chain_update(rev.content_digest.as_bytes())
                .chain_update([rev.kind as u8])
                .finalize()
                .into(),
        )
    }
}
