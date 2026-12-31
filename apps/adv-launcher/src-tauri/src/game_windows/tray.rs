//! Keep the native event loop alive after the last window is destroyed.
//! Background tasks retain only AppHandles, so no WebView is needed while idle.

use crate::library::{Library, LibraryGame};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Runtime, WebviewWindowBuilder, Wry};
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastTemplateType};
use windows::core::{HSTRING, IInspectable};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const BACKGROUND_ARG: &str = "--background";
const OPEN: &str = "windows-open";
const RECENT: &str = "windows-recent-";
const RECENT_LABEL: [&str; 3] = ["最近游玩", "最近プレイしたゲーム", "Recent games"];
const SYNC: &str = "windows-sync";
const STATUS: &str = "windows-status";
const OBSERVE: &str = "windows-observe";
const QUIT: &str = "windows-quit";
const TRAY_ID: &str = "companion";
// Win32 uses a single ampersand as a menu mnemonic.
const SYNC_SETTINGS: [&str; 3] = ["存档与同步", "セーブと同期", "Saves && sync"];
const LABELS: [[&str; 3]; 5] = [
    ["打开游戏库", "ライブラリを開く", "Open library"],
    ["立即同步", "今すぐ同期", "Sync now"],
    [
        "暂停识别外部启动",
        "外部起動の検出を一時停止",
        "Pause external detection",
    ],
    [
        "恢复识别外部启动",
        "外部起動の検出を再開",
        "Resume external detection",
    ],
    ["退出 Hitode", "Hitode を終了", "Exit Hitode"],
];

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(default)]
pub(crate) struct Preferences {
    background: bool,
    observe: bool,
    startup: bool,
    notifications: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            background: true,
            observe: true,
            startup: false,
            notifications: true,
        }
    }
}

impl Preferences {
    fn keep_running(self, code: Option<i32>) -> bool {
        self.background && code.is_none()
    }

    fn start_hidden(self) -> bool {
        self.background && self.startup
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(flatten)]
    preferences: Preferences,
    // The WebView can be absent at login. Remember its last resolved locale.
    #[serde(default)]
    language: usize,
}

impl Settings {
    fn load(path: &Path) -> Self {
        match std::fs::read(path)
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).map_err(io::Error::other))
        {
            Ok(mut value) => {
                value.language = value.language.min(2);
                value
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(_) => {
                log::warn!("Could not load Windows companion preferences");
                Self {
                    preferences: Preferences {
                        background: false,
                        observe: false,
                        notifications: false,
                        startup: false,
                    },
                    language: 0,
                }
            }
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SyncTarget {
    SaveSync,
    GameSaves { game_id: String },
}

impl SyncTarget {
    pub(crate) fn game(id: &str) -> Self {
        Self::GameSaves {
            game_id: id.to_owned(),
        }
    }
}

struct Companion {
    settings: PathBuf,
    config: Mutex<Settings>,
    opening: AtomicBool,
    sync_target: Mutex<Option<SyncTarget>>,
    open: MenuItem<Wry>,
    status: MenuItem<Wry>,
    summary: MenuItem<Wry>,
    health: Mutex<String>,
    recent: Submenu<Wry>,
    sync: MenuItem<Wry>,
    track: MenuItem<Wry>,
    quit: MenuItem<Wry>,
}

impl Companion {
    fn prefs(&self) -> Preferences {
        self.config.lock().unwrap().preferences
    }

    fn language(&self) -> usize {
        self.config.lock().unwrap().language
    }

    fn translate(&self, index: usize) {
        let mut state = self.config.lock().unwrap();
        if index == state.language || index >= 3 {
            return;
        }
        state.language = index;
        if crate::credentials::write_private_json(&self.settings, &*state).is_err() {
            log::warn!("Could not remember Windows companion language");
        }
        drop(state);
        let _ = self.open.set_text(LABELS[0][index]);
        let _ = self.status.set_text(SYNC_SETTINGS[index]);
        let _ = self.recent.set_text(RECENT_LABEL[index]);
        let _ = self.sync.set_text(LABELS[1][index]);
        let _ = self.quit.set_text(LABELS[4][index]);
        self.update_track(self.prefs().observe);
    }

    fn update_track(&self, enabled: bool) {
        let label = if enabled { 2 } else { 3 };
        let _ = self.track.set_text(LABELS[label][self.language()]);
    }
}

pub(crate) fn background_start() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == BACKGROUND_ARG)
}

fn login_command(exe: &Path) -> OsString {
    let mut value = OsString::from("\"");
    value.push(exe);
    value.push("\" ");
    value.push(BACKGROUND_ARG);
    value
}

fn login_enabled(id: &str) -> io::Result<bool> {
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_QUERY_VALUE)?;
    let command: OsString = key.get_value(id)?;
    Ok(command == login_command(&std::env::current_exe()?))
}

/// Register only on an explicit preference change. A copied JSON profile
/// cannot register an executable or silently turn login launch back on.
fn set_login(id: &str, enabled: bool) -> io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enabled {
        let (key, _) = hkcu.create_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
        key.set_value(id, &login_command(&std::env::current_exe()?))
    } else {
        let key = hkcu.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
        key.delete_value(id)
    }
}

fn configure(app: &AppHandle, preferences: Option<Preferences>) -> Result<Preferences, String> {
    let state = app.state::<Companion>();
    let Some(next) = preferences else {
        return Ok(state.prefs());
    };
    if next.startup && !next.background {
        return Err("Enable the background companion before login launch".into());
    }
    let mut current = state.config.lock().unwrap();
    let id = &app.config().identifier;
    let change_login = current.preferences.startup != next.startup;
    if change_login {
        set_login(id, next.startup).map_err(|e| e.to_string())?;
    }
    let updated = Settings {
        preferences: next,
        language: current.language,
    };
    if let Err(error) = crate::credentials::write_private_json(&state.settings, &updated) {
        if change_login {
            let _ = set_login(id, current.preferences.startup);
        }
        return Err(error.to_string());
    }
    *current = updated;
    drop(current);
    state.update_track(next.observe);
    refresh(app);
    let _ = app.emit("windows_companion_changed", next);
    Ok(next)
}

#[tauri::command]
pub(crate) async fn windows_companion(
    app: AppHandle,
    preferences: Option<Preferences>,
) -> Result<Preferences, String> {
    tauri::async_runtime::spawn_blocking(move || configure(&app, preferences))
        .await
        .map_err(|e| e.to_string())?
}

pub(super) fn observing(app: &AppHandle) -> bool {
    app.state::<Companion>().prefs().observe
}

/// Record the target before waking a destroyed window. On a cold start the
/// frontend drains the same target on mount as on a live notification event.
#[tauri::command]
pub(crate) fn windows_take_sync_target(app: AppHandle) -> Option<SyncTarget> {
    app.state::<Companion>().sync_target.lock().unwrap().take()
}

fn show_sync(app: &AppHandle, target: SyncTarget) {
    *app.state::<Companion>().sync_target.lock().unwrap() = Some(target);
    open_window(app);
    let _ = app.emit("windows_open_sync", ());
}

/// Remember only the window identity. Closing to the tray must still release
/// WebView2, and a replacement window belongs to the player.
pub(super) fn minimize_for_game(app: &AppHandle) -> Option<isize> {
    let window = app.get_webview_window("main")?;
    if !window.is_visible().ok()? || window.is_minimized().ok()? {
        return None;
    }
    let id = window.hwnd().ok()?.0 as isize;
    window.minimize().ok()?;
    Some(id)
}

pub(super) fn restore_after_game(app: &AppHandle, id: isize) {
    if let Some(window) = app.get_webview_window("main")
        && window.hwnd().is_ok_and(|hwnd| hwnd.0 as isize == id)
        && window.is_visible().unwrap_or(false)
        && window.is_minimized().unwrap_or(false)
        && window.unminimize().is_ok()
    {
        let _ = window.set_focus();
    }
}

pub(crate) fn open_window(app: &AppHandle) {
    if app
        .try_state::<Companion>()
        .is_some_and(|s| s.opening.swap(true, Ordering::AcqRel))
    {
        return;
    }
    // WebView2 creation must run outside the Windows menu callback.
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let window = app.get_webview_window("main").or_else(|| {
            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|w| w.label == "main")?;
            match WebviewWindowBuilder::from_config(&app, config)
                .and_then(|builder| builder.build())
            {
                Ok(window) => Some(window),
                Err(error) => {
                    log::warn!("Could not restore the library window: {error}");
                    None
                }
            }
        });
        if let Some(window) = window {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        if let Some(state) = app.try_state::<Companion>() {
            state.opening.store(false, Ordering::Release);
        }
    });
}

pub(crate) fn set_language<R: Runtime>(app: &AppHandle<R>, index: usize) {
    if let Some(state) = app.try_state::<Companion>() {
        state.translate(index);
        refresh(app);
    }
}

// Keep the navigation label stable. The tooltip can show activity and
// pending transfers together without disclosing game titles or paths.
fn tooltip(language: usize, playing: bool, observe: bool, pending: usize) -> String {
    let mut text = String::from("Hitode");
    if playing {
        text.push_str([" · 游戏运行中", " · プレイ中", " · Playing"][language]);
    } else if !observe {
        text.push_str(
            [
                " · 已暂停识别外部启动",
                " · 外部起動の検出を一時停止中",
                " · External detection paused",
            ][language],
        );
    }
    if pending > 0 {
        let label = ["待同步", "同期待ち", "Pending sync"][language];
        text.push_str(&format!(" · {label} ({pending})"));
    }
    text
}

fn recent_games(games: &[LibraryGame]) -> Vec<&LibraryGame> {
    let mut recent: Vec<_> = games
        .iter()
        .filter(|g| !g.nsfw && g.setup.is_none() && g.last_played.is_some() && g.offline.is_none())
        .collect();
    recent.sort_by_key(|g| std::cmp::Reverse(g.last_played));
    recent.truncate(3);
    recent
}

fn update_recent(menu: &Submenu<Wry>, games: &[(String, String)]) -> tauri::Result<()> {
    for item in menu.items()? {
        menu.remove(&item)?;
    }
    for (id, title) in games {
        menu.append(&MenuItem::with_id(
            menu.app_handle(),
            format!("{RECENT}{id}"),
            title.replace('&', "&&"),
            true,
            None::<&str>,
        )?)?;
    }
    menu.set_enabled(!games.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Summary {
    Unconfigured,
    Ready,
    Connected,
    Paused,
    Pending(usize),
    Offline,
    Auth,
    Conflict,
}

impl Summary {
    fn classify(health: &str, pending: usize, conflict: bool, auth: bool) -> Self {
        if conflict {
            return Self::Conflict;
        }
        if health == "paused" {
            return Self::Paused;
        }
        if auth || health == "auth_error" {
            return Self::Auth;
        }
        if pending > 0 {
            return Self::Pending(pending);
        }
        match health {
            "disabled" => Self::Unconfigured,
            "connected" => Self::Connected,
            "offline" | "degraded" => Self::Offline,
            _ => Self::Ready,
        }
    }

    fn line(self, lang: usize) -> String {
        let value = match self {
            Self::Unconfigured => ["未配置", "未設定", "Not configured"],
            Self::Ready => ["就绪", "待機中", "Ready"],
            Self::Connected => ["已连接", "接続済み", "Connected"],
            Self::Paused => ["已暂停", "一時停止中", "Paused"],
            Self::Pending(_) => ["待上传", "アップロード待ち", "Pending uploads"],
            Self::Offline => ["连接异常", "接続エラー", "Connection issue"],
            Self::Auth => ["凭据异常", "認証エラー", "Check credentials"],
            Self::Conflict => ["存档冲突", "競合あり", "Save conflict"],
        };
        let mut text = format!("{}{}", ["同步：", "同期：", "Sync: "][lang], value[lang]);
        if let Self::Pending(count) = self {
            text.push_str(&format!(" ({count})"));
        }
        text
    }

    fn feedback(self) -> [&'static str; 3] {
        match self {
            Self::Conflict => [
                "存档发生冲突，请选择要保留的进度。",
                "セーブが競合しています。残すデータを選択してください。",
                "Save conflict. Choose which progress to keep.",
            ],
            Self::Auth => [
                "请检查存档仓库的凭据。",
                "セーブリポジトリの認証情報を確認してください。",
                "Check your save repository credentials.",
            ],
            Self::Offline | Self::Pending(_) => [
                "同步尚未完成，请在连接恢复后重试。",
                "同期が完了していません。接続後に再試行してください。",
                "Sync incomplete. Retry when connected.",
            ],
            Self::Paused => ["同步已暂停。", "同期は一時停止中です。", "Sync is paused."],
            Self::Unconfigured => [
                "尚未配置同步。",
                "同期が設定されていません。",
                "Sync is not configured.",
            ],
            Self::Connected | Self::Ready => [
                "同步检查完成，没有待上传的存档。",
                "同期を確認しました。アップロード待ちはありません。",
                "Sync checked. No uploads pending.",
            ],
        }
    }
}

fn summary(dir: &Path, health: &str) -> (Summary, usize) {
    use crate::{sync_cloud, sync_lan};
    let cloud = sync_cloud::load_cloud_config(dir);
    let tasks = sync_cloud::list_pending_cloud(dir);
    let lan = sync_lan::list_pending_lan(dir).len();
    let pending = tasks.len() + lan;
    let health = if cloud.enabled && !sync_cloud::profiles::has_active(dir, &cloud) {
        "paused"
    } else if !cloud.enabled
        && !sync_lan::load_lan_config(dir).is_ok_and(|c| c.enabled && !c.peers.is_empty())
    {
        "disabled"
    } else if matches!(health, "paused" | "disabled") {
        ""
    } else {
        health
    };
    (
        Summary::classify(
            health,
            pending,
            tasks.iter().any(|p| p.reason == "conflict"),
            tasks.iter().any(|p| p.reason == "auth"),
        ),
        pending,
    )
}

pub(crate) fn checked(app: &AppHandle, health: &str, manual: bool) {
    let Some(state) = app.try_state::<Companion>() else {
        return;
    };
    *state.health.lock().unwrap() = health.to_owned();
    if manual && let Ok(dir) = app.path().app_data_dir() {
        notify(
            app,
            SyncTarget::SaveSync,
            summary(&dir, health).0.feedback(),
        );
    } else {
        refresh(app);
    }
}

pub(crate) fn refresh<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(state) = app.try_state::<Companion>() else {
            return;
        };
        let Ok(dir) = app.path().app_data_dir() else {
            return;
        };
        let health = state.health.lock().unwrap().clone();
        let (status, pending) = summary(&dir, &health);
        let _ = state.summary.set_text(status.line(state.language()));
        let menu = state.recent.clone();
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let library = handle.state::<Mutex<Library>>();
            let games = recent_games(&library.lock().unwrap().games)
                .into_iter()
                .map(|g| (g.id.clone(), g.title.clone()))
                .collect::<Vec<_>>();
            let _ = update_recent(&menu, &games);
        });
        if let Some(icon) = app.tray_by_id(TRAY_ID) {
            let playing = app.state::<super::Sessions>().active().is_some();
            let text = tooltip(state.language(), playing, state.prefs().observe, pending);
            let _ = icon.set_tooltip(Some(text));
        }
    });
}

fn toast(
    app: &AppHandle,
    text: &str,
    target: SyncTarget,
    tag: &str,
) -> windows::core::Result<ToastNotification> {
    let xml = ToastNotificationManager::GetTemplateContent(ToastTemplateType::ToastText02)?;
    let fields = xml.GetElementsByTagName(&HSTRING::from("text"))?;
    for (i, value) in ["Hitode", text].iter().enumerate() {
        fields
            .Item(i as u32)?
            .AppendChild(&xml.CreateTextNode(&HSTRING::from(*value))?)?;
    }
    if tag == "launch-save" {
        let audio = xml.CreateElement(&HSTRING::from("audio"))?;
        audio.SetAttribute(&HSTRING::from("silent"), &HSTRING::from("true"))?;
        xml.DocumentElement()?.AppendChild(&audio)?;
    }
    let notification = ToastNotification::CreateToastNotification(&xml)?;
    notification.SetTag(&HSTRING::from(tag))?;
    let handle = app.clone();
    notification.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, _| {
            show_sync(&handle, target.clone());
            Ok(())
        },
    ))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        app.config().identifier.as_str(),
    ))?
    .Show(&notification)?;
    Ok(notification)
}

// A minimized manager cannot display the in-app pill. The system notification
// uses fixed text only. Dropping the sender on early exit dismisses it too.
pub(super) fn launch_hint(app: &AppHandle, id: &str) -> std::sync::mpsc::Sender<()> {
    let (end, finished) = std::sync::mpsc::channel();
    if !app.state::<Companion>().prefs().notifications {
        return end;
    }
    let text = localized(
        app,
        [
            "已载入同步存档",
            "同期セーブを読み込みました",
            "Loaded synced save",
        ],
    );
    let target = SyncTarget::game(id);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if matches!(
            finished.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ) {
            return;
        }
        let Ok(notification) = toast(&handle, text, target, "launch-save") else {
            return;
        };
        let app = handle.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = finished.recv_timeout(std::time::Duration::from_millis(3500));
            let identifier = HSTRING::from(app.config().identifier.as_str());
            let _ = app.run_on_main_thread(move || {
                if let Ok(notifier) =
                    ToastNotificationManager::CreateToastNotifierWithId(&identifier)
                {
                    let _ = notifier.Hide(&notification);
                }
            });
        });
    });
    end
}

/// Use the same Chinese, Japanese, English order as menu.rs.
pub(crate) fn localized<'a>(app: &AppHandle, text: [&'a str; 3]) -> &'a str {
    text[app
        .try_state::<Companion>()
        .map_or(0, |state| state.language())]
}

pub(crate) fn notify(app: &AppHandle, target: SyncTarget, text: [&'static str; 3]) {
    let Some(state) = app.try_state::<Companion>() else {
        return;
    };
    refresh(app);
    if !state.prefs().notifications {
        return;
    }
    let text = localized(app, text).to_owned();
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(error) = toast(&handle, &text, target, "save-sync") {
            log::warn!("Could not show the sync notification: {error}");
        }
    });
}

pub(crate) fn run_event(app: &AppHandle, event: tauri::RunEvent) {
    if let tauri::RunEvent::ExitRequested { api, code, .. } = event
        && app
            .try_state::<Companion>()
            .is_some_and(|s| s.prefs().keep_running(code))
    {
        // Do not intercept WindowEvent::CloseRequested. The ordinary close
        // path releases the webview, then this callback retains the app.
        api.prevent_exit();
    }
}

pub(crate) fn setup(app: &AppHandle) -> tauri::Result<()> {
    let settings = app.path().app_data_dir()?.join("windows-companion.json");
    let mut saved = Settings::load(&settings);
    saved.preferences.startup = login_enabled(&app.config().identifier).unwrap_or(false);
    let preferences = saved.preferences;
    let lang = saved.language;
    let item = |id, text| MenuItem::with_id(app, id, text, true, None::<&str>);
    let state = Companion {
        settings,
        config: Mutex::new(saved),
        opening: AtomicBool::default(),
        sync_target: Mutex::default(),
        open: item(OPEN, LABELS[0][lang])?,
        status: item(STATUS, SYNC_SETTINGS[lang])?,
        summary: MenuItem::with_id(
            app,
            "windows-summary",
            Summary::Ready.line(lang),
            false,
            None::<&str>,
        )?,
        health: Mutex::default(),
        recent: Submenu::with_id(app, "windows-recent", RECENT_LABEL[lang], false)?,
        sync: item(SYNC, LABELS[1][lang])?,
        track: item(
            OBSERVE,
            LABELS[if preferences.observe { 2 } else { 3 }][lang],
        )?,
        quit: item(QUIT, LABELS[4][lang])?,
    };
    let menu = Menu::with_items(
        app,
        &[
            &state.open,
            &state.recent,
            &PredefinedMenuItem::separator(app)?,
            &state.status,
            &state.summary,
            &state.sync,
            &state.track,
            &PredefinedMenuItem::separator(app)?,
            &state.quit,
        ],
    )?;
    let mut icon = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Hitode")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                open_window(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            OPEN => open_window(app),
            STATUS => show_sync(app, SyncTarget::SaveSync),
            SYNC => crate::companion_sync::request(app),
            OBSERVE => {
                let mut next = app.state::<Companion>().prefs();
                next.observe = !next.observe;
                if let Err(error) = configure(app, Some(next)) {
                    log::warn!("Could not update external detection: {error}");
                }
            }
            QUIT => app.exit(0),
            action if action.starts_with(RECENT) => {
                let id = &action[RECENT.len()..];
                let eligible = {
                    let library = app.state::<Mutex<Library>>();
                    let games = &library.lock().unwrap().games;
                    super::shortcut::allowed(games, id)
                        && recent_games(games).iter().any(|g| g.id == id)
                };
                if eligible {
                    super::shortcut::request_launch(app, id.to_owned());
                    open_window(app);
                }
            }
            _ => {}
        });
    if let Some(image) = app.default_window_icon() {
        icon = icon.icon(image.clone());
    }
    icon.build(app)?;
    app.manage(state);
    refresh(app);
    super::external::start(app);
    if background_start() && !preferences.start_hidden() {
        open_window(app);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-15
    #[test]
    fn summary_and_manual_feedback_distinguish_actionable_states() {
        assert_eq!(
            Summary::classify("connected", 2, false, false).line(0),
            "同步：待上传 (2)"
        );
        assert_eq!(
            Summary::classify("paused", 0, false, false).line(1),
            "同期：一時停止中"
        );
        assert_eq!(
            Summary::classify("disabled", 0, false, false).line(2),
            "Sync: Not configured"
        );
        assert_eq!(
            Summary::classify("connected", 0, false, false).feedback()[2],
            "Sync checked. No uploads pending."
        );
        assert_eq!(
            Summary::classify("offline", 1, false, false).feedback(),
            Summary::Offline.feedback()
        );
        assert_eq!(
            Summary::classify("auth_error", 1, false, false),
            Summary::Auth
        );
        assert_eq!(
            Summary::classify("connected", 1, true, true),
            Summary::Conflict
        );
    }

    // spec: HOST-LIB-15
    #[test]
    fn recent_menu_only_lists_the_three_latest_eligible_games() {
        let mut games: Vec<_> = (1..=7)
            .map(|n| LibraryGame {
                last_played: Some(n),
                ..Default::default()
            })
            .collect();
        games[6].nsfw = true;
        games[5].setup = Some("installer".into());
        games[4].last_played = None;
        assert_eq!(
            recent_games(&games)
                .iter()
                .map(|g| g.last_played.unwrap())
                .collect::<Vec<_>>(),
            [4, 3, 2]
        );
        assert!(recent_games(&games[4..]).is_empty());
    }

    // spec: HOST-LIB-15
    #[test]
    fn notification_targets_carry_only_the_page_and_optional_game_id() {
        use serde_json::{json, to_value};
        assert_eq!(
            to_value(SyncTarget::SaveSync).unwrap(),
            json!({"kind":"saveSync"})
        );
        assert_eq!(
            to_value(SyncTarget::game("abc")).unwrap(),
            json!({"kind":"gameSaves","gameId":"abc"})
        );
    }

    // spec: HOST-LIB-15
    #[test]
    fn tray_activity_keeps_pending_transfers_visible_during_play() {
        assert_eq!(tooltip(0, false, true, 0), "Hitode");
        assert_eq!(
            tooltip(0, true, true, 2),
            "Hitode · 游戏运行中 · 待同步 (2)"
        );
        assert_eq!(tooltip(1, false, true, 1), "Hitode · 同期待ち (1)");
        assert_eq!(
            tooltip(2, false, false, 0),
            "Hitode · External detection paused"
        );
    }

    // spec: HOST-LIB-15
    #[test]
    fn closing_the_last_window_and_quitting_have_separate_lifetimes() {
        let prefs = Preferences {
            background: true,
            ..Default::default()
        };
        assert!(!prefs.start_hidden());
        assert!(prefs.keep_running(None));
        assert!(!prefs.keep_running(Some(0)));
        assert!(!prefs.keep_running(Some(1)));
        let login = Preferences {
            startup: true,
            ..prefs
        };
        assert!(login.start_hidden());
        let disabled = Preferences {
            background: false,
            ..login
        };
        assert!(!disabled.keep_running(None));
        assert!(!disabled.start_hidden());
        assert_eq!(
            login_command(Path::new("A B.exe")),
            "\"A B.exe\" --background"
        );
    }

    // spec: HOST-LIB-15
    #[test]
    fn background_preferences_restore_without_a_webview() {
        let folder = std::env::temp_dir().join(format!("hitode-tray-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("prefs.json");
        let default = Settings::load(&path);
        assert!(default.preferences.background && default.preferences.observe);
        assert!(!default.preferences.startup);
        let prefs = Preferences {
            observe: false,
            ..Preferences::default()
        };
        let saved = Settings {
            preferences: prefs,
            language: 1,
        };
        crate::credentials::write_private_json(&path, &saved).unwrap();
        let loaded = Settings::load(&path);
        assert_eq!(loaded.preferences, prefs);
        assert_eq!(loaded.language, 1);
        std::fs::write(&path, b"{").unwrap();
        let broken = Settings::load(&path);
        assert!(!broken.preferences.observe);
        assert!(!broken.preferences.start_hidden());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
