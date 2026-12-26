//! Each device publishes only its own counters. Remote statistics are a
//! display overlay: they never enter the library file or third-party uploads.
use super::{
    DeviceHeadsDoc, SyncLocalState, load_or_create_device_identity, load_sync_state,
    resolve_work_key, with_sync_state_mut,
};
use crate::library::{Library, LibraryGame};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, sync::Mutex};
use tauri::Manager;

pub(crate) use crate::library::play_history::{Counters, Sharing};

pub(super) fn publish(
    state: &SyncLocalState,
    game: &LibraryGame,
    key: &str,
    shared: &mut BTreeMap<String, Counters>,
) -> bool {
    if state.history.get(&game.id).is_none_or(|opt| opt.key != key) {
        return shared.remove(key).is_some();
    }
    let row = Counters {
        seconds: game.play_seconds,
        daily: game.daily.clone(),
    };
    if !row.valid() || shared.get(key) == Some(&row) {
        return false;
    }
    // Keep room for save heads and subtitles in the metadata envelope.
    let old = shared.insert(key.into(), row);
    if serde_json::to_vec(&shared).map_or(true, |data| data.len() > 1024 * 1024) {
        if let Some(previous) = old {
            shared.insert(key.into(), previous);
        } else {
            shared.remove(key);
        }
        return false;
    }
    true
}

pub(super) fn receive(
    state: &mut SyncLocalState,
    game: &LibraryGame,
    key: &str,
    docs: &[DeviceHeadsDoc],
    own: &str,
) {
    if let Some(opt) = state.history.get_mut(&game.id)
        && opt.key == key
    {
        for doc in docs {
            if let Some(row) = doc.play_history.get(key) {
                opt.merge(own, &doc.device_id, row);
            }
        }
    }
}

pub(crate) fn present(data_dir: &Path, games: &mut [LibraryGame]) {
    let state = load_sync_state(data_dir);
    if state.history.is_empty() {
        return;
    }
    let Ok(identity) = load_or_create_device_identity(data_dir) else {
        return;
    };
    for game in games {
        if let Some(opt) = state.history.get(&game.id)
            && resolve_work_key(game, &state, &identity.device_id, None).as_ref() == Some(&opt.key)
        {
            opt.apply(&mut game.play_seconds, &mut game.daily);
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Preference {
    enabled: bool,
    minutes: u64,
}

#[tauri::command]
pub(crate) async fn play_history(
    app: tauri::AppHandle,
    game_id: String,
    enabled: Option<bool>,
) -> Result<Preference, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = app.path().app_data_dir().map_err(|_| "storage")?;
        let game = {
            let lib = app.state::<Mutex<Library>>();
            let lib = lib.lock().map_err(|_| "storage")?;
            if enabled == Some(true) && !lib.track_play_time {
                return Err("tracking".into());
            }
            lib.games[lib.game(&game_id).map_err(|_| "changed")?].clone()
        };
        let minutes = game.play_seconds.saturating_add(30) / 60;
        let state = load_sync_state(&dir);
        if enabled.is_none() && !state.history.contains_key(&game_id) {
            return Ok(Preference {
                enabled: false,
                minutes,
            });
        }
        let identity = load_or_create_device_identity(&dir).map_err(|_| "storage")?;
        let key = resolve_work_key(&game, &state, &identity.device_id, None);
        if let Some(on) = enabled {
            if on && key.is_none() {
                return Err("unlinked".into());
            }
            with_sync_state_mut(&dir, |state| {
                state.history.remove(&game_id);
                if on && let Some(key) = key {
                    state.history.insert(game_id, Sharing::new(key));
                }
                state.local_head_seq = state.local_head_seq.saturating_add(1);
            })
            .map_err(|_| "storage")?;
            return Ok(Preference {
                enabled: on,
                minutes,
            });
        }
        Ok(Preference {
            enabled: state
                .history
                .get(&game_id)
                .is_some_and(|entry| Some(&entry.key) == key.as_ref()),
            minutes,
        })
    })
    .await
    .map_err(|_| "storage".to_owned())?
}
