//! Work-key changes cross a read-only collection pass and separate publications.
//! Remember the exact prior heads per destination until it accepts their removal.
//! Wire manifests are immutable and scoped, even when the player did not play.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Retirement {
    destination: String,
    game: String,
    former: String,
    fingerprint: String,
}

fn fingerprint(doc: &DeviceHeadsDoc, work: &str) -> Option<String> {
    let sets = doc.works.get(work)?;
    Some(crate::save_archive::sha256_hex(
        &serde_json::to_vec(sets).ok()?,
    ))
}

pub(super) fn begin(state: &mut SyncLocalState, game: &str, device: &str, from: &str, to: &str) {
    state
        .retirements
        .retain(|item| item.game != game || item.former != to);
    for (destination, entry) in &state.remote_head_cache {
        if entry.doc.device_id == device
            && let Some(fingerprint) = fingerprint(&entry.doc, from)
        {
            let item = Retirement {
                destination: destination.clone(),
                game: game.to_owned(),
                former: from.to_owned(),
                fingerprint,
            };
            if !state.retirements.contains(&item) {
                state.retirements.push(item);
            }
        }
    }
}

pub(super) fn retire(
    state: &SyncLocalState,
    destinations: [&str; 2],
    game: &str,
    current: &str,
    doc: &mut DeviceHeadsDoc,
) -> bool {
    let mut changed = false;
    if !doc.works.contains_key(current) {
        return false;
    }
    for item in &state.retirements {
        if destinations.contains(&item.destination.as_str())
            && item.game == game
            && item.former != current
            && fingerprint(doc, &item.former).as_ref() == Some(&item.fingerprint)
        {
            doc.works.remove(&item.former);
            doc.play_history.remove(&item.former);
            doc.subtitles.games.remove(&item.former);
            changed = true;
        }
    }
    changed
}

pub(super) fn acknowledge(state: &mut SyncLocalState, dest: &str, doc: &DeviceHeadsDoc) {
    state
        .retirements
        .retain(|entry| entry.destination != dest || doc.works.contains_key(&entry.former));
}

pub(super) fn rebind(data: &Path, meta: &mut SaveSetMeta) -> Result<(), String> {
    if let Some(id) = &meta.head_rev {
        let mut copy = load_revision(data, &meta.set_id, id)
            .ok_or("missing local revision during work change")?;
        copy.rev_id = new_random_id("rev");
        copy.parent_rev = Some(id.clone());
        copy.extra_parents.clear();
        copy.kind = RevisionKind::ActiveHead;
        copy.pinned = false;
        save_revision(data, &copy).map_err(|e| e.to_string())?;
        if meta.suppressed_push_rev.as_ref() == Some(id) {
            meta.suppressed_push_rev = Some(copy.rev_id.clone());
        }
        meta.head_rev = Some(copy.rev_id);
    }
    Ok(())
}

/// A locked backup keeps its local ID and label. Only its representation
/// in a different work needs a fresh ID, since manifests are write-once.
pub(super) fn rebind_pins(
    state: &mut SyncLocalState,
    set: &str,
    work: &str,
    pins: &[SaveRevision],
) {
    for pin in pins
        .iter()
        .filter(|rev| rev.kind == RevisionKind::Manual && rev.pinned)
    {
        let portable = pin_id(work, &pin.rev_id);
        state
            .pin_aliases
            .entry(set.to_owned())
            .or_default()
            .insert(pin.rev_id.clone(), portable);
    }
}

pub(super) fn pin_id(work: &str, id: &str) -> String {
    format!(
        "pin_{}",
        crate::save_archive::sha256_hex(format!("{id}:{work}").as_bytes())
    )
}

pub(super) fn portable_pin(state: &SyncLocalState, mut rev: SaveRevision) -> SaveRevision {
    if let Some(alias) = state
        .pin_aliases
        .get(&rev.set_id)
        .and_then(|m| m.get(&rev.rev_id))
    {
        rev.rev_id.clone_from(alias);
    }
    rev
}

pub(super) fn local_id<'a>(state: &'a SyncLocalState, set: &str, wire: &'a str) -> &'a str {
    state
        .pin_aliases
        .get(set)
        .and_then(|ids| ids.iter().find(|(_, v)| v.as_str() == wire))
        .map_or(wire, |(local, _)| local)
}
