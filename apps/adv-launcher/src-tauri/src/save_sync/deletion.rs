//! A relay can only repeat deletion evidence. Local history is never evidence
//! of what the deleting device had already seen.
use super::*;

/// A local-only pass has no outgoing index. Look for this device's own
/// recorded publication, scoped to the same work, set and exact revision.
pub(super) fn published(
    state: &SyncLocalState,
    transport: &dyn SyncTransport,
    own: &DeviceHeadsDoc,
    work: &str,
    set: &str,
    rev: &SaveRevision,
) -> bool {
    let matches = |doc: &DeviceHeadsDoc| {
        doc.device_id == own.device_id
            && doc
                .works
                .get(work)
                .and_then(|sets| sets.get(set))
                .is_some_and(|h| {
                    h.deleted_at.is_none()
                        && h.head_rev == rev.rev_id
                        && h.content_digest == rev.content_digest
                })
    };
    matches(own)
        || (transport.is_local_only() && state.remote_head_cache.values().any(|c| matches(&c.doc)))
}

pub(super) fn covers(
    data: &Path,
    transport: &dyn SyncTransport,
    work: &str,
    set: &str,
    deleted: &[AncestorRef],
    candidates: &[HeadCandidate],
) -> bool {
    let mut remaining: HashSet<_> = candidates
        .iter()
        .map(|h| (h.rev_id.clone(), h.content_digest.clone()))
        .collect();
    for head in deleted {
        remaining.remove(&(head.rev_id.clone(), head.content_digest.clone()));
    }
    for head in deleted.iter().take(MAX_PARENT_REVS) {
        if remaining.is_empty() {
            break;
        }
        if let Ok(Some(rev)) = fetch_remote_revision_cached(
            data,
            transport,
            &head.rev_id,
            work,
            set,
            Some(&head.content_digest),
        ) && rev.content_digest == head.content_digest
        {
            for ancestor in &rev.recent_ancestors {
                remaining.remove(&(ancestor.rev_id.clone(), ancestor.content_digest.clone()));
            }
        }
    }
    remaining.is_empty()
}

/// A paired peer can report an intentional deletion. Keep a local recovery
/// copy in the same game's surviving set, without advancing its active head.
pub(super) fn backup(
    data: &Path,
    index: &GameSaveSets,
    set: &str,
    evidence: &AncestorRef,
) -> Result<(), String> {
    let mut rev =
        load_revision(data, set, &evidence.rev_id).ok_or("missing local deletion snapshot")?;
    if rev.content_digest != evidence.content_digest
        || rev.content_digest != compute_content_digest(&rev.groups, &rev.registry_groups)
    {
        return Err("local deletion snapshot changed".into());
    }
    let cas = CasStore::new(data);
    if revision_blob_shas(&rev.groups)
        .iter()
        .any(|sha| !cas.has_valid_blob(sha))
    {
        return Err("local deletion snapshot has missing or damaged content".into());
    }
    rev.kind = RevisionKind::PreSync;
    rev.rev_id = new_random_id("rev");
    rev.set_id = index.active_set_id.clone();
    rev.parent_rev = None;
    rev.extra_parents.clear();
    rev.created_at = library::now();
    rev.label = load_set_meta(data, set).map(|m| m.name);
    save_revision(data, &rev).map_err(|e| e.to_string())
}
