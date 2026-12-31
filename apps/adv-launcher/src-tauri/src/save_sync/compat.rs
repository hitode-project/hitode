//! Compatibility choices use the same publication path. Only a fork
//! needs a new immutable revision in the destination repository.
use super::*;

const RUNNING: &str = "cannot resolve compatibility mismatch while a game is running";

/// Resolves a `CompatMismatch` either by forking the incompatible remote save
/// into an independent save set or by explicitly accepting it into the local set.
pub fn resolve_compat_mismatch_core(
    game: &LibraryGame,
    mismatch: &CompatMismatch,
    resolution: &CompatResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    transport: &dyn SyncTransport,
    is_game_running: &dyn Fn() -> bool,
) -> Result<SetSyncOutcome, String> {
    let _op_guard = lock_sync_op();
    let data_dir = roots.data_dir;
    let identity = preflight(data_dir, &game.id, mismatch, is_game_running)?;

    // Unlock and verify the remote revision outside the profile lock.
    transport.ensure_existing_repo()?;
    let digest = mismatch
        .remote_digest
        .as_deref()
        .ok_or("compatibility choice is stale; re-sync before resolving")?;
    let (remote, blobs_downloaded) = download_revision_and_blobs(
        data_dir,
        transport,
        &mismatch.remote_rev_id,
        &mismatch.work_key,
        &mismatch.sync_set_id,
        Some(digest),
    )?;
    let choice = Choice {
        data_dir,
        game,
        mismatch,
        identity,
        remote,
        transport,
    };
    match resolution {
        CompatResolution::ForkRemote { fork_set_name } => {
            let (meta, set, rev) = choice.fork(fork_set_name.as_deref(), library::now())?;
            choice.publish(&meta, &rev, Destination::Fork(&set))?;
            Ok(SetSyncOutcome::CreatedLocalSet {
                sync_set_id: set,
                local_set_id: meta.set_id,
                set_name: meta.name,
                rev_id: rev.rev_id,
                from_device_name: mismatch.remote_device_name.clone(),
                blobs_downloaded,
            })
        }
        CompatResolution::AcceptIntoSet => {
            let (meta, rev, materialized) = choice.accept(roots, reg_io, is_game_running)?;
            choice.publish(&meta, &rev, Destination::Existing)?;
            Ok(SetSyncOutcome::Pulled {
                sync_set_id: mismatch.sync_set_id.clone(),
                local_set_id: meta.set_id,
                rev_id: rev.rev_id,
                from_device_name: mismatch.remote_device_name.clone(),
                blobs_downloaded,
                materialized,
            })
        }
    }
}

fn checked_set(data: &Path, mismatch: &CompatMismatch) -> Result<SaveSetMeta, String> {
    let meta = load_set_meta(data, &mismatch.local_set_id)
        .ok_or_else(|| format!("save set not found: {}", mismatch.local_set_id))?;
    if meta.game_id != mismatch.game_id
        || meta.work_key.as_ref() != Some(&mismatch.work_key)
        || meta.sync_set_id.as_ref() != Some(&mismatch.sync_set_id)
        || meta.head_rev != mismatch.expected_local_head_rev
    {
        return Err("compatibility mismatch is stale; re-sync before resolving".into());
    }
    Ok(meta)
}

fn preflight(
    data: &Path,
    game: &str,
    mismatch: &CompatMismatch,
    running: &dyn Fn() -> bool,
) -> Result<DeviceIdentity, String> {
    let _guard = saves::lock_profiles();
    if running() {
        return Err(RUNNING.into());
    }
    if game != mismatch.game_id {
        return Err("save set does not belong to this game".into());
    }
    if load_pending_tx(data, game).is_some() {
        return Err("game has an interrupted save transaction".into());
    }
    checked_set(data, mismatch)?;
    load_or_create_device_identity(data).map_err(|e| e.to_string())
}

struct Choice<'a> {
    data_dir: &'a Path,
    game: &'a LibraryGame,
    mismatch: &'a CompatMismatch,
    identity: DeviceIdentity,
    remote: RemoteRevision,
    transport: &'a dyn SyncTransport,
}

enum Destination<'a> {
    Existing,
    Fork(&'a str),
}

impl Choice<'_> {
    fn fork(
        &self,
        requested: Option<&str>,
        now: u64,
    ) -> Result<(SaveSetMeta, String, SaveRevision), String> {
        let _guard = saves::lock_profiles();
        let base_name = load_set_meta(self.data_dir, &self.mismatch.local_set_id)
            .map(|m| m.name)
            .unwrap_or_else(|| DEFAULT_SET_NAME.to_owned());
        let name = format_fork_name(&base_name, &self.mismatch.remote_device_name, requested);
        let remote = &self.remote;
        create_or_reuse_fork_set(
            self.data_dir,
            &self.game.id,
            &self.mismatch.work_key,
            name,
            remote.groups.clone(),
            remote.registry_groups.clone(),
            remote.total_bytes,
            remote.content_digest.clone(),
            remote.compat.clone(),
            (&remote.origin_device_id, &remote.origin_device_name),
            now,
            &self.mismatch.sync_set_id,
        )
    }

    fn accept(
        &self,
        roots: &HostRoots<'_>,
        reg_io: &dyn RegistryIo,
        running: &dyn Fn() -> bool,
    ) -> Result<(SaveSetMeta, SaveRevision, bool), String> {
        let _guard = saves::lock_profiles();
        if running() {
            return Err(RUNNING.into());
        }
        let set = &self.mismatch.local_set_id;
        let mut index = prepare_pull(self.game, &self.mismatch.work_key, set, roots, reg_io)?;
        if (index.active_set_id == *set) != self.mismatch.is_active {
            return Err("save selection changed; re-sync before resolving".into());
        }
        let mut meta = checked_set(self.data_dir, self.mismatch)?;
        if self.mismatch.is_active {
            let live =
                compute_launch_fingerprint(&roots.game_folder.join(roots.exe), roots.codepage)
                    .map_err(|e| format!("fingerprint executable: {e}"))?;
            if Some(&live) != self.mismatch.local_compat.as_ref() {
                return Err("executable changed; re-sync before resolving".into());
            }
            index.by_launch_key.insert(live.key(), set.clone());
            meta.compat = Some(live);
        }
        let rev = remote_to_local_revision(&self.remote, &meta.set_id);
        let ctx = ApplyCtx {
            index: &index,
            game_id: &self.game.id,
            op: ApplyOp::AcceptEdition,
            roots,
            reg_io,
        };
        let materialized = apply_local_synced_revision(&ctx, &mut meta, &rev, &self.remote)?;
        Ok((meta, rev, materialized))
    }

    fn publish(
        &self,
        meta: &SaveSetMeta,
        rev: &SaveRevision,
        dest: Destination<'_>,
    ) -> Result<(), String> {
        let mut snapshot = load_sync_state(self.data_dir)?;
        let mut doc = fetch_self_device_heads(
            self.transport,
            &self.identity,
            &mut snapshot.remote_head_cache,
        )?;
        let work = &self.mismatch.work_key;
        let (set, ancestors): (&str, &[AncestorRef]) = match dest {
            Destination::Existing => (&self.mismatch.sync_set_id, &self.remote.recent_ancestors),
            Destination::Fork(set) => (set, &[]),
        };
        let head = AncestorRef {
            rev_id: rev.rev_id.clone(),
            content_digest: rev.content_digest.clone(),
        };
        let recent = record_lineage_in_state(&mut snapshot, work, set, head, &[], ancestors);
        if matches!(dest, Destination::Fork(_)) {
            let ctx = UploadContext {
                data_dir: self.data_dir,
                transport: self.transport,
                identity: &self.identity,
                work_key: work,
                sync_set_id: set,
            };
            upload_revision_and_blobs(&ctx, rev, meta, recent, SyncRevisionKind::Head)?;
        }
        doc.works.entry(work.clone()).or_default().insert(
            set.to_owned(),
            build_remote_set_head(set, meta, &rev.rev_id, &rev.content_digest, Vec::new()),
        );
        self.publish_heads(snapshot, doc, dest)
    }

    fn publish_heads(
        &self,
        snapshot: SyncLocalState,
        mut doc: DeviceHeadsDoc,
        dest: Destination<'_>,
    ) -> Result<(), String> {
        let work = &self.mismatch.work_key;
        prepare_publication(self.data_dir, &mut doc, self.transport, &self.game.id, work)?;
        let key = cache_key(self.transport.transport_id(), &self.identity.device_id);
        let seen = Seen::of(snapshot.remote_head_cache.get(&key));
        let put = if self.transport.is_local_only() {
            None
        } else {
            Some(self.transport.put_work_heads(&doc, seen, work)?)
        };
        with_sync_state_mut(self.data_dir, |state| {
            if matches!(dest, Destination::Fork(_)) {
                state
                    .forked_compat_revs
                    .entry(scope_key(work, &self.mismatch.sync_set_id))
                    .or_default()
                    .insert(self.mismatch.remote_rev_id.clone());
            }
            state.set_ancestors.extend(snapshot.set_ancestors);
            if let Some(put) = put {
                remember_put(state, key, put, doc);
            }
        })
    }
}
