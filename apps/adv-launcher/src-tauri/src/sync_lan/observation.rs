//! A verified manifest can reveal a conflict before all its data arrives.
//! Keep the observation separate from acknowledged deliveries. Only the
//! read-only inbox view sees it, and applying it still requires every blob.
use super::*;

pub(super) const NAME: &str = "observed.json";

fn load(data: &Path, peer: &str) -> Result<Option<inbox::Record>, String> {
    let file = lan_inbox_head_path(data, peer)?.with_file_name(NAME);
    inbox::Record::read(&file, peer)
}

pub(super) fn check(data: &Path, doc: &DeviceHeadsDoc) -> Result<(), String> {
    if let Some(observed) = load(data, &doc.device_id)? {
        observed.check_same_sequence(doc)?;
        if doc.seq < observed.doc.seq
            && doc.works.keys().any(|w| observed.doc.works.contains_key(w))
        {
            return Err("LAN conflict has a newer observation".into());
        }
    }
    Ok(())
}

pub(super) fn remember(data: &Path, doc: &DeviceHeadsDoc, work: &str) -> Result<(), String> {
    let peer = &doc.device_id;
    let _guard = lock_lan_state();
    let observed = load(data, peer)?;
    let path = lan_inbox_head_path(data, peer)?;
    let stored = inbox::Record::read(&path, peer)?;
    if observed.as_ref().is_some_and(|old| old.doc.seq > doc.seq)
        || stored.as_ref().is_some_and(|old| old.doc.seq > doc.seq)
    {
        return Ok(());
    }
    let mut heads = doc.works[work].clone();
    heads.retain(|set, head| {
        head.deleted_at.is_none()
            && !stored
                .as_ref()
                .is_some_and(|old| old.sequence(work, set) == Some(doc.seq))
            && save_sync::load_cached_remote_revision(data, &head.head_rev).is_some_and(|rev| {
                rev.matches_head(&head.head_rev, work, set, Some(&head.content_digest))
            })
    });
    if heads.is_empty() {
        return Ok(());
    }
    let partial = DeviceHeadsDoc {
        works: BTreeMap::from([(work.to_owned(), heads)]),
        subtitles: Default::default(),
        play_history: Default::default(),
        ..doc.clone()
    };
    let merged = inbox::Record::merge(observed, &partial, false)?;
    write_json_atomic(&path.with_file_name(NAME), &merged).map_err(|e| e.to_string())
}

/// Caller holds the same lock as the inbox write. A partial push for
/// another game does not constitute delivery of any of these revisions.
pub(super) fn delivered(data: &Path, doc: &DeviceHeadsDoc) -> Result<(), String> {
    let peer = &doc.device_id;
    if let Some(mut observed) = load(data, peer)?
        && doc.seq >= observed.doc.seq
    {
        let file = lan_inbox_head_path(data, peer)?.with_file_name(NAME);
        observed.doc.works.retain(|work, sets| {
            if let Some(sent) = doc.works.get(work) {
                sets.retain(|id, _| !sent.contains_key(id));
            }
            !sets.is_empty()
        });
        if observed.doc.works.is_empty() {
            fs::remove_file(file).map_err(|e| e.to_string())?;
        } else {
            write_json_atomic(&file, &observed).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(super) fn view(data: &Path, peer: &str) -> Result<Option<DeviceHeadsDoc>, String> {
    let _guard = lock_lan_state();
    let stored = inbox::Record::read(&lan_inbox_head_path(data, peer)?, peer)?;
    let Some(observed) = load(data, peer)? else {
        return Ok(stored.map(|record| record.doc));
    };
    let Some(mut full) = stored else {
        return Ok(Some(observed.doc));
    };
    // A shutdown between inbox commit and observation cleanup must not
    // revive stale metadata, even when another work raised the device sequence.
    for (work, sets) in &observed.doc.works {
        for (set, head) in sets {
            if observed.sequence(work, set) > full.sequence(work, set) {
                full.doc
                    .works
                    .entry(work.clone())
                    .or_default()
                    .insert(set.clone(), head.clone());
            }
        }
    }
    full.doc.seq = full.doc.seq.max(observed.doc.seq);
    Ok(Some(full.doc))
}
