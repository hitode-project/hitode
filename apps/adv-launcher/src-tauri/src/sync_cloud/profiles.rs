//! Additional repositories use the original credential and configuration codec.
//! The legacy cloud.json stays in place and owns the group's scheduling policy.
use super::*;
use tauri::Manager;

const MAX_EXTRA: usize = 7;

fn base(data: &Path) -> PathBuf {
    save_sync::sync_dir(data).join("repositories")
}

fn index(data: &Path) -> PathBuf {
    base(data).join("members.json")
}

// Only locally allocated slots are addressable. Neither a network response nor
// a configuration bundle can select a filesystem location for credentials.
fn members(data: &Path) -> Result<Vec<String>, String> {
    let bytes = match fs::read(index(data)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let ids: Vec<String> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if ids.len() > MAX_EXTRA
        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        || ids
            .iter()
            .any(|id| !id.starts_with("slot_") || id.len() > 64 || !valid_id(id))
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

pub(super) fn require_empty(data: &Path) -> Result<(), String> {
    if !members(data)?.is_empty() {
        return Err("Remove additional repositories before changing the primary repository".into());
    }
    Ok(())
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
    mut input: CloudConfigureInput,
) -> Result<(), String> {
    let _lock = lock_cloud_state();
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
    let result = configure_unlocked(&dir, input, backend).and_then(|_| {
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
    let mut ids = members(data)?;
    let dir = slot(data, &ids, id)?;
    ids.retain(|key| key != id);
    write_json_atomic(&index(data), &ids).map_err(|e| e.to_string())?;
    for file in [cloud_secrets_path(&dir), cloud_config_path(&dir)] {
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
    input: CloudConfigureInput,
) -> Result<CloudTestResult, String> {
    command(app, move |data| {
        let path = match id {
            Some(id) => slot(data, &members(data)?, &id)?,
            None => base(data).join(new_random_id("probe")),
        };
        test_repository_connection(data, &path, Some(input))
    })
    .await
}
