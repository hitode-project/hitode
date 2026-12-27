//! Phase three applies one prepared change at a time. No network calls run
//! under the profile lock. A failed check skips only the affected save set.
use super::*;

pub(super) enum StagedSetCommit {
    AlreadyDone(SetSyncOutcome),
    AdoptEqualDigest {
        local_set_id: String,
        expected_head_rev: Option<String>,
        remote_rev: Box<RemoteRevision>,
        new_name: Option<(String, u64)>,
    },
    ApplyRenameOnly {
        local_set_id: String,
        new_name: String,
        name_updated_at: u64,
        rev_id: Option<String>,
    },
    ApplyPull {
        local_set_id: String,
        expected_head_rev: Option<String>,
        download: Download,
    },
    CreateLocalSet(Download),
    DeleteLocalSet {
        local_set_id: String,
        expected_head_rev: String,
        evidence: AncestorRef,
        deleted_at: u64,
    },
}

impl StagedSetCommit {
    /// Import backups only for the head we intend to keep. A rejected or
    /// unresolved branch cannot contribute additional locked revisions.
    pub fn pin_source<'a>(&'a self, local: Option<&'a LocalSetSnapshot>) -> Option<&'a str> {
        match self {
            Self::AdoptEqualDigest { remote_rev, .. } => Some(&remote_rev.content_digest),
            Self::CreateLocalSet(download) | Self::ApplyPull { download, .. } => {
                Some(&download.revision.content_digest)
            }
            Self::AlreadyDone(SetSyncOutcome::Pushed { .. } | SetSyncOutcome::UpToDate { .. })
            | Self::ApplyRenameOnly { .. } => Some(&local?.head_rev.as_ref()?.content_digest),
            _ => None,
        }
    }
}

/// Downloaded while unlocked, shared by pull and first import.
pub(super) struct Download {
    from: String,
    revision: Box<RemoteRevision>,
    name: String,
    name_updated_at: u64,
    blobs: usize,
}

impl Download {
    pub fn new(source: HeadCandidate, revision: RemoteRevision, blobs: usize) -> Self {
        Self {
            from: source.device_name,
            revision: Box::new(revision),
            name: source.set_name,
            name_updated_at: source.name_updated_at,
            blobs,
        }
    }
}

pub(super) struct Context<'a> {
    pub game: &'a LibraryGame,
    pub work: &'a str,
    pub set: &'a str,
    pub roots: &'a HostRoots<'a>,
    pub reg_io: &'a dyn RegistryIo,
    pub is_game_running: &'a dyn Fn() -> bool,
    pub activity: Option<&'a crate::game_storage::Activity>,
    pub state: &'a mut SyncLocalState,
    pub doc: &'a mut DeviceHeadsDoc,
    pub dirty: &'a mut bool,
}

impl Context<'_> {
    pub fn apply(
        mut self,
        staged: StagedSetCommit,
        incoming: pins::Incoming,
    ) -> Result<SetSyncOutcome, String> {
        use StagedSetCommit::*;
        match staged {
            AlreadyDone(outcome) => {
                incoming.save_only(self.roots.data_dir)?;
                Ok(outcome)
            }
            AdoptEqualDigest {
                local_set_id,
                expected_head_rev,
                remote_rev,
                new_name,
            } => self.adopt(
                &local_set_id,
                expected_head_rev,
                &remote_rev,
                new_name,
                incoming,
            ),
            ApplyRenameOnly {
                local_set_id,
                new_name,
                name_updated_at,
                rev_id,
            } => self.rename(&local_set_id, new_name, name_updated_at, rev_id, incoming),
            ApplyPull {
                local_set_id,
                expected_head_rev,
                download,
            } => self.pull(&local_set_id, expected_head_rev, download, incoming),
            CreateLocalSet(download) => self.create(download, incoming),
            DeleteLocalSet {
                local_set_id,
                expected_head_rev,
                evidence,
                deleted_at,
            } => self.delete(local_set_id, expected_head_rev, evidence, deleted_at),
        }
    }

    fn publish(&mut self, head: RemoteSetHead) {
        self.doc
            .works
            .entry(self.work.to_owned())
            .or_default()
            .insert(self.set.to_owned(), head);
        *self.dirty = true;
    }

    fn record_head(&mut self, meta: &SaveSetMeta, remote: &RemoteRevision, pins: Vec<String>) {
        record_lineage_in_state(
            self.state,
            self.work,
            self.set,
            AncestorRef {
                rev_id: remote.rev_id.clone(),
                content_digest: remote.content_digest.clone(),
            },
            &[],
            &remote.recent_ancestors,
        );
        self.publish(build_remote_set_head(
            self.set,
            meta,
            &remote.rev_id,
            &remote.content_digest,
            pins,
        ));
    }

    fn existing(&self, local: &str) -> Result<SaveSetMeta, String> {
        load_set_meta(self.roots.data_dir, local)
            .ok_or_else(|| "local save set disappeared during sync".to_owned())
    }

    fn unchanged(&self, local: &str, expected: Option<String>) -> Result<SaveSetMeta, String> {
        let meta = self.existing(local)?;
        if meta.head_rev != expected {
            return Err("local save set changed during sync; retry".into());
        }
        Ok(meta)
    }

    fn adopt(
        &mut self,
        local: &str,
        expected: Option<String>,
        remote: &RemoteRevision,
        rename: Option<(String, u64)>,
        incoming: pins::Incoming,
    ) -> Result<SetSyncOutcome, String> {
        let _guard = saves::lock_profiles();
        let data = self.roots.data_dir;
        let mut meta = self.unchanged(local, expected)?;
        let pinned = incoming.save(data, &meta.set_id)?;
        let adopted = remote_to_local_revision(remote, &meta.set_id);
        save_revision(data, &adopted).map_err(|e| e.to_string())?;
        meta.head_rev = Some(adopted.rev_id.clone());
        if let Some((name, ts)) = rename {
            meta.name = name;
            meta.name_updated_at = ts;
        }
        save_set_meta(data, &meta).map_err(|e| e.to_string())?;
        self.record_head(&meta, remote, pinned);
        Ok(SetSyncOutcome::UpToDate {
            sync_set_id: self.set.to_owned(),
            rev_id: Some(adopted.rev_id),
        })
    }

    fn rename(
        &mut self,
        local: &str,
        name: String,
        timestamp: u64,
        rev_id: Option<String>,
        incoming: pins::Incoming,
    ) -> Result<SetSyncOutcome, String> {
        let _guard = saves::lock_profiles();
        let data = self.roots.data_dir;
        let mut meta = self.existing(local)?;
        incoming.save(data, local)?;
        if timestamp > meta.name_updated_at {
            meta.name = name;
            meta.name_updated_at = timestamp;
            save_set_meta(data, &meta).map_err(|e| e.to_string())?;
            if let Some(id) = &meta.head_rev
                && let Some(head) = load_revision(data, &meta.set_id, id)
            {
                let pins = self
                    .doc
                    .works
                    .get(self.work)
                    .and_then(|w| w.get(self.set))
                    .map(|h| h.pinned_revs.clone())
                    .unwrap_or_default();
                self.publish(build_remote_set_head(
                    self.set,
                    &meta,
                    &head.rev_id,
                    &head.content_digest,
                    pins,
                ));
            }
        }
        Ok(SetSyncOutcome::UpToDate {
            sync_set_id: self.set.to_owned(),
            rev_id,
        })
    }

    fn acquire(&self) -> Result<Option<crate::game_storage::Lease>, String> {
        match self.activity {
            Some(activity) => activity.acquire().map(Some).map_err(|_| {
                "game or file operation started during sync; skipped materialization".to_owned()
            }),
            None if (self.is_game_running)() => {
                Err("game started during sync; skipped materialization".into())
            }
            None => Ok(None),
        }
    }

    // Snapshot any manual file edits made since phase one before comparing
    // heads. The caller holds both the profile lock and the activity lease.
    fn pull_target(
        &self,
        local: &str,
        expected: Option<String>,
    ) -> Result<(SaveSetMeta, bool), String> {
        let data = self.roots.data_dir;
        if load_pending_tx(data, &self.game.id).is_some() {
            return Err("game has an interrupted save transaction; recover it first".into());
        }
        let index = ensure_game_sets(data, &self.game.id, Some(self.work.to_owned()))
            .map_err(|e| e.to_string())?;
        if index.active_set_id == local {
            let identity = load_or_create_device_identity(data).map_err(|e| e.to_string())?;
            refresh_active_local_head(self.game, &index, self.roots, self.reg_io, &identity)?;
        }
        let meta = self.unchanged(local, expected)?;
        let active = index.active_set_id == meta.set_id;
        if active && index.temporary_revert_to.is_some() {
            return Err("temporary save set active; skipped until reverted".into());
        }
        Ok((meta, active))
    }

    fn pull(
        &mut self,
        local: &str,
        expected: Option<String>,
        download: Download,
        incoming: pins::Incoming,
    ) -> Result<SetSyncOutcome, String> {
        let _guard = saves::lock_profiles();
        let _lease = self.acquire()?;
        let (mut meta, is_active) = self.pull_target(local, expected)?;
        if self.set != DEFAULT_SET_NAME
            && !download.name.trim().is_empty()
            && download.name_updated_at >= meta.name_updated_at
        {
            meta.name = download.name;
            meta.name_updated_at = download.name_updated_at;
        }
        let remote = &download.revision;
        let revision = remote_to_local_revision(remote, &meta.set_id);
        let ctx = ApplyCtx {
            game_id: &self.game.id,
            is_active,
            op: "sync-pull",
            roots: self.roots,
            reg_io: self.reg_io,
        };
        let pinned = incoming.save(self.roots.data_dir, &meta.set_id)?;
        let materialized = apply_local_synced_revision(&ctx, &mut meta, &revision, remote)?;
        self.record_head(&meta, remote, pinned);
        Ok(SetSyncOutcome::Pulled {
            sync_set_id: self.set.to_owned(),
            local_set_id: meta.set_id,
            rev_id: revision.rev_id,
            from_device_name: download.from,
            blobs_downloaded: download.blobs,
            materialized,
        })
    }

    fn create(
        &mut self,
        download: Download,
        incoming: pins::Incoming,
    ) -> Result<SetSyncOutcome, String> {
        let _guard = saves::lock_profiles();
        let data = self.roots.data_dir;
        let now = library::now();
        let remote = &download.revision;
        let name = if !download.name.trim().is_empty() {
            download.name
        } else if !remote.set_name.trim().is_empty() {
            remote.set_name.clone()
        } else {
            self.set.to_owned()
        };
        let mut meta = save_sets::new_set_meta(
            &self.game.id,
            Some(self.work.to_owned()),
            name,
            Default::default(),
            remote.compat.clone(),
        )?;
        meta.sync_set_id = Some(self.set.to_owned());
        meta.name_updated_at = download.name_updated_at;
        update_profile_from_remote(&mut meta, remote, now);
        let revision = remote_to_local_revision(remote, &meta.set_id);
        save_revision(data, &revision).map_err(|e| e.to_string())?;
        meta.head_rev = Some(revision.rev_id.clone());
        meta.updated_at = remote.created_at.max(now);
        let pinned = incoming.save(data, &meta.set_id)?;
        save_set_meta(data, &meta).map_err(|e| e.to_string())?;
        link_complete_set(data, &meta)?;
        self.record_head(&meta, remote, pinned);
        Ok(SetSyncOutcome::CreatedLocalSet {
            sync_set_id: self.set.to_owned(),
            local_set_id: meta.set_id,
            set_name: meta.name,
            rev_id: revision.rev_id,
            from_device_name: download.from,
            blobs_downloaded: download.blobs,
        })
    }

    fn delete(
        &mut self,
        local_set_id: String,
        expected_head_rev: String,
        evidence: AncestorRef,
        deleted_at: u64,
    ) -> Result<SetSyncOutcome, String> {
        let _guard = saves::lock_profiles();
        let data = self.roots.data_dir;
        if load_pending_tx(data, &self.game.id).is_some() {
            return Err("interrupted save transaction blocks remote tombstone deletion".into());
        }
        let index = ensure_game_sets(data, &self.game.id, Some(self.work.to_owned()))
            .map_err(|e| e.to_string())?;
        if index.active_set_id == local_set_id
            || index.temporary_revert_to.as_deref() == Some(local_set_id.as_str())
            || index.set_ids.len() <= 1
        {
            return Err("cannot delete active or last save set via remote tombstone".into());
        }
        let current = load_set_meta(data, &local_set_id).and_then(|m| m.head_rev);
        if current.as_ref() != Some(&expected_head_rev) {
            return Err(
                "local save set changed concurrently; kept despite remote tombstone".into(),
            );
        }
        if list_set_revisions(data, &local_set_id)
            .iter()
            .any(|r| r.pinned)
        {
            return Err("local set has locked backups; kept despite remote tombstone".into());
        }
        deletion::backup(data, &index, &local_set_id, &evidence)?;
        self.state
            .deleted_heads
            .insert(scope_key(self.work, self.set), evidence);
        remove_set_storage(data, &self.game.id, &local_set_id).map_err(|e| e.to_string())?;
        self.state
            .tombstones
            .entry(self.work.to_owned())
            .or_default()
            .insert(self.set.to_owned(), deleted_at);
        self.publish(deleted_head(self.state, self.work, self.set, deleted_at));
        Ok(SetSyncOutcome::DeletedLocalSet {
            sync_set_id: self.set.to_owned(),
            local_set_id,
        })
    }
}
