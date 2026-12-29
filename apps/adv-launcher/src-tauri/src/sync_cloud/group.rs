//! A synchronization pass reads all available sources together, then writes
//! independently with each repository's own encryption, ETags and receipts.
use super::*;
use crate::save_sync::{Collection, ReportDisposition};
use crate::sync_lan::LocalInboxTransport;

struct Member {
    dir: PathBuf,
    transport: Result<RepositoryTransport, String>,
}

pub(super) struct Group {
    members: Vec<Member>,
    inbox: Option<LocalInboxTransport>,
}

struct Ready<'a> {
    members: Vec<(&'a Path, &'a RepositoryTransport)>,
    failures: Vec<String>,
}

// The existing outbox stores one retry reason per game. An authentication
// error is terminal only if every outstanding destination requires user input.
fn retry_failure(failures: &[String]) -> Option<&String> {
    failures
        .iter()
        .find(|e| classify_cloud_error(e) != "auth_error")
        .or_else(|| failures.first())
}

impl Group {
    pub(super) fn open(data: &Path, connect: Duration, read: Duration) -> Result<Self, String> {
        let snapshots = {
            let _lock = lock_cloud_state();
            let primary = load_cloud_config_unlocked(data);
            if !primary.enabled {
                return Err("cloud sync is not enabled".into());
            }
            let mut dirs = vec![data.to_owned()];
            dirs.extend(profiles::directories(data)?);
            dirs.into_iter()
                .map(|dir| {
                    let cfg = load_cloud_config_unlocked(&dir);
                    let secrets = load_cloud_secrets_unlocked(&dir);
                    (dir, cfg, secrets)
                })
                .collect::<Vec<_>>()
        };
        // Opening SMB or a paired host can block. Never hold the settings lock here.
        let members = snapshots
            .into_iter()
            .map(|(dir, cfg, secrets)| {
                let transport = secrets.and_then(|(secrets, _)| {
                    if !cfg.enabled {
                        return Err("repository configuration is unavailable".into());
                    }
                    build_transport_from(data, &cfg, &secrets, Some(dir.clone()), connect, read)
                });
                Member { dir, transport }
            })
            .collect();
        Ok(Self {
            members,
            inbox: (crate::sync_lan::has_inbox_heads(data)
                && crate::sync_lan::load_lan_config(data).is_ok_and(|cfg| cfg.enabled))
            .then(|| LocalInboxTransport::new(data.to_owned())),
        })
    }

    pub(super) fn check_routes(&self, data: &Path, destination: &str) -> Result<(), String> {
        let _lock = lock_cloud_state();
        if active_destination_id_unlocked(data).as_deref() != Some(destination)
            || !self
                .members
                .iter()
                .skip(1)
                .map(|m| &m.dir)
                .eq(profiles::directories(data)?.iter())
        {
            return Err("repository settings changed during sync".into());
        }
        Ok(())
    }

    pub(super) fn probe(&self) -> CloudProbeView {
        let repositories: Vec<_> = self
            .members
            .iter()
            .enumerate()
            .map(|(i, member)| {
                let error = member
                    .transport
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(RepositoryTransport::probe)
                    .err();
                RepositoryProbe {
                    id: if i == 0 {
                        None
                    } else {
                        member
                            .dir
                            .file_name()
                            .map(|id| id.to_string_lossy().into_owned())
                    },
                    status: error
                        .as_deref()
                        .map_or("connected", classify_cloud_error)
                        .into(),
                    error,
                    checked_at: library::now(),
                }
            })
            .collect();
        let auth = repositories.iter().find(|r| r.status == "auth_error");
        let failure = auth.or_else(|| repositories.iter().find(|r| r.error.is_some()));
        let status = if auth.is_some() {
            "auth_error"
        } else if failure.is_none() {
            "connected"
        } else if repositories.iter().any(|r| r.error.is_none()) {
            "degraded"
        } else {
            "offline"
        };
        CloudProbeView {
            status: status.into(),
            checked_at: library::now(),
            error: failure.and_then(|r| r.error.clone()),
            repositories,
        }
    }

    fn ready(&self, create: bool) -> Result<Ready<'_>, String> {
        let mut members = vec![];
        let mut failures = vec![];
        for member in &self.members {
            let result = member
                .transport
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|t| {
                    if create {
                        t.ensure_repo()?;
                    } else {
                        t.ensure_existing_repo()?;
                    }
                    Ok(t)
                });
            match result {
                Ok(t) => members.push((member.dir.as_path(), t)),
                Err(e) => failures.push(e),
            }
        }
        if members.is_empty() {
            return Err(retry_failure(&failures)
                .cloned()
                .unwrap_or_else(|| "no connected repositories".into()));
        }
        Ok(Ready { members, failures })
    }

    fn collection<'a>(&'a self, ready: &Ready<'a>) -> Collection<'a> {
        let mut sources: Vec<&dyn SyncTransport> = ready
            .members
            .iter()
            .map(|(_, r)| *r as &dyn SyncTransport)
            .collect();
        if let Some(inbox) = &self.inbox {
            sources.push(inbox);
        }
        Collection::new(sources)
    }

    /// A single-store operation keeps its original immediate publication.
    /// A multi-store resolution first records the merge locally. The following
    /// pass publishes that same revision to all available destinations.
    pub(super) fn resolve<R>(
        &self,
        apply: impl FnOnce(&dyn SyncTransport) -> Result<R, String>,
    ) -> Result<R, String> {
        if let [single] = &self.members[..]
            && self.inbox.is_none()
        {
            return apply(single.transport.as_ref().map_err(Clone::clone)?);
        }
        let ready = self.ready(false)?;
        apply(&self.collection(&ready))
    }

    pub(super) fn sync(
        &self,
        game: &LibraryGame,
        roots: &HostRoots<'_>,
        reg: &dyn RegistryIo,
        running: &dyn Fn() -> bool,
        activity: Option<&crate::game_storage::Activity>,
    ) -> Result<GameSyncReport, String> {
        self.sync_with(roots.data_dir, |t| {
            save_sync::sync_game_core_with_activity(game, roots, reg, t, running, activity)
        })
    }

    pub(super) fn sync_with(
        &self,
        data: &Path,
        mut run: impl FnMut(&dyn SyncTransport) -> Result<GameSyncReport, String>,
    ) -> Result<GameSyncReport, String> {
        if let [single] = &self.members[..]
            && self.inbox.is_none()
        {
            return run(single.transport.as_ref().map_err(Clone::clone)?);
        }
        let ready = self.ready(true)?;
        let collection = self.collection(&ready);
        let mut report = run(&collection)?;
        let excluded = collection.failures();
        if report.disposition() != ReportDisposition::Confirmed {
            return Ok(report);
        }
        let mut failures = ready.failures;
        let eligible = ready
            .members
            .into_iter()
            .enumerate()
            .filter_map(|(index, member)| (!excluded.contains_key(&index)).then_some(member))
            .collect::<Vec<_>>();
        failures.extend(excluded.into_values());
        for (i, (dir, t)) in eligible.into_iter().enumerate() {
            match run(t) {
                Ok(result) => {
                    let disposition = result.disposition();
                    // This destination advanced between collection and publication.
                    // Earlier stores did not see the new revision. Leave a retry
                    // instead of acknowledging the whole group or looping forever.
                    if i > 0 && result.has_adopted_remote() {
                        failures.push("a repository advanced during publication".into());
                    }
                    if disposition == ReportDisposition::Confirmed && dir != data {
                        touch_cloud_synced(dir, None);
                    }
                    if disposition == ReportDisposition::IncompleteRetryable {
                        failures.push(
                            result
                                .first_retryable_skip()
                                .unwrap_or("incomplete repository sync")
                                .to_owned(),
                        );
                    }
                    report.add_later(result);
                    if disposition == ReportDisposition::NeedsResolution {
                        break;
                    }
                }
                Err(e) => failures.push(e),
            }
        }
        // A pull can outrank a skipped outcome for the same save set in the
        // UI report. Preserve partial delivery separately until all are done.
        if let Some(reason) = retry_failure(&failures) {
            report.outcomes.push(SetSyncOutcome::Skipped {
                sync_set_id: "repository".into(),
                reason: format!(
                    "{} repository operations pending: {}",
                    failures.len(),
                    reason
                ),
            });
        }
        Ok(report)
    }

    #[cfg(test)]
    pub(super) fn primary(&self) -> &RepositoryTransport {
        self.members[0].transport.as_ref().unwrap()
    }
}
