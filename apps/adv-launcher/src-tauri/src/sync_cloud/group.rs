//! A synchronization pass reads all available sources together, then writes
//! independently with each repository's own encryption, ETags and receipts.
use super::*;
use crate::save_sync::{Collection, ReportDisposition};
use crate::sync_lan::LocalInboxTransport;

struct Member {
    dir: PathBuf,
    paused: bool,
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

fn lan(backend: &CloudBackendConfig) -> bool {
    use CloudBackendConfig::*;
    let url = match backend {
        Hub { .. } | Smb { .. } => return true,
        Directory { .. } | None => return false,
        WebDav { url, .. } | S3 { endpoint: url, .. } => url,
    };
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    match host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_canonical())
    {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local()
        }
        Err(_) => host == "localhost" || host.ends_with(".local"),
    }
}

fn short_launch(backend: &CloudBackendConfig, launch: bool, public: bool) -> bool {
    launch
        && (matches!(
            backend,
            CloudBackendConfig::Hub { .. } | CloudBackendConfig::Smb { .. }
        ) || (public && lan(backend)))
}

impl Group {
    pub(super) fn open(
        data: &Path,
        connect: Duration,
        read: Duration,
        launch: bool,
    ) -> Result<Self, String> {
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
        let public = snapshots.iter().any(|(_, cfg, _)| {
            cfg.enabled
                && !cfg.paused
                && matches!(
                    cfg.backend,
                    CloudBackendConfig::WebDav { .. } | CloudBackendConfig::S3 { .. }
                )
                && !lan(&cfg.backend)
        });
        // Native UNC opens, discovery and DNS can outlive socket timeouts.
        // Race read-only LAN probes against one shared deadline. Late workers
        // can only drop their transports, never publish or initialize a repo.
        let short = connect.min(Duration::from_secs(2));
        let deadline = std::time::Instant::now() + short;
        let mut pending = vec![];
        let mut members = vec![];
        for (dir, cfg, secrets) in snapshots {
            let paused = cfg.paused;
            let transport = if paused {
                Err("repository paused".into())
            } else if !cfg.enabled {
                Err("repository configuration is unavailable".into())
            } else if short_launch(&cfg.backend, launch, public) {
                let data = data.to_owned();
                let path = dir.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                pending.push((members.len(), rx));
                std::thread::spawn(move || {
                    let result = secrets.and_then(|(sec, _)| {
                        let t = build_transport_from(&data, &cfg, &sec, Some(path), short, read)?;
                        t.probe()?;
                        Ok(t)
                    });
                    let _ = tx.send(result);
                });
                Err("LAN repository connection timed out".into())
            } else {
                secrets.and_then(|(sec, _)| {
                    build_transport_from(data, &cfg, &sec, Some(dir.clone()), connect, read)
                })
            };
            members.push(Member {
                dir,
                paused,
                transport,
            });
        }
        for (index, rx) in pending {
            if let Ok(result) =
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                members[index].transport = result;
            }
        }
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
            || self
                .members
                .iter()
                .any(|m| read_config(&m.dir).paused != m.paused)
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
                let error = if member.paused {
                    None
                } else {
                    member
                        .transport
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(RepositoryTransport::probe)
                        .err()
                };
                RepositoryProbe {
                    id: if i == 0 {
                        None
                    } else {
                        member
                            .dir
                            .file_name()
                            .map(|id| id.to_string_lossy().into_owned())
                    },
                    status: if member.paused {
                        "paused"
                    } else {
                        error.as_deref().map_or("connected", classify_cloud_error)
                    }
                    .into(),
                    error,
                    checked_at: library::now(),
                }
            })
            .collect();
        let auth = repositories.iter().find(|r| r.status == "auth_error");
        let failure = auth.or_else(|| repositories.iter().find(|r| r.error.is_some()));
        let status = if repositories.iter().all(|r| r.status == "paused") {
            "paused"
        } else if auth.is_some() {
            "auth_error"
        } else if failure.is_none() {
            "connected"
        } else if repositories.iter().any(|r| r.status == "connected") {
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
        for member in self.members.iter().filter(|m| !m.paused) {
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

    /// Returns all work keys observed across connected repositories and the LAN
    /// inbox, or `None` if any connected repository could not be inspected so
    /// callers can conservatively fall back to syncing every candidate game.
    pub(super) fn remote_work_keys(&self) -> Option<std::collections::HashSet<String>> {
        let ready = self.ready(false).ok()?;
        let mut keys = std::collections::HashSet::new();
        for (_, transport) in &ready.members {
            let devices = transport.list_devices().ok()?;
            for dev_id in devices {
                match transport.get_device_heads(&dev_id, None) {
                    Ok(save_sync::HeadFetchResult::Fetched { doc, .. }) => {
                        for (wk, sets) in doc.works {
                            if sets.values().any(|h| h.deleted_at.is_none()) {
                                keys.insert(wk);
                            }
                        }
                    }
                    Ok(
                        save_sync::HeadFetchResult::NotFound
                        | save_sync::HeadFetchResult::NotModified,
                    ) => {}
                    Err(_) => return None,
                }
            }
        }
        if let Some(inbox) = &self.inbox
            && let Ok(devices) = inbox.list_devices()
        {
            for dev_id in devices {
                if let Ok(save_sync::HeadFetchResult::Fetched { doc, .. }) =
                    inbox.get_device_heads(&dev_id, None)
                {
                    for (wk, sets) in doc.works {
                        if sets.values().any(|h| h.deleted_at.is_none()) {
                            keys.insert(wk);
                        }
                    }
                }
            }
        }
        Some(keys)
    }

    pub(super) fn overwrite_local(
        &self,
        game: &LibraryGame,
        roots: &HostRoots<'_>,
        reg_io: &dyn RegistryIo,
        is_game_running: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        let ready = self.ready(true)?;
        let mut transports: Vec<&dyn SyncTransport> = ready
            .members
            .iter()
            .map(|(_, t)| *t as &dyn SyncTransport)
            .collect();
        if let Some(inbox) = &self.inbox {
            transports.push(inbox);
        }
        save_sync::overwrite_remote_with_local_core(
            game,
            roots,
            reg_io,
            &transports,
            is_game_running,
        )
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

// spec: HOST-SAVE-22
#[test]
fn launch_budget_only_shortens_local_connections() {
    for host in [
        "127.0.0.1",
        "192.168.1.1",
        "10.1.1.1",
        "172.18.0.1",
        "169.254.1.1",
        "[::1]",
        "[fd00::1]",
        "[fe80::3]",
        "nas.local",
    ] {
        let dav = CloudBackendConfig::WebDav {
            url: format!("https://{host}:7443"),
            username: String::new(),
            allow_insecure_http: false,
        };
        assert!(short_launch(&dav, true, true));
        assert!(!short_launch(&dav, false, true));
        assert!(!short_launch(&dav, true, false));
    }
    let mut s3 = CloudBackendConfig::S3 {
        endpoint: "https://bucket.example.com".into(),
        region: String::new(),
        bucket: String::new(),
        prefix: String::new(),
        access_key_id: String::new(),
        force_path_style: true,
        allow_insecure_http: false,
    };
    assert!(!short_launch(&s3, true, true));
    if let CloudBackendConfig::S3 { endpoint, .. } = &mut s3 {
        *endpoint = "https://nas.local".into();
    }
    assert!(short_launch(&s3, true, true));
    for backend in [
        CloudBackendConfig::Hub {
            peer: "peer".into(),
        },
        CloudBackendConfig::Smb {
            server: "nas".into(),
            share: "saves".into(),
            folder: String::new(),
            username: String::new(),
        },
    ] {
        assert!(short_launch(&backend, true, false));
        assert!(!short_launch(&backend, false, true));
    }
}
