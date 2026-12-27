//! A verified manifest can reveal a conflict before all its data arrives.
//! Keep the observation separate from acknowledged deliveries. Only the
//! read-only inbox view sees it, and applying it still requires every blob.
use super::*;

pub(super) const NAME: &str = "observed.json";

fn load(data: &Path, peer: &str) -> Option<DeviceHeadsDoc> {
    let file = lan_inbox_head_path(data, peer).ok()?.with_file_name(NAME);
    let doc = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    save_sync::validate_device_heads(&doc, peer).ok()?;
    Some(doc)
}

pub(super) fn check(data: &Path, doc: &DeviceHeadsDoc) -> Result<(), String> {
    if let Some(observed) = load(data, &doc.device_id) {
        check_same_sequence(&observed, doc)?;
        if doc.seq < observed.seq && doc.works.keys().any(|w| observed.works.contains_key(w)) {
            return Err("LAN conflict has a newer observation".into());
        }
    }
    Ok(())
}

pub(super) fn remember(data: &Path, doc: &DeviceHeadsDoc, work: &str) -> Result<(), String> {
    let peer = &doc.device_id;
    let _guard = lock_lan_state();
    let mut observed = load(data, peer).unwrap_or_else(|| DeviceHeadsDoc {
        works: BTreeMap::new(),
        subtitles: Default::default(),
        play_history: Default::default(),
        ..doc.clone()
    });
    if doc.seq < observed.seq || load_inbox_heads(data, peer).is_some_and(|old| old.seq >= doc.seq)
    {
        return Ok(());
    }
    check_same_sequence(&observed, doc)?;
    let mut heads = doc.works[work].clone();
    heads.retain(|set, head| {
        head.deleted_at.is_none()
            && save_sync::load_cached_remote_revision(data, &head.head_rev).is_some_and(|rev| {
                rev.matches_head(&head.head_rev, work, set, Some(&head.content_digest))
            })
    });
    if heads.is_empty() {
        return Ok(());
    }
    observed.seq = doc.seq;
    observed
        .works
        .entry(work.to_owned())
        .or_default()
        .extend(heads);
    write_json_atomic(
        &lan_inbox_head_path(data, peer)?.with_file_name(NAME),
        &observed,
    )
    .map_err(|e| e.to_string())
}

/// Caller holds the same lock as the inbox write. A partial push for
/// another game does not constitute delivery of any of these revisions.
pub(super) fn delivered(data: &Path, doc: &DeviceHeadsDoc) -> Result<(), String> {
    let peer = &doc.device_id;
    if let Some(mut observed) = load(data, peer)
        && doc.seq >= observed.seq
    {
        let file = lan_inbox_head_path(data, peer)?.with_file_name(NAME);
        observed.works.retain(|work, sets| {
            if let Some(sent) = doc.works.get(work) {
                sets.retain(|id, _| !sent.contains_key(id));
            }
            !sets.is_empty()
        });
        if observed.works.is_empty() {
            fs::remove_file(file).map_err(|e| e.to_string())?;
        } else {
            write_json_atomic(&file, &observed).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(super) fn view(data: &Path, peer: &str) -> Option<DeviceHeadsDoc> {
    let _guard = lock_lan_state();
    let stored = load_inbox_heads(data, peer);
    let Some(observed) = load(data, peer) else {
        return stored;
    };
    let Some(mut full) = stored else {
        return Some(observed);
    };
    full.seq = full.seq.max(observed.seq);
    for (work, sets) in observed.works {
        full.works.entry(work).or_default().extend(sets);
    }
    Some(full)
}
