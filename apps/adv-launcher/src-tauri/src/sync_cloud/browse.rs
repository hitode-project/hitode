//! Read-only recovery of repository heads. No local CAS, sync transactions,
//! credential migration or identity pinning is needed to recover an archive.
#[cfg(test)]
mod tests;
use super::*;
use crate::save_archive::{self, PackageManifest};
use crate::save_sets::{self, BatchExport, BatchExportOutcome, CasStore, ExportOutcome};
use std::collections::BTreeMap;
use tauri::{AppHandle, Manager};

#[cfg(any(mobile, test))]
fn direct_folder(selected: bool, path: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    match (selected, path) {
        (false, _) => Ok(None),
        (true, Some(path)) => Ok(Some(path)),
        (true, None) => Err(
            "Browsing requires direct file access. Choose a local folder accessible to Hitode."
                .into(),
        ),
    }
}

#[tauri::command]
pub(crate) async fn save_sync_pick_repository_folder(
    app: AppHandle,
) -> Result<Option<PathBuf>, String> {
    #[cfg(desktop)]
    return library::library_pick_folder(app).await;
    #[cfg(mobile)]
    {
        use tauri_plugin_storage::StorageExt;
        let folder = app.storage().pick_folder().await?;
        direct_folder(folder.uri.is_some(), folder.path)
    }
}

const MAX_DEVICES: usize = 256;
const MAX_HEADS: usize = 4096;
const MAX_LIST_BYTES: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum CloudBrowseSource {
    Configured {
        id: Option<String>,
        passphrase: Option<Zeroizing<String>>,
    },
    Directory {
        path: String,
        #[serde(rename = "savedPassphraseSlot")]
        saved_passphrase_slot: Option<String>,
        passphrase: Option<Zeroizing<String>>,
    },
}

struct Reader {
    repo: RepositoryTransport,
    meta: RemoteRepoMeta,
    directory: Option<PathBuf>,
}

impl CloudBrowseSource {
    fn open(self, data: &Path) -> Result<Reader, String> {
        let (cfg, mut secrets, passphrase) = match self {
            Self::Directory {
                path,
                passphrase,
                saved_passphrase_slot,
            } => {
                let passphrase = if let Some(slot) = saved_passphrase_slot {
                    let _guard = lock_cloud_state();
                    Some(Zeroizing::new(saved_passphrase(data, &slot)?))
                } else {
                    passphrase
                };
                (
                    CloudConfig {
                        backend: CloudBackendConfig::Directory { path },
                        encrypt: false,
                        ..Default::default()
                    },
                    CloudSecrets::default(),
                    passphrase,
                )
            }
            Self::Configured { id, passphrase } => {
                let _guard = lock_cloud_state();
                let dir = profiles::selected_readonly(data, id.as_deref())?;
                let cfg = read_config(&dir);
                if !cfg.enabled || cfg.paused {
                    return Err("Repository is disabled or paused".into());
                }
                // The local host normally loads or creates a writer identity.
                // Recovery needs only its existing, encrypted directory.
                #[cfg(windows)]
                let cfg = if matches!(&cfg.backend, CloudBackendConfig::Hub { peer } if peer.is_empty())
                {
                    CloudConfig {
                        backend: CloudBackendConfig::Directory {
                            path: hub::local_root(data)
                                .to_str()
                                .ok_or("Invalid repository path")?
                                .into(),
                        },
                        encrypt: true,
                        ..cfg
                    }
                } else {
                    cfg
                };
                let secrets = if passphrase.is_some()
                    && matches!(cfg.backend, CloudBackendConfig::Directory { .. })
                {
                    CloudSecrets::default()
                } else {
                    CLOUD_SECRETS
                        .read_only(&cloud_secrets_path(&dir))
                        .map_err(|_| "Cannot read saved cloud credentials")?
                };
                (cfg, secrets, passphrase)
            }
        };
        if let Some(pp) = passphrase {
            if let Some(old) = secrets.passphrase.as_mut() {
                old.zeroize();
            }
            secrets.passphrase = Some(pp.to_string());
        }
        let directory = match &cfg.backend {
            CloudBackendConfig::Directory { path } => Some(PathBuf::from(path)),
            #[cfg(windows)]
            CloudBackendConfig::Smb {
                server,
                share,
                folder,
                ..
            } => {
                let host = server
                    .trim()
                    .trim_start_matches("smb://")
                    .trim_end_matches(":445");
                Some(PathBuf::from(format!(r"\\{host}\{share}")).join(folder))
            }
            _ => None,
        };
        // None prevents recording a newly observed repository ID.
        let repo = build_transport_from(
            data,
            &cfg,
            &secrets,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
        )?;
        let meta = repo.ensure_existing_repo()?;
        Ok(Reader {
            repo,
            meta,
            directory,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudBrowseView {
    repo_id: String,
    encrypted: bool,
    entries: Vec<CloudBrowseEntry>,
    failed: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CloudBrowseEntry {
    #[serde(flatten)]
    head: Head,
    file_count: usize,
    total_bytes: u64,
    exe_name: Option<String>,
    codepage: Option<u32>,
    locations: Vec<String>,
    matched_game_id: Option<String>,
    matched_game_title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Head {
    work_title: Option<String>,
    work_key: String,
    sync_set_id: String,
    set_name: String,
    rev_id: String,
    content_digest: String,
    device_id: String,
    device_name: String,
    platform: String,
    updated_at: u64,
}

pub(crate) fn matched_games<'a>(
    data: &Path,
    games: &'a [LibraryGame],
) -> Result<HashMap<String, &'a LibraryGame>, String> {
    let state = save_sync::load_sync_state(data)?;
    let device = fs::read(save_sync::device_identity_path(data))
        .ok()
        .and_then(|b| serde_json::from_slice::<save_sync::DeviceIdentity>(&b).ok())
        .map(|d| d.device_id)
        .unwrap_or_default();
    let mut index = HashMap::new();
    for game in games {
        if !state.work_key_overrides.contains_key(&game.id) {
            for key in crate::metadata::work_keys(game) {
                index.entry(key).or_insert(game);
            }
        }
    }
    for game in games {
        if let Some(key) = save_sync::resolve_work_key(game, &state, &device, None) {
            index.insert(key, game);
        }
    }
    for game in games {
        if let Some(key) = state.work_key_overrides.get(&game.id) {
            index.insert(key.clone(), game);
        }
    }
    Ok(index)
}

impl Reader {
    fn heads(&self, failed: &mut Vec<String>) -> Result<Vec<Head>, String> {
        let devices = self.repo.list_devices()?;
        if devices.len() > MAX_DEVICES {
            return Err("Too many repository devices".into());
        }
        let mut unique = BTreeMap::new();
        let mut budget = MAX_LIST_BYTES;
        for id in devices {
            if id.len() > 200 {
                failed.push("Invalid repository device ID".into());
                continue;
            }
            let mut doc = match self.repo.get_device_heads(&id, None) {
                Ok(HeadFetchResult::Fetched { doc, .. }) => doc,
                Err(e) => {
                    failed.push(format!("{id}: {e}"));
                    continue;
                }
                _ => continue,
            };
            // Isolate a bad head without hiding other sets from this device.
            let works = std::mem::take(&mut doc.works);
            if let Err(e) = save_sync::validate_device_heads(&doc, &id) {
                failed.push(format!("{id}: {e}"));
                continue;
            }
            if doc.platform.len() > 128 {
                failed.push("Invalid repository device metadata".into());
                continue;
            }
            for (work, sets) in works {
                if failed.len() >= MAX_HEADS {
                    return Err("Too many malformed repository heads".into());
                }
                if !save_sync::valid_work_key(&work) {
                    failed.push(format!("{id}: Invalid repository work key"));
                    continue;
                }
                let work_title = doc
                    .portable_library
                    .get(&work)
                    .and_then(|row| row.display_title());
                for (set, h) in sets {
                    if h.deleted_at.is_some() {
                        continue;
                    }
                    if failed.len() >= MAX_HEADS {
                        return Err("Too many malformed repository heads".into());
                    }
                    if set.len() > 200 || h.head_rev.len() > 200 {
                        failed.push(format!("{id}: Oversized save identifier"));
                        continue;
                    }
                    if let Err(e) = save_sync::validate_set_head(&set, &h) {
                        failed.push(format!("{id}: {e}"));
                        continue;
                    }
                    budget = budget
                        .checked_sub(
                            work.len()
                                + work_title.map_or(0, str::len)
                                + set.len()
                                + h.head_rev.len()
                                + h.set_name.len()
                                + id.len()
                                + doc.device_name.len()
                                + doc.platform.len(),
                        )
                        .ok_or("Repository head list too large")?;
                    let key = (work.clone(), set.clone(), h.head_rev.clone());
                    if unique
                        .get(&key)
                        .is_some_and(|old: &Head| old.updated_at >= h.updated_at)
                    {
                        continue;
                    }
                    unique.insert(
                        key,
                        Head {
                            work_title: work_title.map(str::to_owned),
                            work_key: work.clone(),
                            sync_set_id: set,
                            set_name: h.set_name,
                            rev_id: h.head_rev,
                            content_digest: h.content_digest,
                            device_id: id.clone(),
                            device_name: doc.device_name.clone(),
                            platform: doc.platform.clone(),
                            updated_at: h.updated_at,
                        },
                    );
                    if unique.len() > MAX_HEADS {
                        return Err("Too many repository heads".into());
                    }
                }
            }
        }
        let mut heads: Vec<_> = unique.into_values().collect();
        heads.sort_by_key(|h| std::cmp::Reverse(h.updated_at));
        Ok(heads)
    }

    fn revision(
        &self,
        work: &str,
        set: &str,
        id: &str,
        digest: &str,
    ) -> Result<RemoteRevision, String> {
        let rev = self
            .repo
            .get_revision(id)?
            .ok_or("Missing repository revision")?;
        if !rev.matches_head(id, work, set, Some(digest)) {
            return Err("Repository revision identity or digest mismatch".into());
        }
        // A File hint controls the materialization path, but the package also
        // contains the independently supplied group ID and relative filename.
        let mut groups = BTreeSet::new();
        for g in &rev.groups {
            if !directory::portable_id(&g.group_id)
                || !groups.insert(g.group_id.to_lowercase())
                || g.hint.path.len() > 4096
            {
                return Err("Invalid repository save group".into());
            }
            for f in &g.files {
                let rel = save_sync::portable_target(&f.rel)?;
                if rel.len() > 4096 || save_archive::is_blocked_executable_path(&rel) {
                    return Err("Unsafe archive entry".into());
                }
            }
        }
        let mut registry_budget = MAX_LIST_BYTES;
        for reg in &rev.registry_groups {
            if reg.hint_key.len() > 4096 || reg.hint_key.contains(['\r', '\n']) {
                return Err("Invalid registry key".into());
            }
            for (sub, values) in &reg.tree {
                if sub.len() > 4096 || sub.contains(['\r', '\n']) {
                    return Err("Invalid registry subkey".into());
                }
                // Each value repeats the full key during target validation.
                registry_budget = registry_budget
                    .checked_sub(
                        (reg.hint_key.len() + sub.len()).saturating_mul(values.len().max(1)),
                    )
                    .ok_or("Expanded registry keys exceed limit")?;
                for v in values {
                    if v.name.contains(['\r', '\n']) {
                        return Err("Invalid registry value name".into());
                    }
                    v.decode_data()?;
                }
            }
        }
        save_sync::validate_remote_revision(&rev)?;
        Ok(rev)
    }

    fn list(&self, data: &Path, games: &[LibraryGame]) -> Result<CloudBrowseView, String> {
        let mut failed = vec![];
        let mut entries = vec![];
        let index = matched_games(data, games).unwrap_or_default();
        let mut budget = MAX_LIST_BYTES;
        for head in self.heads(&mut failed)? {
            let rev = match self.revision(
                &head.work_key,
                &head.sync_set_id,
                &head.rev_id,
                &head.content_digest,
            ) {
                Ok(rev) => rev,
                Err(e) => {
                    failed.push(format!(
                        "{} / {}: {}",
                        head.work_key,
                        head.set_name,
                        e.chars().take(256).collect::<String>()
                    ));
                    continue;
                }
            };
            let game = index.get(&head.work_key);
            let locations: Vec<_> = rev
                .groups
                .iter()
                .map(|g| format!("{:?}/{}", g.hint.anchor, g.hint.path))
                .chain(rev.registry_groups.into_iter().map(|r| r.hint_key))
                .collect();
            let codepage = rev
                .compat
                .as_ref()
                .map(|c| c.codepage)
                .filter(|cp| matches!(cp, 932 | 936 | 950));
            let exe_name = rev.compat.map(|c| c.exe_name);
            budget = budget
                .checked_sub(
                    locations.iter().map(String::len).sum::<usize>()
                        + exe_name.as_ref().map_or(0, String::len),
                )
                .ok_or("Repository listing too large")?;
            entries.push(CloudBrowseEntry {
                head,
                file_count: rev.groups.iter().map(|g| g.files.len()).sum(),
                total_bytes: rev
                    .groups
                    .iter()
                    .flat_map(|g| &g.files)
                    .map(|f| f.size)
                    .sum(),
                exe_name,
                codepage,
                locations,
                matched_game_id: game.map(|g| g.id.clone()),
                matched_game_title: game.map(|g| g.title.clone()),
            });
        }
        Ok(CloudBrowseView {
            repo_id: self.meta.repo_id.clone(),
            encrypted: self.meta.encryption.is_some(),
            entries,
            failed,
        })
    }

    fn export(&self, rev: RemoteRevision, dest: &Path, raw: bool) -> Result<u64, String> {
        if let Some(root) = &self.directory {
            let parent = dest.parent().ok_or("Missing destination folder")?;
            if parent
                .canonicalize()
                .map_err(|e| e.to_string())?
                .starts_with(root.canonicalize().map_err(|e| e.to_string())?)
            {
                return Err("Choose a destination outside the repository".into());
            }
        }
        if !dest
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Err("Choose a ZIP archive destination".into());
        }
        let mut files = BTreeMap::new();
        let mut remaining = save_archive::MAX_ZIP_TOTAL_BYTES;
        let overhead = usize::from(!raw) + usize::from(!rev.registry_groups.is_empty());
        for group in &rev.groups {
            for file in &group.files {
                remaining = remaining
                    .checked_sub(file.size)
                    .ok_or("Save archive too large")?;
                if files.len() + overhead >= save_archive::MAX_ZIP_ENTRIES {
                    return Err("Too many archive entries".into());
                }
                let encoded = self.repo.get_blob(&file.sha256)?;
                let bytes = CasStore::verify_encoded_blob(&file.sha256, &encoded)?;
                if bytes.len() as u64 != file.size {
                    return Err("Repository blob size mismatch".into());
                }
                if files
                    .insert((group.group_id.clone(), file.rel.clone()), bytes)
                    .is_some()
                {
                    return Err("Duplicate archive entry".into());
                }
            }
        }
        let bytes = if raw {
            save_archive::encode_raw_zip(&rev.groups, &rev.registry_groups, &files)
        } else {
            save_archive::encode_hitode_package(
                &PackageManifest {
                    version: save_archive::PACKAGE_VERSION,
                    set_id: rev.sync_set_id,
                    set_name: rev.set_name,
                    game_title: rev.work_key.clone(),
                    work_key: Some(rev.work_key),
                    created_at: rev.created_at,
                    groups: rev.groups,
                    registry_groups: rev.registry_groups,
                },
                &files,
            )
        }
        .map_err(|e| e.to_string())?;
        save_sets::check_disk_space(dest, bytes.len() as u64)?;
        save_sets::write_atomic_fsync(dest, &bytes).map_err(|e| e.to_string())?;
        Ok(bytes.len() as u64)
    }

    fn batch(&self, dir: &Path, raw: bool) -> Result<BatchExport, String> {
        let mut out = BatchExport::default();
        let mut seen = BTreeSet::new();
        let mut names = BTreeSet::new();
        for h in self.heads(&mut out.failed)? {
            if !seen.insert((h.work_key.clone(), h.sync_set_id.clone())) {
                continue;
            }
            let stem = stem(&format!("{}_{}", h.work_key, h.set_name));
            let ext = save_sets::export_extension(raw);
            let mut name = format!("{stem}.{ext}");
            let mut suffix = 2;
            while !names.insert(name.to_lowercase())
                || dir.join(&name).try_exists().map_err(|e| e.to_string())?
            {
                name = format!("{stem}_{suffix}.{ext}");
                suffix += 1;
            }
            match self
                .revision(&h.work_key, &h.sync_set_id, &h.rev_id, &h.content_digest)
                .and_then(|rev| self.export(rev, &dir.join(&name), raw))
            {
                Ok(bytes) => {
                    out.count += 1;
                    out.bytes += bytes;
                }
                Err(e) => out.failed.push(format!(
                    "{name}: {}",
                    e.chars().take(256).collect::<String>()
                )),
            }
        }
        Ok(out)
    }
}

fn stem(name: &str) -> String {
    let stem = save_sets::sanitize_export_stem(name);
    if directory::portable_id(stem.split('.').next().unwrap_or_default()) {
        stem
    } else {
        format!("Hitode_{stem}")
    }
}

#[tauri::command]
pub(crate) async fn save_sync_cloud_browse(
    app: AppHandle,
    source: CloudBrowseSource,
) -> Result<CloudBrowseView, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let games = app
        .state::<Mutex<library::Library>>()
        .lock()
        .unwrap()
        .games
        .clone();
    tauri::async_runtime::spawn_blocking(move || source.open(&data)?.list(&data, &games))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn save_sync_cloud_export_interactive(
    app: AppHandle,
    source: CloudBrowseSource,
    work_key: String,
    sync_set_id: String,
    rev_id: String,
    content_digest: String,
    raw_zip: bool,
    suggested_name: Option<String>,
) -> Result<Option<ExportOutcome>, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let filename = format!(
        "{}.{}",
        stem(suggested_name.as_deref().unwrap_or(&work_key)),
        save_sets::export_extension(raw_zip)
    );
    save_sets::export_interactive(app, filename, move |dest| {
        let reader = source.open(&data)?;
        let rev = reader.revision(&work_key, &sync_set_id, &rev_id, &content_digest)?;
        reader.export(rev, dest, raw_zip)
    })
    .await
}

#[tauri::command]
pub(crate) async fn save_sync_cloud_export_all_interactive(
    app: AppHandle,
    source: CloudBrowseSource,
    raw_zip: bool,
) -> Result<Option<BatchExportOutcome>, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    save_sets::export_batch_interactive(app, move |dir| source.open(&data)?.batch(dir, raw_zip))
        .await
}
