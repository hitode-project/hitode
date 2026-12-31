//! Bridge verified LAN changes into the existing repository outbox. Receipt
//! never applies a save. The normal sync worker owns conflict checks and the
//! game's activity lease, independently of any hosted repository grant.

use super::*;

/// A document may carry unrelated works from an earlier push. Only new
/// references need to be verified, using the local cache and no network I/O.
pub(super) fn verify_push(
    data: &Path,
    peer: &str,
    doc: &DeviceHeadsDoc,
    cas: &CasStore<'_>,
    games: &GamesProvider,
) -> Result<(), String> {
    save_sync::validate_device_heads(doc, peer)?;
    let previous = load_inbox_heads(data, peer);
    let mut verified = BTreeSet::new();
    let mut library = None;
    for (work, sets) in &doc.works {
        let known = previous.as_ref().and_then(|d| d.works.get(work));
        for (set, head) in sets {
            let old = known.and_then(|s| s.get(set));
            if head.deleted_at.is_some() || old == Some(head) {
                continue;
            }
            for (id, digest) in inbox::revisions(head) {
                // A pull can publish this device's own revision back to it.
                // Such a revision need not have crossed the wire as PutRev.
                let (rev, local) = match save_sync::load_cached_remote_revision(data, id) {
                    Some(cached) => (cached, false),
                    None => {
                        let games = library.get_or_insert_with(|| games(None));
                        let local = save_sync::load_local_remote_revision(data, games, id)
                            .ok_or_else(|| "missing LAN save revision".to_owned())?;
                        (local, true)
                    }
                };
                if !rev.matches_head(id, work, set, digest) {
                    return Err("LAN save revision does not match its head".into());
                }
                for file in rev.groups.iter().flat_map(|group| &group.files) {
                    if verified.insert(file.sha256.clone()) && !cas.has_valid_blob(&file.sha256) {
                        return Err("missing or corrupt LAN save data".into());
                    }
                }
                if local {
                    save_sync::store_cached_remote_revision(data, &rev)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) struct Receipt {
    pub etag: String,
    pub changed: usize,
    pub pending: BTreeSet<String>,
}

// On startup and after queue failures a local presence pass finishes any
// interrupted handoffs, even if the original sender has gone offline.
static RETRY: AtomicBool = AtomicBool::new(true);

pub(super) fn recover(data: &Path, cfg: &LanConfig, games: &GamesProvider, full: bool) {
    if !RETRY.swap(false, Ordering::AcqRel) && !full {
        return;
    }
    for peer in &cfg.peers {
        if recover_peer(data, &peer.device_id, games).is_err() {
            RETRY.store(true, Ordering::Release);
        }
    }
}

fn recover_peer(data: &Path, peer: &str, games: &GamesProvider) -> Result<(), String> {
    let path = lan_inbox_head_path(data, peer)?;
    if let Some(record) = inbox::Record::read(&path, peer)?
        && !record.pending.is_empty()
    {
        enqueue(data, peer, &record.pending, &doc_etag(&record.doc)?, games)?;
    }
    Ok(())
}

impl Receipt {
    pub fn relay(&self, data: &Path, peer: &str, games: &GamesProvider) {
        if !self.pending.is_empty()
            && enqueue(data, peer, &self.pending, &self.etag, games).is_err()
        {
            RETRY.store(true, Ordering::Release);
            eprintln!("could not queue received LAN saves for repository sync");
        }
    }
}

fn enqueue(
    data: &Path,
    peer: &str,
    pending: &BTreeSet<String>,
    etag: &str,
    games: &GamesProvider,
) -> Result<(), String> {
    let cloud = crate::sync_cloud::load_cloud_config(data);
    let lan = load_lan_config(data)?;
    if !lan.enabled || !lan.peers.iter().any(|p| p.device_id == peer) {
        return Ok(());
    }
    if cloud.enabled && cloud.auto_sync_on_exit {
        let state = save_sync::load_sync_state(data)?;
        let own = save_sync::load_or_create_device_identity(data).map_err(|e| e.to_string())?;
        for game in games(None) {
            if let Some(work) = save_sync::resolve_work_key(&game, &state, &own.device_id, None)
                && pending.contains(&work)
                && has_pending_inbox_for_work(data, &game.id, Some(&work))
            {
                crate::sync_cloud::enqueue_from_inbox(data, &game.id)?;
            }
        }
    }
    // Never acknowledge another receipt which arrived while enqueueing.
    let _guard = lock_lan_state();
    let path = lan_inbox_head_path(data, peer)?;
    if let Some(mut record) = inbox::Record::read(&path, peer)?
        && !record.pending.is_empty()
        && doc_etag(&record.doc)? == etag
    {
        record.pending.clear();
        write_json_atomic(&path, &record).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Sequence changes alone (including duplicate deliveries by another
/// connection) are not game changes. Compare while holding the inbox lock.
pub(super) fn changed(
    previous: Option<&DeviceHeadsDoc>,
    incoming: &DeviceHeadsDoc,
) -> BTreeSet<String> {
    incoming
        .works
        .iter()
        .filter(|(work, sets)| {
            let known = previous.and_then(|d| d.works.get(*work));
            sets.iter()
                .any(|(id, head)| known.and_then(|s| s.get(id)) != Some(head))
        })
        .map(|(work, _)| work.clone())
        .collect()
}
