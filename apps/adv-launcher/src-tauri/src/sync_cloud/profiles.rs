//! Additional repositories use the original credential and configuration codec.
//! The legacy cloud.json stays in place and owns the group's scheduling policy.
use super::*;
use tauri::Manager;

const MAX_EXTRA: usize = 7;

pub(super) fn base(data: &Path) -> PathBuf {
    save_sync::sync_dir(data).join("repositories")
}

pub(super) fn index(data: &Path) -> PathBuf {
    base(data).join("members.json")
}

// Only locally allocated slots are addressable. Neither a network response nor
// a configuration bundle can select a filesystem location for credentials.
pub(super) fn members(data: &Path) -> Result<Vec<String>, String> {
    let bytes = match fs::read(index(data)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let ids: Vec<String> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if ids.len() > MAX_EXTRA
        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        || ids.iter().any(|id| !valid_slot(id))
    {
        return Err("invalid repository list".into());
    }
    Ok(ids)
}

pub(super) fn directories(data: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(members(data)?
        .iter()
        .map(|id| base(data).join(id))
        .collect())
}

pub(super) fn selected(data: &Path, id: Option<&str>) -> Result<PathBuf, String> {
    recover(data)?;
    selected_readonly(data, id)
}

pub(super) fn selected_readonly(data: &Path, id: Option<&str>) -> Result<PathBuf, String> {
    if journal(data).try_exists().map_err(|e| e.to_string())?
        || handoff::journal(data)
            .try_exists()
            .map_err(|e| e.to_string())?
    {
        return Err("Repository settings need recovery".into());
    }
    match id {
        Some(id) => slot(data, &members(data)?, id),
        None => Ok(data.to_owned()),
    }
}

pub(crate) fn has_active(data: &Path, primary: &CloudConfig) -> bool {
    primary.enabled
        && (!primary.paused
            || directories(data).is_ok_and(|dirs| {
                dirs.iter().any(|dir| {
                    let cfg = read_config(dir);
                    cfg.enabled && !cfg.paused
                })
            }))
}

pub(super) fn set_paused(data: &Path, id: Option<&str>, paused: bool) -> Result<(), String> {
    let _lock = lock_cloud_state();
    let dir = selected(data, id)?;
    let mut cfg = read_config(&dir);
    if !cfg.enabled {
        return Err("Repository configuration unavailable".into());
    }
    cfg.paused = paused;
    write_json_atomic(&cloud_config_path(&dir), &cfg).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn save_sync_repository_set_paused(
    app: tauri::AppHandle,
    id: Option<String>,
    paused: bool,
) -> Result<(), String> {
    command(app.clone(), move |data| {
        set_paused(data, id.as_deref(), paused)
    })
    .await?;
    #[cfg(windows)]
    crate::game_windows::tray::checked(&app, "", false);
    Ok(())
}

pub(super) fn unique(data: &Path, backend: &CloudBackendConfig) -> Result<(), String> {
    recover(data)?;
    for dir in directories(data)? {
        if backend_identity_matches(&read_config(&dir).backend, backend) {
            return Err("Repository already configured".into());
        }
    }
    Ok(())
}

// The slot remains the durable source until all primary files have been
// replaced. Replay under the settings lock after an interruption. No secrets
// or paths are stored in the journal.
#[derive(Serialize, Deserialize)]
struct Promotion {
    id: String,
    previous: Option<String>,
    launch: bool,
    exit: bool,
}

fn journal(data: &Path) -> PathBuf {
    base(data).join("promotion.json")
}

pub(super) fn recover(data: &Path) -> Result<(), String> {
    handoff::recover(data)?;
    let bytes = match fs::read(journal(data)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let change: Promotion = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    finish(data, change)
}

fn finish(data: &Path, change: Promotion) -> Result<(), String> {
    let mut ids = members(data)?;
    if !valid_slot(&change.id) {
        return Err("Invalid promotion slot".into());
    }
    let dir = base(data).join(&change.id);
    if ids.first() == Some(&change.id) {
        let mut cfg = read_config(&dir);
        let next = backend_identity_tag(&cfg.backend)
            .filter(|_| cfg.enabled)
            .ok_or("Repository configuration unavailable")?;
        cfg.auto_sync_on_launch = change.launch;
        cfg.auto_sync_on_exit = change.exit;
        let secrets = load_cloud_secrets_unlocked(&dir)?.0;
        let mut pending: Vec<PendingCloudEntry> = match fs::read(cloud_pending_path(data)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.to_string()),
        };
        for item in &mut pending {
            if item.destination_id.is_empty()
                || Some(&item.destination_id) == change.previous.as_ref()
            {
                item.destination_id.clone_from(&next);
                item.generation = save_sync::next_delivery_generation(item.generation);
            }
        }
        CLOUD_SECRETS
            .write(&cloud_secrets_path(data), &secrets)
            .map_err(|e| e.to_string())?;
        write_json_atomic(&cloud_config_path(data), &cfg).map_err(|e| e.to_string())?;
        save_pending_cloud_unlocked(data, &pending)?;
        ids.remove(0);
        write_json_atomic(&index(data), &ids).map_err(|e| e.to_string())?;
    } else if ids.contains(&change.id) {
        return Err("Repository order changed during promotion".into());
    }
    forget(&dir)?;
    fs::remove_file(journal(data)).map_err(|e| e.to_string())
}

pub(super) fn promote(data: &Path) -> Result<Option<CloudStatusView>, String> {
    recover(data)?;
    let Some(id) = members(data)?.into_iter().next() else {
        return Ok(None);
    };
    let primary = read_config(data);
    let dir = base(data).join(&id);
    if !read_config(&dir).enabled {
        return Err("Repository configuration unavailable".into());
    }
    load_cloud_secrets_unlocked(&dir)?;
    let change = Promotion {
        id,
        previous: backend_identity_tag(&primary.backend),
        launch: primary.auto_sync_on_launch,
        exit: primary.auto_sync_on_exit,
    };
    write_json_atomic(&journal(data), &change).map_err(|e| e.to_string())?;
    finish(data, change)?;
    let (sec, protection) = load_cloud_secrets_unlocked(data)?;
    Ok(Some(cloud_status(read_config(data), &sec, protection)))
}

pub(super) fn valid_slot(id: &str) -> bool {
    id.starts_with("slot_") && id.len() <= 64 && valid_id(id)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct View {
    pub(super) id: String,
    pub(super) status: CloudStatusView,
    pub(super) error: Option<String>,
}

pub(super) fn list(data: &Path) -> Result<Vec<View>, String> {
    let _lock = lock_cloud_state();
    recover(data)?;
    members(data)?
        .into_iter()
        .map(|id| {
            let slot = base(data).join(&id);
            let cfg = load_cloud_config_unlocked(&slot);
            let (sec, protection, error) = match load_cloud_secrets_unlocked(&slot) {
                Ok((sec, protection)) => (
                    secrets_for_backend(&cfg.backend, &sec),
                    protection,
                    (!cfg.enabled).then(|| "Repository configuration unavailable".into()),
                ),
                Err(e) => (CloudSecrets::default(), Protection::Empty, Some(e)),
            };
            Ok(View {
                id,
                status: cloud_status(cfg, &sec, protection),
                error,
            })
        })
        .collect()
}

fn slot(data: &Path, ids: &[String], id: &str) -> Result<PathBuf, String> {
    if !ids.iter().any(|v| v == id) {
        return Err("Unknown repository".into());
    }
    Ok(base(data).join(id))
}

pub(super) fn configure(
    data: &Path,
    id: Option<&str>,
    input: CloudConfigureInput,
) -> Result<(), String> {
    let _lock = lock_cloud_state();
    recover(data)?;
    configure_locked(data, id, input, None)
}

pub(super) fn configure_locked(
    data: &Path,
    id: Option<&str>,
    mut input: CloudConfigureInput,
    pin: Option<String>,
) -> Result<(), String> {
    input.resolve_passphrase(data)?;
    let primary = load_cloud_config_unlocked(data);
    let backend = validate_and_normalize_backend(input.backend.clone())?;
    if !primary.enabled || !input.enabled || matches!(backend, CloudBackendConfig::None) {
        return Err("Enable the primary repository first".into());
    }
    let mut ids = members(data)?;
    let available = std::iter::once(data.to_owned()).chain(
        ids.iter()
            .filter(|s| Some(s.as_str()) != id)
            .map(|s| base(data).join(s)),
    );
    for other in available {
        let existing = load_cloud_config_unlocked(&other);
        if backend_identity_matches(&existing.backend, &backend) {
            return Err("Repository already configured".into());
        }
    }
    let dir = if let Some(id) = id {
        let dir = slot(data, &ids, id)?;
        if !backend_identity_matches(&load_cloud_config_unlocked(&dir).backend, &backend) {
            return Err("Remove the previous repository before changing its destination".into());
        }
        dir
    } else {
        if ids.len() >= MAX_EXTRA {
            return Err("Up to eight repositories can sync at once".into());
        }
        let key = new_random_id("slot");
        let dir = base(data).join(&key);
        fs::create_dir_all(base(data)).map_err(|e| e.to_string())?;
        fs::create_dir(&dir).map_err(|e| e.to_string())?;
        ids.push(key);
        dir
    };
    input.auto_sync_on_launch = primary.auto_sync_on_launch;
    input.auto_sync_on_exit = primary.auto_sync_on_exit;
    let result = configure_unlocked(&dir, input, backend, pin).and_then(|_| {
        if id.is_none() {
            write_json_atomic(&index(data), &ids).map_err(|e| e.to_string())?;
        }
        Ok(())
    });
    if id.is_none() && result.is_err() {
        // This slot was allocated exclusively by this call, before publication.
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

pub(super) fn remove(data: &Path, id: &str) -> Result<(), String> {
    let _lock = lock_cloud_state();
    recover(data)?;
    let mut ids = members(data)?;
    let dir = slot(data, &ids, id)?;
    ids.retain(|key| key != id);
    write_json_atomic(&index(data), &ids).map_err(|e| e.to_string())?;
    forget(&dir)
}

pub(super) fn forget(dir: &Path) -> Result<(), String> {
    for file in [cloud_secrets_path(dir), cloud_config_path(dir)] {
        if let Err(e) = fs::remove_file(file)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e.to_string());
        }
    }
    Ok(())
}

async fn command<T: Send + 'static>(
    app: tauri::AppHandle,
    run: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || run(&data))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn save_sync_repositories(app: tauri::AppHandle) -> Result<Vec<View>, String> {
    command(app, list).await
}

#[tauri::command]
pub(crate) async fn save_sync_repository_configure(
    app: tauri::AppHandle,
    id: Option<String>,
    input: CloudConfigureInput,
) -> Result<Vec<View>, String> {
    command(app, move |data| {
        configure(data, id.as_deref(), input)?;
        list(data)
    })
    .await
}

#[tauri::command]
pub(crate) async fn save_sync_repository_remove(
    app: tauri::AppHandle,
    id: String,
) -> Result<Vec<View>, String> {
    command(app, move |data| {
        remove(data, &id)?;
        list(data)
    })
    .await
}

#[tauri::command]
pub(crate) async fn save_sync_repository_test(
    app: tauri::AppHandle,
    id: Option<String>,
    input: Option<CloudConfigureInput>,
) -> Result<CloudTestResult, String> {
    command(app, move |data| {
        let path = match id {
            Some(id) => {
                let _lock = lock_cloud_state();
                selected(data, Some(&id))?
            }
            None => base(data).join(new_random_id("probe")),
        };
        test_repository_connection(data, &path, input)
    })
    .await
}
