//! Conflict resolution keeps local locks out of network calls. Each fork
//! is durable and reusable before its source becomes an ancestor of the merge.
use super::*;

type SavedBranch = (SaveSetMeta, String, SaveRevision);
type Branches = HashMap<String, RemoteRevision>;

/// Resolves a `SyncConflict` with three-phase locking and stale-conflict protection.
pub fn resolve_conflict_core(
    game: &LibraryGame,
    conflict: &SyncConflict,
    resolution: &ConflictResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
) -> Result<ConflictResolutionResult, String> {
    let _op_guard = lock_sync_op();
    let data_dir = roots.data_dir;

    if conflict.game_id != game.id || conflict.remote_branches.len() > MAX_CONFLICT_BRANCHES {
        return Err("sync conflict is stale; re-sync before resolving".into());
    }
    if conflict.kind == ConflictKind::RemoteDivergence
        && matches!(
            resolution,
            ConflictResolution::KeepLocal | ConflictResolution::KeepBoth { .. }
        )
    {
        return Err(
            "local save is behind remote branches; choose UseRemote or KeepAllRemote".into(),
        );
    }

    let (identity, local, mut state) =
        capture_choice(game, roots, reg_io, conflict, is_game_running)?;
    let (remotes, primary) = download_choices(data_dir, transport, conflict, resolution)?;
    let mut doc = conflict.recheck(transport, &identity, &mut state)?;
    doc.device_name.clone_from(&identity.device_name);
    doc.platform.clone_from(&identity.platform);
    let plan = MergePlan {
        conflict,
        resolution,
        identity: &identity,
        local: local.as_ref(),
        remotes: &remotes,
        primary: &primary,
    };
    let committed = plan.commit(game, roots, reg_io, is_game_running)?;
    plan.publish(data_dir, transport, state, doc, committed)
}

fn capture_choice(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    conflict: &SyncConflict,
    is_game_running: &dyn Fn() -> bool,
) -> Result<(DeviceIdentity, Option<SaveRevision>, SyncLocalState), String> {
    let data_dir = roots.data_dir;
    let _guard = saves::lock_profiles();
    if is_game_running() {
        return Err("cannot resolve sync conflict while a game is running".into());
    }
    if load_pending_tx(data_dir, &game.id).is_some() {
        return Err(
                "a previous save operation for this game did not finish; recover it before resolving sync conflicts"
                    .into(),
            );
    }
    let identity = load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    let index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
        .map_err(|e| e.to_string())?;
    refresh_active_local_head(game, &index, roots, reg_io, &identity)?;

    let local_rev = if let Some(ref set_id) = conflict.local_set_id {
        let meta = load_set_meta(data_dir, set_id)
            .ok_or_else(|| format!("save set not found: {set_id}"))?;
        if meta.head_rev != conflict.expected_local_head_rev {
            return Err("sync conflict is stale; re-sync before resolving".into());
        }
        if let Some(ref l) = conflict.local {
            let rev = load_revision(data_dir, &meta.set_id, &l.rev_id)
                .ok_or_else(|| format!("missing local revision: {}", l.rev_id))?;
            Some(rev)
        } else {
            None
        }
    } else {
        None
    };

    Ok((identity, local_rev, load_sync_state(data_dir)?))
}

fn download_choices(
    data_dir: &Path,
    transport: &dyn SyncTransport,
    conflict: &SyncConflict,
    resolution: &ConflictResolution,
) -> Result<(Branches, String), String> {
    transport.ensure_existing_repo()?;
    let mut remote_revs: HashMap<String, RemoteRevision> = HashMap::new();
    for branch in &conflict.remote_branches {
        let (rrev, _) = download_revision_and_blobs(
            data_dir,
            transport,
            &branch.rev_id,
            &conflict.work_key,
            &conflict.sync_set_id,
            Some(&branch.content_digest),
        )?;
        if rrev.content_digest != branch.content_digest {
            return Err("sync conflict is stale; remote revision digest changed".into());
        }
        remote_revs.insert(branch.rev_id.clone(), rrev);
    }

    let primary_remote_id = match resolution {
        ConflictResolution::UseRemote { rev_id } => rev_id
            .clone()
            .or_else(|| conflict.remote_branches.first().map(|b| b.rev_id.clone()))
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
        ConflictResolution::KeepBoth { remote_rev_id, .. } => remote_rev_id
            .clone()
            .or_else(|| conflict.remote_branches.first().map(|b| b.rev_id.clone()))
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
        ConflictResolution::KeepAllRemote { launch_rev_id, .. } => launch_rev_id.clone(),
        ConflictResolution::KeepLocal => conflict
            .remote_branches
            .first()
            .map(|b| b.rev_id.clone())
            .ok_or_else(|| "no remote branch in conflict".to_owned())?,
    };
    if !remote_revs.contains_key(&primary_remote_id) {
        return Err(format!(
            "selected remote revision {primary_remote_id} is not in this conflict"
        ));
    }

    Ok((remote_revs, primary_remote_id))
}

struct MergePlan<'a> {
    conflict: &'a SyncConflict,
    resolution: &'a ConflictResolution,
    identity: &'a DeviceIdentity,
    local: Option<&'a SaveRevision>,
    remotes: &'a Branches,
    primary: &'a str,
}

struct Committed {
    meta: SaveSetMeta,
    merged: SaveRevision,
    active: String,
    forks: Vec<SavedBranch>,
}

impl MergePlan<'_> {
    fn commit(
        &self,
        game: &LibraryGame,
        roots: &HostRoots<'_>,
        reg_io: &dyn RegistryIo,
        is_game_running: &dyn Fn() -> bool,
    ) -> Result<Committed, String> {
        let data_dir = roots.data_dir;
        let conflict = self.conflict;
        let now = library::now();
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot resolve sync conflict while a game is running".into());
        }
        if load_pending_tx(data_dir, &game.id).is_some() {
            return Err("game has an interrupted save transaction".into());
        }
        let index = ensure_game_sets(data_dir, &game.id, Some(conflict.work_key.clone()))
            .map_err(|e| e.to_string())?;

        refresh_active_local_head(game, &index, roots, reg_io, self.identity)?;
        let mut meta = self.target(data_dir, &index)?;
        let is_active = index.active_set_id == meta.set_id;
        let local_wins = matches!(
            self.resolution,
            ConflictResolution::KeepLocal
                | ConflictResolution::KeepBoth {
                    launch_side: ConflictSide::Local,
                    ..
                }
        );
        if !local_wins && is_active {
            let live =
                compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage)
                    .ok()
                    .or_else(|| meta.compat.clone());
            if compat_mismatches(live.as_ref(), self.remotes[self.primary].compat.as_ref()) {
                return Err("selected remote branch has an incompatible executable fingerprint and cannot overwrite the active save set; keep local or fork instead".into());
            }
        }
        // The old head remains authoritative until every requested copy is
        // indexed. Retrying after interruption reuses each completed copy.
        let forks = self.save_forks(data_dir, &meta, now)?;
        let merged = self.merge_revision(&meta, local_wins, now)?;
        if local_wins {
            save_revision(data_dir, &merged).map_err(|e| e.to_string())?;
            meta.head_rev = Some(merged.rev_id.clone());
            meta.updated_at = now;
            save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;
        } else {
            let ctx = ApplyCtx {
                index: &index,
                game_id: &game.id,
                op: ApplyOp::Resolve,
                roots,
                reg_io,
            };
            apply_local_synced_revision(&ctx, &mut meta, &merged, &self.remotes[self.primary])?;
        }
        if conflict.local_set_id.is_none() {
            link_complete_set(data_dir, &meta)?;
        }
        Ok(Committed {
            meta,
            merged,
            active: index.active_set_id,
            forks,
        })
    }

    fn target(&self, data: &Path, index: &GameSaveSets) -> Result<SaveSetMeta, String> {
        let conflict = self.conflict;
        let mut found = find_sync_set(data, index, &conflict.sync_set_id)?;
        if found.as_ref().map(|m| &m.set_id) != conflict.local_set_id.as_ref()
            || found.as_ref().and_then(|m| m.head_rev.as_ref())
                != conflict.expected_local_head_rev.as_ref()
        {
            return Err("sync conflict is stale; re-sync before resolving".into());
        }
        if let Some(meta) = found.take() {
            return Ok(meta);
        }
        let mut meta = save_sets::new_set_meta(
            &conflict.game_id,
            Some(conflict.work_key.clone()),
            conflict.set_name.clone(),
            Default::default(),
            self.remotes[self.primary].compat.clone(),
        )?;
        meta.sync_set_id = Some(conflict.sync_set_id.clone());
        Ok(meta)
    }

    fn frontier(&self) -> Vec<AncestorRef> {
        let mut parents = Vec::new();
        if let Some(local) = self.local {
            parents.push(AncestorRef {
                rev_id: local.rev_id.clone(),
                content_digest: local.content_digest.clone(),
            });
        }
        parents.extend(self.conflict.remote_branches.iter().map(|r| AncestorRef {
            rev_id: r.rev_id.clone(),
            content_digest: r.content_digest.clone(),
        }));
        parents
    }

    fn merge_revision(
        &self,
        meta: &SaveSetMeta,
        local_wins: bool,
        now: u64,
    ) -> Result<SaveRevision, String> {
        let mut rev = if local_wins {
            self.local
                .ok_or("local branch missing for KeepLocal")?
                .clone()
        } else {
            remote_to_local_revision(&self.remotes[self.primary], &meta.set_id)
        };
        let winner = std::mem::replace(&mut rev.rev_id, new_random_id("rev"));
        rev.extra_parents = self
            .frontier()
            .into_iter()
            .map(|a| a.rev_id)
            .filter(|id| id != &winner)
            .collect();
        rev.parent_rev = Some(winner);
        rev.kind = RevisionKind::ActiveHead;
        rev.pinned = false;
        rev.label = None;
        rev.created_at = now;
        // Keep the winning bytes' origin across manual and background sync.
        if local_wins {
            rev.origin_device_id = Some(self.identity.device_id.clone());
            rev.origin_device_name = Some(self.identity.device_name.clone());
        }
        Ok(rev)
    }

    fn save_forks(
        &self,
        data_dir: &Path,
        meta: &SaveSetMeta,
        now: u64,
    ) -> Result<Vec<SavedBranch>, String> {
        let mut forks = Vec::new();
        let names = match self.resolution {
            ConflictResolution::KeepLocal | ConflictResolution::UseRemote { .. } => {
                return Ok(forks);
            }
            ConflictResolution::KeepAllRemote { fork_set_names, .. } => Some(fork_set_names),
            ConflictResolution::KeepBoth {
                launch_side,
                fork_set_name,
                ..
            } => {
                if *launch_side == ConflictSide::Remote {
                    let local = self.local.ok_or("missing local fork")?;
                    let name = format_fork_name(
                        &meta.name,
                        &self.identity.device_name,
                        fork_set_name.as_deref(),
                    );
                    forks.push(create_or_reuse_fork_set(
                        data_dir,
                        &meta.game_id,
                        &self.conflict.work_key,
                        name,
                        local.groups.clone(),
                        local.registry_groups.clone(),
                        local.total_bytes,
                        local.content_digest.clone(),
                        meta.compat.clone(),
                        (&self.identity.device_id, &self.identity.device_name),
                        now,
                        &self.conflict.sync_set_id,
                    )?);
                }
                None
            }
        };
        for branch in &self.conflict.remote_branches {
            let chosen = branch.rev_id == self.primary;
            let custom = match self.resolution {
                ConflictResolution::KeepBoth {
                    launch_side,
                    fork_set_name,
                    ..
                } => {
                    if chosen && *launch_side == ConflictSide::Remote {
                        continue;
                    }
                    fork_set_name.as_deref().filter(|_| chosen)
                }
                _ if chosen => continue,
                _ => names
                    .and_then(|m| m.get(&branch.rev_id))
                    .map(String::as_str),
            };
            let name = format_fork_name(&meta.name, &branch.device_name, custom);
            let r = &self.remotes[&branch.rev_id];
            forks.push(create_or_reuse_fork_set(
                data_dir,
                &meta.game_id,
                &self.conflict.work_key,
                name,
                r.groups.clone(),
                r.registry_groups.clone(),
                r.total_bytes,
                r.content_digest.clone(),
                r.compat.clone(),
                (&r.origin_device_id, &r.origin_device_name),
                now,
                &self.conflict.sync_set_id,
            )?);
        }
        Ok(forks)
    }

    fn remember_merge(
        &self,
        ctx: &UploadContext<'_>,
        state_snap: &mut SyncLocalState,
        merged: &SaveRevision,
    ) -> Result<Vec<AncestorRef>, String> {
        let conflict = self.conflict;
        let older = state_snap
            .set_ancestors
            .get(&scope_key(&conflict.work_key, &conflict.sync_set_id))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let combined = interleaved(
            std::iter::once(older).chain(
                conflict
                    .remote_branches
                    .iter()
                    .map(|b| self.remotes[&b.rev_id].recent_ancestors.as_slice()),
            ),
        );
        let recent = record_lineage_in_state(
            state_snap,
            ctx.work_key,
            ctx.sync_set_id,
            reference(merged),
            &self.frontier(),
            &combined,
        );
        // The next sync can repeat an interrupted publication.
        let key = scope_key(ctx.work_key, ctx.sync_set_id);
        with_sync_state_mut(ctx.data_dir, |state| {
            state
                .set_ancestors
                .insert(key.clone(), state_snap.set_ancestors[&key].clone());
        })?;
        Ok(recent)
    }

    fn publish(
        &self,
        data_dir: &Path,
        transport: &dyn SyncTransport,
        mut state_snap: SyncLocalState,
        mut self_doc: DeviceHeadsDoc,
        committed: Committed,
    ) -> Result<ConflictResolutionResult, String> {
        let Committed {
            meta,
            merged,
            active,
            forks,
        } = committed;
        let conflict = self.conflict;
        let identity = self.identity;
        let ctx = UploadContext {
            data_dir,
            transport,
            identity,
            work_key: &conflict.work_key,
            sync_set_id: &conflict.sync_set_id,
        };
        let recent = self.remember_merge(&ctx, &mut state_snap, &merged)?;
        add_branch(&ctx, &mut self_doc, &merged, &meta, recent)?;
        let mut fork_set_ids = Vec::new();
        for (fork, id, rev) in forks {
            let recent = record_lineage_in_state(
                &mut state_snap,
                ctx.work_key,
                &id,
                reference(&rev),
                &[],
                &[],
            );
            let fork_ctx = UploadContext {
                sync_set_id: &id,
                ..ctx
            };
            add_branch(&fork_ctx, &mut self_doc, &rev, &fork, recent)?;
            fork_set_ids.push(fork.set_id);
        }
        prepare_publication(
            data_dir,
            &mut self_doc,
            transport,
            &conflict.game_id,
            &conflict.work_key,
        )?;
        let self_ckey = cache_key(transport.transport_id(), &identity.device_id);
        let seen = Seen::of(state_snap.remote_head_cache.get(&self_ckey));
        let put = if transport.is_local_only() {
            None
        } else {
            match transport.put_work_heads(&self_doc, seen, &conflict.work_key)? {
                HeadPut::Changed => {
                    return Err("sync conflict is stale; re-sync before resolving".into());
                }
                written => Some(written),
            }
        };
        with_sync_state_mut(data_dir, |state| {
            for (k, v) in state_snap.set_ancestors {
                state.set_ancestors.insert(k, v);
            }
            if let Some(put) = put {
                remember_put(state, self_ckey, put, self_doc);
            }
        })?;

        Ok(ConflictResolutionResult {
            merged_rev_id: merged.rev_id,
            active_set_id: active,
            fork_set_ids,
        })
    }
}

fn reference(rev: &SaveRevision) -> AncestorRef {
    AncestorRef {
        rev_id: rev.rev_id.clone(),
        content_digest: rev.content_digest.clone(),
    }
}

fn add_branch(
    ctx: &UploadContext<'_>,
    doc: &mut DeviceHeadsDoc,
    rev: &SaveRevision,
    meta: &SaveSetMeta,
    recent: Vec<AncestorRef>,
) -> Result<(), String> {
    upload_revision_and_blobs(ctx, rev, meta, recent, SyncRevisionKind::Head)?;
    doc.works
        .entry(ctx.work_key.to_owned())
        .or_default()
        .insert(
            ctx.sync_set_id.to_owned(),
            build_remote_set_head(
                ctx.sync_set_id,
                meta,
                &rev.rev_id,
                &rev.content_digest,
                Vec::new(),
            ),
        );
    Ok(())
}

/// Captures the live active save set and, if any connected remote transport holds
/// a different head for the same `(work_key, sync_set_id)`, records a local
/// superseding merge revision whose `extra_parents` cover those remote heads.
/// A subsequent sync pass then fast-forwards every repository to the local
/// snapshot while keeping prior remote revisions in history.
pub fn overwrite_remote_with_local_core(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transports: &[&dyn SyncTransport],
    is_game_running: &dyn Fn() -> bool,
) -> Result<String, String> {
    let _op_guard = lock_sync_op();
    let data_dir = roots.data_dir;

    let (identity, work_key, sync_set_id, set_id, local_rev, graph) = {
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot overwrite cloud saves while a game is running".into());
        }
        if load_pending_tx(data_dir, &game.id).is_some() {
            return Err(
                "a previous save operation for this game did not finish; recover it before syncing"
                    .into(),
            );
        }
        let identity = load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
        let state = load_sync_state(data_dir)?;
        let work_key = resolve_work_key(game, &state, &identity.device_id, Some(roots.game_folder))
            .ok_or_else(|| "link a work or set a work key before syncing".to_owned())?;
        let index = ensure_game_sets(data_dir, &game.id, Some(work_key.clone()))
            .map_err(|e| e.to_string())?;
        if index.temporary_revert_to.is_some() {
            return Err("cannot overwrite cloud saves from a temporary save set".into());
        }
        let pre_meta = load_set_meta(data_dir, &index.active_set_id)
            .ok_or_else(|| format!("save set not found: {}", index.active_set_id))?;
        let has_tracked = pre_meta.profile.locations.iter().any(|l| l.enabled)
            || pre_meta
                .profile
                .registry_keys
                .iter()
                .any(|r| r.enabled && !r.shared_conflict);
        if !has_tracked {
            return Err("no_local_saves".into());
        }
        refresh_active_local_head(game, &index, roots, reg_io, &identity)?;
        let mut meta = load_set_meta(data_dir, &index.active_set_id)
            .ok_or_else(|| format!("save set not found: {}", index.active_set_id))?;
        let head_id = meta
            .head_rev
            .clone()
            .ok_or_else(|| "no_local_saves".to_owned())?;
        if meta.suppressed_push_rev.as_deref() == Some(head_id.as_str()) {
            return Err("cannot overwrite cloud saves from a reverted temporary snapshot".into());
        }
        let local_rev = load_revision(data_dir, &meta.set_id, &head_id)
            .ok_or_else(|| format!("missing local revision: {head_id}"))?;
        let sync_set_id = ensure_sync_set_id(data_dir, &index, &mut meta)?;
        let set_id = meta.set_id.clone();

        let mut graph = LineageGraph::default();
        for rev in list_set_revisions(data_dir, &set_id) {
            graph.add_local_rev(&rev);
        }
        if let Some(known) = state.set_ancestors.get(&scope_key(&work_key, &sync_set_id)) {
            graph.add_chain_ancestors(&local_rev.rev_id, known);
        }

        (identity, work_key, sync_set_id, set_id, local_rev, graph)
    };

    let mut remote_heads: Vec<AncestorRef> = Vec::new();
    let mut remote_ancestors: Vec<AncestorRef> = Vec::new();
    let mut seen_revs: HashSet<String> = HashSet::from([local_rev.rev_id.clone()]);
    for transport in transports {
        let devices = match transport.list_devices() {
            Ok(d) => d,
            Err(err) if transport.is_local_only() => {
                let _ = err;
                continue;
            }
            Err(err) => return Err(err),
        };
        for dev_id in devices {
            let doc = match transport.get_device_heads(&dev_id, None) {
                Ok(HeadFetchResult::Fetched { doc, .. }) => doc,
                Ok(HeadFetchResult::NotFound | HeadFetchResult::NotModified) => continue,
                Err(_) if transport.is_local_only() => continue,
                Err(err) => return Err(err),
            };
            let Some(head) = doc
                .works
                .get(&work_key)
                .and_then(|sets| sets.get(&sync_set_id))
            else {
                continue;
            };
            if head.deleted_at.is_some() {
                continue;
            }
            if !valid_id(&head.head_rev) || !valid_sha256(&head.content_digest) {
                continue;
            }
            if graph.is_ancestor(&head.head_rev, &local_rev.rev_id) {
                continue;
            }
            if seen_revs.insert(head.head_rev.clone()) {
                remote_heads.push(AncestorRef {
                    rev_id: head.head_rev.clone(),
                    content_digest: head.content_digest.clone(),
                });
                if let Ok(Some(rrev)) = fetch_remote_revision_cached(
                    data_dir,
                    *transport,
                    &head.head_rev,
                    &work_key,
                    &sync_set_id,
                    Some(&head.content_digest),
                ) {
                    remote_ancestors.extend(rrev.recent_ancestors);
                }
            }
        }
    }

    if remote_heads.is_empty() {
        return Ok(local_rev.rev_id);
    }

    let now = library::now();
    let merged_id = {
        let _guard = saves::lock_profiles();
        if is_game_running() {
            return Err("cannot overwrite cloud saves while a game is running".into());
        }
        #[cfg(windows)]
        if crate::saves::windows::native(roots.drive_c)
            && crate::game_windows::game_running(game).map_err(|e| e.to_string())?
        {
            return Err("A game or file operation is already running.".into());
        }
        if crate::save_sets::has_temporary_revert(data_dir, &game.id) {
            return Err("cannot overwrite cloud saves from a temporary save set".into());
        }
        let mut meta = load_set_meta(data_dir, &set_id)
            .ok_or_else(|| format!("save set not found: {set_id}"))?;
        if meta.head_rev.as_deref() != Some(local_rev.rev_id.as_str()) {
            return Err("local save changed during overwrite; try again".into());
        }
        let mut merged = local_rev.clone();
        let prev = std::mem::replace(&mut merged.rev_id, new_random_id("rev"));
        merged.parent_rev = Some(prev);
        merged.extra_parents = remote_heads.iter().map(|r| r.rev_id.clone()).collect();
        merged.kind = RevisionKind::ActiveHead;
        merged.pinned = false;
        merged.label = None;
        merged.created_at = now;
        merged.origin_device_id = Some(identity.device_id.clone());
        merged.origin_device_name = Some(identity.device_name.clone());
        save_revision(data_dir, &merged).map_err(|e| e.to_string())?;
        meta.head_rev = Some(merged.rev_id.clone());
        meta.updated_at = now;
        save_set_meta(data_dir, &meta).map_err(|e| e.to_string())?;

        let mut frontier = Vec::with_capacity(remote_heads.len() + 1);
        frontier.push(reference(&local_rev));
        frontier.extend(remote_heads);
        let merged_ref = reference(&merged);
        with_sync_state_mut(data_dir, |state| {
            record_lineage_in_state(
                state,
                &work_key,
                &sync_set_id,
                merged_ref,
                &frontier,
                &remote_ancestors,
            );
            state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
        })?;
        merged.rev_id
    };

    Ok(merged_id)
}
