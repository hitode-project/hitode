//! The pause command in the application menu.
//!
//! The game keeps every key it would get on Windows, Esc included: many games
//! use it for their own system menu, cancel or skip. Command-key shortcuts
//! never reach the guest, so the overlay's pause menu is opened by ⌘. from
//! the macOS application menu, which emits a `pause` event to the webview.
//! Windows and Linux have no menu bar yet; the overlay's pause button stays.
//!
//! The predefined Quit item sends `terminate:`, which tao's delegate does not
//! intercept, so the process would exit without letting a running game save.
//! It is replaced by an item that calls AppHandle::exit. On macOS, while a
//! game runs, the item ends only the game, as the pause menu's 退出游戏 does;
//! the Apple quit event (logout, shut down) still defers the exit until the
//! game has closed.
use tauri::menu::{Menu, MenuItem, MenuItemKind, PredefinedMenuItem};
use tauri::{AppHandle, Manager, Runtime};

const PAUSE: &str = "pause";
const QUIT: &str = "quit";

// Menu IDs also name the overlay actions.
const GAME_ITEMS: [(&str, &str, [&str; 3]); 4] = [
    (PAUSE, "Cmd+Period", ["暂停", "一時停止", "Pause"]),
    (
        "subtitle-translate",
        "Cmd+Shift+T",
        ["翻译本句", "この行を翻訳", "Translate Line"],
    ),
    (
        "subtitle-history",
        "Cmd+Shift+Y",
        ["字幕回看", "字幕履歴", "Subtitle History"],
    ),
    (
        "subtitle-hide",
        "Cmd+Shift+U",
        ["显示或隐藏字幕", "字幕表示切替", "Toggle Subtitles"],
    ),
];

struct GameItems<R: Runtime>(Vec<MenuItem<R>>);

/// Builds the default menu with 暂停 (⌘.) after About in the application menu.
pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let menu = Menu::default(app)?;
    let mut items = Vec::new();
    if let Some(MenuItemKind::Submenu(app_menu)) = menu.items()?.into_iter().next() {
        for (id, shortcut, labels) in GAME_ITEMS {
            let item = MenuItem::with_id(app, id, labels[0], false, Some(shortcut))?;
            app_menu.insert(&item, 2 + items.len())?;
            items.push(item);
        }
        app_menu.insert(&PredefinedMenuItem::separator(app)?, 2 + items.len())?;
        if let Some(MenuItemKind::Predefined(quit)) = app_menu.items()?.last() {
            let text = quit.text()?;
            app_menu.remove(quit)?;
            app_menu.append(&MenuItem::with_id(app, QUIT, text, true, Some("Cmd+Q"))?)?;
        }
    }
    app.manage(GameItems(items));
    Ok(menu)
}

pub fn on_event<R: Runtime>(app: &AppHandle<R>, id: &str) {
    match id {
        PAUSE => {
            #[cfg(target_os = "macos")]
            crate::game::pause(app);
            #[cfg(not(target_os = "macos"))]
            let _ = tauri::Emitter::emit(app, PAUSE, ());
        }
        action if GAME_ITEMS[1..].iter().any(|item| item.0 == action) => {
            #[cfg(target_os = "macos")]
            crate::game::command(app, "subtitle-shortcut", action.to_owned());
            #[cfg(not(target_os = "macos"))]
            let _ = tauri::Emitter::emit(app, "subtitle-shortcut", action);
        }
        // While a game runs, Quit ends only the game; the next one quits.
        #[cfg(target_os = "macos")]
        QUIT => {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if !crate::game::end_game() {
                    handle.exit(0);
                }
            });
        }
        #[cfg(not(target_os = "macos"))]
        QUIT => app.exit(0),
        _ => {}
    }
}

#[tauri::command]
pub fn set_pause_available<R: Runtime>(app: AppHandle<R>, available: bool) -> Result<(), String> {
    if let Some(items) = app.try_state::<GameItems<R>>() {
        for item in &items.0 {
            item.set_enabled(available).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn set_menu_language<R: Runtime>(app: AppHandle<R>, language: String) -> Result<(), String> {
    let index = match language.as_str() {
        "zh" => 0,
        "ja" => 1,
        _ => 2,
    };
    #[cfg(windows)]
    crate::game_windows::tray::set_language(&app, index);
    if let Some(items) = app.try_state::<GameItems<R>>() {
        for (item, (_, _, labels)) in items.0.iter().zip(GAME_ITEMS) {
            item.set_text(labels[index]).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
