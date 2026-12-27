//! Read all reachable frontiers before materializing a save or publishing to
//! any destination. Each source retains its own sequence and ETag namespace.
//! Revisions and content keep their existing identity across every path.
use super::*;

pub(crate) struct Collection<'a> {
    pub sources: Vec<&'a dyn SyncTransport>,
}

impl SyncTransport for Collection<'_> {
    fn transport_id(&self) -> &str {
        "local:collection"
    }

    fn is_local_only(&self) -> bool {
        true
    }

    fn protected(&self) -> bool {
        self.sources.iter().all(|t| t.protected())
    }

    fn sources(&self) -> &[&dyn SyncTransport] {
        &self.sources
    }

    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        if self.sources.is_empty() {
            return Err("no reachable save repositories".into());
        }
        Ok(RemoteRepoMeta {
            version: SYNC_SCHEMA_VERSION,
            repo_id: "collection".into(),
            created_at: 0,
            encryption: None,
        })
    }

    fn list_devices(&self) -> Result<Vec<String>, String> {
        Ok(vec![])
    }
    fn get_device_heads(&self, _: &str, _: Option<&str>) -> Result<HeadFetchResult, String> {
        Ok(HeadFetchResult::NotFound)
    }
    fn put_device_heads(&self, _: &DeviceHeadsDoc, _: Seen<'_>) -> Result<HeadPut, String> {
        Err("read-only collection".into())
    }

    fn get_revision(&self, id: &str) -> Result<Option<RemoteRevision>, String> {
        let mut last = None;
        for source in &self.sources {
            match source.get_revision(id) {
                Ok(Some(rev)) => return Ok(Some(rev)),
                Ok(None) => (),
                Err(e) => last = Some(e),
            }
        }
        last.map_or(Ok(None), Err)
    }

    fn get_blob(&self, sha: &str) -> Result<Vec<u8>, String> {
        let mut last = "missing repository blob".to_owned();
        for source in &self.sources {
            match source.get_blob(sha) {
                Ok(bytes) => return Ok(bytes),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn verify_published_blobs(&self, cas: &CasStore<'_>, shas: &[String]) -> Result<(), String> {
        for sha in shas {
            if !cas.has_valid_blob(sha) {
                cas.put_raw_blob(sha, &self.get_blob(sha)?)?;
            }
        }
        Ok(())
    }

    // As with the LAN inbox, local planning does not upload or acknowledge
    // anything. Only the following pass on each destination can do that.
    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        Ok(shas.iter().cloned().collect())
    }
    fn put_blob(&self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("read-only collection".into())
    }
    fn put_revision(&self, _: &RemoteRevision) -> Result<(), String> {
        Ok(())
    }
}
