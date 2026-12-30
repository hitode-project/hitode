//! Pull paired saves into the verified inbox. One peer gets a bounded
//! transfer per presence pass. Later passes reuse cached blobs and finish
//! missing sets before acknowledging the peer's ETag (HOST-SAVE-9).
use super::*;
use std::time::Instant;

pub(super) struct Transfer<'a> {
    data: &'a Path,
    cas: CasStore<'a>,
    transport: &'a LanPeerTransport,
    pub bytes_left: usize,
    deadline: Instant,
    deferred: bool,
}

#[derive(Default)]
pub(super) struct Outcome {
    pub etag: Option<String>,
    pub changed: usize,
    pub retry: bool,
}

impl<'a> Transfer<'a> {
    pub fn new(data: &'a Path, transport: &'a LanPeerTransport) -> Self {
        Self {
            data,
            cas: CasStore::new(data),
            transport,
            bytes_left: 64 * 1024 * 1024,
            deadline: Instant::now() + Duration::from_secs(8),
            deferred: false,
        }
    }

    pub fn pull(
        mut self,
        peer: &str,
        previous: Option<&str>,
        installed: &BTreeSet<String>,
        games: &GamesProvider,
    ) -> Result<Outcome, String> {
        let mut outcome = Outcome {
            etag: previous.map(str::to_owned),
            ..Default::default()
        };
        let (mut doc, etag) = match self.transport.get_device_heads(peer, previous)? {
            HeadFetchResult::NotModified => return Ok(outcome),
            HeadFetchResult::NotFound => return Ok(Outcome::default()),
            HeadFetchResult::Fetched { doc, etag } => (*doc, etag),
        };
        save_sync::validate_device_heads(&doc, peer)?;
        let data = self.data;
        let t = self.transport;
        let packet = save_sync::portable::download_with(data, t, &doc, |bytes| {
            if !self.has_budget() || self.bytes_left < bytes {
                self.deferred = true;
                return false;
            }
            self.bytes_left -= bytes;
            true
        })?;
        if let Some(packet) = packet {
            packet.store(data)?;
        }
        let mut complete = !self.deferred;
        let works = std::mem::take(&mut doc.works);
        let count = works.len();
        for (work, sets) in works {
            if !installed.is_empty() && !installed.contains(&work) {
                continue;
            }
            for (id, head) in sets {
                if self.verify_set(&work, &head)? {
                    doc.works.entry(work.clone()).or_default().insert(id, head);
                } else {
                    complete = false;
                }
            }
        }

        outcome.retry = self.deferred;
        // A glossary can arrive before the first save. Keep the same
        // installed-work boundary for both kinds of metadata.
        doc.subtitles.retain_installed(installed);
        if !doc.works.is_empty() || !doc.subtitles.is_empty() {
            let full = complete && count == doc.works.len();
            let receipt = store_inbox_heads(self.data, peer, &doc, full)?;
            receipt.relay(self.data, peer, games);
            outcome.changed = receipt.changed;
            if complete {
                outcome.etag = etag.or(Some(receipt.etag));
            }
        } else if complete && etag.is_some() {
            outcome.etag = etag;
        }
        Ok(outcome)
    }

    fn verify_set(&mut self, work: &str, head: &save_sync::RemoteSetHead) -> Result<bool, String> {
        if head.deleted_at.is_some() {
            return Ok(true);
        }
        for (id, digest) in inbox::revisions(head) {
            if !self.revision(work, &head.sync_set_id, id, digest)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Retry only if the budget actually prevented a network request.
    // A missing or invalid revision alone must not cause a tight loop.
    fn has_budget(&mut self) -> bool {
        self.deferred |= self.bytes_left == 0 || Instant::now() >= self.deadline;
        !self.deferred
    }

    fn revision(
        &mut self,
        work: &str,
        set: &str,
        id: &str,
        digest: Option<&str>,
    ) -> Result<bool, String> {
        let cached = save_sync::load_cached_remote_revision(self.data, id);
        let fresh = cached.is_none();
        let rev = match cached {
            Some(rev) => rev,
            None => {
                if !self.has_budget() {
                    return Ok(false);
                }
                let Some(rev) = self.transport.get_revision(id)? else {
                    return Ok(false);
                };
                if save_sync::validate_remote_revision(&rev).is_err() {
                    return Ok(false);
                }
                rev
            }
        };
        if !rev.matches_head(id, work, set, digest) {
            return Ok(false);
        }
        for file in rev.groups.iter().flat_map(|g| &g.files) {
            if !self.cas.has_valid_blob(&file.sha256) {
                if !self.has_budget() {
                    return Ok(false);
                }
                let raw = self.transport.get_blob(&file.sha256)?;
                self.bytes_left = self.bytes_left.saturating_sub(raw.len());
                self.cas.put_raw_blob(&file.sha256, &raw)?;
            }
        }
        Ok(!fresh || save_sync::store_cached_remote_revision(self.data, &rev).is_ok())
    }
}
