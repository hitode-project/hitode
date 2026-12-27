//! Read all reachable frontiers before materializing a save or publishing to
//! any destination. Each source retains its own sequence and ETag namespace.
//! Revisions and content keep their existing identity across every path.
use super::*;

pub(crate) struct Collection<'a> {
    sources: Vec<&'a dyn SyncTransport>,
    inventory: std::sync::OnceLock<Inventory<'a>>,
}

#[derive(Default)]
struct Inventory<'a> {
    available: Vec<&'a dyn SyncTransport>,
    failed: BTreeMap<usize, String>,
}

impl<'a> Collection<'a> {
    pub(crate) fn new(sources: Vec<&'a dyn SyncTransport>) -> Self {
        Self {
            sources,
            inventory: Default::default(),
        }
    }

    /// Indices refer to the original order, even for two routes with the
    /// same transport ID. The caller performs publication in this order.
    pub(crate) fn failures(self) -> BTreeMap<usize, String> {
        self.inventory.into_inner().unwrap_or_default().failed
    }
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
        self.inventory.get().map_or(&self.sources, |i| &i.available)
    }

    fn read_sources(
        &self,
        device: &str,
        cache: &mut BTreeMap<String, CachedDeviceHeads>,
    ) -> Result<Vec<DeviceHeadsDoc>, String> {
        let mut inventory = Inventory::default();
        let mut docs = Vec::new();
        for (i, &source) in self.sources.iter().enumerate() {
            match fetch_all_device_heads(source, device, true, cache) {
                Ok(batch) => {
                    inventory.available.push(source);
                    docs.extend(batch);
                }
                Err(e) => {
                    inventory.failed.insert(i, e);
                }
            }
        }
        if inventory.available.is_empty() {
            return Err(inventory
                .failed
                .into_values()
                .next()
                .unwrap_or_else(|| "no readable save repositories".into()));
        }
        self.inventory
            .set(inventory)
            .map_err(|_| "collection already read")?;
        Ok(docs)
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
        for source in self.sources() {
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
        for source in self.sources() {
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
