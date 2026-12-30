//! The UI and LAN listener must see the very same grants and manifest cache.
use super::{
    protocol::Access,
    publisher::{Permissions, Publisher},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
use tauri::{AppHandle, Manager};

pub(crate) fn publisher(data: &Path) -> Arc<Publisher> {
    static HOSTS: OnceLock<Mutex<HashMap<PathBuf, Arc<Publisher>>>> = OnceLock::new();
    HOSTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(data.to_owned())
        .or_insert_with(|| Arc::new(Publisher::new(data)))
        .clone()
}

pub(crate) fn forget(data: &Path, peer: &str) -> Result<(), String> {
    let publisher = publisher(data);
    let current = publisher.permissions(peer)?;
    if current.full_library || !current.grants.is_empty() {
        publisher.revoke_peer(peer)?;
    }
    Ok(())
}

fn paired(data: &Path, peer: &str) -> Result<(), String> {
    if !crate::sync_lan::load_lan_config(data)?
        .peers
        .iter()
        .any(|p| p.device_id == peer)
    {
        return Err("network_denied".into());
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn library_grants(app: AppHandle, peer: String) -> Result<Permissions, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    paired(&data, &peer)?;
    publisher(&data).permissions(&peer)
}

#[tauri::command]
pub(crate) async fn library_share_all(
    app: AppHandle,
    peer: String,
    enabled: bool,
) -> Result<Permissions, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    paired(&data, &peer)?;
    let host = publisher(&data);
    if enabled {
        host.share_library(&peer)?;
        if let Err(err) = paired(&data, &peer) {
            host.revoke_peer(&peer)?;
            return Err(err);
        }
    } else {
        host.revoke_peer(&peer)?;
    }
    host.permissions(&peer)
}

#[tauri::command]
pub(crate) async fn library_share(
    app: AppHandle,
    peer: String,
    game_id: String,
    access: Option<Access>,
    offer: bool,
) -> Result<Permissions, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        paired(&data, &peer)?;
        let host = publisher(&data);
        host.grant(&peer, &game, access, offer)?;
        if let Err(err) = paired(&data, &peer) {
            host.revoke_peer(&peer)?;
            return Err(err);
        }
        host.permissions(&peer)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn library_readiness(
    app: AppHandle,
    game_id: String,
) -> Result<super::protocol::Readiness, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || publisher(&data).readiness(&game))
        .await
        .map_err(|e| e.to_string())?
}
