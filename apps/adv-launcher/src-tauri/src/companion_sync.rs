//! Windows session handoff. The shared transfer engines own the durable
//! queues, conflict rules and credentials. A closed webview has no JS timers.
use crate::{game_storage::Activity, game_windows::tray, sync_cloud, sync_lan};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

pub(crate) struct Pending(Option<(String, u64)>);

/// Called under the same lease as the local snapshot.
pub(crate) fn enqueue(app: &AppHandle, id: &str) -> Pending {
    sync_lan::mark_all_peers_pending_for_game(app, id);
    Pending(sync_cloud::enqueue_after_game_exit(app, id))
}

impl Pending {
    /// Release the gameplay lease before either transport can claim it.
    pub(crate) fn push(self, app: &AppHandle, id: &str) {
        let lan = app.clone();
        let game = id.to_owned();
        std::thread::spawn(move || sync_lan::push_after_game_exit(&lan, &game));
        sync_cloud::push_after_game_exit(app, id, false, self.0);
    }
}

pub(crate) fn cloud_event(app: &AppHandle, event: &sync_cloud::CloudSyncEvent) {
    tray::refresh(app);
    if app.get_webview_window("main").is_some() {
        return;
    }
    match (event.phase.as_str(), event.reason.as_deref()) {
        ("conflict", _) | ("failed", Some("conflict")) => tray::notify(
            app,
            tray::SyncTarget::game(&event.game_id),
            [
                "存档发生冲突，请选择要保留的进度。",
                "セーブが競合しています。残すデータを選択してください。",
                "Save conflict. Choose which progress to keep.",
            ],
        ),
        ("failed", Some("auth")) => tray::notify(
            app,
            tray::SyncTarget::SaveSync,
            [
                "存档仓库需要重新验证，请检查同步设置。",
                "セーブリポジトリの認証情報を確認してください。",
                "Check your save repository credentials in Saves & sync.",
            ],
        ),
        _ => {}
    }
}

struct Wake(SyncSender<()>);

pub(crate) fn request(app: &AppHandle) {
    let _ = app.state::<Wake>().0.try_send(());
}

/// Coalesce menu clicks and keep the request until the activity lease is
/// available, including when the manager window has since reopened.
#[derive(Default)]
struct ManualSync(bool);

impl ManualSync {
    fn poll(&mut self, requested: bool, busy: bool) -> Option<bool> {
        self.0 |= requested;
        if busy {
            return None;
        }
        Some(std::mem::take(&mut self.0))
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(if self.0 { 1 } else { 30 })
    }
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((30u64 << failures.min(5)).min(600))
}

pub(crate) fn setup(app: &AppHandle) {
    let (tx, rx) = mpsc::sync_channel(1);
    app.manage(Wake(tx));
    let app = app.clone();
    std::thread::spawn(move || {
        let Ok(data) = app.path().app_data_dir() else {
            return;
        };
        let mut retry = Instant::now();
        let mut prefetch = retry + Duration::from_secs(30);
        let mut failures = 0u32;
        let mut first = true;
        let mut pending = ManualSync::default();
        loop {
            let requested = if first {
                first = false;
                false
            } else {
                match rx.recv_timeout(pending.interval()) {
                    Ok(()) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            let Some(manual) = pending.poll(requested, app.state::<Activity>().is_busy()) else {
                continue;
            };
            // While the manager is open its existing coordinator owns probes
            // and retries. Closing it never discards pending transfers.
            if !manual && app.get_webview_window("main").is_some() {
                continue;
            }
            let lan = sync_lan::probe_lan_presence(&app, manual);
            let mut health = None;
            if manual
                || (Instant::now() >= retry
                    && sync_cloud::list_pending_cloud(&data)
                        .iter()
                        .any(|task| task.reason != "conflict" && task.reason != "auth"))
            {
                let result = sync_cloud::retry_pending_cloud_uploads(&app, manual, None);
                health = Some(
                    result
                        .as_ref()
                        .map_or("offline".to_owned(), |r| r.health.status.clone()),
                );
                if result.is_ok_and(|res| {
                    res.remaining
                        .iter()
                        .all(|item| matches!(item.reason.as_str(), "auth" | "conflict"))
                }) {
                    failures = 0;
                } else {
                    failures = failures.saturating_add(1u32);
                }
                retry = Instant::now() + retry_delay(failures);
            }
            if !manual && Instant::now() >= prefetch && !app.state::<Activity>().is_busy() {
                prefetch = Instant::now() + Duration::from_secs(300);
                let handle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = sync_cloud::prefetch::prefetch_recent_games(&handle);
                });
            }
            if let Some(mut status) = health {
                if status != "auth_error"
                    && (lan.is_err()
                        || lan
                            .as_ref()
                            .is_ok_and(|r| r.peers.iter().any(|p| !p.online)))
                {
                    status = "offline".into();
                }
                tray::checked(&app, &status, manual);
            } else {
                tray::refresh(&app);
            }
            if manual {
                let _ = app.emit("windows_sync_checked", ());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-15
    #[test]
    fn tray_clicks_during_play_run_once_when_idle() {
        let mut pending = ManualSync::default();
        let activity = Activity::default();
        let lease = activity.acquire().unwrap();
        let idle_interval = pending.interval();
        for click in [true, false, true, false] {
            assert_eq!(pending.poll(click, activity.is_busy()), None);
            assert!(pending.interval() < idle_interval);
        }
        drop(lease);
        assert_eq!(pending.poll(false, activity.is_busy()), Some(true));
        assert_eq!(pending.poll(false, activity.is_busy()), Some(false));
        assert_eq!(pending.interval(), idle_interval);
    }

    // spec: HOST-SAVE-10
    #[test]
    fn offline_retry_is_bounded() {
        assert_eq!(retry_delay(0).as_secs(), 30);
        assert!(retry_delay(2) > retry_delay(1));
        assert_eq!(retry_delay(u32::MAX).as_secs(), 600);
    }
}
