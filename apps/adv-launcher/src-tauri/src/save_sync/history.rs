//! Each device publishes only its own counters. Remote statistics are a
//! display overlay: they never enter the library file or third-party uploads.
use super::{
    DeviceHeadsDoc, SyncLocalState, load_or_create_device_identity, load_sync_state,
    resolve_work_key, with_sync_state_mut,
};
use crate::library::{Library, LibraryGame};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::BTreeMap, path::Path, sync::Mutex};
use tauri::Manager;

pub(crate) use crate::library::play_history::{Counters, Sharing};

// Passive LAN requests must honor tracking without taking the library lock.
// The launcher has one library. Only its committed setting is mirrored here.
static TRACKING: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_tracking(enabled: bool) {
    TRACKING.store(enabled, Ordering::Release);
}

fn tracking() -> bool {
    TRACKING.load(Ordering::Acquire)
}

pub(super) fn active(state: &SyncLocalState) -> bool {
    tracking() && !state.history_preferences.disabled
}

pub(super) fn publish(
    state: &SyncLocalState,
    game: &LibraryGame,
    key: &str,
    shared: &mut BTreeMap<String, Counters>,
) -> bool {
    if !state.history_preferences.shares(&game.id, tracking()) || game.play_seconds == 0 {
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
    if !state.history_preferences.shares(&game.id, tracking()) {
        return;
    }
    for doc in docs {
        if doc.device_id != own
            && let Some(row) = doc.play_history.get(key)
        {
            let opt = state
                .history
                .entry(game.id.clone())
                .or_insert_with(|| Sharing::new(key.into()));
            if opt.key != key {
                *opt = Sharing::new(key.into());
            }
            opt.merge(own, &doc.device_id, row);
        }
    }
}

pub(crate) fn present(data_dir: &Path, games: &mut [LibraryGame]) {
    let Ok(state) = load_sync_state(data_dir) else {
        return;
    };
    if !active(&state) || state.history.is_empty() {
        return;
    }
    let Ok(identity) = load_or_create_device_identity(data_dir) else {
        return;
    };
    for game in games {
        if state.history_preferences.shares(&game.id, tracking())
            && let Some(opt) = state.history.get(&game.id)
            && resolve_work_key(game, &state, &identity.device_id, None).as_ref() == Some(&opt.key)
        {
            opt.apply(&mut game.play_seconds, &mut game.daily);
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Preference {
    global: bool,
    enabled: bool,
    linked: bool,
    minutes: u64,
    total: u64,
}

#[tauri::command]
pub(crate) async fn play_history(
    app: tauri::AppHandle,
    game_id: Option<String>,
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
            game_id
                .as_deref()
                .map(|id| lib.game(id).map(|i| lib.games[i].clone()))
                .transpose()
                .map_err(|_| "changed")?
        };
        let mut state = load_sync_state(&dir)?;
        let key = if let Some(game) = &game {
            let identity = load_or_create_device_identity(&dir).map_err(|_| "storage")?;
            resolve_work_key(game, &state, &identity.device_id, None)
        } else {
            None
        };
        if let Some(on) = enabled {
            // A preference may be saved before a work key can be resolved.
            // Publication still requires a matching key on both devices.
            with_sync_state_mut(&dir, |state| {
                let prefs = &mut state.history_preferences;
                match &game_id {
                    None => prefs.disabled = !on,
                    Some(id) if on => {
                        prefs.excluded.remove(id);
                    }
                    Some(id) => {
                        prefs.excluded.insert(id.clone());
                    }
                }
                state.local_head_seq = state.local_head_seq.saturating_add(1);
            })
            .map_err(|_| "storage")?;
            state = load_sync_state(&dir)?;
        }
        let prefs = &state.history_preferences;
        let seconds = game.as_ref().map_or(0, |game| game.play_seconds);
        let mut total = seconds;
        if let Some(id) = &game_id
            && prefs.shares(id, tracking())
            && let Some(opt) = state.history.get(id)
            && Some(&opt.key) == key.as_ref()
        {
            opt.apply(&mut total, &mut BTreeMap::new());
        }
        Ok(Preference {
            global: !prefs.disabled,
            enabled: game_id
                .as_ref()
                .is_none_or(|id| !prefs.excluded.contains(id)),
            linked: key.is_some(),
            minutes: seconds.saturating_add(30) / 60,
            total: total.saturating_add(30) / 60,
        })
    })
    .await
    .map_err(|_| "storage".to_owned())?
}
