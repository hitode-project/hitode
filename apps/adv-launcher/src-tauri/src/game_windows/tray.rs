//! Keep the native event loop alive after the last window is destroyed.
//! Background tasks retain only AppHandles, so no WebView is needed while idle.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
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
const SYNC: &str = "windows-sync";
const STATUS: &str = "windows-status";
const OBSERVE: &str = "windows-observe";
const QUIT: &str = "windows-quit";
const SYNC_SETTINGS: [&str; 3] = [
    "同步与游戏共享",
    "同期とゲーム共有",
    "Sync and game sharing",
];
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

struct Companion {
    settings: PathBuf,
    config: Mutex<Settings>,
    opening: AtomicBool,
    sync_target: AtomicBool,
    open: MenuItem<Wry>,
    status: MenuItem<Wry>,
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
/// frontend drains the same flag on mount as on a live notification event.
#[tauri::command]
pub(crate) fn windows_take_sync_target(app: AppHandle) -> bool {
    app.state::<Companion>()
        .sync_target
        .swap(false, Ordering::AcqRel)
}

fn show_sync(app: &AppHandle) {
    app.state::<Companion>()
        .sync_target
        .store(true, Ordering::Release);
    open_window(app);
    let _ = app.emit("windows_open_sync", ());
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

pub(crate) fn refresh<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(state) = app.try_state::<Companion>() else {
            return;
        };
        let Ok(dir) = app.path().app_data_dir() else {
            return;
        };
        let pending = crate::sync_lan::list_pending_lan(&dir).len()
            + crate::sync_cloud::list_pending_cloud(&dir).len();
        let language = state.language();
        let label = if app.state::<super::Sessions>().active().is_some() {
            ["游戏运行中", "プレイ中", "Playing"][language].to_owned()
        } else if pending > 0 {
            let text = ["待同步", "同期待ち", "Pending sync"][language];
            format!("{text} ({pending})")
        } else {
            SYNC_SETTINGS[language].to_owned()
        };
        let _ = state.status.set_text(label);
    });
}

fn toast(app: &AppHandle, text: &str) -> windows::core::Result<()> {
    let xml = ToastNotificationManager::GetTemplateContent(ToastTemplateType::ToastText02)?;
    let fields = xml.GetElementsByTagName(&HSTRING::from("text"))?;
    for (i, value) in ["Hitode", text].iter().enumerate() {
        fields
            .Item(i as u32)?
            .AppendChild(&xml.CreateTextNode(&HSTRING::from(*value))?)?;
    }
    let notification = ToastNotification::CreateToastNotification(&xml)?;
    notification.SetTag(&HSTRING::from("save-sync"))?;
    let handle = app.clone();
    notification.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, _| {
            show_sync(&handle);
            Ok(())
        },
    ))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        app.config().identifier.as_str(),
    ))?
    .Show(&notification)
}

/// Use the same Chinese, Japanese, English order as menu.rs.
pub(crate) fn localized<'a>(app: &AppHandle, text: [&'a str; 3]) -> &'a str {
    text[app
        .try_state::<Companion>()
        .map_or(0, |state| state.language())]
}

pub(crate) fn notify(app: &AppHandle, text: [&str; 3]) {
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
        if let Err(error) = toast(&handle, &text) {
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
        sync_target: AtomicBool::default(),
        open: item(OPEN, LABELS[0][lang])?,
        status: item(STATUS, SYNC_SETTINGS[lang])?,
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
            &PredefinedMenuItem::separator(app)?,
            &state.status,
            &state.sync,
            &state.track,
            &PredefinedMenuItem::separator(app)?,
            &state.quit,
        ],
    )?;
    let mut icon = TrayIconBuilder::with_id("companion")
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
            STATUS => show_sync(app),
            SYNC => crate::companion_sync::request(app),
            OBSERVE => {
                let mut next = app.state::<Companion>().prefs();
                next.observe = !next.observe;
                if let Err(error) = configure(app, Some(next)) {
                    log::warn!("Could not update external detection: {error}");
                }
            }
            QUIT => app.exit(0),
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
