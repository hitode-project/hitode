//! Local receipt metadata travels atomically with the inbox document. The
//! additional fields stay off the wire and older inboxes deserialize unchanged.
use super::*;

/// Older snapshots can list their head again as a pinned backup. Verify
/// that ID once as a head. Other IDs must be distinct manual revisions.
pub(super) fn revisions(
    head: &save_sync::RemoteSetHead,
) -> impl Iterator<Item = (&str, Option<&str>)> {
    let primary = (head.head_rev.as_str(), Some(head.content_digest.as_str()));
    let pins = head
        .pinned_revs
        .iter()
        .filter(|id| **id != head.head_rev)
        .map(|id| (id.as_str(), None));
    std::iter::once(primary).chain(pins)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(flatten)]
    pub doc: DeviceHeadsDoc,
    /// Sets retained from the previous sequence, not yet received at doc.seq.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inherited: BTreeMap<String, BTreeMap<String, u64>>,
    /// Work keys still to hand off to the repository outbox after an interruption.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pending: BTreeSet<String>,
}

impl Record {
    pub fn read(path: &Path, peer: &str) -> Result<Option<Self>, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let record: Self = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        save_sync::validate_device_heads(&record.doc, peer)?;
        Ok(Some(record))
    }

    pub fn sequence(&self, work: &str, set: &str) -> Option<u64> {
        self.doc.works.get(work)?.get(set)?;
        Some(
            self.inherited
                .get(work)
                .and_then(|sets| sets.get(set))
                .copied()
                .unwrap_or(self.doc.seq),
        )
    }

    pub fn check_same_sequence(&self, doc: &DeviceHeadsDoc) -> Result<(), String> {
        if doc.seq != self.doc.seq {
            return Ok(());
        }
        for (work, sets) in &doc.works {
            for (set, head) in sets {
                if self.sequence(work, set) == Some(doc.seq) {
                    let previous = &self.doc.works[work][set];
                    if previous.head_rev != head.head_rev
                        || previous.content_digest != head.content_digest
                        || previous.deleted_at != head.deleted_at
                    {
                        return Err("LAN save changed without advancing its sequence".into());
                    }
                }
            }
        }
        Ok(())
    }

    pub fn merge(previous: Option<Self>, doc: &DeviceHeadsDoc, full: bool) -> Result<Self, String> {
        let Some(mut record) = previous else {
            return Ok(Self {
                doc: doc.clone(),
                inherited: BTreeMap::new(),
                pending: BTreeSet::new(),
            });
        };
        if doc.seq < record.doc.seq {
            return Err("LAN inbox already has a newer snapshot".into());
        }
        record.check_same_sequence(doc)?;
        let old = &mut record.doc;
        if doc.seq > old.seq {
            if full {
                let updated = old.updated_at;
                old.clone_from(doc);
                old.updated_at = old.updated_at.max(updated);
                record.inherited.clear();
                return Ok(record);
            }
            for (work, sets) in &old.works {
                let previous = record.inherited.entry(work.clone()).or_default();
                for id in sets.keys() {
                    previous.entry(id.clone()).or_insert(old.seq);
                }
            }
        }
        old.device_name.clone_from(&doc.device_name);
        old.platform.clone_from(&doc.platform);
        old.seq = doc.seq;
        old.updated_at = old.updated_at.max(doc.updated_at);
        old.portable_library.clone_from(&doc.portable_library);
        old.portable_settings.clone_from(&doc.portable_settings);
        old.subtitles.merge_push(doc);
        old.play_history
            .retain(|key, _| !doc.works.contains_key(key));
        old.play_history.extend(doc.play_history.clone());
        for (work, sets) in &doc.works {
            if let Some(missing) = record.inherited.get_mut(work) {
                missing.retain(|id, _| !sets.contains_key(id));
            }
            old.works
                .entry(work.clone())
                .or_default()
                .extend(sets.clone());
        }
        record.inherited.retain(|_, sets| !sets.is_empty());
        Ok(record)
    }
}
