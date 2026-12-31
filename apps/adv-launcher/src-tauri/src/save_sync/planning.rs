//! Unlocked planning for one set. Read the lineage before deciding which
//! data to transfer. All live-directory changes belong to the commit phase.
use super::*;

pub(super) struct Plan<'a> {
    pub data_dir: &'a Path,
    pub game_id: &'a str,
    pub work_key: &'a str,
    pub ssid: &'a str,
    pub local_snap: Option<&'a LocalSetSnapshot>,
    pub remote_cands: &'a [HeadCandidate],
    pub remote_deletion: Option<&'a Deletion>,
    pub has_pending_tx: bool,
    pub is_temporary_active: bool,
    pub identity: &'a DeviceIdentity,
    pub transport: &'a dyn SyncTransport,
    pub working_state: &'a mut SyncLocalState,
    pub self_doc: &'a mut DeviceHeadsDoc,
    pub dirty_self_doc: &'a mut bool,
}

impl<'a> Plan<'a> {
    fn context(&self) -> UploadContext<'a> {
        UploadContext {
            data_dir: self.data_dir,
            transport: self.transport,
            identity: self.identity,
            work_key: self.work_key,
            sync_set_id: self.ssid,
        }
    }

    pub fn stage(mut self) -> Result<(StagedSetCommit, pins::Incoming), String> {
        let staged = self.decide()?;
        let incoming = pins::receive(
            &self.context(),
            self.working_state,
            self.local_snap,
            self.remote_cands,
            &staged,
        )?;
        Ok((staged, incoming))
    }

    fn decide(&mut self) -> Result<StagedSetCommit, String> {
        if self.local_snap.is_some_and(|s| s.is_active) && self.is_temporary_active {
            return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
                sync_set_id: self.ssid.to_owned(),
                reason: "temporary save set active; skipped until reverted".into(),
            }));
        }
        // Temporary one-shot session progress that was reverted on exit MUST NOT
        // auto-push until the player permanently uses or advances the set (`HOST-SAVE-8`).
        if let Some(snap) = self.local_snap
            && let (Some(head), Some(suppressed)) = (
                snap.head_rev.as_ref(),
                snap.meta.suppressed_push_rev.as_deref(),
            )
            && head.rev_id == suppressed
        {
            return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Skipped {
                sync_set_id: self.ssid.to_owned(),
                reason: "temporary session progress; skipped from auto-push".into(),
            }));
        }

        if let Some(deletion) = self.deletion() {
            return Ok(deletion);
        }
        let (mut graph, local) = self.local_lineage();
        let remotes = self.remote_lineage(&mut graph, local.as_ref())?;
        let decision = decide_set_sync(
            local.as_ref(),
            &remotes,
            &graph,
            self.local_snap.is_some(),
            self.local_snap.and_then(|s| s.meta.compat.as_ref()),
        );
        match decision {
            SetDecision::UpToDate => self.reconcile(&graph, local.as_ref(), &remotes, false),
            SetDecision::PushLocal => self.reconcile(&graph, local.as_ref(), &remotes, true),
            SetDecision::PullRemote(head) => self.download(*head, true),
            SetDecision::CreateLocal(head) => self.download(*head, false),
            SetDecision::CompatForkRequired(head) => self.compatibility(*head),
            SetDecision::LocalVsRemoteConflict {
                local,
                remotes,
                common_ancestor,
            } => Ok(self.conflict(Some(*local), &remotes, common_ancestor)),
            SetDecision::RemoteDivergenceConflict {
                remotes,
                common_ancestor,
            } => Ok(self.conflict(None, &remotes, common_ancestor)),
        }
    }

    fn deletion(&mut self) -> Option<StagedSetCommit> {
        if self.ssid == DEFAULT_SET_NAME {
            return None;
        }
        let key = scope_key(self.work_key, self.ssid);
        let local = self
            .working_state
            .tombstones
            .get(self.work_key)
            .and_then(|m| m.get(self.ssid))
            .copied();
        let remote = self.remote_deletion;
        let at = remote.map(|d| d.at).or(local)?;
        let mut covered = remote.map(|d| d.heads.clone()).unwrap_or_default();
        if self.local_snap.is_none()
            && let Some(last) = self.working_state.deleted_heads.get(&key)
        {
            covered.push(last.clone());
        }
        if !deletion::covers(
            self.data_dir,
            self.transport,
            self.work_key,
            self.ssid,
            &covered,
            self.remote_cands,
        ) {
            return None;
        }
        let Some(snap) = self.local_snap else {
            self.forward_deletion(key, local.unwrap_or(at), covered.into_iter().next());
            return Some(self.current(None));
        };
        if self.has_pending_tx || snap.is_active || !snap.pinned_revs.is_empty() {
            return None;
        }
        let rev = snap.head_rev.as_ref()?;
        if !deletion::published(
            self.working_state,
            self.transport,
            self.self_doc,
            self.work_key,
            self.ssid,
            rev,
        ) {
            return None;
        }
        let evidence = covered
            .into_iter()
            .find(|h| h.rev_id == rev.rev_id && h.content_digest == rev.content_digest)?;
        Some(StagedSetCommit::DeleteLocalSet {
            local_set_id: snap.meta.set_id.clone(),
            expected_head_rev: rev.rev_id.clone(),
            evidence,
            deleted_at: at,
        })
    }

    fn forward_deletion(&mut self, key: String, at: u64, evidence: Option<AncestorRef>) {
        if let Some(head) = evidence {
            self.working_state.deleted_heads.entry(key).or_insert(head);
        }
        self.working_state
            .tombstones
            .entry(self.work_key.to_owned())
            .or_default()
            .insert(self.ssid.to_owned(), at);
        let sets = self
            .self_doc
            .works
            .entry(self.work_key.to_owned())
            .or_default();
        if sets.get(self.ssid).is_none_or(|h| h.deleted_at != Some(at)) {
            sets.insert(
                self.ssid.to_owned(),
                deleted_head(self.working_state, self.work_key, self.ssid, at),
            );
            *self.dirty_self_doc = true;
        }
    }

    fn local_lineage(&self) -> (LineageGraph, Option<HeadCandidate>) {
        // Build causal lineage graph for this set.
        let mut graph = LineageGraph::default();
        let mut local_cand: Option<HeadCandidate> = None;

        if let Some(snap) = self.local_snap {
            for rev in &snap.all_revs {
                graph.add_local_rev(rev);
            }
            if let Some(ref head_rev) = snap.head_rev {
                if let Some(known) = self
                    .working_state
                    .set_ancestors
                    .get(&scope_key(self.work_key, self.ssid))
                {
                    graph.add_chain_ancestors(&head_rev.rev_id, known);
                }
                local_cand = Some(HeadCandidate {
                    files: Some((
                        save_sets::revision_file_count(head_rev),
                        head_rev.total_bytes,
                    )),
                    rev_id: head_rev.rev_id.clone(),
                    content_digest: head_rev.content_digest.clone(),
                    device_id: self.identity.device_id.clone(),
                    device_name: self.identity.device_name.clone(),
                    set_name: snap.meta.name.clone(),
                    name_updated_at: snap.meta.name_updated_at,
                    compat: snap.meta.compat.clone(),
                    updated_at: snap.meta.updated_at,
                    is_local: true,
                    pinned_revs: Vec::new(),
                });
            }
        }

        (graph, local_cand)
    }

    fn remote_lineage(
        &self,
        graph: &mut LineageGraph,
        local_cand: Option<&HeadCandidate>,
    ) -> Result<Vec<HeadCandidate>, String> {
        // Filter out incompatible remote revisions the player already forked away.
        let forked_ignored = self
            .working_state
            .forked_compat_revs
            .get(&scope_key(self.work_key, self.ssid));
        let mut active_remote_cands: Vec<HeadCandidate> = self
            .remote_cands
            .iter()
            .filter(|r| !forked_ignored.is_some_and(|set| set.contains(&r.rev_id)))
            .cloned()
            .collect();

        // A known ancestor requires no transfer. Check identity even on this fast path.
        let all_behind = local_cand.is_some_and(|l| {
            active_remote_cands
                .iter()
                .all(|rc| graph.is_ancestor(&rc.rev_id, &l.rev_id))
        });
        let mut invalid_reasons: Vec<String> = Vec::new();
        let mut observed = HashMap::new();
        if let Some(local) = local_cand {
            observed.insert(&local.rev_id, &local.content_digest);
        }
        for rc in &mut active_remote_cands {
            if observed
                .insert(&rc.rev_id, &rc.content_digest)
                .is_some_and(|old| old != &rc.content_digest)
            {
                return Err("different content under the same revision ID".into());
            }
            if all_behind || local_cand.is_some_and(|l| l.rev_id == rc.rev_id) {
                continue;
            }
            match fetch_remote_revision_cached(
                self.data_dir,
                self.transport,
                &rc.rev_id,
                self.work_key,
                self.ssid,
                Some(&rc.content_digest),
            ) {
                Ok(Some(rrev)) => {
                    rc.files = Some((
                        rrev.groups.iter().map(|group| group.files.len()).sum(),
                        rrev.total_bytes,
                    ));
                    graph.add_remote_rev(&rrev);
                }
                Ok(None) => {
                    invalid_reasons.push(format!("missing remote revision {}", rc.rev_id));
                }
                Err(err) => {
                    invalid_reasons.push(err);
                }
            }
        }

        if invalid_reasons.is_empty() {
            Ok(active_remote_cands)
        } else {
            Err(invalid_reasons.join("; "))
        }
    }

    fn reconcile(
        &mut self,
        graph: &LineageGraph,
        local: Option<&HeadCandidate>,
        valid_remote_cands: &[HeadCandidate],
        ahead: bool,
    ) -> Result<StagedSetCommit, String> {
        let (Some(snap), Some(l_cand)) = (self.local_snap, local) else {
            return Ok(self.current(None));
        };
        let head = snap.head_rev.as_ref().ok_or("missing local head")?;
        let published = is_published(self.self_doc, self.work_key, self.ssid, snap);
        if published || self.transport.is_local_only() {
            verify_published_set(&self.context(), snap, head, self.working_state)?;
        }
        let rename_from_remote = best_remote_rename(&snap.meta, valid_remote_cands, self.ssid);
        if !ahead {
            let matching_remote = valid_remote_cands
                .iter()
                .filter(|r| {
                    r.content_digest == l_cand.content_digest
                        && r.rev_id != l_cand.rev_id
                        && !graph.is_ancestor(&r.rev_id, &l_cand.rev_id)
                        && r.rev_id < l_cand.rev_id
                })
                .min_by(|a, b| a.rev_id.cmp(&b.rev_id))
                .cloned();
            if let Some(rc) = matching_remote
                && let Some(rrev) = fetch_remote_revision_cached(
                    self.data_dir,
                    self.transport,
                    &rc.rev_id,
                    self.work_key,
                    self.ssid,
                    Some(&rc.content_digest),
                )?
            {
                return Ok(StagedSetCommit::AdoptEqualDigest {
                    local_set_id: snap.meta.set_id.clone(),
                    expected_head_rev: snap.meta.head_rev.clone(),
                    remote_rev: Box::new(rrev),
                    new_name: rename_from_remote,
                });
            }
        }
        if (!ahead || published)
            && let Some((new_name, name_updated_at)) = rename_from_remote
        {
            return Ok(StagedSetCommit::ApplyRenameOnly {
                local_set_id: snap.meta.set_id.clone(),
                new_name,
                name_updated_at,
                rev_id: Some(head.rev_id.clone()),
            });
        }
        if !published {
            let blobs_uploaded = self.upload(snap, head)?;
            if ahead {
                return Ok(StagedSetCommit::AlreadyDone(SetSyncOutcome::Pushed {
                    sync_set_id: self.ssid.to_owned(),
                    rev_id: head.rev_id.clone(),
                    blobs_uploaded,
                }));
            }
        }
        Ok(self.current(Some(head.rev_id.clone())))
    }

    fn current(&self, rev_id: Option<String>) -> StagedSetCommit {
        StagedSetCommit::AlreadyDone(SetSyncOutcome::UpToDate {
            sync_set_id: self.ssid.to_owned(),
            rev_id,
        })
    }

    fn upload(
        &mut self,
        snap: &LocalSetSnapshot,
        head_rev: &SaveRevision,
    ) -> Result<usize, String> {
        let recent = record_lineage_in_state(
            self.working_state,
            self.work_key,
            self.ssid,
            AncestorRef {
                rev_id: head_rev.rev_id.clone(),
                content_digest: head_rev.content_digest.clone(),
            },
            &snap.parent_refs,
            &[],
        );
        let ctx = self.context();
        let tid = self.transport.transport_id().to_owned();
        let blobs_uploaded =
            upload_revision_and_blobs(&ctx, head_rev, &snap.meta, recent, SyncRevisionKind::Head)?;
        let pub_pinned = self
            .working_state
            .published_pinned_revs
            .entry(tid)
            .or_default();
        let pinned_ids = upload_pinned_backups(&ctx, &snap.meta, &snap.pinned_revs, pub_pinned)?;
        self.self_doc
            .works
            .entry(self.work_key.to_owned())
            .or_default()
            .insert(
                self.ssid.to_owned(),
                build_remote_set_head(
                    self.ssid,
                    &snap.meta,
                    &head_rev.rev_id,
                    &head_rev.content_digest,
                    pinned_ids,
                ),
            );
        *self.dirty_self_doc = true;

        Ok(blobs_uploaded)
    }

    fn download(&self, head: HeadCandidate, replace: bool) -> Result<StagedSetCommit, String> {
        if replace && self.has_pending_tx {
            return Err("game has an interrupted save transaction; recover it first".into());
        }
        let (rev, blobs) = download_revision_and_blobs(
            self.data_dir,
            self.transport,
            &head.rev_id,
            self.work_key,
            self.ssid,
            Some(&head.content_digest),
        )?;
        if !replace {
            return Ok(StagedSetCommit::CreateLocalSet(commit::Download::new(
                head, rev, blobs,
            )));
        }
        let snap = self.local_snap.ok_or("missing local save set")?;
        if snap
            .head_rev
            .as_ref()
            .is_some_and(|r| revision_file_count(r) > 0 || !r.registry_groups.is_empty())
            && revision_is_empty(&rev)
        {
            return Err(
                "refusing to overwrite non-empty local saves with empty remote revision".into(),
            );
        }
        Ok(StagedSetCommit::ApplyPull {
            local_set_id: snap.meta.set_id.clone(),
            expected_head_rev: snap.meta.head_rev.clone(),
            download: commit::Download::new(head, rev, blobs),
        })
    }

    fn compatibility(&self, remote_cand: HeadCandidate) -> Result<StagedSetCommit, String> {
        let snap = self
            .local_snap
            .ok_or("missing local set for compatibility choice")?;
        Ok(StagedSetCommit::AlreadyDone(
            SetSyncOutcome::CompatForkRequired(Box::new(CompatMismatch {
                is_active: snap.is_active,
                work_key: self.work_key.to_owned(),
                game_id: self.game_id.to_owned(),
                local_set_id: snap.meta.set_id.clone(),
                sync_set_id: self.ssid.to_owned(),
                remote_rev_id: remote_cand.rev_id,
                remote_digest: Some(remote_cand.content_digest),
                remote_device_name: remote_cand.device_name,
                remote_device_id: remote_cand.device_id,
                local_compat: snap.meta.compat.clone(),
                remote_compat: remote_cand.compat,
                expected_local_head_rev: snap.meta.head_rev.clone(),
            })),
        ))
    }

    fn conflict(
        &self,
        local: Option<HeadCandidate>,
        remotes: &[HeadCandidate],
        common_ancestor_rev: Option<String>,
    ) -> StagedSetCommit {
        let meta = self.local_snap.map(|snap| &snap.meta);
        let set_name = meta
            .map(|m| m.name.clone())
            .or_else(|| remotes.first().map(|r| r.set_name.clone()))
            .unwrap_or_else(|| self.ssid.to_owned());
        let kind = if local.is_some() {
            ConflictKind::LocalVsRemote
        } else {
            ConflictKind::RemoteDivergence
        };
        StagedSetCommit::AlreadyDone(SetSyncOutcome::Conflict(Box::new(SyncConflict {
            kind,
            work_key: self.work_key.to_owned(),
            game_id: self.game_id.to_owned(),
            local_set_id: meta.map(|m| m.set_id.clone()),
            sync_set_id: self.ssid.to_owned(),
            set_name,
            expected_local_head_rev: meta.and_then(|m| m.head_rev.clone()),
            local: local.map(|branch| ConflictLocalBranch {
                file_count: branch.files.map(|f| f.0),
                total_bytes: branch.files.map(|f| f.1),
                rev_id: branch.rev_id,
                updated_at: branch.updated_at,
                content_digest: branch.content_digest,
            }),
            remote_branches: conflict_branches(remotes),
            observed_heads: String::new(),
            common_ancestor_rev,
        })))
    }
}
