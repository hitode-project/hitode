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
            [
                "存档发生冲突，请选择要保留的进度。",
                "セーブが競合しています。残すデータを選択してください。",
                "Save conflict. Choose which progress to keep.",
            ],
        ),
        ("failed", Some("auth")) => tray::notify(
            app,
            [
                "云端存档需要重新验证，请检查同步设置。",
                "クラウドの認証情報を確認してください。",
                "Check your cloud credentials in Save sync.",
            ],
        ),
        _ => {}
    }
}

struct Wake(SyncSender<()>);

pub(crate) fn request(app: &AppHandle) {
    let _ = app.state::<Wake>().0.try_send(());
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
        let mut failures = 0u32;
        let mut first = true;
        loop {
            let manual = if first {
                first = false;
                false
            } else {
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(()) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            // While the manager is open its existing coordinator owns probes
            // and retries. Closing it never discards pending transfers.
            if !manual && app.get_webview_window("main").is_some() {
                continue;
            }
            if app.state::<Activity>().is_busy() {
                continue;
            }
            let _ = sync_lan::probe_lan_presence(&app, manual);
            if (manual || Instant::now() >= retry)
                && sync_cloud::list_pending_cloud(&data)
                    .iter()
                    .any(|task| !matches!(task.reason.as_str(), "auth" | "conflict"))
            {
                let result = sync_cloud::retry_pending_cloud_uploads(&app, false, None);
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
            tray::refresh(&app);
            if manual {
                let _ = app.emit("windows_sync_checked", ());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SAVE-10
    #[test]
    fn offline_retry_is_bounded() {
        assert_eq!(retry_delay(0).as_secs(), 30);
        assert!(retry_delay(2) > retry_delay(1));
        assert_eq!(retry_delay(u32::MAX).as_secs(), 600);
    }
}
