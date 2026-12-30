//! One synchronization attempt. Capture locally, prepare one set at a time
//! without the profile lock, then publish the committed results together.
use super::*;

/// Publication and state updates stay private to this attempt until finish.
struct Pass<'a> {
    game: &'a LibraryGame,
    roots: &'a HostRoots<'a>,
    reg_io: &'a dyn RegistryIo,
    is_game_running: &'a dyn Fn() -> bool,
    activity: Option<&'a crate::game_storage::Activity>,
    transport: &'a dyn SyncTransport,
    snap: Phase1Snapshot,
    state: SyncLocalState,
    docs: Vec<DeviceHeadsDoc>,
    doc: DeviceHeadsDoc,
    dirty: bool,
}

/// A conditional publication that lost a race requires another capture.
pub(super) fn run(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
) -> Result<(GameSyncReport, bool), String> {
    let data_dir = roots.data_dir;

    let mut report = GameSyncReport {
        subtitles: Vec::new(),
        game_id: game.id.clone(),
        work_key: None,
        outcomes: Vec::new(),
        head_published: false,
    };
    let capture = || phase1_collect_local(game, roots, reg_io, is_game_running);
    let Some((mut snap, mut state)) = capture()? else {
        return Ok((report, true));
    };
    transport.ensure_repo()?;
    let mut docs = match receive(transport, &snap.identity.device_id, &mut state) {
        Ok(docs) => docs,
        Err(reason) => {
            report.work_key = Some(snap.work_key);
            report.outcomes.push(SetSyncOutcome::Skipped {
                sync_set_id: "repository".into(),
                reason,
            });
            return Ok((report, true));
        }
    };
    // Another device can identify this game by a different work key.
    let key = resolve_work_key(
        game,
        &state,
        &snap.identity.device_id,
        Some(roots.game_folder),
    );
    if key.as_ref() != Some(&snap.work_key) {
        let seen = std::mem::take(&mut state.remote_head_cache);
        with_sync_state_mut(data_dir, |s| s.remote_head_cache.extend(seen))?;
        (snap, state) = capture()?.ok_or("the game is no longer identified")?;
    }
    let mut doc = fetch_self_device_heads(transport, &snap.identity, &mut state.remote_head_cache)?;
    // A copied device identity may still be in use on another machine.
    docs.push(doc.clone());
    doc.device_name.clone_from(&snap.identity.device_name);
    doc.platform.clone_from(&snap.identity.platform);
    let (mut dirty, subtitles) = share_metadata(game, transport, &snap, &state, &mut doc, &docs);
    if transport.protected() && !state.portable.disabled {
        portable::capture(data_dir, std::slice::from_ref(game), false)?;
        for remote in &docs {
            if remote.device_id != snap.identity.device_id {
                let _ = portable::stage(data_dir, transport, remote);
            }
        }
        state.portable = load_sync_state(data_dir)?.portable;
    }
    dirty |= portable::project(&mut doc, &state, transport.protected());
    report.subtitles = subtitles;
    let mut pass = Pass {
        game,
        roots,
        reg_io,
        is_game_running,
        activity,
        transport,
        snap,
        state,
        docs,
        doc,
        dirty,
    };
    pass.sync_sets(&mut report)?;
    pass.finish(report)
}

fn receive(
    transport: &dyn SyncTransport,
    device: &str,
    state: &mut SyncLocalState,
) -> Result<Vec<DeviceHeadsDoc>, String> {
    let cache = &mut state.remote_head_cache;
    let mut docs = fetch_all_device_heads(transport, device, false, cache)?;
    docs.extend(transport.read_sources(device, cache)?);
    Ok(docs)
}

fn share_metadata(
    game: &LibraryGame,
    transport: &dyn SyncTransport,
    snap: &Phase1Snapshot,
    working_state: &SyncLocalState,
    self_doc: &mut DeviceHeadsDoc,
    remote_docs: &[DeviceHeadsDoc],
) -> (bool, Vec<SharedSubtitles>) {
    let mut subtitles = Vec::new();
    let local = &working_state.subtitles;
    let mut dirty_self_doc =
        self_doc
            .subtitles
            .refresh(local, &game.id, &snap.work_key, transport.protected());
    if transport.protected() {
        dirty_self_doc |= history::publish(
            working_state,
            game,
            &snap.work_key,
            &mut self_doc.play_history,
        );
        if local.games.contains_key(&game.id) {
            for doc in remote_docs {
                if let Some(game) = doc.subtitles.games.get(&snap.work_key) {
                    subtitles.push(SharedSubtitles {
                        game: game.clone(),
                        global: doc.subtitles.global.clone(),
                    });
                }
            }
        }
    }

    if (!transport.protected() || !history::active(working_state))
        && !self_doc.play_history.is_empty()
    {
        self_doc.play_history.clear();
        dirty_self_doc = true;
    }

    (dirty_self_doc, subtitles)
}

#[derive(Default)]
struct Frontier {
    ids: BTreeSet<String>,
    heads: BTreeMap<String, Vec<HeadCandidate>>,
    deletions: BTreeMap<String, Deletion>,
}

impl Frontier {
    fn collect(snap: &Phase1Snapshot, state: &SyncLocalState, docs: &[DeviceHeadsDoc]) -> Self {
        let mut result = Self::default();
        result.ids.extend(snap.local_sets.keys().cloned());
        if let Some(tombs) = state.tombstones.get(&snap.work_key) {
            result.ids.extend(tombs.keys().cloned());
        }
        for doc in docs {
            let Some(sets) = doc.works.get(&snap.work_key) else {
                continue;
            };
            for (set, head) in sets {
                if valid_id(set) {
                    result.observe(doc, set, head);
                }
            }
        }
        result
    }

    fn observe(&mut self, doc: &DeviceHeadsDoc, set: &str, head: &RemoteSetHead) {
        if let Some(at) = head.deleted_at {
            if set != DEFAULT_SET_NAME {
                self.ids.insert(set.to_owned());
                self.deletions
                    .entry(set.to_owned())
                    .or_default()
                    .observe(at, head);
            }
        } else if valid_id(&head.head_rev) {
            self.ids.insert(set.to_owned());
            self.heads
                .entry(set.to_owned())
                .or_default()
                .push(HeadCandidate {
                    files: None,
                    rev_id: head.head_rev.clone(),
                    content_digest: head.content_digest.clone(),
                    device_id: doc.device_id.clone(),
                    device_name: doc.device_name.clone(),
                    set_name: head.set_name.clone(),
                    name_updated_at: head.name_updated_at,
                    compat: head.compat.clone(),
                    updated_at: head.updated_at,
                    is_local: false,
                    pinned_revs: head.pinned_revs.clone(),
                });
        }
    }
}

impl Deletion {
    fn observe(&mut self, at: u64, head: &RemoteSetHead) {
        self.at = self.at.max(at);
        // Earlier clients did not include a revision in a deletion.
        if !valid_id(&head.head_rev) || !valid_sha256(&head.content_digest) {
            return;
        }
        let evidence = AncestorRef {
            rev_id: head.head_rev.clone(),
            content_digest: head.content_digest.clone(),
        };
        if !self.heads.contains(&evidence) {
            self.heads.push(evidence);
        }
    }
}

impl Pass<'_> {
    fn sync_sets(&mut self, report: &mut GameSyncReport) -> Result<(), String> {
        let frontier = Frontier::collect(&self.snap, &self.state, &self.docs);
        for ssid in &frontier.ids {
            let mut outcome =
                self.sync_set(ssid, &frontier)
                    .unwrap_or_else(|reason| SetSyncOutcome::Skipped {
                        sync_set_id: ssid.clone(),
                        reason,
                    });
            if let SetSyncOutcome::Conflict(conflict) = &mut outcome {
                conflict.observed_heads = conflict.snapshot(&self.docs)?;
            }
            report.outcomes.push(outcome);
        }
        Ok(())
    }

    fn sync_set(&mut self, ssid: &str, frontier: &Frontier) -> Result<SetSyncOutcome, String> {
        let snap = &self.snap;
        let plan = planning::Plan {
            data_dir: self.roots.data_dir,
            game_id: &self.game.id,
            work_key: &snap.work_key,
            ssid,
            local_snap: snap.local_sets.get(ssid),
            remote_cands: frontier.heads.get(ssid).map_or(&[], Vec::as_slice),
            remote_deletion: frontier.deletions.get(ssid),
            has_pending_tx: snap.has_pending_tx,
            is_temporary_active: snap.is_temporary_active,
            identity: &snap.identity,
            transport: self.transport,
            working_state: &mut self.state,
            self_doc: &mut self.doc,
            dirty_self_doc: &mut self.dirty,
        };
        let (staged, incoming) = plan.stage()?;
        let received = incoming.report(snap.local_sets.get(ssid), ssid);
        let commit = commit::Context {
            game: self.game,
            work: &snap.work_key,
            set: ssid,
            roots: self.roots,
            reg_io: self.reg_io,
            is_game_running: self.is_game_running,
            activity: self.activity,
            state: &mut self.state,
            doc: &mut self.doc,
            dirty: &mut self.dirty,
        };
        let outcome = commit.apply(staged, incoming)?;
        if matches!(
            outcome,
            SetSyncOutcome::UpToDate { .. } | SetSyncOutcome::Pushed { .. }
        ) {
            Ok(received.unwrap_or(outcome))
        } else {
            Ok(outcome)
        }
    }

    fn publish(
        &mut self,
        outcomes: &[SetSyncOutcome],
        self_ckey: &str,
        initial_key: &str,
    ) -> Result<Option<HeadPut>, String> {
        let data_dir = self.roots.data_dir;
        let mut dirty_self_doc = self.dirty;
        // Local inboxes have no outgoing index and cannot issue receipts.
        if self.transport.is_local_only() {
            return Ok(None);
        }
        if !outcomes.iter().any(|outcome| {
            matches!(
                outcome,
                SetSyncOutcome::Conflict(_)
                    | SetSyncOutcome::CompatForkRequired(_)
                    | SetSyncOutcome::Skipped { .. }
            )
        }) {
            dirty_self_doc |= migration::retire(
                &self.state,
                [self_ckey, initial_key],
                &self.game.id,
                &self.snap.work_key,
                &mut self.doc,
            );
        }
        if !dirty_self_doc {
            return Ok(None);
        }
        portable::project(&mut self.doc, &self.state, self.transport.protected());
        portable::upload(data_dir, self.transport, &self.doc)?;
        prepare_publication(
            data_dir,
            &mut self.doc,
            self.transport,
            &self.game.id,
            &self.snap.work_key,
        )?;
        let seen = Seen::of(self.state.remote_head_cache.get(self_ckey));
        self.transport
            .put_work_heads(&self.doc, seen, &self.snap.work_key)
            .map(Some)
    }

    fn finish(mut self, mut report: GameSyncReport) -> Result<(GameSyncReport, bool), String> {
        let self_ckey = cache_key(self.transport.transport_id(), &self.snap.identity.device_id);
        let initial_key = cache_key(
            self.transport.initial_transport_id(),
            &self.snap.identity.device_id,
        );
        let put = self.publish(&report.outcomes, &self_ckey, &initial_key)?;
        let raced = put == Some(HeadPut::Changed);
        report.head_published = matches!(put, Some(HeadPut::Written(_)));
        report.work_key = Some(self.snap.work_key.clone());
        self.remember(&report.outcomes, self_ckey, initial_key, put)?;
        Ok((report, !raced))
    }

    fn remember(
        self,
        outcomes: &[SetSyncOutcome],
        self_ckey: String,
        initial_key: String,
        put: Option<HeadPut>,
    ) -> Result<(), String> {
        let data_dir = self.roots.data_dir;
        let Self {
            game,
            transport,
            snap,
            state: working_state,
            docs: ref remote_docs,
            doc: self_doc,
            ..
        } = self;
        with_sync_state_mut(data_dir, |state| {
            // Passive snapshots are visible to LAN readers even before publication.
            if transport.is_local_only()
                && outcomes.iter().any(|o| {
                    matches!(
                        o,
                        SetSyncOutcome::Pulled { .. }
                            | SetSyncOutcome::CreatedLocalSet { .. }
                            | SetSyncOutcome::DeletedLocalSet { .. }
                    )
                })
            {
                state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
            }
            if transport.protected() {
                history::receive(
                    state,
                    game,
                    &snap.work_key,
                    remote_docs,
                    &snap.identity.device_id,
                );
            }
            for (k, v) in working_state.set_ancestors {
                state.set_ancestors.insert(k, v);
            }
            merge_deletions(state, working_state.tombstones, working_state.deleted_heads);
            // A failed manifest must not pin that device's sequence above a
            // later recovery from a known good repository snapshot.
            if !outcomes.iter().any(
            |o| matches!(o, SetSyncOutcome::Skipped {reason,..} if !is_benign_skip_reason(reason)),
        ) {
            state
                .remote_head_cache
                .extend(working_state.remote_head_cache);
        }
            for (t, set) in working_state.published_pinned_revs {
                state
                    .published_pinned_revs
                    .entry(t)
                    .or_default()
                    .extend(set);
            }
            if let Some(put) = put
                && !transport.is_local_only()
            {
                if matches!(put, HeadPut::Written(_)) {
                    migration::acknowledge(state, &initial_key, &self_doc);
                }
                remember_put(state, self_ckey, put, self_doc);
            }
        })
    }
}
fn merge_deletions(
    state: &mut SyncLocalState,
    tombstones: BTreeMap<String, BTreeMap<String, u64>>,
    heads: BTreeMap<String, AncestorRef>,
) {
    for (wk, map) in tombstones {
        let entry = state.tombstones.entry(wk.clone()).or_default();
        for (ssid, ts) in map {
            let key = scope_key(&wk, &ssid);
            if entry.get(&ssid).is_none_or(|old| *old <= ts) {
                entry.insert(ssid, ts);
                if let Some(head) = heads.get(&key) {
                    state.deleted_heads.insert(key, head.clone());
                }
            }
        }
    }
}
