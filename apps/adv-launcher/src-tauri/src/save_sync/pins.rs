//! Locked manual backups travel independently of the playable head. A first
//! manual snapshot may serve both roles on disk, but wire IDs are immutable.
use super::*;

/// Preserve the same alias after the game advances. A previous client may
/// already have used this manual snapshot as a parent before upgrading.
pub(super) fn remember_alias(
    data: &Path,
    state: &mut SyncLocalState,
    meta: &SaveSetMeta,
    work: &str,
    revisions: &[SaveRevision],
) -> Result<(), String> {
    let aliases = state.pin_aliases.get(&meta.set_id);
    let candidates: Vec<_> = revisions
        .iter()
        .filter(|pin| {
            pin.kind == RevisionKind::Manual
                && pin.pinned
                && !aliases.is_some_and(|m| m.contains_key(&pin.rev_id))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let heads: HashSet<_> = revisions
        .iter()
        .flat_map(|r| r.parent_rev.iter().chain(&r.extra_parents))
        .chain(&meta.head_rev)
        .collect();
    let shared: Vec<_> = candidates
        .into_iter()
        .filter(|pin| heads.contains(&pin.rev_id))
        .cloned()
        .collect();
    if !shared.is_empty() {
        with_sync_state_mut(data, |latest| {
            migration::rebind_pins(latest, &meta.set_id, work, &shared);
            latest.local_head_seq = latest.local_head_seq.max(1).saturating_add(1);
            *state = latest.clone();
        })?;
    }
    Ok(())
}

/// A passive LAN read can precede the first sync. Derive the same alias
/// without modifying the game or its sync state.
pub(super) fn passive_id(
    state: &SyncLocalState,
    work: &str,
    head: &str,
    rev: SaveRevision,
) -> String {
    if rev.rev_id == head {
        migration::pin_id(work, head)
    } else {
        migration::portable_pin(state, rev).rev_id
    }
}

/// An unlocked source remains authoritative while it exists. If the
/// player later deletes it, a peer can supply a copy under the wire ID.
fn by_alias<T>(local: &str, wire: &str, find: impl Fn(&str) -> Option<T>) -> Option<T> {
    if local != wire
        && let Some(original) = find(local)
    {
        return Some(original);
    }
    find(wire)
}

pub(super) fn resolve(
    data: &Path,
    state: &SyncLocalState,
    meta: &SaveSetMeta,
    work: &str,
    id: &str,
) -> Option<(SaveRevision, SyncRevisionKind)> {
    let local = migration::local_id(state, &meta.set_id, id);
    // A peer that received a legacy head already has a separate local
    // backup at the derived ID. Only the original author needs a fallback.
    let Some(rev) = by_alias(local, id, |key| load_revision(data, &meta.set_id, key)) else {
        let head = meta.head_rev.as_ref()?;
        if !id.starts_with("pin_") || id != migration::pin_id(work, head) {
            return None;
        }
        let original = load_revision(data, &meta.set_id, head)?;
        return (original.kind == RevisionKind::Manual && original.pinned)
            .then_some((original, SyncRevisionKind::ManualPinned));
    };
    let manual = rev.kind == RevisionKind::Manual && rev.pinned;
    let kind = if local != id {
        if !manual {
            return None;
        }
        SyncRevisionKind::ManualPinned
    } else if !manual
        || meta.head_rev.as_deref() == Some(id)
        || state
            .pin_aliases
            .get(&meta.set_id)
            .is_some_and(|m| m.contains_key(id))
    {
        SyncRevisionKind::Head
    } else {
        SyncRevisionKind::ManualPinned
    };
    Some((rev, kind))
}

#[derive(Default)]
pub(super) struct Incoming {
    additions: Vec<SaveRevision>,
    available: Vec<String>,
    existing: Option<(String, Option<String>)>,
    sender: Option<String>,
    blobs: usize,
}

impl Incoming {
    /// A late backup from one repository must requeue earlier destinations,
    /// just like a late change to the live save.
    pub(super) fn report(
        &self,
        local: Option<&LocalSetSnapshot>,
        set: &str,
    ) -> Option<SetSyncOutcome> {
        let meta = &local?.meta;
        Some(SetSyncOutcome::Pulled {
            sync_set_id: set.to_owned(),
            local_set_id: meta.set_id.clone(),
            rev_id: meta.head_rev.clone()?,
            from_device_name: self.sender.clone()?,
            blobs_downloaded: self.blobs,
            materialized: false,
        })
    }

    /// A lock-only transfer does not need a live-directory transaction.
    pub(super) fn save_only(self, data: &Path) -> Result<(), String> {
        if self.additions.is_empty() {
            return Ok(());
        }
        let _guard = saves::lock_profiles();
        let (set, head) = self
            .existing
            .as_ref()
            .ok_or("missing local set for locked backup")?;
        let meta = load_set_meta(data, set).ok_or("local save set disappeared during sync")?;
        if &meta.head_rev != head {
            return Err("local save set changed during sync, retry".into());
        }
        self.save(data, &meta.set_id)?;
        Ok(())
    }

    /// Called under the profile lock before switching the live head or
    /// linking a new set. On failure only independent backup files can remain.
    pub(super) fn save(self, data: &Path, set: &str) -> Result<Vec<String>, String> {
        if !self.additions.is_empty() {
            for mut rev in self.additions {
                rev.set_id = set.to_owned();
                if load_revision(data, set, &rev.rev_id).is_some() {
                    return Err("locked backup changed during sync, retry".into());
                }
                save_revision(data, &rev).map_err(|e| e.to_string())?;
            }
            with_sync_state_mut(data, |state| {
                state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
            })?;
        }
        Ok(self.available)
    }
}

fn agreed_digest<'a>(
    local: Option<&'a LocalSetSnapshot>,
    staged: &'a StagedSetCommit,
) -> Option<&'a str> {
    match staged {
        StagedSetCommit::AdoptEqualDigest { remote_rev, .. }
        | StagedSetCommit::CreateLocalSet { remote_rev, .. }
        | StagedSetCommit::ApplyPull { remote_rev, .. } => Some(&remote_rev.content_digest),
        StagedSetCommit::AlreadyDone(
            SetSyncOutcome::Pushed { .. } | SetSyncOutcome::UpToDate { .. },
        )
        | StagedSetCommit::ApplyRenameOnly { .. } => {
            Some(&local?.head_rev.as_ref()?.content_digest)
        }
        _ => None,
    }
}

/// Only receive locks from the agreed progress. Equal heads from independent
/// devices may advertise different backups and must all be considered.
pub(super) fn receive(
    ctx: &UploadContext<'_>,
    state: &SyncLocalState,
    local: Option<&LocalSetSnapshot>,
    remotes: &[HeadCandidate],
    staged: &StagedSetCommit,
) -> Result<Incoming, String> {
    let mut incoming = Incoming::default();
    let Some(digest) = agreed_digest(local, staged) else {
        return Ok(incoming);
    };
    if remotes.iter().all(|head| head.pinned_revs.is_empty()) {
        return Ok(incoming);
    }
    let ignored = state
        .forked_compat_revs
        .get(&scope_key(ctx.work_key, ctx.sync_set_id));
    let heads: HashSet<_> = remotes.iter().map(|r| &r.rev_id).collect();
    let mut seen = HashSet::new();
    for head in remotes.iter().filter(|r| {
        r.content_digest == digest && !ignored.is_some_and(|ids| ids.contains(&r.rev_id))
    }) {
        for id in &head.pinned_revs {
            let shared = id == &head.rev_id;
            if !seen.insert((id, shared)) {
                continue;
            }
            let wire = if shared {
                migration::pin_id(ctx.work_key, id)
            } else {
                id.clone()
            };
            if heads.contains(&wire) {
                return Err("locked backup conflicts with a playable revision".into());
            }
            if let Some(known) = existing(state, local, &wire) {
                if known.kind != RevisionKind::Manual {
                    return Err("locked backup conflicts with a local revision".into());
                }
                if !known.pinned {
                    continue;
                }
            } else {
                incoming.download(ctx, id, shared.then_some(digest), &wire)?;
                incoming
                    .sender
                    .get_or_insert_with(|| head.device_name.clone());
            }
            // A derived legacy alias has no object at this destination until
            // our normal upload pass publishes it under its own immutable ID.
            if !shared {
                incoming.available.push(wire);
            }
        }
    }
    incoming.available.truncate(MAX_PINNED_REVS);
    if !incoming.additions.is_empty() {
        incoming.existing = local.map(|s| (s.meta.set_id.clone(), s.meta.head_rev.clone()));
    }
    Ok(incoming)
}

fn existing<'a>(
    state: &SyncLocalState,
    local: Option<&'a LocalSetSnapshot>,
    wire: &str,
) -> Option<&'a SaveRevision> {
    let snap = local?;
    let id = migration::local_id(state, &snap.meta.set_id, wire);
    by_alias(id, wire, |key| {
        snap.all_revs.iter().find(|r| r.rev_id == key)
    })
}

impl Incoming {
    /// A legacy head can name itself in its list of locked backups. The
    /// original must pass the full active-head checks before making a copy.
    /// Every other entry requires an independent ManualPinned manifest.
    fn download(
        &mut self,
        ctx: &UploadContext<'_>,
        id: &str,
        head_digest: Option<&str>,
        wire: &str,
    ) -> Result<(), String> {
        let (remote, blobs) = download_revision_and_blobs(
            ctx.data_dir,
            ctx.transport,
            id,
            ctx.work_key,
            ctx.sync_set_id,
            head_digest,
        )?;
        self.blobs += blobs;
        if let Some(prev) = self.additions.iter().find(|rev| rev.rev_id == wire) {
            if prev.content_digest != remote.content_digest {
                return Err("conflicting locked backup contents".into());
            }
            return Ok(());
        }
        let mut rev = remote_to_local_revision(&remote, "");
        if head_digest.is_some() {
            rev.kind = RevisionKind::Manual;
            rev.pinned = true;
            rev.rev_id = wire.to_owned();
        }
        self.additions.push(rev);
        Ok(())
    }
}
